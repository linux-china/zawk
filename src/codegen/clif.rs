//! Cranelift code generation for frawk programs.
//!
//! A few notes on how frawk typed IR is translated into CLIF (from which cranelift can JIT machine
//! code):
//! * Integers are I64s
//! * Floats are F64s
//! * Strings are I128s
//! * Maps are I64s (pointers, in actuality, but we have no need for cranelift's special handling
//!   of reference types)
//! * Iterators are separate variables for the base pointer, the current offset, and the length of
//!   the array of keys. We can get away without packaging these together into their own stack slots
//!   because iterators are always local to the current function scope.
//!
//! Global variables are allocated on the entry function's stack and passed as extra function
//! parameters to the main function and UDFs. We include metadata in [`VarRef`] to ensure we can
//! emit separate code for assignments into global and local variables, as necessary.
//!
//! Strings are passed "by reference" to functions, so we explicitly allocate string variables on
//! the stack and then pass pointers to them.
use cranelift::prelude::*;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::SecondaryMap;
use cranelift_codegen::ir::{FuncRef, Function, StackSlot};
use cranelift_codegen::isa::{OwnedTargetIsa, TargetIsa};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc, default_libcall_names};
use hashbrown::HashMap;
use smallvec::{SmallVec, smallvec};

use crate::builtins;
use crate::bytecode::Accum;
use crate::codegen::{
    Backend, CodeGenerator, Config, Handles, Jit, Op, FloatReg, IntReg, Ref, Sig, StrReg, intrinsics,
};
use crate::common::{CompileError, Either, FileSpec, NodeIx, NumTy, Result, Stage, traverse};
use crate::compile::{self, Typer};
use crate::runtime::{self, UniqueStr};

use std::convert::TryFrom;
use std::mem;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Information about a user-defined function needed by callers.
#[derive(Clone)]
struct FuncInfo {
    globals: SmallVec<[Ref; 2]>,
    func_id: FuncId,
}

const PLACEHOLDER: Ref = (compile::UNUSED, compile::Ty::Null);

// for debugging
const DUMP_IR: bool = false;

/// After a function is declared, some additional information is required to map parameters to
/// variables. `Prelude` contains that information.
struct Prelude {
    /// The Cranelift-level signature for the function
    sig: Signature,
    /// The frawk-level Refs corresponding to each of the parameters enumerated in `sig`. Includes
    /// a placeholder for the final parameter containing the frawk runtime for more convenient
    /// iteration.
    refs: SmallVec<[Ref; 4]>,
    /// The number of parameters that contain "true function arguments". These are passed first.
    /// The rest of the parameters correspond to global variables and the runtime. Because the
    /// runtime is always the last parameter, a single offset is enough to identify all three
    /// classes of parameters.
    n_args: usize,
}
/// A cranelift [`Variable`] with frawk-specific metadata
#[derive(Clone)]
struct VarRef {
    var: Variable,
    kind: VarKind,
}

/// The different kinds of variables we track
#[derive(Copy, Clone)]
enum VarKind {
    /// Variables defined locally in the a function. Under some circumstances, we do not drop these
    /// variables (e.g. at join points, or when returning them from a function).
    Local { skip_drop: bool },
    /// frawk-level function parameters. These are treated very similarly to local variables with
    /// skip_drop set to true, the only difference is that parameters are reffed before being
    /// returned from a function, whereas we simply skip dropping.
    Param,
    /// Global variables. These are treated specially throughout, as even integers and floats are
    /// passed by reference. Like params, these are reffed before being returned.
    Global,
}

impl VarKind {
    fn skip_drop(&mut self) {
        if let VarKind::Local { skip_drop } = self {
            *skip_drop = true;
        }
    }
}

/// Iterator-specific variable state. This is treated differently from [`VarRef`] because iterators
/// function in a much more restricted context when compared with variables.
#[derive(Clone)]
struct IterState {
    // NB: a more compact representation would just be to store `start` and `end`, but we need to
    // hold onto the true `start` in order to free the memory.
    bytes: Variable, // int, the length of the map multiplied by the type size
    cur: Variable,   // int, the current byte offset of the iteration
    base: Variable,  // pointer
}

/// Function-level state
struct Frame {
    vars: HashMap<Ref, VarRef>,
    iters: HashMap<Ref, IterState>,
    header_actions: Vec<EntryDeclaration>,
    // Stack slots backing local string variables. The address of such a slot never changes, so
    // we materialize it with `stack_addr` at each use instead of threading it through an SSA
    // variable: that keeps the number of SSA variables and long-lived values down, both of which
    // otherwise make compile time superlinear in the size of the program.
    str_slots: SecondaryMap<Variable, Option<StackSlot>>,
    // In functions with many globals, the pointers to the globals are spilled to this stack slot
    // on entry and reloaded at each use (`global_offsets` maps each global's variable to its
    // offset in the slot). Otherwise each pointer is live from the entry block to its last use,
    // and register allocation for a program with thousands of rules was quadratic.
    globals_slot: Option<StackSlot>,
    // In very large functions, numeric locals live in stack slots instead of SSA values (see
    // `LARGE_FUNCTION_BLOCKS`).
    numbers_in_memory: bool,
    num_slots: SecondaryMap<Variable, Option<(StackSlot, Type)>>,
    global_offsets: SecondaryMap<Variable, Option<u32>>,
    runtime: Variable,
    // The runtime parameter itself. It is defined in the entry block, so it dominates every block
    // and can be used without going through `use_var`.
    runtime_param: Value,
    // One cold block per `fail` intrinsic and location, shared by the checks at that location (see
    // `fail_if`). There are at most `MAX_FAIL_BLOCKS`: unbounded, they made compile time and memory
    // quadratic in the size of straight-line arithmetic.
    fail_blocks: HashMap<(*const u8, u32), Block>,
    // Functions imported into this function, by id. `declare_func_in_func` does not deduplicate
    // its imports, so calling it at every call site imported one signature per call.
    func_refs: HashMap<FuncId, FuncRef>,
    // The location of the code being generated (see `parsing::site_of`).
    site: u32,
    // The location known to be in the runtime when control reaches the code being generated.
    stored_site: Option<u32>,
    // The overflow flags of integer arithmetic emitted since the last check, or-ed together (see
    // `defer_overflow_check`).
    pending_overflow: Option<Value>,
    // The entry block is the entry to the function. It is filled in first and contains argument
    // initialization code. It jumps unconditionally to the header block.
    entry_block: Block,
    // The header block is filled in last. It contains any local variable initializations, we
    // "discover" which initializations are required during code generation.
    //
    // Neither the entry block nor the header block contain any explicit branches, but Cranelift
    // requires that basic blocks are in a more-or-less finished state before jumping away from
    // them (LLVM does not have this restriction, so the code for that backend is structured
    // somewhat differently).
    header_block: Block,
    n_params: usize,
    n_vars: usize,
}

/// Function-independent data used in compilation
struct Shared {
    module: JITModule,
    func_ids: Vec<Option<FuncInfo>>,
    external_funcs: HashMap<*const u8, FuncId>,
    // We need cranelift Signatures for declaring external functions. We put them here to reuse
    // them across calls to `register_external_fn`.
    sig: Signature,
    handles: Handles,
}

/// Toplevel information
pub(crate) struct Generator {
    shared: Shared,
    ctx: FunctionBuilderContext,
    cctx: codegen::Context,
    funcs: Vec<Option<Prelude>>,
    mains: Stage<FuncId>,
    /// Functions whose IR is complete but which have not been compiled to machine code yet. They
    /// are compiled together (in parallel) by `compile_pending`.
    pending: Vec<PendingFunc>,
    /// The same ISA as the module's, but with the `single_pass` register allocator, for functions
    /// of at least `single_pass_threshold()` instructions.
    single_pass_isa: OwnedTargetIsa,
}

/// A function whose IR is complete, waiting for `compile_pending`.
struct PendingFunc {
    id: FuncId,
    func: Function,
    /// Whether the function may run straight-line code only once per call: its frawk CFG has no
    /// cycles. Only such functions are candidates for `single_pass` register allocation.
    loop_free: bool,
}

/// Compiled machine code for one function, ready for `Module::define_function_bytes`.
struct CompiledFunc {
    id: FuncId,
    alignment: u64,
    bytes: Vec<u8>,
    relocs: Vec<ModuleReloc>,
    vcode: Option<String>,
}

/// The state required for generating code for the function at `f`.
struct View<'a> {
    f: Frame,
    builder: FunctionBuilder<'a>,
    shared: &'a mut Shared,
}

/// A specification of a declaration to append to the top of the function.
///
/// We cannot simply `switch_to_block` back to the entry block as we do in LLVM and append the
/// instructions immediately as we discover they are needed because the Cranelift frontend requires
/// that the current block is fully terminated before we can switch to another one.
struct EntryDeclaration {
    var: Variable,
    ty: compile::Ty,
}

/// Memory flags for loads and stores of `Str` values (`I128`).
///
/// `MemFlagsData::trusted()` also sets `aligned`, which promises *natural* alignment (16 bytes for
/// an `I128`). Strings only live in 8-byte aligned memory: `runtime::Str` has Rust alignment 8 and
/// Cranelift stack slots are word aligned. Today both x64 and aarch64 split `I128` accesses into
/// two 64-bit ones so `aligned` is harmless, but it is not true, so only claim `notrap`.
const STR_MEM_FLAGS: MemFlagsData = MemFlagsData::new().with_notrap();

/// Memory flags for a load/store of a value of Cranelift type `ty`: everything at most 8 bytes is
/// naturally aligned in our memory, wider types (strings) are not; see [`STR_MEM_FLAGS`].
fn mem_flags_for(ty: Type) -> MemFlagsData {
    if ty.bytes() > 8 {
        STR_MEM_FLAGS
    } else {
        MemFlagsData::trusted()
    }
}

/// Map frawk-level type to its type when passed as a parameter to a cranelift function.
///
/// Iterator types are disallowed; they are never passed as function parameterse.
fn ty_to_param(ty: compile::Ty, ptr_ty: Type) -> Result<AbiParam> {
    use compile::Ty::*;
    let clif_ty = match ty {
        Null | Int => types::I64,
        Float => types::F64,
        MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr | Str => ptr_ty,
        IterInt | IterStr => return err!("attempt to take iterator as parameter"),
        // We assume that null parameters are omitted from the argument list ahead of time
        // Null => return err!("attempt to take null as parameter"),
    };
    Ok(AbiParam::new(clif_ty))
}

/// Map frawk-level types to a cranelift-level type.
///
/// Iterator types are disallowed; they do not correspond to a single type in cranelift and must be
/// handled specially.
fn ty_to_clifty(ty: compile::Ty, ptr_ty: Type) -> Result<Type> {
    use compile::Ty::*;
    match ty {
        Null | Int => Ok(types::I64),
        Float => Ok(types::F64),
        Str => Ok(types::I128),
        MapIntInt | MapIntFloat | MapIntStr => Ok(ptr_ty),
        MapStrInt | MapStrFloat | MapStrStr => Ok(ptr_ty),
        IterInt | IterStr => err!("taking type of an iterator"),
    }
}

impl Jit for Generator {
    fn main_pointers(&mut self) -> Result<Stage<*const u8>> {
        Ok(self
            .mains
            .map_ref(|id| self.shared.module.get_finalized_function(*id)))
    }
}

/// Functions taking more globals than this keep the pointers to them in a stack slot rather than
/// in SSA values (see `Frame::globals_slot`).
const MAX_GLOBALS_IN_REGS: usize = 32;

/// Functions with more basic blocks than this keep their numeric locals in stack slots rather
/// than in SSA values. Generated programs (thousands of rules, each with a counter) otherwise have
/// thousands of values live across thousands of blocks, and register allocation takes time and
/// memory quadratic in the size of the program.
const LARGE_FUNCTION_BLOCKS: usize = 2000;

/// Functions with more arithmetic checks than this share a block for each kind of failure, whose
/// errors have no location (see `Frame::fail_blocks`).
const MAX_FAIL_BLOCKS: usize = 1024;

/// Loop-free functions with at least this many CLIF instructions are compiled with Cranelift's
/// `single_pass` register allocator instead of the default backtracking one.
///
/// Register allocation dominates the compile time of large programs, and `single_pass` is ~1.5x
/// faster at it, but it spills much more: a tight loop runs ~2.6x slower, and the main loop of a
/// 400-rule program ~1.3x slower per record. So it is only used where compile time is what
/// matters: huge functions without loops, whose code runs once per call (e.g. a `BEGIN` block
/// calling thousands of functions). Functions with loops, including the main record loop, always
/// use the backtracking allocator.
const SINGLE_PASS_MIN_INSTS: usize = 20_000;

