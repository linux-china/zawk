//! Safe automatic parallelism: whether a program run without `-p` prints the same result with
//! `-pr`, so that it may run in parallel on large inputs without being asked to.
//!
//! The check is deliberately conservative: it accepts the aggregation shape that `-pr` handles
//! exactly (see `info/parallelism.md`) and refuses everything else.
//!
//! * The main loop has no visible effect: no `print`/`printf`, `getline`, `system`, `exit`,
//!   network or file functions, user-defined functions, range patterns or rules without an
//!   action (whose action is `print`); it calls only pure builtins (`PURE_BUILTINS`).
//! * Every global the main loop writes is either
//!   - **summed**: only updated by statements `x += e`, `x -= e`, `x++`, `x--` (or the same on
//!     elements `a[k]`) where `e` is a small whole number (`int_valued`: a count, a truth value,
//!     a small literal), never read in the main loop and not mentioned in BEGIN, in a function
//!     or by `-v`. END sees it summed over the workers, which is exactly what the serial run
//!     computed. A sum of fractions such as `s += $3` is not: the workers add in another order,
//!     which changes the last bits of the result (enough to print `2.9997e+06` instead of
//!     `2999700`) and from one run to the next; nor is a sum of `int($3)`, whose partial sums
//!     may pass 2^53 (epoch milliseconds, byte counts), where f64 additions of whole numbers
//!     round too; both take an explicit `-pr`; or
//!   - **per record**: mentioned in a single action only, whose first top-level statement that
//!     mentions it assigns it without reading it (`x = e`, `n = split(s, parts)`,
//!     `for (i = 1; ...)`, `for (k in a)`); it is not mentioned in BEGIN, END, functions or `-v`.
//!     A loop `for (k in a)` or `for (i in a..b)` assigns its variable only when its body runs,
//!     so the action may read it after the loop only when the loop surely runs (`1..=3`).
//!
//!   Globals the main loop only reads (set in BEGIN or with `-v`) are copied to the workers.
//! * The main loop does not read `NR`, `FNR`, `FILENAME` or `PID`, which count per worker, nor
//!   assign a special variable.
//! * The main loop does not look at the keys (`length(a)`, `k in a`, `for (k in a)`) of an array
//!   it subscripts: reading `a[k]` adds the key, and each worker adds only those of its records.
//! * END does not read the last record (`$0`, `$n`, `NF`) or `RSTART`/`RLENGTH`.
//! * END does not walk an array the main loop fills with `for (k in a)` unless
//!   `PROCINFO["sorted_in"]` is set to an order on every path before the walk: the keys of an array merged from the workers come in another
//!   order than in a serial run, so the output would change once the input grows large enough.
//! * No plain `getline` anywhere (it reads the main input) and no assignment to `RS` anywhere
//!   (a record separator assigned at run time needs the serial regex splitter).
//! * No `PREPARE`, `BEGINFILE` or `ENDFILE` rules.
use std::collections::{HashMap, HashSet};

use crate::arena::Arena;
use crate::ast::{self, Binop, Expr, Pattern, Stmt, Unop};
use crate::builtins::Function;
use crate::common::{Either, Stage};
use crate::{lexer, parsing};

type E<'a> = Expr<'a, 'a, &'a str>;
type S<'a> = Stmt<'a, 'a, &'a str>;

/// Builtins without side effects whose result does not depend on which worker calls them.
const PURE_BUILTINS: &[&str] = &[
    "length",
    "substr",
    "index",
    "split",
    "sub",
    "gsub",
    "gensub",
    "match",
    "sprintf",
    "tolower",
    "toupper",
    "int",
    "sin",
    "cos",
    "atan2",
    "exp",
    "log",
    "sqrt",
    "strtonum",
    "and",
    "or",
    "xor",
    "compl",
    "lshift",
    "rshift",
    "rshiftl",
    "typeof",
    "isarray",
    "isint",
    "isnum",
    "isnull",
    "abs",
    "ceil",
    "floor",
    "round",
    "log2",
    "log10",
    "intdiv0",
    "min",
    "max",
    "trim",
    "normalize_space",
    "truncate",
    "starts_with",
    "ends_with",
    "contains",
    "eq_ignore_case",
    "capitalize",
    "uncapitalize",
    "camel_case",
    "kebab_case",
    "snake_case",
    "title_case",
    "pascal_case",
    "pad",
    "pad_start",
    "pad_end",
    "strcmp",
    "repeat",
    "default_if_empty",
    "append_if_missing",
    "prepend_if_missing",
    "remove_if_end",
    "remove_if_begin",
    "quote",
    "double_quote",
    "char_at",
    "last_index",
    "last_part",
    "float",
    "hex",
    "format_bytes",
    "to_bytes",
    "escape_csv",
    "escape_tsv",
    "mask",
];

/// Variables whose value in the main loop differs between a worker and the serial run.
const PER_WORKER_VARIABLES: &[&str] = &["NR", "FNR", "FILENAME", "PID"];

/// Whether `text` (the whole program) gives the same result run with `-pr` as serially.
/// `given` are the variables set with `-v`. A program that does not parse is not parallel.
pub fn record_parallel_safe(text: &str, given: &[&str]) -> bool {
    let a = Arena::default();
    let text: &str = a.alloc_str(text);
    let mut buf = Vec::new();
    let mut prog = ast::Prog::from_stage(&a, Stage::Main(()));
    let parser = parsing::syntax::ProgParser::new();
    if parser
        .parse(&a, &mut buf, &mut prog, lexer::Tokenizer::new(text))
        .is_err()
    {
        return false;
    }
    check(&prog, given)
}

