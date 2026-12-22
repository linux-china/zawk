//! Uninitialized numeric variables.
//!
//! In awk an uninitialized value is both 0 and "". zawk types variables statically, so a variable
//! that is only ever assigned numbers is an Int or a Float, and before its first assignment it
//! reads as 0 everywhere: `print "[" cnt "]"; cnt++` printed `[0]` and `cnt == ""` was false.
//!
//! This module finds the global variables and arrays for which the difference is visible: ones
//! that are only assigned numbers, and that are read where a string is expected (see
//! [`string_operands`]). For such a variable `x`, the cfg module keeps a hidden flag `%def:x`
//! that is set by every assignment to `x`, and those reads produce "" while it is unset. Reading
//! an element of such an array produces "" when the element does not exist.
//!
//! A variable assigned an element of such an array (`b = a[k]`) is uninitialized when the element
//! did not exist. A user-defined function whose result is read as a string, and that may return
//! without a value, gets a flag `%ret:f` that tells whether its last call returned one.
//!
//! The value such a function returns is read as a string too: a global variable it returns
//! (`function get() { return cache }`) is tracked as if it were copied, and the function gets the
//! flag `%ret:f`, which `return` sets from the flag of the variable, from whether the returned
//! element of an array exists, or from the flag of the function whose result it returns.
//!
//! Variables that may be assigned in other ways (getline, sub/gsub, for-in, -v) are left alone,
//! as are function parameters.
use crate::arena::Arena;
use crate::ast::{Binop, Expr, FunDec, Stmt};
use crate::builtins::{Function, Variable};
use crate::common::{Either, Stage};
use crate::compile::Ty;
use hashbrown::{HashMap, HashSet};
use std::hash::Hash;

#[derive(Debug)]
pub(crate) struct Uninit<I> {
    /// Tracked global variables, mapped to the name of their "assigned" flag: numeric variables
    /// whose uninitialized value may be read as a string, and variables passed to `typeof`.
    pub vars: HashMap<I, I>,
    /// Tracked global arrays: their missing elements read as "" where a string is expected.
    /// Each is mapped to the name of a hidden array of the elements created by a read and not
    /// assigned since, which keep reading as "".
    pub maps: HashMap<I, I>,
    /// Tracked user-defined functions, mapped to the name of their "returned a value" flag.
    pub funcs: HashMap<I, I>,
    /// Variables read as a value somewhere (other than by `typeof`, `isarray` or as an argument
    /// of a user-defined function), keyed by the function they are a parameter of (`None` for
    /// globals). gawk's `typeof` reports a variable that was never read as "untyped" rather
    /// than "unassigned"; zawk approximates "before the call" with "anywhere in the program".
    pub scalar_refs: HashSet<(Option<I>, I)>,
    /// Global variables that may hold an array, and user-defined functions that may return one.
    pub arrays: HashSet<I>,
}

impl<I> Default for Uninit<I> {
    fn default() -> Self {
        Uninit {
            vars: Default::default(),
            maps: Default::default(),
            funcs: Default::default(),
            scalar_refs: Default::default(),
            arrays: Default::default(),
        }
    }
}

/// The operands of `e` that are read as strings: both operands of a concatenation, the operand
/// compared with a string (a string literal or a concatenation), and the left side of `~`. The
/// arguments of print, of length() and of other builtins taking strings (see
/// [`builtin_str_arg`]), the `%s` arguments of printf and sprintf, and array elements used as
/// subscripts are also read as strings. So are the branches of a conditional `c ? t : f` read as
/// a string (except as a subscript).
pub(crate) fn string_operands<'a, 'b, I>(
    e: &'a Expr<'a, 'b, I>,
) -> (Option<&'a Expr<'a, 'b, I>>, Option<&'a Expr<'a, 'b, I>>) {
    use Binop::*;
    fn is_str<I>(e: &Expr<I>) -> bool {
        matches!(e, Expr::StrLit(_) | Expr::Binop(Binop::Concat, _, _))
    }
    match e {
        Expr::Binop(Concat, l, r) => (Some(l), Some(r)),
        Expr::Binop(IsMatch, l, _) => (Some(l), None),
        Expr::Binop(LT | GT | LTE | GTE | EQ, l, r) => (
            if is_str(r) { Some(l) } else { None },
            if is_str(l) { Some(r) } else { None },
        ),
        _ => (None, None),
    }
}

/// Whether `e` may have a string value, judging by its form alone: literal numbers, arithmetic
/// and comparisons cannot.
pub(crate) fn may_be_str<I: std::fmt::Display>(e: &Expr<I>) -> bool {
    use Expr::*;
    match e {
        ILit(_) | FLit(_) | PatLit(_) | Cond(_) | Inc { .. } | AssignOp(..) => false,
        And(..) | Or(..) | Getline { .. } | ReadStdin => false,
        Unop(op, _) => matches!(op, crate::ast::Unop::Column),
        Binop(op, _, _) => matches!(op, crate::ast::Binop::Concat),
        Var(i) => !crate::ast::is_uninit_var(&i.to_string()),
        _ => true,
    }
}

