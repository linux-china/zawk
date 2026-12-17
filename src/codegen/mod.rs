//! The `codegen` module provides general tools for implementing different backends for frawk
//! programs based on the output of the `compile` module.
//!
//! The module root contains code that is shared by the cranelift and LLVM backends.
use crate::{
    builtins,
    bytecode::{self, Accum},
    common::{CancelSignal, Cleanup, FileSpec, NumTy, Result, Stage},
    compile,
    pushdown::FieldSet,
    runtime::{self, UniqueStr},
};

use crate::runtime::awk_regex::AwkRegex;

use std::marker::PhantomData;
use std::mem;
use std::sync::Arc;

/// Options used to configure a code-generating backend.
#[derive(Copy, Clone)]
pub struct Config {
    pub opt_level: usize,
    pub num_workers: usize,
}

macro_rules! external {
    ($name:ident) => {
        crate::codegen::intrinsics::$name as *const u8
    };
}

#[macro_use]
pub(crate) mod intrinsics;
pub(crate) mod clif;

use intrinsics::Runtime;

/// The offset in `Runtime` of the integer special variables that generated code loads and stores
/// directly instead of calling `load_var_int`/`store_var_int`: they are plain fields of
/// `Variables`, with no side effects on load or store. The main loop increments NR and FNR for
/// every record, which otherwise costs four runtime calls per record. NF (computed on load,
/// rebuilds `$0` on store) and IGNORECASE (sets a thread-local) still go through the runtime.
fn inline_int_var_offset(var: builtins::Variable) -> Option<i32> {
    use builtins::Variable::*;
    let off = match var {
        NR => mem::offset_of!(Runtime<'static>, core.vars.nr),
        FNR => mem::offset_of!(Runtime<'static>, core.vars.fnr),
        RSTART => mem::offset_of!(Runtime<'static>, core.vars.rstart),
        RLENGTH => mem::offset_of!(Runtime<'static>, core.vars.rlength),
        _ => return None,
    };
    i32::try_from(off).ok()
}

pub(crate) type Ref = (NumTy, compile::Ty);
pub(crate) type StrReg<'a> = bytecode::Reg<runtime::Str<'a>>;
pub(crate) type IntReg = bytecode::Reg<runtime::Int>;
pub(crate) type FloatReg = bytecode::Reg<runtime::Float>;

pub(crate) struct Sig<'a, C: Backend + ?Sized> {
    #[allow(dead_code)]
    pub attrs: &'a [FunctionAttr],
    pub args: &'a mut [C::Ty],
    pub ret: Option<C::Ty>,
}

macro_rules! intrinsic {
    ($name:ident) => {
        Op::Intrinsic(external!($name))
    };
}

#[derive(Copy, Clone)]
pub(crate) enum Cmp {
    Eq,
    Lte,
    Lt,
    Gte,
    Gt,
}

pub(crate) enum Arith {
    Mul,
    Minus,
    Add,
    Mod,
    Neg,
}

pub(crate) enum Op {
    // TODO: we probably don't need the is_float here? we could infer based on the operands?
    // otoh it's more explicit...
    Cmp { is_float: bool, op: Cmp },
    Arith { is_float: bool, op: Arith },
    Bitwise(builtins::Bitwise),
    Math(builtins::FloatFunc),
    Div,
    Pow,
    FloatToInt,
    IntToFloat,
    Intrinsic(*const u8),
}

fn op(op: Arith, is_float: bool) -> Op {
    Op::Arith { is_float, op }
}
fn cmp(op: Cmp, is_float: bool) -> Op {
    Op::Cmp { is_float, op }
}

#[derive(Debug, Copy, Clone)]
pub enum FunctionAttr {
    ReadOnly,
    ArgmemOnly,
}

/// A handle around a generated main function, potentially allocated dynamically with the given
/// lifetime.
#[derive(Copy, Clone)]
pub(crate) struct MainFunction<'a> {
    fn_ptr: *const u8,
    _marker: PhantomData<&'a ()>,
}

unsafe impl<'a> Send for MainFunction<'a> {}

impl<'a> MainFunction<'a> {
    /// Create a `MainFunction` of arbitrary lifetime.
    ///
    /// This is only called from the default impl in the `Jit` trait. General use is extra unsafe
    /// as it allows the caller to "cook up" whatever lifetime suits them.
    fn from_ptr(fn_ptr: *const u8) -> MainFunction<'a> {
        MainFunction {
            fn_ptr,
            _marker: PhantomData,
        }
    }

    /// Call the generated function on the given runtime.
    ///
    /// Unsafe because it pretends an arbitrary memory location contains code, and then runs that
    /// code.
    pub(crate) unsafe fn invoke<'b>(&self, rt: &mut Runtime<'b>) {
        let rt_ptr = rt as *mut Runtime<'b>;
        let prev = intrinsics::set_current_runtime(rt_ptr as *mut libc::c_void);
        mem::transmute::<*const u8, unsafe extern "C" fn(*mut Runtime<'b>)>(self.fn_ptr)(rt_ptr);
        intrinsics::set_current_runtime(prev);
    }
}

pub(crate) trait Jit: Sized {
    fn main_pointers(&mut self) -> Result<Stage<*const u8>>;
    fn main_functions(&mut self) -> Result<Stage<MainFunction<'_>>> {
        Ok(self.main_pointers()?.map(MainFunction::from_ptr))
    }
}

/// Run the main function (or functions, for parallel scripts) given a [`Jit`] and the various
/// other parameters required to construct a runtime.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn run_main<R, FF, J>(
    mut jit: J,
    stdin: R,
    ff: FF,
    used_fields: &FieldSet,
    named_columns: Option<Vec<&[u8]>>,
    uses_procinfo: bool,
    num_workers: usize,
    cancel_signal: CancelSignal,
) -> Result<()>
where
    R: intrinsics::IntoRuntime,
    FF: runtime::writers::FileFactory,
    J: Jit,
{
    let mut rt = stdin.into_runtime(ff, used_fields, named_columns, cancel_signal.clone());
    rt.core.vars.uses_procinfo = uses_procinfo;
    run_stage(rt, jit.main_functions()?, num_workers, cancel_signal)
}

/// The non-generic part of [`run_main`]. Keeping it out of `run_main` means it is compiled once,
/// rather than once per (reader, file factory) combination.
#[inline(never)]
unsafe fn run_stage(
    mut rt: Runtime,
    main: Stage<MainFunction>,
    num_workers: usize,
    cancel_signal: CancelSignal,
) -> Result<()> {
    let (begin, main_loop, end) = match main {
        Stage::Main(m) => {
            m.invoke(&mut rt);
            return Ok(());
        }
        Stage::Par {
            begin,
            main_loop,
            end,
        } => (begin, main_loop, end),
    };
    let reads = rt.input_data.worker_inputs(num_workers.saturating_sub(1));
    let main_loop_fn = match main_loop {
        Some(m) if num_workers > 1 && !reads.is_empty() => m,
        _ => {
            // execute serially. `exit` in BEGIN skips the main loop.
            for main in begin.into_iter().chain(main_loop) {
                if rt.core.exiting {
                    break;
                }
                main.invoke(&mut rt);
            }
            run_end(rt, end);
            return Ok(());
        }
    };
    // In release builds, print only the message of a panic (no thread name / location noise);
    // payloads that are not strings go to the previous hook. Restored once the workers are done.
    #[cfg(not(debug_assertions))]
    let prev_hook: std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send> =
        std::sync::Arc::from(std::panic::take_hook());
    #[cfg(not(debug_assertions))]
    {
        let prev = prev_hook.clone();
        std::panic::set_hook(Box::new(move |pi| {
            let payload = pi.payload();
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
            match msg {
                Some(s) if !s.is_empty() => eprintln_ignore!("{}", s),
                Some(_) => {}
                None => prev(pi),
            }
        }));
    }
    if let Some(begin) = begin {
        begin.invoke(&mut rt);
        if rt.core.exiting {
            run_end(rt, end);
            return Ok(());
        }
    }
    if rt.core.write_files.flush_stdout().is_err() {
        return Ok(());
    }

    rt.concurrent = true;
    // With `--keep-order`, the workers (this thread included) hold back their stdout output
    // until the output of the chunks before theirs is written.
    rt.core.write_files.start_ordered_output();
    // The workers (this thread included) share the regexes they compile.
    rt.core.regexes.join_shared(std::sync::Arc::new(
        runtime::shared_regex::SharedRegexes::new(),
    ));

    let (sender, receiver) = crossbeam_channel::bounded(reads.len());
    let launch_data: Vec<_> = reads
        .into_iter()
        .enumerate()
        .map(|(i, reader)| {
            (
                reader,
                sender.clone(),
                rt.core.shuttle(i as runtime::Int + 2),
            )
        })
        .collect();
    // Withhold progress on files other than the main input from the workers; it is restored
    // before running the `end` block.
    let old_read_files = mem::take(rt.input_data.inputs_mut());
    let base_slots = rt.core.base_slots();
    let scope_res = crossbeam::scope(|s| {
        for (reader, sender, shuttle) in launch_data.into_iter() {
            let cancel_signal = cancel_signal.clone();
            let builder = s.builder().stack_size(crate::common::PROGRAM_STACK_SIZE);
            let spawned = builder.spawn(move |_| {
                crate::common::init_stack_limit();
                if let Some(input_data) = reader() {
                    let mut runtime = Runtime {
                        concurrent: true,
                        core: shuttle(),
                        input_data,
                        cleanup: Cleanup::<Runtime>::new(move |rt| {
                            let record = rt.last_record();
                            sender.send(rt.core.extract_result(0, record)).unwrap();
                        }),
                        cancel_signal,
                        site: 0,
                        stack_limit: crate::common::stack_limit(),
                        calls: Vec::new(),
                    };
                    runtime::writers::ordered::enter();
                    main_loop_fn.invoke(&mut runtime);
                    runtime::writers::ordered::leave();
                }
            });
            spawned.expect("failed to spawn worker thread");
        }
        mem::drop(sender);
        {
            rt.core.vars.pid = 1;
            let r = receiver.clone();
            rt.cleanup = Cleanup::<Runtime>::new(move |_| while r.recv().is_ok() {});
            crate::interp::Core::reset_last_record();
            runtime::writers::ordered::enter();
            main_loop_fn.invoke(&mut rt);
            runtime::writers::ordered::leave();
            rt.cleanup.cancel();
        }
        rt.core.vars.pid = 0;
        if let Some((pos, text)) = rt.last_record() {
            let exit = rt.core.exiting;
            rt.core.keep_last_record(pos, text, exit, true);
        }

        while let Ok(res) = receiver.recv() {
            rt.core.combine(res, &base_slots);
        }
        rt.core.finish_input();
        rt.core.finish_combine(&base_slots);
        rt.restore_last_record();
        // A worker stopped through `exit!` (a fatal error or a failed write) and blocks until the
        // process exits: stop now, even if another worker called `exit` (which would otherwise
        // run END and return, joining the blocked worker forever). A fatal code wins over the
        // code of a graceful `exit`. Such a worker called `leave` before blocking, so the output
        // held back is complete: write it before exiting.
        if let Some(rc) = cancel_signal.abort_code() {
            runtime::writers::ordered::finish();
            let rc = if rc != 0 { rc } else { rt.core.exit_code as i32 };
            mem::drop(rt);
            std::process::exit(runtime::writers::exit_code(rc));
        }
        rt.concurrent = false;
        rt.core.regexes.leave_shared();
        if end.is_some() {
            *rt.input_data.inputs_mut() = old_read_files;
        }
        rt
    });
    // Every worker has been joined, so none can seal a chunk any more (a worker unwinding from a
    // panic seals its chunk in a thread-local destructor, after its result was received): write
    // the output still held back, in chunk order, before END prints anything.
    runtime::writers::ordered::finish();
    let failed = scope_res.is_err();
    if let Ok(rt) = scope_res {
        run_end(rt, end);
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |pi| prev_hook(pi)));
    }
    if failed {
        return err!("failed to execute parallel script");
    }
    Ok(())
}

/// Run END (if any) after the other stages of a parallel program, then exit with the code of
/// `exit`, if BEGIN, the main loop or END called it.
unsafe fn run_end(mut rt: Runtime, end: Option<MainFunction>) {
    rt.core.exiting = false;
    if let Some(end) = end {
        end.invoke(&mut rt);
    }
    let code = rt.core.exit_code;
    if code != 0 {
        mem::drop(rt);
        std::process::exit(runtime::writers::exit_code(code as i32));
    }
}

/// Handles to ensure the liveness of rust objects passed by pointer into generated code.
#[derive(Default)]
pub(crate) struct Handles {
    res: Vec<Arc<AwkRegex>>,
    slices: Vec<Arc<[u8]>>,
    /// 8-byte aligned copies of string literals whose drop is not trivial (e.g. `Boxed`), so
    /// generated code can embed them as `Literal`s that are safe to drop repeatedly.
    lits: Vec<Box<[u64]>>,
}

