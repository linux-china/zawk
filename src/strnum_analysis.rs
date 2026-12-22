//! A static analysis of which strings may be "strnums".
//!
//! In awk, strings that come from input (fields, getline, split, ARGV, ENVIRON, -v assignments)
//! compare numerically when they look like numbers, while other strings (constants, results of
//! concatenation and string functions) always compare as strings (see `runtime::compare`).
//! Comparisons with string operands are compiled to `CmpStr`/`CmpStrNum` instructions that assume
//! every string may be a strnum; this analysis finds the operands that cannot be, so that they are
//! compared as strings. This is what makes e.g. `$1 "" < $2 ""` compare as strings.
//!
//! "Strnum-ness" only flows through copies: assignments, phi nodes, array
//! stores and loads, global variables, slots, function arguments and returns, `min`/`max`, which
//! return one of their arguments, and `uniq`, which returns values of its array. Functions that
//! read or parse external text (`from_json`, `semver`, `words`, ...) produce strnums, as `split`
//! does. Any other operation produces a plain string. The analysis
//! is conservative where it is imprecise: numbers converted to strings are assumed to be strnums
//! (such values compare numerically when they look like numbers, as numbers do), and array keys
//! are plain strings, as in gawk.
use crate::builtins::Variable;
use crate::bytecode::Instr;
use crate::cfg::SmallVec;
use crate::common::NumTy;
use crate::compile::{HighLevel, Ty};
use crate::dataflow::{self, JoinSemiLattice, Key};

/// What a string may be: a strnum, or the uninitialized value (`Str::uninit`, which only flows
/// through copies too: it comes from missing array elements and unassigned variables).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Strnum {
    strnum: bool,
    uninit: bool,
}

impl Strnum {
    const NO: Strnum = Strnum {
        strnum: false,
        uninit: false,
    };
    const MAYBE: Strnum = Strnum {
        strnum: true,
        uninit: false,
    };
    const UNINIT: Strnum = Strnum {
        strnum: false,
        uninit: true,
    };
}

impl JoinSemiLattice for Strnum {
    type Func = ();
    fn bottom() -> Strnum {
        Strnum::NO
    }
    fn invoke(&mut self, other: &Strnum, (): &()) -> bool /* changed */ {
        let res = Strnum {
            strnum: self.strnum || other.strnum,
            uninit: self.uninit || other.uninit,
        };
        let changed = res != *self;
        *self = res;
        changed
    }
}

pub(crate) struct StrnumAnalysis {
    dfa: dataflow::Analysis<Strnum>,
    // The parameter registers of each function, indexed by function id.
    params: Vec<SmallVec<(NumTy, Ty)>>,
}

impl Default for StrnumAnalysis {
    fn default() -> StrnumAnalysis {
        let mut dfa = dataflow::Analysis::default();
        dfa.add_src(Key::VarVal(Variable::ARGV), Strnum::MAYBE);
        dfa.add_src(Key::VarVal(Variable::ENVIRON), Strnum::MAYBE);
        StrnumAnalysis {
            dfa,
            params: Vec::new(),
        }
    }
}

impl StrnumAnalysis {
    /// Mark a string register as possibly holding a strnum.
    pub(crate) fn add_source(&mut self, reg: NumTy, ty: Ty) {
        self.dfa.add_src(Key::Reg(reg, ty), Strnum::MAYBE);
    }

    /// Mark a string register as possibly holding the uninitialized value, e.g. a global
    /// variable that may not be assigned yet.
    pub(crate) fn add_uninit_source(&mut self, reg: NumTy) {
        self.dfa.add_src(Key::Reg(reg, Ty::Str), Strnum::UNINIT);
    }

    /// Set the parameter registers (and their types) of every function, indexed by function id.
    pub(crate) fn set_params(&mut self, params: Vec<SmallVec<(NumTy, Ty)>>) {
        self.params = params;
    }

