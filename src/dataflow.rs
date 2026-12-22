//! A common library for constructing dataflow analyses on frawk programs.
use crate::builtins::Variable;
use crate::bytecode::{Accum, Instr, Reg};
use crate::common::{Graph, NodeIx, NumTy, WorkList};
use crate::compile::{HighLevel, Ty};

use hashbrown::{HashMap, HashSet};
use petgraph::{
    Direction,
    visit::{Dfs, EdgeRef},
};

use std::convert::TryFrom;
use std::hash::Hash;
use std::mem;

/// A trait used for implementing Join Semilattices with a type for custom (monotone) binary
/// functions. We assume that Func::default() is the "join" operation on the Semilattice.
pub trait JoinSemiLattice {
    type Func: Default;
    fn bottom() -> Self;
    // invoke(other, &Default::default()) ~ *self = join(self, other);
    fn invoke(&mut self, other: &Self, f: &Self::Func) -> bool /* changed */;
}

pub(crate) struct Analysis<J: JoinSemiLattice, K = Key> {
    sentinel: NodeIx,
    nodes: HashMap<K, NodeIx>,
    graph: Graph<J, J::Func>,
    queries: HashSet<NodeIx>,
    solved: bool,
}

impl<K, J: JoinSemiLattice> Default for Analysis<J, K> {
    fn default() -> Analysis<J, K> {
        let mut res = Analysis {
            sentinel: Default::default(),
            nodes: Default::default(),
            graph: Default::default(),
            queries: Default::default(),
            solved: false,
        };
        res.sentinel = res.graph.add_node(J::bottom());
        res
    }
}

impl<K: Eq + Hash, J: JoinSemiLattice> Analysis<J, K> {
    pub(crate) fn add_src(&mut self, k: impl Into<K>, mut v: J) {
        let ix = self.get_node(k);
        let weight = self.graph.node_weight_mut(ix).unwrap();
        v.invoke(weight, &Default::default());
        *weight = v;
    }
    pub(crate) fn add_dep(&mut self, dst: impl Into<K>, src: impl Into<K>, edge: J::Func) {
        // We add dependencies in reverse order, so we can dfs for relevant nodes later on
        let dst_ix = self.get_node(dst);
        let src_ix = self.get_node(src);
        self.graph.add_edge(dst_ix, src_ix, edge);
    }
    fn get_node(&mut self, k: impl Into<K>) -> NodeIx {
        let graph = &mut self.graph;
        *self
            .nodes
            .entry(k.into())
            .or_insert_with(|| graph.add_node(J::bottom()))
    }
    pub(crate) fn add_query(&mut self, k: impl Into<K>) {
        let ix = self.get_node(k);
        self.queries.insert(ix);
    }

    /// Call "solve" ahead of time to get a stable value here.
    pub(crate) fn query(&mut self, k: impl Into<K>) -> &J {
        self.solve();
        let ix = self.get_node(k);
        assert!(self.queries.contains(&ix));
        self.graph.node_weight(ix).unwrap()
    }

    /// Solves the constraints, then returns the join of all the queries.
    pub(crate) fn root(&mut self) -> &J {
        self.solve();
        self.graph.node_weight(self.sentinel).unwrap()
    }
    fn populate(&mut self, wl: &mut WorkList<NodeIx>) {
        let sentinel = self.sentinel;
        for node in self.queries.iter().cloned() {
            self.graph.add_edge(sentinel, node, Default::default());
        }
        let mut dfs = Dfs::new(&self.graph, sentinel);
        while let Some(ix) = dfs.next(&self.graph) {
            wl.insert(ix);
        }
    }
    fn solve(&mut self) {
        if self.solved {
            return;
        }
        self.solved = true;
        let mut wl = WorkList::default();
        self.populate(&mut wl);
        while let Some(n) = wl.pop() {
            let mut start = mem::replace(self.graph.node_weight_mut(n).unwrap(), J::bottom());
            let mut changed = false;
            for edge in self.graph.edges_directed(n, Direction::Outgoing) {
                let neigh = edge.target();
                let func = edge.weight();
                changed |= start.invoke(self.graph.node_weight(neigh).unwrap(), func);
            }
            mem::swap(&mut start, self.graph.node_weight_mut(n).unwrap());
            if !changed {
                continue;
            }
            for neigh in self.graph.neighbors_directed(n, Direction::Incoming) {
                wl.insert(neigh)
            }
        }
    }
}

#[derive(Eq, PartialEq, Hash, Clone, Copy, Debug)]
#[allow(clippy::enum_variant_names)]
// "Key" as an enum variant refers to "key for an array value" whereas "Key" as the datatype name
// refers to "Key" key associated with the value of a dataflow analysis (e.g. some particular
// lattice).
pub(crate) enum Key {
    Reg(NumTy, Ty),
    MapKey(NumTy, Ty),
    MapVal(NumTy, Ty),
    Rng,
    Var(Variable),
    VarKey(Variable),
    VarVal(Variable),
    Slot(NumTy, Ty),
    Func(NumTy),
    // The keys and values of the array returned by a function.
    FuncKey(NumTy),
    FuncVal(NumTy),
}

impl<T> From<&Reg<T>> for Key
where
    Reg<T>: Accum,
{
    fn from(r: &Reg<T>) -> Key {
        let (reg, ty) = r.reflect();
        Key::Reg(reg, ty)
    }
}

// TODO: loads/stores _of maps_ need to be bidirectional, because maps are referencey.
// TODO: wire into string constants

pub(crate) mod boilerplate {
    //! Some utility functions for discovering reads and writes in various parts of the IR.
    //! TODO: more precise tracking of function arguments.
    use super::*;