fn check<'a>(prog: &ast::Prog<'a, 'a, &'a str>, given: &[&str]) -> bool {
    if prog.pats.is_empty()
        || !prog.prepare.is_empty()
        || !prog.beginfile.is_empty()
        || !prog.endfile.is_empty()
    {
        return false;
    }
    // Everything outside the main loop: BEGIN, functions and `-v`.
    let mut outside = Names::default();
    outside.all.extend(given.iter().copied());
    for s in prog.begin.iter() {
        outside.stmt(s);
    }
    for d in prog.decs.iter() {
        outside.all.extend(d.args.iter().copied());
        outside.stmt(d.body);
    }
    let mut end = Names::default();
    for s in prog.end.iter() {
        end.stmt(s);
    }
    if outside.bad || end.bad || end.reads_record {
        return false;
    }
    if ["RSTART", "RLENGTH"].iter().any(|v| end.all.contains(v)) {
        return false;
    }
    let user_fns: HashSet<&str> = prog.decs.iter().map(|d| d.name).collect();

    // The main loop: what each action mentions, and how.
    let mut main = Names::default();
    let mut summed: HashSet<&'a str> = HashSet::new();
    // Summed variables to which a value that may be a fraction is added.
    let mut fraction_summed: HashSet<&'a str> = HashSet::new();
    // Name -> the actions (by index) that mention it other than in a sum, `usize::MAX` for a
    // pattern.
    let mut mentioned: HashMap<&'a str, HashSet<usize>> = HashMap::new();
    // Arrays the main loop subscripts, and arrays whose keys it looks at (see `MainVisitor`).
    let mut subscripted: HashSet<&'a str> = HashSet::new();
    let mut keys_seen: HashSet<&'a str> = HashSet::new();
    let mut bodies: Vec<Vec<&'a S<'a>>> = Vec::new();
    let actions: Vec<&'a S<'a>> = prog.pats.iter().filter_map(|(_, b)| *b).collect();
    let ints = int_vars(&actions);
    for (i, (pat, body)) in prog.pats.iter().enumerate() {
        let pat_expr = match pat {
            Pattern::Null => None,
            Pattern::Bool(e) => Some(*e),
            Pattern::Comma(..) => return false,
        };
        // A rule without an action prints its records.
        let Some(body) = body else { return false };
        let mut v = MainVisitor {
            user_fns: &user_fns,
            ok: true,
            summed: &mut summed,
            fraction_summed: &mut fraction_summed,
            ints: &ints,
            mentioned: &mut mentioned,
            subscripted: &mut subscripted,
            keys_seen: &mut keys_seen,
            action: usize::MAX,
        };
        if let Some(e) = pat_expr {
            v.expr(e);
            main.expr(e);
        }
        v.action = i;
        v.stmt(body);
        if !v.ok {
            return false;
        }
        main.stmt(body);
        bodies.push(top_level(body));
    }
    if main.bad {
        return false;
    }
    // Reading `a[k]` adds the key `k` to `a`. Each worker adds the keys of its own records only,
    // so `length(a)`, `k in a` or `for (k in a)` in the main loop see fewer keys than in a serial
    // run. (The arrays are merged at the end, so END sees the same keys.)
    if subscripted.intersection(&keys_seen).next().is_some() {
        return false;
    }
    let is_special = |n: &str| crate::builtins::VARIABLES.contains_key(n);
    if main.written.iter().any(|n| is_special(n)) || summed.iter().any(|n| is_special(n)) {
        return false;
    }
    // `for (k in a)` in END over an array filled by the workers visits its keys in another order
    // than a serial run, unless `PROCINFO["sorted_in"]` is set to an order on every path to it.
    let worker = |n: &str| summed.contains(n) || main.written.contains(n);
    if !walks_in_order(prog, &worker) {
        return false;
    }
    let local = |n: &str| n.contains('@');
    for name in summed.iter() {
        if local(name) || mentioned.contains_key(name) {
            continue; // checked as a per-record variable below
        }
        if outside.all.contains(name) || fraction_summed.contains(name) {
            return false;
        }
    }
    for (name, actions) in mentioned.iter() {
        if local(name) {
            continue;
        }
        if PER_WORKER_VARIABLES.contains(name) {
            return false;
        }
        if !main.written.contains(name) && !summed.contains(name) {
            continue; // read only
        }
        // Written in the main loop and read there: it must be set anew for each record.
        if outside.all.contains(name) || end.all.contains(name) || actions.len() != 1 {
            return false;
        }
        let i = *actions.iter().next().unwrap();
        if i == usize::MAX {
            return false;
        }
        let body = &bodies[i];
        let Some(at) = body.iter().position(|s| stmt_mentions(s, name)) else {
            return false;
        };
        let s = body[at];
        if defines_first(s, name) {
            continue;
        }
        // A loop over `name` sets it only when its body runs: an empty `for (k in a)` keeps the
        // value of an earlier record, which another worker never saw. Reading it after the loop
        // is safe only when the loop surely runs at least once.
        let read_after = body[at + 1..].iter().any(|s| stmt_mentions(s, name));
        if !defines_in_body(s, name) || (read_after && !runs_at_least_once(s)) {
            return false;
        }
    }
    !main.calls.contains("match") || match_state_safe(prog)
}

fn match_state_safe(prog: &ast::Prog<'_, '_, &'_ str>) -> bool {
    let mut walk = MatchStateWalk {
        current: false,
        ok: true,
        credit_match: true,
    };
    for (pat, body) in &prog.pats {
        if let Pattern::Bool(e) = pat {
            walk.expr(e);
        }
        let before = walk.current;
        if let Some(body) = body {
            let transfers = walk.stmt(body);
            if !matches!(pat, Pattern::Null) || transfers {
                walk.current &= before;
            }
        }
    }
    walk.ok
}

struct MatchStateWalk {
    current: bool,
    ok: bool,
    credit_match: bool,
}

impl MatchStateWalk {
    fn expr(&mut self, e: &E) {
        match e {
            Expr::Var("RSTART" | "RLENGTH") if !self.current => self.ok = false,
            Expr::Unop(_, x) | Expr::Inc { x, .. } => self.expr(x),
            Expr::Binop(_, l, r) | Expr::Index(l, r) => {
                self.expr(l);
                self.expr(r);
            }
            Expr::Assign(lhs @ Expr::Index(..), rhs)
            | Expr::AssignOp(lhs @ Expr::Index(..), _, rhs) => {
                self.expr(lhs);
                self.expr(rhs);
            }
            Expr::Assign(Expr::Var(_), rhs) => self.expr(rhs),
            Expr::Assign(lhs, rhs) | Expr::AssignOp(lhs, _, rhs) => {
                // Field selectors are lowered after the RHS, unlike array subscripts.
                self.expr(rhs);
                self.expr(lhs);
            }
            Expr::And(l, r) | Expr::Or(l, r) | Expr::Nullish(l, r) => {
                self.expr(l);
                let before = self.current;
                self.expr(r);
                self.current &= before;
            }
            Expr::Try(l, r) => {
                let before = self.current;
                let credit = self.credit_match;
                self.credit_match = false;
                self.expr(l);
                self.expr(r);
                self.credit_match = credit;
                self.current = before;
            }
            Expr::ITE(c, t, f) => {
                self.expr(c);
                let before = self.current;
                self.expr(t);
                let then = self.current;
                self.current = before;
                self.expr(f);
                self.current &= then;
            }
            Expr::Call(f, args) => {
                args.iter().for_each(|a| self.expr(a));
                if matches!(f, Either::Left("match")) && self.credit_match {
                    self.current = true;
                }
            }
            _ => {}
        }
    }

    fn stmt(&mut self, s: &S) -> bool {
        match s {
            Stmt::Expr(e) => self.expr(e),
            Stmt::Block(stmts) => {
                let before = self.current;
                let mut transfers = false;
                for s in stmts {
                    transfers |= self.stmt(s);
                    if transfers {
                        self.current = before;
                    }
                }
                return transfers;
            }
            Stmt::If(c, t, f) => {
                self.expr(c);
                let before = self.current;
                let mut transfers = self.stmt(t);
                let then = self.current;
                self.current = before;
                if let Some(f) = f {
                    transfers |= self.stmt(f);
                }
                self.current &= then;
                return transfers;
            }
            Stmt::For(init, cond, update, body) => {
                if let Some(init) = init {
                    self.stmt(init);
                }
                if let Some(cond) = cond {
                    self.expr(cond);
                }
                let header = self.current;
                if self.stmt(body) {
                    self.current = header;
                }
                if let Some(update) = update {
                    self.stmt(update);
                }
                self.current = header;
            }
            Stmt::While(_, cond, body) => {
                self.expr(cond);
                let header = self.current;
                self.stmt(body);
                self.current = header;
            }
            Stmt::DoWhile(cond, body) => {
                let before = self.current;
                let transfers = self.stmt(body);
                if transfers {
                    self.current = before;
                }
                self.expr(cond);
                if transfers {
                    self.current = before;
                }
            }
            Stmt::ForEach(_, arr, body) => {
                self.expr(arr);
                let before = self.current;
                self.stmt(body);
                self.current = before;
            }
            Stmt::ForRange(_, from, to, _, body) => {
                self.expr(from);
                self.expr(to);
                let before = self.current;
                self.stmt(body);
                self.current = before;
            }
            Stmt::Switch(e, cases) => {
                self.expr(e);
                let before = self.current;
                let mut transfers = false;
                for (label, body) in cases.iter() {
                    self.current = before;
                    if let Some(label) = label {
                        self.expr(label);
                    }
                    transfers |= self.stmt(body);
                }
                self.current = before;
                return transfers;
            }
            Stmt::Break | Stmt::Continue | Stmt::Next => return true,
            _ => {}
        }
        false
    }
}