    pub(crate) fn visit_hl(&mut self, cur_fn_id: NumTy, inst: &HighLevel) {
        use HighLevel::*;
        match inst {
            // Return values flow to the call and string arguments flow into the parameters.
            // Arrays are passed by reference, so the values of array arguments and parameters
            // flow both ways.
            Call {
                func_id,
                dst_reg,
                dst_ty,
                args,
            } => {
                self.dfa
                    .add_dep(Key::Reg(*dst_reg, *dst_ty), Key::Func(*func_id), ());
                dataflow::boilerplate::visit_array_results(inst, cur_fn_id, |dst, src| {
                    if let Some(src) = src {
                        self.dfa.add_dep(dst, src, ())
                    }
                });
                let params = &self.params[*func_id as usize];
                for (&(arg, arg_ty), &(param, ty)) in args.iter().zip(params.iter()) {
                    debug_assert_eq!(arg_ty, ty);
                    if ty == Ty::Str {
                        self.dfa.add_dep(Key::Reg(param, ty), Key::Reg(arg, ty), ());
                    } else if ty.is_array() && ty.val().ok() == Some(Ty::Str) {
                        self.dfa
                            .add_dep(Key::MapVal(param, ty), Key::MapVal(arg, ty), ());
                        self.dfa
                            .add_dep(Key::MapVal(arg, ty), Key::MapVal(param, ty), ());
                    }
                }
            }
            Ret(..) | Phi(..) => dataflow::boilerplate::visit_hl(inst, cur_fn_id, |dst, src| {
                if let Some(src) = src {
                    self.dfa.add_dep(dst, src, ())
                }
            }),
            DropIter(..) | Loc(_) => {}
        }
    }

    pub(crate) fn visit_ll(&mut self, inst: &Instr) {
        use crate::bytecode::Accum;
        use Instr::*;
        match inst {
            GetColumn(dst, _)
            | NextLine(dst, _, _)
            | NextLineStdin(dst)
            | IntToStr(dst, _)
            | FloatToStr(dst, _) => self.dfa.add_src(dst, Strnum::MAYBE),
            StoreConstStr(dst, s) if s.is_uninit() => self.dfa.add_src(dst, Strnum::UNINIT),
            SplitInt(_, _, map, _) => self.add_map_vals(map),
            SplitStr(_, _, map, _) => self.add_map_vals(map),
            SplitIntConst(_, _, map, _) => self.add_map_vals(map),
            SplitStrConst(_, _, map, _) => self.add_map_vals(map),
            SplitSeps {
                arr_ty,
                arr,
                seps_ty,
                seps,
                ..
            } => {
                self.dfa.add_src(Key::MapVal(*arr, *arr_ty), Strnum::MAYBE);
                self.dfa
                    .add_src(Key::MapVal(*seps, *seps_ty), Strnum::MAYBE);
            }
            MatchArrStr(_, _, _, map, _) => self.add_map_vals(map),
            // Functions that read external data (JSON, CSV, databases, key-value stores, files,
            // the environment, HTTP/S3, command output, parsed text) are treated like input, as
            // `split` and `getline` are: their results compare numerically when they look like
            // numbers.
            GetEnv(dst, _, _)
            | ReadAll(dst, _)
            | KvGet(dst, _, _)
            | S3Get(dst, _, _)
            | JsonGet(dst, _, _)
            | JsonValue(dst, _, _)
            | HtmlValue(dst, _, _)
            | XmlValue(dst, _, _) => self.dfa.add_src(dst, Strnum::MAYBE),
            // DataFrame cells come from the input (or from a table built from it): a handle or a
            // cell compares numerically when it looks like a number, as a field does.
            DfStr(_, dst, _) | DfFromArray(dst, _, _) => self.dfa.add_src(dst, Strnum::MAYBE),
            DfColumns(_, _, map) | DfCol(_, _, _, map) => self.add_map_vals(map),
            DfRow(_, _, _, map) | DfToMap(_, _, _, _, map) => self.add_map_vals(map),
            FromJson(map, _)
            | JsonFlatten(map, _)
            | Url(map, _)
            | Pairs(map, _, _, _)
            | Parse(map, _, _)
            | Grok(map, _, _, _)
            | ReadConfig(map, _)
            | HttpGet(map, _, _)
            | HttpPost(map, _, _, _)
            | RunCmd2(map, _) => self.add_map_vals(map),
            JsonQuery(map, _, _)
            | HtmlQuery(map, _, _)
            | XmlQuery(map, _, _)
            | FromCsv(map, _)
            | RegexParse(map, _, _)
            | SqliteQuery(map, _, _, _)
            | MysqlQuery(map, _, _, _)
            | PgQuery(map, _, _, _) => self.add_map_vals(map),
            // So are the parts of a text taken apart by a parsing function, as those of `split`.
            Record(map, _)
            | Message(map, _)
            | SemVer(map, _)
            | Path(map, _)
            | DataUrl(map, _)
            | Variant(map, _)
            | Dejwt(map, _, _) => self.add_map_vals(map),
            Tuple(map, _)
            | ParseArray(map, _)
            | Func(map, _)
            | Shlex(map, _)
            | Words(map, _)
            | Lines(map, _)
            | Chars(map, _) => self.add_map_vals(map),
            CmpStr { l, r, .. } => {
                self.dfa.add_query(l);
                self.dfa.add_query(r);
            }
            CmpStrNum { s, .. } => self.dfa.add_query(s),
            // The values of `src` flow into `dst`.
            Asort {
                src_ty,
                src,
                dst_ty,
                dst,
                ..
            } if src_ty.val().ok() == Some(Ty::Str) => {
                self.dfa.add_query(Key::MapVal(*src, *src_ty));
                self.dfa
                    .add_dep(Key::MapVal(*dst, *dst_ty), Key::MapVal(*src, *src_ty), ());
            }
            // The distinct values of `src`, unchanged.
            Uniq(dst, src, _) => {
                let (dst, dst_ty) = dst.reflect();
                let (src, src_ty) = src.reflect();
                self.dfa
                    .add_dep(Key::MapVal(dst, dst_ty), Key::MapVal(src, src_ty), ());
            }
            AwkStrtonum(_, s, _) | TypeOfString(_, s, _) | NotStr(_, s, _) => {
                self.dfa.add_query(s)
            }
            Printf { args, .. } | Sprintf { args, .. } => {
                for (reg, ty) in args.iter().cloned() {
                    if ty == Ty::Str {
                        self.dfa.add_query(Key::Reg(reg, ty));
                    }
                }
            }
            // A missing element is the uninitialized value.
            Lookup { map_ty, dst, .. } if map_ty.val().ok() == Some(Ty::Str) => {
                self.dfa.add_src(Key::Reg(*dst, Ty::Str), Strnum::UNINIT);
                dataflow::boilerplate::visit_ll(inst, |dst, src| {
                    if let Some(src) = src {
                        self.dfa.add_dep(dst, src, ())
                    }
                })
            }
            // The result is one of the arguments, unchanged, so it may be a strnum if any of them
            // may.
            Min(dst, args) | Max(dst, args) => {
                for arg in args {
                    self.dfa.add_dep(dst, arg, ());
                }
            }
            // Copies.
            Mov(..)
            | Lookup { .. }
            | Store { .. }
            | LoadVarStr(..)
            | StoreVarStr(..)
            | LoadVarIntMap(..)
            | StoreVarIntMap(..)
            | LoadVarStrMap(..)
            | StoreVarStrMap(..)
            | LoadVarStrStrMap(..)
            | StoreVarStrStrMap(..)
            | LoadSlot { .. }
            | StoreSlot { .. } => dataflow::boilerplate::visit_ll(inst, |dst, src| {
                if let Some(src) = src {
                    self.dfa.add_dep(dst, src, ())
                }
            }),
            _ => {}
        }
    }

