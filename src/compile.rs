use crate::builtins;
use crate::bytecode;
use crate::cfg::{self, Function, Ident, PrimExpr, PrimStmt, PrimVal, ProgramContext, is_unused};
use crate::codegen;
use crate::common::{CancelSignal, Either, Graph, NodeIx, NumTy, Result, Stage, WorkList};
use crate::cross_stage;
use crate::pushdown::{FieldSet, UsedFieldAnalysis};
use crate::runtime::{self, Str};
use crate::string_constants::{self, StringConstantAnalysis};
use crate::strnum_analysis::StrnumAnalysis;
use crate::types;

use hashbrown::{HashMap, HashSet, hash_map::Entry};
use smallvec::smallvec;

use crate::compile::Ty::{MapIntFloat, MapIntInt, MapIntStr, MapStrFloat, MapStrInt, MapStrStr};
use std::collections::VecDeque;
use std::mem;
use std::rc::Rc;
use std::sync::Arc;

pub(crate) const UNUSED: u32 = u32::MAX;
pub(crate) const NULL_REG: u32 = UNUSED - 1;

#[derive(Copy, Clone, Eq, PartialEq, Debug, Hash, Default)]
pub(crate) enum Ty {
    Int = 0,
    Float = 1,
    Str = 2,
    MapIntInt = 3,
    MapIntFloat = 4,
    MapIntStr = 5,
    MapStrInt = 6,
    MapStrFloat = 7,
    MapStrStr = 8,
    IterInt = 9,
    IterStr = 10,
    #[default]
    Null = 11,
}

pub(crate) const NUM_TYPES: usize = Ty::Null as usize + 1;

impl std::convert::TryFrom<u32> for Ty {
    type Error = ();
    fn try_from(u: u32) -> std::result::Result<Ty, ()> {
        use Ty::*;
        Ok(match u {
            0 => Int,
            1 => Float,
            2 => Str,
            3 => MapIntInt,
            4 => MapIntFloat,
            5 => MapIntStr,
            6 => MapStrInt,
            7 => MapStrFloat,
            8 => MapStrStr,
            9 => IterInt,
            10 => IterStr,
            11 => Null,
            _ => return Err(()),
        })
    }
}

impl Ty {
    fn is_iter(self) -> bool {
        matches!(self, Ty::IterInt | Ty::IterStr)
    }

    pub(crate) fn key_iter(self) -> Result<Ty> {
        use Ty::*;
        match self {
            MapIntInt | MapIntFloat | MapIntStr => Ok(IterInt),
            MapStrInt | MapStrFloat | MapStrStr => Ok(IterStr),
            Null | Int | Float | Str | IterInt | IterStr => {
                err!("attempt to get iterator from non-map type: {:?}", self)
            }
        }
    }

    pub(crate) fn iter(self) -> Result<Ty> {
        use Ty::*;
        match self {
            IterInt => Ok(Int),
            IterStr => Ok(Str),
            Null | Int | Float | Str | MapIntInt | MapIntFloat | MapIntStr | MapStrInt
            | MapStrFloat | MapStrStr => {
                err!("attempt to get element of non-iterator type: {:?}", self)
            }
        }
    }

    pub(crate) fn is_array(self) -> bool {
        use Ty::*;
        match self {
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => true,
            Null | Int | Float | Str | IterInt | IterStr => false,
        }
    }

    pub(crate) fn key(self) -> Result<Ty> {
        use Ty::*;
        match self {
            MapIntInt | MapIntFloat | MapIntStr => Ok(Int),
            MapStrInt | MapStrFloat | MapStrStr => Ok(Str),
            Null | Int | Float | Str | IterInt | IterStr => {
                err!("attempt to get key of non-map type: {:?}", self)
            }
        }
    }

    pub(crate) fn val(self) -> Result<Ty> {
        use Ty::*;
        match self {
            MapStrInt | MapIntInt => Ok(Int),
            MapStrFloat | MapIntFloat => Ok(Float),
            MapStrStr | MapIntStr => Ok(Str),
            Null | Int | Float | Str | IterInt | IterStr => {
                err!("attempt to get val of non-map type: {:?}", self)
            }
        }
    }
}

fn visit_used_fields(stmt: &Instr, cur_func_id: NumTy, ufa: &mut UsedFieldAnalysis) {
    match stmt {
        Either::Left(l) => ufa.visit_ll(l),
        Either::Right(r) => ufa.visit_hl(cur_func_id, r),
    }
}

fn visit_string_constant_analysis<'a>(
    stmt: &Instr<'a>,
    func_id: NumTy,
    sca: &mut StringConstantAnalysis,
) {
    match stmt {
        Either::Left(ll) => sca.visit_ll(ll),
        Either::Right(hl) => sca.visit_hl(func_id, hl),
    }
}

pub(crate) fn bytecode<'a, LR: runtime::LineReader>(
    ctx: &mut cfg::ProgramContext<'a, &'a str>,
    reader: LR,
    ff: impl runtime::writers::FileFactory,
    num_workers: usize,
) -> Result<bytecode::Interp<'a, LR>> {
    let mut typer = Typer::init_from_ctx(ctx)?;
    typer.register_function_names(ctx);
    typer.to_interp(reader, ff, num_workers)
}

pub(crate) fn context_compiles<'a>(ctx: &mut cfg::ProgramContext<'a, &'a str>) -> Result<()> {
    Typer::init_from_ctx(ctx)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn used_fields<'a>(ctx: &mut cfg::ProgramContext<'a, &'a str>) -> Result<FieldSet> {
    Ok(Typer::init_from_ctx(ctx)?.used_fields)
}

/// The input fields that a program reads: the used-field set and, when every `FI` lookup is by a
/// constant key, those keys (None otherwise). Used to read only those columns of Parquet input,
/// whose FI holds every constant key looked up in it.
pub(crate) fn input_projection<'a>(
    ctx: &mut cfg::ProgramContext<'a, &'a str>,
) -> Result<(FieldSet, Option<Vec<String>>)> {
    ctx.fi_holds_lookups = true;
    let mut typer = Typer::init_from_ctx(ctx)?;
    let names = typer.named_columns.take().map(|cols| {
        cols.iter()
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect()
    });
    Ok((typer.used_fields.clone(), names))
}

pub(crate) fn run_cranelift<'a>(
    ctx: &mut cfg::ProgramContext<'a, &'a str>,
    reader: impl codegen::intrinsics::IntoRuntime,
    ff: impl runtime::writers::FileFactory,
    cfg: codegen::Config,
    cancel_signal: CancelSignal,
) -> Result<()> {
    use codegen::clif::Generator;
    let mut typer = Typer::init_from_ctx(ctx)?;
    typer.register_function_names(ctx);
    let used_fields = typer.used_fields.clone();
    let named_cols = typer.named_columns.take();
    let named_cols = named_cols
        .as_ref()
        .map(|cols| cols.iter().map(|c| &c[..]).collect());
    let uses_procinfo = typer.uses_procinfo;
    unsafe {
        let generator = Generator::init(&mut typer, cfg)?;
        codegen::run_main(
            generator,
            reader,
            ff,
            &used_fields,
            named_cols,
            uses_procinfo,
            cfg.num_workers,
            cancel_signal,
        )
    }
}

type SmallVec<T> = smallvec::SmallVec<[T; 2]>;

#[derive(Debug)]
pub(crate) enum HighLevel {
    // TODO we may not strictly need Call's dst_ty and Ret's Ty field. Other information may have
    // it available.
    Call {
        func_id: NumTy,
        /* monomorphized function id */
        dst_reg: NumTy,
        dst_ty: Ty,
        args: SmallVec<(NumTy, Ty)>,
    },
    Ret(NumTy, Ty),
    Phi(NumTy, Ty, SmallVec<(NodeIx /*pred*/, NumTy /*register*/)>),
    DropIter(NumTy, Ty),
    // The location (see `parsing::site_of`) of the instructions that follow in the block.
    Loc(u32),
}

#[derive(Default)]
struct Registers {
    stats: RegStatuses,
    globals: HashMap<Ident, (u32, Ty)>,
}

#[derive(Debug, Copy, Clone)]
enum RegStatus {
    Local,
    Global,
    Ret,
}

#[derive(Default, Debug)]
struct RegStatuses([Vec<RegStatus>; NUM_TYPES]);

impl RegStatuses {
    fn reg_of_ty(&mut self, ty: Ty) -> NumTy {
        self.new_reg(ty, RegStatus::Local)
    }
    fn new_reg(&mut self, ty: Ty, status: RegStatus) -> NumTy {
        if let Ty::Null = ty {
            return NULL_REG;
        }
        let v = &mut self.0[ty as usize];
        let res = v.len();
        v.push(status);

        res as NumTy
    }

    fn count(&self, ty: Ty) -> NumTy {
        self.0[ty as usize].len() as NumTy
    }

    fn get_status(&self, reg: NumTy, ty: Ty) -> RegStatus {
        if ty == Ty::Null {
            return RegStatus::Local;
        }
        self.0[ty as usize][reg as usize]
    }
}

#[derive(Default)]
pub(crate) struct Node<'a> {
    pub insts: VecDeque<Instr<'a>>,
    pub exit: bool,
}

pub(crate) type LL<'a> = bytecode::Instr<'a>;
type Instr<'a> = Either<LL<'a>, HighLevel>;
type Cfg<'a> = Graph<Node<'a>, Option<NumTy /* Int register */>>;
type CallGraph = Graph<HashSet<(NumTy, Ty)>, ()>;

// Typer contains much of the state necessary for generating a typed CFG, which in turn can
// generate bytecode or LLVM.
#[derive(Default)]
pub(crate) struct Typer<'a> {
    regs: Registers,
    id_map: HashMap<
        // TODO: make newtypes for these different Ids?
        (
            NumTy,        /* cfg-level func id */
            SmallVec<Ty>, /* arg types */
        ),
        NumTy, /* bytecode-level func id */
    >,
    arity: HashMap<NumTy /* cfg-level func id */, NumTy>,
    local_globals: HashSet<NumTy>,
    // Why not just store FuncInfo's fields in a Frame?
    // We access Frames one at a time (through a View); but we need access to function arity and
    // return types across individual views. We expose these fields in a separate type immutably to
    // facilitate that.
    //
    // Another option would be to pass a mutable reference to `frames` for all of bytecode-building
    // functions below, but then each access to frame would have the form of
    // self.frames[current_index], which is marginally less efficient and (more importantly)
    // error-prone.
    pub func_info: Vec<FuncInfo>,
    pub frames: Vec<Frame<'a>>,
    pub main_offset: Stage<usize>,

    // For projection pushdown
    used_fields: FieldSet,
    // The fields referenced by name via the FI builtin variable
    named_columns: Option<Vec<Rc<[u8]>>>,
    // See `ProgramContext::fi_holds_lookups`.
    fi_holds_lookups: bool,
    // Whether the program loads PROCINFO; if not, `PROCINFO["sorted_in"]` cannot be set and
    // `for (k in a)` skips looking it up.
    uses_procinfo: bool,
    // For analysis passes that introspect into the set of constant string values that will
    // dynamically be assigned to a register
    string_constants: Option<StringConstantAnalysis>,
    // Not used for bytecode generation.
    callgraph: Graph<HashSet<(NumTy, Ty)>, ()>,

    // The global variables referenced (transitively) by each function. This is used both for
    // cross-stage state propagation for parallel execution, as well as for implementing global
    // variables in the LLVM backend. It is computed lazily because these are not needed for
    // serial, bytecode-only scripts.
    global_refs: Option<Vec<HashSet<(NumTy, Ty)>>>,
}

#[derive(Default)]
struct SlotCounter {
    slots: HashMap<(NumTy, Ty), usize>,
    counter: HashMap<Ty, usize>,
}

impl SlotCounter {
    fn get_slot(&mut self, reg: (NumTy, Ty)) -> usize {
        if let Some(c) = self.slots.get(&reg) {
            return *c;
        }
        let ctr = self.counter.entry(reg.1).or_insert(0);
        let res = *ctr;
        *ctr += 1;
        self.slots.insert(reg, res);
        res
    }
}

#[derive(Debug)]
pub(crate) struct FuncInfo {
    pub ret_ty: Ty,
    // For bytecode, we pop into each of these registers at the specified type.
    pub arg_tys: SmallVec<Ty>,
}

#[derive(Default)]
pub(crate) struct Frame<'a> {
    src_function: NumTy,
    cur_ident: NumTy,
    entry: NodeIx,
    exit: NodeIx,
    pub locals: HashMap<Ident, (u32, Ty)>,
    pub arg_regs: SmallVec<NumTy>,
    // String registers holding values marked as strnums (see strnum_analysis).
    pub strnum_sources: SmallVec<NumTy>,
    pub cfg: Cfg<'a>,
    pub is_called: bool,
}

impl<'a> Frame<'a> {
    pub(crate) fn id(&self) -> NumTy {
        self.cur_ident
    }

    fn load_slots(
        &mut self,
        regs: impl Iterator<Item = (NumTy, Ty)>,
        ctr: &mut SlotCounter,
    ) -> Result<()> {
        let stream = self.cfg.node_weight_mut(self.entry).unwrap();
        for reg in regs {
            let slot = ctr.get_slot(reg);
            if let Some(inst) = cross_stage::load_slot_instr(reg.0, reg.1, slot)? {
                stream.insts.push_front(Either::Left(inst))
            }
        }
        Ok(())
    }
    fn store_slots(
        &mut self,
        regs: impl Iterator<Item = (NumTy, Ty)>,
        ctr: &mut SlotCounter,
    ) -> Result<()> {
        let stream = self.cfg.node_weight_mut(self.exit).unwrap();
        for reg in regs {
            let slot = ctr.get_slot(reg);
            if let Some(inst) = cross_stage::store_slot_instr(reg.0, reg.1, slot)? {
                stream.insts.push_front(Either::Left(inst))
            }
        }
        Ok(())
    }
}

struct View<'a, 'b> {
    frame: &'b mut Frame<'a>,
    regs: &'b mut Registers,
    cg: &'b mut CallGraph,
    id_map: &'b HashMap<(NumTy, SmallVec<Ty>), NumTy>,
    local_globals: &'b HashSet<NumTy>,
    arity: &'b HashMap<NumTy, NumTy>,
    func_info: &'b Vec<FuncInfo>,
    // The current basic block being filled; It'll be swapped into `frame.cfg` as we translate a
    // given function cfg.
    stream: &'b mut Node<'a>,
}

fn pop_var(instrs: &mut Vec<LL>, reg: NumTy, ty: Ty) -> Result<()> {
    use Ty::*;
    instrs.push(match ty {
        Null => return Ok(()),
        IterInt | IterStr => return err!("invalid argument type: {:?}", ty),
        Int | Float | Str | MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat
        | MapStrStr => LL::Pop(ty, reg),
    });
    Ok(())
}

fn push_var(instrs: &mut Vec<LL>, reg: NumTy, ty: Ty) -> Result<()> {
    use Ty::*;
    match ty {
        Null => Ok(()),
        Int | Float | Str | MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat
        | MapStrStr => {
            instrs.push(LL::Push(ty, reg));
            Ok(())
        }
        IterInt | IterStr => err!("invalid argument type: {:?}", ty),
    }
}

fn alloc_local<'a>(dst_reg: NumTy, dst_ty: Ty) -> Option<LL<'a>> {
    use Ty::*;
    match dst_ty {
        MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
            Some(LL::AllocMap(dst_ty, dst_reg))
        }
        _ => None,
    }
}