/// The bound on the magnitude of a count (`length`, `split`, `index`, ...), of a variable of
/// `ints` and of an integer literal that may be summed.
const COUNT_BOUND: f64 = (1u64 << 31) as f64;
/// The largest magnitude of a whole number that `int_valued` accepts per record. Adding whole
/// numbers in f64 does not depend on the order of the additions only while the partial sums
/// stay below 2^53: this keeps them there for billions of records.
const SUMMAND_BOUND: f64 = (1u64 << 32) as f64;

/// Whether `e` is always a whole number of a small magnitude (at most `SUMMAND_BOUND`), so that
/// sums of it do not depend on the order of the additions: small integer literals, counts
/// (`length`, `split`, `index`, `match`, ...), truth values (comparisons, `!`, `&&`, `||`,
/// `in`), the variables `ints` and `+`, `-`, `*`, `%` of these. Fields and other variables may
/// hold fractions; `int()` and bitwise functions may hold whole numbers beyond 2^53, whose sums
/// do depend on the order (`s += int($1)` over epoch milliseconds).
fn int_valued(e: &E, ints: &HashSet<&str>) -> bool {
    int_bound(e, ints).is_some_and(|b| b <= SUMMAND_BOUND)
}

/// A bound on the magnitude of `e` if it is always a whole number (infinite when the magnitude
/// is unknown), `None` if it may hold a fraction or a string.
fn int_bound(e: &E, ints: &HashSet<&str>) -> Option<f64> {
    let bound = |e: &E| int_bound(e, ints);
    match e {
        Expr::Var(n) => ints.contains(n).then_some(COUNT_BOUND),
        Expr::ILit(i) => Some((*i as f64).abs()),
        Expr::FLit(f) => (f.fract() == 0.0).then_some(f.abs()),
        Expr::Unop(Unop::Not, _) => Some(1.0),
        Expr::Unop(Unop::Neg | Unop::Pos, x) => bound(x),
        Expr::Binop(Binop::Plus | Binop::Minus, l, r) => Some(bound(l)? + bound(r)?),
        Expr::Binop(Binop::Mult, l, r) => Some(bound(l)? * bound(r)?),
        // |l % r| < |r| and <= |l|.
        Expr::Binop(Binop::Mod, l, r) => Some(bound(l)?.min(bound(r)?)),
        Expr::Binop(
            Binop::LT | Binop::GT | Binop::LTE | Binop::GTE | Binop::EQ | Binop::IsMatch,
            _,
            _,
        ) => Some(1.0),
        Expr::And(..) | Expr::Or(..) => Some(1.0),
        Expr::ITE(_, t, f) => Some(bound(t)?.max(bound(f)?)),
        Expr::Call(Either::Right(f), _) => match f {
            Function::Contains => Some(1.0),
            Function::Length => Some(COUNT_BOUND),
            _ => None,
        },
        Expr::Call(Either::Left(name), _) => match *name {
            "isint" | "isnum" | "isnull" | "isarray" | "strcmp" | "starts_with" | "ends_with"
            | "contains" | "eq_ignore_case" => Some(1.0),
            "length" | "split" | "index" | "match" | "sub" | "gsub" | "last_index" => {
                Some(COUNT_BOUND)
            }
            // Whole numbers of any magnitude.
            "int" | "and" | "or" | "xor" | "compl" | "lshift" | "rshift" | "rshiftl" => {
                Some(f64::INFINITY)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The variables that the main loop `bodies` only assign whole numbers (`n = split(...)`,
/// `i++`, `for (i in 1..n)`): the others may hold fractions or strings.
fn int_vars<'a>(bodies: &[&'a S<'a>]) -> HashSet<&'a str> {
    #[derive(Default)]
    struct Writes<'a> {
        /// Name -> the values assigned to it; `None` for a value that is not an expression.
        values: HashMap<&'a str, Vec<Option<&'a E<'a>>>>,
    }
    impl<'a> Writes<'a> {
        fn expr(&mut self, e: &'a E<'a>) {
            let mut names = Names::default();
            names.expr(e);
            // Every write, then the values of plain assignments and increments.
            for n in names.written {
                self.values.entry(n).or_default();
            }
            self.find(e);
        }
        fn find(&mut self, e: &'a E<'a>) {
            match e {
                Expr::Assign(Expr::Var(n), r) => {
                    self.values.entry(n).or_default().push(Some(*r));
                    self.find(r);
                }
                Expr::AssignOp(Expr::Var(n), op, r) => {
                    let ok = matches!(op, Binop::Plus | Binop::Minus | Binop::Mult | Binop::Mod);
                    self.values
                        .entry(n)
                        .or_default()
                        .push(if ok { Some(*r) } else { None });
                    self.find(r);
                }
                Expr::Inc {
                    x: Expr::Var(_), ..
                } => {}
                Expr::Unop(_, x) => self.find(x),
                Expr::Binop(_, l, r)
                | Expr::Index(l, r)
                | Expr::And(l, r)
                | Expr::Or(l, r)
                | Expr::Nullish(l, r)
                | Expr::Try(l, r)
                | Expr::Assign(l, r)
                | Expr::AssignOp(l, _, r) => {
                    self.find(l);
                    self.find(r);
                }
                Expr::Inc { x, .. } => self.find(x),
                Expr::ITE(c, t, f) => {
                    self.find(c);
                    self.find(t);
                    self.find(f);
                }
                Expr::Call(Either::Left("sub" | "gsub"), args) => {
                    // The target becomes a string.
                    if let Some(Expr::Var(n)) = args.get(2) {
                        self.values.entry(n).or_default().push(None);
                    }
                    args.iter().for_each(|a| self.find(a));
                }
                Expr::Call(_, args) => args.iter().for_each(|a| self.find(a)),
                Expr::Getline {
                    into: Some(Expr::Var(n)),
                    ..
                } => self.values.entry(n).or_default().push(None),
                _ => {}
            }
        }
        fn stmt(&mut self, s: &'a S<'a>) {
            match s {
                Stmt::Expr(e) => self.expr(e),
                Stmt::Block(v) => v.iter().for_each(|s| self.stmt(s)),
                Stmt::If(c, t, f) => {
                    self.expr(c);
                    self.stmt(t);
                    if let Some(f) = f {
                        self.stmt(f);
                    }
                }
                Stmt::For(init, cond, update, body) => {
                    init.iter().for_each(|s| self.stmt(s));
                    cond.iter().for_each(|e| self.expr(e));
                    update.iter().for_each(|s| self.stmt(s));
                    self.stmt(body);
                }
                Stmt::DoWhile(c, b) | Stmt::While(_, c, b) => {
                    self.expr(c);
                    self.stmt(b);
                }
                Stmt::ForEach(v, arr, body) => {
                    // A key, which may be any string.
                    self.values.entry(v).or_default().push(None);
                    self.expr(arr);
                    self.stmt(body);
                }
                Stmt::ForRange(v, from, to, _, body) => {
                    self.values.entry(v).or_default();
                    self.expr(from);
                    self.expr(to);
                    self.stmt(body);
                }
                Stmt::Switch(e, cases) => {
                    self.expr(e);
                    cases.iter().for_each(|(_, b)| self.stmt(b));
                }
                _ => {}
            }
        }
    }
    let mut w = Writes::default();
    bodies.iter().for_each(|s| w.stmt(s));
    // Assume all of them hold whole numbers, and drop those assigned something else until
    // nothing changes.
    let mut ints: HashSet<&'a str> = w.values.keys().copied().collect();
    loop {
        let drop: Vec<&str> = ints
            .iter()
            .filter(|n| {
                w.values[*n]
                    .iter()
                    .any(|v| !v.is_some_and(|e| int_valued(e, &ints)))
            })
            .copied()
            .collect();
        if drop.is_empty() {
            return ints;
        }
        drop.iter().for_each(|n| {
            ints.remove(n);
        });
    }
}

/// The arrays that `for (k in a)` statements in `s` walk.
fn for_in_arrays<'a>(s: &'a S<'a>, out: &mut HashSet<&'a str>) {
    match s {
        Stmt::ForEach(_, arr, body) => {
            if let Expr::Var(n) = arr {
                out.insert(n);
            }
            for_in_arrays(body, out);
        }
        Stmt::Block(v) => v.iter().for_each(|s| for_in_arrays(s, out)),
        Stmt::If(_, t, f) => {
            for_in_arrays(t, out);
            if let Some(f) = f {
                for_in_arrays(f, out);
            }
        }
        Stmt::For(_, _, _, b)
        | Stmt::DoWhile(_, b)
        | Stmt::While(_, _, b)
        | Stmt::ForRange(_, _, _, _, b)
        | Stmt::EndBlock(b) => for_in_arrays(b, out),
        Stmt::Switch(_, cases) => cases.iter().for_each(|(_, b)| for_in_arrays(b, out)),
        _ => {}
    }
}

/// Whether `s` is `PROCINFO["sorted_in"] = "@..."`, which fixes the order of `for (k in a)`.
fn sets_sorted_in(e: &E) -> bool {
    match e {
        Expr::Assign(Expr::Index(Expr::Var("PROCINFO"), Expr::StrLit(b"sorted_in")), v) => {
            matches!(v, Expr::StrLit(order) if order.starts_with(b"@"))
        }
        _ => false,
    }
}

/// Whether every `for (k in a)` in END over an array of the workers (`worker`) runs after
/// `PROCINFO["sorted_in"]` was set to an order on every path from the start of BEGIN: the
/// assignment must dominate the walk, not merely appear somewhere.
fn walks_in_order<'a>(prog: &ast::Prog<'a, 'a, &'a str>, worker: &dyn Fn(&str) -> bool) -> bool {
    // Functions that walk an array of the workers or change PROCINFO, directly or through
    // another function.
    let fns: Vec<(&str, Names)> = prog
        .decs
        .iter()
        .map(|d| {
            let mut n = Names::default();
            n.stmt(d.body);
            (d.name, n)
        })
        .collect();
    let mut risky: HashSet<&str> = HashSet::new();
    for (name, body) in fns.iter() {
        // A function may walk an array of the workers passed as an argument, so any walk counts.
        let mut walked = HashSet::new();
        for_in_arrays(prog.decs.iter().find(|d| d.name == *name).unwrap().body, &mut walked);
        if body.written.contains("PROCINFO") || !walked.is_empty() {
            risky.insert(name);
        }
    }
    loop {
        let more: Vec<&str> = fns
            .iter()
            .filter(|(n, b)| !risky.contains(n) && b.calls.iter().any(|c| risky.contains(c)))
            .map(|(n, _)| *n)
            .collect();
        if more.is_empty() {
            break;
        }
        risky.extend(more);
    }
    let mut w = OrderWalk {
        worker,
        risky: &risky,
        sorted: false,
        ok: true,
        in_end: false,
    };
    prog.begin.iter().for_each(|s| w.stmt(s));
    w.in_end = true;
    prog.end.iter().for_each(|s| w.stmt(s));
    w.ok
}

/// Walks BEGIN then END in execution order, tracking whether `PROCINFO["sorted_in"]` surely
/// holds an order.
struct OrderWalk<'r, 'a> {
    worker: &'r dyn Fn(&str) -> bool,
    risky: &'r HashSet<&'a str>,
    sorted: bool,
    ok: bool,
    in_end: bool,
}

impl<'r, 'a> OrderWalk<'r, 'a> {
    /// A piece of straight-line code: an expression or a simple statement.
    fn effects(&mut self, n: &Names) {
        if n.calls.iter().any(|c| self.risky.contains(c)) {
            // The function may walk an array of the workers, then change the order.
            if self.in_end && !self.sorted {
                self.ok = false;
            }
            self.sorted = false;
        } else if n.written.contains("PROCINFO") {
            self.sorted = false;
        }
    }

    fn expr(&mut self, e: &E) {
        if sets_sorted_in(e) {
            self.sorted = true;
            return;
        }
        let mut n = Names::default();
        n.expr(e);
        self.effects(&n);
    }

    /// Whether running `n` may change PROCINFO.
    fn changes(&self, n: &Names) -> bool {
        n.written.contains("PROCINFO") || n.calls.iter().any(|c| self.risky.contains(c))
    }

    /// Whether running `s` may change PROCINFO.
    fn changes_order(&self, s: &S) -> bool {
        let mut n = Names::default();
        n.stmt(s);
        self.changes(&n)
    }

    /// A loop: `conds` and `stmts` run zero or more times, in any order relative to each other
    /// across iterations, so the order holds inside only if none of them can change it.
    fn repeat(&mut self, conds: &[&E], stmts: &[&S]) {
        let mut n = Names::default();
        conds.iter().for_each(|c| n.expr(c));
        stmts.iter().for_each(|s| n.stmt(s));
        let kept = self.sorted && !self.changes(&n);
        self.sorted = kept;
        conds.iter().for_each(|c| self.expr(c));
        stmts.iter().for_each(|s| self.stmt(s));
        self.sorted = kept;
    }

    fn stmt(&mut self, s: &S) {
        match s {
            Stmt::Expr(e) => self.expr(e),
            Stmt::Block(v) => v.iter().for_each(|s| self.stmt(s)),
            Stmt::EndBlock(b) => self.stmt(b),
            Stmt::If(c, t, f) => {
                self.expr(c);
                let start = self.sorted;
                self.stmt(t);
                let after_t = self.sorted;
                self.sorted = start;
                if let Some(f) = f {
                    self.stmt(f);
                }
                self.sorted = self.sorted && after_t;
            }
            Stmt::Switch(e, cases) => {
                self.expr(e);
                for (label, _) in cases.iter() {
                    if let Some(label) = label {
                        self.expr(label);
                    }
                }
                let start = self.sorted;
                let mut all = start;
                for (_, b) in cases.iter() {
                    // A case may fall into the next one or be skipped entirely.
                    self.sorted = start && !self.changes_order(b);
                    self.stmt(b);
                    all = all && self.sorted;
                }
                self.sorted = all;
            }
            Stmt::ForEach(_, arr, b) => {
                self.expr(arr);
                let of_workers = match arr {
                    Expr::Var(n) => (self.worker)(n),
                    _ => true,
                };
                if self.in_end && !self.sorted && of_workers {
                    self.ok = false;
                }
                self.repeat(&[], &[b]);
            }
            Stmt::For(init, cond, update, b) => {
                if let Some(init) = init {
                    self.stmt(init);
                }
                let mut stmts = vec![*b];
                stmts.extend(update.iter().copied());
                self.repeat(cond.as_slice(), &stmts);
            }
            Stmt::While(_, c, b) | Stmt::DoWhile(c, b) => self.repeat(&[*c], &[*b]),
            Stmt::ForRange(_, from, to, _, b) => {
                self.expr(from);
                self.expr(to);
                self.repeat(&[], &[b]);
            }
            _ => {
                let mut n = Names::default();
                n.stmt(s);
                self.effects(&n);
            }
        }
    }
}

/// The statements an action runs one after the other.
fn top_level<'a>(s: &'a S<'a>) -> Vec<&'a S<'a>> {
    match s {
        Stmt::Block(v) => v.iter().flat_map(|s| top_level(s)).collect(),
        _ => vec![s],
    }
}

/// Whether running `s` assigns `x` before anything reads it.
fn defines_first(s: &S, x: &str) -> bool {
    let is_x = |e: &E| matches!(e, Expr::Var(n) if *n == x);
    // `split(s, x[, seps])`, whose other arguments do not mention `x`.
    let split_into_x = |e: &E| match e {
        Expr::Call(Either::Left("split"), args) if args.len() >= 2 && is_x(args[1]) => args
            .iter()
            .enumerate()
            .all(|(i, a)| i == 1 || !expr_mentions(a, x)),
        _ => false,
    };
    match s {
        Stmt::Expr(Expr::Assign(lhs, rhs)) if is_x(lhs) => {
            !expr_mentions(rhs, x) || split_into_x(rhs)
        }
        // `n = split(s, x)`, `n += split(s, x)`
        Stmt::Expr(Expr::Assign(lhs, rhs)) | Stmt::Expr(Expr::AssignOp(lhs, _, rhs)) => {
            !expr_mentions(lhs, x) && split_into_x(rhs)
        }
        Stmt::Expr(e) => split_into_x(e),
        Stmt::For(Some(init), ..) => defines_first(init, x),
        // `for (k in a)` and `for (i in a..b)` assign their variable only when the body runs:
        // see `defines_in_body`.
        _ => false,
    }
}

/// Whether `s` is a loop over `x` (`for (x in a)`, `for (x in a..b)`) that assigns `x` before
/// each run of its body. Nothing is assigned when the loop does not run at all.
fn defines_in_body(s: &S, x: &str) -> bool {
    match s {
        Stmt::ForEach(v, arr, _) => *v == x && !expr_mentions(arr, x),
        Stmt::ForRange(v, from, to, _, _) => {
            *v == x && !expr_mentions(from, x) && !expr_mentions(to, x)
        }
        _ => false,
    }
}

/// Whether the loop `s` surely runs its body at least once: `for (i in a..b)` with literal
/// bounds `a <= b` (`a < b` for `..`). An array walk may always meet an empty array.
fn runs_at_least_once(s: &S) -> bool {
    let lit = |e: &E| match e {
        Expr::ILit(n) => Some(*n),
        Expr::FLit(n) if n.is_finite() => Some(n.trunc() as i64),
        _ => None,
    };
    match s {
        Stmt::ForRange(_, from, to, inclusive, _) => match (lit(from), lit(to)) {
            (Some(a), Some(b)) => {
                if *inclusive {
                    a <= b
                } else {
                    a < b
                }
            }
            _ => false,
        },
        _ => false,
    }
}

fn expr_mentions(e: &E, x: &str) -> bool {
    let mut n = Names::default();
    n.expr(e);
    n.all.contains(x)
}

fn stmt_mentions(s: &S, x: &str) -> bool {
    let mut n = Names::default();
    n.stmt(s);
    n.all.contains(x)
}

/// The variables a piece of code mentions and writes, and whether it does something no
/// parallel run may contain anywhere (read the main input, assign `RS`).
#[derive(Default)]
struct Names<'a> {
    all: HashSet<&'a str>,
    written: HashSet<&'a str>,
    /// Reads the current record: `$n` or `NF`.
    reads_record: bool,
    bad: bool,
    /// The functions called by name (builtins and user functions).
    calls: HashSet<&'a str>,
}