    fn add_map_vals<T>(&mut self, map: &crate::bytecode::Reg<T>)
    where
        crate::bytecode::Reg<T>: crate::bytecode::Accum,
    {
        use crate::bytecode::Accum;
        let (reg, ty) = map.reflect();
        self.dfa.add_src(Key::MapVal(reg, ty), Strnum::MAYBE);
    }

    /// Whether the string register `reg` may hold a strnum. `reg` must have been queried, i.e. be
    /// an operand of a `CmpStr`, `CmpStrNum`, `AwkStrtonum`, `TypeOfString` or `NotStr` instruction, or a string
    /// argument of a `Printf` or `Sprintf` instruction, visited by `visit_ll`.
    pub(crate) fn may_be_strnum(&mut self, reg: NumTy) -> bool {
        self.dfa.query(Key::Reg(reg, Ty::Str)).strnum
    }

    /// Whether the string register `reg` may hold the uninitialized value. `reg` must have been
    /// queried, as for `may_be_strnum`.
    pub(crate) fn may_be_uninit(&mut self, reg: NumTy) -> bool {
        self.dfa.query(Key::Reg(reg, Ty::Str)).uninit
    }

    /// Whether the string-valued array `map` may hold strnums. `map` must be the source of an
    /// `Asort` instruction visited by `visit_ll`.
    pub(crate) fn map_may_have_strnums(&mut self, map: NumTy, ty: Ty) -> bool {
        self.dfa.query(Key::MapVal(map, ty)).strnum
    }
}