/// For a comparison that is not already a string comparison (see [`string_operands`]), the
/// operands that are compared with a value that may be a string: an uninitialized one compares as
/// "" with a string and as 0 with a number, so its "assigned" flag decides at runtime.
pub(crate) fn uninit_cmp_operands<'a, 'b, I: std::fmt::Display>(
    e: &'a Expr<'a, 'b, I>,
) -> (Option<&'a Expr<'a, 'b, I>>, Option<&'a Expr<'a, 'b, I>>) {
    use Binop::*;
    match e {
        Expr::Binop(LT | GT | LTE | GTE | EQ, l, r) if matches!(string_operands(e), (None, None)) => (
            if may_be_str(r) { Some(l) } else { None },
            if may_be_str(l) { Some(r) } else { None },
        ),
        _ => (None, None),
    }
}

/// The arguments (after the format) of a printf or sprintf call with the format `fmt` that are
/// printed with `%s`: those read as strings. `None` when the format is not a literal, or uses
/// positional arguments (`%1$s`).
pub(crate) fn printf_str_args<I>(fmt: &Expr<I>, nargs: usize) -> Option<Vec<bool>> {
    match fmt {
        Expr::StrLit(s) => printf_str_specs(s, nargs),
        _ => None,
    }
}

/// `printf_str_args` for the text `fmt` of a format.
pub(crate) fn printf_str_specs(fmt: &[u8], nargs: usize) -> Option<Vec<bool>> {
    let mut res = vec![false; nargs];
    let mut arg = 0;
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if fmt.get(i) == Some(&b'%') {
            i += 1;
            continue;
        }
        // Flags, width and precision; `*` takes an argument.
        while let Some(&c) = fmt.get(i) {
            match c {
                b'$' => return None,
                b'*' => arg += 1,
                b'-' | b'+' | b' ' | b'#' | b'.' | b'0'..=b'9' => {}
                _ => break,
            }
            i += 1;
        }
        if fmt.get(i) == Some(&b's') && arg < nargs {
            res[arg] = true;
        }
        arg += 1;
        i += 1;
    }
    Some(res)
}

/// Whether argument `i` of a call to the builtin `f` with `args` is read as a string (other
/// than by `length`, `typeof` and as an array subscript, which are handled on their own).
pub(crate) fn builtin_str_arg<I>(f: Function, args: &[&Expr<I>], i: usize) -> bool {
    use Function::*;
    if matches!(
        f,
        Length | TypeOfVariable | TypeOfUntyped | IsArray | Contains | Delete | IncMap | Clear
    ) {
        return false;
    }
    f.str_param(i, args.len())
}

/// Builtins whose result is a number.
fn numeric_builtin(f: Function) -> bool {
    use Function::*;
    matches!(
        f,
        Length
            | Strlen
            | SubstrIndex
            | ToInt
            | ToFloat
            | FloatFunc(_)
            | IntFunc(_)
            | Rand
            | Srand
            | System
            | Close
            | Fflush
            | Match
            | Split
            | PatSplit
            | Sub
            | GSub
            | Contains
    )
}

/// The values `e` may have: the branches of a conditional `c ? t : f`, recursively, or `e`
/// itself. `x = c ? t : f` and `return c ? t : f` are converted as `c ? (x = t) : (x = f)` and
/// `if (c) return t; else return f` when they record a flag, and `c ? t : f` read as a string
/// converts each branch to a string (see `cfg`).
fn ite_leaves<'a, 'b, I>(e: &'a Expr<'a, 'b, I>, out: &mut Vec<&'a Expr<'a, 'b, I>>) {
    match e {
        Expr::ITE(_, t, f) => {
            ite_leaves(t, out);
            ite_leaves(f, out);
        }
        _ => out.push(e),
    }
}

#[derive(Clone)]
enum Target<I> {
    Var(I),
    Map(I),
}

struct Analysis<'a, 'b, I> {
    udfs: HashSet<I>,
    assigned_vars: HashSet<I>,
    bad_vars: HashSet<I>,
    // Global variables assigned in ways that do not set their "assigned" flag (getline, sub/gsub,
    // for-in): they cannot be tracked. A variable that is only assigned non-numeric values by
    // ordinary assignments can: each assignment sets the flag (see `cfg::mark_assigned`).
    untracked_vars: HashSet<I>,
    // Global variables assigned values that may be arrays (the result of a call): not tracked.
    nonscalar_vars: HashSet<I>,
    str_vars: HashSet<I>,
    assigned_maps: HashSet<I>,
    bad_maps: HashSet<I>,
    str_maps: HashSet<I>,
    // Global variables used as arrays (`x[k]`, `k in x`, `for (k in x)`, `delete x`): a value
    // copied into one (`x = y`) is an array, which has no "uninitialized" string value.
    array_vars: HashSet<I>,
    // Assignments of possibly non-numeric values, with the parameters in scope.
    assigns: Vec<(Target<I>, &'a Expr<'a, 'b, I>, &'a [I])>,
    // User-defined functions whose result is read as a string, functions with a `return` without
    // a value, and the values returned by each function (with its parameters).
    str_funcs: HashSet<I>,
    bare_return_funcs: HashSet<I>,
    returns: Vec<(I, &'a Expr<'a, 'b, I>, &'a [I])>,
    // Functions that may return a value that is not a number.
    bad_funcs: HashSet<I>,
    // The function being analyzed (`None` for the main program), and the variables read so far.
    cur_fn: Option<I>,
    scalar_refs: HashSet<(Option<I>, I)>,
    // Global variables passed to `typeof`: they get an "assigned" flag, so that `typeof` tells
    // at runtime whether they have been assigned yet.
    typeof_vars: HashSet<I>,
}