/// Functions are compiled on the current thread unless there are at least this many CLIF
/// instructions outside of the largest function: otherwise starting threads costs more than it
/// saves (a one-liner compiles in well under 1ms, and one huge function cannot be split).
const PARALLEL_MIN_INSTS: usize = 20_000;

/// Whether `func` is compiled with the `single_pass` register allocator (see
/// `SINGLE_PASS_MIN_INSTS`).
///
/// Development only: `ZAWK_CLIF_SINGLE_PASS_INSTS=N` overrides the threshold for benchmarking and
/// testing; `0` compiles every function, loops or not, with `single_pass`, and a huge value turns
/// it off.
fn use_single_pass(threshold: Option<usize>, size: usize, loop_free: bool) -> bool {
    match threshold {
        Some(0) => true,
        Some(n) => loop_free && size >= n,
        None => loop_free && size >= SINGLE_PASS_MIN_INSTS,
    }
}

/// The number of threads compiling functions in parallel; development only:
/// `ZAWK_CLIF_THREADS=N` overrides it (1 compiles serially).
fn compile_threads(sizes: &[usize]) -> usize {
    let rest = sizes.iter().sum::<usize>() - sizes.iter().max().copied().unwrap_or(0);
    let threads = match std::env::var("ZAWK_CLIF_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        Some(n) => n,
        None if rest < PARALLEL_MIN_INSTS => 1,
        None => num_cpus::get(),
    };
    threads.clamp(1, sizes.len().max(1))
}

/// Compile one function's IR to machine code with `isa`.
fn compile_func(
    isa: &dyn TargetIsa,
    id: FuncId,
    func: Function,
    disasm: bool,
) -> Result<CompiledFunc> {
    let mut ctx = codegen::Context::for_function(func);
    ctx.set_disasm(disasm);
    ctx.compile(isa, &mut ControlPlane::default())
        .map_err(|e| CompileError::new(format!("cranelift compile error: {}", e.inner)))?;
    let code = ctx.compiled_code().expect("function was just compiled");
    Ok(CompiledFunc {
        id,
        alignment: code.buffer.min_alignment as u64,
        bytes: code.code_buffer().to_vec(),
        relocs: code
            .buffer
            .relocs()
            .iter()
            .map(|reloc| ModuleReloc::from_mach_reloc(reloc, &ctx.func, id))
            .collect(),
        vcode: code.vcode.clone(),
    })
}

/// Instructions that only compute numbers from numbers, with no side effects and no way to fail:
/// they may run on the wrapped-around result of an integer overflow that has not been checked yet
/// (see `View::defer_overflow_check`).
fn is_pure_numeric(inst: &compile::LL) -> bool {
    use crate::bytecode::Instr::*;
    use compile::Ty;
    matches!(
        inst,
        StoreConstInt(..)
            | StoreConstFloat(..)
            | IntToFloat(..)
            | AddInt(..)
            | AddFloat(..)
            | MinusInt(..)
            | MinusFloat(..)
            | MulInt(..)
            | MulFloat(..)
            | NegInt(..)
            | NegFloat(..)
            | Not(..)
            | LTInt(..)
            | LTFloat(..)
            | GTInt(..)
            | GTFloat(..)
            | LTEInt(..)
            | LTEFloat(..)
            | GTEInt(..)
            | GTEFloat(..)
            | EQInt(..)
            | EQFloat(..)
            | Mov(Ty::Int | Ty::Float, ..)
    )
}

/// The JIT builder, and the same target ISA with the `single_pass` register allocator (see
/// `SINGLE_PASS_MIN_INSTS`).
fn jit_builder() -> Result<(JITBuilder, OwnedTargetIsa)> {
    // Adapted from the cranelift source.
    let mut flag_builder = settings::builder();
    // Cranelift's optimizer (`opt_level = "speed"`: e-graph rewrites, GVN, LICM) is deliberately
    // off, and `-O` does not change it. Generated code calls into the runtime at almost every
    // instruction, so values that GVN shares across those calls (the stack pointer for the UDF
    // stack check, `stack_addr` of string slots, the runtime pointer) need callee-saved registers
    // or spill slots. Re-measured on aarch64 (cranelift 0.137) after the R1-R3 changes, with
    // pinned function alignment: "speed" executes 0-7% fewer instructions but is not faster:
    // `fib(32)` is 19% slower (one more callee-saved register saved/restored on every call,
    // including the base case), arithmetic, UDF float, and string loops are within +-2%. It also
    // makes compiling large functions ~50x slower (3000 rules: 0.24s -> 11.8s, 4.4GB RSS).
    // Measure again (see cranelift-optimize.md, R5) before turning it on.
    //
    // Development only (not a supported option): `ZAWK_CLIF_OPT=speed` overrides the optimization
    // level so the two settings can be compared without rebuilding.
    let opt_level = std::env::var("ZAWK_CLIF_OPT").unwrap_or_else(|_| "none".into());
    flag_builder
        .set("opt_level", &opt_level)
        .map_err(|e| err_raw!("invalid ZAWK_CLIF_OPT={:?}: {}", opt_level, e))?;
    cfg_if::cfg_if! {
        if #[cfg(target_arch = "aarch64")] {
            // See https://github.com/bytecodealliance/wasmtime/issues/2735
            flag_builder.set("is_pic", "false").unwrap();
            // Notes from cranelift source: "On at least AArch64, 'colocated' calls use
            // shorter-range relocations, which might not reach all definitions; we
            // can't handle that here, so we require long-range relocation types."
            flag_builder.set("use_colocated_libcalls", "false").unwrap();
        } else {
            flag_builder.set("is_pic", "true").unwrap();
        }
    }
    let isa_builder = cranelift_native::builder()
        .map_err(|msg| err_raw!("host machine is not supported by cranelift: {}", msg))?;
    flag_builder.enable("enable_llvm_abi_extensions").unwrap();
    // The IR verifier is a sizable fraction of compile time for large functions; keep it for
    // debug builds and tests only.
    if !cfg!(debug_assertions) {
        flag_builder.set("enable_verifier", "false").unwrap();
    }
    // Development only: extra comma-separated Cranelift settings, applied last, e.g.
    // `ZAWK_CLIF_FLAGS=log2_min_function_alignment=6` to pin code alignment while benchmarking.
    if let Ok(flags) = std::env::var("ZAWK_CLIF_FLAGS") {
        for kv in flags.split(',').map(str::trim).filter(|kv| !kv.is_empty()) {
            let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
            flag_builder
                .set(k, v)
                .map_err(|e| err_raw!("invalid ZAWK_CLIF_FLAGS entry {:?}: {}", kv, e))?;
        }
    }
    let mut single_pass_flags = flag_builder.clone();
    single_pass_flags
        .set("regalloc_algorithm", "single_pass")
        .unwrap();
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| err_raw!("failed to initialize cranelift isa: {:?}", e))?;
    let single_pass_isa = isa_builder
        .finish(settings::Flags::new(single_pass_flags))
        .map_err(|e| err_raw!("failed to initialize cranelift isa: {:?}", e))?;
    Ok((
        JITBuilder::with_isa(isa, default_libcall_names()),
        single_pass_isa,
    ))
}

impl Generator {
    pub(crate) fn init(typer: &mut Typer, _config: Config) -> Result<Generator> {
        // `config.opt_level` only affects the frontend (see `jit_builder`).
        let (builder, single_pass_isa) = jit_builder()?;
        let mut regstate = RegistrationState { builder };
        intrinsics::register_all(&mut regstate)?;
        let module = JITModule::new(regstate.builder);
        let cctx = module.make_context();
        let shared = Shared {
            module,
            func_ids: Default::default(),
            external_funcs: Default::default(),
            sig: cctx.func.signature.clone(),
            handles: Default::default(),
        };
        let mut global = Generator {
            shared,
            ctx: FunctionBuilderContext::new(),
            cctx,
            funcs: Default::default(),
            // placeholder
            mains: Stage::Main(FuncId::from_u32(0)),
            pending: Vec::new(),
            single_pass_isa,
        };
        global.define_functions(typer)?;
        let stage = match typer.stage() {
            Stage::Main(main) => Stage::Main(global.define_main_function("__frawk_main", main)?),
            Stage::Par {
                begin,
                main_loop,
                end,
            } => Stage::Par {
                begin: traverse(
                    begin.map(|off| global.define_main_function("__frawk_begin", off)),
                )?,
                main_loop: traverse(
                    main_loop.map(|off| global.define_main_function("__frawk_main_loop", off)),
                )?,
                end: traverse(end.map(|off| global.define_main_function("__frawk_end", off)))?,
            },
        };
        global.mains = stage;
        global.compile_pending()?;
        global
            .shared
            .module
            .finalize_definitions()
            .map_err(|err| CompileError::new(format!("{}", err)))?;
        Ok(global)
    }

    /// We get a set of UDFs that are idenfitied as "toplevel" or "main", but these will probably
    /// reference global variables, which we have compiled to take as function parameters. This
    /// method allocates those globals on the stack (while still taking a pointer to the runtime as
    /// a parameter) and then calls into that function.
    fn define_main_function(&mut self, name: &str, udf: usize) -> Result<FuncId> {
        // first, synthesize a `Prelude` matching a main function. This is pretty simple.
        let mut sig = Signature::new(self.cctx.func.signature.call_conv);
        let ptr_ty = self.shared.module.target_config().pointer_type();
        sig.params.push(AbiParam::new(ptr_ty));
        let res = self
            .shared
            .module
            .declare_function(name, Linkage::Export, &sig)
            .map_err(|e| CompileError::new(format!("failed to declare main function: {}", e)))?;
        let prelude = Prelude {
            sig,
            refs: smallvec![PLACEHOLDER],
            n_args: 0,
        };

        // And now we allocate global variables. First, grab the globals we need from the FuncInfo
        // stored for `udf`.
        let globals = self.shared.func_ids[udf].as_ref().unwrap().globals.clone();

        // We'll keep track of these variables and their types so we can drop them at the end.
        let mut vars = Vec::with_capacity(globals.len());

        // We'll reuse the existing function building machinery.
        let mut view = self.create_view(prelude);
        view.builder.switch_to_block(view.f.header_block);
        view.builder.seal_block(view.f.header_block);

        // Now, build each global variable "by hand". Allocate a variable for it, assign it to the
        // address of a default value of the type in question on the stack.
        for (reg, ty) in globals {
            view.f.n_vars += 1;
            let cl_ty = view.get_ty(ty);
            let ptr_ty = view.ptr_to(cl_ty);
            let var = view.builder.declare_var(ptr_ty);
            vars.push((var, ty));

            let slot = view.stack_slot_bytes(cl_ty.lane_bits() / 8);
            let default = view.default_value(ty)?;
            if let compile::Ty::Str = ty {
                view.store_string(slot, default);
            } else {
                let void_ptr_ty = view.void_ptr_ty();
                view.builder
                    .ins()
                    .stack_store(void_ptr_ty, default, slot, 0);
            }

            let addr = view.builder.ins().stack_addr(ptr_ty, slot, 0);
            view.builder.def_var(var, addr);
            view.f.vars.insert(
                (reg, ty),
                VarRef {
                    var,
                    kind: VarKind::Global,
                },
            );
        }

        view.call_udf(NumTy::try_from(udf).expect("function Id too large"), &[])?;
        for (var, ty) in vars {
            // `var` holds the address of the stack slot backing the global, not the value
            // itself. Strings are dropped through that pointer (`drop_str` takes a `*mut Str`),
            // but maps must be dropped by the map pointer stored in the slot.
            let addr = view.builder.use_var(var);
            if ty.is_array() {
                let map = view
                    .builder
                    .ins()
                    .load(types::I64, MemFlagsData::trusted(), addr, 0);
                view.drop_val(ty, map);
            } else {
                view.drop_val(ty, addr);
            }
        }
        view.builder.ins().return_(&[]);
        // The cold block of the stack check in `call_udf` is left unsealed (see `fail_if`).
        view.builder.seal_all_blocks();
        let frontend_config = view.shared.module.target_config();
        view.builder.finalize(frontend_config);
        // The wrapper itself is tiny; `single_pass` makes no difference either way.
        self.define_cur_function(res, false)?;
        Ok(res)
    }