impl<'a> Names<'a> {
    fn write_target(&mut self, e: &'a E<'a>) {
        match e {
            Expr::Var(n) => {
                self.written.insert(n);
            }
            Expr::Index(arr, _) => self.write_target(arr),
            _ => {}
        }
    }

    fn expr(&mut self, e: &'a E<'a>) {
        match e {
            Expr::ILit(_) | Expr::FLit(_) | Expr::StrLit(_) | Expr::PatLit(_) | Expr::Cond(_) => {}
            Expr::ReadStdin => self.bad = true,
            Expr::Var(n) => {
                self.all.insert(n);
                if *n == "NF" {
                    self.reads_record = true;
                }
            }
            Expr::Unop(op, x) => {
                if *op == Unop::Column {
                    self.reads_record = true;
                }
                self.expr(x)
            }
            Expr::Binop(_, l, r)
            | Expr::Index(l, r)
            | Expr::And(l, r)
            | Expr::Or(l, r)
            | Expr::Nullish(l, r)
            | Expr::Try(l, r) => {
                self.expr(l);
                self.expr(r);
            }
            Expr::Assign(l, r) | Expr::AssignOp(l, _, r) => {
                self.write_target(l);
                self.expr(l);
                self.expr(r);
            }
            Expr::Inc { x, .. } => {
                self.write_target(x);
                self.expr(x);
            }
            Expr::ITE(c, t, f) => {
                self.expr(c);
                self.expr(t);
                self.expr(f);
            }
            Expr::Getline { into, from, .. } => {
                if from.is_none() {
                    self.bad = true;
                }
                if let Some(into) = into {
                    self.write_target(into);
                    self.expr(into);
                }
                if let Some(from) = from {
                    self.expr(from);
                }
            }
            Expr::Call(f, args) => {
                if let Either::Left(name) = f {
                    self.calls.insert(name);
                }
                // The arguments the function assigns.
                let written: &[usize] = match f {
                    Either::Left("split") | Either::Left("patsplit") => &[1, 3],
                    Either::Left("sub") | Either::Left("gsub") | Either::Left("match") => &[2],
                    Either::Right(Function::Delete) | Either::Right(Function::Clear) => &[0],
                    _ => &[],
                };
                for (i, a) in args.iter().enumerate() {
                    if written.contains(&i) {
                        self.write_target(a);
                    }
                    self.expr(a);
                }
                // `sub`/`gsub` without a target and `length` without argument use `$0`.
                if matches!(f, Either::Left("sub") | Either::Left("gsub")) && args.len() < 3
                    || matches!(f, Either::Right(Function::Length)) && args.is_empty()
                {
                    self.reads_record = true;
                }
            }
        }
        if self.written.contains("RS") {
            self.bad = true;
        }
    }