fn mov<'a>(dst_reg: u32, src_reg: u32, ty: Ty) -> Result<Option<LL<'a>>> {
    use Ty::*;
    if dst_reg == UNUSED || src_reg == UNUSED {
        return Ok(None);
    }
    let res = match ty {
        Null => return Ok(None),
        IterInt | IterStr => return err!("attempt to move values of type {:?}", ty),
        Int | Float | Str | MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat
        | MapStrStr => LL::Mov(ty, dst_reg, src_reg),
    };

    Ok(Some(res))
}

fn accum(inst: &Instr, mut f: impl FnMut(NumTy, Ty)) {
    use {Either::*, HighLevel::*};
    match inst {
        Left(ll) => ll.accum(f),
        Right(Call {
            dst_reg,
            dst_ty,
            args,
            ..
        }) => {
            f(*dst_reg, *dst_ty);
            for (reg, ty) in args.iter().cloned() {
                f(reg, ty)
            }
        }
        Right(Ret(reg, ty)) | Right(Phi(reg, ty, _)) | Right(DropIter(reg, ty)) => f(*reg, *ty),
        Right(Loc(_)) => {}
    }
}

impl<'a> Typer<'a> {
    /// Names the frames in backtraces. A frame is a function compiled for some argument types.
    fn register_function_names(&self, ctx: &cfg::ProgramContext<'a, &'a str>) {
        if !crate::common::backtrace_enabled() {
            return;
        }
        let names =
            self.frames
                .iter()
                .map(|frame| match &ctx.funcs[frame.src_function as usize].name {
                    cfg::FunctionName::Begin => "BEGIN".to_string(),
                    cfg::FunctionName::MainLoop => "main".to_string(),
                    cfg::FunctionName::End => "END".to_string(),
                    cfg::FunctionName::Named(name) => name.to_string(),
                });
        crate::parsing::set_function_names(names.collect());
    }

    pub fn stage(&self) -> Stage<usize> {
        self.main_offset.clone()
    }