    /// Queue the function just built in `cctx` for compilation (see `compile_pending`).
    fn define_cur_function(&mut self, id: FuncId, loop_free: bool) -> Result<()> {
        let func = mem::replace(&mut self.cctx.func, Function::new());
        self.pending.push(PendingFunc {
            id,
            func,
            loop_free,
        });
        self.shared.module.clear_context(&mut self.cctx);
        Ok(())
    }

    /// Compile every queued function to machine code and define it in the module.
    ///
    /// Code generation for one function does not depend on any other (calls between them are
    /// relocations resolved by `finalize_definitions`), so this runs on several threads for large
    /// programs, then defines the results in declaration order on this thread.
    fn compile_pending(&mut self) -> Result<()> {
        let pending = mem::take(&mut self.pending);
        // Development only: `ZAWK_CLIF_DISASM=1` prints the final machine code (vcode) of every
        // function to stderr, e.g. to see which values are spilled across calls.
        let disasm = std::env::var_os("ZAWK_CLIF_DISASM").is_some();
        let threshold = std::env::var("ZAWK_CLIF_SINGLE_PASS_INSTS")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        let sizes: Vec<usize> = pending.iter().map(|p| p.func.dfg.num_insts()).collect();
        let threads = compile_threads(&sizes);
        let default_isa: &dyn TargetIsa = self.shared.module.isa();
        let single_pass_isa: &dyn TargetIsa = &*self.single_pass_isa;
        let compile = |p: PendingFunc, size: usize| {
            let isa = if use_single_pass(threshold, size, p.loop_free) {
                single_pass_isa
            } else {
                default_isa
            };
            compile_func(isa, p.id, p.func, disasm)
        };

        let compiled: Vec<Result<CompiledFunc>> = if threads <= 1 {
            pending
                .into_iter()
                .zip(sizes)
                .map(|(p, size)| compile(p, size))
                .collect()
        } else {
            // Hand out the largest functions first so that one huge function (e.g. `BEGIN`)
            // starts right away instead of being picked up last and running alone.
            let mut order: Vec<usize> = (0..pending.len()).collect();
            order.sort_by_key(|&i| std::cmp::Reverse(sizes[i]));
            let slots: Vec<Mutex<Option<PendingFunc>>> =
                pending.into_iter().map(|f| Mutex::new(Some(f))).collect();
            let results: Vec<Mutex<Option<Result<CompiledFunc>>>> =
                slots.iter().map(|_| Mutex::new(None)).collect();
            let next = AtomicUsize::new(0);
            let worker = || {
                while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let p = slots[i].lock().unwrap().take().unwrap();
                    let res = compile(p, sizes[i]);
                    *results[i].lock().unwrap() = Some(res);
                }
            };
            std::thread::scope(|s| {
                for _ in 1..threads {
                    s.spawn(worker);
                }
                // The current thread is one of the workers.
                worker();
            });
            results
                .into_iter()
                .map(|r| r.into_inner().unwrap().expect("every function is compiled"))
                .collect()
        };

        for res in compiled {
            let CompiledFunc {
                id,
                alignment,
                bytes,
                relocs,
                vcode,
            } = res?;
            if let Some(vcode) = vcode {
                eprintln!("; function {:?}\n{}", id, vcode);
            }
            self.shared
                .module
                .define_function_bytes(id, alignment, &bytes, &relocs)
                .map_err(|e| CompileError::new(e.to_string()))?;
        }
        Ok(())
    }

    fn define_functions(&mut self, typer: &mut Typer) -> Result<()> {
        // Import every intrinsic once, before any function body (or main function) refers to them
        // through `external_funcs`.
        intrinsics::register_all(&mut self.shared)?;
        self.declare_local_funcs(typer)?;
        for (i, frame) in typer.frames.iter().enumerate() {
            if let Some(prelude) = self.funcs[i].take() {
                let view = self.create_view(prelude);
                view.gen_function_body(frame)?;
                // func_id and prelude entries should be initialized in lockstep.
                let id = self.shared.func_ids[i].as_ref().unwrap().func_id;
                let loop_free = !petgraph::algo::is_cyclic_directed(&frame.cfg);
                self.define_cur_function(id, loop_free)?;
            }
        }
        Ok(())
    }

    /// Initialize a new user-defined function and prepare it for full code generation.
    fn create_view(&mut self, Prelude { sig, refs, n_args }: Prelude) -> View<'_> {
        // Initialize a frame for the function at the given offset, declare variables corresponding
        // to globals and params, return a View to proceed with the rest of code generation.
        let n_params = sig.params.len();
        let param_tys: SmallVec<[(Ref, Type); 5]> = refs
            .iter()
            .cloned()
            .zip(sig.params.iter().map(|p| p.value_type))
            .collect();
        self.cctx.func.signature = sig;
        let mut builder = FunctionBuilder::new(&mut self.cctx.func, &mut self.ctx);
        let entry_block = builder.create_block();
        let header_block = builder.create_block();
        let mut res = View {
            f: Frame {
                n_params,
                entry_block,
                header_block,
                // this will get overwritten in process_args
                runtime: Variable::new(0),
                runtime_param: Value::from_u32(0),
                fail_blocks: Default::default(),
                func_refs: Default::default(),
                site: 0,
                // Arguments are set up before the runtime is available, and cannot fail.
                stored_site: Some(0),
                pending_overflow: None,
                n_vars: 0,
                vars: Default::default(),
                iters: Default::default(),
                header_actions: Default::default(),
                str_slots: Default::default(),
                globals_slot: None,
                global_offsets: Default::default(),
                numbers_in_memory: false,
                num_slots: Default::default(),
            },
            builder,
            shared: &mut self.shared,
        };
        res.process_args(param_tys.into_iter(), n_args);
        res
    }

    /// Declare non-main functions and generate corresponding [`Prelude`]s, but do not generate
    /// their bodies.
    fn declare_local_funcs(&mut self, typer: &mut Typer) -> Result<()> {
        let globals = typer.get_global_refs();
        let cc = self.cctx.func.signature.call_conv;
        let ptr_ty = self.shared.module.target_config().pointer_type();
        for (i, (info, refs)) in typer.func_info.iter().zip(globals.iter()).enumerate() {
            if !typer.frames[i].is_called {
                self.funcs.push(None);
                self.shared.func_ids.push(None);
                continue;
            }
            let mut sig = Signature::new(cc);
            let total_args = info.arg_tys.len() + refs.len() + 1 /* runtime */;
            sig.params.reserve(total_args);
            // Used in FuncInfo to let callers know which values to pass.
            let mut globals = SmallVec::with_capacity(refs.len());
            let mut arg_refs = SmallVec::with_capacity(total_args);

            // Used in Prelude to provide enough information to initialize variables corresponding
            // to function parameters
            let n_args = info.arg_tys.len();

            let name = format!("udf{}", i);

            // Build up a signature; there are three parts to a user-defined function parameter
            // list (in order):
            // 1. Function-level parameters,
            // 2. Pointers to global variables required by the function,
            // 3. A pointer to the runtime variable
            //
            // All functions are typed to return a single value.
            for r in typer.frames[i]
                .arg_regs
                .iter()
                .cloned()
                .zip(info.arg_tys.iter().cloned())
            {
                let param = ty_to_param(r.1, ptr_ty)?;
                sig.params.push(param);
                arg_refs.push(r);
            }
            for r in refs.iter().cloned() {
                globals.push(r);
                // All globals are passed as pointers
                sig.params.push(AbiParam::new(ptr_ty));
                arg_refs.push(r);
            }
            // Put a placeholder in for the last argument
            arg_refs.push(PLACEHOLDER);

            sig.params.push(AbiParam::new(ptr_ty)); // runtime
            sig.returns
                .push(AbiParam::new(ty_to_clifty(info.ret_ty, ptr_ty)?));

            // Now, to create a function and prelude
            let func_id = self
                .shared
                .module
                .declare_function(name.as_str(), Linkage::Local, &sig)
                .map_err(|e| CompileError::new(format!("cranelift module error: {}", e)))?;

            self.funcs.push(Some(Prelude {
                sig,
                n_args,
                refs: arg_refs,
            }));
            self.shared
                .func_ids
                .push(Some(FuncInfo { globals, func_id }));
        }
        Ok(())
    }
}

macro_rules! external {
    ($name:ident) => {
        crate::codegen::intrinsics::$name as *const u8
    };
}

impl<'a> View<'a> {
    fn stack_slot_bytes(&mut self, bytes: u32) -> StackSlot {
        debug_assert!(bytes > 0); // This signals a bug; all frawk types have positive size.
        let data = StackSlotData::new(StackSlotKind::ExplicitSlot, bytes, 0);
        self.builder.create_sized_stack_slot(data)
    }

    /// An array on the stack of pointers to the strings in `args`, for intrinsics that take a
    /// variable number of strings: its address and length.
    fn str_ptr_array(&mut self, args: &[StrReg]) -> Result<(Value, Value)> {
        let len = i32::try_from(args.len()).expect("too many string arguments") as u32;
        let slot_size = mem::size_of::<usize>() as i32;
        // Stack slots must be non-empty: allocate at least one entry for an empty `args`.
        let bytes = len
            .max(1)
            .checked_mul(slot_size as u32)
            .expect("too many string arguments");
        let slot = self.stack_slot_bytes(bytes);
        let void_ptr_ty = self.void_ptr_ty();
        for (ix, reg) in args.iter().cloned().enumerate() {
            let arg = self.get_val(reg.reflect())?;
            self.builder
                .ins()
                .stack_store(void_ptr_ty, arg, slot, ix as i32 * slot_size);
        }
        let addr = self.builder.ins().stack_addr(void_ptr_ty, slot, 0);
        Ok((addr, self.const_int(len as _)))
    }