impl<'a, 'b, I> Analysis<'a, 'b, I>
where
    I: Hash + Eq + Clone + std::fmt::Display,
    Variable: TryFrom<I>,
    Function: TryFrom<I>,
{
    /// A global (not a parameter, special or hidden) variable named `i`.
    fn global(&self, i: &I, params: &[I]) -> bool {
        !params.contains(i)
            && Variable::try_from(i.clone()).is_err()
            && !i.to_string().starts_with(['%', '-'])
    }

    /// The type of the special variable named `i` (`NR`, `FILENAME`, `ENVIRON`...), if it is one
    /// and not shadowed by a parameter.
    fn special(&self, i: &I, params: &[I]) -> Option<Ty> {
        if params.contains(i) {
            return None;
        }
        Variable::try_from(i.clone()).ok().map(Ty::from)
    }

    fn global_var(&self, e: &Expr<'a, 'b, I>, params: &[I]) -> Option<I> {
        match e {
            Expr::Var(i) if self.global(i, params) => Some(i.clone()),
            _ => None,
        }
    }

    fn global_map(&self, e: &Expr<'a, 'b, I>, params: &[I]) -> Option<I> {
        match e {
            Expr::Index(arr, _) => self.global_var(arr, params),
            _ => None,
        }
    }

    fn builtin(&self, f: &Either<I, Function>) -> Option<Function> {
        match f {
            Either::Right(bi) => Some(*bi),
            Either::Left(name) if !self.udfs.contains(name) => {
                Function::try_from(name.clone()).ok()
            }
            Either::Left(_) => None,
        }
    }

    /// Whether `e` is a number, given that the variables in `bad_vars` may not be. A special
    /// variable is one when its type is (`NR`, `NF`, `RSTART`...): it reads as a number whatever
    /// is assigned to it.
    fn is_num(&self, e: &Expr<'a, 'b, I>, params: &[I]) -> bool {
        use Expr::*;
        match e {
            ILit(_) | FLit(_) | PatLit(_) | Cond(_) | Inc { .. } | AssignOp(..) => true,
            And(..) | Or(..) | Getline { .. } | ReadStdin => true,
            Unop(op, _) => !matches!(op, crate::ast::Unop::Column),
            Binop(op, _, _) => !matches!(op, crate::ast::Binop::Concat),
            Assign(_, e) => self.is_num(e, params),
            ITE(_, t, f) => self.is_num(t, params) && self.is_num(f, params),
            Nullish(l, r) | Try(l, r) => self.is_num(l, params) && self.is_num(r, params),
            // The value of `local x`.
            Var(i) if crate::ast::is_uninit_var(&i.to_string()) => true,
            Var(i) => match self.special(i, params) {
                Some(ty) => matches!(ty, Ty::Int | Ty::Float),
                None => self.global(i, params) && !self.bad_vars.contains(i),
            },
            // An element of an array only assigned numbers.
            Index(..) => self
                .global_map(e, params)
                .is_some_and(|m| !self.bad_maps.contains(&m)),
            Call(Either::Left(f), _) if self.udfs.contains(f) => !self.bad_funcs.contains(f),
            Call(f, _) => self.builtin(f).is_some_and(numeric_builtin),
            StrLit(_) => false,
        }
    }

    /// `e` is read as a string, as is each branch when it is a conditional.
    fn string_read(&mut self, e: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        if let Expr::ITE(_, t, f) = e {
            self.string_read(t, params);
            self.string_read(f, params);
        } else if let Some(v) = self.global_var(e, params) {
            self.str_vars.insert(v);
        } else if let Some(m) = self.global_map(e, params) {
            self.str_maps.insert(m);
        } else if let Expr::Call(Either::Left(f), _) = e
            && self.udfs.contains(f) {
                self.str_funcs.insert(f.clone());
            }
    }

    /// `e` is assigned in a way that is not tracked.
    fn untracked_assign(&mut self, e: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        if let Some(v) = self.global_var(e, params) {
            self.assigned_vars.insert(v.clone());
            self.bad_vars.insert(v.clone());
            self.untracked_vars.insert(v);
        } else if let Some(m) = self.global_map(e, params) {
            self.bad_maps.insert(m);
        }
    }

    fn assign(
        &mut self,
        lhs: &'a Expr<'a, 'b, I>,
        rhs: Option<&'a Expr<'a, 'b, I>>,
        params: &'a [I],
    ) {
        let target = if let Some(v) = self.global_var(lhs, params) {
            self.assigned_vars.insert(v.clone());
            Target::Var(v)
        } else if let Some(m) = self.global_map(lhs, params) {
            self.assigned_maps.insert(m.clone());
            Target::Map(m)
        } else {
            return;
        };
        // `x = c ? t : f` assigns `t` or `f`: record each branch as an assignment of its own.
        if let Some(rhs) = rhs {
            let mut rhss = Vec::new();
            ite_leaves(rhs, &mut rhss);
            for rhs in rhss {
                self.assigns.push((target.clone(), rhs, params));
            }
        }
    }

    fn array_use(&mut self, arr: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        if let Some(v) = self.global_var(arr, params) {
            self.array_vars.insert(v);
        }
    }

    fn scalar_ref(&mut self, i: &I, params: &[I]) {
        let func = if params.contains(i) {
            self.cur_fn.clone()
        } else {
            None
        };
        self.scalar_refs.insert((func, i.clone()));
    }

    fn expr(&mut self, e: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        use Expr::*;
        let (l, r) = string_operands(e);
        for operand in [l, r].into_iter().flatten() {
            self.string_read(operand, params);
        }
        // Array elements and conditionals compared with a possible string are left alone: their
        // reads are not guarded (see `cfg::uninit_cmp`).
        let (l, r) = uninit_cmp_operands(e);
        for operand in [l, r].into_iter().flatten() {
            if !matches!(operand, Index(..) | ITE(..)) {
                self.string_read(operand, params);
            }
        }
        match e {
            ILit(_) | FLit(_) | StrLit(_) | PatLit(_) | Cond(_) | ReadStdin => {}
            Var(i) => self.scalar_ref(i, params),
            Unop(_, e) => self.expr(e, params),
            Index(arr, ix) => {
                self.array_use(arr, params);
                self.subscript(ix, params);
                self.expr(arr, params);
                self.expr(ix, params);
            }
            Binop(_, l, r) | And(l, r) | Or(l, r) | Nullish(l, r) | Try(l, r) => {
                self.expr(l, params);
                self.expr(r, params);
            }
            ITE(c, t, f) => {
                self.expr(c, params);
                self.expr(t, params);
                self.expr(f, params);
            }
            Assign(lhs, rhs) => {
                self.assign(lhs, Some(rhs), params);
                self.lvalue(lhs, params);
                self.expr(rhs, params);
            }
            AssignOp(lhs, _, rhs) => {
                self.assign(lhs, None, params);
                self.lvalue(lhs, params);
                self.expr(rhs, params);
            }
            Inc { x, .. } => {
                self.assign(x, None, params);
                self.lvalue(x, params);
            }
            Getline { into, from, .. } => {
                if let Some(into) = into {
                    self.untracked_assign(into, params);
                    self.lvalue(into, params);
                }
                if let Some(from) = from {
                    self.expr(from, params);
                }
            }
            Call(f, args) => {
                let bi = self.builtin(f);
                if let (Some(Function::Length), [arg]) = (bi, args) {
                    self.string_read(arg, params);
                }
                match bi {
                    Some(bi) => {
                        for (i, a) in args.iter().enumerate() {
                            if builtin_str_arg(bi, args, i) {
                                self.string_read(a, params);
                            }
                        }
                    }
                    None if matches!(f, Either::Left(name) if name.to_string() == "sprintf") => {
                        if let [fmt, rest @ ..] = &args[..] {
                            self.printf_args(fmt, rest, params);
                        }
                    }
                    None => {}
                }
                if let (Some(Function::Contains | Function::Delete), [_, ix]) = (bi, args) {
                    self.subscript(ix, params);
                }
                match (bi, args) {
                    (Some(Function::Contains), [arr, _]) => self.array_use(arr, params),
                    (Some(Function::Delete | Function::Clear), [arr, ..]) => {
                        self.array_use(arr, params)
                    }
                    _ => {}
                }
                if let (Some(Function::Sub | Function::GSub), [_, _, target, ..]) = (bi, args) {
                    self.untracked_assign(target, params);
                }
                // An array passed to a function may be assigned there.
                let keeps_arrays = matches!(
                    bi,
                    Some(
                        Function::Length | Function::Contains | Function::Delete | Function::Clear
                    )
                );
                // typeof, isarray and user-defined functions do not read a variable passed to them
                // (in gawk it stays "untyped").
                let inspects =
                    match f {
                        Either::Left(name) => self.udfs.contains(name),
                        Either::Right(_) => false,
                    } || matches!(bi, Some(Function::TypeOfVariable | Function::IsArray));
                if let (Some(Function::TypeOfVariable), [a]) = (bi, args)
                    && let Some(v) = self.global_var(a, params) {
                        self.typeof_vars.insert(v);
                    }
                for a in args.iter() {
                    if !keeps_arrays
                        && let Some(m) = self.global_var(a, params) {
                            self.bad_maps.insert(m);
                        }
                    match a {
                        Var(_) if inspects => {}
                        Index(Var(_), ix) if inspects => self.expr(ix, params),
                        _ => self.expr(a, params),
                    }
                }
            }
        }
    }

    /// An array subscript: an element of a tracked array used there is read as a string
    /// (`b[a[k]]`). Variables are not, so that integer keys (`a[i]`) stay integers.
    fn subscript(&mut self, ix: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        if self.global_map(ix, params).is_some() {
            self.string_read(ix, params);
        }
    }

    /// The `%s` arguments of printf and sprintf with a literal format are read as strings.
    fn printf_args(
        &mut self,
        fmt: &'a Expr<'a, 'b, I>,
        args: &'a [&'a Expr<'a, 'b, I>],
        params: &'a [I],
    ) {
        if let Some(strs) = printf_str_args(fmt, args.len()) {
            for (a, is_str) in args.iter().zip(strs) {
                if is_str {
                    self.string_read(a, params);
                }
            }
        }
    }

    /// The subexpressions of an assigned expression.
    fn lvalue(&mut self, e: &'a Expr<'a, 'b, I>, params: &'a [I]) {
        match e {
            Expr::Index(arr, ix) => {
                self.array_use(arr, params);
                self.subscript(ix, params);
                self.expr(arr, params);
                self.expr(ix, params);
            }
            Expr::Unop(_, e) => self.expr(e, params),
            _ => {}
        }
    }

    fn stmt(&mut self, s: &'a Stmt<'a, 'b, I>, params: &'a [I]) {
        use Stmt::*;
        match s {
            StartCond(_) | EndCond(_) | LastCond(_) | Break | Continue | Next | NextFile => {}
            Expr(e) => self.expr(e, params),
            Block(stmts) => {
                for s in stmts.iter() {
                    self.stmt(s, params);
                }
            }
            Print(args, out) => {
                for a in args.iter() {
                    self.string_read(a, params);
                    self.expr(a, params);
                }
                if let Some((out, _)) = out {
                    self.expr(out, params);
                }
            }
            Printf(fmt, args, out) => {
                self.printf_args(fmt, args, params);
                self.expr(fmt, params);
                for a in args.iter() {
                    self.expr(a, params);
                }
                if let Some((out, _)) = out {
                    self.expr(out, params);
                }
            }
            If(c, t, f) => {
                self.expr(c, params);
                self.stmt(t, params);
                if let Some(f) = f {
                    self.stmt(f, params);
                }
            }
            For(init, cond, update, body) => {
                for s in init.iter().chain(update.iter()) {
                    self.stmt(s, params);
                }
                if let Some(c) = cond {
                    self.expr(c, params);
                }
                self.stmt(body, params);
            }
            DoWhile(c, body) | While(_, c, body) => {
                self.expr(c, params);
                self.stmt(body, params);
            }
            ForEach(v, arr, body) => {
                if self.global(v, params) {
                    self.assigned_vars.insert(v.clone());
                    self.bad_vars.insert(v.clone());
                    self.untracked_vars.insert(v.clone());
                }
                self.array_use(arr, params);
                self.expr(arr, params);
                self.stmt(body, params);
            }
            ForRange(v, start, end, _, body) => {
                // The loop variable is only assigned integers.
                if self.global(v, params) {
                    self.assigned_vars.insert(v.clone());
                }
                self.expr(start, params);
                self.expr(end, params);
                self.stmt(body, params);
            }
            Abort(e) => self.expr(e, params),
            Return(e) => {
                let cur_fn = self.cur_fn.clone();
                match (e, cur_fn) {
                    // `return c ? t : f` returns `t` or `f`: record each branch on its own.
                    (Some(e), Some(f)) => {
                        let mut vals = Vec::new();
                        ite_leaves(e, &mut vals);
                        for e in vals {
                            self.returns.push((f.clone(), e, params));
                        }
                    }
                    (None, Some(f)) => {
                        self.bare_return_funcs.insert(f);
                    }
                    _ => {}
                }
                if let Some(e) = e {
                    self.expr(e, params);
                }
            }
            EndBlock(s) => self.stmt(s, params),
            Switch(e, cases) => {
                self.expr(e, params);
                // A variable is compared with string and regex case labels as a string.
                let str_case = cases.iter().any(|(l, _)| {
                    matches!(
                        l,
                        Some(crate::ast::Expr::StrLit(_) | crate::ast::Expr::PatLit(_))
                    )
                });
                if str_case && matches!(e, crate::ast::Expr::Var(_)) {
                    self.string_read(e, params);
                }
                for (_, body) in cases.iter() {
                    self.stmt(body, params);
                }
            }
        }
    }

    /// Whether `e` is a scalar (not an array): a number, a string literal, a concatenation, a
    /// field, an array element, a special variable that is not an array (`NR`, `FILENAME`; not
    /// `ENVIRON`) or a global variable that is not an array. A function may return an array
    /// (`r = json_flatten(s)`), and a variable that may hold one is not tracked.
    fn is_scalar(&self, e: &Expr<'a, 'b, I>, params: &[I]) -> bool {
        use Expr::*;
        match e {
            StrLit(_) | Index(..) => true,
            Unop(crate::ast::Unop::Column, _) | Binop(crate::ast::Binop::Concat, _, _) => true,
            Assign(_, e) => self.is_scalar(e, params),
            ITE(_, t, f) => self.is_scalar(t, params) && self.is_scalar(f, params),
            Var(i) => match self.special(i, params) {
                Some(ty) => !ty.is_array(),
                None if self.global(i, params) => {
                    !self.array_vars.contains(i) && !self.nonscalar_vars.contains(i)
                }
                None => self.is_num(e, params),
            },
            _ => self.is_num(e, params),
        }
    }

    /// Whether the global variable `v` (assigned, or copied into one read as a string) gets an
    /// "assigned" flag. A variable also assigned (scalar) strings is tracked too: the flag is set
    /// by every assignment, so its reads before the first one are "" whatever later values are.
    fn tracked_var(&self, v: &I) -> bool {
        ((self.str_vars.contains(v)
            && !self.untracked_vars.contains(v)
            && !self.nonscalar_vars.contains(v))
            || self.typeof_vars.contains(v))
            && !self.array_vars.contains(v)
    }

    /// Disqualify the variables and arrays assigned values that may not be numbers, until no
    /// more change (a variable assigned another variable depends on it).
    fn solve(&mut self) {
        loop {
            let mut changed = false;
            for (target, rhs, params) in self.assigns.iter() {
                if self.is_num(rhs, params) {
                    continue;
                }
                changed |= match target {
                    Target::Var(v) => {
                        let nonscalar = !self.is_scalar(rhs, params)
                            && self.nonscalar_vars.insert(v.clone());
                        self.bad_vars.insert(v.clone()) | nonscalar
                    }
                    Target::Map(m) => self.bad_maps.insert(m.clone()),
                };
            }
            for (f, e, params) in self.returns.iter() {
                if !self.is_num(e, params) {
                    changed |= self.bad_funcs.insert(f.clone());
                }
            }
            if !changed {
                break;
            }
        }
    }
}