impl Handles {
    /// Returns a string with the same contents as `s` whose drop is trivial (`Inline` or
    /// `Literal`), so its bits can be baked into generated code and dropped any number of times.
    /// When `s` itself does not have a trivial drop, its bytes are copied into an 8-byte aligned
    /// buffer owned by `self`; the result must not outlive `self`.
    pub(crate) fn trivial_drop_str(&mut self, s: &UniqueStr) -> runtime::Str<'static> {
        let st = s.clone_str();
        if st.drop_is_trivial() {
            // SAFETY: Inline strings are self-contained, and Literal strings in a UniqueStr
            // point to memory that outlives the generated code (see UniqueStr docs).
            return unsafe { std::mem::transmute::<runtime::Str<'_>, runtime::Str<'static>>(st) };
        }
        drop(st);
        let bs = s.bytes();
        let words = bs.len().div_ceil(8);
        let mut buf = vec![0u64; words].into_boxed_slice();
        // SAFETY: `buf` holds at least `bs.len()` bytes and does not overlap `bs`.
        unsafe {
            std::ptr::copy_nonoverlapping(bs.as_ptr(), buf.as_mut_ptr() as *mut u8, bs.len())
        };
        // SAFETY: the boxed slice's heap allocation never moves and lives as long as `self`.
        let aligned: &'static [u8] =
            unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, bs.len()) };
        self.lits.push(buf);
        let res = runtime::Str::from(aligned);
        debug_assert!(res.drop_is_trivial());
        res
    }
}

pub(crate) trait Backend {
    type Ty: Clone;
    // mappings from compile::Ty to Self::Ty
    fn void_ptr_ty(&self) -> Self::Ty;
    fn ptr_to(&self, ty: Self::Ty) -> Self::Ty;
    #[allow(dead_code)]
    fn usize_ty(&self) -> Self::Ty;
    fn u32_ty(&self) -> Self::Ty;
    fn get_ty(&self, ty: compile::Ty) -> Self::Ty;

    /// Register a function with address `addr` and name `name` (/ `name_c`, the nul-terminated
    /// variant if needed) with signature `Sig` to be called.
    fn register_external_fn(
        &mut self,
        name: &'static str,
        name_c: *const u8,
        addr: *const u8,
        sig: Sig<Self>,
    ) -> Result<()>;
}

/// CodeGenerator encapsulates common functionality needed to generate instructions across multiple
/// backends. This trait is not currently sufficient to abstract over any backend "end to end" from
/// bytecode instructions all the way to machine code, but it allows us to keep much of the more
/// mundane plumbing work common across all backends (as well as separate safe "glue code" from
/// unsafe calls to the LLVM C API).
pub(crate) trait CodeGenerator: Backend {
    type Val;

    // mappings to and from bytecode-level registers to IR-level values
    fn bind_val(&mut self, r: Ref, v: Self::Val) -> Result<()>;
    fn get_val(&mut self, r: Ref) -> Result<Self::Val>;

    // backend-specific handling of constants and low-level operations.
    fn runtime_val(&mut self) -> Self::Val;
    fn const_int(&mut self, i: i64) -> Self::Val;
    fn const_float(&mut self, f: f64) -> Self::Val;
    fn const_str(&mut self, s: &UniqueStr) -> Self::Val;

    // const ptr should not be called directly.
    fn const_ptr<T>(&mut self, r: *const T) -> Self::Val;
    fn handles(&mut self) -> &mut Handles;
    /// Load the `Int` at byte `offset` of the `Runtime` (see `inline_int_var_offset`).
    fn load_runtime_int(&mut self, offset: i32) -> Self::Val;
    /// Store `v` as the `Int` at byte `offset` of the `Runtime`.
    fn store_runtime_int(&mut self, offset: i32, v: Self::Val);

    // const_{re,slice} take an `Arc` so that it can store a pointer to `c` and ensure references
    // to `c` will live as long as the generated code.

    fn const_re(&mut self, pat: Arc<AwkRegex>) -> Self::Val {
        let res = self.const_ptr(&*pat);
        self.handles().res.push(pat);
        res
    }
    fn const_slice(&mut self, bs: Arc<[u8]>) -> Self::Val {
        let res = self.const_ptr(bs.as_ptr());
        self.handles().slices.push(bs);
        res
    }

    // NB: why &mut [..] everywhere instead of &[..] or impl Iterator<..>? The LLVM C API takes a
    // sequence of arguments by a mutable pointer to the first element along with a length. We
    // could take `args.as_ptr() as *mut _`, as most of these LLVM calls (probably?) don't actually
    // modify the list, but we may as well err on the safe side and behave as though LLVM has
    // mutable access to the contents of the slice.

    /// Call an intrinsic, given a pointer to the [`intrinsics`] module and a list of arguments.
    fn call_intrinsic(&mut self, func: Op, args: &mut [Self::Val]) -> Result<Self::Val>;

    /// Call an external function that does not return a value.
    ///
    /// Some backends (LLVM) are fine with returning a "value" with no content; for that case we
    /// simply delegate to [`call_intrinsic`]. However, in cranelift "void" functions simply do not
    /// return a value. We could add a wrapper value type that permits "no value" as a member, but
    /// then the rest of the code would have to have unwrap's everywhere (making the code less
    /// clear and less type safe).
    ///
    /// [`call_intrinsic`]:[crate::codegen::CodeGenerator::call_intrinsic]
    fn call_void(&mut self, func: *const u8, args: &mut [Self::Val]) -> Result<()> {
        self.call_intrinsic(Op::Intrinsic(func), args)?;
        Ok(())
    }

    // var-arg printing functions. The arguments here directly parallel the instruction
    // definitions.

    fn printf(
        &mut self,
        output: &Option<(StrReg, FileSpec)>,
        fmt: &StrReg,
        args: &[Ref],
        strnum: &[bool],
    ) -> Result<()>;

    fn sprintf(&mut self, dst: &StrReg, fmt: &StrReg, args: &[Ref], strnum: &[bool]) -> Result<()>;

    fn print_all(&mut self, output: &Option<(StrReg, FileSpec)>, args: &[StrReg]) -> Result<()>;

    /// Stores the concatenation of `args` in `dst` (see `Str::concat_n`).
    fn concat_n(&mut self, dst: &StrReg, args: &[StrReg]) -> Result<()>;

    /// Stores the smallest (or, with `is_max`, the largest) of `args` in `dst` (see
    /// `math_util::min`).
    fn min_max_n(&mut self, dst: &StrReg, args: &[StrReg], is_max: bool) -> Result<()>;

    /// The same for numbers: `args` and `dst` are all integers or all floats, compared as numbers
    /// as `math_util::pick_int`/`pick_float` compare them.
    fn min_max_num_n(&mut self, dst: Ref, args: &[Ref], is_max: bool) -> Result<()>;

    /// Stores in `dst` the 1-based index of the interval of `edges` holding `x`, 0 if none (see
    /// `math_util::bucket`).
    fn bucket_n(&mut self, dst: &IntReg, x: &FloatReg, edges: &[FloatReg]) -> Result<()>;

    /// Stores in `dst` the stable hash of the columns `args` (see `crypto::row_hash`).
    fn row_hash_n(&mut self, dst: &IntReg, args: &[StrReg]) -> Result<()>;

    /// Stores in `dst` (a string or an integer register) the result of the DataFrame function
    /// `op` (see `runtime::df::DfOp::code`) called with `args`.
    fn df_n(&mut self, op: i64, dst: Ref, args: &[StrReg]) -> Result<()>;

    /// Moves the contents of `src` into `dst`, taking refcounts into consideration if necessary.
    fn mov(&mut self, ty: compile::Ty, dst: NumTy, src: NumTy) -> Result<()>;

    /// Constructs an iterator over the keys of `map` and stores it in `dst`.
    fn iter_begin(&mut self, dst: Ref, map: Ref) -> Result<()>;

    /// Queries the iterator in `iter` as to whether any elements remain, stores the result in the
    /// `dst` register.
    fn iter_hasnext(&mut self, dst: Ref, iter: Ref) -> Result<()>;

    /// Advances the iterator in `iter` to the next element and stores the current element in `dst`
    fn iter_getnext(&mut self, dst: Ref, iter: Ref) -> Result<()>;

    // derived functions

    /// Loads contents of given slot into dst.
    ///
    /// Assumes that dst.1 is a type we can store in a slot (i.e. it cannot be an iterator)
    fn load_slot(&mut self, dst: Ref, slot: i64) -> Result<()> {
        use compile::Ty::*;
        let slot_v = self.const_int(slot);
        let func = match dst.1 {
            Int => intrinsic!(load_slot_int),
            Float => intrinsic!(load_slot_float),
            Str => intrinsic!(load_slot_str),
            MapIntInt => intrinsic!(load_slot_intint),
            MapIntFloat => intrinsic!(load_slot_intfloat),
            MapIntStr => intrinsic!(load_slot_intstr),
            MapStrInt => intrinsic!(load_slot_strint),
            MapStrFloat => intrinsic!(load_slot_strfloat),
            MapStrStr => intrinsic!(load_slot_strstr),
            _ => unreachable!(),
        };
        let rt = self.runtime_val();
        let resv = self.call_intrinsic(func, &mut [rt, slot_v])?;
        self.bind_val(dst, resv)
    }

    /// Stores contents of src into a given slot.
    ///
    /// Assumes that src.1 is a type we can store in a slot (i.e. it cannot be an iterator)
    fn store_slot(&mut self, src: Ref, slot: i64) -> Result<()> {
        use compile::Ty::*;
        let slot_v = self.const_int(slot);
        let func = match src.1 {
            Int => external!(store_slot_int),
            Float => external!(store_slot_float),
            Str => external!(store_slot_str),
            MapIntInt => external!(store_slot_intint),
            MapIntFloat => external!(store_slot_intfloat),
            MapIntStr => external!(store_slot_intstr),
            MapStrInt => external!(store_slot_strint),
            MapStrFloat => external!(store_slot_strfloat),
            MapStrStr => external!(store_slot_strstr),
            _ => unreachable!(),
        };
        let rt = self.runtime_val();
        let arg = self.get_val(src)?;
        self.call_void(func, &mut [rt, slot_v, arg])?;
        Ok(())
    }