    fn gen_function_body(mut self, insts: &compile::Frame) -> Result<()> {
        let nodes = insts.cfg.raw_nodes();
        self.f.numbers_in_memory = nodes.len() > LARGE_FUNCTION_BLOCKS;
        let bbs: Vec<_> = (0..nodes.len())
            .map(|_| self.builder.create_block())
            .collect();
        // Seal blocks as soon as all of their predecessors have been generated: lookups of
        // variables in sealed blocks are cheap, while lookups in unsealed blocks add block
        // parameters that are only resolved (and mostly removed) at seal time. Leaving every block
        // unsealed until the end makes compile time superlinear in the size of the program.
        //
        // Local variable initializations live in the header block, which is only filled in at the
        // end (we discover locals during code generation). To be able to seal the body blocks
        // early anyway, we route header -> bbs[0] through an empty `pre` block that stays unsealed
        // until the header is filled in: variable lookups from the body stop at `pre`, and are
        // resolved against the header's definitions when `pre` is sealed.
        let pre_block = self.builder.create_block();
        let mut pending_preds = vec![0usize; nodes.len()];
        for e in insts.cfg.raw_edges() {
            pending_preds[e.target().index()] += 1;
        }
        self.builder.switch_to_block(pre_block);
        if crate::common::backtrace_enabled() {
            let int_ty = self.get_ty(compile::Ty::Int);
            let func = self.builder.ins().iconst(int_ty, i64::from(insts.id()));
            let rt = self.f.runtime_param;
            self.call_unlocated(external!(trace_enter), &[rt, func]);
        }
        self.builder.ins().jump(bbs[0], &[]);
        for (i, n) in pending_preds.iter().enumerate() {
            if *n == 0 {
                self.builder.seal_block(bbs[i]);
            }
        }

        let mut to_visit: Vec<_> = (0..nodes.len()).collect();
        let mut to_visit_next = Vec::with_capacity(1);

        for round in 0..2 {
            for i in to_visit.drain(..) {
                let node = &nodes[i];
                if node.weight.exit && round == 0 {
                    // We defer processing exit nodes to the end.
                    to_visit_next.push(i);
                    continue;
                }
                self.builder.switch_to_block(bbs[i]);
                self.f.site = 0;
                self.f.stored_site = None;
                for inst in &node.weight.insts {
                    match inst {
                        Either::Right(compile::HighLevel::Loc(site)) => {
                            // Overflow checks are combined within a statement only, so that they
                            // report the right one.
                            if self.f.fail_blocks.len() < MAX_FAIL_BLOCKS {
                                self.flush_overflow_check();
                            }
                            self.f.site = *site;
                        }
                        Either::Left(ll) => {
                            if !is_pure_numeric(ll) {
                                self.flush_overflow_check();
                            }
                            self.gen_ll_inst(ll)?
                        }
                        Either::Right(hl) => {
                            self.flush_overflow_check();
                            self.gen_hl_inst(hl)?
                        }
                    }
                }
                self.flush_overflow_check();
                // branch-related metadata
                let mut tcase: Option<(Ref, Block)> = None;
                let mut ecase: Option<Block> = None;
                // (is the `tcase` edge, successor node index)
                let mut succs: SmallVec<[(bool, usize); 2]> = SmallVec::new();

                let mut walker = insts.cfg.neighbors(NodeIx::new(i)).detach();
                while let Some(e) = walker.next_edge(&insts.cfg) {
                    let (_, next) = insts.cfg.edge_endpoints(e).unwrap();
                    let bb = bbs[next.index()];
                    if let Some(e) = *insts.cfg.edge_weight(e).unwrap() {
                        tcase = Some(((e, compile::Ty::Int), bb));
                        succs.push((true, next.index()));
                    } else {
                        ecase = Some(bb);
                        succs.push((false, next.index()));
                    }
                }

                // Phi nodes in a successor that refer back to the current block are lowered to
                // full `mov`s (with `skip_drop=false`): the phi target is an ordinary local, so
                // the reference taken here is released either by the next assignment to it or by
                // `drop_all` at the end of the function.
                //
                // The moves must only run on the edge into the successor that owns the phi. For
                // an unconditional jump that is just the end of the current block. For a
                // conditional branch we split the edge: the moves go into a fresh block that
                // runs only when that edge is taken, and that then jumps to the successor.
                // (Emitting them before the `brif` would perform the moves for *both* successors
                // on every path, which is only harmless as long as no phi target is live on the
                // other edge and refcounts happen to balance.) The branch condition is also
                // evaluated before any move, so a move can never clobber it.
                //
                // The movs within one edge are emitted sequentially, not as a parallel copy.
                // That is only correct because no phi argument is the target of another phi in
                // the same successor block (no "swap problem"): the frontend keeps the `Mov`s
                // that feed phis. If copy propagation is ever added upstream of this, these must
                // become a parallel copy.
                if tcase.is_none() {
                    for &(_, next) in succs.iter() {
                        self.gen_phi_moves(nodes, i, next)?;
                    }
                    if let Some(ecase) = ecase {
                        self.branch(None, ecase)?;
                    }
                } else {
                    let mut edge_blocks: SmallVec<[(Block, usize); 2]> = SmallVec::new();
                    for &(is_t, next) in succs.iter() {
                        if !Self::has_phi_moves(nodes, i, next) {
                            continue;
                        }
                        let edge = self.builder.create_block();
                        edge_blocks.push((edge, next));
                        if is_t {
                            if let Some((_, b)) = tcase.as_mut() {
                                *b = edge;
                            }
                        } else {
                            ecase = Some(edge);
                        }
                    }
                    let Some(ecase) = ecase else {
                        return err!("conditional branch without a fallthrough successor");
                    };
                    self.branch(tcase, ecase)?;
                    for (edge, next) in edge_blocks {
                        self.builder.switch_to_block(edge);
                        // Its only predecessor (the current block) is already terminated.
                        self.builder.seal_block(edge);
                        self.gen_phi_moves(nodes, i, next)?;
                        self.builder.ins().jump(bbs[next], &[]);
                    }
                }

                let mut walker = insts.cfg.neighbors(NodeIx::new(i)).detach();
                while let Some(e) = walker.next_edge(&insts.cfg) {
                    let (_, next) = insts.cfg.edge_endpoints(e).unwrap();
                    let n = &mut pending_preds[next.index()];
                    *n -= 1;
                    if *n == 0 {
                        self.builder.seal_block(bbs[next.index()]);
                    }
                }
            }
            mem::swap(&mut to_visit, &mut to_visit_next);
        }

        // Finally, fill in our "header block" containing variable initializations and jump to
        // bbs[0].
        self.builder.switch_to_block(self.f.header_block);
        self.builder.seal_block(self.f.header_block);
        self.execute_actions()?;
        self.builder.ins().jump(pre_block, &[]);
        self.builder.seal_block(pre_block);
        // Normally a no-op; covers any block whose predecessors we did not account for.
        self.builder.seal_all_blocks();
        if DUMP_IR {
            eprintln!("{}", self.builder.func);
        }
        let frontend_config = self.shared.module.target_config();
        self.builder.finalize(frontend_config);
        Ok(())
    }

    /// Does successor node `next` have a phi node with an argument flowing in from node `cur`?
    fn has_phi_moves(
        nodes: &[petgraph::graph::Node<compile::Node<'_>>],
        cur: usize,
        next: usize,
    ) -> bool {
        nodes[next]
            .weight
            .insts
            .iter()
            .map_while(|inst| match inst {
                Either::Right(compile::HighLevel::Phi(_, _, preds)) => Some(preds),
                _ => None,
            })
            .any(|preds| preds.iter().any(|(bb, _)| bb.index() == cur))
    }

    /// Emit the moves implementing the phi nodes of successor node `next` for the edge coming
    /// from node `cur`, at the current insertion point.
    fn gen_phi_moves(
        &mut self,
        nodes: &[petgraph::graph::Node<compile::Node<'_>>],
        cur: usize,
        next: usize,
    ) -> Result<()> {
        for inst in &nodes[next].weight.insts {
            if let Either::Right(compile::HighLevel::Phi(dst_reg, ty, preds)) = inst {
                for src_reg in
                    preds.iter().filter_map(
                        |(bb, reg)| {
                            if bb.index() == cur { Some(*reg) } else { None }
                        },
                    )
                {
                    self.mov_inner(*ty, *dst_reg, src_reg, /*skip_drop=*/ false)?;
                }
            } else {
                // Phis all go at the top of a block: stop at the first non-phi instruction.
                break;
            }
        }
        Ok(())
    }

    /// If `tcase` is set, jump to the given block if the given value is non-zero. Regardless, jump
    /// unconditionally to `ecase`.
    fn branch(&mut self, tcase: Option<(Ref, Block)>, ecase: Block) -> Result<()> {
        if let Some((cond, b)) = tcase {
            let cv = self.get_val(cond)?;
            let cv = self.peel_bool(cv);
            self.builder.ins().brif(cv, b, &[], ecase, &[]);
        } else {
            self.builder.ins().jump(ecase, &[]);
        }
        Ok(())
    }

    /// Assign each incoming parameter to a Variable and an appropriate binding in the `vars` map.
    ///
    /// n_args signifies the length of the prefix of `param_tys` corresponding to
    /// frawk-function-level parameters, where the remaining arguments contain global variables and
    /// a pointer to the runtime.
    fn process_args(&mut self, param_tys: impl Iterator<Item = (Ref, Type)>, n_args: usize) {
        self.builder
            .append_block_params_for_function_params(self.f.entry_block);
        self.builder.switch_to_block(self.f.entry_block);
        self.builder.seal_block(self.f.entry_block);

        // need to copy params because we borrow builder mutably in the loop body.
        let params: SmallVec<[Value; 5]> = self
            .builder
            .block_params(self.f.entry_block)
            .iter()
            .cloned()
            .collect();
        let n_globals = self.f.n_params.saturating_sub(n_args + 1);
        if n_globals > MAX_GLOBALS_IN_REGS {
            let ptr_bytes = self.void_ptr_ty().bytes();
            let slot = self.stack_slot_bytes(ptr_bytes * n_globals as u32);
            self.f.globals_slot = Some(slot);
        }
        for (i, (val, (rf, ty))) in params.into_iter().zip(param_tys).enumerate() {
            self.f.n_vars += 1;
            let var = self.builder.declare_var(ty);
            self.builder.def_var(var, val);
            if i == self.f.n_params - 1 {
                // runtime
                self.f.runtime = var;
                self.f.runtime_param = val;
            } else if i >= n_args {
                // global
                if let Some(slot) = self.f.globals_slot {
                    let offset = ty.bytes() * (i - n_args) as u32;
                    let ptr_ty = self.void_ptr_ty();
                    self.builder
                        .ins()
                        .stack_store(ptr_ty, val, slot, offset as i32);
                    self.f.global_offsets[var] = Some(offset);
                }
                self.f.vars.insert(
                    rf,
                    VarRef {
                        var,
                        kind: VarKind::Global,
                    },
                );
            } else if let compile::Ty::Str = rf.1 {
                // String args arrive as a pointer to the caller's slot. Scalars are passed by
                // value in AWK, so copy the string into a slot owned by this frame (taking a new
                // reference). Otherwise in-place writes such as `sub`/`gsub` on the parameter
                // would clobber the caller's variable.
                self.ref_val(compile::Ty::Str, val);
                let str_ty = self.get_ty(compile::Ty::Str);
                let s = self.builder.ins().load(str_ty, STR_MEM_FLAGS, val, 0);
                let slot = self.stack_slot_bytes(mem::size_of::<runtime::Str>() as u32);
                self.store_string(slot, s);
                self.f.str_slots[var] = Some(slot);
                self.f.vars.insert(
                    rf,
                    VarRef {
                        var,
                        kind: VarKind::Local { skip_drop: false },
                    },
                );
            } else {
                // normal arg. These behave like normal variables, except we do not drop them (they
                // are, in effect, borrowed).
                self.f.vars.insert(
                    rf,
                    VarRef {
                        var,
                        kind: VarKind::Param,
                    },
                );
            }
        }
        self.builder.ins().jump(self.f.header_block, &[]);
    }

    /// Issue end-of-function drop instructions to all local variables that have (a) a non-trivial
    /// drop procedure and (b) have not been marked `skip_drop`.
    fn drop_all(&mut self) {
        let mut drops = Vec::new();
        for ((_, ty), VarRef { var, kind }) in self.f.vars.iter() {
            if let VarKind::Local { skip_drop: false } = kind
                && (ty.is_array() || matches!(ty, compile::Ty::Str)) {
                    drops.push((*ty, *var));
                }
        }
        for (ty, var) in drops {
            let val = self.var_val(var);
            // NB: We could probably refactor drop_val to only borrow non-f.vars fields and then
            // avoid the auxiliary vector, but life is short, and we will only call this function
            // once per live UDF.
            self.drop_val(ty, val);
        }
    }

    /// Call a frawk-level (as opposed to builtin/external) function.
    fn call_udf(&mut self, id: NumTy, args: &[Ref]) -> Result<Value> {
        // Report deep recursion as a fatal error rather than overflowing the native stack. The
        // limit is cached in the runtime, so the check is a load and a compare (no call).
        let ptr_ty = self.void_ptr_ty();
        let rt = self.f.runtime_param;
        let offset = std::mem::offset_of!(super::intrinsics::Runtime, stack_limit) as i32;
        let limit = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), rt, offset);
        let sp = self.builder.ins().get_stack_pointer(ptr_ty);
        let exhausted = self.builder.ins().icmp(IntCC::UnsignedLessThan, sp, limit);
        self.fail_if(exhausted, external!(stack_overflow));
        if crate::common::backtrace_enabled() {
            // `trace_enter` in the callee records the location of this call.
            self.ensure_site_stored();
        }
        let mut to_pass = SmallVec::<[Value; 6]>::with_capacity(args.len() + 1);
        for arg in args.iter().cloned() {
            let v = self.get_val(arg)?;
            to_pass.push(v);
        }
        let FuncInfo { globals, func_id } = self.shared.func_ids[id as usize]
            .as_ref()
            .expect("all referenced functions must be declared");
        let func_id = *func_id;
        let mut global_vars = SmallVec::<[Variable; 5]>::with_capacity(globals.len());
        for global in globals {
            // We don't use get_val here because we want to pass the pointer to the global, and
            // get_val will issue a load.
            match self.f.vars.get(global) {
                Some(VarRef {
                    var,
                    kind: VarKind::Global,
                    ..
                }) => global_vars.push(*var),
                _ => return err!("internal error, functions disagree on if reference is global"),
            }
        }
        for var in global_vars {
            let ptr = self.var_val(var);
            to_pass.push(ptr);
        }
        to_pass.push(self.builder.use_var(self.f.runtime));
        let fref = self.func_ref(func_id);
        let call_inst = self.builder.ins().call(fref, &to_pass[..]);
        // The callee moved on from this location.
        self.f.stored_site = None;
        Ok(self
            .builder
            .inst_results(call_inst)
            .iter()
            .cloned()
            .next()
            .expect("all UDFs must return a value"))
    }