    fn stmt(&mut self, s: &'a S<'a>) {
        match s {
            Stmt::StartCond(_)
            | Stmt::EndCond(_)
            | Stmt::LastCond(_)
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Next
            | Stmt::NextFile => {}
            Stmt::Expr(e) | Stmt::DoWhile(e, _) | Stmt::While(_, e, _) | Stmt::Abort(e) => {
                self.expr(e);
                if let Stmt::DoWhile(_, b) | Stmt::While(_, _, b) = s {
                    self.stmt(b);
                }
            }
            Stmt::Block(v) => v.iter().for_each(|s| self.stmt(s)),
            Stmt::Print(args, out) => {
                args.iter().for_each(|a| self.expr(a));
                if args.is_empty() {
                    self.reads_record = true;
                }
                if let Some((o, _)) = out {
                    self.expr(o);
                }
            }
            Stmt::Printf(fmt, args, out) => {
                self.expr(fmt);
                args.iter().for_each(|a| self.expr(a));
                if let Some((o, _)) = out {
                    self.expr(o);
                }
            }
            Stmt::If(c, t, f) => {
                self.expr(c);
                self.stmt(t);
                if let Some(f) = f {
                    self.stmt(f);
                }
            }
            Stmt::For(init, cond, update, body) => {
                if let Some(init) = init {
                    self.stmt(init);
                }
                if let Some(cond) = cond {
                    self.expr(cond);
                }
                if let Some(update) = update {
                    self.stmt(update);
                }
                self.stmt(body);
            }
            Stmt::ForEach(v, arr, body) => {
                self.all.insert(v);
                self.written.insert(v);
                self.expr(arr);
                self.stmt(body);
            }
            Stmt::ForRange(v, from, to, _, body) => {
                self.all.insert(v);
                self.written.insert(v);
                self.expr(from);
                self.expr(to);
                self.stmt(body);
            }
            Stmt::Switch(e, cases) => {
                self.expr(e);
                for (label, body) in cases.iter() {
                    if let Some(label) = label {
                        self.expr(label);
                    }
                    self.stmt(body);
                }
            }
            Stmt::Return(e) => {
                if let Some(e) = e {
                    self.expr(e);
                }
            }
            Stmt::EndBlock(b) => self.stmt(b),
        }
        if self.written.contains("RS") {
            self.bad = true;
        }
    }
}