    pub(crate) fn visit_hl(
        inst: &HighLevel,
        cur_fn_id: NumTy,
        mut f: impl FnMut(/*dst*/ Key, /*src*/ Option<Key>),
    ) {
        use HighLevel::*;
        match inst {
            Call {
                func_id,
                dst_reg,
                dst_ty,
                args,
            } => {
                let dst_key = Key::Reg(*dst_reg, *dst_ty);
                f(dst_key, Some(Key::Func(*func_id)));
                for (reg, ty) in args.iter().cloned() {
                    f(dst_key, Some(Key::Reg(reg, ty)));
                }
            }
            Ret(reg, ty) => {
                f(Key::Func(cur_fn_id), Some(Key::Reg(*reg, *ty)));
            }
            Phi(reg, ty, preds) => {
                for (_, pred_reg) in preds.iter() {
                    f(Key::Reg(*reg, *ty), Some(Key::Reg(*pred_reg, *ty)));
                }
            }
            DropIter(..) | Loc(_) => {}
        }
        visit_array_results(inst, cur_fn_id, f);
    }

    /// The flow of the keys and values of arrays returned by functions, or joined by a phi node
    /// (`c ? a : b`): they are references, so keys and values are shared both ways, as in a `Mov`.
    pub(crate) fn visit_array_results(
        inst: &HighLevel,
        cur_fn_id: NumTy,
        mut f: impl FnMut(/*dst*/ Key, /*src*/ Option<Key>),
    ) {
        use HighLevel::*;
        let mut share = |(k1, v1): (Key, Key), (k2, v2): (Key, Key)| {
            for (x, y) in [(k1, k2), (v1, v2)] {
                f(x, Some(y));
                f(y, Some(x));
            }
        };
        let array = |reg: NumTy, ty: Ty| (Key::MapKey(reg, ty), Key::MapVal(reg, ty));
        let result = |func: NumTy| (Key::FuncKey(func), Key::FuncVal(func));
        match inst {
            Call {
                func_id,
                dst_reg,
                dst_ty,
                ..
            } if dst_ty.is_array() => share(array(*dst_reg, *dst_ty), result(*func_id)),
            Ret(reg, ty) if ty.is_array() => share(result(cur_fn_id), array(*reg, *ty)),
            Phi(reg, ty, preds) if ty.is_array() => {
                for (_, pred_reg) in preds.iter() {
                    share(array(*reg, *ty), array(*pred_reg, *ty));
                }
            }
            _ => {}
        }
    }

    /// The flow of a call's arguments into the parameters of the function (`params`, the
    /// parameter registers of each function): scalars flow into the parameters, and arrays,
    /// passed by reference, share their keys and values both ways.
    pub(crate) fn visit_call_params(
        inst: &HighLevel,
        params: &[crate::cfg::SmallVec<(NumTy, Ty)>],
        mut f: impl FnMut(/*dst*/ Key, /*src*/ Key),
    ) {
        if let HighLevel::Call { func_id, args, .. } = inst {
            for (&(arg, arg_ty), &(param, ty)) in args.iter().zip(params[*func_id as usize].iter())
            {
                debug_assert_eq!(arg_ty, ty);
                if ty.is_array() {
                    for key in [Key::MapKey, Key::MapVal] {
                        f(key(param, ty), key(arg, ty));
                        f(key(arg, ty), key(param, ty));
                    }
                } else {
                    f(Key::Reg(param, ty), Key::Reg(arg, ty));
                }
            }
        }
    }