    /// Translate a high-level instruction. If the instruction is a `Ret`, we return the returned
    /// value for further processing. We want to process returns last because we can only be sure
    /// that the `drop_all` method will catch all relevant local variables once we have processed
    /// all of the other instructions.
    fn gen_hl_inst(&mut self, inst: &compile::HighLevel) -> Result<()> {
        use compile::HighLevel::*;
        match inst {
            Call {
                func_id,
                dst_reg,
                dst_ty,
                args,
            } => {
                let res = self.call_udf(*func_id, args.as_slice())?;
                self.bind_val((*dst_reg, *dst_ty), res)?;
                Ok(())
            }
            Ret(reg, ty) => {
                let mut v = self.get_val((*reg, *ty))?;
                let test = self.f.vars.get_mut(&(*reg, *ty)).map(|x| {
                    // if this is a local, we want to avoid dropping it.
                    x.kind.skip_drop();
                    &x.kind
                });
                if let Some(VarKind::Param) | Some(VarKind::Global) = test {
                    // This was passed in as a parameter, so us returning it will introduce a new
                    // reference.
                    self.ref_val(*ty, v);
                }
                if let compile::Ty::Str = ty {
                    let str_ty = self.get_ty(*ty);
                    v = self.builder.ins().load(str_ty, STR_MEM_FLAGS, v, 0);
                }
                self.drop_all();
                // Free key arrays of loops left early (e.g. `return` inside `for (k in a)`).
                let mut iters: Vec<Ref> = self.f.iters.keys().cloned().collect();
                iters.sort_unstable_by_key(|r| r.0);
                for iter in iters {
                    self.drop_iter_if_live(iter)?;
                }
                if crate::common::backtrace_enabled() {
                    let rt = self.f.runtime_param;
                    self.call_unlocated(external!(trace_leave), &[rt]);
                }
                self.builder.ins().return_(&[v]);
                Ok(())
            }
            // Handled by `gen_function_body`.
            Loc(_) => Ok(()),
            DropIter(reg, ty) => self.drop_iter_if_live((*reg, *ty)),
            // Phis are handled in predecessor blocks
            Phi(..) => Ok(()),
        }
    }