pub(crate) fn analyze<'s, 'a, 'b, I>(
    arena: &'a Arena,
    decs: &'s [FunDec<'s, 'b, I>],
    main: &Stage<&'s Stmt<'s, 'b, I>>,
) -> Uninit<I>
where
    I: Hash + Eq + Clone + std::fmt::Display + From<&'a str>,
    Variable: TryFrom<I>,
    Function: TryFrom<I>,
{
    let mut a = Analysis {
        udfs: decs.iter().map(|d| d.name.clone()).collect(),
        assigned_vars: Default::default(),
        bad_vars: Default::default(),
        untracked_vars: Default::default(),
        nonscalar_vars: Default::default(),
        str_vars: Default::default(),
        assigned_maps: Default::default(),
        bad_maps: Default::default(),
        str_maps: Default::default(),
        array_vars: Default::default(),
        assigns: Default::default(),
        str_funcs: Default::default(),
        bare_return_funcs: Default::default(),
        returns: Default::default(),
        bad_funcs: Default::default(),
        cur_fn: None,
        scalar_refs: Default::default(),
        typeof_vars: Default::default(),
    };
    for dec in decs.iter() {
        a.cur_fn = Some(dec.name.clone());
        a.stmt(dec.body, &dec.args[..]);
    }
    a.cur_fn = None;
    for s in main.iter() {
        a.stmt(s, &[]);
    }
    a.solve();
    // Values read as strings because another one is, until no more change:
    // - a variable copied into one read as a string (`c = b`). A copied variable that is never
    //   assigned is tracked as well (its flag stays unset), so that a copy whose static type is a
    //   number (`c = 0 ? 3 : b`) is uninitialized too;
    // - the result of a function assigned to a tracked variable (`c = get()`);
    // - the value returned by a function whose result is read as a string: a global variable
    //   (tracked as a copied one), an element of a global array or the result of another function
    //   (`function get() { return cache }`).
    let mut copied: HashSet<I> = HashSet::new();
    loop {
        let mut changed = false;
        for (target, rhs, params) in a.assigns.iter() {
            let Target::Var(v) = target else { continue };
            if let Some(y) = a.global_var(rhs, params)
                && a.str_vars.contains(v)
            {
                changed |= a.str_vars.insert(y.clone());
                copied.insert(y);
            }
            // An assignment target is in `assigned_vars`: `tracked_var` is whether it is in `vars`.
            if let Expr::Call(Either::Left(f), _) = rhs
                && a.udfs.contains(f)
                && a.tracked_var(v)
            {
                changed |= a.str_funcs.insert(f.clone());
            }
        }
        for (f, e, params) in a.returns.iter() {
            if !a.str_funcs.contains(f) {
                continue;
            }
            if let Some(y) = a.global_var(e, params) {
                changed |= a.str_vars.insert(y.clone());
                copied.insert(y);
            } else if let Some(m) = a.global_map(e, params) {
                changed |= a.str_maps.insert(m);
            } else if let Expr::Call(Either::Left(g), _) = e
                && a.udfs.contains(g)
            {
                changed |= a.str_funcs.insert(g.clone());
            }
        }
        if !changed {
            break;
        }
    }
    let vars: HashMap<I, I> = a
        .assigned_vars
        .iter()
        .chain(copied.iter().filter(|y| !a.assigned_vars.contains(*y)))
        .filter(|v| a.tracked_var(v))
        .map(|v| {
            let flag: &'a str = arena.alloc_str(&format!("%def:{}", v));
            (v.clone(), I::from(flag))
        })
        .collect();
    // A tracked variable assigned an array element reads the element as a string.
    for (target, rhs, _) in a.assigns.iter() {
        if let (Target::Var(v), Expr::Index(Expr::Var(m), _)) = (target, rhs)
            && vars.contains_key(v)
        {
            a.str_maps.insert(m.clone());
        }
    }
    let maps: HashMap<I, I> = a
        .assigned_maps
        .iter()
        .filter(|m| a.str_maps.contains(*m) && !a.bad_maps.contains(*m))
        .map(|m| {
            let undef: &'a str = arena.alloc_str(&format!("%undef:{}", m));
            (m.clone(), I::from(undef))
        })
        .collect();
    // Functions that always end with `return <value>` need no flag.
    fn ends_with_return<'a, 'b, I>(s: &Stmt<'a, 'b, I>) -> bool {
        match s {
            Stmt::Return(Some(_)) => true,
            Stmt::Block(stmts) => stmts.last().is_some_and(|s| ends_with_return(s)),
            Stmt::If(_, t, Some(f)) => ends_with_return(t) && ends_with_return(f),
            _ => false,
        }
    }
    // A function whose result is read as a string gets a flag when it may return without a value
    // (with a bare `return`, or at the end of its body), or return an uninitialized one: a
    // tracked variable, a missing element of a tracked array, or the result of a function with a
    // flag (whose flag `return` copies, see `cfg`).
    let mut flagged: HashSet<I> = decs
        .iter()
        .filter(|d| {
            a.str_funcs.contains(&d.name)
                && (a.bare_return_funcs.contains(&d.name) || !ends_with_return(d.body))
        })
        .map(|d| d.name.clone())
        .collect();
    loop {
        let mut changed = false;
        for (f, e, params) in a.returns.iter() {
            if !a.str_funcs.contains(f) || flagged.contains(f) {
                continue;
            }
            let uninit = if let Some(y) = a.global_var(e, params) {
                vars.contains_key(&y)
            } else if let Some(m) = a.global_map(e, params) {
                maps.contains_key(&m)
            } else {
                matches!(e, Expr::Call(Either::Left(g), _) if flagged.contains(g))
            };
            if uninit {
                changed |= flagged.insert(f.clone());
            }
        }
        if !changed {
            break;
        }
    }
    let funcs = decs
        .iter()
        .filter(|d| flagged.contains(&d.name))
        .map(|d| {
            let flag: &'a str = arena.alloc_str(&format!("%ret:{}", d.name));
            (d.name.clone(), I::from(flag))
        })
        .collect();
    // Variables used as arrays, assigned a value that may be one, or passed to a function that may
    // fill them (see `bad_maps`), and functions returning a value that may be one.
    let array_funcs = a
        .returns
        .iter()
        .filter(|(_, e, params)| !a.is_num(e, params) && !a.is_scalar(e, params))
        .map(|(f, ..)| f);
    let arrays = (a.array_vars.iter())
        .chain(a.nonscalar_vars.iter())
        .chain(a.bad_maps.iter())
        .chain(array_funcs)
        .cloned()
        .collect();
    Uninit {
        vars,
        maps,
        funcs,
        scalar_refs: a.scalar_refs,
        arrays,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast, lexer, parsing};

    /// The tracked variables, arrays and functions of `prog`, each sorted.
    fn tracked(prog: &str) -> [Vec<String>; 3] {
        let arena = Arena::default();
        let text: &str = arena.alloc_str(prog);
        let mut buf = Vec::new();
        let mut parsed = ast::Prog::from_stage(&arena, Stage::Main(()));
        parsing::syntax::ProgParser::new()
            .parse(&arena, &mut buf, &mut parsed, lexer::Tokenizer::new(text))
            .unwrap_or_else(|e| panic!("{prog}: {e:?}"));
        let stage = parsed.desugar_stage(&arena);
        let u = analyze(&arena, &parsed.decs[..], &stage);
        let names = |m: &HashMap<&str, &str>| {
            let mut v: Vec<String> = m.keys().map(|k| k.to_string()).collect();
            v.sort();
            v
        };
        [names(&u.vars), names(&u.maps), names(&u.funcs)]
    }

    #[test]
    fn tracked_names() {
        let none: &[&str] = &[];
        // (program, tracked variables, tracked arrays, tracked functions)
        #[rustfmt::skip]
        let cases: &[(&str, &[&str], &[&str], &[&str])] = &[
            // Read directly as a string, or as a number only.
            (r#"BEGIN { print "[" x "]"; x = 1 }"#, &["x"], none, none),
            (r#"BEGIN { print x + 1; x = 1 }"#, none, none, none),
            // A copy read as a string reads the copied variable as a string.
            (r#"BEGIN { c = b; print "[" c "]"; b = 1; c = 2 }"#, &["b", "c"], none, none),
            // A missing element of an array only assigned numbers.
            (r#"BEGIN { print "[" a[1] "]"; a[2] = 1 }"#, none, &["a"], none),
            // A variable assigned other ways (getline) is not tracked.
            (r#"BEGIN { getline x; print "[" x "]" }"#, none, none, none),
            // A function that may return no value.
            (r#"function h(c) { if (c) return 1 } BEGIN { print "[" h(0) "]" }"#, none, none, &["h"]),
            // A function that returns a number or a parameter needs no flag.
            (r#"function one() { return 1 } BEGIN { print "[" one() "]" }"#, none, none, none),
            (r#"function id(p) { return p } BEGIN { print "[" id(1) "]" }"#, none, none, none),
            // A global variable returned by a function whose result is read as a string.
            (r#"function get() { return gv } BEGIN { print "[" get() "]"; gv = 3 }"#, &["gv"], none, &["get"]),
            (r#"function get() { return gv } BEGIN { print length(get()); gv = 3 }"#, &["gv"], none, &["get"]),
            (r#"function get() { return gv } BEGIN { if (get() == "") print "e"; gv = 3 }"#, &["gv"], none, &["get"]),
            // ... but not when the result is only read as a number.
            (r#"function get() { return gv } BEGIN { print get() + 1; gv = 3 }"#, none, none, none),
            // ... or assigned to a tracked variable, or returned by another function.
            (r#"function get() { return gv } BEGIN { x = get(); print "[" x "]"; gv = 3 }"#, &["gv", "x"], none, &["get"]),
            (r#"function g2() { return gv } function get() { return g2() } BEGIN { print "[" get() "]"; gv = 3 }"#, &["gv"], none, &["g2", "get"]),
            // ... or by a branch of a conditional.
            (r#"function get(c) { return c ? 1 : gv } BEGIN { print "[" get(0) "]"; gv = 3 }"#, &["gv"], none, &["get"]),
            // Each branch of a conditional read as a string is.
            (r#"BEGIN { print "[" (0 ? 1 : x) "]"; x = 1 }"#, &["x"], none, none),
            (r#"BEGIN { print (0 ? 1 : 0 ? x : y); x = 1; y = 2 }"#, &["x", "y"], none, none),
            (r#"BEGIN { printf "%s %d", (0 ? 1 : x), (0 ? 1 : y); x = 1; y = 2 }"#, &["x"], none, none),
            (r#"{ print $1, (c[$1] ? c[$1] : m); m = 3; c[$1] = 1 }"#, &["m"], &["c"], none),
            (r#"function h(c) { if (c) return 1 } BEGIN { print length(0 ? 1 : h(0)) }"#, none, none, &["h"]),
            // ... but not when it is only read as a number, or compared with a possible string.
            (r#"BEGIN { print (0 ? 1 : x) + 1; x = 1 }"#, none, none, none),
            (r#"{ print ((0 ? 1 : x) == $1); x = 1 }"#, none, none, none),
            // An element of a global array returned by such a function.
            (r#"function g() { return arr["k"] } BEGIN { print "[" g() "]"; arr["k"] = 1 }"#, none, &["arr"], &["g"]),
            (r#"function g(k) { return arr[k] } BEGIN { print "[" g("k") "]"; arr["k"] = 1 }"#, none, &["arr"], &["g"]),
            // A returned variable that is not tracked (assigned by getline) needs no flag.
            (r#"function get() { return line } BEGIN { getline line; print "[" get() "]" }"#, none, none, none),
            // A numeric special variable is a number: a variable or element assigned one is tracked.
            (r#"{ print "[" gv "]"; gv = NR }"#, &["gv"], none, none),
            (r#"{ print "[" gv "]"; match($0, /x/); gv = RLENGTH }"#, &["gv"], none, none),
            (r#"{ print "[" gv "]"; gv = NR > 1 ? NF : FNR }"#, &["gv"], none, none),
            (r#"{ print "[" a["k"] "]"; a["k"] = NR }"#, none, &["a"], none),
            (r#"{ c = gv; print "[" c "]"; gv = NR }"#, &["c", "gv"], none, none),
            // ... and so is the result of a function returning one, which needs no flag.
            (r#"function get() { return NR } { print "[" x "]"; x = get() }"#, &["x"], none, none),
            // A string special variable is a scalar: a variable assigned one is tracked too.
            (r#"{ print "[" gv "]"; gv = FILENAME }"#, &["gv"], none, none),
            (r#"{ print "[" a["k"] "]"; a["k"] = FILENAME }"#, none, none, none),
            // An array special variable is not: a variable it is copied into is not tracked.
            (r#"{ print "[" gv "]"; gv = ENVIRON }"#, none, none, none),
        ];
        for (prog, vars, maps, funcs) in cases {
            let want: [Vec<String>; 3] =
                [vars, maps, funcs].map(|names| names.iter().map(|s| s.to_string()).collect());
            assert_eq!(tracked(prog), want, "{prog}");
        }
    }
}