    #[allow(clippy::wrong_self_convention)]
    fn to_interp<LR: runtime::LineReader>(
        &mut self,
        reader: LR,
        ff: impl runtime::writers::FileFactory,
        num_workers: usize,
    ) -> Result<bytecode::Interp<'a, LR>> {
        let (instrs, sites) = self.to_bytecode()?;
        let cols = self.named_columns.take();
        let cols = cols
            .as_ref()
            .map(|cols| cols.iter().map(|c| &c[..]).collect());
        let mut interp = bytecode::Interp::new(
            instrs,
            self.stage(),
            num_workers,
            |ty| self.regs.stats.count(ty) as usize,
            reader,
            ff,
            &self.used_fields,
            cols,
        );
        interp.set_uses_procinfo(self.uses_procinfo);
        interp.set_sites(sites);
        Ok(interp)
    }

    // At initialization time, we generate Either<LL, HL>, this function lowers the HL into LL.
    #[allow(clippy::wrong_self_convention)]
    fn to_bytecode(&mut self) -> Result<(Vec<Vec<LL<'a>>>, Vec<bytecode::Sites>)> {
        let mut res = vec![vec![]; self.frames.len()];
        let mut sites = vec![bytecode::Sites::default(); self.frames.len()];
        let ret_regs: Vec<_> = (0..self.frames.len())
            .map(|i| {
                let ret_ty = self.func_info[i].ret_ty;
                self.regs.stats.new_reg(ret_ty, RegStatus::Ret)
            })
            .collect();
        let mut bb_map: Vec<usize> = Vec::new();
        let mut jmps: Vec<usize> = Vec::new();
        // If we wanted to, we could colocate locals and args, but absent a serious performance
        // issue this seems cleaner.
        let mut args: Vec<(NumTy, Ty)> = Vec::new();
        let mut locals: Vec<(NumTy, Ty)> = Vec::new();
        for (i, frame) in self.frames.iter().enumerate() {
            if !frame.is_called {
                continue;
            }
            let instrs = &mut res[i];
            let frame_sites = &mut sites[i];
            bb_map.clear();
            bb_map.reserve(frame.cfg.node_count());
            jmps.clear();

            // Start by popping any args off of the stack.
            args.extend(
                frame
                    .arg_regs
                    .iter()
                    .cloned()
                    .zip(self.func_info[i].arg_tys.iter().cloned()),
            );
            args.reverse();

            // Some local variables (maps, at time of writing) must be explicitly reallocated to
            // handle the case where no value is passed as an argument. We do this before popping
            // variables to ensure arguments are propagated if they are passed.
            //
            // This system currently is not shared with the LLVM backend, as both strings and maps
            // have to be allocated there. It is possible that the two codepaths could be merged at
            // some point.
            for instr in frame
                .locals
                .values()
                .cloned()
                .flat_map(|(reg, ty)| alloc_local(reg, ty).into_iter())
            {
                instrs.push(instr);
            }
            for (a_reg, a_ty) in args.drain(..) {
                pop_var(instrs, a_reg, a_ty)?;
            }

            for (j, n) in frame.cfg.raw_nodes().iter().enumerate() {
                bb_map.push(instrs.len());
                frame_sites.push((instrs.len(), 0));
                use HighLevel::*;
                for stmt in &n.weight.insts {
                    match stmt {
                        Either::Left(ll) => instrs.push(ll.clone()),
                        Either::Right(Call {
                            func_id,
                            dst_reg,
                            dst_ty,
                            args,
                        }) => {
                            // args have already been normalized, and return type already matches.
                            // All we need to do is push local variables (to avoid clobbers) and
                            // push args onto the stack.
                            // NB locals does not contain all of the local registers, though the
                            // ones it does not cover are "transient" in that we have no way to get
                            // a handle on them outside of the immediate context in which they are
                            // constructed (e.g. through reg_of_ty). I believe that means we can
                            // rule them out as being needed across callsites.
                            //
                            // Today, function calls are a bit slow because of all these pushes (we
                            // have a lot of local variables because we do not reuse registers). We
                            // may want to optimize this by looking only over variables referenced
                            // in reachable BBs from the current one.
                            locals.clear();
                            locals.extend(frame.locals.values().cloned());
                            for (reg, ty) in locals.iter().cloned() {
                                if !ty.is_iter() {
                                    push_var(instrs, reg, ty)?;
                                }
                            }
                            for (reg, ty) in args.iter().cloned() {
                                assert!(!ty.is_iter());
                                push_var(instrs, reg, ty)?;
                            }
                            let callee = *func_id as usize;
                            instrs.push(LL::Call(callee));

                            // Restore local variables
                            locals.reverse();
                            for (reg, ty) in locals.iter().cloned() {
                                if !ty.is_iter() {
                                    pop_var(instrs, reg, ty)?;
                                }
                            }
                            let ret_reg = ret_regs[callee];
                            debug_assert_eq!(self.func_info[callee].ret_ty, *dst_ty);
                            if let Some(inst) = mov(*dst_reg, ret_reg, *dst_ty)? {
                                instrs.push(inst);
                            }
                        }
                        Either::Right(Ret(reg, ty)) => {
                            debug_assert_eq!(self.func_info[i].ret_ty, *ty);
                            if let Some(inst) = mov(ret_regs[i], *reg, *ty)? {
                                instrs.push(inst);
                            }
                            instrs.push(LL::Ret);
                        }
                        // handles by the predecessor.
                        Either::Right(Phi(_, _, _)) => {}
                        // we do not explicitly drop iterators in the bytecode interpreter.
                        Either::Right(DropIter(_, _)) => {}
                        Either::Right(Loc(site)) => frame_sites.push((instrs.len(), *site)),
                    }
                }

                let ix = NodeIx::new(j);
                // Now handle phi nodes
                for neigh in frame.cfg.neighbors(ix) {
                    for stmt in &frame.cfg.node_weight(neigh).unwrap().insts {
                        if let Either::Right(Phi(reg, ty, preds)) = stmt {
                            for (pred, src_reg) in preds.iter() {
                                if pred == &ix {
                                    if let Some(inst) = mov(*reg, *src_reg, *ty)? {
                                        instrs.push(inst);
                                    }
                                    break;
                                }
                            }
                        } else {
                            // Phis are all at the top;
                            break;
                        }
                    }
                }
                // And then jumps
                let mut walker = frame.cfg.neighbors(ix).detach();
                let mut edges = SmallVec::new();
                while let Some(eix) = walker.next_edge(&frame.cfg) {
                    edges.push(eix)
                }
                edges.reverse();
                for eix in edges.iter().cloned() {
                    let dst = frame.cfg.edge_endpoints(eix).unwrap().1.index();
                    if let Some(reg) = *frame.cfg.edge_weight(eix).unwrap() {
                        jmps.push(instrs.len());
                        instrs.push(LL::JmpIf(reg.into(), dst.into()));
                    } else {
                        if dst != j + 1 {
                            jmps.push(instrs.len());
                            instrs.push(LL::Jmp(dst.into()));
                        }
                        // Edges after an unconditional branch are unreachable; emitting them
                        // would turn an elided fallthrough into a jump to the wrong block.
                        break;
                    }
                }
            }
            // Now rewrite jumps
            for j in jmps.iter() {
                match &mut instrs[*j] {
                    LL::Jmp(bb) | LL::JmpIf(_, bb) => *bb = bb_map[bb.0].into(),
                    _ => unreachable!(),
                }
            }
        }
        Ok((res, sites))
    }

    fn init_from_ctx(pc: &mut ProgramContext<'a, &'a str>) -> Result<Typer<'a>> {
        // Type-check the code, then initialize a Typer, assigning registers to local
        // and global variables.

        let mut generator = Typer {
            fi_holds_lookups: pc.fi_holds_lookups,
            ..Default::default()
        };
        if pc.fold_regex_constants || pc.parse_header {
            generator.string_constants = Some(StringConstantAnalysis::from_config(
                string_constants::Config {
                    query_regex: pc.fold_regex_constants,
                    fi_refs: pc.parse_header,
                },
            ));
        }
        let types::TypeInfo { var_tys, func_tys } = types::get_types(pc)?;
        let local_globals = pc.local_globals();
        macro_rules! init_entry {
            ($v:expr, $func_id:expr, $args:expr) => {
                // If this returns None, it seems to mean that the function is never called.
                if let Some(ret_ty) = func_tys.get(&($func_id, $args.clone())).cloned() {
                    let res = generator.frames.len() as NumTy;
                    $v.insert(res);
                    let mut f = Frame::default();
                    f.src_function = $func_id;
                    f.cur_ident = res;
                    generator.frames.push(f);
                    generator.callgraph.add_node(Default::default());
                    generator.func_info.push(FuncInfo {
                        ret_ty,
                        arg_tys: $args.clone(),
                    });
                }
            };
        }
        for (func_id, func) in pc.funcs.iter().enumerate() {
            let arity = func.args.len() as NumTy;
            generator.arity.insert(func_id as NumTy, arity);
            if arity == 0 {
                let args: SmallVec<_> = Default::default();
                if let Entry::Vacant(v) = generator.id_map.entry((func_id as u32, args.clone())) {
                    init_entry!(v, func_id as u32, args);
                }
            }
        }
        for ((id, func_id, args), ty) in var_tys.iter() {
            let map = if id.is_global(&local_globals) {
                &mut generator.regs.globals
            } else {
                if let Entry::Vacant(v) = generator.id_map.entry((*func_id, args.clone())) {
                    init_entry!(v, *func_id, args);
                }
                &mut generator.frames[generator.id_map[&(*func_id, args.clone())] as usize].locals
            };
            let reg = generator.regs.stats.new_reg(
                *ty,
                if id.is_global(&local_globals) {
                    RegStatus::Global
                } else {
                    RegStatus::Local
                },
            );
            if let Some(old) = map.insert(*id, (reg, *ty)) {
                return err!(
                    "internal error: duplicate entries for same local in types at id={:?}; {:?} vs {:?}",
                    id,
                    old,
                    (reg, *ty)
                );
            }
        }
        generator.main_offset = pc
            .main_stage()
            .map_ref(|o| generator.id_map[&(*o as NumTy, Default::default())] as usize);
        generator.local_globals = local_globals;
        for frame in generator.frames.iter_mut() {
            let src_func = frame.src_function as usize;
            let mut stream = Default::default();
            View {
                frame,
                regs: &mut generator.regs,
                cg: &mut generator.callgraph,
                id_map: &generator.id_map,
                arity: &generator.arity,
                local_globals: &generator.local_globals,
                func_info: &generator.func_info,
                stream: &mut stream,
            }
            .process_function(&pc.funcs[src_func])?;
        }
        // TODO: mark used frames first and then exclude them from the analyses?
        generator.run_analyses()?;
        generator.mark_used_frames();
        generator.add_slots()?;
        Ok(generator)
    }

    fn run_analyses(&mut self) -> Result<()> {
        let mut ufa = UsedFieldAnalysis::default();
        ufa.set_fi_holds_lookups(self.fi_holds_lookups);
        let mut sna = StrnumAnalysis::default();
        // Function parameters may be strnums (or arrays of strnums), and columns, depending on
        // the callers.
        let params: Vec<cfg::SmallVec<(NumTy, Ty)>> = self
            .frames
            .iter()
            .zip(self.func_info.iter())
            .map(|(frame, info)| {
                frame
                    .arg_regs
                    .iter()
                    .cloned()
                    .zip(info.arg_tys.iter().cloned())
                    .collect()
            })
            .collect();
        ufa.set_params(params.clone());
        if let Some(sca) = &mut self.string_constants {
            sca.set_params(params.clone());
        }
        sna.set_params(params);
        let mut refs = SmallVec::new();
        // Regexes depend on IGNORECASE at runtime when the program assigns it, so they are not
        // folded into constants.
        let sets_ignorecase = self.frames.iter().any(|frame| {
            frame.cfg.raw_nodes().iter().any(|bb| {
                bb.weight.insts.iter().any(|stmt| {
                    matches!(
                        stmt,
                        Either::Left(LL::StoreVarInt(builtins::Variable::IGNORECASE, _))
                    )
                })
            })
        });
        self.uses_procinfo = self.frames.iter().any(|frame| {
            frame.cfg.raw_nodes().iter().any(|bb| {
                bb.weight.insts.iter().any(|stmt| {
                    matches!(
                        stmt,
                        Either::Left(LL::LoadVarStrStrMap(_, builtins::Variable::PROCINFO))
                    )
                })
            })
        });
        // Global string variables hold the uninitialized value until they are assigned.
        for (reg, ty) in self.regs.globals.values() {
            if *ty == Ty::Str {
                sna.add_uninit_source(*reg);
            }
        }
        for (fix, frame) in self.frames.iter().enumerate() {
            for reg in frame.strnum_sources.iter() {
                sna.add_source(*reg, Ty::Str);
            }
            for (bbix, bb) in frame.cfg.raw_nodes().iter().enumerate() {
                for (stmtix, stmt) in bb.weight.insts.iter().enumerate() {
                    // not tracking function calls
                    visit_used_fields(stmt, frame.cur_ident, &mut ufa);
                    match stmt {
                        Either::Left(ll) => sna.visit_ll(ll),
                        Either::Right(hl) => sna.visit_hl(frame.cur_ident, hl),
                    }
                    if let Some(sca) = &mut self.string_constants {
                        if sca.cfg().query_regex && !sets_ignorecase
                            && let Either::Left(
                                LL::IsMatch(_, _, pat)
                                | LL::Match(_, _, pat)
                                | LL::Sub(_, pat, _, _)
                                | LL::GSub(_, pat, _, _)
                                | LL::GenSubDynamic(_, pat, _, _, _)
                                | LL::SplitInt(_, _, _, pat)
                                | LL::SplitStr(_, _, _, pat)
                                | LL::SplitSeps { pat, .. },
                            ) = stmt
                            {
                                refs.push((fix, bbix, stmtix, *pat));
                            }
                        visit_string_constant_analysis(stmt, frame.cur_ident, sca)
                    }
                }
            }
        }
        self.used_fields = ufa.solve();
        self.refine_string_comparisons(&mut sna);

        if let Some(sca) = &mut self.string_constants {
            let mut strs = Vec::new();
            if sca.cfg().query_regex {
                // Fold any regex pattern constants that we see
                for (frame, bb, stmt, reg) in refs.into_iter() {
                    strs.clear();
                    sca.possible_strings(&reg, &mut strs);
                    if strs.len() != 1 {
                        continue;
                    }
                    let inst = &self.frames[frame]
                        .cfg
                        .node_weight(NodeIx::new(bb))
                        .unwrap()
                        .insts[stmt];
                    // split() treats an empty separator, " " and single characters specially
                    // rather than as regexes (see `RegexCache::split_internal`).
                    let is_split = matches!(
                        inst,
                        Either::Left(
                            LL::SplitInt(..)
                                | LL::SplitStr(..)
                                | LL::SplitSeps {
                                    patsplit: false,
                                    ..
                                }
                        )
                    );
                    // Invalid patterns are left to the runtime, which reports errors only if
                    // the instruction actually executes (it may be in unreachable code).
                    let Ok(text) = std::str::from_utf8(&strs[0]) else {
                        continue;
                    };
                    if is_split && text.chars().count() <= 1 {
                        continue;
                    }
                    let Ok(re) = runtime::awk_regex::compile(text) else {
                        continue;
                    };
                    let re = Arc::new(re);
                    // extract_anchored_literal parses the pattern in the syntax of `regex`.
                    // It compiled above, so it translates.
                    let text = runtime::awk_regex::translate(text).unwrap();
                    let text = text.as_str();
                    // TODO: finish up
                    let inst = self.frames[frame]
                        .cfg
                        .node_weight_mut(NodeIx::new(bb))
                        .unwrap()
                        .insts
                        .get_mut(stmt)
                        .unwrap();
                    let new_inst: Instr = match inst {
                        Either::Left(LL::IsMatch(dst, s, _)) => {
                            if let Some(bs) = extract_anchored_literal(text) {
                                Either::Left(LL::StartsWithConst(*dst, *s, bs))
                            } else {
                                Either::Left(LL::IsMatchConst(*dst, *s, re))
                            }
                        }
                        Either::Left(LL::Match(dst, s, _)) => {
                            Either::Left(LL::MatchConst(*dst, *s, re))
                        }
                        Either::Left(LL::Sub(res, _, s, in_s)) => {
                            Either::Left(LL::SubConst(*res, re, *s, *in_s))
                        }
                        Either::Left(LL::GSub(res, _, s, in_s)) => {
                            Either::Left(LL::GSubConst(*res, re, *s, *in_s))
                        }
                        Either::Left(LL::GenSubDynamic(res, _, s, how, in_s)) => {
                            Either::Left(LL::GenSubConst(*res, re, *s, *how, *in_s))
                        }
                        Either::Left(LL::SplitInt(flds, to_split, arr, _)) => {
                            Either::Left(LL::SplitIntConst(*flds, *to_split, *arr, re))
                        }
                        Either::Left(LL::SplitStr(flds, to_split, arr, _)) => {
                            Either::Left(LL::SplitStrConst(*flds, *to_split, *arr, re))
                        }
                        Either::Left(LL::SplitSeps { re: folded, .. }) => {
                            *folded = Some(re);
                            continue;
                        }
                        _ => {
                            return err!(
                                "unexpected instruction during regex constant folding: {:?}",
                                inst
                            );
                        }
                    };
                    *inst = new_inst;
                }
            }
            if sca.cfg().fi_refs {
                strs.clear();
                if sca.fi_info(&mut strs) {
                    self.named_columns = Some(strs);
                }
            }
        }
        Ok(())
    }

    /// Compare string operands that cannot be strnums as plain strings, test the truth of strings
    /// that cannot be strnums by their emptiness alone, parse the arguments of strtonum() that
    /// cannot be strnums by their octal and hexadecimal prefixes, format (s)printf arguments
    /// that cannot be strnums as strings, report the typeof() of strings that cannot be
    /// strnums as "string", and asort() arrays whose values cannot be strnums as strings.
    fn refine_string_comparisons(&mut self, sna: &mut StrnumAnalysis) {
        use crate::bytecode::Accum;
        use runtime::compare::StrKind;
        let refine = |sna: &mut StrnumAnalysis, kind: &mut StrKind, reg: NumTy| {
            if *kind == StrKind::Strnum && !sna.may_be_strnum(reg) {
                *kind = if sna.may_be_uninit(reg) {
                    StrKind::MaybeUninit
                } else {
                    StrKind::Str
                };
            }
        };
        for frame in self.frames.iter_mut() {
            for bb in frame.cfg.node_weights_mut() {
                for stmt in bb.insts.iter_mut() {
                    match stmt {
                        Either::Left(LL::CmpStr {
                            l,
                            r,
                            l_kind,
                            r_kind,
                            ..
                        }) => {
                            refine(sna, l_kind, l.reflect().0);
                            refine(sna, r_kind, r.reflect().0);
                        }
                        Either::Left(LL::CmpStrNum { s, s_kind, .. }) => {
                            refine(sna, s_kind, s.reflect().0)
                        }
                        // A string that cannot be a strnum (a constant, a concatenation, the
                        // result of a string function) is true when it is not empty, as in
                        // POSIX: `if ("0")` and `if ($1 "")` are true. `l ?? r` tests a value
                        // marked as a strnum source, so it still treats "0" as missing.
                        Either::Left(LL::NotStr(_, s, strnum)) => {
                            if *strnum && !sna.may_be_strnum(s.reflect().0) {
                                *strnum = false;
                            }
                        }
                        Either::Left(LL::AwkStrtonum(_, text, strnum))
                        | Either::Left(LL::TypeOfString(_, text, strnum)) => {
                            let mut kind = if *strnum {
                                StrKind::Strnum
                            } else {
                                StrKind::Str
                            };
                            refine(sna, &mut kind, text.reflect().0);
                            *strnum = kind == StrKind::Strnum;
                        }
                        Either::Left(LL::Asort {
                            src,
                            src_ty,
                            strnum,
                            ..
                        }) => {
                            if *strnum && src_ty.val().ok() == Some(Ty::Str) {
                                *strnum = sna.map_may_have_strnums(*src, *src_ty);
                            }
                        }
                        Either::Left(LL::Printf { args, strnum, .. })
                        | Either::Left(LL::Sprintf { args, strnum, .. }) => {
                            for ((reg, _), strnum) in args.iter().zip(strnum.iter_mut()) {
                                let mut kind = if *strnum {
                                    StrKind::Strnum
                                } else {
                                    StrKind::Str
                                };
                                refine(sna, &mut kind, *reg);
                                *strnum = kind == StrKind::Strnum;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn mark_used_frames(&mut self) {
        use petgraph::visit::Dfs;
        for offset in self.main_offset.iter() {
            let mut dfs = Dfs::new(&self.callgraph, NodeIx::new(*offset));
            while let Some(ix) = dfs.next(&self.callgraph) {
                self.frames[ix.index()].is_called = true;
            }
        }
    }

    fn add_slots(&mut self) -> Result<()> {
        use cross_stage::compute_slots;
        let (begin, main_loop, end) = match self.main_offset {
            Stage::Main(_) => return Ok(()),
            Stage::Par {
                begin,
                main_loop,
                end,
            } => (begin, main_loop, end),
        };
        let global_refs = self.get_global_refs();
        let slots = compute_slots(&begin, &main_loop, &end, global_refs);
        let mut ctr = SlotCounter::default();

        // Begin stores the context of begin_stores
        if let Some(off) = begin {
            self.frames[off].store_slots(slots.begin_stores.iter().cloned(), &mut ctr)?;
        }
        if let Some(off) = main_loop {
            self.frames[off].load_slots(slots.begin_stores.iter().cloned(), &mut ctr)?;
            self.frames[off].store_slots(slots.loop_stores.iter().cloned(), &mut ctr)?;
        }
        if let Some(off) = end {
            self.frames[off].load_slots(slots.loop_stores.iter().cloned(), &mut ctr)?;
        }

        Ok(())
    }

    pub(crate) fn get_global_refs(&mut self) -> Vec<HashSet<(NumTy, Ty)>> {
        if let Some(globals) = &self.global_refs {
            return globals.clone();
        }
        let mut globals = vec![HashSet::new(); self.frames.len()];
        // First, accumulate all the local and global registers referenced in all the functions.
        // We need these for LLVM because relevant globals are passed as function parameters, and
        // locals need to be allocated explicitly at the top of each function.
        for (i, frame) in self.frames.iter().enumerate() {
            // Manually borrow fields so that  we do not mutably borrow all of `self` in the
            // closure.
            let stats = &self.regs.stats;
            let cg = &mut self.callgraph;
            let mut visit = |reg: NumTy, ty: Ty| {
                if reg == UNUSED {
                    return;
                }
                match stats.get_status(reg, ty) {
                    RegStatus::Global => {
                        cg.node_weight_mut(NodeIx::new(i))
                            .unwrap()
                            .insert((reg, ty));
                    }
                    RegStatus::Ret | RegStatus::Local => {}
                }
            };
            for bb in frame.cfg.raw_nodes() {
                for stmt in &bb.weight.insts {
                    accum(stmt, &mut visit);
                }
            }
            // Branch conditions are Int registers on the edges, e.g. `if (g)` on a global `g`.
            for cond in frame.cfg.edge_weights().flatten() {
                visit(*cond, Ty::Int);
            }
        }

        // We use a simple iterative fixed-point algorithm for computing which globals are
        // referenced by a given function. The globals we have found so far only list the globals
        // directly referenced by a function, but we need the ones referenced transitively by all
        // functions that a given function calls.
        //
        // TODO I think the traditional technique here is to use a bit set rather than a hash set.
        // That's probably the right choice here, because there won't be that many globals and
        // global references aren't likely to be sparse (which is the case where hash sets win).
        //
        // If this ever becomes a problem, that's the obvious optimization to make. Unions for
        // bitsets should be a good deal faster than for hash sets so long as the sets are
        // sufficiently dense.
        let mut wl = WorkList::default();
        wl.extend(0..self.frames.len());
        while let Some(frame) = wl.pop() {
            // All callees of a function inherit its globals.
            use petgraph::Direction;
            let frame_ix = NodeIx::new(frame);
            let mut walker = self
                .callgraph
                .neighbors_directed(frame_ix, Direction::Incoming)
                .detach();
            while let Some(callee) = walker.next_node(&self.callgraph) {
                if callee == frame_ix {
                    continue;
                }
                let (cur_globals, callee_globals) =
                    self.callgraph.index_twice_mut(frame_ix, callee);
                let mut added = false;
                for g in cur_globals.iter().cloned() {
                    added = callee_globals.insert(g) || added;
                }
                if added {
                    wl.insert(callee.index());
                }
            }
        }
        for (i, set) in globals.iter_mut().enumerate() {
            mem::swap(set, self.callgraph.node_weight_mut(NodeIx::new(i)).unwrap());
        }
        self.global_refs = Some(globals.clone());
        globals
    }
}

impl<'a, 'b> View<'a, 'b> {
    fn process_function(&mut self, func: &Function<'a, &'a str>) -> Result<()> {
        self.frame.entry = func.entry;
        self.frame.exit = func.exit;
        // Record registers for arguments. A parameter written in place by the body (the target
        // of `sub`/`gsub`) gets the type of what is written (a string) even when the caller
        // passes a number: the argument is then popped at the type it is passed with, into a
        // fresh register, and converted to the parameter's type on entry.
        let arg_tys = self.func_info[self.frame.cur_ident as usize]
            .arg_tys
            .clone();
        let mut conversions = SmallVec::<(u32, Ty, u32, Ty)>::new();
        for (i, arg) in func.args.iter().enumerate() {
            let (reg, ty) = self.reg_of_ident(&arg.id);
            match arg_tys.get(i).copied() {
                Some(arg_ty)
                    if arg_ty != ty
                        && reg != UNUSED
                        && matches!(arg_ty, Ty::Int | Ty::Float | Ty::Str)
                        && matches!(ty, Ty::Int | Ty::Float | Ty::Str) =>
                {
                    let tmp = self.regs.stats.reg_of_ty(arg_ty);
                    conversions.push((reg, ty, tmp, arg_ty));
                    self.frame.arg_regs.push(tmp);
                }
                _ => self.frame.arg_regs.push(reg),
            }
        }
        // Allocate basic blocks in CFG.
        for _ in 0..func.cfg.node_count() {
            self.frame.cfg.add_node(Default::default());
        }
        // Fill them in.
        for (i, n) in func.cfg.raw_nodes().iter().enumerate() {
            if i == func.entry.index() {
                for (dst, dst_ty, src, src_ty) in conversions.drain(..) {
                    self.convert(dst, dst_ty, src, src_ty)?;
                }
            }
            for stmt in n.weight.q.iter() {
                self.stmt(stmt)?;
            }
            let ix = NodeIx::new(i);
            let mut branches: SmallVec<petgraph::graph::EdgeIndex> = Default::default();
            let mut walker = func.cfg.neighbors(ix).detach();
            while let Some(e) = walker.next_edge(&func.cfg) {
                branches.push(e);
            }
            // We get branches back in reverse order.
            branches.reverse();
            for eix in branches.iter().cloned() {
                let transition = func.cfg.edge_weight(eix).unwrap();
                let edge = match &transition.0 {
                    Some(val) => {
                        let (mut reg, ty) = self.get_reg(val)?;
                        match ty {
                            Ty::Int => {}
                            Ty::Null => {
                                let dst = self.regs.stats.reg_of_ty(Ty::Int);
                                self.convert(dst, Ty::Int, reg, ty)?;
                                reg = dst;
                            }
                            Ty::Float => {
                                // A float is true unless it equals zero: 0.5 and NaN are true
                                // (truncating to an integer would make them false).
                                let zero = self.regs.stats.reg_of_ty(Ty::Float);
                                self.pushl(LL::StoreConstFloat(zero.into(), 0.0));
                                let is_zero = self.regs.stats.reg_of_ty(Ty::Int);
                                self.pushl(LL::EQFloat(is_zero.into(), reg.into(), zero.into()));
                                let dst = self.regs.stats.reg_of_ty(Ty::Int);
                                self.pushl(LL::Not(dst.into(), is_zero.into()));
                                reg = dst;
                            }
                            Ty::Str => {
                                // A string is true unless it is false as `!s` is (empty, or a
                                // strnum equal to zero; `refine_string_comparisons` drops the
                                // strnum test for strings that cannot be strnums).
                                let not = self.regs.stats.reg_of_ty(Ty::Int);
                                self.pushl(LL::NotStr(not.into(), reg.into(), true));
                                let dst = self.regs.stats.reg_of_ty(Ty::Int);
                                self.pushl(LL::Not(dst.into(), not.into()));
                                reg = dst;
                            }
                            _ => return err!("invalid type for branch: {:?} :: {:?}", val, ty),
                        }
                        Some(reg)
                    }
                    None => None,
                };
                let (src, dst) = func.cfg.edge_endpoints(eix).unwrap();
                self.frame.cfg.add_edge(src, dst, edge);
            }
            // In the interim, someone may have added some instructions to our basic block when
            // processing a Phi function. Merge in any of those changes.
            let cur_bb = self.frame.cfg.node_weight_mut(ix).unwrap();
            self.stream.insts.extend(cur_bb.insts.drain(..));
            self.stream.exit |= cur_bb.exit;
            mem::swap(cur_bb, self.stream);
        }
        Ok(())
    }

    // Get the register associated with a given identifier and assign a new one if it does not yet
    // have one.
    fn reg_of_ident(&mut self, id: &Ident) -> (u32, Ty) {
        let (reg, ty, _status) = self.reg_of_ident_status(id);
        (reg, ty)
    }

    fn reg_of_ident_status(&mut self, id: &Ident) -> (u32, Ty, RegStatus) {
        if is_unused(*id) {
            // We should not actually store into the "unused" identifier.
            // TODO: remove this once there's better test coverage and we use more unsafe code.
            return (UNUSED, Ty::Int, RegStatus::Local);
        }

        let ((res_reg, res_ty), status) = if id.is_global(self.local_globals) {
            match self.regs.globals.get(id) {
                Some(x) => (*x, RegStatus::Global),
                // Type inference only sees statements, so a global that is only read as a branch
                // condition (`if (DEBUG)`), and not assigned in any function that is called, has
                // no type and no register. It is always null.
                None => ((NULL_REG, Ty::Null), RegStatus::Local),
            }
        } else {
            match self.frame.locals.get(id) {
                Some(x) => (*x, RegStatus::Local),
                // In some degenerate cases, we'll run into an uninitialized local. These are
                // always null.
                None if id.sub == 0 => ((NULL_REG, Ty::Null), RegStatus::Local),
                None => panic!("uninitialized variable, malformed IR!"),
            }
        };
        (res_reg, res_ty, status)
    }

    fn pushl(&mut self, i: LL<'a>) {
        // NB: unlike pushr, this isn't the sole entrypoint for adding LLs to the stream. See also
        // the load_slots and store_slots functions.
        self.stream.insts.push_back(Either::Left(i))
    }

    fn pushr(&mut self, i: HighLevel) {
        if let HighLevel::Call { func_id, .. } = i {
            // We do not annotate the edges in the callgraph with call sites or anything, so we
            // only need one edge between each node.
            // NB we can only do this here because calls to pushr always have `stream` matching
            // `frame`. This is not true for pushl, where we swap the stream around in order to fix
            // up type conversions ahead of a Phi node.
            self.cg.update_edge(
                NodeIx::new(self.frame.cur_ident as usize),
                NodeIx::new(func_id as usize),
                (),
            );
        }
        self.stream.insts.push_back(Either::Right(i))
    }

    // Get the register associated with a value. For identifiers this has the same semantics as
    // reg_of_ident. For literals, a new register of the appropriate type is allocated.
    fn get_reg(&mut self, v: &PrimVal<'a>) -> Result<(u32, Ty)> {
        let (reg, ty, _status) = self.get_reg_status(v)?;
        Ok((reg, ty))
    }

    fn get_reg_status(&mut self, v: &PrimVal<'a>) -> Result<(u32, Ty, RegStatus)> {
        use RegStatus::*;
        match v {
            PrimVal::ILit(i) => {
                let nreg = self.regs.stats.new_reg(Ty::Int, Local);
                self.pushl(LL::StoreConstInt(nreg.into(), *i));
                Ok((nreg, Ty::Int, Local))
            }
            PrimVal::FLit(f) => {
                let nreg = self.regs.stats.new_reg(Ty::Float, Local);
                self.pushl(LL::StoreConstFloat(nreg.into(), *f));
                Ok((nreg, Ty::Float, Local))
            }
            PrimVal::StrLit(s) => {
                let nreg = self.regs.stats.new_reg(Ty::Str, Local);
                self.pushl(LL::StoreConstStr(nreg.into(), Str::from(*s).into()));
                Ok((nreg, Ty::Str, Local))
            }
            PrimVal::Var(v) => Ok(self.reg_of_ident_status(v)),
        }
    }

    fn ensure_ty(&mut self, reg: u32, from_ty: Ty, to_ty: Ty) -> Result<u32> {
        if from_ty == to_ty {
            return Ok(reg);
        }
        let new_reg = self.regs.stats.reg_of_ty(to_ty);
        self.convert(new_reg, to_ty, reg, from_ty)?;
        Ok(new_reg)
    }

    // Move src into dst at type Ty.
    fn mov(&mut self, dst_reg: u32, src_reg: u32, ty: Ty) -> Result<()> {
        if let Some(inst) = mov(dst_reg, src_reg, ty)? {
            self.pushl(inst);
        }
        Ok(())
    }

    fn convert(&mut self, dst_reg: u32, dst_ty: Ty, src_reg: u32, src_ty: Ty) -> Result<()> {
        use Ty::*;
        if dst_reg == UNUSED || src_reg == UNUSED {
            return Ok(());
        }
        if dst_reg == src_reg && dst_ty == src_ty {
            return Ok(());
        }

        let res = match (dst_ty, src_ty) {
            (Null, _) => return Ok(()),
            (Float, Null) => LL::StoreConstFloat(dst_reg.into(), Default::default()),
            (Int, Null) => LL::StoreConstInt(dst_reg.into(), Default::default()),
            (Str, Null) => LL::StoreConstStr(dst_reg.into(), runtime::Str::uninit().into()),
            // `try E else array` when `E` has no value.
            (dst, Null) if dst.is_array() => LL::AllocMap(dst, dst_reg),
            (Float, Int) => LL::IntToFloat(dst_reg.into(), src_reg.into()),
            (Str, Int) => LL::IntToStr(dst_reg.into(), src_reg.into()),

            (Int, Float) => LL::FloatToInt(dst_reg.into(), src_reg.into()),
            (Str, Float) => LL::FloatToStr(dst_reg.into(), src_reg.into()),

            (Int, Str) => LL::StrToInt(dst_reg.into(), src_reg.into()),
            (Float, Str) => LL::StrToFloat(dst_reg.into(), src_reg.into()),
            (dst, src) => {
                if dst == src {
                    return self.mov(dst_reg, src_reg, dst);
                }
                // Normally reported with the variable's name during type inference.
                if src.is_array() && !dst.is_array() {
                    return err!("attempt to use an array in a scalar context");
                }
                if dst.is_array() && !src.is_array() {
                    return err!("attempt to use a scalar value as an array");
                }
                // Normally reported during type inference, e.g. as arrays of different types
                // passed to the same function parameter.
                if dst.is_array() && src.is_array() {
                    return err!(
                        "cannot use an array of type {:?} where an array of type {:?} is expected",
                        src,
                        dst
                    );
                }
                return err!(
                    "invalid attempt to convert or move dst={:?} src={:?}",
                    dst,
                    src
                );
            }
        };
        self.pushl(res);
        Ok(())
    }

    // Store values into a register at a given type, converting if necessary.
    fn store(&mut self, dst_reg: u32, dst_ty: Ty, src: &PrimVal<'a>) -> Result<()> {
        // Storing a variable or literal has no side effects: nothing to do if the result is
        // unused (e.g. expression statements like `BEGIN{1}`).
        if dst_reg == UNUSED {
            return Ok(());
        }
        match src {
            PrimVal::Var(id) => {
                let (src_reg, src_ty) = self.reg_of_ident(id);
                self.convert(dst_reg, dst_ty, src_reg, src_ty)?;
            }
            PrimVal::ILit(i) => {
                if dst_ty == Ty::Int {
                    self.pushl(LL::StoreConstInt(dst_reg.into(), *i));
                } else {
                    let ir = self.regs.stats.reg_of_ty(Ty::Int);
                    self.pushl(LL::StoreConstInt(ir.into(), *i));
                    self.convert(dst_reg, dst_ty, ir, Ty::Int)?;
                }
            }
            PrimVal::FLit(f) => {
                if dst_ty == Ty::Float {
                    self.pushl(LL::StoreConstFloat(dst_reg.into(), *f));
                } else {
                    let ir = self.regs.stats.reg_of_ty(Ty::Float);
                    self.pushl(LL::StoreConstFloat(ir.into(), *f));
                    self.convert(dst_reg, dst_ty, ir, Ty::Float)?;
                }
            }
            PrimVal::StrLit(s) => {
                if dst_ty == Ty::Str {
                    self.pushl(LL::StoreConstStr(dst_reg.into(), Str::from(*s).into()));
                } else {
                    let ir = self.regs.stats.reg_of_ty(Ty::Str);
                    self.pushl(LL::StoreConstStr(ir.into(), Str::from(*s).into()));
                    self.convert(dst_reg, dst_ty, ir, Ty::Str)?;
                }
            }
        };
        Ok(())
    }

    // Generate bytecode for map lookups.
    fn load_map(
        &mut self,
        mut dst_reg: u32,
        dst_ty: Ty,
        arr_reg: u32,
        arr_ty: Ty,
        key: &PrimVal<'a>,
    ) -> Result<()> {
        if dst_reg == UNUSED {
            // Lookups for a map have side-effects!
            dst_reg = self.regs.stats.reg_of_ty(dst_ty);
        }
        // Convert `key` if necessary.
        let target_ty = arr_ty.key()?;
        let (mut key_reg, key_ty) = self.get_reg(key)?;
        if target_ty != key_ty {
            let inter = self.regs.stats.reg_of_ty(target_ty);
            self.convert(inter, target_ty, key_reg, key_ty)?;
            key_reg = inter;
        }

        // Determine if we will need to convert the result when storing the variable.
        let arr_val_ty = arr_ty.val()?;
        let load_reg = if dst_ty == arr_val_ty {
            dst_reg
        } else {
            self.regs.stats.reg_of_ty(arr_val_ty)
        };

        // Emit the corresponding instruction.
        use Ty::*;
        match arr_ty {
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => self
                .pushl(LL::Lookup {
                    map_ty: arr_ty,
                    dst: load_reg,
                    map: arr_reg,
                    key: key_reg,
                }),
            Null | Int | Float | Str | IterInt | IterStr => {
                return err!("[load_map] expected map type, found {:?}", arr_ty);
            }
        };
        // Convert the result: note that if we had load_reg == dst_reg, then this is a noop.
        self.convert(dst_reg, dst_ty, load_reg, arr_val_ty)
    }

    fn builtin(
        &mut self,
        dst_reg: u32,
        dst_ty: Ty,
        bf: &builtins::Function,
        args: &cfg::SmallVec<PrimVal<'a>>,
    ) -> Result<()> {
        use crate::ast::{Binop::*, Unop::*};
        use builtins::Function::*;

        // Compile the argument values
        let mut args_regs = cfg::SmallVec::with_capacity(args.len());
        let mut args_tys = cfg::SmallVec::with_capacity(args.len());
        for arg in args.iter() {
            let (reg, ty) = self.get_reg(arg)?;
            args_regs.push(reg);
            args_tys.push(ty);
        }

        // Now, perform any necessary conversions if input types do not match the argument types.
        let mut conv_regs: cfg::SmallVec<_> = smallvec![UNUSED; args.len()];
        let (conv_tys, res_ty) = bf.type_sig(&args_tys[..])?;

        for (arg_ix, (areg, (aty, (creg, cty)))) in args_regs
            .iter()
            .cloned()
            .zip(
                args_tys
                    .iter()
                    .cloned()
                    .zip(conv_regs.iter_mut().zip(conv_tys.iter().cloned())),
            )
            .enumerate()
        {
            if aty == cty {
                *creg = areg;
            } else if matches!(bf, IntFunc(_)) && matches!(aty, Ty::Float | Ty::Str) {
                // Bitwise builtins take the bit pattern of their arguments, not the saturated
                // integer value (so `and(2^63, 1)` is 0, not `i64::MAX & 1`).
                let freg = if aty == Ty::Float {
                    areg
                } else {
                    let freg = self.regs.stats.reg_of_ty(Ty::Float);
                    self.convert(freg, Ty::Float, areg, aty)?;
                    freg
                };
                let reg = self.regs.stats.reg_of_ty(cty);
                self.pushl(LL::FloatToBits(reg.into(), freg.into()));
                *creg = reg;
            } else if aty == Ty::Float && cty == Ty::Str && bf.exact_str_arg(arg_ix) {
                // Data (`dec_*` decimal text, `df_*` values, ...): a float argument becomes its
                // shortest round-trip form, not CONVFMT's `%.6g` (`dec_add(1234567.89, 0)` is
                // "1234567.89").
                let reg = self.regs.stats.reg_of_ty(cty);
                self.pushl(LL::FloatToStrExact(reg.into(), areg.into()));
                *creg = reg;
            } else if bf.converts_array_arg(aty, cty) {
                // An array of numbers read as an array of strings (the database parameters,
                // `df_from_array`, which do not change it): a copy with the numbers as exact text.
                let reg = self.regs.stats.reg_of_ty(cty);
                match (aty, cty) {
                    (Ty::MapIntInt, Ty::MapIntStr) => {
                        self.pushl(LL::MapIntIntToStrs(reg.into(), areg.into()))
                    }
                    (Ty::MapIntFloat, Ty::MapIntStr) => {
                        self.pushl(LL::MapIntFloatToStrs(reg.into(), areg.into()))
                    }
                    (Ty::MapStrInt, Ty::MapStrStr) => {
                        self.pushl(LL::MapStrIntToStrs(reg.into(), areg.into()))
                    }
                    (Ty::MapStrFloat, Ty::MapStrStr) => {
                        self.pushl(LL::MapStrFloatToStrs(reg.into(), areg.into()))
                    }
                    _ => return err!("cannot pass a {:?} where a {:?} is expected", aty, cty),
                }
                *creg = reg;
            } else {
                let reg = self.regs.stats.reg_of_ty(cty);

                self.convert(reg, cty, areg, aty)?;
                *creg = reg;
            }
        }

        let mut res_reg = if dst_ty == res_ty {
            dst_reg
        } else {
            self.regs.stats.reg_of_ty(res_ty)
        };

        // Helper macro for generating code for binary operators
        macro_rules! gen_op {
            ($op:tt, $([$ty:tt, $inst:tt]),* ) => {
                match conv_tys[0] {
                    // TODO implement better handling of "NULL" and get rid of hacks like this.
                    $( Ty::$ty  => if res_reg != UNUSED {
                        self.pushl(LL::$inst(res_reg.into(),
                                        conv_regs[0].into(),
                                        conv_regs[1].into()));
                    }, )*
                    _ => return err!("unexpected operands for {}", stringify!($op)),
                }
            }
        }

        // This match has grown into a bit of a cludge. It maps a (now typed) invocation of a
        // builtin function at the cfg-level to a bytecode instruction. Most of it is pretty
        // mechanical. One subtlety to watch out for is the role of res_reg. reg_reg may be unused,
        // and we are careful not to leak any unused registers into the final bytecode. How to we
        // handle an unused result register? It depends:
        //
        // 1. If the instruction has no side-effects, we just discard the instruction.
        // 2. If the instruction has side-effects, then we allocate a fresh register and use it.
        //    There are more sophisticated ways to handle this (i.e. reusing "placeholder
        //    registers" within a function), but for now we are keeping things simple.

        match bf {
            // These have no side effects: drop them when the result is unused (`!x;`).
            Unop(Column) | Unop(Not) | Unop(Neg) | Unop(Pos) if res_reg == UNUSED => {}
            Unop(Column) => self.pushl(LL::GetColumn(res_reg.into(), conv_regs[0].into())),
            Unop(Not) => match conv_tys[0] {
                // Treated as a strnum (a string that looks like a zero is false) unless
                // `refine_string_comparisons` finds it cannot be one: `!"0"` is 0.
                Ty::Str => self.pushl(LL::NotStr(res_reg.into(), conv_regs[0].into(), true)),
                // !x for a float is x == 0: !0.25 is 0, not !int(0.25).
                Ty::Float => {
                    let zero = self.regs.stats.reg_of_ty(Ty::Float);
                    self.pushl(LL::StoreConstFloat(zero.into(), 0.0));
                    self.pushl(LL::EQFloat(
                        res_reg.into(),
                        conv_regs[0].into(),
                        zero.into(),
                    ))
                }
                _ => {
                    debug_assert_eq!(conv_tys[0], Ty::Int);
                    self.pushl(LL::Not(res_reg.into(), conv_regs[0].into()))
                }
            },
            Unop(Neg) => self.pushl(if conv_tys[0] == Ty::Float {
                LL::NegFloat(res_reg.into(), conv_regs[0].into())
            } else {
                LL::NegInt(res_reg.into(), conv_regs[0].into())
            }),
            Unop(Pos) => self.mov(res_reg, conv_regs[0], conv_tys[0])?,
            Binop(Plus) => gen_op!(Plus, [Float, AddFloat], [Int, AddInt]),
            Binop(Minus) => gen_op!(Minus, [Float, MinusFloat], [Int, MinusInt]),
            Binop(Mult) => gen_op!(Minus, [Float, MulFloat], [Int, MulInt]),
            Binop(Div) => gen_op!(Div, [Float, Div]),
            Binop(Pow) => gen_op!(Pow, [Float, Pow]),
            Binop(Mod) => gen_op!(Mod, [Float, ModFloat], [Int, ModInt]),
            Binop(Concat) if conv_regs.len() > 2 => {
                if res_reg != UNUSED {
                    let args = conv_regs.iter().map(|r| (*r).into()).collect();
                    self.pushl(LL::ConcatN(res_reg.into(), args));
                }
            }
            Binop(Concat) => gen_op!(Concat, [Str, Concat]),
            Binop(IsMatch) => gen_op!(IsMatch, [Str, IsMatch]),
            // Comparisons with a string operand follow awk's strnum rules. Strings start out as
            // possible strnums; `run_analyses` refines this with the strnum analysis.
            Binop(LT) | Binop(GT) | Binop(LTE) | Binop(GTE) | Binop(EQ)
                if conv_tys[0] == Ty::Str || conv_tys[1] == Ty::Str =>
            {
                use runtime::compare::{CmpOp, StrKind};
                if res_reg != UNUSED {
                    let op = match bf {
                        Binop(LT) => CmpOp::Lt,
                        Binop(GT) => CmpOp::Gt,
                        Binop(LTE) => CmpOp::Lte,
                        Binop(GTE) => CmpOp::Gte,
                        _ => CmpOp::Eq,
                    };
                    let kind = |ty: Ty| {
                        if ty == Ty::Null {
                            StrKind::Uninit
                        } else {
                            StrKind::Strnum
                        }
                    };
                    self.pushl(match (conv_tys[0], conv_tys[1]) {
                        (Ty::Str, Ty::Str) => LL::CmpStr {
                            op,
                            dst: res_reg.into(),
                            l: conv_regs[0].into(),
                            r: conv_regs[1].into(),
                            l_kind: kind(args_tys[0]),
                            r_kind: kind(args_tys[1]),
                        },
                        (Ty::Str, _) => LL::CmpStrNum {
                            op,
                            dst: res_reg.into(),
                            s: conv_regs[0].into(),
                            n: conv_regs[1].into(),
                            s_kind: kind(args_tys[0]),
                            str_on_right: false,
                        },
                        (_, _) => LL::CmpStrNum {
                            op,
                            dst: res_reg.into(),
                            s: conv_regs[1].into(),
                            n: conv_regs[0].into(),
                            s_kind: kind(args_tys[1]),
                            str_on_right: true,
                        },
                    });
                }
            }
            Binop(LT) => gen_op!(LT, [Float, LTFloat], [Int, LTInt], [Str, LTStr]),
            Binop(GT) => gen_op!(GT, [Float, GTFloat], [Int, GTInt], [Str, GTStr]),
            Binop(LTE) => gen_op!(LTE, [Float, LTEFloat], [Int, LTEInt], [Str, LTEStr]),
            Binop(GTE) => gen_op!(GTE, [Float, GTEFloat], [Int, GTEInt], [Str, GTEStr]),
            Binop(EQ) => gen_op!(EQ, [Float, EQFloat], [Int, EQInt], [Str, EQStr]),
            FloatFunc(ff) => {
                if res_reg != UNUSED {
                    match ff.arity() {
                        1 => self.pushl(LL::Float1(*ff, res_reg.into(), conv_regs[0].into())),
                        2 => self.pushl(LL::Float2(
                            *ff,
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        a => {
                            return err!(
                                "only known float functions have arity 1 and 2, but this one has arity {}",
                                a
                            );
                        }
                    }
                }
            }
            // Bitwise functions fail on negative values, so they run even when their result is
            // unused.
            IntFunc(bw) => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                match bw.arity() {
                    1 => self.pushl(LL::Int1(*bw, res_reg.into(), conv_regs[0].into())),
                    2 => self.pushl(LL::Int2(
                        *bw,
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    )),
                    a => {
                        return err!(
                            "only known float functions have arity 1 and 2, but this one has arity {}",
                            a
                        );
                    }
                }
            }
            // match() sets RSTART and RLENGTH, so it runs even when its result is unused.
            Match => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                gen_op!(Match, [Str, Match])
            }
            MatchArr => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(if conv_tys[2] == Ty::MapStrStr {
                    LL::MatchArrStr(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                        conv_regs[3].into(),
                    )
                } else {
                    return err!("invalid input types to match: {:?}", &conv_tys[..]);
                })
            }
            SubstrIndex => gen_op!(SubstrIndex, [Str, SubstrIndex]),
            SubstrLastIndex => gen_op!(SubstrLastIndex, [Str, SubstrLastIndex]),
            Contains => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::MapIntInt
                        | Ty::MapIntStr
                        | Ty::MapIntFloat
                        | Ty::MapStrInt
                        | Ty::MapStrStr
                        | Ty::MapStrFloat => self.pushl(LL::Contains {
                            map_ty: conv_tys[0],
                            dst: res_reg,
                            map: conv_regs[0],
                            key: conv_regs[1],
                        }),
                        Ty::Null | Ty::Int | Ty::Float | Ty::Str | Ty::IterInt | Ty::IterStr => {
                            return err!("unexpected non-map type for Contains: {:?}", conv_tys[0]);
                        }
                    }
                }
            }
            UpdateUsedFields => self.pushl(LL::UpdateUsedFields()),
            SetFI => self.pushl(LL::SetFI(conv_regs[0].into(), conv_regs[1].into())),
            System => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::RunCmd(res_reg.into(), conv_regs[0].into()))
            }
            System2 => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::RunCmd2(res_reg.into(), conv_regs[0].into()))
            }
            Exit => self.pushl(LL::Exit(conv_regs[0].into())),
            SetExit => self.pushl(LL::SetExit(conv_regs[0].into(), conv_regs[1].into())),
            Exiting => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Exiting(res_reg.into()))
            }
            TryScope => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::TryScope(res_reg.into(), conv_regs[0].into()))
            }
            TryElse if !conv_tys[1].is_array() && res_ty.is_array() => {
                if res_reg != UNUSED {
                    self.pushl(LL::AllocMap(res_ty, res_reg))
                }
            }
            TryElse => self.mov(res_reg, conv_regs[1], res_ty)?,
            ReadErr => {
                if res_reg != UNUSED {
                    self.pushl(LL::ReadErr(
                        res_reg.into(),
                        conv_regs[0].into(),
                        /*is_file=*/ true,
                    ))
                }
            }
            ReadErrCmd => {
                if res_reg != UNUSED {
                    self.pushl(LL::ReadErr(
                        res_reg.into(),
                        conv_regs[0].into(),
                        /*is_file=*/ false,
                    ))
                }
            }
            Nextline => self.pushl(LL::NextLine(
                res_reg.into(),
                conv_regs[0].into(),
                /*is_file=*/ true,
            )),
            NextlineCmd => self.pushl(LL::NextLine(
                res_reg.into(),
                conv_regs[0].into(),
                /*is_file=*/ false,
            )),
            ReadErrStdin => {
                if res_reg != UNUSED {
                    self.pushl(LL::ReadErrStdin(res_reg.into()))
                }
            }
            NextlineStdin => self.pushl(LL::NextLineStdin(res_reg.into())),
            ReadLineStdinFused => self.pushl(LL::NextLineStdinFused()),
            NextFile => self.pushl(LL::NextFile()),
            Setcol => self.pushl(LL::SetColumn(conv_regs[0].into(), conv_regs[1].into())),
            Sub => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Sub(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            GSub => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::GSub(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            GenSub => {
                if res_reg != UNUSED {
                    // TODO: emit specialized versions of GenSub (how to inspect constants?)
                    self.pushl(LL::GenSubDynamic(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                        conv_regs[3].into(),
                    ));
                }
            }
            EscapeCSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::EscapeCSV(res_reg.into(), conv_regs[0].into()))
                }
            }
            EscapeTSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::EscapeTSV(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToUpper => {
                if res_reg != UNUSED {
                    self.pushl(LL::ToUpperAscii(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToLower => {
                if res_reg != UNUSED {
                    self.pushl(LL::ToLowerAscii(res_reg.into(), conv_regs[0].into()))
                }
            }
            Substr => {
                if res_reg != UNUSED {
                    self.pushl(LL::Substr(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            LastPart => {
                if res_reg != UNUSED {
                    self.pushl(LL::LastPart(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            CharAt => {
                if res_reg != UNUSED {
                    self.pushl(LL::CharAt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Chars => {
                if res_reg != UNUSED {
                    self.pushl(LL::Chars(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToInt => match conv_tys[0] {
                Ty::Float | Ty::Str => {
                    if res_reg != UNUSED {
                        self.convert(res_reg, Ty::Float, conv_regs[0], conv_tys[0])?;
                        self.pushl(LL::Float1(
                            builtins::FloatFunc::Trunc,
                            res_reg.into(),
                            res_reg.into(),
                        ));
                    }
                }
                _ => self.convert(res_reg, Ty::Int, conv_regs[0], conv_tys[0])?,
            },
            HexToInt => {
                if res_reg != UNUSED {
                    self.pushl(LL::HexStrToInt(res_reg.into(), conv_regs[0].into()))
                }
            }
            Rand => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Rand(res_reg.into()))
            }
            Srand => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Srand(res_reg.into(), conv_regs[0].into()))
            }
            ReseedRng => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::ReseedRng(res_reg.into()))
            }
            Split => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(if conv_tys[1] == Ty::MapIntStr {
                    LL::SplitInt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    )
                } else if conv_tys[1] == Ty::MapStrStr {
                    LL::SplitStr(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    )
                } else {
                    return err!("invalid input types to split: {:?}", &conv_tys[..]);
                })
            }
            SplitSeps | PatSplit => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::SplitSeps {
                    res: res_reg.into(),
                    to_split: conv_regs[0].into(),
                    arr_ty: conv_tys[1],
                    arr: conv_regs[1],
                    pat: conv_regs[2].into(),
                    seps_ty: conv_tys[3],
                    seps: conv_regs[3],
                    patsplit: *bf == PatSplit,
                    re: None,
                })
            }
            Strlen => {
                if res_reg != UNUSED {
                    self.pushl(LL::Strlen(res_reg.into(), conv_regs[0].into()))
                }
            }
            Length => {
                if res_reg != UNUSED {
                    self.pushl(match conv_tys[0] {
                        Ty::Null => LL::StoreConstInt(res_reg.into(), 0),
                        Ty::MapIntInt
                        | Ty::MapIntStr
                        | Ty::MapIntFloat
                        | Ty::MapStrInt
                        | Ty::MapStrStr
                        | Ty::MapStrFloat => LL::Len {
                            map_ty: conv_tys[0],
                            map: conv_regs[0],
                            dst: res_reg,
                        },
                        Ty::Str => LL::LenStr(res_reg.into(), conv_regs[0].into()),
                        _ => return err!("invalid input type for length: {:?}", &conv_tys[..]),
                    })
                }
            }
            Delete => match &conv_tys[0] {
                Ty::MapIntInt
                | Ty::MapIntStr
                | Ty::MapIntFloat
                | Ty::MapStrInt
                | Ty::MapStrStr
                | Ty::MapStrFloat => self.pushl(LL::Delete {
                    map_ty: conv_tys[0],
                    map: conv_regs[0],
                    key: conv_regs[1],
                }),
                _ => return err!("incorrect parameter types for Delete: {:?}", &conv_tys[..]),
            },
            IncMap => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                // A map holding strings (e.g. `a[k] = "x"; a[k]++`, or `a[k] = $1; a[k]++`) is
                // incremented in place, as a number converted back to a string. Its new value is
                // a string, converted to the numeric result type below.
                let str_vals = conv_tys[0].is_array()
                    && conv_tys[0].val()? == Ty::Str
                    && matches!(res_ty, Ty::Int | Ty::Float);
                if !conv_tys[0].is_array()
                    || (conv_tys[0].val()? != res_ty && !str_vals)
                    || conv_tys[0].key()? != conv_tys[1]
                {
                    return err!(
                        "IncMap called with malformed types: {:?} => {:?}",
                        &conv_tys[..],
                        dst_ty
                    );
                }
                let (mut by_reg, mut by_ty) = (conv_regs[2], conv_tys[2]);
                if str_vals && by_ty == Ty::Int {
                    // "1.5" + 1 is 2.5: add in floating point rather than truncating the string.
                    let reg = self.regs.stats.reg_of_ty(Ty::Float);
                    self.convert(reg, Ty::Float, by_reg, by_ty)?;
                    (by_reg, by_ty) = (reg, Ty::Float);
                }
                let inc_dst = if str_vals {
                    self.regs.stats.reg_of_ty(Ty::Str)
                } else {
                    res_reg
                };
                self.pushl(match by_ty {
                    Ty::Int => LL::IncInt {
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                        key: conv_regs[1],
                        by: by_reg.into(),
                        dst: inc_dst,
                    },
                    Ty::Float => LL::IncFloat {
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                        key: conv_regs[1],
                        by: by_reg.into(),
                        dst: inc_dst,
                    },
                    _ => {
                        return err!(
                            "Incrementing map with non-numeric type: {:?}",
                            &conv_tys[..]
                        );
                    }
                });
                if str_vals {
                    self.convert(res_reg, res_ty, inc_dst, Ty::Str)?;
                }
            }
            Clear => {
                if conv_tys[0].is_array() {
                    self.pushl(LL::Clear {
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                    })
                } else {
                    return err!("incorrect parameter types for Clear: {:?}", &conv_tys[..]);
                }
            }
            ToFloat => {
                if res_reg != UNUSED {
                    self.mov(res_reg, conv_regs[0], Ty::Float)?;
                }
            }
            OfmtStr => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::Float => {
                            self.pushl(LL::FloatToStrOfmt(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::Int => self.pushl(LL::IntToStr(res_reg.into(), conv_regs[0].into())),
                        _ => self.mov(res_reg, conv_regs[0], Ty::Str)?,
                    }
                }
            }
            ExactStr => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::Float => {
                            self.pushl(LL::FloatToStrExact(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::Int => self.pushl(LL::IntToStr(res_reg.into(), conv_regs[0].into())),
                        _ => self.mov(res_reg, conv_regs[0], Ty::Str)?,
                    }
                }
            }
            Strnum => {
                if res_reg != UNUSED {
                    self.mov(res_reg, conv_regs[0], Ty::Str)?;
                    self.frame.strnum_sources.push(res_reg);
                }
            }
            Close => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Close(res_reg.into(), conv_regs[0].into()));
            }
            Fflush => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Fflush(res_reg.into(), conv_regs[0].into()));
            }
            JoinCSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::JoinCSV(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Uuid => {
                if res_reg != UNUSED {
                    self.pushl(LL::Uuid(res_reg.into(), conv_regs[0].into()))
                }
            }
            SnowFlake => {
                if res_reg != UNUSED {
                    self.pushl(LL::SnowFlake(res_reg.into(), conv_regs[0].into()))
                }
            }
            Ulid => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Ulid(res_reg.into()))
            }
            Tsid => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Tsid(res_reg.into()))
            }
            LocalIp => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::LocalIp(res_reg.into()))
            }
            Whoami => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Whoami(res_reg.into()))
            }
            Version => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Version(res_reg.into()))
            }
            Os => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Os(res_reg.into()))
            }
            OsFamily => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::OsFamily(res_reg.into()))
            }
            Arch => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Arch(res_reg.into()))
            }
            Pwd => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Pwd(res_reg.into()))
            }
            UserHome => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::UserHome(res_reg.into()))
            }
            GetEnv => {
                if res_reg != UNUSED {
                    self.pushl(LL::GetEnv(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Encode => {
                if res_reg != UNUSED {
                    self.pushl(LL::Encode(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Decode => {
                if res_reg != UNUSED {
                    self.pushl(LL::Decode(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Digest => {
                if res_reg != UNUSED {
                    self.pushl(LL::Digest(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Hmac => {
                if res_reg != UNUSED {
                    self.pushl(LL::Hmac(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Jwt => {
                if res_reg != UNUSED {
                    self.pushl(LL::Jwt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Dejwt => {
                if res_reg != UNUSED {
                    self.pushl(LL::Dejwt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Encrypt => {
                if res_reg != UNUSED {
                    self.pushl(LL::Encrypt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Decrypt => {
                if res_reg != UNUSED {
                    self.pushl(LL::Decrypt(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Strftime => {
                if res_reg != UNUSED {
                    self.pushl(LL::Strftime(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                        conv_regs[3].into(),
                    ))
                }
            }
            Trim => {
                if res_reg != UNUSED {
                    self.pushl(LL::Trim(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Escape => {
                if res_reg != UNUSED {
                    self.pushl(LL::Escape(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Color => {
                if res_reg != UNUSED {
                    self.pushl(LL::Color(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Truncate => {
                if res_reg != UNUSED {
                    self.pushl(LL::Truncate(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Parse => {
                if res_reg != UNUSED {
                    self.pushl(LL::Parse(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            RegexParse => {
                if res_reg != UNUSED {
                    self.pushl(LL::RegexParse(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Strtonum => {
                if res_reg != UNUSED {
                    self.pushl(LL::Strtonum(res_reg.into(), conv_regs[0].into()))
                }
            }
            // The argument may be a strnum; `refine_string_comparisons` clears the flag when the
            // strnum analysis shows it is not.
            AwkStrtonum => {
                if res_reg != UNUSED {
                    self.pushl(LL::AwkStrtonum(res_reg.into(), conv_regs[0].into(), true))
                }
            }
            FormatBytes => {
                if res_reg != UNUSED {
                    self.pushl(LL::FormatBytes(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToBytes => {
                if res_reg != UNUSED {
                    self.pushl(LL::ToBytes(res_reg.into(), conv_regs[0].into()))
                }
            }
            StartsWith => {
                if res_reg != UNUSED {
                    self.pushl(LL::StartsWith(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            EndsWith => {
                if res_reg != UNUSED {
                    self.pushl(LL::EndsWith(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            TextContains => {
                if res_reg != UNUSED {
                    self.pushl(LL::TextContains(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            EqIgnoreCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::EqIgnoreCase(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Capitalize => {
                if res_reg != UNUSED {
                    self.pushl(LL::Capitalize(res_reg.into(), conv_regs[0].into()))
                }
            }
            UnCapitalize => {
                if res_reg != UNUSED {
                    self.pushl(LL::UnCapitalize(res_reg.into(), conv_regs[0].into()))
                }
            }
            CamelCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::CamelCase(res_reg.into(), conv_regs[0].into()))
                }
            }
            KebabCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::KebabCase(res_reg.into(), conv_regs[0].into()))
                }
            }
            SnakeCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::SnakeCase(res_reg.into(), conv_regs[0].into()))
                }
            }
            TitleCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::TitleCase(res_reg.into(), conv_regs[0].into()))
                }
            }
            PascalCase => {
                if res_reg != UNUSED {
                    self.pushl(LL::PascalCase(res_reg.into(), conv_regs[0].into()))
                }
            }
            Figlet => {
                if res_reg != UNUSED {
                    self.pushl(LL::Figlet(res_reg.into(), conv_regs[0].into()))
                }
            }
            PadLeft => {
                if res_reg != UNUSED {
                    self.pushl(LL::PadLeft(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            PadRight => {
                if res_reg != UNUSED {
                    self.pushl(LL::PadRight(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            PadBoth => {
                if res_reg != UNUSED {
                    self.pushl(LL::PadBoth(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            StrCmp => {
                if res_reg != UNUSED {
                    self.pushl(LL::StrCmp(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Similar => {
                if res_reg != UNUSED {
                    self.pushl(LL::Similar(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Mask => {
                if res_reg != UNUSED {
                    self.pushl(LL::Mask(res_reg.into(), conv_regs[0].into()))
                }
            }
            Repeat => {
                if res_reg != UNUSED {
                    self.pushl(LL::Repeat(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Wrap => {
                if res_reg != UNUSED {
                    self.pushl(LL::Wrap(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            DefaultIfEmpty => {
                if res_reg != UNUSED {
                    self.pushl(LL::DefaultIfEmpty(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            AppendIfMissing => {
                if res_reg != UNUSED {
                    self.pushl(LL::AppendIfMissing(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            PrependIfMissing => {
                if res_reg != UNUSED {
                    self.pushl(LL::PrependIfMissing(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            RemoveIfEnd => {
                if res_reg != UNUSED {
                    self.pushl(LL::RemoveIfEnd(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            RemoveIfBegin => {
                if res_reg != UNUSED {
                    self.pushl(LL::RemoveIfBegin(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            Quote => {
                if res_reg != UNUSED {
                    self.pushl(LL::Quote(res_reg.into(), conv_regs[0].into()))
                }
            }
            DoubleQuote => {
                if res_reg != UNUSED {
                    self.pushl(LL::DoubleQuote(res_reg.into(), conv_regs[0].into()))
                }
            }
            Words => {
                if res_reg != UNUSED {
                    self.pushl(LL::Words(res_reg.into(), conv_regs[0].into()))
                }
            }
            Lines => {
                if res_reg != UNUSED {
                    self.pushl(LL::Lines(res_reg.into(), conv_regs[0].into()))
                }
            }
            Mktime => {
                if res_reg != UNUSED {
                    self.pushl(LL::Mktime(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Duration => {
                if res_reg != UNUSED {
                    self.pushl(LL::Duration(res_reg.into(), conv_regs[0].into()))
                }
            }
            Strptime => {
                if res_reg != UNUSED {
                    self.pushl(LL::Strptime(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            UuidExtractTimestamp => {
                if res_reg != UNUSED {
                    self.pushl(LL::UuidExtractTimestamp(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            DateAdd => {
                if res_reg != UNUSED {
                    self.pushl(if conv_tys[0] == Ty::Str {
                        LL::DateAddStr(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                            conv_regs[2].into(),
                        )
                    } else {
                        LL::DateAdd(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                            conv_regs[2].into(),
                        )
                    })
                }
            }
            DateDiff => {
                if res_reg != UNUSED {
                    self.pushl(if conv_tys[1] == Ty::Str {
                        LL::DateDiffStr(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                            conv_regs[2].into(),
                        )
                    } else {
                        LL::DateDiff(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                            conv_regs[2].into(),
                        )
                    })
                }
            }
            DateTrunc => {
                if res_reg != UNUSED {
                    self.pushl(if conv_tys[1] == Ty::Str {
                        LL::DateTruncStr(res_reg.into(), conv_regs[0].into(), conv_regs[1].into())
                    } else {
                        LL::DateTrunc(res_reg.into(), conv_regs[0].into(), conv_regs[1].into())
                    })
                }
            }
            ToIso8601 => {
                if res_reg != UNUSED {
                    self.pushl(if conv_tys[0] == Ty::Str {
                        LL::ToIso8601Str(res_reg.into(), conv_regs[0].into())
                    } else {
                        LL::ToIso8601(res_reg.into(), conv_regs[0].into())
                    })
                }
            }
            MkBool => {
                if res_reg != UNUSED {
                    self.pushl(LL::MkBool(res_reg.into(), conv_regs[0].into()))
                }
            }
            MkPassword => {
                if res_reg != UNUSED {
                    self.pushl(LL::MkPassword(res_reg.into(), conv_regs[0].into()))
                }
            }
            Systime => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Systime(res_reg.into()))
            }
            SystimeMs => {
                if res_reg != UNUSED {
                    self.pushl(LL::SystimeMs(res_reg.into()))
                }
            }
            Pi => return err!("{} should have been replaced by its value", bf),
            Text(op) => {
                if res_reg != UNUSED {
                    self.pushl(LL::Text(
                        *op,
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Ord => {
                if res_reg != UNUSED {
                    self.pushl(LL::Ord(res_reg.into(), conv_regs[0].into()))
                }
            }
            Bar => {
                if res_reg != UNUSED {
                    self.pushl(LL::Bar(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                        conv_regs[3].into(),
                    ))
                }
            }
            Fend => {
                if res_reg != UNUSED {
                    self.pushl(LL::Fend(res_reg.into(), conv_regs[0].into()))
                }
            }
            Decimal(op) => {
                if res_reg != UNUSED {
                    self.pushl(LL::Decimal(
                        *op,
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                        conv_regs[3].into(),
                    ))
                }
            }
            DecCmp => {
                if res_reg != UNUSED {
                    self.pushl(LL::DecCmp(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            // DataFrame functions read and change the tables of the registry: they are always
            // called, even when the result is unused (`df_append(d, $1)`).
            Df(op) => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                let args = conv_regs.iter().map(|r| (*r).into()).collect();
                if op.returns_int() {
                    self.pushl(LL::DfInt(*op, res_reg.into(), args))
                } else {
                    self.pushl(LL::DfStr(*op, res_reg.into(), args))
                }
            }
            DfColumns => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::DfColumns(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                ))
            }
            DfCol | DfRow => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(if *bf == DfCol {
                    LL::DfCol(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    )
                } else {
                    LL::DfRow(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    )
                })
            }
            DfToMap => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::DfToMap(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                    conv_regs[3].into(),
                ))
            }
            DfFromArray => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::DfFromArray(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                ))
            }
            Eval => {
                if res_reg != UNUSED {
                    match conv_tys[1] {
                        Ty::MapStrInt => self.pushl(LL::MapStrIntEval(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        Ty::MapStrFloat => self.pushl(LL::MapStrFloatEval(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        Ty::MapStrStr => self.pushl(LL::MapStrStrEval(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        Ty::Int | Ty::Null => {
                            self.pushl(LL::Eval(res_reg.into(), conv_regs[0].into()))
                        }
                        _ => {
                            return err!(
                                "eval only support MapStrInt, MapStrFloat, MapStrStr called with malformed types: {:?} => {:?}",
                                &conv_tys[..],
                                dst_ty
                            );
                        }
                    }
                }
            }
            Url => {
                if res_reg != UNUSED {
                    self.pushl(LL::Url(res_reg.into(), conv_regs[0].into()))
                }
            }
            Pairs => {
                if res_reg != UNUSED {
                    self.pushl(LL::Pairs(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Grok => {
                if res_reg != UNUSED {
                    self.pushl(LL::Grok(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Record => {
                if res_reg != UNUSED {
                    self.pushl(LL::Record(res_reg.into(), conv_regs[0].into()))
                }
            }
            Message => {
                if res_reg != UNUSED {
                    self.pushl(LL::Message(res_reg.into(), conv_regs[0].into()))
                }
            }
            SemVer => {
                if res_reg != UNUSED {
                    self.pushl(LL::SemVer(res_reg.into(), conv_regs[0].into()))
                }
            }
            Path => {
                if res_reg != UNUSED {
                    self.pushl(LL::Path(res_reg.into(), conv_regs[0].into()))
                }
            }
            DataUrl => {
                if res_reg != UNUSED {
                    self.pushl(LL::DataUrl(res_reg.into(), conv_regs[0].into()))
                }
            }
            DateTime => {
                if res_reg != UNUSED {
                    self.pushl(LL::DateTime(res_reg.into(), conv_regs[0].into()))
                }
            }
            Shlex => {
                if res_reg != UNUSED {
                    self.pushl(LL::Shlex(res_reg.into(), conv_regs[0].into()))
                }
            }
            Tuple => {
                if res_reg != UNUSED {
                    self.pushl(LL::Tuple(res_reg.into(), conv_regs[0].into()))
                }
            }
            Flags => {
                if res_reg != UNUSED {
                    self.pushl(LL::Flags(res_reg.into(), conv_regs[0].into()))
                }
            }
            ParseArray => {
                if res_reg != UNUSED {
                    self.pushl(LL::ParseArray(res_reg.into(), conv_regs[0].into()))
                }
            }
            Hex2Rgb => {
                if res_reg != UNUSED {
                    self.pushl(LL::Hex2Rgb(res_reg.into(), conv_regs[0].into()))
                }
            }
            Rgb2Hex => {
                if res_reg != UNUSED {
                    self.pushl(LL::Rgb2Hex(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            Variant => {
                if res_reg != UNUSED {
                    self.pushl(LL::Variant(res_reg.into(), conv_regs[0].into()))
                }
            }
            Func => {
                if res_reg != UNUSED {
                    self.pushl(LL::Func(res_reg.into(), conv_regs[0].into()))
                }
            }
            HttpGet => {
                // a request is sent even when the result is unused
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::HttpGet(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                ))
            }
            HttpPost => {
                // a request is sent even when the result is unused
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::HttpPost(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            SendMail => self.pushl(LL::SendMail(
                conv_regs[0].into(),
                conv_regs[1].into(),
                conv_regs[2].into(),
                conv_regs[3].into(),
                conv_regs[4].into(),
            )),
            S3Get => {
                if res_reg != UNUSED {
                    self.pushl(LL::S3Get(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            S3Put => {
                // a request is sent even when the result is unused
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::S3Put(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            KvGet => {
                if res_reg != UNUSED {
                    self.pushl(LL::KvGet(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            KvPut => self.pushl(LL::KvPut(
                conv_regs[0].into(),
                conv_regs[1].into(),
                conv_regs[2].into(),
            )),
            KvDelete => self.pushl(LL::KvDelete(conv_regs[0].into(), conv_regs[1].into())),
            KvClear => self.pushl(LL::KvClear(conv_regs[0].into())),
            ReadAll => {
                if res_reg != UNUSED {
                    self.pushl(LL::ReadAll(res_reg.into(), conv_regs[0].into()))
                }
            }
            WriteAll => self.pushl(LL::WriteAll(conv_regs[0].into(), conv_regs[1].into())),
            ReadConfig => {
                if res_reg != UNUSED {
                    self.pushl(LL::ReadConfig(res_reg.into(), conv_regs[0].into()))
                }
            }
            LogDebug => self.pushl(LL::LogDebug(conv_regs[0].into())),
            LogInfo => self.pushl(LL::LogInfo(conv_regs[0].into())),
            LogWarn => self.pushl(LL::LogWarn(conv_regs[0].into())),
            LogError => self.pushl(LL::LogError(conv_regs[0].into())),
            SqliteQuery => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::SqliteQuery(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            SqliteExecute => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::SqliteExecute(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            MysqlQuery => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::MysqlQuery(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            MysqlExecute => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::MysqlExecute(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            PgQuery => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::PgQuery(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            PgExecute => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::PgExecute(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            Publish => self.pushl(LL::Publish(conv_regs[0].into(), conv_regs[1].into())),
            FromJson => {
                if res_reg != UNUSED {
                    self.pushl(LL::FromJson(res_reg.into(), conv_regs[0].into()))
                }
            }
            JsonFlatten => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonFlatten(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToJson => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::MapIntInt => {
                            self.pushl(LL::MapIntIntToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapIntFloat => {
                            self.pushl(LL::MapIntFloatToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapIntStr => {
                            self.pushl(LL::MapIntStrToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapStrInt => {
                            self.pushl(LL::MapStrIntToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapStrFloat => {
                            self.pushl(LL::MapStrFloatToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapStrStr => {
                            self.pushl(LL::MapStrStrToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::Str => self.pushl(LL::StrToJson(res_reg.into(), conv_regs[0].into())),
                        Ty::Int => self.pushl(LL::IntToJson(res_reg.into(), conv_regs[0].into())),
                        Ty::Float => {
                            self.pushl(LL::FloatToJson(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::Null => self.pushl(LL::NullToJson(res_reg.into())),
                        _ => {
                            return err!(
                                "ToJson only support strstrMap, intStrMap, Str, Int, Float called with malformed types: {:?} => {:?}",
                                &conv_tys[..],
                                dst_ty
                            );
                        }
                    }
                }
            }
            JsonValue => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonValue(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            JsonQuery => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonQuery(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            JsonHas => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonHas(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            JsonGet => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonGet(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            JsonSet => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonSet(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            JsonDel => {
                if res_reg != UNUSED {
                    self.pushl(LL::JsonDel(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            HtmlValue => {
                if res_reg != UNUSED {
                    self.pushl(LL::HtmlValue(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            HtmlQuery => {
                if res_reg != UNUSED {
                    self.pushl(LL::HtmlQuery(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            XmlValue => {
                if res_reg != UNUSED {
                    self.pushl(LL::XmlValue(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            XmlQuery => {
                if res_reg != UNUSED {
                    self.pushl(LL::XmlQuery(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            VarDump => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::MapIntInt => self.pushl(LL::DumpMapIntInt(conv_regs[0].into())),
                        Ty::MapIntFloat => self.pushl(LL::DumpMapIntFloat(conv_regs[0].into())),
                        Ty::MapIntStr => self.pushl(LL::DumpMapIntStr(conv_regs[0].into())),
                        Ty::MapStrInt => self.pushl(LL::DumpMapStrInt(conv_regs[0].into())),
                        Ty::MapStrFloat => self.pushl(LL::DumpMapStrFloat(conv_regs[0].into())),
                        Ty::MapStrStr => self.pushl(LL::DumpMapStrStr(conv_regs[0].into())),
                        Ty::Str => self.pushl(LL::DumpStr(conv_regs[0].into())),
                        Ty::Int => self.pushl(LL::DumpInt(conv_regs[0].into())),
                        Ty::Float => self.pushl(LL::DumpFloat(conv_regs[0].into())),
                        Ty::Null => self.pushl(LL::DumpNull()),
                        _ => {
                            return err!(
                                "VarDump only support strstrMap, intStrMap, Str, Int, Float called with malformed types: {:?} => {:?}",
                                &conv_tys[..],
                                dst_ty
                            );
                        }
                    }
                }
            }
            FromCsv => {
                if res_reg != UNUSED {
                    self.pushl(LL::FromCsv(res_reg.into(), conv_regs[0].into()))
                }
            }
            ToCsv => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::MapIntInt => {
                            self.pushl(LL::MapIntIntToCsv(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapIntFloat => {
                            self.pushl(LL::MapIntFloatToCsv(res_reg.into(), conv_regs[0].into()))
                        }
                        Ty::MapIntStr => {
                            self.pushl(LL::MapIntStrToCsv(res_reg.into(), conv_regs[0].into()))
                        }
                        _ => {
                            return err!(
                                "to_csv: argument 1 must be an array with integer keys, got {:?}",
                                conv_tys[0]
                            );
                        }
                    }
                }
            }
            Asort => {
                // Sorting has side effects even when the result is not used.
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                if !(conv_tys[0].is_array() && conv_tys[1].is_array()) {
                    return err!("invalid input types to asort: {:?}", &conv_tys[..]);
                }
                self.pushl(LL::Asort {
                    res: res_reg.into(),
                    src_ty: conv_tys[0],
                    src: conv_regs[0],
                    dst_ty: conv_tys[1],
                    dst: conv_regs[1],
                    strnum: true,
                    how: conv_regs[2].into(),
                })
            }
            Asorti => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                if !(conv_tys[0].is_array() && matches!(conv_tys[1], Ty::MapIntStr | Ty::MapStrStr))
                {
                    return err!("invalid input types to asorti: {:?}", &conv_tys[..]);
                }
                self.pushl(LL::Asorti {
                    res: res_reg.into(),
                    src_ty: conv_tys[0],
                    src: conv_regs[0],
                    dst_ty: conv_tys[1],
                    dst: conv_regs[1],
                    how: conv_regs[2].into(),
                })
            }
            ArrayMedian | ArrayQuantile | ArrayVar | ArrayStddev | ArrayMode => {
                return err!("{} should have been lowered to ArrayStat", bf);
            }
            SmtpSend => {
                return err!("{} should have been lowered to send_mail", bf);
            }
            ArrayStat => {
                if res_reg != UNUSED {
                    self.pushl(LL::ArrayStat {
                        res: res_reg.into(),
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                        kind: conv_regs[1].into(),
                        q: conv_regs[2].into(),
                    })
                }
            }
            ArrayCountDistinct => {
                if res_reg != UNUSED {
                    self.pushl(LL::ArrayCountDistinct {
                        res: res_reg.into(),
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                    })
                }
            }
            // dir is 1 for the largest value, -1 for the smallest.
            ArrayArgMax | ArrayArgMin => {
                if res_reg != UNUSED {
                    let dir = self.regs.stats.reg_of_ty(Ty::Int);
                    let d = if *bf == ArrayArgMax { 1 } else { -1 };
                    self.pushl(LL::StoreConstInt(dir.into(), d));
                    self.pushl(LL::ArrayArg {
                        res: res_reg.into(),
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                        dir: dir.into(),
                    })
                }
            }
            ArrayTop => {
                if res_reg != UNUSED {
                    self.pushl(LL::ArrayTop {
                        res: res_reg.into(),
                        map_ty: conv_tys[0],
                        map: conv_regs[0],
                        k: conv_regs[1].into(),
                    })
                }
            }
            BloomFilterInsert => self.pushl(LL::BloomFilterInsert(
                conv_regs[0].into(),
                conv_regs[1].into(),
            )),
            BloomFilterContains => {
                if res_reg != UNUSED {
                    self.pushl(LL::BloomFilterContains(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            BloomFilterContainsWithInsert => {
                // it inserts the item even when the result is unused
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::BloomFilterContainsWithInsert(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                ))
            }
            Jev => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::Jev(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            JevProb => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::JevProb(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                ))
            }
            JevChoice => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::JevChoice(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            JevScore => {
                if res_reg == UNUSED {
                    res_reg = self.regs.stats.reg_of_ty(res_ty);
                }
                self.pushl(LL::JevScore(
                    res_reg.into(),
                    conv_regs[0].into(),
                    conv_regs[1].into(),
                    conv_regs[2].into(),
                ))
            }
            Fake => {
                if res_reg != UNUSED {
                    self.pushl(LL::Fake(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            TypeOfVariable | TypeOfUntyped => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat
                        | MapStrStr => self.pushl(LL::TypeOfArray(res_reg.into())),
                        Ty::Int | Ty::Float => self.pushl(LL::TypeOfNumber(res_reg.into())),
                        Ty::Str => {
                            // "strnum" or "string"; `refine_string_comparisons` clears the
                            // flag when the argument cannot be a strnum.
                            self.pushl(LL::TypeOfString(res_reg.into(), conv_regs[0].into(), true))
                        }
                        _ if *bf == TypeOfUntyped => self.pushl(LL::StoreConstStr(
                            res_reg.into(),
                            Str::from("untyped").into(),
                        )),
                        _ => self.pushl(LL::TypeOfUnassigned(res_reg.into())),
                    };
                }
            }
            IsArray => {
                if res_reg != UNUSED {
                    let is_array = conv_tys[0].is_array();
                    if is_array {
                        self.pushl(LL::IsArrayTrue(res_reg.into()))
                    } else {
                        self.pushl(LL::IsArrayFalse(res_reg.into()))
                    }
                }
            }
            IsInt => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::Int => self.pushl(LL::IsIntTrue(res_reg.into())),
                        Ty::Str => self.pushl(LL::IsStrInt(res_reg.into(), conv_regs[0].into())),
                        _ => self.pushl(LL::IsIntFalse(res_reg.into())),
                    };
                }
            }
            IsNum => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::Int | Ty::Float => self.pushl(LL::IsNumTrue(res_reg.into())),
                        Ty::Str => self.pushl(LL::IsStrNum(res_reg.into(), conv_regs[0].into())),
                        _ => self.pushl(LL::IsNumFalse(res_reg.into())),
                    };
                }
            }
            IsFormat => {
                if res_reg != UNUSED {
                    self.pushl(LL::IsFormat(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            IsNull => {
                if res_reg != UNUSED {
                    self.pushl(LL::IsNull(res_reg.into(), conv_regs[0].into()))
                }
            }
            Uniq => {
                if res_reg != UNUSED {
                    let (dst, src, how) = (res_reg, conv_regs[0], conv_regs[1].into());
                    match conv_tys[0] {
                        Ty::MapIntInt => self.pushl(LL::UniqInt(dst.into(), src.into(), how)),
                        Ty::MapIntFloat => self.pushl(LL::UniqFloat(dst.into(), src.into(), how)),
                        Ty::MapIntStr => self.pushl(LL::Uniq(dst.into(), src.into(), how)),
                        _ => {
                            return err!(
                                "uniq: argument 1 must be an array with integer keys, got {:?}",
                                conv_tys[0]
                            );
                        }
                    }
                }
            }
            ArrayMax | ArrayMin | ArraySum | ArrayMean => {
                if res_reg != UNUSED {
                    let (res, map) = (res_reg, conv_regs[0]);
                    match (bf, conv_tys[0]) {
                        (ArrayMax, Ty::MapIntInt) => {
                            self.pushl(LL::MapIntIntMax(res.into(), map.into()))
                        }
                        (ArrayMax, Ty::MapIntFloat) => {
                            self.pushl(LL::MapIntFloatMax(res.into(), map.into()))
                        }
                        (ArrayMin, Ty::MapIntInt) => {
                            self.pushl(LL::MapIntIntMin(res.into(), map.into()))
                        }
                        (ArrayMin, Ty::MapIntFloat) => {
                            self.pushl(LL::MapIntFloatMin(res.into(), map.into()))
                        }
                        (ArraySum, Ty::MapIntInt) => {
                            self.pushl(LL::MapIntIntSum(res.into(), map.into()))
                        }
                        (ArraySum, Ty::MapIntFloat) => {
                            self.pushl(LL::MapIntFloatSum(res.into(), map.into()))
                        }
                        (ArrayMean, Ty::MapIntFloat) => {
                            self.pushl(LL::MapIntFloatMean(res.into(), map.into()))
                        }
                        // Every other array: convert the values to numbers, see runtime::array_stats.
                        (_, map_ty) if map_ty.is_array() => {
                            use crate::runtime::array_stats::*;
                            let kind = match bf {
                                ArrayMax => STAT_MAX,
                                ArrayMin => STAT_MIN,
                                ArraySum => STAT_SUM,
                                _ => STAT_MEAN,
                            };
                            let kind_reg = self.regs.stats.new_reg(Ty::Int, RegStatus::Local);
                            self.pushl(LL::StoreConstInt(kind_reg.into(), kind));
                            let q_reg = self.regs.stats.new_reg(Ty::Float, RegStatus::Local);
                            self.pushl(LL::StoreConstFloat(q_reg.into(), 0.0));
                            self.pushl(LL::ArrayStat {
                                res: res.into(),
                                map_ty,
                                map,
                                kind: kind_reg.into(),
                                q: q_reg.into(),
                            })
                        }
                        (_, ty) => return err!("{} expects an array of numbers, got {:?}", bf, ty),
                    }
                }
            }
            IntMapJoin => {
                if res_reg != UNUSED {
                    match conv_tys[0] {
                        Ty::MapIntInt => self.pushl(LL::MapIntIntJoin(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        Ty::MapIntFloat => self.pushl(LL::MapIntFloatJoin(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        Ty::MapIntStr => self.pushl(LL::MapIntStrJoin(
                            res_reg.into(),
                            conv_regs[0].into(),
                            conv_regs[1].into(),
                        )),
                        _ => {
                            return err!(
                                "_join: argument 1 must be an array with integer keys, got {:?}",
                                conv_tys[0]
                            );
                        }
                    }
                }
            }
            Min | Max => {
                if res_reg != UNUSED {
                    let is_max = *bf == Max;
                    // numbers (see `type_sig`), or text
                    self.pushl(match res_ty {
                        Ty::Int => {
                            let args = conv_regs.iter().map(|r| (*r).into()).collect();
                            LL::MinMaxInt(res_reg.into(), args, is_max)
                        }
                        Ty::Float => {
                            let args = conv_regs.iter().map(|r| (*r).into()).collect();
                            LL::MinMaxFloat(res_reg.into(), args, is_max)
                        }
                        _ => {
                            let args = conv_regs.iter().map(|r| (*r).into()).collect();
                            if is_max {
                                LL::Max(res_reg.into(), args)
                            } else {
                                LL::Min(res_reg.into(), args)
                            }
                        }
                    })
                }
            }
            RowHash => {
                if res_reg != UNUSED {
                    let args = conv_regs.iter().map(|r| (*r).into()).collect();
                    self.pushl(LL::RowHash(res_reg.into(), args))
                }
            }
            Bucket => {
                if res_reg != UNUSED {
                    let edges = conv_regs[1..].iter().map(|r| (*r).into()).collect();
                    self.pushl(LL::Bucket(res_reg.into(), conv_regs[0].into(), edges))
                }
            }
            Seq => {
                if res_reg != UNUSED {
                    self.pushl(LL::Seq(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
            JoinTSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::JoinTSV(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                    ))
                }
            }
            RecordCSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::RecordCSV(res_reg.into()))
                }
            }
            RecordTSV => {
                if res_reg != UNUSED {
                    self.pushl(LL::RecordTSV(res_reg.into()))
                }
            }
            JoinCols => {
                if res_reg != UNUSED {
                    self.pushl(LL::JoinColumns(
                        res_reg.into(),
                        conv_regs[0].into(),
                        conv_regs[1].into(),
                        conv_regs[2].into(),
                    ))
                }
            }
        };
        self.convert(dst_reg, dst_ty, res_reg, res_ty)
    }

    fn expr(&mut self, dst_reg: u32, dst_ty: Ty, exp: &cfg::PrimExpr<'a>) -> Result<()> {
        match exp {
            PrimExpr::Val(v) => self.store(dst_reg, dst_ty, v)?,
            PrimExpr::Phi(preds) => {
                let mut pred_regs = SmallVec::with_capacity(preds.len());
                for (prev, id) in preds.iter().cloned() {
                    let (id_reg, id_ty) = self.reg_of_ident(&id);
                    if id_ty == dst_ty {
                        pred_regs.push((prev, id_reg));
                        continue;
                    }
                    // `id` doesn't have the right type. To handle this, we need to reach into the
                    // cfg, grab the stream, and append conversion code to it.
                    //
                    // We do two loads into cfg for the sake of our friend the borrow checker.
                    // NB this is mostly required because Phis have to be at the top of
                    // their basic block. We could probably do the conversions here otherwise.
                    {
                        let other_bb = self.frame.cfg.node_weight_mut(prev).unwrap();
                        mem::swap(self.stream, other_bb);
                    }
                    let conv_reg = self.regs.stats.reg_of_ty(dst_ty);
                    self.convert(conv_reg, dst_ty, id_reg, id_ty)?;
                    {
                        let other_bb = self.frame.cfg.node_weight_mut(prev).unwrap();
                        mem::swap(self.stream, other_bb);
                    }
                    pred_regs.push((prev, conv_reg));
                }
                self.pushr(HighLevel::Phi(dst_reg, dst_ty, pred_regs));
            }
            PrimExpr::CallBuiltin(bf, vs) => self.builtin(dst_reg, dst_ty, bf, vs)?,
            PrimExpr::Sprintf(fmt, args) => {
                // avoid spurious "variant never constructed" warning we get by using LL::Sprintf
                use bytecode::Instr::Sprintf;
                if dst_reg == UNUSED {
                    return Ok(());
                }
                let (mut fmt_reg, fmt_ty) = self.get_reg(fmt)?;
                fmt_reg = self.ensure_ty(fmt_reg, fmt_ty, Ty::Str)?;
                let mut arg_regs = Vec::with_capacity(args.len());
                for a in args {
                    arg_regs.push(self.get_reg(a)?);
                }
                // String arguments may be strnums until refined by the strnum analysis.
                let strnum: Vec<bool> = arg_regs.iter().map(|(_, ty)| *ty == Ty::Str).collect();
                if let Ty::Str = dst_ty {
                    self.pushl(Sprintf {
                        dst: dst_reg.into(),
                        fmt: fmt_reg.into(),
                        args: arg_regs,
                        strnum,
                    });
                } else {
                    let reg = self.regs.stats.reg_of_ty(Ty::Str);
                    self.pushl(Sprintf {
                        dst: reg.into(),
                        fmt: fmt_reg.into(),
                        args: arg_regs,
                        strnum,
                    });
                    self.convert(dst_reg, dst_ty, reg, Ty::Str)?;
                }
            }
            PrimExpr::CallUDF(func_id, vs) => {
                let mut args = SmallVec::with_capacity(vs.len());
                for v in vs.iter() {
                    args.push(self.get_reg(v)?);
                }
                // Normalize the call
                let true_arity = self.arity[func_id] as usize;
                if args.len() < true_arity {
                    // Not enough arguments; fill in the rest with nulls.
                    // TODO reuse registers here. This is wasteful for functions with a lot of
                    // arguments.
                    let null_ty = types::null_ty();
                    let null_reg = self.regs.stats.reg_of_ty(null_ty);
                    for _ in 0..(true_arity - args.len()) {
                        args.push((null_reg, null_ty));
                    }
                }
                if args.len() > true_arity {
                    // Too many arguments; don't pass the extra.
                    args.truncate(true_arity);
                }
                let monomorphized =
                    self.id_map[&(*func_id, args.iter().map(|(_, y)| y).cloned().collect())];
                let info = &self.func_info[monomorphized as usize];

                if dst_ty != info.ret_ty {
                    let inter_reg = self.regs.stats.reg_of_ty(info.ret_ty);
                    self.pushr(HighLevel::Call {
                        dst_reg: inter_reg,
                        dst_ty: info.ret_ty,
                        func_id: monomorphized,
                        args,
                    });
                    self.convert(dst_reg, dst_ty, inter_reg, info.ret_ty)?;
                } else {
                    self.pushr(HighLevel::Call {
                        dst_reg,
                        dst_ty,
                        func_id: monomorphized,
                        args,
                    });
                }
            }
            PrimExpr::Index(arr, k) => {
                let (arr_reg, arr_ty) = if let PrimVal::Var(arr_id) = arr {
                    self.reg_of_ident(arr_id)
                } else {
                    return err!("attempt to index into scalar literal: {}", arr);
                };
                self.load_map(dst_reg, dst_ty, arr_reg, arr_ty, k)?;
            }
            PrimExpr::IterBegin(pv) => {
                let (arr_reg, arr_ty) = self.get_reg(pv)?;
                if dst_ty.iter()? != arr_ty.key()? {
                    return err!(
                        "illegal iterator assignment {:?} = begin({:?})",
                        dst_ty,
                        arr_ty
                    );
                }
                use Ty::*;
                match arr_ty {
                    MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                        self.pushl(LL::IterBegin {
                            map_ty: arr_ty,
                            dst: dst_reg,
                            map: arr_reg,
                        })
                    }
                    // Covered by the error check above
                    Null | Int | Float | Str | IterInt | IterStr => unreachable!(),
                };
            }
            PrimExpr::HasNext(pv) => {
                let target_reg = if dst_ty == Ty::Int {
                    dst_reg
                } else {
                    self.regs.stats.reg_of_ty(Ty::Int)
                };
                let (iter_reg, iter_ty) = self.get_reg(pv)?;
                assert!(matches!(iter_ty.iter(), Ok(Ty::Int) | Ok(Ty::Str)));
                self.pushl(LL::IterHasNext {
                    iter_ty,
                    dst: target_reg,
                    iter: iter_reg,
                });
                self.convert(dst_reg, dst_ty, target_reg, Ty::Int)?
            }
            PrimExpr::Next(pv) => {
                let (iter_reg, iter_ty) = self.get_reg(pv)?;
                let elt_ty = iter_ty.iter()?;
                let target_reg = if dst_ty == elt_ty {
                    dst_reg
                } else {
                    self.regs.stats.reg_of_ty(elt_ty)
                };
                assert!(matches!(iter_ty.iter(), Ok(Ty::Int) | Ok(Ty::Str)));
                self.pushl(LL::IterGetNext {
                    iter_ty,
                    dst: target_reg,
                    iter: iter_reg,
                });
                self.convert(dst_reg, dst_ty, target_reg, elt_ty)?
            }
            PrimExpr::LoadBuiltin(bv) => {
                if dst_reg == UNUSED {
                    return Ok(());
                }
                let target_ty = Ty::from(*bv);
                let target_reg = if target_ty == dst_ty {
                    dst_reg
                } else {
                    self.regs.stats.reg_of_ty(target_ty)
                };
                self.pushl(match target_ty {
                    Ty::Str => LL::LoadVarStr(target_reg.into(), *bv),
                    Ty::Int => LL::LoadVarInt(target_reg.into(), *bv),
                    Ty::MapIntStr => LL::LoadVarIntMap(target_reg.into(), *bv),
                    Ty::MapStrInt => LL::LoadVarStrMap(target_reg.into(), *bv),
                    Ty::MapStrStr => LL::LoadVarStrStrMap(target_reg.into(), *bv),
                    _ => unreachable!(),
                });
                self.convert(dst_reg, dst_ty, target_reg, target_ty)?
            }
        };
        Ok(())
    }

    fn stmt(&mut self, stmt: &cfg::PrimStmt<'a>) -> Result<()> {
        match stmt {
            PrimStmt::AsgnIndex(arr, pv, pe) => {
                let (a_reg, a_ty) = self.reg_of_ident(arr);
                let (mut k_reg, k_ty) = self.get_reg(pv)?;
                let a_key_ty = a_ty.key()?;
                k_reg = self.ensure_ty(k_reg, k_ty, a_key_ty)?;
                let v_ty = a_ty.val()?;
                let v_reg = self.regs.stats.reg_of_ty(v_ty);
                self.expr(v_reg, v_ty, pe)?;
                use Ty::*;
                match a_ty {
                    MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                        self.pushl(LL::Store {
                            map_ty: a_ty,
                            map: a_reg,
                            key: k_reg,
                            val: v_reg,
                        })
                    }
                    Null | Int | Float | Str | IterInt | IterStr => {
                        return err!(
                            "in stmt {:?} computed type is non-map type {:?}",
                            stmt,
                            a_ty
                        );
                    }
                };
            }
            PrimStmt::AsgnVar(id, pe) => {
                let (dst_reg, dst_ty) = self.reg_of_ident(id);
                self.expr(dst_reg, dst_ty, pe)?;
            }
            PrimStmt::SetBuiltin(builtins::Variable::IGNORECASE, pe) => {
                // IGNORECASE is on when the value is true as in `if (x)`, so "yes" and 0.5 turn
                // it on as in gawk (converting them to an integer would give 0). The value is
                // stored as 0 or 1.
                let s = self.regs.stats.reg_of_ty(Ty::Str);
                self.expr(s, Ty::Str, pe)?;
                let not = self.regs.stats.reg_of_ty(Ty::Int);
                self.pushl(LL::NotStr(not.into(), s.into(), true));
                let on = self.regs.stats.reg_of_ty(Ty::Int);
                self.pushl(LL::Not(on.into(), not.into()));
                self.pushl(LL::StoreVarInt(builtins::Variable::IGNORECASE, on.into()));
            }
            PrimStmt::SetBuiltin(v, pe) => {
                let ty = Ty::from(*v);
                let reg = self.regs.stats.reg_of_ty(ty);
                self.expr(reg, ty, pe)?;
                use Ty::*;
                self.pushl(match ty {
                    Str => LL::StoreVarStr(*v, reg.into()),
                    MapIntStr => LL::StoreVarIntMap(*v, reg.into()),
                    MapStrInt => LL::StoreVarStrMap(*v, reg.into()),
                    Int => LL::StoreVarInt(*v, reg.into()),
                    _ => return err!("unexpected type for variable {} : {:?}", v, ty),
                });
            }
            PrimStmt::Return(v) => {
                let (mut v_reg, v_ty) = self.get_reg(v)?;
                let ret_ty = self.func_info[self.frame.cur_ident as usize].ret_ty;
                v_reg = self.ensure_ty(v_reg, v_ty, ret_ty)?;
                self.pushr(HighLevel::Ret(v_reg, ret_ty));
                self.stream.exit = true;
            }
            PrimStmt::PrintAll(args, out) => {
                use bytecode::Instr::PrintAll;
                let mut arg_regs = Vec::with_capacity(args.len());
                for a in args {
                    let (a_reg, a_ty) = self.get_reg(a)?;
                    if a_ty == Ty::Float {
                        // print formats numbers with OFMT (other conversions use CONVFMT).
                        let s_reg = self.regs.stats.reg_of_ty(Ty::Str);
                        self.pushl(LL::FloatToStrOfmt(s_reg.into(), a_reg.into()));
                        arg_regs.push(s_reg.into());
                        continue;
                    }
                    arg_regs.push(self.ensure_ty(a_reg, a_ty, Ty::Str)?.into());
                }
                let out_reg = if let Some((out, append)) = out {
                    // Would use map, but I supposed we have no equivalent to sequenceA_ and/or
                    // monad transformers.
                    let (mut out_reg, out_ty) = self.get_reg(out)?;
                    out_reg = self.ensure_ty(out_reg, out_ty, Ty::Str)?;
                    Some((out_reg.into(), *append))
                } else {
                    None
                };
                self.pushl(PrintAll {
                    output: out_reg,
                    args: arg_regs,
                });
            }
            PrimStmt::Printf(fmt, args, out) => {
                // avoid spurious "variant never constructed" warning we get by using LL::Printf
                use bytecode::Instr::Printf;
                let (mut fmt_reg, fmt_ty) = self.get_reg(fmt)?;
                fmt_reg = self.ensure_ty(fmt_reg, fmt_ty, Ty::Str)?;
                let mut arg_regs = Vec::with_capacity(args.len());
                for a in args {
                    arg_regs.push(self.get_reg(a)?);
                }
                // String arguments may be strnums until refined by the strnum analysis.
                let strnum: Vec<bool> = arg_regs.iter().map(|(_, ty)| *ty == Ty::Str).collect();
                let out_reg = if let Some((out, append)) = out {
                    let (mut out_reg, out_ty) = self.get_reg(out)?;
                    out_reg = self.ensure_ty(out_reg, out_ty, Ty::Str)?;
                    Some((out_reg.into(), *append))
                } else {
                    None
                };
                self.pushl(Printf {
                    output: out_reg,
                    fmt: fmt_reg.into(),
                    args: arg_regs,
                    strnum,
                });
            }
            PrimStmt::Loc(loc) => self.pushr(HighLevel::Loc(crate::parsing::site_of(*loc))),
            PrimStmt::IterDrop(v) => {
                let (reg, ty) = self.get_reg(v)?;
                self.pushr(HighLevel::DropIter(reg, ty))
            }
        };
        Ok(())
    }
}

/// For regex patterns of the form "^<literal>", return a copy of the literal.
///
/// This works as a special case for regex constant folding, where we can compile matches into
/// simple "startswith" calls. This sort of trick is still only used in a few places.
fn extract_anchored_literal(text: &str) -> Option<Arc<[u8]>> {
    use regex_syntax::ast::{AssertionKind, Ast, parse};
    // We should only call extract_anchored_literal
    let re_ast = parse::Parser::new().parse(text).unwrap();
    if let Ast::Concat(concat) = &re_ast {
        let asts = &concat.asts;
        if asts.len() >= 2 {
            let first_item = asts.first().unwrap();
            if let Ast::Assertion(assertion) = first_item
                && assertion.kind == AssertionKind::StartLine {
                    // The pattern is "starts with a literal" only if everything after the `^`
                    // is a literal character (anything else, e.g. `$`, a class or a
                    // repetition, needs the regex).
                    let mut bs = Vec::new();
                    for ast in &asts[1..] {
                        match ast {
                            // Literals are code points (Unicode mode is on); byte escapes of
                            // non-ASCII values are `(?-u:\xE9)` groups and need the regex.
                            Ast::Literal(l) => {
                                let mut buf = [0u8; 4];
                                bs.extend_from_slice(l.c.encode_utf8(&mut buf).as_bytes());
                            }
                            _ => return None,
                        }
                    }
                    return Some(bs.into());
                }
        }
    }
    None
}