    fn default_value(&mut self, ty: compile::Ty) -> Result<Value> {
        use compile::Ty::*;
        match ty {
            Null | Int => Ok(self.const_int(0)),
            Float => Ok(self.builder.ins().f64const(0.0)),
            Str => {
                // Unassigned string variables hold the uninitialized value. cranelift does not
                // currently support iconst for I128.
                let bits = crate::runtime::str_impl::UNINIT_BITS;
                let low = self.builder.ins().iconst(types::I64, bits as i64);
                let high = self.builder.ins().iconst(types::I64, (bits >> 64) as i64);
                Ok(self.builder.ins().iconcat(low, high))
            }
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                let alloc_fn = match ty {
                    MapIntInt => external!(alloc_intint),
                    MapIntFloat => external!(alloc_intfloat),
                    MapIntStr => external!(alloc_intstr),
                    MapStrInt => external!(alloc_strint),
                    MapStrFloat => external!(alloc_strfloat),
                    MapStrStr => external!(alloc_strstr),
                    _ => unreachable!(),
                };
                Ok(self.call_external(alloc_fn, &[]))
            }
            IterInt | IterStr => err!("iterators do not have default values"),
        }
    }

    fn store_string(&mut self, ss: StackSlot, v: Value) {
        let str_ty = self.get_ty(compile::Ty::Str);
        let ptr_ty = self.ptr_to(str_ty);
        // We get an error if we do a direct stack_store here
        let addr = self.builder.ins().stack_addr(ptr_ty, ss, 0);
        self.builder.ins().store(STR_MEM_FLAGS, v, addr, 0);
    }

    /// Read the current value of a variable. For local strings this is the (constant) address of
    /// the string's stack slot.
    fn var_val(&mut self, var: Variable) -> Value {
        if let Some(slot) = self.f.str_slots[var] {
            let ptr_ty = self.void_ptr_ty();
            self.builder.ins().stack_addr(ptr_ty, slot, 0)
        } else if let Some((slot, ty)) = self.f.num_slots[var] {
            let ptr_ty = self.void_ptr_ty();
            self.builder.ins().stack_load(ptr_ty, ty, slot, 0)
        } else if let Some(offset) = self.f.global_offsets[var] {
            let ptr_ty = self.void_ptr_ty();
            let slot = self.f.globals_slot.unwrap();
            self.builder
                .ins()
                .stack_load(ptr_ty, ptr_ty, slot, offset as i32)
        } else {
            self.builder.use_var(var)
        }
    }

    /// Assign `v` to the local variable `var`.
    fn def_local(&mut self, var: Variable, v: Value) {
        if let Some((slot, _)) = self.f.num_slots[var] {
            let ptr_ty = self.void_ptr_ty();
            self.builder.ins().stack_store(ptr_ty, v, slot, 0);
        } else {
            self.builder.def_var(var, v);
        }
    }

    fn execute_actions(&mut self) -> Result<()> {
        // Iterators start out empty: a null `base` means "no key array to free".
        let iters: Vec<IterState> = self.f.iters.values().cloned().collect();
        for IterState { bytes, cur, base } in iters {
            let zero = self.const_int(0);
            self.builder.def_var(bytes, zero);
            self.builder.def_var(cur, zero);
            let ptr_ty = self.void_ptr_ty();
            let null = self.builder.ins().iconst(ptr_ty, 0);
            self.builder.def_var(base, null);
        }
        let header_actions = mem::take(&mut self.f.header_actions);
        for EntryDeclaration { var, ty } in header_actions {
            use compile::Ty::*;
            let default_v = self.default_value(ty)?;
            match ty {
                Null | Int | Float => self.def_local(var, default_v),
                Str => {
                    // The stack slot was allocated in `declare_local`; initialize it.
                    let slot = self.f.str_slots[var].expect("local string without a stack slot");
                    self.store_string(slot, default_v);
                }
                MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                    self.builder.def_var(var, default_v);
                }
                IterInt | IterStr => return err!("attempting to default-initialize iterator type"),
            }
        }
        Ok(())
    }

    /// Initialize the `Variable` associated with a non-iterator local variable of type `ty`.
    fn declare_local(&mut self, ty: compile::Ty) -> Result<Variable> {
        use compile::Ty::*;
        let cl_ty = self.get_ty(ty);
        let next_var = match ty {
            Int | Float if self.f.numbers_in_memory => {
                let var = self.builder.declare_var(cl_ty);
                let slot = self.stack_slot_bytes(cl_ty.bytes());
                self.f.num_slots[var] = Some((slot, cl_ty));
                var
            }
            Null | Int | Float => self.builder.declare_var(cl_ty),
            Str => {
                let ptr_ty = self.ptr_to(cl_ty);
                let var = self.builder.declare_var(ptr_ty);
                let slot = self.stack_slot_bytes(mem::size_of::<runtime::Str>() as u32);
                self.f.str_slots[var] = Some(slot);
                var
            }
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                self.builder.declare_var(cl_ty)
            }
            IterInt | IterStr => return err!("iterators cannot be declared"),
        };
        self.f.n_vars += 1;
        // Remember to allocate/initialize this variable in the header
        self.f
            .header_actions
            .push(EntryDeclaration { ty, var: next_var });
        Ok(next_var)
    }

    /// Construct an [`IterState`] corresponding to an iterator of type `ty`.
    fn declare_iterator(&mut self, ty: compile::Ty) -> Result<IterState> {
        use compile::Ty::*;
        match ty {
            IterStr | IterInt => {
                self.f.n_vars += 3;
                let bytes = self.builder.declare_var(types::I64);
                let cur = self.builder.declare_var(types::I64);
                let void_ptr_ty = self.void_ptr_ty();
                let base = self.builder.declare_var(void_ptr_ty);
                Ok(IterState { bytes, cur, base })
            }
            Null | Int | Float | Str | MapIntInt | MapIntFloat | MapIntStr | MapStrInt
            | MapStrFloat | MapStrStr => err!(
                "attempting to declare iterator variable for non-iterator type: {:?}",
                ty
            ),
        }
    }

    /// Increment the refcount of the value `v` of type `ty`.
    ///
    /// If `ty` is not an array or string type, this method is a noop.
    fn ref_val(&mut self, ty: compile::Ty, v: Value) {
        use compile::Ty::*;
        let func = match ty {
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                external!(ref_map)
            }
            Str => return self.str_refcount(v, false),
            Null | Int | Float | IterInt | IterStr => return,
        };
        self.call_external_void(func, &[v]);
    }

    /// Decrement the refcount of the value `v` of type `ty`.
    ///
    /// If `ty` is not an array or string type, this method is a noop.
    fn drop_val(&mut self, ty: compile::Ty, v: Value) {
        use compile::Ty::*;
        let func = match ty {
            MapIntInt => external!(drop_intint),
            MapIntFloat => external!(drop_intfloat),
            MapIntStr => external!(drop_intstr),
            MapStrInt => external!(drop_strint),
            MapStrFloat => external!(drop_strfloat),
            MapStrStr => external!(drop_strstr),
            Str => return self.str_refcount(v, true),
            Null | Int | Float | IterInt | IterStr => return,
        };
        self.call_external_void(func, &[v]);
    }

    /// Increment (or, if `drop`, decrement) the refcount of the string at `ptr`.
    ///
    /// Most strings (fields, strings of at most 15 bytes, literals) are `Inline` or `Literal`,
    /// whose refcount operations do nothing: the tag is checked inline, and only the other
    /// strings go through a call.
    fn str_refcount(&mut self, ptr: Value, drop: bool) {
        if self.f.numbers_in_memory {
            // Very large functions avoid splitting blocks (see `LARGE_FUNCTION_BLOCKS`).
            let func = if drop {
                external!(drop_str)
            } else {
                external!(ref_str)
            };
            self.call_external_void(func, &[ptr]);
            return;
        }
        // The tag is in the low 3 bits of the first word of a `Str` (see `StrRep`).
        let hi = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::trusted(), ptr, 0);
        let tag = self.builder.ins().band_imm_u(hi, 7);
        // `Inline` is 0 and `Literal` is 1.
        let nontrivial = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::UnsignedGreaterThan, tag, 1);
        let slow_block = self.builder.create_block();
        let cont_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(nontrivial, slow_block, &[], cont_block, &[]);
        self.builder.seal_block(slow_block);
        self.builder.switch_to_block(slow_block);
        let stored_site = self.f.stored_site;
        if drop {
            self.call_external_void(external!(drop_str_slow), &[ptr, tag]);
        } else {
            self.call_external_void(external!(ref_str), &[ptr]);
        }
        // The location is only stored on the slow path.
        if self.f.stored_site != stored_site {
            self.f.stored_site = None;
        }
        self.builder.ins().jump(cont_block, &[]);
        self.builder.seal_block(cont_block);
        self.builder.switch_to_block(cont_block);
    }

    /// Call and external function that returns a value.
    ///
    /// Panics if `func` has not been registered as an external function, or if it was not
    /// registered as returning a single value.
    fn call_external(&mut self, func: *const u8, args: &[Value]) -> Value {
        let inst = self.call_inst(func, args);
        let mut iter = self.builder.inst_results(inst).iter().cloned();
        let ret = iter.next().expect("expected return value");
        // For now, we expect all functions to have a single return value.
        debug_assert!(iter.next().is_none());
        ret
    }

    /// Call and external function that does not return a value.
    ///
    /// Panics if `func` has not been registered as an external function, or if it was not
    /// registered as returning a single value.
    fn call_external_void(&mut self, func: *const u8, args: &[Value]) {
        let _inst = self.call_inst(func, args);
        debug_assert!(self.builder.inst_results(_inst).iter().next().is_none());
    }

    /// Call an external function, which can report the location of the code being generated.
    fn call_inst(&mut self, func: *const u8, args: &[Value]) -> cranelift_codegen::ir::Inst {
        self.ensure_site_stored();
        self.call_unlocated(func, args)
    }

    /// Store the location of the code being generated in the runtime, unless it is there already.
    fn ensure_site_stored(&mut self) {
        // Code zawk adds around the program has no location, and only fails reading the input,
        // which clears the location.
        if self.f.site != 0 && self.f.stored_site != Some(self.f.site) {
            self.store_site(self.f.site);
            self.f.stored_site = Some(self.f.site);
        }
    }

    fn store_site(&mut self, site: u32) {
        let site = self.builder.ins().iconst(types::I32, i64::from(site));
        let rt = self.f.runtime_param;
        let offset = std::mem::offset_of!(super::intrinsics::Runtime, site) as i32;
        self.builder
            .ins()
            .store(MemFlagsData::trusted(), site, rt, offset);
    }

    fn call_unlocated(&mut self, func: *const u8, args: &[Value]) -> cranelift_codegen::ir::Inst {
        let id = self.shared.external_funcs[&func];
        let fref = self.func_ref(id);
        self.builder.ins().call(fref, args)
    }

    /// The reference to the function `id` in the current function, imported on first use.
    fn func_ref(&mut self, id: FuncId) -> FuncRef {
        if let Some(fref) = self.f.func_refs.get(&id) {
            return *fref;
        }
        let fref = self
            .shared
            .module
            .declare_func_in_func(id, self.builder.func);
        self.f.func_refs.insert(id, fref);
        fref
    }

    /// frawk does not have booleans, so for now we always convert the results of comparison
    /// operations back to integers.
    ///
    /// NB: It would be interesting and likely useful to add a "bool" type (with consequent
    /// coercions).
    ///
    /// The results of `icmp`/`fcmp` are 0 or 1, so a zero extension suffices; lowering usually
    /// folds it into the `cset`/`setcc` of the comparison.
    fn bool_to_int(&mut self, b: Value) -> Value {
        let int_ty = self.get_ty(compile::Ty::Int);
        self.builder.ins().uextend(int_ty, b)
    }

    /// If `v` is a boolean widened by `bool_to_int`, return the narrow boolean instead. Branching
    /// on it directly lets lowering fuse the comparison with the branch (`cmp` + `b.cond`)
    /// rather than materializing 0/1 and testing it again. This is always sound: the narrow value
    /// dominates the `uextend`, and both are non-zero exactly when the other one is.
    fn peel_bool(&self, v: Value) -> Value {
        use cranelift_codegen::ir::{InstructionData, Opcode, ValueDef};
        let dfg = &self.builder.func.dfg;
        if let ValueDef::Result(inst, 0) = dfg.value_def(v)
            && let InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } = dfg.insts[inst]
            && dfg.value_type(arg) == types::I8
        {
            return arg;
        }
        v
    }

    /// Generate a new value according to the comparison instruction, applied to `l` and `r`, which
    /// are assumed to be floating point values if `is_float` and (signed, as is the case in frawk)
    /// integer values otherwise.
    ///
    /// As with the LLVM, we use the "ordered" variants on comparison: the ones that return false
    /// if either operand is NaN.
    fn cmp(&mut self, op: crate::codegen::Cmp, is_float: bool, l: Value, r: Value) -> Value {
        use crate::codegen::Cmp::*;
        let res = if is_float {
            match op {
                Eq => self.builder.ins().fcmp(FloatCC::Equal, l, r),
                Lte => self.builder.ins().fcmp(FloatCC::LessThanOrEqual, l, r),
                Lt => self.builder.ins().fcmp(FloatCC::LessThan, l, r),
                Gte => self.builder.ins().fcmp(FloatCC::GreaterThanOrEqual, l, r),
                Gt => self.builder.ins().fcmp(FloatCC::GreaterThan, l, r),
            }
        } else {
            match op {
                Eq => self.builder.ins().icmp(IntCC::Equal, l, r),
                Lte => self.builder.ins().icmp(IntCC::SignedLessThanOrEqual, l, r),
                Lt => self.builder.ins().icmp(IntCC::SignedLessThan, l, r),
                Gte => self
                    .builder
                    .ins()
                    .icmp(IntCC::SignedGreaterThanOrEqual, l, r),
                Gt => self.builder.ins().icmp(IntCC::SignedGreaterThan, l, r),
            }
        };
        self.bool_to_int(res)
    }

    /// Generate a new value according to the operation specified in `op`.
    ///
    /// Emit a check that halts execution with an error (by calling `fail`) if `divisor` is zero,
    /// as `/` and `%` by zero are fatal in awk. Code emitted after this call runs only when
    /// `divisor` is nonzero.
    fn guard_divisor(&mut self, is_float: bool, divisor: Value, fail: *const u8) {
        let is_zero = if is_float {
            let zero = self.builder.ins().f64const(0.0);
            self.builder.ins().fcmp(FloatCC::Equal, divisor, zero)
        } else {
            self.builder.ins().icmp_imm_s(IntCC::Equal, divisor, 0)
        };
        self.fail_if(is_zero, fail);
    }

    /// Emit a branch to a cold block calling `fail` (an intrinsic taking the runtime that does not
    /// return) when `cond` is true. Code emitted after this call runs only when `cond` is false.
    fn fail_if(&mut self, cond: Value, fail: *const u8) {
        let cont_block = self.builder.create_block();
        let site = if self.f.fail_blocks.len() < MAX_FAIL_BLOCKS {
            self.f.site
        } else {
            0
        };
        let (fail_block, is_new) = match self.f.fail_blocks.get(&(fail, site)) {
            Some(b) => (*b, false),
            None => {
                let b = self.builder.create_block();
                self.builder.set_cold_block(b);
                self.f.fail_blocks.insert((fail, site), b);
                (b, true)
            }
        };
        self.builder
            .ins()
            .brif(cond, fail_block, &[], cont_block, &[]);
        if is_new {
            // The block is left unsealed so that later checks can branch to it; it reads no
            // variables, so sealing it at the end of the function costs nothing.
            self.builder.switch_to_block(fail_block);
            let int_ty = self.get_ty(compile::Ty::Int);
            let site = self.builder.ins().iconst(int_ty, i64::from(site));
            let rt = self.f.runtime_param;
            self.call_unlocated(fail, &[rt, site]);
            // `fail` does not return; the trap only gives the block a terminator.
            self.builder.ins().trap(TrapCode::unwrap_user(1));
        }
        self.builder.seal_block(cont_block);
        self.builder.switch_to_block(cont_block);
    }

    /// Record that execution must halt with an integer overflow error if `of` is true.
    ///
    /// Checking every `+ - *` right away splits the block at each one, and the Cranelift frontend
    /// keeps per-variable state for every block: compile time and memory grew quadratically for
    /// long runs of integer arithmetic. Instead, the flags are or-ed together and checked once
    /// before the next instruction that is not [`is_pure_numeric`] (and at the end of the block),
    /// so a wrapped-around intermediate result is never observed.
    fn defer_overflow_check(&mut self, of: Value) {
        let of = match self.f.pending_overflow.take() {
            Some(prev) => self.builder.ins().bor(prev, of),
            None => of,
        };
        self.f.pending_overflow = Some(of);
    }

    fn flush_overflow_check(&mut self) {
        if let Some(of) = self.f.pending_overflow.take() {
            self.fail_if(of, external!(int_overflow));
        }
    }

    /// We assume that `args` contains floating point or signed integer values depending on the
    /// value of `is_float`. Panics if args has the wrong arity.
    fn arith(&mut self, op: crate::codegen::Arith, is_float: bool, args: &[Value]) -> Value {
        use crate::codegen::Arith::*;
        if is_float {
            match op {
                Mul => self.builder.ins().fmul(args[0], args[1]),
                Minus => self.builder.ins().fsub(args[0], args[1]),
                Add => self.builder.ins().fadd(args[0], args[1]),
                // No floating-point modulo in cranelift?
                Mod => {
                    self.guard_divisor(true, args[1], external!(mod_by_zero));
                    self.call_external(external!(_frawk_fprem), args)
                }
                Neg => self.builder.ins().fneg(args[0]),
            }
        } else {
            match op {
                // Halt on overflow rather than silently wrapping around.
                Mul => {
                    let (res, of) = self.builder.ins().smul_overflow(args[0], args[1]);
                    self.defer_overflow_check(of);
                    res
                }
                Minus => {
                    let (res, of) = self.builder.ins().ssub_overflow(args[0], args[1]);
                    self.defer_overflow_check(of);
                    res
                }
                Add => {
                    let (res, of) = self.builder.ins().sadd_overflow(args[0], args[1]);
                    self.defer_overflow_check(of);
                    res
                }
                Mod => {
                    // srem traps on a zero divisor.
                    self.guard_divisor(false, args[1], external!(mod_by_zero));
                    self.builder.ins().srem(args[0], args[1])
                }
                Neg => {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    let (res, of) = self.builder.ins().ssub_overflow(zero, args[0]);
                    self.defer_overflow_check(of);
                    res
                }
            }
        }
    }

    /// Apply the bitwise operation specified in `op` to `args`.
    ///
    /// Panics if args has the wrong arity (2 for all bitwise operations except for `Complement`).
    /// All of the entries in `args` should be integer values.
    fn bitwise(&mut self, op: builtins::Bitwise, args: &[Value]) -> Value {
        use builtins::Bitwise::*;
        // Negative values are an error; only the shift count of `rshiftl` is checked.
        let checked = match op {
            Complement => args[0],
            LogicalRightShift => args[1],
            _ => self.builder.ins().bor(args[0], args[1]),
        };
        let negative = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, checked, 0);
        self.fail_if(negative, external!(negative_bitwise));
        match op {
            Complement => self.call_external(external!(complement), args),
            And => self.builder.ins().band(args[0], args[1]),
            Or => self.builder.ins().bor(args[0], args[1]),
            // Cranelift masks shift counts mod 64; counts of 64 and above instead shift every bit
            // out, matching `Bitwise::eval2`.
            LogicalRightShift | ArithmeticRightShift | LeftShift => {
                let shifted = if op == LeftShift {
                    let shifted = self.builder.ins().ishl(args[0], args[1]);
                    let mask = self.builder.ins().iconst(types::I64, i64::MAX);
                    self.builder.ins().band(shifted, mask)
                } else {
                    self.builder.ins().ushr(args[0], args[1])
                };
                let in_range = self
                    .builder
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedLessThan, args[1], 64);
                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().select(in_range, shifted, zero)
            }
            Xor => self.builder.ins().bxor(args[0], args[1]),
        }
    }

    /// Apply the [`FloatFunc`] operation specified in `op` to `args`.
    ///
    /// Panics if args has the wrong arity. Unlike LLVM, most of these functions do not have direct
    /// instructions (or intrinsics), so they are implemented as function calls to rust functions
    /// which in turn call into the standard library.
    ///
    /// [`FloatFunc`]: [crate::builtins::FloatFunc]
    fn floatfunc(&mut self, op: builtins::FloatFunc, args: &[Value]) -> Value {
        use builtins::FloatFunc::*;
        match op {
            Cos => self.call_external(external!(_frawk_cos), args),
            Sin => self.call_external(external!(_frawk_sin), args),
            Tan => self.call_external(external!(_frawk_tan), args),
            Asin => self.call_external(external!(_frawk_asin), args),
            Acos => self.call_external(external!(_frawk_acos), args),
            Sign => self.call_external(external!(_frawk_sign), args),
            Atan => self.call_external(external!(_frawk_atan), args),
            Atan2 => self.call_external(external!(_frawk_atan2), args),
            IntDiv0 => self.call_external(external!(_frawk_intdiv0), args),
            Log => self.call_external(external!(_frawk_log), args),
            Log2 => self.call_external(external!(_frawk_log2), args),
            Log10 => self.call_external(external!(_frawk_log10), args),
            Sqrt => self.builder.ins().sqrt(args[0]),
            Exp => self.call_external(external!(_frawk_exp), args),
            // Same IEEE 754 semantics as `f64::{abs,ceil,floor}` (NaN and ±0 included). Without
            // SSE4.1 on x86_64, Cranelift lowers `ceil`/`floor` to libcalls resolved by
            // `default_libcall_names`.
            Abs => self.builder.ins().fabs(args[0]),
            Ceil => self.builder.ins().ceil(args[0]),
            Floor => self.builder.ins().floor(args[0]),
            Round => self.call_external(external!(_frawk_round), args),
            Trunc => self.builder.ins().trunc(args[0]),
        }
    }

    /// Free the key array of `iter` if it holds one, and mark it empty.
    fn drop_iter_if_live(&mut self, iter: Ref) -> Result<()> {
        use compile::Ty::*;
        let drop_fn = match iter.1 {
            IterInt => external!(drop_iter_int),
            IterStr => external!(drop_iter_str),
            ty => return err!("can only drop iterators, got {:?}", ty),
        };
        let key_ty = self.get_ty(iter.1.iter()?);
        let IterState { base, bytes, .. } = self.get_iter(iter)?;
        let base_v = self.builder.use_var(base);
        let drop_block = self.builder.create_block();
        let cont_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(base_v, drop_block, &[], cont_block, &[]);
        self.builder.seal_block(drop_block);
        self.builder.switch_to_block(drop_block);
        let bytes_v = self.builder.use_var(bytes);
        let len = self.div_by_type_size(key_ty, bytes_v)?;
        self.call_external_void(drop_fn, &[base_v, len]);
        self.builder.ins().jump(cont_block, &[]);
        self.builder.seal_block(cont_block);
        self.builder.switch_to_block(cont_block);
        let ptr_ty = self.void_ptr_ty();
        let null = self.builder.ins().iconst(ptr_ty, 0);
        self.builder.def_var(base, null);
        Ok(())
    }

    fn get_iter(&mut self, iter: Ref) -> Result<IterState> {
        if let Some(x) = self.f.iters.get(&iter).cloned() {
            Ok(x)
        } else {
            let next = self.declare_iterator(iter.1)?;
            self.f.iters.insert(iter, next.clone());
            Ok(next)
        }
    }

    /// Process arguments to printf and sprintf into the form accepted by the corresponding
    /// functions in the `intrinsics` module. We allocate space on the stack for the arguments as
    /// well as information about the arguments' types and then store into those slots.
    fn bundle_printf_args(
        &mut self,
        args: &[Ref],
        strnum: &[bool],
    ) -> Result<(
        /* args */ StackSlot,
        /* types */ StackSlot,
        /* len */ Value,
    )> {
        let len = i32::try_from(args.len()).expect("too many arguments to print_all") as u32;
        let slot_size = mem::size_of::<usize>() as i32;
        // The format string still needs processing (e.g. "%%") when there are no arguments, but
        // stack slots must be non-empty: allocate at least one entry.
        let slots = len.max(1);
        // allocate an array for arguments on the stack
        let arg_slot = self.stack_slot_bytes(
            slots
                .checked_mul(slot_size as u32)
                .expect("too many arguments to print_all"),
        );
        // and for argument types
        let type_slot = self.stack_slot_bytes(mem::size_of::<u32>() as u32 * slots);

        // Store arguments and types into the corresponding stack slot.
        let void_ptr_ty = self.void_ptr_ty();
        for (ix, rf) in args.iter().cloned().enumerate() {
            let ix = ix as i32;
            let arg = self.get_val(rf)?;
            let mut ty_code = rf.1 as i64;
            if strnum[ix as usize] {
                ty_code |= intrinsics::STRNUM_ARG as i64;
            }
            let ty = self.builder.ins().iconst(types::I32, ty_code);
            self.builder
                .ins()
                .stack_store(void_ptr_ty, arg, arg_slot, ix * slot_size);
            self.builder.ins().stack_store(
                void_ptr_ty,
                ty,
                type_slot,
                ix * mem::size_of::<u32>() as i32,
            );
        }
        let num_args = self.const_int(len as _);
        Ok((arg_slot, type_slot, num_args))
    }

    /// Get the `VarRef` bound to `r` in the current frame, otherwise allocate a fresh local
    /// variable and insert it into the frame's bindings.
    fn get_var_default_local(&mut self, r: Ref, skip_drop: bool) -> Result<VarRef> {
        if let Some(v) = self.f.vars.get(&r) {
            Ok(v.clone())
        } else {
            let var = self.declare_local(r.1)?;
            let vref = VarRef {
                var,
                kind: VarKind::Local { skip_drop },
            };
            self.f.vars.insert(r, vref.clone());
            Ok(vref)
        }
    }

    fn bind_val_inner(&mut self, r: Ref, v: Value, skip_drop: bool) -> Result<()> {
        use compile::Ty::*;
        let VarRef { var, kind } = self.get_var_default_local(r, skip_drop)?;
        match r.1 {
            Int | Float => {
                if let VarKind::Global = kind {
                    let p = self.var_val(var);
                    self.builder.ins().store(MemFlagsData::trusted(), v, p, 0);
                } else {
                    self.def_local(var, v);
                }
            }
            Str => {
                // NB: we assume that `v` is a string, not a pointer to a string.

                // first, drop the value currently in the pointer
                let p = self.var_val(var);
                self.drop_val(Str, p);
                self.builder.ins().store(STR_MEM_FLAGS, v, p, 0);
            }
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                if let VarKind::Global = kind {
                    // Drop the value currently in the pointer
                    let p = self.var_val(var);
                    let pointee =
                        self.builder
                            .ins()
                            .load(types::I64, MemFlagsData::trusted(), p, 0);
                    self.drop_val(r.1, pointee);

                    // And slot the new value in
                    self.builder.ins().store(MemFlagsData::trusted(), v, p, 0);
                } else {
                    // Map parameters are borrowed from the caller and never dropped by `drop_all`,
                    // so rebinding one here would drop the caller's map and leak `v`. The IR never
                    // assigns to a map parameter register today; catch it if that changes.
                    debug_assert!(
                        !matches!(kind, VarKind::Param),
                        "attempt to rebind map parameter {:?}",
                        r
                    );
                    let cur = self.builder.use_var(var);
                    self.drop_val(r.1, cur);
                    self.builder.def_var(var, v);
                }
            }
            Null => {}
            IterInt | IterStr => return err!("attempting to store an iterator value"),
        }
        Ok(())
    }

    fn mov_inner(
        &mut self,
        ty: compile::Ty,
        dst: NumTy,
        src: NumTy,
        skip_drop: bool,
    ) -> Result<()> {
        use compile::Ty::*;
        let src = self.get_val((src, ty))?;
        match ty {
            Int | Float => self.bind_val_inner((dst, ty), src, skip_drop)?,
            Str => {
                // Goes through the inline tag check: most strings need no call.
                self.ref_val(Str, src);
                let str_ty = self.get_ty(Str);
                let loaded = self.builder.ins().load(str_ty, STR_MEM_FLAGS, src, 0);
                self.bind_val_inner((dst, Str), loaded, skip_drop)?;
            }
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr => {
                self.call_external_void(external!(ref_map), &[src]);
                self.bind_val_inner((dst, ty), src, skip_drop)?;
            }
            IterInt | IterStr => return err!("attempting to apply `mov` to an iterator!"),
            Null => {
                let zero = self.const_int(0);
                self.bind_val_inner((dst, ty), zero, skip_drop)?;
            }
        }
        Ok(())
    }

    /// For a type whose size is a power of two, divide the multiply the integer Value v by that
    /// size
    fn mul_by_type_size(&mut self, ty: Type, v: Value) -> Result<Value> {
        let ty_bytes = ty.lane_bits() / 8;
        if !ty_bytes.is_power_of_two() {
            return err!("unsupported type size");
        }
        let shift = self.const_int(ty_bytes.trailing_zeros() as i64);
        Ok(self.builder.ins().ishl(v, shift))
    }

    /// For a type whose size is a power of two, divide the divide the integer Value v by that
    /// size
    fn div_by_type_size(&mut self, ty: Type, v: Value) -> Result<Value> {
        let ty_bytes = ty.lane_bits() / 8;
        if !ty_bytes.is_power_of_two() {
            return err!("unsupported type size");
        }
        let shift = self.const_int(ty_bytes.trailing_zeros() as i64);
        Ok(self.builder.ins().ushr(v, shift))
    }
}