    /// Retrieves the contents of `map` at `key` and stores them in `dst`.
    ///
    /// These are "awk lookups" that insert a default value into the map if it is not presetn.
    /// Assumes that types of map, key, dst match up.
    fn lookup_map(&mut self, map: Ref, key: Ref, dst: Ref) -> Result<()> {
        use compile::Ty::*;
        map_valid(map.1, key.1, dst.1)?;
        let func = match map.1 {
            MapIntInt => intrinsic!(lookup_intint),
            MapIntFloat => intrinsic!(lookup_intfloat),
            MapIntStr => intrinsic!(lookup_intstr),
            MapStrInt => intrinsic!(lookup_strint),
            MapStrFloat => intrinsic!(lookup_strfloat),
            MapStrStr => intrinsic!(lookup_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let keyv = self.get_val(key)?;
        let resv = self.call_intrinsic(func, &mut [mapv, keyv])?;
        self.bind_val(dst, resv)?;
        Ok(())
    }

    /// Deletes the contents of `map` at `key`.
    ///
    /// Assumes that map and key types match up.
    fn delete_map(&mut self, map: Ref, key: Ref) -> Result<()> {
        use compile::Ty::*;
        map_key_valid(map.1, key.1)?;
        let func = match map.1 {
            MapIntInt => external!(delete_intint),
            MapIntFloat => external!(delete_intfloat),
            MapIntStr => external!(delete_intstr),
            MapStrInt => external!(delete_strint),
            MapStrFloat => external!(delete_strfloat),
            MapStrStr => external!(delete_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let keyv = self.get_val(key)?;
        self.call_void(func, &mut [mapv, keyv])?;
        Ok(())
    }

    /// Deletes the contents of `map`.
    ///
    /// Assumes that map and key types match up.
    fn clear_map(&mut self, map: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => external!(clear_intint),
            MapIntFloat => external!(clear_intfloat),
            MapIntStr => external!(clear_intstr),
            MapStrInt => external!(clear_strint),
            MapStrFloat => external!(clear_strfloat),
            MapStrStr => external!(clear_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        self.call_void(func, &mut [mapv])?;
        Ok(())
    }

    /// Sorts the values of `src` into `dst` (in the order `how`, if not empty) and stores their
    /// number in `res`.
    fn asort(&mut self, src: Ref, dst: Ref, how: Ref, res: Ref, strnum: bool) -> Result<()> {
        use compile::Ty::*;
        let func = match (src.1, dst.1) {
            (MapIntInt, MapIntInt) => intrinsic!(asort_intint_intint),
            (MapIntInt, MapStrInt) => intrinsic!(asort_intint_strint),
            (MapStrInt, MapIntInt) => intrinsic!(asort_strint_intint),
            (MapStrInt, MapStrInt) => intrinsic!(asort_strint_strint),
            (MapIntFloat, MapIntFloat) => intrinsic!(asort_intfloat_intfloat),
            (MapIntFloat, MapStrFloat) => intrinsic!(asort_intfloat_strfloat),
            (MapStrFloat, MapIntFloat) => intrinsic!(asort_strfloat_intfloat),
            (MapStrFloat, MapStrFloat) => intrinsic!(asort_strfloat_strfloat),
            (MapIntStr, MapIntStr) => intrinsic!(asort_intstr_intstr),
            (MapIntStr, MapStrStr) => intrinsic!(asort_intstr_strstr),
            (MapStrStr, MapIntStr) => intrinsic!(asort_strstr_intstr),
            (MapStrStr, MapStrStr) => intrinsic!(asort_strstr_strstr),
            (s, d) => return err!("invalid map types for asort: {:?}, {:?}", s, d),
        };
        let rt = self.runtime_val();
        let srcv = self.get_val(src)?;
        let dstv = self.get_val(dst)?;
        let strnumv = self.const_int(strnum as i64);
        let howv = self.get_val(how)?;
        let resv = self.call_intrinsic(func, &mut [rt, srcv, dstv, strnumv, howv])?;
        self.bind_val(res, resv)
    }

    /// Sorts the indices of `src` into `dst` in the order `how` and stores their number in `res`.
    fn asorti(&mut self, src: Ref, dst: Ref, how: Ref, res: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match (src.1, dst.1) {
            (MapIntInt, MapIntStr) => intrinsic!(asorti_intint_intstr),
            (MapIntInt, MapStrStr) => intrinsic!(asorti_intint_strstr),
            (MapIntFloat, MapIntStr) => intrinsic!(asorti_intfloat_intstr),
            (MapIntFloat, MapStrStr) => intrinsic!(asorti_intfloat_strstr),
            (MapIntStr, MapIntStr) => intrinsic!(asorti_intstr_intstr),
            (MapIntStr, MapStrStr) => intrinsic!(asorti_intstr_strstr),
            (MapStrInt, MapIntStr) => intrinsic!(asorti_strint_intstr),
            (MapStrInt, MapStrStr) => intrinsic!(asorti_strint_strstr),
            (MapStrFloat, MapIntStr) => intrinsic!(asorti_strfloat_intstr),
            (MapStrFloat, MapStrStr) => intrinsic!(asorti_strfloat_strstr),
            (MapStrStr, MapIntStr) => intrinsic!(asorti_strstr_intstr),
            (MapStrStr, MapStrStr) => intrinsic!(asorti_strstr_strstr),
            (s, d) => return err!("invalid map types for asorti: {:?}, {:?}", s, d),
        };
        let rt = self.runtime_val();
        let srcv = self.get_val(src)?;
        let dstv = self.get_val(dst)?;
        let howv = self.get_val(how)?;
        let resv = self.call_intrinsic(func, &mut [rt, srcv, dstv, howv])?;
        self.bind_val(res, resv)
    }

    /// `_median`, `_quantile`, `_var`, `_stddev` and `_mode` (see `array_stats::array_stat`).
    fn array_stat(&mut self, map: Ref, kind: Ref, q: Ref, res: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => intrinsic!(array_stat_int_int),
            MapIntFloat => intrinsic!(array_stat_int_float),
            MapIntStr => intrinsic!(array_stat_int_str),
            MapStrInt => intrinsic!(array_stat_str_int),
            MapStrFloat => intrinsic!(array_stat_str_float),
            MapStrStr => intrinsic!(array_stat_str_str),
            ty => return err!("invalid map type for array statistics: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let kindv = self.get_val(kind)?;
        let qv = self.get_val(q)?;
        let resv = self.call_intrinsic(func, &mut [mapv, kindv, qv])?;
        self.bind_val(res, resv)
    }

    /// `_count_distinct(map)`.
    fn array_count_distinct(&mut self, map: Ref, res: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => intrinsic!(count_distinct_int_int),
            MapIntFloat => intrinsic!(count_distinct_int_float),
            MapIntStr => intrinsic!(count_distinct_int_str),
            MapStrInt => intrinsic!(count_distinct_str_int),
            MapStrFloat => intrinsic!(count_distinct_str_float),
            MapStrStr => intrinsic!(count_distinct_str_str),
            ty => return err!("invalid map type for _count_distinct: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let resv = self.call_intrinsic(func, &mut [mapv])?;
        self.bind_val(res, resv)
    }

    /// `_argmax(map)` and `_argmin(map)`.
    fn array_arg(&mut self, map: Ref, dir: Ref, res: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => intrinsic!(arg_ext_int_int),
            MapIntFloat => intrinsic!(arg_ext_int_float),
            MapIntStr => intrinsic!(arg_ext_int_str),
            MapStrInt => intrinsic!(arg_ext_str_int),
            MapStrFloat => intrinsic!(arg_ext_str_float),
            MapStrStr => intrinsic!(arg_ext_str_str),
            ty => return err!("invalid map type for _argmax/_argmin: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let dirv = self.get_val(dir)?;
        let resv = self.call_intrinsic(func, &mut [mapv, dirv])?;
        self.bind_val(res, resv)
    }

    /// `_top(map, k)`.
    fn array_top(&mut self, map: Ref, k: Ref, res: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => intrinsic!(top_int_int),
            MapIntFloat => intrinsic!(top_int_float),
            MapIntStr => intrinsic!(top_int_str),
            MapStrInt => intrinsic!(top_str_int),
            MapStrFloat => intrinsic!(top_str_float),
            MapStrStr => intrinsic!(top_str_str),
            ty => return err!("invalid map type for _top: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let kv = self.get_val(k)?;
        let resv = self.call_intrinsic(func, &mut [mapv, kv])?;
        self.bind_val(res, resv)
    }

    /// Determines if `map` contains `key` and stores the result (0 or 1) in `dst`.
    ///
    /// Assumes that map and key types match up.
    fn contains_map(&mut self, map: Ref, key: Ref, dst: Ref) -> Result<()> {
        use compile::Ty::*;
        map_key_valid(map.1, key.1)?;
        let func = match map.1 {
            MapIntInt => intrinsic!(contains_intint),
            MapIntFloat => intrinsic!(contains_intfloat),
            MapIntStr => intrinsic!(contains_intstr),
            MapStrInt => intrinsic!(contains_strint),
            MapStrFloat => intrinsic!(contains_strfloat),
            MapStrStr => intrinsic!(contains_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let keyv = self.get_val(key)?;
        let resv = self.call_intrinsic(func, &mut [mapv, keyv])?;
        self.bind_val(dst, resv)?;
        Ok(())
    }

    /// Stores the size of `map` in `dst`.
    fn len_map(&mut self, map: Ref, dst: Ref) -> Result<()> {
        use compile::Ty::*;
        let func = match map.1 {
            MapIntInt => intrinsic!(len_intint),
            MapIntFloat => intrinsic!(len_intfloat),
            MapIntStr => intrinsic!(len_intstr),
            MapStrInt => intrinsic!(len_strint),
            MapStrFloat => intrinsic!(len_strfloat),
            MapStrStr => intrinsic!(len_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let resv = self.call_intrinsic(func, &mut [mapv])?;
        self.bind_val(dst, resv)?;
        Ok(())
    }

    /// Stores `val` into `map` at key `key`.
    ///
    /// Assumes that the types of the input registers match up.
    fn store_map(&mut self, map: Ref, key: Ref, val: Ref) -> Result<()> {
        use compile::Ty::*;
        map_valid(map.1, key.1, val.1)?;
        let func = match map.1 {
            MapIntInt => external!(insert_intint),
            MapIntFloat => external!(insert_intfloat),
            MapIntStr => external!(insert_intstr),
            MapStrInt => external!(insert_strint),
            MapStrFloat => external!(insert_strfloat),
            MapStrStr => external!(insert_strstr),
            ty => return err!("non-map type: {:?}", ty),
        };
        let mapv = self.get_val(map)?;
        let keyv = self.get_val(key)?;
        let valv = self.get_val(val)?;
        self.call_void(func, &mut [mapv, keyv, valv])?;
        Ok(())
    }

    /// Increments the value in `map` at `key` (inserting a default value if necessary) by `by`
    /// (either a float or int register), storing a copy of the value in `dst`.
    fn inc_map(&mut self, map: Ref, key: Ref, by: Ref, dst: Ref) -> Result<()> {
        use compile::Ty::*;
        map_valid(map.1, key.1, dst.1)?;
        let func = match (map.1, by.1) {
            (MapIntInt, Int) => intrinsic!(inc_int_intint),
            (MapIntFloat, Int) => intrinsic!(inc_int_intfloat),
            (MapIntStr, Int) => intrinsic!(inc_int_intstr),
            (MapStrInt, Int) => intrinsic!(inc_int_strint),
            (MapStrFloat, Int) => intrinsic!(inc_int_strfloat),
            (MapStrStr, Int) => intrinsic!(inc_int_strstr),
            (MapIntInt, Float) => intrinsic!(inc_float_intint),
            (MapIntFloat, Float) => intrinsic!(inc_float_intfloat),
            (MapIntStr, Float) => intrinsic!(inc_float_intstr),
            (MapStrInt, Float) => intrinsic!(inc_float_strint),
            (MapStrFloat, Float) => intrinsic!(inc_float_strfloat),
            (MapStrStr, Float) => intrinsic!(inc_float_strstr),
            (_, x) => return err!("invalid increment type passed to inc_map: {:?}", x),
        };
        let mapv = self.get_val(map)?;
        let keyv = self.get_val(key)?;
        let byv = self.get_val(by)?;
        let resv = self.call_intrinsic(func, &mut [mapv, keyv, byv])?;
        self.bind_val(dst, resv)
    }

    /// Wraps `call_intrinsic` for [`Op`]s that have two arguments and return a value.
    fn binop(&mut self, op: Op, dst: &impl Accum, l: &impl Accum, r: &impl Accum) -> Result<()> {
        let lv = self.get_val(l.reflect())?;
        let rv = self.get_val(r.reflect())?;
        let res = self.call_intrinsic(op, &mut [lv, rv])?;
        self.bind_val(dst.reflect(), res)
    }

    /// Wraps `call_intrinsic` for [`Op`]s that have one argument and return a value.
    fn unop(&mut self, op: Op, dst: &impl Accum, x: &impl Accum) -> Result<()> {
        let xv = self.get_val(x.reflect())?;
        let res = self.call_intrinsic(op, &mut [xv])?;
        self.bind_val(dst.reflect(), res)
    }

    fn gen_ll_inst(&mut self, inst: &compile::LL) -> Result<()> {
        use crate::bytecode::Instr::*;
        match inst {
            StoreConstStr(sr, s) => {
                let sv = self.const_str(s);
                self.bind_val(sr.reflect(), sv)
            }
            StoreConstInt(ir, i) => {
                let iv = self.const_int(*i);
                self.bind_val(ir.reflect(), iv)
            }
            StoreConstFloat(fr, f) => {
                let fv = self.const_float(*f);
                self.bind_val(fr.reflect(), fv)
            }
            IntToStr(sr, ir) => self.unop(intrinsic!(int_to_str), sr, ir),
            FloatToStr(sr, fr) => self.unop(intrinsic!(float_to_str), sr, fr),
            FloatToStrOfmt(sr, fr) => self.unop(intrinsic!(float_to_str_ofmt), sr, fr),
            FloatToStrExact(sr, fr) => self.unop(intrinsic!(float_to_str_exact), sr, fr),
            StrToInt(ir, sr) => self.unop(intrinsic!(str_to_int), ir, sr),
            HexStrToInt(ir, sr) => self.unop(intrinsic!(hex_str_to_int), ir, sr),
            StrToFloat(fr, sr) => self.unop(intrinsic!(str_to_float), fr, sr),
            FloatToInt(ir, fr) => self.unop(Op::FloatToInt, ir, fr),
            FloatToBits(ir, fr) => self.unop(intrinsic!(float_to_bits), ir, fr),
            IntToFloat(fr, ir) => self.unop(Op::IntToFloat, fr, ir),
            ToLowerAscii(dst, src) => self.unop(intrinsic!(to_lower_ascii), dst, src),
            ToUpperAscii(dst, src) => self.unop(intrinsic!(to_upper_ascii), dst, src),
            AddInt(res, l, r) => self.binop(op(Arith::Add, false), res, l, r),
            AddFloat(res, l, r) => self.binop(op(Arith::Add, true), res, l, r),
            MinusInt(res, l, r) => self.binop(op(Arith::Minus, false), res, l, r),
            MinusFloat(res, l, r) => self.binop(op(Arith::Minus, true), res, l, r),
            MulInt(res, l, r) => self.binop(op(Arith::Mul, false), res, l, r),
            MulFloat(res, l, r) => self.binop(op(Arith::Mul, true), res, l, r),
            ModInt(res, l, r) => self.binop(op(Arith::Mod, false), res, l, r),
            ModFloat(res, l, r) => self.binop(op(Arith::Mod, true), res, l, r),
            Div(res, l, r) => self.binop(Op::Div, res, l, r),
            Pow(res, l, r) => self.binop(Op::Pow, res, l, r),
            Not(res, ir) => {
                let iv = self.get_val(ir.reflect())?;
                let zero = self.const_int(0);
                let cmp = self.call_intrinsic(
                    Op::Cmp {
                        is_float: false,
                        op: Cmp::Eq,
                    },
                    &mut [iv, zero],
                )?;
                self.bind_val(res.reflect(), cmp)
            }
            NotStr(res, sr, false) => {
                let sv = self.get_val(sr.reflect())?;
                let lenv = self.call_intrinsic(intrinsic!(str_len), &mut [sv])?;
                let zero = self.const_int(0);
                let cmp = self.call_intrinsic(
                    Op::Cmp {
                        is_float: false,
                        op: Cmp::Eq,
                    },
                    &mut [lenv, zero],
                )?;
                self.bind_val(res.reflect(), cmp)
            }
            NotStr(res, sr, true) => self.unop(intrinsic!(not_strnum), res, sr),
            NegInt(res, ir) => self.unop(op(Arith::Neg, false), res, ir),
            NegFloat(res, fr) => self.unop(op(Arith::Neg, true), res, fr),
            Float1(ff, dst, src) => self.unop(Op::Math(*ff), dst, src),
            Float2(ff, dst, l, r) => self.binop(Op::Math(*ff), dst, l, r),
            Int1(bw, dst, src) => self.unop(Op::Bitwise(*bw), dst, src),
            Int2(bw, dst, l, r) => self.binop(Op::Bitwise(*bw), dst, l, r),
            Rand(dst) => {
                let rt = self.runtime_val();
                let res = self.call_intrinsic(intrinsic!(rand_float), &mut [rt])?;
                self.bind_val(dst.reflect(), res)
            }
            Srand(dst, seed) => {
                let rt = self.runtime_val();
                let seedv = self.get_val(seed.reflect())?;
                let res = self.call_intrinsic(intrinsic!(seed_rng), &mut [rt, seedv])?;
                self.bind_val(dst.reflect(), res)
            }
            ReseedRng(dst) => {
                let rt = self.runtime_val();
                let res = self.call_intrinsic(intrinsic!(reseed_rng), &mut [rt])?;
                self.bind_val(dst.reflect(), res)
            }
            Concat(dst, l, r) => self.binop(intrinsic!(concat), dst, l, r),
            ConcatN(dst, args) => self.concat_n(dst, &args[..]),
            StartsWithConst(dst, s, bs) => {
                let s = self.get_val(s.reflect())?;
                let ptr = self.const_slice(bs.clone());
                let len = self.const_int(bs.len() as i64);
                let res = self.call_intrinsic(intrinsic!(starts_with_const), &mut [s, ptr, len])?;
                self.bind_val(dst.reflect(), res)
            }
            Match(dst, l, r) => {
                let lv = self.get_val(l.reflect())?;
                let rv = self.get_val(r.reflect())?;
                let rt = self.runtime_val();
                let res = self.call_intrinsic(intrinsic!(match_pat_loc), &mut [rt, lv, rv])?;
                self.bind_val(dst.reflect(), res)
            }
            IsMatch(dst, l, r) => {
                let lv = self.get_val(l.reflect())?;
                let rv = self.get_val(r.reflect())?;
                let rt = self.runtime_val();
                let res = self.call_intrinsic(intrinsic!(match_pat), &mut [rt, lv, rv])?;
                self.bind_val(dst.reflect(), res)
            }
            MatchConst(res, src, pat) => {
                let rt = self.runtime_val();
                let srcv = self.get_val(src.reflect())?;
                let patv = self.const_re(pat.clone());
                let resv =
                    self.call_intrinsic(intrinsic!(match_const_pat_loc), &mut [rt, srcv, patv])?;
                self.bind_val(res.reflect(), resv)
            }
            IsMatchConst(res, src, pat) => {
                let srcv = self.get_val(src.reflect())?;
                let patv = self.const_re(pat.clone());
                let resv = self.call_intrinsic(intrinsic!(match_const_pat), &mut [srcv, patv])?;
                self.bind_val(res.reflect(), resv)
            }
            SubstrIndex(dst, s, t) => self.binop(intrinsic!(substr_index), dst, s, t),
            SubstrLastIndex(dst, s, t) => self.binop(intrinsic!(substr_last_index), dst, s, t),
            LenStr(dst, x) => self.unop(intrinsic!(len_str), dst, x),
            Strlen(dst, x) => self.unop(intrinsic!(str_len), dst, x),
            Sub(res, pat, s, in_s) => {
                let rt = self.runtime_val();
                let patv = self.get_val(pat.reflect())?;
                let sv = self.get_val(s.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(subst_first), &mut [rt, patv, sv, in_sv])?;
                self.bind_val(res.reflect(), resv)
            }
            GSub(res, pat, s, in_s) => {
                let rt = self.runtime_val();
                let patv = self.get_val(pat.reflect())?;
                let sv = self.get_val(s.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(subst_all), &mut [rt, patv, sv, in_sv])?;
                self.bind_val(res.reflect(), resv)
            }
            GenSubDynamic(res, pat, s, how, in_s) => {
                let rt = self.runtime_val();
                let patv = self.get_val(pat.reflect())?;
                let sv = self.get_val(s.reflect())?;
                let howv = self.get_val(how.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(gen_subst), &mut [rt, patv, sv, howv, in_sv])?;
                self.bind_val(res.reflect(), resv)
            }
            SubConst(res, pat, s, in_s) => {
                let rt = self.runtime_val();
                let patv = self.const_re(pat.clone());
                let sv = self.get_val(s.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(subst_first_const), &mut [rt, patv, sv, in_sv])?;
                self.bind_val(res.reflect(), resv)
            }
            GSubConst(res, pat, s, in_s) => {
                let rt = self.runtime_val();
                let patv = self.const_re(pat.clone());
                let sv = self.get_val(s.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(subst_all_const), &mut [rt, patv, sv, in_sv])?;
                self.bind_val(res.reflect(), resv)
            }
            GenSubConst(res, pat, s, how, in_s) => {
                let rt = self.runtime_val();
                let patv = self.const_re(pat.clone());
                let sv = self.get_val(s.reflect())?;
                let howv = self.get_val(how.reflect())?;
                let in_sv = self.get_val(in_s.reflect())?;
                let resv = self.call_intrinsic(
                    intrinsic!(gen_subst_const),
                    &mut [rt, patv, sv, howv, in_sv],
                )?;
                self.bind_val(res.reflect(), resv)
            }
            EscapeCSV(dst, s) => self.unop(intrinsic!(escape_csv), dst, s),
            EscapeTSV(dst, s) => self.unop(intrinsic!(escape_tsv), dst, s),
            Substr(res, base, l, r) => {
                let basev = self.get_val(base.reflect())?;
                let lv = self.get_val(l.reflect())?;
                let rv = self.get_val(r.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(substr), &mut [basev, lv, rv])?;
                self.bind_val(res.reflect(), resv)
            }
            CharAt(res, text, index) => {
                let text = self.get_val(text.reflect())?;
                let index = self.get_val(index.reflect())?;
                //panic!("invalid index for chat_at: {}, should start with 1", index)
                let resv = self.call_intrinsic(intrinsic!(char_at), &mut [text, index])?;
                self.bind_val(res.reflect(), resv)
            }
            Chars(dst, text) => self.unop(intrinsic!(chars), dst, text),
            LastPart(res, s, sep) => {
                let s = self.get_val(s.reflect())?;
                let sep = self.get_val(sep.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(last_part), &mut [s, sep])?;
                self.bind_val(res.reflect(), resv)
            }
            LTInt(res, l, r) => self.binop(cmp(Cmp::Lt, false), res, l, r),
            GTInt(res, l, r) => self.binop(cmp(Cmp::Gt, false), res, l, r),
            LTEInt(res, l, r) => self.binop(cmp(Cmp::Lte, false), res, l, r),
            GTEInt(res, l, r) => self.binop(cmp(Cmp::Gte, false), res, l, r),
            EQInt(res, l, r) => self.binop(cmp(Cmp::Eq, false), res, l, r),
            LTFloat(res, l, r) => self.binop(cmp(Cmp::Lt, true), res, l, r),
            GTFloat(res, l, r) => self.binop(cmp(Cmp::Gt, true), res, l, r),
            LTEFloat(res, l, r) => self.binop(cmp(Cmp::Lte, true), res, l, r),
            GTEFloat(res, l, r) => self.binop(cmp(Cmp::Gte, true), res, l, r),
            EQFloat(res, l, r) => self.binop(cmp(Cmp::Eq, true), res, l, r),
            CmpStr {
                op,
                dst,
                l,
                r,
                l_kind,
                r_kind,
            } => {
                let lv = self.get_val(l.reflect())?;
                let rv = self.get_val(r.reflect())?;
                let code = self.const_int(runtime::compare::encode(*op, *l_kind, *r_kind));
                let res = self.call_intrinsic(intrinsic!(cmp_str_str), &mut [lv, rv, code])?;
                self.bind_val(dst.reflect(), res)
            }
            CmpStrNum {
                op,
                dst,
                s,
                n,
                s_kind,
                str_on_right,
            } => {
                let sv = self.get_val(s.reflect())?;
                let nv = self.get_val(n.reflect())?;
                let code =
                    self.const_int(runtime::compare::str_num_code(*op, *s_kind, *str_on_right));
                let res = self.call_intrinsic(intrinsic!(cmp_str_num), &mut [sv, nv, code])?;
                self.bind_val(dst.reflect(), res)
            }
            LTStr(res, l, r) => self.binop(intrinsic!(str_lt), res, l, r),
            GTStr(res, l, r) => self.binop(intrinsic!(str_gt), res, l, r),
            LTEStr(res, l, r) => self.binop(intrinsic!(str_lte), res, l, r),
            GTEStr(res, l, r) => self.binop(intrinsic!(str_gte), res, l, r),
            EQStr(res, l, r) => self.binop(intrinsic!(str_eq), res, l, r),
            SetColumn(dst, src) => {
                let rt = self.runtime_val();
                let srcv = self.get_val(src.reflect())?;
                let dstv = self.get_val(dst.reflect())?;
                self.call_void(external!(set_col), &mut [rt, dstv, srcv])?;
                Ok(())
            }
            GetColumn(dst, src) => {
                let rt = self.runtime_val();
                let srcv = self.get_val(src.reflect())?;
                let dstv = self.call_intrinsic(intrinsic!(get_col), &mut [rt, srcv])?;
                self.bind_val(dst.reflect(), dstv)
            }
            JoinCSV(dst, start, end) => {
                let rt = self.runtime_val();
                let startv = self.get_val(start.reflect())?;
                let endv = self.get_val(end.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(join_csv), &mut [rt, startv, endv])?;
                self.bind_val(dst.reflect(), resv)
            }
            JoinTSV(dst, start, end) => {
                let rt = self.runtime_val();
                let startv = self.get_val(start.reflect())?;
                let endv = self.get_val(end.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(join_tsv), &mut [rt, startv, endv])?;
                self.bind_val(dst.reflect(), resv)
            }
            RecordCSV(dst) => {
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(intrinsic!(record_csv), &mut [rt])?;
                self.bind_val(dst.reflect(), resv)
            }
            RecordTSV(dst) => {
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(intrinsic!(record_tsv), &mut [rt])?;
                self.bind_val(dst.reflect(), resv)
            }
            Uuid(dst, version) => {
                let version = self.get_val(version.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(uuid), &mut [version])?;
                self.bind_val(dst.reflect(), resv)
            }
            SnowFlake(dst, machine_id) => {
                let machine_id = self.get_val(machine_id.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(snowflake), &mut [machine_id])?;
                self.bind_val(dst.reflect(), resv)
            }
            Ulid(dst) => {
                let resv = self.call_intrinsic(intrinsic!(ulid), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Tsid(dst) => {
                let resv = self.call_intrinsic(intrinsic!(tsid), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Whoami(dst) => {
                let resv = self.call_intrinsic(intrinsic!(whoami), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Version(dst) => {
                let resv = self.call_intrinsic(intrinsic!(version), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Os(dst) => {
                let resv = self.call_intrinsic(intrinsic!(os), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            OsFamily(dst) => {
                let resv = self.call_intrinsic(intrinsic!(os_family), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Arch(dst) => {
                let resv = self.call_intrinsic(intrinsic!(arch), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Pwd(dst) => {
                let resv = self.call_intrinsic(intrinsic!(pwd), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            UserHome(dst) => {
                let resv = self.call_intrinsic(intrinsic!(user_home), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            GetEnv(dst, name, default_value) => {
                let name = self.get_val(name.reflect())?;
                let default_value = self.get_val(default_value.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(getenv), &mut [name, default_value])?;
                self.bind_val(dst.reflect(), resv)
            }
            LocalIp(dst) => {
                let resv = self.call_intrinsic(intrinsic!(local_ip), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Systime(dst) => {
                let resv = self.call_intrinsic(intrinsic!(systime), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            SystimeMs(dst) => {
                let resv = self.call_intrinsic(intrinsic!(systime_ms), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            Text(op, dst, a, b, c) => {
                let op = self.const_int(op.code());
                let a = self.get_val(a.reflect())?;
                let b = self.get_val(b.reflect())?;
                let c = self.get_val(c.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(text_func), &mut [op, a, b, c])?;
                self.bind_val(dst.reflect(), resv)
            }
            Ord(dst, s) => self.unop(intrinsic!(ord), dst, s),
            Bar(dst, x, min, max, width) => {
                let x = self.get_val(x.reflect())?;
                let min = self.get_val(min.reflect())?;
                let max = self.get_val(max.reflect())?;
                let width = self.get_val(width.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(bar), &mut [x, min, max, width])?;
                self.bind_val(dst.reflect(), resv)
            }
            Encode(dst, format, text) => {
                let format = self.get_val(format.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(encode), &mut [format, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Decode(dst, format, text) => {
                let format = self.get_val(format.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(decode), &mut [format, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Escape(dst, format, text) => {
                let format = self.get_val(format.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(escape), &mut [format, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Color(dst, spec, text) => {
                let spec = self.get_val(spec.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(color), &mut [spec, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Digest(dst, algorithm, text) => {
                let algorithm = self.get_val(algorithm.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(digest), &mut [algorithm, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Hmac(dst, algorithm, key, text) => {
                let algorithm = self.get_val(algorithm.reflect())?;
                let key = self.get_val(key.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(hmac), &mut [algorithm, key, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Jwt(dst, algorithm, key, payload) => {
                let algorithm = self.get_val(algorithm.reflect())?;
                let key = self.get_val(key.reflect())?;
                let payload = self.get_val(payload.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(jwt), &mut [algorithm, key, payload])?;
                self.bind_val(dst.reflect(), resv)
            }
            Dejwt(dst, key, token) => {
                let key = self.get_val(key.reflect())?;
                let token = self.get_val(token.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(dejwt), &mut [key, token])?;
                self.bind_val(dst.reflect(), resv)
            }
            Encrypt(dst, mode, plain_text, key) => {
                let mode = self.get_val(mode.reflect())?;
                let plain_text = self.get_val(plain_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(encrypt), &mut [mode, plain_text, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            Decrypt(dst, mode, encrypted_text, key) => {
                let mode = self.get_val(mode.reflect())?;
                let encrypted_text = self.get_val(encrypted_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(decrypt), &mut [mode, encrypted_text, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            Strftime(dst, format, timestamp, flags, tz) => {
                let format = self.get_val(format.reflect())?;
                let timestamp = self.get_val(timestamp.reflect())?;
                let flags = self.get_val(flags.reflect())?;
                let tz = self.get_val(tz.reflect())?;
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(
                    intrinsic!(strftime),
                    &mut [rt, format, timestamp, flags, tz],
                )?;
                self.bind_val(dst.reflect(), resv)
            }
            Mktime(dst, date_time_text, utc, timezone) => {
                let date_time_text = self.get_val(date_time_text.reflect())?;
                let utc = self.get_val(utc.reflect())?;
                let timezone = self.get_val(timezone.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(mktime), &mut [date_time_text, utc, timezone])?;
                self.bind_val(dst.reflect(), resv)
            }
            Duration(dst, expr) => self.unop(intrinsic!(duration), dst, expr),
            Strptime(dst, text, format, timezone) => {
                let text = self.get_val(text.reflect())?;
                let format = self.get_val(format.reflect())?;
                let timezone = self.get_val(timezone.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(strptime), &mut [text, format, timezone])?;
                self.bind_val(dst.reflect(), resv)
            }
            UuidExtractTimestamp(dst, id, epoch_ms) => {
                let id = self.get_val(id.reflect())?;
                let epoch_ms = self.get_val(epoch_ms.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(uuid_extract_timestamp), &mut [id, epoch_ms])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateAdd(dst, timestamp, n, unit) => {
                let timestamp = self.get_val(timestamp.reflect())?;
                let n = self.get_val(n.reflect())?;
                let unit = self.get_val(unit.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(date_add), &mut [timestamp, n, unit])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateAddStr(dst, date_time_text, n, unit) => {
                let date_time_text = self.get_val(date_time_text.reflect())?;
                let n = self.get_val(n.reflect())?;
                let unit = self.get_val(unit.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(date_add_str), &mut [date_time_text, n, unit])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateDiff(dst, unit, start, end) => {
                let unit = self.get_val(unit.reflect())?;
                let start = self.get_val(start.reflect())?;
                let end = self.get_val(end.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(date_diff), &mut [unit, start, end])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateTrunc(dst, unit, timestamp) => {
                let unit = self.get_val(unit.reflect())?;
                let timestamp = self.get_val(timestamp.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(date_trunc), &mut [unit, timestamp])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateDiffStr(dst, unit, start, end) => {
                let unit = self.get_val(unit.reflect())?;
                let start = self.get_val(start.reflect())?;
                let end = self.get_val(end.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(date_diff_str), &mut [unit, start, end])?;
                self.bind_val(dst.reflect(), resv)
            }
            DateTruncStr(dst, unit, date_time_text) => {
                let unit = self.get_val(unit.reflect())?;
                let date_time_text = self.get_val(date_time_text.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(date_trunc_str), &mut [unit, date_time_text])?;
                self.bind_val(dst.reflect(), resv)
            }
            ToIso8601(dst, timestamp) => self.unop(intrinsic!(to_iso8601), dst, timestamp),
            ToIso8601Str(dst, date_time_text) => {
                self.unop(intrinsic!(to_iso8601_str), dst, date_time_text)
            }
            MkBool(dst, text) => self.unop(intrinsic!(mkbool), dst, text),
            MkPassword(dst, len) => self.unop(intrinsic!(mkpass), dst, len),
            Fend(dst, src) => self.unop(intrinsic!(fend), dst, src),
            Decimal(op, dst, a, b, c, d) => {
                let op = self.const_int(op.code());
                let a = self.get_val(a.reflect())?;
                let b = self.get_val(b.reflect())?;
                let c = self.get_val(c.reflect())?;
                let d = self.get_val(d.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(decimal), &mut [op, a, b, c, d])?;
                self.bind_val(dst.reflect(), resv)
            }
            DecCmp(dst, a, b) => {
                let a = self.get_val(a.reflect())?;
                let b = self.get_val(b.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(dec_cmp), &mut [a, b])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapStrIntEval(dst, formula, context) => {
                let formula = self.get_val(formula.reflect())?;
                let context = self.get_val(context.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(eval_int_context), &mut [formula, context])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapStrFloatEval(dst, formula, context) => {
                let formula = self.get_val(formula.reflect())?;
                let context = self.get_val(context.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(eval_float_context), &mut [formula, context])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapStrStrEval(dst, formula, context) => {
                let formula = self.get_val(formula.reflect())?;
                let context = self.get_val(context.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(eval_context), &mut [formula, context])?;
                self.bind_val(dst.reflect(), resv)
            }
            Eval(dst, formula) => {
                let formula = self.get_val(formula.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(eval), &mut [formula])?;
                self.bind_val(dst.reflect(), resv)
            }
            Url(dst, src) => self.unop(intrinsic!(url), dst, src),
            Record(dst, src) => self.unop(intrinsic!(record), dst, src),
            Message(dst, src) => self.unop(intrinsic!(message), dst, src),
            Pairs(dst, src, pair_sep, kv_sep) => {
                let src = self.get_val(src.reflect())?;
                let pair_sep = self.get_val(pair_sep.reflect())?;
                let kv_sep = self.get_val(kv_sep.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(pairs), &mut [src, pair_sep, kv_sep])?;
                self.bind_val(dst.reflect(), resv)
            }
            Grok(dst, text, pattern, defs) => {
                let text = self.get_val(text.reflect())?;
                let pattern = self.get_val(pattern.reflect())?;
                let defs = self.get_val(defs.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(grok), &mut [text, pattern, defs])?;
                self.bind_val(dst.reflect(), resv)
            }
            SemVer(dst, src) => self.unop(intrinsic!(semver), dst, src),
            Path(dst, src) => self.unop(intrinsic!(path), dst, src),
            DataUrl(dst, src) => self.unop(intrinsic!(data_url), dst, src),
            DateTime(dst, timestamp) => self.unop(intrinsic!(datetime), dst, timestamp),
            TypeOfArray(dst) => {
                let resv = self.call_intrinsic(intrinsic!(type_of_array), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            TypeOfNumber(dst) => {
                let resv = self.call_intrinsic(intrinsic!(type_of_number), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            TypeOfString(dst, src, true) => self.unop(intrinsic!(type_of_strnum), dst, src),
            TypeOfString(dst, src, false) => self.unop(intrinsic!(type_of_string), dst, src),
            TypeOfUnassigned(dst) => {
                let resv = self.call_intrinsic(intrinsic!(type_of_unassigned), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsArrayTrue(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_array_true), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsArrayFalse(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_array_false), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsIntTrue(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_int_true), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsIntFalse(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_int_false), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsStrInt(dst, text) => {
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(is_str_int), &mut [text])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsNumTrue(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_num_true), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsNumFalse(dst) => {
                let resv = self.call_intrinsic(intrinsic!(is_num_false), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsStrNum(dst, text) => {
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(is_str_num), &mut [text])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsFormat(dst, format, text) => {
                let format = self.get_val(format.reflect())?;
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(is_format), &mut [format, text])?;
                self.bind_val(dst.reflect(), resv)
            }
            IsNull(dst, text) => self.unop(intrinsic!(is_null), dst, text),
            Shlex(dst, text) => self.unop(intrinsic!(shlex), dst, text),
            Tuple(dst, text) => self.unop(intrinsic!(tuple), dst, text),
            Flags(dst, text) => self.unop(intrinsic!(flags), dst, text),
            ParseArray(dst, text) => self.unop(intrinsic!(parse_array), dst, text),
            Hex2Rgb(dst, text) => self.unop(intrinsic!(hex2rgb), dst, text),
            Rgb2Hex(dst, red, green, blue) => {
                let red = self.get_val(red.reflect())?;
                let green = self.get_val(green.reflect())?;
                let blue = self.get_val(blue.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(rgb2hex), &mut [red, green, blue])?;
                self.bind_val(dst.reflect(), resv)
            }
            Variant(dst, text) => self.unop(intrinsic!(variant), dst, text),
            Func(dst, text) => self.unop(intrinsic!(func), dst, text),
            SqliteQuery(dst, db_path, sql, params) => {
                let db_path = self.get_val(db_path.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(sqlite_query), &mut [db_path, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            SqliteExecute(dst, db_path, sql, params) => {
                let db_path = self.get_val(db_path.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(sqlite_execute), &mut [db_path, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            MysqlQuery(dst, db_url, sql, params) => {
                let db_url = self.get_val(db_url.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(mysql_query), &mut [db_url, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            MysqlExecute(dst, db_url, sql, params) => {
                let db_url = self.get_val(db_url.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(mysql_execute), &mut [db_url, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            PgQuery(dst, db_url, sql, params) => {
                let db_url = self.get_val(db_url.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(pg_query), &mut [db_url, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            PgExecute(dst, db_url, sql, params) => {
                let db_url = self.get_val(db_url.reflect())?;
                let sql = self.get_val(sql.reflect())?;
                let params = self.get_val(params.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(pg_execute), &mut [db_url, sql, params])?;
                self.bind_val(dst.reflect(), resv)
            }
            FromJson(dst, src) => self.unop(intrinsic!(from_json), dst, src),
            JsonFlatten(dst, src) => self.unop(intrinsic!(json_flatten), dst, src),
            MapIntIntToStrs(dst, arr) => self.unop(intrinsic!(map_int_int_to_strs), dst, arr),
            MapIntFloatToStrs(dst, arr) => self.unop(intrinsic!(map_int_float_to_strs), dst, arr),
            MapStrIntToStrs(dst, arr) => self.unop(intrinsic!(map_str_int_to_strs), dst, arr),
            MapStrFloatToStrs(dst, arr) => self.unop(intrinsic!(map_str_float_to_strs), dst, arr),
            MapIntIntToJson(dst, arr) => self.unop(intrinsic!(map_int_int_to_json), dst, arr),
            MapIntFloatToJson(dst, arr) => self.unop(intrinsic!(map_int_float_to_json), dst, arr),
            MapIntStrToJson(dst, arr) => self.unop(intrinsic!(map_int_str_to_json), dst, arr),
            MapStrIntToJson(dst, arr) => self.unop(intrinsic!(map_str_int_to_json), dst, arr),
            MapStrFloatToJson(dst, arr) => self.unop(intrinsic!(map_str_float_to_json), dst, arr),
            MapStrStrToJson(dst, arr) => self.unop(intrinsic!(map_str_str_to_json), dst, arr),
            StrToJson(dst, text) => self.unop(intrinsic!(str_to_json), dst, text),
            IntToJson(dst, num) => self.unop(intrinsic!(int_to_json), dst, num),
            FloatToJson(dst, num) => self.unop(intrinsic!(float_to_json), dst, num),
            NullToJson(dst) => {
                let resv = self.call_intrinsic(intrinsic!(null_to_json), &mut [])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonValue(dst, json_text, json_path) => {
                let json_text = self.get_val(json_text.reflect())?;
                let json_path = self.get_val(json_path.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(json_value), &mut [json_text, json_path])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonHas(dst, json_text, key) => {
                let json_text = self.get_val(json_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(json_has), &mut [json_text, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonGet(dst, json_text, key) => {
                let json_text = self.get_val(json_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(json_get), &mut [json_text, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonSet(dst, json_text, key, value) => {
                let json_text = self.get_val(json_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let value = self.get_val(value.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(json_set), &mut [json_text, key, value])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonDel(dst, json_text, key) => {
                let json_text = self.get_val(json_text.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(json_del), &mut [json_text, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            JsonQuery(dst, json_text, json_path) => {
                let json_text = self.get_val(json_text.reflect())?;
                let json_path = self.get_val(json_path.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(json_query), &mut [json_text, json_path])?;
                self.bind_val(dst.reflect(), resv)
            }
            HtmlValue(dst, html_text, selector) => {
                let html_text = self.get_val(html_text.reflect())?;
                let selector = self.get_val(selector.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(html_value), &mut [html_text, selector])?;
                self.bind_val(dst.reflect(), resv)
            }
            HtmlQuery(dst, html_text, selector) => {
                let html_text = self.get_val(html_text.reflect())?;
                let selector = self.get_val(selector.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(html_query), &mut [html_text, selector])?;
                self.bind_val(dst.reflect(), resv)
            }
            XmlValue(dst, xml_text, xpath) => {
                let xml_text = self.get_val(xml_text.reflect())?;
                let xpath = self.get_val(xpath.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(xml_value), &mut [xml_text, xpath])?;
                self.bind_val(dst.reflect(), resv)
            }
            XmlQuery(dst, xml_text, xpath) => {
                let xml_text = self.get_val(xml_text.reflect())?;
                let xpath = self.get_val(xpath.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(xml_query), &mut [xml_text, xpath])?;
                self.bind_val(dst.reflect(), resv)
            }
            DumpMapIntInt(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_int_int), &mut [arr])?;
                Ok(())
            }
            DumpMapIntFloat(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_int_float), &mut [arr])?;
                Ok(())
            }
            DumpMapIntStr(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_int_str), &mut [arr])?;
                Ok(())
            }
            DumpMapStrInt(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_str_int), &mut [arr])?;
                Ok(())
            }
            DumpMapStrFloat(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_str_float), &mut [arr])?;
                Ok(())
            }
            DumpMapStrStr(arr) => {
                let arr = self.get_val(arr.reflect())?;
                self.call_void(external!(dump_map_str_str), &mut [arr])?;
                Ok(())
            }
            DumpStr(text) => {
                let text = self.get_val(text.reflect())?;
                self.call_void(external!(dump_str), &mut [text])?;
                Ok(())
            }
            DumpInt(num) => {
                let num = self.get_val(num.reflect())?;
                self.call_void(external!(dump_int), &mut [num])?;
                Ok(())
            }
            DumpFloat(num) => {
                let num = self.get_val(num.reflect())?;
                self.call_void(external!(dump_float), &mut [num])?;
                Ok(())
            }
            DumpNull() => {
                self.call_void(external!(dump_null), &mut [])?;
                Ok(())
            }
            MapIntIntJoin(dst, arr, sep) => {
                let arr = self.get_val(arr.reflect())?;
                let sep = self.get_val(sep.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(map_int_int_join), &mut [arr, sep])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapIntFloatJoin(dst, arr, sep) => {
                let arr = self.get_val(arr.reflect())?;
                let sep = self.get_val(sep.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(map_int_float_join), &mut [arr, sep])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapIntStrJoin(dst, arr, sep) => {
                let arr = self.get_val(arr.reflect())?;
                let sep = self.get_val(sep.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(map_int_str_join), &mut [arr, sep])?;
                self.bind_val(dst.reflect(), resv)
            }
            MapIntIntMax(dst, arr) => self.unop(intrinsic!(map_int_int_max), dst, arr),
            MapIntFloatMax(dst, arr) => self.unop(intrinsic!(map_int_float_max), dst, arr),
            MapIntIntMin(dst, arr) => self.unop(intrinsic!(map_int_int_min), dst, arr),
            MapIntFloatMin(dst, arr) => self.unop(intrinsic!(map_int_float_min), dst, arr),
            MapIntIntSum(dst, arr) => {
                let rt = self.runtime_val();
                let arrv = self.get_val(arr.reflect())?;
                let res = self.call_intrinsic(intrinsic!(map_int_int_sum), &mut [rt, arrv])?;
                self.bind_val(dst.reflect(), res)
            }
            MapIntFloatSum(dst, arr) => self.unop(intrinsic!(map_int_float_sum), dst, arr),
            MapIntFloatMean(dst, arr) => self.unop(intrinsic!(map_int_float_mean), dst, arr),
            FromCsv(dst, src) => self.unop(intrinsic!(from_csv), dst, src),
            MapIntIntToCsv(dst, arr) => self.unop(intrinsic!(map_int_int_to_csv), dst, arr),
            MapIntFloatToCsv(dst, arr) => self.unop(intrinsic!(map_int_float_to_csv), dst, arr),
            MapIntStrToCsv(dst, arr) => self.unop(intrinsic!(map_int_str_to_csv), dst, arr),
            HttpGet(dst, url, headers) => {
                let url = self.get_val(url.reflect())?;
                let headers = self.get_val(headers.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(http_get), &mut [url, headers])?;
                self.bind_val(dst.reflect(), resv)
            }
            HttpPost(dst, url, body, headers) => {
                let url = self.get_val(url.reflect())?;
                let headers = self.get_val(headers.reflect())?;
                let body = self.get_val(body.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(http_post), &mut [url, headers, body])?;
                self.bind_val(dst.reflect(), resv)
            }
            SendMail(from, to, subject, body, url) => {
                let from = self.get_val(from.reflect())?;
                let to = self.get_val(to.reflect())?;
                let subject = self.get_val(subject.reflect())?;
                let body = self.get_val(body.reflect())?;
                let url = self.get_val(url.reflect())?;
                self.call_void(external!(send_mail), &mut [from, to, subject, body, url])?;
                Ok(())
            }
            S3Get(dst, bucket, object_name) => {
                let bucket = self.get_val(bucket.reflect())?;
                let object_name = self.get_val(object_name.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(s3_get), &mut [bucket, object_name])?;
                self.bind_val(dst.reflect(), resv)
            }
            S3Put(dst, bucket, object_name, body) => {
                let bucket = self.get_val(bucket.reflect())?;
                let object_name = self.get_val(object_name.reflect())?;
                let body = self.get_val(body.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(s3_put), &mut [bucket, object_name, body])?;
                self.bind_val(dst.reflect(), resv)
            }
            Trim(dst, src, pat) => {
                let src = self.get_val(src.reflect())?;
                let pat = self.get_val(pat.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(trim), &mut [src, pat])?;
                self.bind_val(dst.reflect(), resv)
            }
            Strtonum(dst, text) => self.unop(intrinsic!(strtonum), dst, text),
            AwkStrtonum(dst, text, strnum) => {
                let textv = self.get_val(text.reflect())?;
                let strnumv = self.const_int(*strnum as i64);
                let res = self.call_intrinsic(intrinsic!(awk_strtonum), &mut [textv, strnumv])?;
                self.bind_val(dst.reflect(), res)
            }
            FormatBytes(dst, size) => self.unop(intrinsic!(format_bytes), dst, size),
            ToBytes(dst, text) => self.unop(intrinsic!(to_bytes), dst, text),
            StartsWith(dst, text, prefix) => {
                let text = self.get_val(text.reflect())?;
                let prefix = self.get_val(prefix.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(starts_with), &mut [text, prefix])?;
                self.bind_val(dst.reflect(), resv)
            }
            EndsWith(dst, text, suffix) => {
                let text = self.get_val(text.reflect())?;
                let suffix = self.get_val(suffix.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(ends_with), &mut [text, suffix])?;
                self.bind_val(dst.reflect(), resv)
            }
            TextContains(dst, text, child) => {
                let text = self.get_val(text.reflect())?;
                let child = self.get_val(child.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(text_contains), &mut [text, child])?;
                self.bind_val(dst.reflect(), resv)
            }
            EqIgnoreCase(dst, left, right) => {
                let left = self.get_val(left.reflect())?;
                let right = self.get_val(right.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(eq_ignore_case), &mut [left, right])?;
                self.bind_val(dst.reflect(), resv)
            }
            Capitalize(dst, text) => self.unop(intrinsic!(capitalize), dst, text),
            UnCapitalize(dst, text) => self.unop(intrinsic!(uncapitalize), dst, text),
            CamelCase(dst, text) => self.unop(intrinsic!(camel_case), dst, text),
            KebabCase(dst, text) => self.unop(intrinsic!(kebab_case), dst, text),
            SnakeCase(dst, text) => self.unop(intrinsic!(snake_case), dst, text),
            TitleCase(dst, text) => self.unop(intrinsic!(title_case), dst, text),
            PascalCase(dst, text) => self.unop(intrinsic!(pascal_case), dst, text),
            Figlet(dst, text) => self.unop(intrinsic!(figlet), dst, text),
            PadLeft(dst, text, len, pad) => {
                let text = self.get_val(text.reflect())?;
                let len = self.get_val(len.reflect())?;
                let pad = self.get_val(pad.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(pad_left), &mut [text, len, pad])?;
                self.bind_val(dst.reflect(), resv)
            }
            PadRight(dst, text, len, pad) => {
                let text = self.get_val(text.reflect())?;
                let len = self.get_val(len.reflect())?;
                let pad = self.get_val(pad.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(pad_right), &mut [text, len, pad])?;
                self.bind_val(dst.reflect(), resv)
            }
            PadBoth(dst, text, len, pad) => {
                let text = self.get_val(text.reflect())?;
                let len = self.get_val(len.reflect())?;
                let pad = self.get_val(pad.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(pad_both), &mut [text, len, pad])?;
                self.bind_val(dst.reflect(), resv)
            }
            StrCmp(dst, text1, text2) => {
                let text1 = self.get_val(text1.reflect())?;
                let text2 = self.get_val(text2.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(strcmp), &mut [text1, text2])?;
                self.bind_val(dst.reflect(), resv)
            }
            Similar(dst, text1, text2) => {
                let text1 = self.get_val(text1.reflect())?;
                let text2 = self.get_val(text2.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(similar), &mut [text1, text2])?;
                self.bind_val(dst.reflect(), resv)
            }
            Mask(dst, text) => self.unop(intrinsic!(mask), dst, text),
            Repeat(dst, text, n) => {
                let text = self.get_val(text.reflect())?;
                let n = self.get_val(n.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(repeat), &mut [text, n])?;
                self.bind_val(dst.reflect(), resv)
            }
            Wrap(dst, text, width) => {
                let text = self.get_val(text.reflect())?;
                let width = self.get_val(width.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(wrap), &mut [text, width])?;
                self.bind_val(dst.reflect(), resv)
            }
            DefaultIfEmpty(dst, text, default_value) => {
                let text = self.get_val(text.reflect())?;
                let default_value = self.get_val(default_value.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(default_if_empty), &mut [text, default_value])?;
                self.bind_val(dst.reflect(), resv)
            }
            AppendIfMissing(dst, text, suffix) => {
                let text = self.get_val(text.reflect())?;
                let suffix = self.get_val(suffix.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(append_if_missing), &mut [text, suffix])?;
                self.bind_val(dst.reflect(), resv)
            }
            PrependIfMissing(dst, text, prefix) => {
                let text = self.get_val(text.reflect())?;
                let prefix = self.get_val(prefix.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(prepend_if_missing), &mut [text, prefix])?;
                self.bind_val(dst.reflect(), resv)
            }
            RemoveIfBegin(dst, text, prefix) => {
                let text = self.get_val(text.reflect())?;
                let prefix = self.get_val(prefix.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(remove_if_begin), &mut [text, prefix])?;
                self.bind_val(dst.reflect(), resv)
            }
            RemoveIfEnd(dst, text, suffix) => {
                let text = self.get_val(text.reflect())?;
                let suffix = self.get_val(suffix.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(remove_if_end), &mut [text, suffix])?;
                self.bind_val(dst.reflect(), resv)
            }
            Quote(dst, text) => {
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(quote), &mut [text])?;
                self.bind_val(dst.reflect(), resv)
            }
            DoubleQuote(dst, text) => {
                let text = self.get_val(text.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(double_quote), &mut [text])?;
                self.bind_val(dst.reflect(), resv)
            }
            Words(dst, text) => self.unop(intrinsic!(words), dst, text),
            Lines(dst, text) => self.unop(intrinsic!(lines), dst, text),
            Truncate(dst, src, len, place_holder) => {
                let src = self.get_val(src.reflect())?;
                let len = self.get_val(len.reflect())?;
                let place_holder = self.get_val(place_holder.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(truncate), &mut [src, len, place_holder])?;
                self.bind_val(dst.reflect(), resv)
            }
            Parse(dst, text, template) => {
                let text = self.get_val(text.reflect())?;
                let template = self.get_val(template.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(parse), &mut [text, template])?;
                self.bind_val(dst.reflect(), resv)
            }
            RegexParse(dst, text, template) => {
                let text = self.get_val(text.reflect())?;
                let template = self.get_val(template.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(rparse), &mut [text, template])?;
                self.bind_val(dst.reflect(), resv)
            }
            KvGet(dst, namespace, key) => {
                let namespace = self.get_val(namespace.reflect())?;
                let key = self.get_val(key.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(kv_get), &mut [namespace, key])?;
                self.bind_val(dst.reflect(), resv)
            }
            KvPut(namespace, key, value) => {
                let namespace = self.get_val(namespace.reflect())?;
                let key = self.get_val(key.reflect())?;
                let value = self.get_val(value.reflect())?;
                self.call_void(external!(kv_put), &mut [namespace, key, value])?;
                Ok(())
            }
            KvDelete(namespace, key) => {
                let namespace = self.get_val(namespace.reflect())?;
                let key = self.get_val(key.reflect())?;
                self.call_void(external!(kv_delete), &mut [namespace, key])?;
                Ok(())
            }
            KvClear(namespace) => {
                let namespace = self.get_val(namespace.reflect())?;
                self.call_void(external!(kv_clear), &mut [namespace])?;
                Ok(())
            }
            ReadAll(dst, path) => {
                let path = self.get_val(path.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(read_all), &mut [path])?;
                self.bind_val(dst.reflect(), resv)
            }
            WriteAll(path, content) => {
                let path = self.get_val(path.reflect())?;
                let content = self.get_val(content.reflect())?;
                self.call_void(external!(write_all), &mut [path, content])?;
                Ok(())
            }
            ReadConfig(dst, path) => {
                let path = self.get_val(path.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(read_config), &mut [path])?;
                self.bind_val(dst.reflect(), resv)
            }
            LogDebug(message) => {
                let message = self.get_val(message.reflect())?;
                let rt = self.runtime_val();
                self.call_void(external!(log_debug), &mut [rt, message])?;
                Ok(())
            }
            LogInfo(message) => {
                let message = self.get_val(message.reflect())?;
                let rt = self.runtime_val();
                self.call_void(external!(log_info), &mut [rt, message])?;
                Ok(())
            }
            LogWarn(message) => {
                let message = self.get_val(message.reflect())?;
                let rt = self.runtime_val();
                self.call_void(external!(log_warn), &mut [rt, message])?;
                Ok(())
            }
            LogError(message) => {
                let message = self.get_val(message.reflect())?;
                let rt = self.runtime_val();
                self.call_void(external!(log_error), &mut [rt, message])?;
                Ok(())
            }
            Publish(namespace, body) => {
                let namespace = self.get_val(namespace.reflect())?;
                let body = self.get_val(body.reflect())?;
                self.call_void(external!(publish), &mut [namespace, body])?;
                Ok(())
            }
            BloomFilterInsert(item, group) => {
                let item = self.get_val(item.reflect())?;
                let group = self.get_val(group.reflect())?;
                self.call_void(external!(bf_insert), &mut [item, group])?;
                Ok(())
            }
            BloomFilterContains(dst, item, group) => {
                let item = self.get_val(item.reflect())?;
                let group = self.get_val(group.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(bf_contains), &mut [item, group])?;
                self.bind_val(dst.reflect(), resv)
            }
            BloomFilterContainsWithInsert(dst, item, group) => {
                let item = self.get_val(item.reflect())?;
                let group = self.get_val(group.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(bf_icontains), &mut [item, group])?;
                self.bind_val(dst.reflect(), resv)
            }
            Jev(dst, record, instructions, threshold) => {
                let record = self.get_val(record.reflect())?;
                let instructions = self.get_val(instructions.reflect())?;
                let threshold = self.get_val(threshold.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(jev), &mut [record, instructions, threshold])?;
                self.bind_val(dst.reflect(), resv)
            }
            JevProb(dst, record, instructions) => {
                let record = self.get_val(record.reflect())?;
                let instructions = self.get_val(instructions.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(jev_prob), &mut [record, instructions])?;
                self.bind_val(dst.reflect(), resv)
            }
            JevChoice(dst, record, instructions, options) => {
                let record = self.get_val(record.reflect())?;
                let instructions = self.get_val(instructions.reflect())?;
                let options = self.get_val(options.reflect())?;
                let resv = self
                    .call_intrinsic(intrinsic!(jev_choice), &mut [record, instructions, options])?;
                self.bind_val(dst.reflect(), resv)
            }
            JevScore(dst, record, instructions, levels) => {
                let record = self.get_val(record.reflect())?;
                let instructions = self.get_val(instructions.reflect())?;
                let levels = self.get_val(levels.reflect())?;
                let resv = self
                    .call_intrinsic(intrinsic!(jev_score), &mut [record, instructions, levels])?;
                self.bind_val(dst.reflect(), resv)
            }
            Fake(dst, data, locale) => {
                let data = self.get_val(data.reflect())?;
                let locale = self.get_val(locale.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(fake), &mut [data, locale])?;
                self.bind_val(dst.reflect(), resv)
            }
            Min(dst, args) => self.min_max_n(dst, &args[..], /*is_max=*/ false),
            Max(dst, args) => self.min_max_n(dst, &args[..], /*is_max=*/ true),
            MinMaxInt(dst, args, is_max) => {
                let args: Vec<Ref> = args.iter().map(|a| a.reflect()).collect();
                self.min_max_num_n(dst.reflect(), &args, *is_max)
            }
            MinMaxFloat(dst, args, is_max) => {
                let args: Vec<Ref> = args.iter().map(|a| a.reflect()).collect();
                self.min_max_num_n(dst.reflect(), &args, *is_max)
            }
            Bucket(dst, x, edges) => self.bucket_n(dst, x, &edges[..]),
            RowHash(dst, args) => self.row_hash_n(dst, &args[..]),
            DfStr(op, dst, args) => self.df_n(op.code(), dst.reflect(), &args[..]),
            DfInt(op, dst, args) => self.df_n(op.code(), dst.reflect(), &args[..]),
            DfColumns(dst, d, arr) => {
                let d = self.get_val(d.reflect())?;
                let arr = self.get_val(arr.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(df_columns), &mut [d, arr])?;
                self.bind_val(dst.reflect(), resv)
            }
            DfCol(dst, d, col, arr) => {
                let d = self.get_val(d.reflect())?;
                let col = self.get_val(col.reflect())?;
                let arr = self.get_val(arr.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(df_col), &mut [d, col, arr])?;
                self.bind_val(dst.reflect(), resv)
            }
            DfRow(dst, d, row, arr) => {
                let d = self.get_val(d.reflect())?;
                let row = self.get_val(row.reflect())?;
                let arr = self.get_val(arr.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(df_row), &mut [d, row, arr])?;
                self.bind_val(dst.reflect(), resv)
            }
            DfToMap(dst, d, key, val, arr) => {
                let d = self.get_val(d.reflect())?;
                let key = self.get_val(key.reflect())?;
                let val = self.get_val(val.reflect())?;
                let arr = self.get_val(arr.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(df_to_map), &mut [d, key, val, arr])?;
                self.bind_val(dst.reflect(), resv)
            }
            DfFromArray(dst, arr, names) => {
                let arr = self.get_val(arr.reflect())?;
                let names = self.get_val(names.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(df_from_array), &mut [arr, names])?;
                self.bind_val(dst.reflect(), resv)
            }
            Seq(dst, start, step, end) => {
                let start = self.get_val(start.reflect())?;
                let step = self.get_val(step.reflect())?;
                let end = self.get_val(end.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(seq), &mut [start, step, end])?;
                self.bind_val(dst.reflect(), resv)
            }
            Uniq(dst, src, param) => {
                let src = self.get_val(src.reflect())?;
                let param = self.get_val(param.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(uniq), &mut [src, param])?;
                self.bind_val(dst.reflect(), resv)
            }
            UniqInt(dst, src, param) => {
                let src = self.get_val(src.reflect())?;
                let param = self.get_val(param.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(uniq_int), &mut [src, param])?;
                self.bind_val(dst.reflect(), resv)
            }
            UniqFloat(dst, src, param) => {
                let src = self.get_val(src.reflect())?;
                let param = self.get_val(param.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(uniq_float), &mut [src, param])?;
                self.bind_val(dst.reflect(), resv)
            }
            JoinColumns(dst, start, end, sep) => {
                let rt = self.runtime_val();
                let startv = self.get_val(start.reflect())?;
                let endv = self.get_val(end.reflect())?;
                let sepv = self.get_val(sep.reflect())?;
                let resv =
                    self.call_intrinsic(intrinsic!(join_cols), &mut [rt, startv, endv, sepv])?;
                self.bind_val(dst.reflect(), resv)
            }
            SplitInt(flds, to_split, arr, pat) => {
                let rt = self.runtime_val();
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val(arr.reflect())?;
                let patv = self.get_val(pat.reflect())?;
                let fldsv =
                    self.call_intrinsic(intrinsic!(split_int), &mut [rt, tsv, arrv, patv])?;
                self.bind_val(flds.reflect(), fldsv)
            }
            SplitIntConst(flds, to_split, arr, pat) => {
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val(arr.reflect())?;
                let patv = self.const_re(pat.clone());
                let fldsv =
                    self.call_intrinsic(intrinsic!(split_int_const), &mut [tsv, arrv, patv])?;
                self.bind_val(flds.reflect(), fldsv)
            }
            SplitStrConst(flds, to_split, arr, pat) => {
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val(arr.reflect())?;
                let patv = self.const_re(pat.clone());
                let fldsv =
                    self.call_intrinsic(intrinsic!(split_str_const), &mut [tsv, arrv, patv])?;
                self.bind_val(flds.reflect(), fldsv)
            }
            SplitSeps {
                res,
                to_split,
                arr_ty,
                arr,
                pat,
                seps_ty,
                seps,
                patsplit,
                re: None,
            } => {
                use compile::Ty::{MapIntStr, MapStrStr};
                let func = match (arr_ty, seps_ty, patsplit) {
                    (MapIntStr, MapIntStr, false) => intrinsic!(split_seps_int_int),
                    (MapIntStr, MapStrStr, false) => intrinsic!(split_seps_int_str),
                    (MapStrStr, MapIntStr, false) => intrinsic!(split_seps_str_int),
                    (MapStrStr, MapStrStr, false) => intrinsic!(split_seps_str_str),
                    (MapIntStr, MapIntStr, true) => intrinsic!(patsplit_int_int),
                    (MapIntStr, MapStrStr, true) => intrinsic!(patsplit_int_str),
                    (MapStrStr, MapIntStr, true) => intrinsic!(patsplit_str_int),
                    (MapStrStr, MapStrStr, true) => intrinsic!(patsplit_str_str),
                    (a, s, _) => return err!("invalid map types for split: {:?}, {:?}", a, s),
                };
                let rt = self.runtime_val();
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val((*arr, *arr_ty))?;
                let patv = self.get_val(pat.reflect())?;
                let sepsv = self.get_val((*seps, *seps_ty))?;
                let resv = self.call_intrinsic(func, &mut [rt, tsv, arrv, patv, sepsv])?;
                self.bind_val(res.reflect(), resv)
            }
            SplitSeps {
                res,
                to_split,
                arr_ty,
                arr,
                seps_ty,
                seps,
                patsplit,
                re: Some(re),
                ..
            } => {
                use compile::Ty::{MapIntStr, MapStrStr};
                let func = match (arr_ty, seps_ty, patsplit) {
                    (MapIntStr, MapIntStr, false) => intrinsic!(split_seps_const_int_int),
                    (MapIntStr, MapStrStr, false) => intrinsic!(split_seps_const_int_str),
                    (MapStrStr, MapIntStr, false) => intrinsic!(split_seps_const_str_int),
                    (MapStrStr, MapStrStr, false) => intrinsic!(split_seps_const_str_str),
                    (MapIntStr, MapIntStr, true) => intrinsic!(patsplit_const_int_int),
                    (MapIntStr, MapStrStr, true) => intrinsic!(patsplit_const_int_str),
                    (MapStrStr, MapIntStr, true) => intrinsic!(patsplit_const_str_int),
                    (MapStrStr, MapStrStr, true) => intrinsic!(patsplit_const_str_str),
                    (a, s, _) => return err!("invalid map types for split: {:?}, {:?}", a, s),
                };
                let rt = self.runtime_val();
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val((*arr, *arr_ty))?;
                let patv = self.const_re(re.clone());
                let sepsv = self.get_val((*seps, *seps_ty))?;
                let resv = self.call_intrinsic(func, &mut [rt, tsv, arrv, patv, sepsv])?;
                self.bind_val(res.reflect(), resv)
            }
            MatchArrStr(res, s, pat, arr, subsep) => {
                let rt = self.runtime_val();
                let sv = self.get_val(s.reflect())?;
                let patv = self.get_val(pat.reflect())?;
                let arrv = self.get_val(arr.reflect())?;
                let subsepv = self.get_val(subsep.reflect())?;
                let resv = self.call_intrinsic(
                    intrinsic!(match_arr_str),
                    &mut [rt, sv, patv, arrv, subsepv],
                )?;
                self.bind_val(res.reflect(), resv)
            }
            SplitStr(flds, to_split, arr, pat) => {
                let rt = self.runtime_val();
                let tsv = self.get_val(to_split.reflect())?;
                let arrv = self.get_val(arr.reflect())?;
                let patv = self.get_val(pat.reflect())?;
                let fldsv =
                    self.call_intrinsic(intrinsic!(split_str), &mut [rt, tsv, arrv, patv])?;
                self.bind_val(flds.reflect(), fldsv)
            }
            Printf {
                output,
                fmt,
                args,
                strnum,
            } => self.printf(output, fmt, &args[..], &strnum[..]),
            Sprintf {
                dst,
                fmt,
                args,
                strnum,
            } => self.sprintf(dst, fmt, &args[..], &strnum[..]),
            PrintAll { output, args } => self.print_all(output, &args[..]),
            Close(dst, file) => {
                let rt = self.runtime_val();
                let filev = self.get_val(file.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(close_file), &mut [rt, filev])?;
                self.bind_val(dst.reflect(), resv)
            }
            Fflush(dst, file) => {
                let rt = self.runtime_val();
                let filev = self.get_val(file.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(fflush), &mut [rt, filev])?;
                self.bind_val(dst.reflect(), resv)
            }
            RunCmd(dst, cmd) => {
                let rt = self.runtime_val();
                let cmdv = self.get_val(cmd.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(run_cmd), &mut [rt, cmdv])?;
                self.bind_val(dst.reflect(), resv)
            }
            RunCmd2(dst, cmd) => {
                let rt = self.runtime_val();
                let cmdv = self.get_val(cmd.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(run_cmd2), &mut [rt, cmdv])?;
                self.bind_val(dst.reflect(), resv)
            }
            Exit(code) => {
                let rt = self.runtime_val();
                let codev = self.get_val(code.reflect())?;
                self.call_void(external!(exit), &mut [rt, codev])?;
                Ok(())
            }
            SetExit(code, keep) => {
                let rt = self.runtime_val();
                let codev = self.get_val(code.reflect())?;
                let keepv = self.get_val(keep.reflect())?;
                self.call_void(external!(set_exit), &mut [rt, codev, keepv])?;
                Ok(())
            }
            Exiting(dst) => {
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(intrinsic!(exiting), &mut [rt])?;
                self.bind_val(dst.reflect(), resv)
            }
            TryScope(dst, begin) => {
                let beginv = self.get_val(begin.reflect())?;
                let resv = self.call_intrinsic(intrinsic!(try_scope), &mut [beginv])?;
                self.bind_val(dst.reflect(), resv)
            }
            ReadErr(dst, file, is_file) => {
                let rt = self.runtime_val();
                let filev = self.get_val(file.reflect())?;
                let is_filev = self.const_int(*is_file as i64);
                let resv = self.call_intrinsic(intrinsic!(read_err), &mut [rt, filev, is_filev])?;
                self.bind_val(dst.reflect(), resv)
            }
            NextLine(dst, file, is_file) => {
                let rt = self.runtime_val();
                let filev = self.get_val(file.reflect())?;
                let is_filev = self.const_int(*is_file as i64);
                let resv =
                    self.call_intrinsic(intrinsic!(next_line), &mut [rt, filev, is_filev])?;
                self.bind_val(dst.reflect(), resv)
            }
            ReadErrStdin(dst) => {
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(intrinsic!(read_err_stdin), &mut [rt])?;
                self.bind_val(dst.reflect(), resv)
            }
            NextLineStdin(dst) => {
                let rt = self.runtime_val();
                let resv = self.call_intrinsic(intrinsic!(next_line_stdin), &mut [rt])?;
                self.bind_val(dst.reflect(), resv)
            }
            NextLineStdinFused() => {
                let rt = self.runtime_val();
                self.call_void(external!(next_line_stdin_fused), &mut [rt])?;
                Ok(())
            }
            NextFile() => {
                let rt = self.runtime_val();
                self.call_void(external!(next_file), &mut [rt])?;
                Ok(())
            }
            UpdateUsedFields() => {
                let rt = self.runtime_val();
                self.call_void(external!(update_used_fields), &mut [rt])?;
                Ok(())
            }
            SetFI(key, val) => {
                // We could probably get away without an extra intrinsic here, but this way we can
                // avoid repeated refs and drops of the FI variable outside of the existing
                // framework for performing refs and drops.
                let rt = self.runtime_val();
                let keyv = self.get_val(key.reflect())?;
                let valv = self.get_val(val.reflect())?;
                self.call_void(external!(set_fi_entry), &mut [rt, keyv, valv])?;
                Ok(())
            }
            Lookup {
                map_ty,
                dst,
                map,
                key,
            } => self.lookup_map(
                (*map, *map_ty),
                (*key, map_ty.key()?),
                (*dst, map_ty.val()?),
            ),
            Contains {
                map_ty,
                dst,
                map,
                key,
            } => self.contains_map(
                (*map, *map_ty),
                (*key, map_ty.key()?),
                (*dst, compile::Ty::Int),
            ),
            Delete { map_ty, map, key } => self.delete_map((*map, *map_ty), (*key, map_ty.key()?)),
            Clear { map_ty, map } => self.clear_map((*map, *map_ty)),
            Asort {
                res,
                src_ty,
                src,
                dst_ty,
                dst,
                strnum,
                how,
            } => self.asort(
                (*src, *src_ty),
                (*dst, *dst_ty),
                how.reflect(),
                res.reflect(),
                *strnum,
            ),
            Asorti {
                res,
                src_ty,
                src,
                dst_ty,
                dst,
                how,
            } => self.asorti(
                (*src, *src_ty),
                (*dst, *dst_ty),
                how.reflect(),
                res.reflect(),
            ),
            Len { map_ty, map, dst } => self.len_map((*map, *map_ty), (*dst, compile::Ty::Int)),
            ArrayStat {
                res,
                map_ty,
                map,
                kind,
                q,
            } => self.array_stat((*map, *map_ty), kind.reflect(), q.reflect(), res.reflect()),
            ArrayCountDistinct { res, map_ty, map } => {
                self.array_count_distinct((*map, *map_ty), res.reflect())
            }
            ArrayArg {
                res,
                map_ty,
                map,
                dir,
            } => self.array_arg((*map, *map_ty), dir.reflect(), res.reflect()),
            ArrayTop {
                res,
                map_ty,
                map,
                k,
            } => self.array_top((*map, *map_ty), k.reflect(), res.reflect()),
            Store {
                map_ty,
                map,
                key,
                val,
            } => self.store_map(
                (*map, *map_ty),
                (*key, map_ty.key()?),
                (*val, map_ty.val()?),
            ),
            IncInt {
                map_ty,
                map,
                key,
                dst,
                by,
            } => self.inc_map(
                (*map, *map_ty),
                (*key, map_ty.key()?),
                by.reflect(),
                (*dst, map_ty.val()?),
            ),
            IncFloat {
                map_ty,
                map,
                key,
                dst,
                by,
            } => self.inc_map(
                (*map, *map_ty),
                (*key, map_ty.key()?),
                by.reflect(),
                (*dst, map_ty.val()?),
            ),
            LoadVarStr(dst, var) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let res = self.call_intrinsic(intrinsic!(load_var_str), &mut [rt, varv])?;
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarStr(var, src) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let srcv = self.get_val(src.reflect())?;
                self.call_void(external!(store_var_str), &mut [rt, varv, srcv])?;
                Ok(())
            }
            LoadVarInt(dst, var) if inline_int_var_offset(*var).is_some() => {
                let res = self.load_runtime_int(inline_int_var_offset(*var).unwrap());
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarInt(var, src) if inline_int_var_offset(*var).is_some() => {
                let srcv = self.get_val(src.reflect())?;
                self.store_runtime_int(inline_int_var_offset(*var).unwrap(), srcv);
                Ok(())
            }
            LoadVarInt(dst, var) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let res = self.call_intrinsic(intrinsic!(load_var_int), &mut [rt, varv])?;
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarInt(var, src) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let srcv = self.get_val(src.reflect())?;
                self.call_void(external!(store_var_int), &mut [rt, varv, srcv])?;
                Ok(())
            }
            LoadVarIntMap(dst, var) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let res = self.call_intrinsic(intrinsic!(load_var_intmap), &mut [rt, varv])?;
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarIntMap(var, src) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let srcv = self.get_val(src.reflect())?;
                self.call_void(external!(store_var_intmap), &mut [rt, varv, srcv])
            }
            LoadVarStrMap(dst, var) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let res = self.call_intrinsic(intrinsic!(load_var_strmap), &mut [rt, varv])?;
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarStrMap(var, src) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let srcv = self.get_val(src.reflect())?;
                self.call_void(external!(store_var_strmap), &mut [rt, varv, srcv])?;
                Ok(())
            }
            LoadVarStrStrMap(dst, var) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let res = self.call_intrinsic(intrinsic!(load_var_strstrmap), &mut [rt, varv])?;
                let dref = dst.reflect();
                self.bind_val(dref, res)
            }
            StoreVarStrStrMap(var, src) => {
                let rt = self.runtime_val();
                let varv = self.const_int(*var as i64);
                let srcv = self.get_val(src.reflect())?;
                self.call_void(external!(store_var_strstrmap), &mut [rt, varv, srcv])?;
                Ok(())
            }
            LoadSlot { ty, dst, slot } => self.load_slot((*dst, *ty), *slot),
            StoreSlot { ty, src, slot } => self.store_slot((*src, *ty), *slot),
            Mov(ty, dst, src) => self.mov(*ty, *dst, *src),
            IterBegin { map_ty, map, dst } => {
                self.iter_begin((*dst, map_ty.key_iter()?), (*map, *map_ty))
            }
            IterHasNext { iter_ty, dst, iter } => {
                self.iter_hasnext((*dst, compile::Ty::Int), (*iter, *iter_ty))
            }
            IterGetNext { iter_ty, dst, iter } => {
                self.iter_getnext((*dst, iter_ty.iter()?), (*iter, *iter_ty))
            }
            Push(_, _) | Pop(_, _) => err!("unexpected explicit push/pop in llvm"),
            // Locals are allocated on function entry; this is a new empty array in the middle of
            // a function (the fallback of `try E else F`).
            AllocMap(ty, reg) => {
                use compile::Ty::*;
                let alloc = match ty {
                    MapIntInt => intrinsic!(alloc_intint),
                    MapIntFloat => intrinsic!(alloc_intfloat),
                    MapIntStr => intrinsic!(alloc_intstr),
                    MapStrInt => intrinsic!(alloc_strint),
                    MapStrFloat => intrinsic!(alloc_strfloat),
                    MapStrStr => intrinsic!(alloc_strstr),
                    _ => return err!("unexpected AllocMap of non-map type {:?}", ty),
                };
                let map = self.call_intrinsic(alloc, &mut [])?;
                self.bind_val((*reg, *ty), map)
            }
            Ret | Jmp(_) | JmpIf(_, _) | Call(_) => {
                err!("unexpected bytecode-level control flow")
            }
        }
    }
}

fn map_key_valid(map: compile::Ty, key: compile::Ty) -> Result<()> {
    if map.key()? != key {
        return err!("map key type does not match: {:?} vs {:?}", map, key);
    }
    Ok(())
}

fn map_valid(map: compile::Ty, key: compile::Ty, val: compile::Ty) -> Result<()> {
    map_key_valid(map, key)?;
    if map.val()? != val {
        return err!("map value type does not match: {:?} vs {:?}", map, val);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trivial_drop_str_converts_boxed_literal() {
        // Build an unaligned slice longer than the inline limit so `Str::from` yields `Boxed`.
        let backing = vec![b'x'; 64];
        let start = if backing.as_ptr() as usize & 0x7 == 0 {
            1
        } else {
            0
        };
        let bs = &backing[start..start + 40];
        let s: UniqueStr = runtime::Str::from(bs).into();
        assert!(!s.clone_str().drop_is_trivial());

        let mut handles = Handles::default();
        let lit = handles.trivial_drop_str(&s);
        assert!(lit.drop_is_trivial());
        assert_eq!(lit.with_bytes(|b| b.to_vec()), bs.to_vec());
        // Dropping copies of the constant's bits repeatedly must be safe.
        let bits = lit.into_bits();
        for _ in 0..3 {
            drop(unsafe { std::mem::transmute::<u128, runtime::Str<'static>>(bits) });
        }

        let short: UniqueStr = runtime::Str::from(&b"short"[..]).into();
        assert!(handles.trivial_drop_str(&short).drop_is_trivial());
    }
}