/// Walks the main loop: refuses what it may not contain, and sorts the variables it mentions
/// into sums and other mentions.
struct MainVisitor<'a, 'v> {
    user_fns: &'v HashSet<&'a str>,
    ok: bool,
    summed: &'v mut HashSet<&'a str>,
    fraction_summed: &'v mut HashSet<&'a str>,
    /// Variables that hold whole numbers (see `int_vars`).
    ints: &'v HashSet<&'a str>,
    mentioned: &'v mut HashMap<&'a str, HashSet<usize>>,
    /// Arrays subscripted (`a[k]`, read or updated): this adds the key to the array.
    subscripted: &'v mut HashSet<&'a str>,
    /// Arrays whose keys are looked at: `length(a)`, `k in a`, `for (k in a)`.
    keys_seen: &'v mut HashSet<&'a str>,
    /// The index of the action walked, `usize::MAX` for a pattern.
    action: usize,
}

impl<'a, 'v> MainVisitor<'a, 'v> {
    fn mention(&mut self, n: &'a str) {
        self.mentioned.entry(n).or_default().insert(self.action);
    }

    /// `x += e`, `x -= e`, `x++`, `x--` (also on `a[k]`) as a statement: the variable updated
    /// and the expressions read.
    fn sum_update(e: &'a E<'a>) -> Option<(&'a str, Option<&'a E<'a>>, Option<&'a E<'a>>)> {
        let (target, rhs) = match e {
            Expr::AssignOp(t, Binop::Plus | Binop::Minus, r) => (*t, Some(*r)),
            Expr::Inc { x, .. } => (*x, None),
            _ => return None,
        };
        match target {
            Expr::Var(n) => Some((n, None, rhs)),
            Expr::Index(Expr::Var(n), k) => Some((n, Some(*k), rhs)),
            _ => None,
        }
    }

    fn expr(&mut self, e: &'a E<'a>) {
        if !self.ok {
            return;
        }
        match e {
            Expr::ILit(_) | Expr::FLit(_) | Expr::StrLit(_) | Expr::PatLit(_) => {}
            Expr::Cond(_) | Expr::ReadStdin | Expr::Getline { .. } => self.ok = false,
            Expr::Var(n) => self.mention(n),
            Expr::Unop(_, x) => self.expr(x),
            Expr::Index(l, r) => {
                if let Expr::Var(n) = l {
                    self.subscripted.insert(n);
                }
                self.expr(l);
                self.expr(r);
            }
            Expr::Binop(_, l, r)
            | Expr::And(l, r)
            | Expr::Or(l, r)
            | Expr::Nullish(l, r)
            | Expr::Try(l, r)
            | Expr::Assign(l, r)
            | Expr::AssignOp(l, _, r) => {
                self.expr(l);
                self.expr(r);
            }
            Expr::Inc { x, .. } => self.expr(x),
            Expr::ITE(c, t, f) => {
                self.expr(c);
                self.expr(t);
                self.expr(f);
            }
            Expr::Call(f, args) => {
                let pure = match f {
                    Either::Left(name) => {
                        !self.user_fns.contains(name) && PURE_BUILTINS.contains(name)
                    }
                    Either::Right(f) => matches!(
                        f,
                        Function::Contains | Function::Length | Function::Delete | Function::Clear
                    ),
                };
                if !pure {
                    self.ok = false;
                    return;
                }
                let keys_of = match f {
                    Either::Left("length")
                    | Either::Right(Function::Length | Function::Contains) => args.first(),
                    _ => None,
                };
                if let Some(Expr::Var(n)) = keys_of {
                    self.keys_seen.insert(n);
                }
                args.iter().for_each(|a| self.expr(a));
            }
        }
    }