// For Cranelift, we need to register function names in a lookup table before constructing a
// module, so we actually implement `Backend` twice for each registration step.

struct RegistrationState {
    builder: JITBuilder,
}

impl Backend for RegistrationState {
    type Ty = ();
    fn void_ptr_ty(&self) {}
    fn ptr_to(&self, (): ()) {}
    fn usize_ty(&self) {}
    fn u32_ty(&self) {}
    fn get_ty(&self, _ty: compile::Ty) {}

    fn register_external_fn(
        &mut self,
        name: &'static str,
        _name_c: *const u8,
        addr: *const u8,
        _sig: Sig<Self>,
    ) -> Result<()> {
        self.builder.symbol(name, addr);
        Ok(())
    }
}

/// The import step: declares every intrinsic in the module and records its `FuncId` in
/// `external_funcs`. This only needs the module, so it is done once up front, independent of which
/// functions end up being generated.
impl Backend for Shared {
    type Ty = Type;
    fn void_ptr_ty(&self) -> Self::Ty {
        self.module.target_config().pointer_type()
    }
    fn ptr_to(&self, _ty: Self::Ty) -> Self::Ty {
        // Cranelift pointers are all a single type, though we may eventually need to care more
        // about "references", which cranelift uses to compute stack maps.
        self.void_ptr_ty()
    }
    fn usize_ty(&self) -> Self::Ty {
        // assume pointers are 64 bits
        types::I64
    }
    fn u32_ty(&self) -> Self::Ty {
        types::I32
    }
    fn get_ty(&self, ty: compile::Ty) -> Self::Ty {
        let ptr_ty = self.void_ptr_ty();
        ty_to_clifty(ty, ptr_ty).expect("invalid type argument")
    }

    fn register_external_fn(
        &mut self,
        name: &'static str,
        _name_c: *const u8,
        addr: *const u8,
        sig: Sig<Self>,
    ) -> Result<()> {
        let cl_sig = &mut self.sig;
        cl_sig.params.clear();
        cl_sig.returns.clear();
        cl_sig
            .params
            .extend(sig.args.iter().cloned().map(AbiParam::new));
        cl_sig
            .returns
            .extend(sig.ret.as_ref().into_iter().cloned().map(AbiParam::new));
        let id = self
            .module
            .declare_function(name, Linkage::Import, cl_sig)
            .map_err(|e| {
                CompileError::new(format!("error declaring {} in module: {}", name, e,))
            })?;
        self.external_funcs.insert(addr, id);
        Ok(())
    }
}

impl<'a> Backend for View<'a> {
    type Ty = Type;
    // mappings from compile::Ty to Self::Ty
    fn void_ptr_ty(&self) -> Self::Ty {
        self.shared.void_ptr_ty()
    }
    fn ptr_to(&self, ty: Self::Ty) -> Self::Ty {
        self.shared.ptr_to(ty)
    }
    fn usize_ty(&self) -> Self::Ty {
        self.shared.usize_ty()
    }
    fn u32_ty(&self) -> Self::Ty {
        self.shared.u32_ty()
    }
    fn get_ty(&self, ty: compile::Ty) -> Self::Ty {
        self.shared.get_ty(ty)
    }

    fn register_external_fn(
        &mut self,
        name: &'static str,
        name_c: *const u8,
        addr: *const u8,
        sig: Sig<Self>,
    ) -> Result<()> {
        let Sig { attrs, args, ret } = sig;
        self.shared
            .register_external_fn(name, name_c, addr, Sig { attrs, args, ret })
    }
}

impl<'a> CodeGenerator for View<'a> {
    type Val = Value;

    // mappings to and from bytecode-level registers to IR-level values
    fn bind_val(&mut self, r: Ref, v: Self::Val) -> Result<()> {
        self.bind_val_inner(r, v, /*skip_drop=*/ false)
    }

    fn get_val(&mut self, r: Ref) -> Result<Self::Val> {
        use compile::Ty::*;
        if let Null = r.1 {
            return Ok(self.const_int(0));
        }

        let VarRef { var, kind, .. } = self.get_var_default_local(r, /*skip_drop=*/ false)?;
        let is_global = matches!(kind, VarKind::Global);
        let val = self.var_val(var);

        match r.1 {
            MapIntInt | MapIntFloat | MapIntStr | MapStrInt | MapStrFloat | MapStrStr | Int
            | Float => {
                if is_global {
                    let ty = self.get_ty(r.1);
                    Ok(self.builder.ins().load(ty, mem_flags_for(ty), val, 0))
                } else {
                    Ok(val)
                }
            }
            Str => Ok(val),
            IterInt | IterStr => err!("attempting to load an iterator pointer"),
            Null => Ok(self.const_int(0)),
        }
    }