    pub(crate) fn visit_ll(inst: &Instr, mut f: impl FnMut(/*dst*/ Key, /*src*/ Option<Key>)) {
        use Instr::*;
        match inst {
            StoreConstStr(dst, _) => f(dst.into(), None),
            StoreConstInt(dst, _) => f(dst.into(), None),
            StoreConstFloat(dst, _) => f(dst.into(), None),

            IntToStr(dst, src) => f(dst.into(), Some(src.into())),
            Uuid(dst, version) => f(dst.into(), Some(version.into())),
            SnowFlake(dst, machine_id) => f(dst.into(), Some(machine_id.into())),
            Ulid(dst) => f(dst.into(), None),
            Tsid(dst) => f(dst.into(), None),
            Whoami(dst) => f(dst.into(), None),
            Version(dst) => f(dst.into(), None),
            Os(dst) => f(dst.into(), None),
            OsFamily(dst) => f(dst.into(), None),
            Arch(dst) => f(dst.into(), None),
            Pwd(dst) => f(dst.into(), None),
            UserHome(dst) => f(dst.into(), None),
            GetEnv(dst, name, default_value) => {
                f(dst.into(), Some(name.into()));
                f(dst.into(), Some(default_value.into()));
            }
            LocalIp(dst) => f(dst.into(), None),
            Systime(dst) | SystimeMs(dst) => f(dst.into(), None),
            Text(_, dst, a, b, c) => {
                f(dst.into(), Some(a.into()));
                f(dst.into(), Some(b.into()));
                f(dst.into(), Some(c.into()));
            }
            Ord(dst, s) => f(dst.into(), Some(s.into())),
            Bar(dst, x, min, max, width) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(min.into()));
                f(dst.into(), Some(max.into()));
                f(dst.into(), Some(width.into()));
            }
            Exiting(dst) => f(dst.into(), None),
            TryScope(dst, _) => f(dst.into(), None),
            Encode(dst, format, text) => {
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(text.into()));
            }
            Decode(dst, format, text) => {
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(text.into()));
            }
            Digest(dst, algorithm, text) => {
                f(dst.into(), Some(algorithm.into()));
                f(dst.into(), Some(text.into()));
            }
            Escape(dst, format, text) => {
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(text.into()));
            }
            Color(dst, spec, text) => {
                f(dst.into(), Some(spec.into()));
                f(dst.into(), Some(text.into()));
            }
            Hmac(dst, algorithm, key, text) => {
                f(dst.into(), Some(algorithm.into()));
                f(dst.into(), Some(key.into()));
                f(dst.into(), Some(text.into()));
            }
            Jwt(dst, algorithm, key, payload) => {
                f(dst.into(), Some(algorithm.into()));
                f(dst.into(), Some(key.into()));
                f(dst.into(), Some(payload.into()));
            }
            Dejwt(dst, key, token) => {
                f(dst.into(), Some(key.into()));
                f(dst.into(), Some(token.into()));
            }
            Encrypt(dst, mode,plain_text, key) => {
                f(dst.into(), Some(mode.into()));
                f(dst.into(), Some(plain_text.into()));
                f(dst.into(), Some(key.into()));
            }
            Decrypt(dst, mode,encrypted_text, key) => {
                f(dst.into(), Some(mode.into()));
                f(dst.into(), Some(encrypted_text.into()));
                f(dst.into(), Some(key.into()));
            }
            Strftime(dst, format, timestamp, flags, tz) => {
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(timestamp.into()));
                f(dst.into(), Some(flags.into()));
                f(dst.into(), Some(tz.into()));
            }
            Mktime(dst, date_time_text, utc, timezone) => {
                f(dst.into(), Some(date_time_text.into()));
                f(dst.into(), Some(utc.into()));
                f(dst.into(), Some(timezone.into()));
            }
            Duration(dst, expr) => {
                f(dst.into(), Some(expr.into()));
            }
            Strptime(dst, text, format, timezone) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(timezone.into()));
            }
            UuidExtractTimestamp(dst, id, epoch_ms) => {
                f(dst.into(), Some(id.into()));
                f(dst.into(), Some(epoch_ms.into()));
            }
            DateAdd(dst, timestamp, n, unit) => {
                f(dst.into(), Some(timestamp.into()));
                f(dst.into(), Some(n.into()));
                f(dst.into(), Some(unit.into()));
            }
            DateAddStr(dst, date_time_text, n, unit) => {
                f(dst.into(), Some(date_time_text.into()));
                f(dst.into(), Some(n.into()));
                f(dst.into(), Some(unit.into()));
            }
            DateDiff(dst, unit, start, end) => {
                f(dst.into(), Some(unit.into()));
                f(dst.into(), Some(start.into()));
                f(dst.into(), Some(end.into()));
            }
            DateDiffStr(dst, unit, start, end) => {
                f(dst.into(), Some(unit.into()));
                f(dst.into(), Some(start.into()));
                f(dst.into(), Some(end.into()));
            }
            DateTrunc(dst, unit, timestamp) => {
                f(dst.into(), Some(unit.into()));
                f(dst.into(), Some(timestamp.into()));
            }
            DateTruncStr(dst, unit, date_time_text) => {
                f(dst.into(), Some(unit.into()));
                f(dst.into(), Some(date_time_text.into()));
            }
            ToIso8601(dst, timestamp) => f(dst.into(), Some(timestamp.into())),
            ToIso8601Str(dst, date_time_text) => f(dst.into(), Some(date_time_text.into())),
            MkBool(dst, text) => f(dst.into(), Some(text.into())),
            MkPassword(dst, len) => f(dst.into(), Some(len.into())),
            Fend(dst, src) => f(dst.into(), Some(src.into())),
            Decimal(_, dst, a, b, c, d) => {
                f(dst.into(), Some(a.into()));
                f(dst.into(), Some(b.into()));
                f(dst.into(), Some(c.into()));
                f(dst.into(), Some(d.into()));
            }
            DecCmp(dst, a, b) => {
                f(dst.into(), Some(a.into()));
                f(dst.into(), Some(b.into()));
            }
            MapStrIntEval(dst, formula, context) => {
                f(dst.into(), Some(formula.into()));
                f(dst.into(), Some(context.into()));
            },
            MapStrFloatEval(dst, formula, context) => {
                f(dst.into(), Some(formula.into()));
                f(dst.into(), Some(context.into()));
            },
            MapStrStrEval(dst, formula, context) => {
                f(dst.into(), Some(formula.into()));
                f(dst.into(), Some(context.into()));
            },
            Eval(dst, formula) => {
                f(dst.into(), Some(formula.into()));
            },
            Url(dst, src) => f(dst.into(), Some(src.into())),
            Pairs(dst, src, pair_sep, kv_sep) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(pair_sep.into()));
                f(dst.into(), Some(kv_sep.into()));
            }
            Grok(dst, text, pattern, defs) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(pattern.into()));
                f(dst.into(), Some(defs.into()));
            }
            Record(dst, src) => {
                f(dst.into(), Some(src.into()));
            }
            Message(dst, src) => {
                f(dst.into(), Some(src.into()));
            }
            SemVer(dst, src) => f(dst.into(), Some(src.into())),
            Path(dst, src) => f(dst.into(), Some(src.into())),
            DataUrl(dst, src) => f(dst.into(), Some(src.into())),
            DateTime(dst, timestamp) => f(dst.into(), Some(timestamp.into())),
            Shlex(dst, text) => f(dst.into(), Some(text.into())),
            Tuple(dst, text) => f(dst.into(), Some(text.into())),
            Flags(dst, text) => f(dst.into(), Some(text.into())),
            ParseArray(dst, text) => f(dst.into(), Some(text.into())),
            Hex2Rgb(dst, text) => f(dst.into(), Some(text.into())),
            Rgb2Hex(dst, red, green, blue) => {
                f(dst.into(), Some(red.into()));
                f(dst.into(), Some(green.into()));
                f(dst.into(), Some(blue.into()));
            }
            Variant(dst, text) => f(dst.into(), Some(text.into())),
            Func(dst, text) => f(dst.into(), Some(text.into())),
            FromJson(dst, src) | JsonFlatten(dst, src) => f(dst.into(), Some(src.into())),
            MapIntIntToStrs(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntFloatToStrs(dst, arr) => f(dst.into(), Some(arr.into())),
            MapStrIntToStrs(dst, arr) => f(dst.into(), Some(arr.into())),
            MapStrFloatToStrs(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntIntToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntFloatToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntStrToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            MapStrIntToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            MapStrFloatToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            MapStrStrToJson(dst, arr) => f(dst.into(), Some(arr.into())),
            StrToJson(dst, text) => f(dst.into(), Some(text.into())),
            IntToJson(dst, num) => f(dst.into(), Some(num.into())),
            FloatToJson(dst, num) => f(dst.into(), Some(num.into())),
            NullToJson(_dst) => {},
            JsonValue(dst, json_text, json_path) => {
                f(dst.into(), Some(json_text.into()));
                f(dst.into(), Some(json_path.into()));
            }
            JsonHas(dst, json_text, key) => {
                f(dst.into(), Some(json_text.into()));
                f(dst.into(), Some(key.into()));
            }
            JsonGet(dst, json_text, key) | JsonDel(dst, json_text, key) => {
                f(dst.into(), Some(json_text.into()));
                f(dst.into(), Some(key.into()));
            }
            JsonSet(dst, json_text, key, value) => {
                f(dst.into(), Some(json_text.into()));
                f(dst.into(), Some(key.into()));
                f(dst.into(), Some(value.into()));
            }
            JsonQuery(dst, json_text, json_path) => {
                f(dst.into(), Some(json_text.into()));
                f(dst.into(), Some(json_path.into()));
            }
            HtmlValue(dst, html_text, selector) => {
                f(dst.into(), Some(html_text.into()));
                f(dst.into(), Some(selector.into()));
            }
            HtmlQuery(dst, html_text, selector) => {
                f(dst.into(), Some(html_text.into()));
                f(dst.into(), Some(selector.into()));
            }
            XmlValue(dst, xml_text, xpath) => {
                f(dst.into(), Some(xml_text.into()));
                f(dst.into(), Some(xpath.into()));
            }
            XmlQuery(dst, xml_text, xpath) => {
                f(dst.into(), Some(xml_text.into()));
                f(dst.into(), Some(xpath.into()));
            }
            DumpMapIntInt(_arr) => {},
            DumpMapIntFloat(_arr) => {},
            DumpMapIntStr(_arr) => {},
            DumpMapStrInt(_arr) => {},
            DumpMapStrFloat(_arr) => {},
            DumpMapStrStr(_arr) => {},
            DumpStr(_text) => {},
            DumpInt(_num) => {},
            DumpFloat(_num) => {},
            DumpNull() => {}
            MapIntIntJoin(dst, arr, sep) => {
                f(dst.into(), Some(arr.into()));
                f(dst.into(), Some(sep.into()));
            }
            MapIntFloatJoin(dst, arr, sep) => {
                f(dst.into(), Some(arr.into()));
                f(dst.into(), Some(sep.into()));
            },
            MapIntStrJoin(dst, arr, sep) => {
                f(dst.into(), Some(arr.into()));
                f(dst.into(), Some(sep.into()));
            },
            MapIntIntMax(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntFloatMax(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntIntMin(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntFloatMin(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntIntSum(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntFloatSum(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            MapIntFloatMean(dst, arr) => {
                f(dst.into(), Some(arr.into()));
            }
            FromCsv(dst, src) => f(dst.into(), Some(src.into())),
            MapIntIntToCsv(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntFloatToCsv(dst, arr) => f(dst.into(), Some(arr.into())),
            MapIntStrToCsv(dst, arr) => f(dst.into(), Some(arr.into())),
            Trim(dst, src, pat) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(pat.into()));
            }
            Truncate(dst, src, len, place_holder) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(len.into()));
                f(dst.into(), Some(place_holder.into()));
            }
            Parse(dst, text, template) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(template.into()));
            }
            RegexParse(dst, text, template) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(template.into()));
            }
            Strtonum(dst, text) | AwkStrtonum(dst, text, _) => {
                f(dst.into(), Some(text.into()));
            }
            StartsWith(dst, text, prefix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(prefix.into()));
            }
            EndsWith(dst, text, suffix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(suffix.into()));
            }
            TextContains(dst, text, child) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(child.into()));
            }
            EqIgnoreCase(dst, left, right) => {
                f(dst.into(), Some(left.into()));
                f(dst.into(), Some(right.into()));
            }
            FormatBytes(dst, size) => {
                f(dst.into(), Some(size.into()));
            }
            ToBytes(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            Capitalize(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            UnCapitalize(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            CamelCase(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            KebabCase(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            SnakeCase(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            TitleCase(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            PascalCase(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            Figlet(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            PadLeft(dst, text, len, pad) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(len.into()));
                f(dst.into(), Some(pad.into()));
            }
            PadRight(dst, text, len, pad) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(len.into()));
                f(dst.into(), Some(pad.into()));
            }
            PadBoth(dst, text, len, pad) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(len.into()));
                f(dst.into(), Some(pad.into()));
            }
            StrCmp(dst, text1, text2) => {
                f(dst.into(), Some(text1.into()));
                f(dst.into(), Some(text2.into()));
            }
            Similar(dst, text1, text2) => {
                f(dst.into(), Some(text1.into()));
                f(dst.into(), Some(text2.into()));
            }
            Mask(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            Repeat(dst, text, n) | Wrap(dst, text, n) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(n.into()));
            }
            DefaultIfEmpty(dst, text, default_value) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(default_value.into()));
            }
            AppendIfMissing(dst, text, suffix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(suffix.into()));
            }
            PrependIfMissing(dst, text, prefix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(prefix.into()));
            }
            RemoveIfBegin(dst, text, prefix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(prefix.into()));
            }
            RemoveIfEnd(dst, text, suffix) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(suffix.into()));
            }
            Quote(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            DoubleQuote(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            Words(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            Lines(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            HttpGet(dst, url, headers) => {
                f(dst.into(), Some(url.into()));
                f(dst.into(), Some(headers.into()));
            }
            HttpPost(dst, url, body, headers) => {
                f(dst.into(), Some(url.into()));
                f(dst.into(), Some(body.into()));
                f(dst.into(), Some(headers.into()));
            }
            SendMail(_from, _to, _subject, _body, _url) => {
            }
            S3Get(dst, bucket, object_name) => {
                f(dst.into(), Some(bucket.into()));
                f(dst.into(), Some(object_name.into()));
            }
            S3Put(dst, bucket, object_name, body) => {
                f(dst.into(), Some(bucket.into()));
                f(dst.into(), Some(object_name.into()));
                f(dst.into(), Some(body.into()));
            }
            KvGet(dst, namespace, key) => {
                f(dst.into(), Some(namespace.into()));
                f(dst.into(), Some(key.into()));
            }
            KvPut( _namespace, _key, _value) => {
            }
            KvDelete( _namespace, _key) => {
            }
            KvClear( _namespace) => {
            }
            ReadAll(dst, path) => {
                f(dst.into(), Some(path.into()));
            }
            WriteAll( _path, _content) => {
            }
            ReadConfig(dst, path) => {
                f(dst.into(), Some(path.into()));
            }
            LogDebug( _message) => {
            }
            LogInfo( _message) => {
            }
            LogWarn( _message) => {
            }
            LogError( _message) => {
            }
            SqliteQuery(dst, db_path, sql, params) => {
                f(dst.into(), Some(db_path.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            SqliteExecute(dst, db_path, sql, params) => {
                f(dst.into(), Some(db_path.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            MysqlQuery(dst, db_url, sql, params) => {
                f(dst.into(), Some(db_url.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            MysqlExecute(dst, db_url, sql, params) => {
                f(dst.into(), Some(db_url.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            PgQuery(dst, db_url, sql, params) => {
                f(dst.into(), Some(db_url.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            PgExecute(dst, db_url, sql, params) => {
                f(dst.into(), Some(db_url.into()));
                f(dst.into(), Some(sql.into()));
                f(dst.into(), Some(params.into()));
            }
            Publish( _namespace, _body) => {
            }
            BloomFilterInsert( _item, _group) => {
            }
            BloomFilterContains(dst, item, group) => {
                f(dst.into(), Some(item.into()));
                f(dst.into(), Some(group.into()));
            }
            BloomFilterContainsWithInsert(dst, item, group) => {
                f(dst.into(), Some(item.into()));
                f(dst.into(), Some(group.into()));
            }
            Jev(dst, record, instructions, threshold) => {
                f(dst.into(), Some(record.into()));
                f(dst.into(), Some(instructions.into()));
                f(dst.into(), Some(threshold.into()));
            }
            JevProb(dst, record, instructions) => {
                f(dst.into(), Some(record.into()));
                f(dst.into(), Some(instructions.into()));
            }
            JevChoice(dst, record, instructions, options) => {
                f(dst.into(), Some(record.into()));
                f(dst.into(), Some(instructions.into()));
                f(dst.into(), Some(options.into()));
            }
            JevScore(dst, record, instructions, levels) => {
                f(dst.into(), Some(record.into()));
                f(dst.into(), Some(instructions.into()));
                f(dst.into(), Some(levels.into()));
            }
            Fake(dst, data, locale) => {
                f(dst.into(), Some(data.into()));
                f(dst.into(), Some(locale.into()));
            }
            Max(dst, args) | Min(dst, args) => {
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            MinMaxInt(dst, args, _) => {
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            MinMaxFloat(dst, args, _) => {
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            RowHash(dst, args) => {
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            Bucket(dst, x, edges) => {
                f(dst.into(), Some(x.into()));
                for e in edges {
                    f(dst.into(), Some(e.into()));
                }
            }
            DfStr(_, dst, args) => {
                f(dst.into(), None);
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            DfInt(_, dst, args) => {
                f(dst.into(), None);
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            DfColumns(dst, d, arr) => {
                f(dst.into(), Some(d.into()));
                let (arr_reg, arr_ty) = arr.reflect();
                f(Key::MapKey(arr_reg, arr_ty), None);
                f(Key::MapVal(arr_reg, arr_ty), Some(d.into()));
            }
            DfCol(dst, d, col, arr) => {
                f(dst.into(), Some(d.into()));
                f(dst.into(), Some(col.into()));
                let (arr_reg, arr_ty) = arr.reflect();
                f(Key::MapKey(arr_reg, arr_ty), None);
                f(Key::MapVal(arr_reg, arr_ty), Some(d.into()));
                f(Key::MapVal(arr_reg, arr_ty), Some(col.into()));
            }
            DfRow(dst, d, row, arr) => {
                f(dst.into(), Some(d.into()));
                f(dst.into(), Some(row.into()));
                let (arr_reg, arr_ty) = arr.reflect();
                f(Key::MapKey(arr_reg, arr_ty), None);
                f(Key::MapVal(arr_reg, arr_ty), Some(d.into()));
                f(Key::MapVal(arr_reg, arr_ty), Some(row.into()));
            }
            DfToMap(dst, d, key, val, arr) => {
                f(dst.into(), Some(d.into()));
                f(dst.into(), Some(key.into()));
                f(dst.into(), Some(val.into()));
                let (arr_reg, arr_ty) = arr.reflect();
                f(Key::MapKey(arr_reg, arr_ty), None);
                f(Key::MapVal(arr_reg, arr_ty), Some(d.into()));
            }
            DfFromArray(dst, arr, names) => {
                f(dst.into(), Some(arr.into()));
                f(dst.into(), Some(names.into()));
            }
            Seq(dst, start, step, end) => {
                f(dst.into(), Some(start.into()));
                f(dst.into(), Some(step.into()));
                f(dst.into(), Some(end.into()));
            }
            Uniq(dst, src, param) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(param.into()));
            }
            UniqInt(dst, src, param) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(param.into()));
            }
            UniqFloat(dst, src, param) => {
                f(dst.into(), Some(src.into()));
                f(dst.into(), Some(param.into()));
            }
            TypeOfArray(_dst) => {
            }
            TypeOfNumber(_dst) => {
            }
            TypeOfString(dst, src, _) => f(dst.into(), Some(src.into())),
            TypeOfUnassigned(_dst) => {
            }
            IsArrayTrue(_dst) => {
            }
            IsArrayFalse(_dst) => {
            }
            IsIntTrue(_dst) => {
            }
            IsIntFalse(_dst) => {
            }
            IsStrInt(dst, text)  => f(dst.into(), Some(text.into())),
            IsNumTrue(_dst) => {
            }
            IsNumFalse(_dst) => {
            }
            IsStrNum(dst, text)  => f(dst.into(), Some(text.into())),
            IsFormat(dst, format, text) => {
                f(dst.into(), Some(format.into()));
                f(dst.into(), Some(text.into()));
            }
            IsNull(dst, text) => f(dst.into(), Some(text.into())),
            IntToFloat(dst, src) => f(dst.into(), Some(src.into())),
            FloatToStr(dst, src) | FloatToStrOfmt(dst, src) | FloatToStrExact(dst, src) => f(dst.into(), Some(src.into())),
            FloatToInt(dst, src) | FloatToBits(dst, src) => f(dst.into(), Some(src.into())),
            StrToFloat(dst, src) => f(dst.into(), Some(src.into())),
            Strlen(dst, s) => f(dst.into(), Some(s.into())),
            LenStr(dst, src) | StrToInt(dst, src) | HexStrToInt(dst, src) => f(dst.into(), Some(src.into())),

            Mov(ty, dst, src) => if !ty.is_array() {
                f(Key::Reg(*dst, *ty), Some(Key::Reg(*src, *ty)))
            } else {
                f(Key::MapKey(*dst, *ty), Some(Key::MapKey(*src, *ty)));
                f(Key::MapVal(*dst, *ty), Some(Key::MapVal(*src, *ty)));
                f(Key::MapKey(*src, *ty), Some(Key::MapKey(*dst, *ty)));
                f(Key::MapVal(*src, *ty), Some(Key::MapVal(*dst, *ty)));
            },
            AddInt(dst, x, y)
            | MulInt(dst, x, y)
            | MinusInt(dst, x, y)
            | ModInt(dst, x, y)
            | Int2(_, dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            AddFloat(dst, x, y)
            | MulFloat(dst, x, y)
            | MinusFloat(dst, x, y)
            | ModFloat(dst, x, y)
            | Div(dst, x, y)
            | Pow(dst, x, y)
            | Float2(_, dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            Not(dst, src) | NegInt(dst, src) | Int1(_, dst, src) => f(dst.into(), Some(src.into())),
            NegFloat(dst, src) | Float1(_, dst, src) => f(dst.into(), Some(src.into())),
            NotStr(dst, src, _) => f(dst.into(), Some(src.into())),
            Rand(dst) => f(dst.into(), Some(Key::Rng)),
            Srand(old, new) => {
                f(old.into(), Some(Key::Rng));
                f(Key::Rng, Some(new.into()));
            }
            ReseedRng(new) => f(Key::Rng, Some(new.into())),
            Concat(dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            ConcatN(dst, args) => {
                for x in args {
                    f(dst.into(), Some(x.into()));
                }
            }
            StartsWithConst(dst, x, _) => f(dst.into(), Some(x.into())),

            MatchConst(dst, x, _) | IsMatchConst(dst, x, _) => f(dst.into(), Some(x.into())),
            IsMatch(dst, x, y) | Match(dst, x, y)
            | SubstrIndex(dst, x, y) | SubstrLastIndex(dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            GSub(dst, x, y, dstin) | Sub(dst, x, y, dstin) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
                f(dstin.into(), Some(x.into()));
                f(dstin.into(), Some(y.into()));
            }
            GenSubDynamic(dst, pat, s, how, in_s) => {
                f(dst.into(), Some(pat.into()));
                f(dst.into(), Some(s.into()));
                f(dst.into(), Some(how.into()));
                f(dst.into(), Some(in_s.into()));
            }
            GSubConst(dst, _, y, dstin) | SubConst(dst, _, y, dstin) => {
                f(dst.into(), Some(y.into()));
                f(dstin.into(), Some(y.into()));
            }
            GenSubConst(dst, _, s, how, in_s) => {
                f(dst.into(), Some(s.into()));
                f(dst.into(), Some(how.into()));
                f(dst.into(), Some(in_s.into()));
            }
            EscapeTSV(dst, src) | EscapeCSV(dst, src) => f(dst.into(), Some(src.into())),
            Substr(dst, x, y, z) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
                f(dst.into(), Some(z.into()));
            }
            CharAt(dst, text, index) => {
                f(dst.into(), Some(text.into()));
                f(dst.into(), Some(index.into()));
            }
            Chars(dst, text) => {
                f(dst.into(), Some(text.into()));
            }
            LastPart(dst, s, sep) => {
                f(dst.into(), Some(s.into()));
                f(dst.into(), Some(sep.into()));
            }
            LTFloat(dst, x, y)
            | GTFloat(dst, x, y)
            | LTEFloat(dst, x, y)
            | GTEFloat(dst, x, y)
            | EQFloat(dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            LTInt(dst, x, y)
            | GTInt(dst, x, y)
            | LTEInt(dst, x, y)
            | GTEInt(dst, x, y)
            | EQInt(dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            CmpStr { dst, l, r, .. } => {
                f(dst.into(), Some(l.into()));
                f(dst.into(), Some(r.into()));
            }
            CmpStrNum { dst, s, n, .. } => {
                f(dst.into(), Some(s.into()));
                f(dst.into(), Some(n.into()));
            }
            LTStr(dst, x, y)
            | GTStr(dst, x, y)
            | LTEStr(dst, x, y)
            | GTEStr(dst, x, y)
            | EQStr(dst, x, y) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
            }
            GetColumn(dst, _) | RecordCSV(dst) | RecordTSV(dst) => f(dst.into(), None),
            JoinTSV(dst, start, end) | JoinCSV(dst, start, end) => {
                f(dst.into(), Some(start.into()));
                f(dst.into(), Some(end.into()));
            }
            JoinColumns(dst, x, y, z) => {
                f(dst.into(), Some(x.into()));
                f(dst.into(), Some(y.into()));
                f(dst.into(), Some(z.into()));
            }
            ToUpperAscii(dst, src) | ToLowerAscii(dst, src) => {
                f(dst.into(), Some(src.into()));
            }
            ReadErr(dst, _cmd, _) => f(dst.into(), None),
            NextLine(dst, _cmd, _) => f(dst.into(), None),
            ReadErrStdin(dst) => f(dst.into(), None),
            NextLineStdin(dst) => f(dst.into(), None),
            SplitInt(dst1, src1, dst2, src2) => {
                f(dst1.into(), Some(src1.into()));
                f(dst1.into(), Some(src2.into()));
                let (dst2_reg, dst2_ty) = dst2.reflect();
                debug_assert!(dst2_ty.is_array());
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src1.into()));
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src2.into()));
            }
            SplitStr(dst1, src1, dst2, src2) => {
                f(dst1.into(), Some(src1.into()));
                f(dst1.into(), Some(src2.into()));
                f(dst2.into(), Some(src1.into()));
                f(dst2.into(), Some(src2.into()));
                let (dst2_reg, dst2_ty) = dst2.reflect();
                debug_assert!(dst2_ty.is_array());
                f(Key::MapKey(dst2_reg, dst2_ty), None);
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src1.into()));
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src2.into()));
            }
            SplitIntConst(dst1, src1, dst2, _) => {
                f(dst1.into(), Some(src1.into()));
                let (dst2_reg, dst2_ty) = dst2.reflect();
                debug_assert!(dst2_ty.is_array());
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src1.into()));
            }
            SplitStrConst(dst1, src1, dst2, _) => {
                f(dst1.into(), Some(src1.into()));
                f(dst2.into(), Some(src1.into()));
                let (dst2_reg, dst2_ty) = dst2.reflect();
                debug_assert!(dst2_ty.is_array());
                f(Key::MapKey(dst2_reg, dst2_ty), None);
                f(Key::MapVal(dst2_reg, dst2_ty), Some(src1.into()));
            }
            SplitSeps { res, to_split, arr_ty, arr, pat, seps_ty, seps, .. } => {
                f(res.into(), Some(to_split.into()));
                f(res.into(), Some(pat.into()));
                for (map, map_ty) in [(*arr, *arr_ty), (*seps, *seps_ty)] {
                    f(Key::MapKey(map, map_ty), None);
                    f(Key::MapVal(map, map_ty), Some(to_split.into()));
                    f(Key::MapVal(map, map_ty), Some(pat.into()));
                }
            }
            MatchArrStr(res, s, pat, arr, subsep) => {
                f(res.into(), Some(s.into()));
                f(res.into(), Some(pat.into()));
                f(arr.into(), Some(s.into()));
                f(arr.into(), Some(pat.into()));
                f(arr.into(), Some(subsep.into()));
                let (arr_reg, arr_ty) = arr.reflect();
                debug_assert!(arr_ty.is_array());
                f(Key::MapKey(arr_reg, arr_ty), None);
                f(Key::MapVal(arr_reg, arr_ty), Some(s.into()));
                f(Key::MapVal(arr_reg, arr_ty), Some(pat.into()));
                f(Key::MapVal(arr_reg, arr_ty), Some(subsep.into()));
            }
            Sprintf { dst, fmt, args, .. } => {
                f(dst.into(), Some(fmt.into()));
                for (reg, ty) in args.iter() {
                    f(dst.into(), Some(Key::Reg(*reg, *ty)));
                }
            }
            RunCmd(dst, _) => f(dst.into(), None),
            Close(dst, _) | Fflush(dst, _) => f(dst.into(), None),
            RunCmd2(dst, command_line) => {
                let (reg, ty) = dst.reflect();
                f(Key::MapKey(reg, ty), Some(command_line.into()));
                f(Key::MapVal(reg, ty), Some(command_line.into()));
            }
            Lookup {
                map_ty,
                dst,
                map,
                key,
            } => {
                // lookups are also writes to the keys
                f(Key::MapKey(*map, *map_ty), Some(Key::Reg(*key, map_ty.key().unwrap())));
                // a null value will be inserted as a value into the map
                f(Key::MapVal(*map, *map_ty), None);
                f(Key::Reg(*dst, map_ty.val().unwrap()), Some(Key::MapVal(*map, *map_ty)))
            }
            Len { map_ty, dst, map } => f(Key::Reg(*dst, Ty::Int), Some(Key::Reg(*map, *map_ty))),
            ArrayStat { res, map_ty, map, kind, q } => {
                f(res.into(), Some(Key::MapVal(*map, *map_ty)));
                f(res.into(), Some(kind.into()));
                f(res.into(), Some(q.into()));
            }
            ArrayCountDistinct { res, map_ty, map } => {
                f(res.into(), Some(Key::MapVal(*map, *map_ty)))
            }
            ArrayArg {
                res,
                map_ty,
                map,
                dir,
            } => {
                f(res.into(), Some(Key::MapKey(*map, *map_ty)));
                f(res.into(), Some(Key::MapVal(*map, *map_ty)));
                f(res.into(), Some(dir.into()));
            }
            ArrayTop { res, map_ty, map, k } => {
                f(res.into(), Some(k.into()));
                f(Key::MapKey(res.reflect().0, Ty::MapIntStr), None);
                f(Key::MapVal(res.reflect().0, Ty::MapIntStr), Some(Key::MapKey(*map, *map_ty)));
            }
            Asort { res, src_ty, src, dst_ty, dst, how, .. } => {
                f(res.into(), Some(how.into()));
                f(Key::MapKey(*dst, *dst_ty), None);
                f(Key::MapVal(*dst, *dst_ty), Some(Key::MapVal(*src, *src_ty)));
            }
            Asorti { res, src_ty, src, dst_ty, dst, how } => {
                f(res.into(), Some(how.into()));
                f(Key::MapKey(*dst, *dst_ty), None);
                f(Key::MapVal(*dst, *dst_ty), Some(Key::MapKey(*src, *src_ty)));
            }
            Store { map_ty, map, key, val } => {
                f(Key::MapKey(*map, *map_ty), Some(Key::Reg(*key, map_ty.key().unwrap())));
                f(Key::MapVal(*map, *map_ty), Some(Key::Reg(*val, map_ty.val().unwrap())));
            }
            IncInt { map_ty, map, key, dst, by } => {
                let (reg, ty) = by.reflect();
                f(Key::MapKey(*map, *map_ty), Some(Key::Reg(*key, map_ty.key().unwrap())));
                f(Key::MapVal(*map, *map_ty), Some(Key::Reg(reg, ty)));
                f(Key::Reg(*dst, map_ty.val().unwrap()), Some(Key::MapVal(*map, *map_ty)));
            }
            IncFloat { map_ty, map, key, dst, by } => {
                let (reg, ty) = by.reflect();
                f(Key::MapKey(*map, *map_ty), Some(Key::Reg(*key, map_ty.key().unwrap())));
                f(Key::MapVal(*map, *map_ty), Some(Key::Reg(reg, ty)));
                f(Key::Reg(*dst, map_ty.val().unwrap()), Some(Key::MapVal(*map, *map_ty)));
            }
            IterBegin { map_ty, dst, map } => {
                f(Key::Reg(*dst, map_ty.key_iter().unwrap()), Some(Key::MapKey(*map, *map_ty)))
            }
            IterGetNext { iter_ty, dst, iter } => {
                f(Key::Reg(*dst, iter_ty.iter().unwrap()), Some(Key::Reg(*iter, *iter_ty)));
            }
            LoadVarStr(dst, v) => f(dst.into(), Some(Key::Var(*v))),
            LoadVarInt(dst, v) => f(dst.into(), Some(Key::Var(*v))),
            StoreVarIntMap(v, reg) | LoadVarIntMap(reg, v) => {
                let (reg, ty) = reg.reflect();

                f(Key::MapKey(reg, ty), Some(Key::VarKey(*v)));
                f(Key::MapVal(reg, ty), Some(Key::VarVal(*v)));
                f(Key::VarKey(*v), Some(Key::MapKey(reg, ty)));
                f(Key::VarVal(*v), Some(Key::MapVal(reg, ty)));
            }
            StoreVarStrMap(v, reg) | LoadVarStrMap(reg, v) => {
                let (reg, ty) = reg.reflect();

                f(Key::MapKey(reg, ty), Some(Key::VarKey(*v)));
                f(Key::MapVal(reg, ty), Some(Key::VarVal(*v)));
                f(Key::VarKey(*v), Some(Key::MapKey(reg, ty)));
                f(Key::VarVal(*v), Some(Key::MapVal(reg, ty)));
            }
            StoreVarStrStrMap(v, reg) | LoadVarStrStrMap(reg, v) => {
                let (reg, ty) = reg.reflect();

                f(Key::MapKey(reg, ty), Some(Key::VarKey(*v)));
                f(Key::MapVal(reg, ty), Some(Key::VarVal(*v)));
                f(Key::VarKey(*v), Some(Key::MapKey(reg, ty)));
                f(Key::VarVal(*v), Some(Key::MapVal(reg, ty)));
            }
            StoreVarStr(v, src) => f(Key::Var(*v), Some(src.into())),
            StoreVarInt(v, src) => f(Key::Var(*v), Some(src.into())),

            LoadSlot { ty, slot, dst } =>
                f(Key::Reg(*dst, *ty), Some(Key::Slot(u32::try_from(*slot).expect("slot too large"), *ty))),
            StoreSlot { ty, slot, src } =>
                f(Key::Slot(u32::try_from(*slot).expect("slot too large"), *ty), Some(Key::Reg(*src, *ty))),
            Delete { .. }
            | Clear { .. }
            | UpdateUsedFields()
            | SetFI(..)
            | PrintAll { .. }
            | Contains { .. } // 0 or 1
            | IterHasNext { .. }
            | JmpIf(..)
            | Jmp(_)
            | Push(..)
            | Pop(..)
            // We consume high-level instructions, so calls and returns are handled by visit_hl
            // above
            | Call(_)
            | Ret
            | Printf { .. }
            | NextLineStdinFused()
            | NextFile()
            | SetColumn(_, _)
            | AllocMap(_, _)
            | SetExit(_, _)
            | Exit(_) => {}
        }
    }
}