    fn stmt(&mut self, s: &'a S<'a>) {
        if !self.ok {
            return;
        }
        match s {
            Stmt::Expr(e) => match Self::sum_update(e) {
                Some((n, k, rhs)) => {
                    self.summed.insert(n);
                    if rhs.is_some_and(|e| !int_valued(e, self.ints)) {
                        self.fraction_summed.insert(n);
                    }
                    if let Some(k) = k {
                        self.subscripted.insert(n);
                        self.expr(k);
                    }
                    if let Some(rhs) = rhs {
                        self.expr(rhs);
                    }
                }
                None => self.expr(e),
            },
            Stmt::Block(v) => v.iter().for_each(|s| self.stmt(s)),
            Stmt::If(c, t, f) => {
                self.expr(c);
                self.stmt(t);
                if let Some(f) = f {
                    self.stmt(f);
                }
            }
            Stmt::For(init, cond, update, body) => {
                if let Some(init) = init {
                    self.stmt(init);
                }
                if let Some(cond) = cond {
                    self.expr(cond);
                }
                if let Some(update) = update {
                    self.stmt(update);
                }
                self.stmt(body);
            }
            Stmt::DoWhile(c, b) | Stmt::While(_, c, b) => {
                self.expr(c);
                self.stmt(b);
            }
            Stmt::ForEach(v, arr, body) => {
                self.mention(v);
                if let Expr::Var(n) = arr {
                    self.keys_seen.insert(n);
                }
                self.expr(arr);
                self.stmt(body);
            }
            Stmt::ForRange(v, from, to, _, body) => {
                self.mention(v);
                self.expr(from);
                self.expr(to);
                self.stmt(body);
            }
            Stmt::Switch(e, cases) => {
                self.expr(e);
                for (label, body) in cases.iter() {
                    if let Some(label) = label {
                        self.expr(label);
                    }
                    self.stmt(body);
                }
            }
            Stmt::Break | Stmt::Continue | Stmt::Next => {}
            Stmt::Print(..)
            | Stmt::Printf(..)
            | Stmt::NextFile
            | Stmt::Return(_)
            | Stmt::Abort(_)
            | Stmt::EndBlock(_)
            | Stmt::StartCond(_)
            | Stmt::EndCond(_)
            | Stmt::LastCond(_) => self.ok = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::record_parallel_safe as safe;

    #[test]
    fn aggregations_are_parallel() {
        for prog in [
            "{ s += length($3) } END { print s }",
            "{ s += int($3) % 1000 } END { print s }",
            "{ s += length($0); n++ } END { print s / n, NR }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { a[$2] += $3 > 500 } END { for (k in a) print k, a[k] }",
            "{ a[$2] -= index($3, \"5\") + 1 } END { PROCINFO[\"sorted_in\"] = \"@val_num_desc\"; for (k in a) print k, a[k] }",
            "{ c[$5]++ } END { print length(c) }",
            // Lookup tables read in the main loop: the keys added are merged for END.
            "BEGIN { w[1] = 2 } { if (w[$1 % 2]) n++ } END { print n + 0 }",
            "{ if (a[$1]) c++ } END { print length(a), c + 0 }",
            "BEGIN { w[1] = 2 } { if ($1 in w) n++ } END { print n + 0 }",
            "/ERROR/ { c++ } END { print c + 0 }",
            "$3 > 500 { hi++ } $3 <= 500 { lo-- } END { print hi, lo }",
            "BEGIN { FS = \",\"; t = 100 } $3 > t { n++ } END { print n }",
            // Per-record temporaries.
            "{ x = $3 * 2; t = length(x); s += length(x) } END { print s }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { n = split($2, p, \"-\"); c[p[1]] += n } END { for (k in c) print k, c[k] }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { split($2, p, \"-\"); c[p[1]]++ } END { for (k in c) print k, c[k] }",
            "{ n += split($6, p, \"x\") } END { print n }",
            "{ for (i = 1; i <= NF; i++) s += i * 2 } END { print s }",
            "{ k = length($1); k = k * 2; s += k } END { print s }",
            "{ for (i = 1; i <= NF; i++) s += length($i) } END { print s }",
            "{ if (match($0, /id=[0-9]+/)) ids[substr($0, RSTART, RLENGTH)]++ } END { print length(ids) }",
            "{ local v = $3; if (v > 1) s++ } END { print s }",
            "{ t = 0; t += $3; if (t > 1) s++ } END { print s }",
            "{ gsub(/a/, \"b\"); n += length($0) } END { print n }",
            "NF > 3 { if ($1 == \"x\") next; s += index($2, \"a\") } END { print s }",
            "{ s += 1.0 }\nEND { printf \"%.2f\\n\", s }",
            // A loop variable used only in the body, or after a loop that surely runs.
            "{ split($1, a); for (k in a) s += k == 1 } END { print s + 0 }",
            "{ for (i in 1..NF) s += length($i) } END { print s }",
            "{ for (i in 1..=3) {}; if (i == 3) c++ } END { print c + 0 }",
            "{ for (i in 0..2.5) {}; if (i == 1) c++ } END { print c + 0 }",
            // The order is set on every path before the walk.
            "{ n[$4]++ } END { if (1) PROCINFO[\"sorted_in\"] = \"@ind_str_asc\"; else PROCINFO[\"sorted_in\"] = \"@ind_num_asc\"; for (k in n) print k }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { n[$4]++ } END { for (k in n) print k; for (k in n) print k }",
            // `exit` in BEGIN skips the main loop in both modes.
            "BEGIN { exit } { s++ } END { print s }",
        ] {
            assert!(safe(prog, &[]), "{}", prog);
        }
    }

    #[test]
    fn current_record_match_state_is_parallel() {
        for name in ["RSTART", "RLENGTH"] {
            for template in [
                "{ match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ match($0, /never-matches/); if (STATE) n++ } END { print n }",
                "{ if (match($0, /.+/)) { if (STATE) n++ } } END { print n }",
                "{ if (match($0, /.+/) && STATE) n++ } END { print n }",
                "{ if (match($0, /.+/) || STATE) n++ } END { print n }",
                "{ if (match($0, /.+/) ?? STATE) n++ } END { print n }",
                "{ if (match($0, /.+/) ? STATE : STATE) n++ } END { print n }",
                "{ if ($1) match($0, /a/); else match($0, /b/); if (STATE) n++ } END { print n }",
                "{ $1 ? match($0, /a/) : match($0, /b/); if (STATE) n++ } END { print n }",
                "{ if ($1 && match($0, /.+/) && STATE) n++ } END { print n }",
                "{ do { match($0, /.+/) } while (0); if (STATE) n++ } END { print n }",
                "{ do { match($0, /.+/) } while (STATE && 0); if (STATE) n++ } END { print n }",
                "{ do { n++ } while (match($0, /.+/) && 0); if (STATE) n++ } END { print n }",
                "{ while (match($0, /.+/) && 0) n++; if (STATE) n++ } END { print n }",
                "{ for (match($0, /.+/); 0;) n++; if (STATE) n++ } END { print n }",
                "{ for (; match($0, /.+/) && 0;) n++; if (STATE) n++ } END { print n }",
                "{ for (i = 0; i < 2; i++) { match($0, /.+/); if (STATE) n++ } } END { print n }",
                "{ for (i in 1..=2) { match($0, /.+/); if (STATE) n++ } } END { print n }",
                "{ match($0, /.+/); while (0) { continue }; if (STATE) n++ } END { print n }",
                "{ match($0, /.+/); do { break } while (0); if (STATE) n++ } END { print n }",
                "{ match($0, /.+/); switch ($1) { case 1: if (STATE) n++; break; default: n++ } } END { print n }",
                "{ match($0, /.+/); if (try STATE else 0) n++ } END { print n }",
                "{ if (substr($0, match($0, /.+/), STATE)) n++ } END { print n }",
                "{ $(STATE) = match($0, /./); n++ } END { print n }",
                "{ $(STATE) += match($0, /./); n++ } END { print n }",
                "{ match($0, /.+/) + STATE; n++ } END { print n }",
                "{ a[match($0, /./)] += (STATE > 0) } END { print length(a) }",
                "match($0, /.+/) { if (STATE) n++ } END { print n }",
                "{ match($0, /.+/) } STATE { n++ } END { print n }",
                "match($0, /.+/) { n++ } { if (STATE) n++ } END { print n }",
                "BEGIN { match(\"x\", /x/) } { if (STATE) n++ } END { print n }",
            ] {
                let prog = template.replace("STATE", name);
                assert!(safe(&prog, &[]), "{prog}");
            }
        }
    }

    #[test]
    fn previous_record_match_state_is_serial() {
        for name in ["RSTART", "RLENGTH"] {
            for template in [
                "{ if (STATE) n++; match($0, /.+/) } END { print n }",
                "{ match(substr($0, STATE), /.+/); n++ } END { print n }",
                "{ match($0, STATE ? /a/ : /b/); n++ } END { print n }",
                "{ if (substr($0, STATE, match($0, /.+/))) n++ } END { print n }",
                "{ STATE + match($0, /.+/); n++ } END { print n }",
                "{ $(match($0, /./)) = (STATE > 0); n++ } END { print n }",
                "{ $(match($0, /./)) += (STATE > 0); n++ } END { print n }",
                "{ a[STATE] += match($0, /./) } END { print length(a) }",
                "{ if ($1) match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ $1 && match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ $1 || match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ $1 ?? match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ $1 ? match($0, /.+/) : 0; if (STATE) n++ } END { print n }",
                "{ $1 ? 0 : match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ if ($1 ? match($0, /.+/) : STATE) n++ } END { print n }",
                "{ if (try match($0, /.+/) else STATE) n++ } END { print n }",
                "{ try match($0, /.+/) else 0; if (STATE) n++ } END { print n }",
                "{ while ($1) { match($0, /.+/); break }; if (STATE) n++ } END { print n }",
                "{ for (i = 0; i < 0; i++) match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ for (i = 0; i < 0; match($0, /.+/)) i++; if (STATE) n++ } END { print n }",
                "{ for (i = 0; i < 2; i++) { if (STATE) n++; match($0, /.+/) } } END { print n }",
                "{ for (i in 1..1) match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ for (i in a) match($0, /.+/); if (STATE) n++ } END { print n }",
                "{ do { if (STATE) n++; match($0, /.+/) } while (0) } END { print n }",
                "{ do { if ($1) break; match($0, /.+/) } while (0); if (STATE) n++ } END { print n }",
                "{ do { if ($1) continue; match($0, /.+/) } while (STATE && 0) } END { print n }",
                "{ for (i = 0; i < 2; i++) { if ($1) continue; match($0, /.+/) }; if (STATE) n++ } END { print n }",
                "{ switch ($1) { case 1: match($0, /.+/); break; default: n++ }; if (STATE) n++ } END { print n }",
                "{ if ($1) next; match($0, /.+/) } { if (STATE) n++ } END { print n }",
                "$1 { match($0, /.+/) } { if (STATE) n++ } END { print n }",
                "$1 && match($0, /.+/) { n++ } { if (STATE) n++ } END { print n }",
                "STATE { n++ } { match($0, /.+/) } END { print n }",
                "BEGIN { match(\"x\", /x/) } { if (STATE) n++; match($0, /.+/) } END { print n }",
                "{ match($0, /.+/); STATE = 1; n++ } END { print n }",
                "{ match($0, /.+/); n++ } END { print n, STATE }",
            ] {
                let prog = template.replace("STATE", name);
                let arena = super::Arena::default();
                let mut buf = Vec::new();
                let mut parsed = super::ast::Prog::from_stage(&arena, super::Stage::Main(()));
                super::parsing::syntax::ProgParser::new()
                    .parse(
                        &arena,
                        &mut buf,
                        &mut parsed,
                        super::lexer::Tokenizer::new(&prog),
                    )
                    .unwrap_or_else(|e| panic!("{prog}: {e:?}"));
                assert!(!safe(&prog, &[]), "{prog}");
            }
        }
    }

    #[test]
    fn order_or_effects_are_serial() {
        for prog in [
            // Output, input and other effects in the main loop.
            "{ print $1 }",
            "/ERROR/",
            "{ printf \"%s\\n\", $1 }",
            "{ s++ } NR % 1000 == 0 { print s }",
            "{ getline; s += length($1) } END { print s }",
            "{ \"date\" | getline d; s += length($1) } END { print s }",
            "{ system(\"true\"); s += length($1) } END { print s }",
            "{ s += length($1); if (s > 100) exit } END { print s }",
            "{ s += length(rand()) } END { print s }",
            "function g(x) { return x * 2 } { s += length(g($1)) } END { print s }",
            "/a/,/b/ { n++ } END { print n }",
            // A loop that may not run keeps the loop variable of an earlier record.
            "{ split(($1 == 1 ? \"a\" : \"\"), a); for (k in a) {}; if (k == 1) c++ } END { print c + 0 }",
            "{ split($1, a); for (k in a) n++; c += k == 1 } END { print c + 0 }",
            "{ for (i in 1..$1) {}; if (i == 1) c++ } END { print c + 0 }",
            "{ for (i in 1..1) {}; if (i == 0) c++ } END { print c + 0 }",
            "{ for (i in 3..=1) {}; c += i == 3 } END { print c + 0 }",
            // Reading `a[k]` adds the key to `a`: each worker sees only the keys of its records.
            "{ if (a[$1 % 2]) c++; if (length(a) == 2) n++ } END { print n + 0 }",
            "{ x = a[$1 % 2]; if (0 in a) n++ } END { print n + 0 }",
            "{ x = a[$1]; for (k in a) n++ } END { print n + 0 }",
            "{ x = a[$1] } length(a) > 2 { n++ } END { print n + 0 }",
            // Sums of fractions depend on the order of the additions.
            "{ s += $3 } END { print s }",
            "{ a[$2] += $3 } END { for (k in a) print k, a[k] }",
            "{ x = $3 * 2; s += x } END { print s }",
            "{ s += 0.5 } END { print s }",
            // Whole numbers of any magnitude: past 2^53, sums depend on the order too.
            "{ s += int($3) } END { print s }",
            "{ a[$2] += int($3) } END { for (k in a) print k, a[k] }",
            "{ for (i = 1; i <= NF; i++) s += int($i) } END { print s }",
            "{ x = int($3); s += x } END { print s }",
            "{ s += 2 * length($1) * length($2) * length($3) } END { print s }",
            "{ s += 10000000000 } END { print s }",
            "{ s += lshift(1, 40) } END { print s }",
            "{ s += $3 / 2 } END { print s }",
            "{ for (i = 1; i <= NF; i++) s += $i } END { print s }",
            "{ k = length($1); k = k / 2; s += k } END { print s }",
            "{ k = $1; sub(/a/, \"\", k); s += k } END { print s }",
            // Values that depend on the records before.
            "{ m = $1 > m ? $1 : m } END { print m }",
            "{ last = $1 } END { print last }",
            "{ if (s < 100) s += length($1) } END { print s }",
            "!seen[$1]++ { n++ } END { print n }",
            "{ if (!($1 in seen)) { seen[$1] = 1; n++ } } END { print n }",
            "{ a[$1] = $2 } END { for (k in a) print k, a[k] }",
            "{ if (prev != \"\") d += length($1 - prev); prev = $1 } END { print d }",
            "{ s += length(x); x = $1 } END { print s }",
            "{ x = $1 } { s += length(x) } END { print s }",
            "{ s *= $1 } END { print s }",
            "{ s = s + $1 } END { print s }",
            // Per-worker variables.
            "NR == 1 { h = $1 } { s += length($2) } END { print s }",
            "{ s += FNR } END { print s }",
            "{ c[FILENAME]++ } END { for (f in c) print f, c[f] }",
            // An initial value from BEGIN, `-v` or a function is added once per worker.
            "BEGIN { s = 10 } { s += length($1) } END { print s }",
            "function init() { s = 10 } BEGIN { init() } { s += length($1) } END { print s }",
            // The last record in END.
            "{ s += length($1) } END { print s, $0 }",
            "{ s += length($1) } END { print s, NF }",
            // Special variables and RS.
            "{ NF = 2; s += length($1) } END { print s }",
            "BEGIN { RS = \";\" } { s += length($1) } END { print s }",
            "BEGIN { getline h } { s += length($1) } END { print s }",
            "{ s += length($1) } PREPARE { v[PID] = s } END { for (p in v) t += v[p]; print t }",
            // `for (k in a)` in END over an array of the workers: another order than serially.
            "{ a[$2] += $3 > 500 } END { for (k in a) print k, a[k] }",
            "{ x = $1 % 7; c[x]++ } END { for (k in c) print k, c[k] }",
            "{ n[$4]++ } END { if (1) { for (k in n) print k, n[k] } }",
            "{ n[$4]++ } END { for (k in n) print k; PROCINFO[\"sorted_in\"] = \"\" }",
            // The order is set only after the walk, or not on every path to it.
            "{ a[$1]++ } END { for (k in a) print k, a[k]; PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" }",
            "BEGIN { if (x) PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { a[$1]++ } END { for (k in a) print k }",
            "{ a[$1]++ } END { for (i = 0; i < 2; i++) { for (k in a) print k; PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { a[$1]++ } END { delete PROCINFO[\"sorted_in\"]; for (k in a) print k }",
            "BEGIN { PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" } { a[$1]++ } END { PROCINFO[\"sorted_in\"] = x; for (k in a) print k }",
            // A function walks the array it is passed.
            "function show(arr, k) { for (k in arr) print k } { a[$1]++ } END { show(a); PROCINFO[\"sorted_in\"] = \"@ind_str_asc\" }",
            // Does not parse.
            "{ s += ",
        ] {
            assert!(!safe(prog, &[]), "{}", prog);
        }
        assert!(!safe("{ s += length($1) } END { print s }", &["s"]));
        assert!(safe("{ s += ($1 > k) } END { print s }", &["k"]));
    }
}