    // backend-specific handling of constants and low-level operations.
    fn runtime_val(&mut self) -> Self::Val {
        self.builder.use_var(self.f.runtime)
    }
    fn const_int(&mut self, i: i64) -> Self::Val {
        self.builder.ins().iconst(types::I64, i)
    }
    fn const_float(&mut self, f: f64) -> Self::Val {
        self.builder.ins().f64const(f)
    }
    fn const_str(&mut self, s: &UniqueStr) -> Self::Val {
        // iconst does not support I128, so we concatenate two I64 constants.
        // The same bits are stored (and later dropped) on every execution, so the constant must
        // have a trivial drop; `trivial_drop_str` copies non-trivial ones into `Handles`.
        let bits: u128 = self.shared.handles.trivial_drop_str(s).into_bits();
        let low = bits as i64;
        let high = (bits >> 64) as i64;
        let low_v = self.builder.ins().iconst(types::I64, low);
        let high_v = self.builder.ins().iconst(types::I64, high);
        self.builder.ins().iconcat(low_v, high_v)
    }
    fn const_ptr<T>(&mut self, c: *const T) -> Self::Val {
        self.const_int(c as *const _ as i64)
    }
    fn handles(&mut self) -> &mut Handles {
        &mut self.shared.handles
    }
    fn load_runtime_int(&mut self, offset: i32) -> Self::Val {
        let rt = self.runtime_val();
        self.builder
            .ins()
            .load(types::I64, MemFlagsData::trusted(), rt, offset)
    }
    fn store_runtime_int(&mut self, offset: i32, v: Self::Val) {
        let rt = self.runtime_val();
        self.builder
            .ins()
            .store(MemFlagsData::trusted(), v, rt, offset);
    }

    fn call_void(&mut self, func: *const u8, args: &mut [Self::Val]) -> Result<()> {
        self.call_external_void(func, args);
        Ok(())
    }

    // TODO We may eventually want to remove the `Result` return value here
    fn call_intrinsic(&mut self, func: Op, args: &mut [Self::Val]) -> Result<Self::Val> {
        use Op::*;
        match func {
            Cmp { is_float, op } => Ok(self.cmp(op, is_float, args[0], args[1])),
            Arith { is_float, op } => Ok(self.arith(op, is_float, args)),
            Bitwise(bw) => Ok(self.bitwise(bw, args)),
            Math(ff) => Ok(self.floatfunc(ff, args)),
            Div => {
                self.guard_divisor(true, args[1], external!(div_by_zero));
                Ok(self.builder.ins().fdiv(args[0], args[1]))
            }
            Pow => Ok(self.call_external(external!(_frawk_pow), args)),
            FloatToInt => {
                let ty = self.get_ty(compile::Ty::Int);
                Ok(self.builder.ins().fcvt_to_sint_sat(ty, args[0]))
            }
            IntToFloat => {
                let ty = self.get_ty(compile::Ty::Float);
                Ok(self.builder.ins().fcvt_from_sint(ty, args[0]))
            }
            Intrinsic(e) => Ok(self.call_external(e, args)),
        }
    }

    // var-arg printing functions. The arguments here directly parallel the instruction
    // definitions.

    fn printf(
        &mut self,
        output: &Option<(StrReg, FileSpec)>,
        fmt: &StrReg,
        args: &[Ref],
        strnum: &[bool],
    ) -> Result<()> {
        let (arg_slot, type_slot, num_args) = self.bundle_printf_args(args, strnum)?;

        let rt = self.runtime_val();
        let ty = self.void_ptr_ty();
        let arg_addr = self.builder.ins().stack_addr(ty, arg_slot, 0);
        let ty_addr = self.builder.ins().stack_addr(ty, type_slot, 0);
        let fmt = self.get_val(fmt.reflect())?;

        if let Some((out, spec)) = output {
            let output = self.get_val(out.reflect())?;
            let fspec = self.const_int(*spec as _);
            self.call_external_void(
                external!(printf_impl_file),
                &[rt, fmt, arg_addr, ty_addr, num_args, output, fspec],
            )
        } else {
            self.call_external_void(
                external!(printf_impl_stdout),
                &[rt, fmt, arg_addr, ty_addr, num_args],
            )
        }
        Ok(())
    }

    fn sprintf(&mut self, dst: &StrReg, fmt: &StrReg, args: &[Ref], strnum: &[bool]) -> Result<()> {
        let (arg_slot, type_slot, num_args) = self.bundle_printf_args(args, strnum)?;

        let rt = self.runtime_val();
        let ty = self.void_ptr_ty();
        let arg_addr = self.builder.ins().stack_addr(ty, arg_slot, 0);
        let ty_addr = self.builder.ins().stack_addr(ty, type_slot, 0);
        let fmt = self.get_val(fmt.reflect())?;

        let res = self.call_external(
            external!(sprintf_impl),
            &[rt, fmt, arg_addr, ty_addr, num_args],
        );
        self.bind_val(dst.reflect(), res)
    }

    fn print_all(&mut self, output: &Option<(StrReg, FileSpec)>, args: &[StrReg]) -> Result<()> {
        // NB: Unlike LLVM, we do not generate custom stub methods here, we just inline the the
        // "var args" implementation.
        let (addr, num_args) = self.str_ptr_array(args)?;
        let rt = self.runtime_val();

        if let Some((out, spec)) = output {
            let output = self.get_val(out.reflect())?;
            let fspec = self.const_int(*spec as _);
            self.call_external_void(
                external!(print_all_file),
                &[rt, addr, num_args, output, fspec],
            );
        } else {
            self.call_external_void(external!(print_all_stdout), &[rt, addr, num_args]);
        }
        Ok(())
    }

    fn concat_n(&mut self, dst: &StrReg, args: &[StrReg]) -> Result<()> {
        let (addr, num_args) = self.str_ptr_array(args)?;
        let res = self.call_intrinsic(Op::Intrinsic(external!(concat_n)), &mut [addr, num_args])?;
        self.bind_val(dst.reflect(), res)
    }

    fn min_max_n(&mut self, dst: &StrReg, args: &[StrReg], is_max: bool) -> Result<()> {
        let (addr, num_args) = self.str_ptr_array(args)?;
        let func = if is_max {
            external!(max)
        } else {
            external!(min)
        };
        let res = self.call_intrinsic(Op::Intrinsic(func), &mut [addr, num_args])?;
        self.bind_val(dst.reflect(), res)
    }

    fn min_max_num_n(&mut self, dst: Ref, args: &[Ref], is_max: bool) -> Result<()> {
        let Some((first, rest)) = args.split_first() else {
            return err!("min/max of no items");
        };
        let mut best = self.get_val(*first)?;
        for a in rest {
            let x = self.get_val(*a)?;
            // a strict comparison: on ties the earliest item stays (`math_util::pick_float`)
            let better = if dst.1 == compile::Ty::Float {
                let cc = if is_max {
                    FloatCC::GreaterThan
                } else {
                    FloatCC::LessThan
                };
                let better = self.builder.ins().fcmp(cc, x, best);
                // a NaN so far gives way to the next item
                let nan = self.builder.ins().fcmp(FloatCC::Unordered, best, best);
                self.builder.ins().bor(better, nan)
            } else {
                let cc = if is_max {
                    IntCC::SignedGreaterThan
                } else {
                    IntCC::SignedLessThan
                };
                self.builder.ins().icmp(cc, x, best)
            };
            best = self.builder.ins().select(better, x, best);
        }
        self.bind_val(dst, best)
    }

    fn row_hash_n(&mut self, dst: &IntReg, args: &[StrReg]) -> Result<()> {
        let (addr, num_args) = self.str_ptr_array(args)?;
        let res = self.call_intrinsic(Op::Intrinsic(external!(row_hash)), &mut [addr, num_args])?;
        self.bind_val(dst.reflect(), res)
    }

    fn bucket_n(&mut self, dst: &IntReg, x: &FloatReg, edges: &[FloatReg]) -> Result<()> {
        // An array of the edges (f64) on the stack, passed by address and length.
        let len = u32::try_from(edges.len()).expect("too many bucket edges");
        let slot_size = mem::size_of::<f64>() as i32;
        let bytes = len
            .max(1)
            .checked_mul(slot_size as u32)
            .expect("too many bucket edges");
        let slot = self.stack_slot_bytes(bytes);
        let void_ptr_ty = self.void_ptr_ty();
        for (ix, reg) in edges.iter().cloned().enumerate() {
            let edge = self.get_val(reg.reflect())?;
            self.builder
                .ins()
                .stack_store(void_ptr_ty, edge, slot, ix as i32 * slot_size);
        }
        let addr = self.builder.ins().stack_addr(void_ptr_ty, slot, 0);
        let num_edges = self.const_int(len as _);
        let x = self.get_val(x.reflect())?;
        let res =
            self.call_intrinsic(Op::Intrinsic(external!(bucket)), &mut [x, addr, num_edges])?;
        self.bind_val(dst.reflect(), res)
    }

    fn df_n(&mut self, op: i64, dst: Ref, args: &[StrReg]) -> Result<()> {
        let (addr, num_args) = self.str_ptr_array(args)?;
        let rt = self.runtime_val();
        let op = self.const_int(op);
        let func = if dst.1 == compile::Ty::Int {
            external!(df_call_int)
        } else {
            external!(df_call_str)
        };
        let res = self.call_intrinsic(Op::Intrinsic(func), &mut [rt, op, addr, num_args])?;
        self.bind_val(dst, res)
    }

    fn mov(&mut self, ty: compile::Ty, dst: NumTy, src: NumTy) -> Result<()> {
        self.mov_inner(ty, dst, src, /*skip_drop=*/ false)
    }

    fn iter_begin(&mut self, dst: Ref, map: Ref) -> Result<()> {
        use compile::Ty::*;
        let (len_fn, begin_fn) = match map.1 {
            MapIntInt => (external!(len_intint), external!(iter_intint)),
            MapIntStr => (external!(len_intstr), external!(iter_intstr)),
            MapIntFloat => (external!(len_intfloat), external!(iter_intfloat)),
            MapStrInt => (external!(len_strint), external!(iter_strint)),
            MapStrStr => (external!(len_strstr), external!(iter_strstr)),
            MapStrFloat => (external!(len_strfloat), external!(iter_strfloat)),
            IterInt | IterStr | Int | Float | Str | Null => {
                return err!("iterating over non-map type: {:?}", map.1);
            }
        };
        let key_ty = self.get_ty(dst.1.iter()?);
        // Re-entering a loop that was left without reaching its `DropIter` (e.g. via `next`):
        // free the previous key array before allocating a new one.
        self.drop_iter_if_live(dst)?;
        let map = self.get_val(map)?;
        let IterState { bytes, cur, base } = self.get_iter(dst)?;
        let rt = self.runtime_val();
        let ptr = self.call_external(begin_fn, &[rt, map]);
        let map_len = self.call_external(len_fn, &[map]);
        let total_bytes = self.mul_by_type_size(key_ty, map_len)?;
        let zero = self.const_int(0);
        self.builder.def_var(cur, zero);
        self.builder.def_var(bytes, total_bytes);
        self.builder.def_var(base, ptr);
        Ok(())
    }

    fn iter_hasnext(&mut self, dst: Ref, iter: Ref) -> Result<()> {
        let IterState { bytes, cur, .. } = self.get_iter(iter)?;
        let lenv = self.builder.use_var(bytes);
        let curv = self.builder.use_var(cur);
        let cmp = self.builder.ins().icmp(IntCC::UnsignedLessThan, curv, lenv);
        let cmp_int = self.bool_to_int(cmp);
        self.bind_val(dst, cmp_int)
    }

    fn iter_getnext(&mut self, dst: Ref, iter: Ref) -> Result<()> {
        // Compute base+cur and load it into a value
        let IterState { cur, base, .. } = self.get_iter(iter)?;
        let base = self.builder.use_var(base);
        let cur_val = self.builder.use_var(cur);
        let ptr = self.builder.ins().iadd(base, cur_val);
        let ty = self.get_ty(dst.1);
        let contents = self.builder.ins().load(ty, mem_flags_for(ty), ptr, 0);

        // Increment cur
        let type_size = self.get_ty(dst.1).lane_bits() / 8;
        let inc = self.const_int(type_size as i64);
        let inc_cur = self.builder.ins().iadd(cur_val, inc);
        self.builder.def_var(cur, inc_cur);

        // bind the result to `dst` and increment the refcount, if relevant.
        self.bind_val(dst, contents)?;
        let dst_ptr = self.get_val(dst)?;
        self.ref_val(dst.1, dst_ptr);
        Ok(())
    }
}
