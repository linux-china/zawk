use crate::builtins::Variable;
use crate::bytecode::{Get, Instr, Label, Reg, Sites};
use crate::common::{CancelSignal, CompileError, NumTy, Result, Stage};
use crate::compile::{self, Ty};
use crate::parsing::{CallFrame, WorkerInput, render_runtime_error};
use crate::pushdown::FieldSet;
use crate::runtime::{self, Float, Int, Line, LineReader, Str, UniqueStr};

use crate::runtime::HashMap;
use crate::runtime::awk_regex::AwkRegex;
use crossbeam::scope;
use crossbeam_channel::bounded;
use rand::{self, RngExt, SeedableRng, rngs::StdRng};

use crate::builtins;
use std::hash::BuildHasher;
use std::mem;
use std::sync::Arc;
use std::time::SystemTime;

type ClassicReader = runtime::splitter::regex::RegexSplitter<Box<dyn std::io::Read>>;

#[derive(Default)]
pub(crate) struct Storage<T> {
    pub(crate) regs: Vec<T>,
    pub(crate) stack: Vec<T>,
}

/// Core represents a subset of runtime structures that are relevant to both the bytecode
/// interpreter and the compiled runtimes.
pub(crate) struct Core<'a> {
    pub vars: runtime::Variables<'a>,
    pub regexes: runtime::RegexCache,
    /// Parsed `printf`/`sprintf` format strings.
    pub formats: runtime::printf::FormatCache,
    pub write_files: runtime::FileWrite,
    pub rng: StdRng,
    pub current_seed: u64,
    pub slots: Slots,
    // `exit` in a parallel program (see `builtins::Function::SetExit`): whether it was called in
    // the current stage, the pending exit code, and the signal that stops the other workers.
    pub exiting: bool,
    pub exit_code: Int,
    pub cancel_signal: CancelSignal,
    /// In a parallel program, the main input file (1-based, see `LineReader::file_version`) that
    /// `FNR` and `FILENAME` describe: 0 before any record was read. It is set together with
    /// `FILENAME` when the thread reads its first record of a file, not from the chunk the thread
    /// holds last: a thread may get only the end of a file and no record of it. [`Core::combine`] keeps the
    /// counters of the last file, so END sees the values of a serial run.
    pub file_version: u32,
    /// The arrays of the workers whose results were added with [`Core::combine`], merged by
    /// [`Core::finish_combine`] once every worker is done.
    combined: Vec<Slots>,
    /// The last record of the input among those the threads of a parallel program read (see
    /// [`Core::keep_last_record`]): `$0` in END.
    last_record: Option<LastRecord>,
}

/// Where a record of a parallel program is in the input: the number of its chunk (`-pr`, see
/// `chunk::take_last_chunk`), then its file (see [`Core::file_version`], for `-pf`).
pub(crate) type RecordPos = (Option<u64>, u32);

/// A record read last by a thread of a parallel program, see [`Core::keep_last_record`].
struct LastRecord {
    pos: RecordPos,
    text: String,
    /// The thread called `exit` (reading this record, as `exit` stops reading the input).
    exit: bool,
    /// Read by this thread: `$0` already holds it.
    own: bool,
}

impl<'a> Drop for Core<'a> {
    fn drop(&mut self) {
        if let Err(e) = self.write_files.shutdown() {
            runtime::writers::set_output_failed();
            eprintln_ignore!("{}", e);
        }
    }
}

/// Takes the value stored in `slot`, or returns the default ("uninitialized") value when the slot
/// was never written, e.g. when `exit` in BEGIN skips the main loop of a parallel program.
fn take_slot<T: Default>(slots: &mut [T], slot: usize) -> T {
    slots.get_mut(slot).map(mem::take).unwrap_or_default()
}

/// Slots are used for transmitting data across different "stages" of a parallel computation. In
/// order to send data to and from worker threads, we load and store them into dynamically-sized
/// "slots". These aren't normal registers, because slots store `Send` variants of the frawk
/// runtime types; making the value safe for sending between threads may involve performing a
/// deep copy.
#[derive(Default, Clone)]
pub(crate) struct Slots {
    pub int: Vec<Int>,
    pub float: Vec<Float>,
    pub strs: Vec<UniqueStr<'static>>,
    pub intint: Vec<HashMap<Int, Int>>,
    pub intfloat: Vec<HashMap<Int, Float>>,
    pub intstr: Vec<HashMap<Int, UniqueStr<'static>>>,
    pub strint: Vec<HashMap<UniqueStr<'static>, Int>>,
    pub strfloat: Vec<HashMap<UniqueStr<'static>, Float>>,
    pub strstr: Vec<HashMap<UniqueStr<'static>, UniqueStr<'static>>>,
}

/// A Simple helper trait for implement aggregations for slot values and variables.
///
/// Every worker starts from a copy of the values the `BEGIN` block left in the slots (`base`), so
/// a worker's contribution is its value minus `base`: numbers are combined as
/// `self + (other - base)`, which counts the `BEGIN` value once rather than once per worker.
trait Agg: Sized {
    fn agg(self, other: Self, base: Option<&Self>) -> Self;
}

impl Agg for Int {
    fn agg(self, other: Int, base: Option<&Int>) -> Int {
        self.wrapping_add(other.wrapping_sub(base.copied().unwrap_or(0)))
    }
}

impl Agg for Float {
    fn agg(self, other: Float, base: Option<&Float>) -> Float {
        self + (other - base.copied().unwrap_or(0.0))
    }
}

impl<'a> Agg for UniqueStr<'a> {
    fn agg(self, other: UniqueStr<'a>, base: Option<&UniqueStr<'a>>) -> UniqueStr<'a> {
        // Strings are not aggregated explicitly: keep a value a worker set, if any.
        if other.is_empty() || base == Some(&other) {
            self
        } else {
            other
        }
    }
}

/// StageResult is a Send subset of Core that can be extracted for inter-stage aggregation in a
/// parallel script.
pub(crate) struct StageResult {
    slots: Slots,
    // TODO: put more variables in here? Most builtin variables are just going to be propagated
    // from the initial thread.
    nr: Int,
    // The main input file the worker read last (see `Core::file_version`), its name and the
    // number of records the worker read from it.
    file: (u32, String, Int),
    rc: i32,
    // The code of the worker's `exit`, if it called it.
    exit: Option<Int>,
    // The record the worker read last and where it is in the input, see `Core::last_record_pos`.
    record: Option<(RecordPos, String)>,
}

impl Slots {
    /// Add the numbers and strings of a worker to `self`; `base` holds the slots every worker
    /// started with. The arrays of the worker stay in `other`: they are merged once every worker
    /// is done (see [`Slots::merge_arrays`]).
    fn combine_scalars(&mut self, other: &mut Slots, base: &Slots) {
        fn add<T: Agg + Default>(a: &mut Vec<T>, b: &mut Vec<T>, base: &[T]) {
            a.resize_with(a.len().max(b.len()), Default::default);
            for (i, (x, y)) in a.iter_mut().zip(b.drain(..)).enumerate() {
                *x = mem::take(x).agg(y, base.get(i));
            }
        }
        add(&mut self.int, &mut other.int, &base.int);
        add(&mut self.float, &mut other.float, &base.float);
        add(&mut self.strs, &mut other.strs, &base.strs);
    }

    /// Merge the arrays of `workers` into those of `self` (see [`merge_maps`]).
    fn merge_arrays(&mut self, mut workers: Vec<Slots>, base: &Slots) {
        fn merge<K: ArrayKey + Send, V: Agg + Default + Send + PartialEq>(
            a: &mut Vec<HashMap<K, V>>,
            others: Vec<Vec<HashMap<K, V>>>,
            base: &[HashMap<K, V>],
        ) {
            let len = others.iter().map(Vec::len).fold(a.len(), usize::max);
            a.resize_with(len, Default::default);
            let mut others: Vec<_> = others.into_iter().map(Vec::into_iter).collect();
            for (i, slot) in a.iter_mut().enumerate() {
                let maps = others
                    .iter_mut()
                    .map(|o| o.next().unwrap_or_default())
                    .collect();
                *slot = merge_maps(mem::take(slot), maps, base.get(i));
            }
        }
        macro_rules! merge_fields {
            ($($f:ident),*) => {$(
                merge(
                    &mut self.$f,
                    workers.iter_mut().map(|w| mem::take(&mut w.$f)).collect(),
                    &base.$f,
                );
            )*};
        }
        merge_fields!(intint, intfloat, intstr, strint, strfloat, strstr);
    }
}

/// The keys of arrays sent between stages, in a fixed total order (see [`merge_maps`]).
trait ArrayKey: std::hash::Hash + Eq {
    fn key_cmp(&self, other: &Self) -> std::cmp::Ordering;
}

impl ArrayKey for Int {
    fn key_cmp(&self, other: &Int) -> std::cmp::Ordering {
        self.cmp(other)
    }
}

impl ArrayKey for UniqueStr<'_> {
    fn key_cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.bytes().cmp(other.bytes())
    }
}

/// An entry of an array in [`merge_maps`]: its key, value and the hash of the key, and whether
/// it comes from the main thread (whose values count in full).
struct Entry<K, V> {
    hash: u64,
    key: K,
    val: V,
    first: bool,
}

/// Merge an array of the main thread (`first`, which counts in full) with the same array of the
/// other workers (`others`, each counted minus `base` as [`Agg`] does), into a table whose layout
/// depends only on its keys.
///
/// The order in which `for (k in a)` visits the keys is the layout of the table, and the layout
/// depends on the order the keys were inserted in. Merging the workers' tables one into the other
/// made it depend on which records each worker got, which changes with the scheduling of the
/// chunks: END printed the keys of the same input in another order from one run to the next.
/// Here the entries are sorted by the hash of their key (keys with the same hash by the key),
/// which puts the entries of a key next to each other, to be aggregated (the main thread's
/// first); the keys are then inserted into a table sized for them, in the order of the slots they
/// take (`hash & (buckets - 1)`, keys with the same hash by the key). So the same keys give the
/// same order, whatever `-j`, the chunk size or the scheduling. (It may differ from the order of
/// a serial run, which follows the order of the records; AWK leaves it unspecified.)
///
/// Each sort is done in parts, by the top bits of its sort key, which gives the same order however
/// many parts there are; large arrays are sorted on several threads, which makes this faster than
/// merging the tables on one thread was. Inserting in the order of the slots writes the table
/// front to back, and with the hashes already known.
fn merge_maps<K: ArrayKey + Send, V: Agg + Default + Send + PartialEq>(
    first: HashMap<K, V>,
    others: Vec<HashMap<K, V>>,
    base: Option<&HashMap<K, V>>,
) -> HashMap<K, V> {
    let base = base.filter(|b| !b.is_empty());
    // Every thread starts from a copy of `base`: a key of `base` missing from the array of one of
    // them was deleted by that thread (`delete m[k]`, `delete m`). Entries only carry what is
    // present, so without this the untouched copies of the other threads would bring the key
    // back. A key another thread changed is kept (with what the threads added), as when it is
    // assigned again after the `delete` in a serial run.
    let deleted: Vec<&K> = base.map_or_else(Vec::new, |b| {
        b.iter()
            .filter(|(k, v)| {
                let sources = || std::iter::once(&first).chain(others.iter());
                sources().any(|m| !m.contains_key(*k))
                    && sources().all(|m| m.get(*k).is_none_or(|x| x == *v))
            })
            .map(|(k, _)| k)
            .collect()
    });
    let mut out = merge_present(first, others, base);
    for k in deleted {
        out.remove(k);
    }
    out
}

/// [`merge_maps`] for the keys present in some array; deleted keys are removed afterwards.
fn merge_present<K: ArrayKey + Send, V: Agg + Default + Send>(
    first: HashMap<K, V>,
    others: Vec<HashMap<K, V>>,
    base: Option<&HashMap<K, V>>,
) -> HashMap<K, V> {
    if first.len() < 2 && others.iter().all(HashMap::is_empty) {
        return first;
    }
    let hasher = first.hasher().clone();
    let total = first.len() + others.iter().map(HashMap::len).sum::<usize>();
    // About 8K entries a part, in up to 4096 parts.
    let part_bits = (total >> 13).checked_ilog2().map_or(0, |b| (b + 1).min(12));
    let threads = if total >= PARALLEL_MERGE_MIN {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(16))
    } else {
        1
    };
    let part = |key: u64| key.checked_shr(64 - part_bits).unwrap_or(0) as usize;
    // The entries of each map, with their hashes, split by the top bits of the hash.
    let sources: Vec<(HashMap<K, V>, bool)> = std::iter::once((first, true))
        .chain(others.into_iter().map(|m| (m, false)))
        .filter(|(m, _)| !m.is_empty())
        .collect();
    let split: Vec<Vec<Vec<Entry<K, V>>>> = par_chunks(sources, threads, |chunk| {
        chunk
            .into_iter()
            .map(|(m, first)| {
                let mut parts: Vec<Vec<Entry<K, V>>> =
                    (0..1 << part_bits).map(|_| Vec::new()).collect();
                for (key, val) in m {
                    let hash = hasher.hash_one(&key);
                    parts[part(hash)].push(Entry {
                        hash,
                        key,
                        val,
                        first,
                    });
                }
                parts
            })
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    // The entries of each part, the main thread's first.
    let mut parts: Vec<Vec<Vec<Entry<K, V>>>> = (0..1 << part_bits).map(|_| Vec::new()).collect();
    for source in split {
        for (p, entries) in source.into_iter().enumerate() {
            parts[p].push(entries);
        }
    }
    // Each part sorted, with one entry per key. `base` is not shared between threads (strings
    // are not `Sync`): arrays with values from BEGIN, rare and small, are merged on this thread.
    let folded: Vec<Vec<Entry<K, V>>> = match base {
        Some(base) => parts
            .into_iter()
            .map(|p| fold_entries(p, Some(base)))
            .collect(),
        None => par_chunks(parts, threads, |chunk| {
            chunk
                .into_iter()
                .map(|p| fold_entries(p, None))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect(),
    };
    // The order of the slots: the low bits of the hash, which pick the slot, rotated to the top.
    let n = folded.iter().map(Vec::len).sum();
    let bits = table_buckets(n).trailing_zeros();
    let slot_key = |e: &Entry<K, V>| e.hash.rotate_right(bits);
    let scattered: Vec<Vec<Vec<Entry<K, V>>>> = par_chunks(folded, threads, |chunk| {
        let mut parts: Vec<Vec<Entry<K, V>>> = (0..1 << part_bits).map(|_| Vec::new()).collect();
        for e in chunk.into_iter().flatten() {
            parts[part(slot_key(&e))].push(e);
        }
        parts
    });
    let mut by_slot: Vec<Vec<Vec<Entry<K, V>>>> = (0..1 << part_bits).map(|_| Vec::new()).collect();
    for chunk in scattered {
        for (p, entries) in chunk.into_iter().enumerate() {
            by_slot[p].push(entries);
        }
    }
    let sorted: Vec<Vec<Entry<K, V>>> = par_chunks(by_slot, threads, |chunk| {
        chunk
            .into_iter()
            .map(|p| {
                let mut entries: Vec<Entry<K, V>> = p.into_iter().flatten().collect();
                // The keys are distinct: an unstable sort gives one order.
                entries.sort_unstable_by(|a, b| {
                    slot_key(a)
                        .cmp(&slot_key(b))
                        .then_with(|| a.key.key_cmp(&b.key))
                });
                entries
            })
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    let mut out = HashMap::with_capacity_and_hasher(n, hasher);
    for Entry { hash, key, val, .. } in sorted.into_iter().flatten() {
        // The keys are distinct and `hash` is what the table's hasher gives for `key`: insert with
        // it rather than hash the key again (hashing a string is most of the cost of an insert).
        match out.raw_entry_mut().from_hash(hash, |_| false) {
            hashbrown::hash_map::RawEntryMut::Vacant(slot) => {
                slot.insert_hashed_nocheck(hash, key, val);
            }
            hashbrown::hash_map::RawEntryMut::Occupied(_) => unreachable!("no key matches"),
        }
    }
    out
}

/// The number of entries from which [`merge_maps`] sorts on several threads.
const PARALLEL_MERGE_MIN: usize = 1 << 16;

/// Sort the entries of a part of [`merge_maps`] (given by source, the main thread's first) by
/// hash and key, and aggregate the entries of each key.
fn fold_entries<K: ArrayKey, V: Agg + Default>(
    sources: Vec<Vec<Entry<K, V>>>,
    base: Option<&HashMap<K, V>>,
) -> Vec<Entry<K, V>> {
    let mut entries: Vec<Entry<K, V>> = sources.into_iter().flatten().collect();
    // Stable: the entries of a key stay in the order of their sources.
    entries.sort_by(|a, b| a.hash.cmp(&b.hash).then_with(|| a.key.key_cmp(&b.key)));
    let mut out: Vec<Entry<K, V>> = Vec::with_capacity(entries.len());
    for e in entries {
        let base_v = base.and_then(|b| b.get(&e.key));
        match out.last_mut() {
            Some(last) if last.hash == e.hash && last.key == e.key => {
                last.val = mem::take(&mut last.val).agg(e.val, base_v);
            }
            _ => {
                let val = if e.first {
                    e.val
                } else {
                    V::default().agg(e.val, base_v)
                };
                out.push(Entry { val, ..e });
            }
        }
    }
    out
}

/// `f` applied to `items` split into `threads` runs, each on a thread of its own (or all on this
/// thread when `threads` is 1); the results in the order of the runs.
fn par_chunks<T: Send, R: Send>(
    items: Vec<T>,
    threads: usize,
    f: impl Fn(Vec<T>) -> R + Sync,
) -> Vec<R> {
    if threads <= 1 || items.len() <= 1 {
        return vec![f(items)];
    }
    let per = items.len().div_ceil(threads);
    let mut chunks = Vec::with_capacity(threads);
    let mut items = items.into_iter();
    loop {
        let chunk: Vec<T> = items.by_ref().take(per).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push(chunk);
    }
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| s.spawn(move || f(chunk)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    })
}

/// The number of buckets of a table with room for `n` keys, as `hashbrown` allocates them.
fn table_buckets(n: usize) -> usize {
    match n {
        0..4 => 4,
        4..8 => 8,
        _ => n.saturating_mul(8).div_ceil(7).next_power_of_two(),
    }
}

pub fn set_slot<T: Default>(vec: &mut Vec<T>, slot: usize, v: T) {
    if slot < vec.len() {
        vec[slot] = v;
        return;
    }
    vec.resize_with(slot, Default::default);
    vec.push(v)
}

pub fn combine_slot<T: Default>(vec: &mut Vec<T>, slot: usize, f: impl FnOnce(T) -> T) {
    if slot < vec.len() {
        let res = f(std::mem::take(&mut vec[slot]));
        vec[slot] = res;
        return;
    }
    vec.resize_with(slot, Default::default);
    let res = f(Default::default());
    vec.push(res)
}

impl<'a> Core<'a> {
    /// What this worker of a parallel program is reading.
    pub(crate) fn worker_input(&self) -> Option<WorkerInput> {
        (self.vars.pid > 0).then(|| WorkerInput {
            worker: self.vars.pid,
            filename: self.vars.filename.to_string(),
            fnr: self.vars.fnr,
        })
    }

    pub fn shuttle(&self, pid: Int) -> impl FnOnce() -> Core<'a> + Send + use<'a> {
        use crate::builtins::Variables;
        // Derive a deterministic, per-worker seed so parallel runs are reproducible
        // while workers still produce distinct sequences.
        let seed: u64 = self.current_seed.wrapping_add(pid as u64);
        let fw = self.write_files.clone();
        let fs: UniqueStr<'a> = self.vars.fs.clone().into();
        let ofs: UniqueStr<'a> = self.vars.ofs.clone().into();
        let rs: UniqueStr<'a> = self.vars.rs.clone().into();
        let ors: UniqueStr<'a> = self.vars.ors.clone().into();
        let filename: UniqueStr<'a> = self.vars.filename.clone().into();
        let convfmt: UniqueStr<'a> = self.vars.convfmt.clone().into();
        let ofmt: UniqueStr<'a> = self.vars.ofmt.clone().into();
        let ignorecase = self.vars.ignorecase;
        let uses_procinfo = self.vars.uses_procinfo;
        let argc = self.vars.argc;
        let argv = self.vars.argv.shuttle();
        let fi = self.vars.fi.shuttle();
        let environ = self.vars.environ.shuttle();
        let procinfo = self.vars.procinfo.shuttle();
        let slots = self.slots.clone();
        let cancel_signal = self.cancel_signal.clone();
        let shared_regexes = self.regexes.shared();
        move || {
            let mut vars = Variables {
                fs: fs.into_str(),
                split_fs: Default::default(),
                ofs: ofs.into_str(),
                ors: ors.into_str(),
                rs: rs.into_str(),
                filename: filename.into_str(),
                convfmt: convfmt.into_str(),
                ofmt: ofmt.into_str(),
                pid,
                nf: 0,
                nr: 0,
                fnr: 0,
                rstart: 0,
                rlength: 0,
                argc,
                argv: argv.into(),
                fi: fi.into(),
                fi_header: Default::default(),
                environ: environ.into(),
                procinfo: procinfo.into(),
                // Message input is never read in parallel.
                msg_subject: Default::default(),
                msg_headers: Default::default(),
                msg_body: Default::default(),
                uses_procinfo,
                ignorecase,
            };
            vars.update_split_fs();
            runtime::command::register_environ(&vars.environ);
            // Number formats are thread-locals; set them up on the worker thread.
            runtime::numfmt::set_convfmt(vars.convfmt.as_str().as_bytes());
            runtime::numfmt::set_ofmt(vars.ofmt.as_str().as_bytes());
            runtime::awk_regex::set_ignore_case(vars.ignorecase != 0);
            runtime::awk_regex::mark_worker_thread();
            let mut regexes = runtime::RegexCache::default();
            if let Some(shared) = shared_regexes {
                regexes.join_shared(shared);
            }
            Core {
                vars,
                regexes,
                formats: Default::default(),
                write_files: fw,
                rng: rand::rngs::StdRng::seed_from_u64(seed),
                current_seed: seed,
                slots,
                exiting: false,
                exit_code: 0,
                cancel_signal,
                file_version: 0,
                combined: Vec::new(),
                last_record: None,
            }
        }
    }
    pub fn new(ff: impl runtime::writers::FileFactory) -> Core<'a> {
        // Like gawk/BWK awk: without srand(), rand() yields a reproducible sequence (initial seed 1).
        let seed: u64 = 1;
        Core {
            vars: Default::default(),
            regexes: Default::default(),
            formats: Default::default(),
            write_files: runtime::FileWrite::new(ff),
            rng: rand::rngs::StdRng::seed_from_u64(seed),
            current_seed: seed,
            slots: Default::default(),
            exiting: false,
            exit_code: 0,
            cancel_signal: Default::default(),
            file_version: 0,
            combined: Vec::new(),
            last_record: None,
        }
    }

    /// The slots every worker starts with: the values the `BEGIN` block stored. Take it before
    /// running the main loop on this thread, and pass it to [`Core::combine`].
    pub fn base_slots(&self) -> Slots {
        self.slots.clone()
    }

    /// Where the record this thread of a parallel program read last is in the input, if it read
    /// one. Call it once, after the thread's main loop: it takes the chunk number. Before the main
    /// loop, call [`Core::reset_last_record`] on a thread that may have run one before.
    pub fn last_record_pos(&self) -> Option<RecordPos> {
        let seq = runtime::splitter::chunk::take_last_chunk();
        (seq.is_some() || self.file_version != 0).then_some((seq, self.file_version))
    }

    /// Forget the chunk a previous parallel stage left on this thread (see
    /// [`Core::last_record_pos`]).
    pub fn reset_last_record() {
        let _ = runtime::splitter::chunk::take_last_chunk();
    }

    /// Add a record a thread read last (`own`: this thread), keeping the one a serial run reads
    /// last: that of the first thread calling `exit`, otherwise the last one of the input.
    pub fn keep_last_record(&mut self, pos: RecordPos, text: String, exit: bool, own: bool) {
        let better = match &self.last_record {
            None => true,
            Some(cur) => !cur.exit && (exit || pos > cur.pos),
        };
        if better {
            self.last_record = Some(LastRecord {
                pos,
                text,
                exit,
                own,
            });
        }
    }

    /// The record `$0` should hold in END after the results of the workers are combined, when it
    /// is not the one this thread read last.
    pub fn take_last_record(&mut self) -> Option<String> {
        self.last_record
            .take()
            .filter(|r| !r.own)
            .map(|r| r.text)
    }

    /// The result of a worker; `record` is the one it read last (see [`Core::last_record_pos`]).
    pub fn extract_result(&mut self, rc: i32, record: Option<(RecordPos, String)>) -> StageResult {
        StageResult {
            slots: mem::take(&mut self.slots),
            nr: self.vars.nr,
            file: (
                self.file_version,
                self.vars.filename.to_string(),
                self.vars.fnr,
            ),
            rc,
            exit: self.exiting.then_some(self.exit_code),
            record,
        }
    }

    /// After the results of the workers are combined: `FILENAME` and `FNR` as in a serial run
    /// when the last input file is empty (see `runtime::input_end_file`). Not after `exit`, which
    /// stops reading the input.
    pub fn finish_input(&mut self) {
        if self.exiting {
            return;
        }
        if let Some(name) = runtime::input_end_file_version(self.file_version, self.vars.fnr) {
            self.vars.filename = name.upcast();
            self.vars.fnr = 0;
        }
    }

    /// `exit` in a parallel program: record the exit code (unless `keep`, for `exit` without a
    /// code) and tell the other workers to stop reading input.
    pub fn set_exit(&mut self, code: Int, keep: bool) {
        if !keep {
            self.exit_code = code;
        }
        self.exiting = true;
        // With `--keep-order`, drop what the chunks after this one print.
        runtime::writers::ordered::exit();
        self.cancel_signal.cancel(self.exit_code as i32);
    }

    /// Add the result of a worker; `base` is a copy of the slots taken before the workers started
    /// (after `BEGIN`), see [`Core::base_slots`].
    pub fn combine(
        &mut self,
        StageResult {
            slots,
            nr,
            file: (version, filename, fnr),
            rc: _,
            exit,
            record,
        }: StageResult,
        base: &Slots,
    ) {
        let mut slots = slots;
        self.slots.combine_scalars(&mut slots, base);
        self.combined.push(slots);
        self.vars.nr = self.vars.nr.agg(nr, None);
        // Files are read in order: `FNR` counts the records of the last file, which several
        // workers may have shared (`-pr`).
        if version > self.file_version {
            self.file_version = version;
            self.vars.filename = filename.into();
            self.vars.fnr = fnr;
        } else if version == self.file_version && version != 0 {
            if self.vars.filename.is_empty() {
                self.vars.filename = filename.into();
            }
            self.vars.fnr = self.vars.fnr.agg(fnr, None);
        }
        if let Some((pos, text)) = record {
            self.keep_last_record(pos, text, exit.is_some(), false);
        }
        if let (Some(code), false) = (exit, self.exiting) {
            self.exiting = true;
            self.exit_code = code;
        }
    }

    /// Every worker's result was added with [`Core::combine`]: merge their arrays into those of
    /// this thread, in an order that does not depend on the scheduling (see [`merge_maps`]).
    /// `base` is the one passed to `combine`.
    pub fn finish_combine(&mut self, base: &Slots) {
        let workers = mem::take(&mut self.combined);
        self.slots.merge_arrays(workers, base);
    }

    pub fn reseed(&mut self, seed: u64) -> u64 /* old seed */ {
        self.rng = StdRng::seed_from_u64(seed);
        let old_seed = self.current_seed;
        self.current_seed = seed;
        old_seed
    }

    /// `srand()` with no argument: seed with the current time of day (in seconds), like gawk.
    pub fn reseed_random(&mut self) -> u64 /* old seed */ {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.reseed(now)
    }

    pub fn match_regex(&mut self, s: &Str<'a>, pat: &Str<'a>) -> Result<Int> {
        self.regexes.regex_match_loc(&mut self.vars, pat, s)
    }

    pub fn match_const_regex(&mut self, s: &Str<'a>, pat: &AwkRegex) -> Result<Int> {
        runtime::RegexCache::regex_const_match_loc(&mut self.vars, pat, s)
    }

    pub fn is_match_regex(&mut self, s: &Str<'a>, pat: &Str<'a>) -> Result<bool> {
        self.regexes.is_regex_match(pat, s)
    }

    pub fn load_int(&mut self, slot: usize) -> Int {
        self.slots.int.get(slot).copied().unwrap_or_default()
    }
    pub fn load_float(&mut self, slot: usize) -> Float {
        self.slots.float.get(slot).copied().unwrap_or_default()
    }
    pub fn load_str(&mut self, slot: usize) -> Str<'a> {
        take_slot(&mut self.slots.strs, slot).into_str().upcast()
    }
    pub fn load_intint(&mut self, slot: usize) -> runtime::IntMap<Int> {
        take_slot(&mut self.slots.intint, slot).into()
    }
    pub fn load_intfloat(&mut self, slot: usize) -> runtime::IntMap<Float> {
        take_slot(&mut self.slots.intfloat, slot).into()
    }
    pub fn load_intstr(&mut self, slot: usize) -> runtime::IntMap<Str<'a>> {
        take_slot(&mut self.slots.intstr, slot)
            .into_iter()
            .map(|(k, v)| (k, v.into_str().upcast()))
            .collect()
    }
    pub fn load_strint(&mut self, slot: usize) -> runtime::StrMap<'a, Int> {
        take_slot(&mut self.slots.strint, slot)
            .into_iter()
            .map(|(k, v)| (k.into_str().upcast(), v))
            .collect()
    }
    pub fn load_strfloat(&mut self, slot: usize) -> runtime::StrMap<'a, Float> {
        take_slot(&mut self.slots.strfloat, slot)
            .into_iter()
            .map(|(k, v)| (k.into_str().upcast(), v))
            .collect()
    }
    pub fn load_strstr(&mut self, slot: usize) -> runtime::StrMap<'a, Str<'a>> {
        take_slot(&mut self.slots.strstr, slot)
            .into_iter()
            .map(|(k, v)| (k.into_str().upcast(), v.into_str().upcast()))
            .collect()
    }

    pub fn store_int(&mut self, slot: usize, i: Int) {
        set_slot(&mut self.slots.int, slot, i)
    }
    pub fn store_float(&mut self, slot: usize, f: Float) {
        set_slot(&mut self.slots.float, slot, f)
    }
    pub fn store_str(&mut self, slot: usize, s: Str<'a>) {
        set_slot(&mut self.slots.strs, slot, s.unmoor().into())
    }
    pub fn store_intint(&mut self, slot: usize, s: runtime::IntMap<Int>) {
        set_slot(
            &mut self.slots.intint,
            slot,
            s.iter(|i| i.map(|(k, v)| (*k, *v)).collect()),
        )
    }
    pub fn store_intfloat(&mut self, slot: usize, s: runtime::IntMap<Float>) {
        set_slot(
            &mut self.slots.intfloat,
            slot,
            s.iter(|i| i.map(|(k, v)| (*k, *v)).collect()),
        )
    }
    pub fn store_intstr(&mut self, slot: usize, s: runtime::IntMap<Str<'a>>) {
        set_slot(
            &mut self.slots.intstr,
            slot,
            s.iter(|i| i.map(|(k, v)| (*k, v.clone().unmoor().into())).collect()),
        )
    }
    pub fn store_strint(&mut self, slot: usize, s: runtime::StrMap<'a, Int>) {
        set_slot(
            &mut self.slots.strint,
            slot,
            s.iter(|i| i.map(|(k, v)| (k.clone().unmoor().into(), *v)).collect()),
        )
    }
    pub fn store_strfloat(&mut self, slot: usize, s: runtime::StrMap<'a, Float>) {
        set_slot(
            &mut self.slots.strfloat,
            slot,
            s.iter(|i| i.map(|(k, v)| (k.clone().unmoor().into(), *v)).collect()),
        )
    }
    pub fn store_strstr(&mut self, slot: usize, s: runtime::StrMap<'a, Str<'a>>) {
        set_slot(
            &mut self.slots.strstr,
            slot,
            s.iter(|i| {
                i.map(|(k, v)| (k.clone().unmoor().into(), v.clone().unmoor().into()))
                    .collect()
            }),
        )
    }
}

macro_rules! map_regs {
    ($map_ty:expr, $map_reg:ident, $body:expr) => {{
        let _placeholder_k = 0u32;
        let _placeholder_v = 0u32;
        map_regs!($map_ty, $map_reg, _placeholder_k, _placeholder_v, $body)
    }};
    ($map_ty:expr, $map_reg:ident, $key_reg:ident, $val_reg:ident, $body:expr) => {{
        let _placeholder_iter = 0u32;
        map_regs!(
            $map_ty,
            $map_reg,
            $key_reg,
            $val_reg,
            _placeholder_iter,
            $body
        )
    }};
    ($map_ty:expr, $map_reg:ident, $key_reg:ident, $val_reg:ident, $iter_reg:ident, $body:expr) => {{
        let map_ty = $map_ty;
        match map_ty {
            Ty::MapIntInt => {
                let $map_reg: Reg<runtime::IntMap<Int>> = $map_reg.into();
                let $key_reg: Reg<Int> = $key_reg.into();
                let $val_reg: Reg<Int> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Int>> = $iter_reg.into();
                $body
            }
            Ty::MapIntFloat => {
                let $map_reg: Reg<runtime::IntMap<Float>> = $map_reg.into();
                let $key_reg: Reg<Int> = $key_reg.into();
                let $val_reg: Reg<Float> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Int>> = $iter_reg.into();
                $body
            }
            Ty::MapIntStr => {
                let $map_reg: Reg<runtime::IntMap<Str<'a>>> = $map_reg.into();
                let $key_reg: Reg<Int> = $key_reg.into();
                let $val_reg: Reg<Str<'a>> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Int>> = $iter_reg.into();
                $body
            }
            Ty::MapStrInt => {
                let $map_reg: Reg<runtime::StrMap<'a, Int>> = $map_reg.into();
                let $key_reg: Reg<Str<'a>> = $key_reg.into();
                let $val_reg: Reg<Int> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Str<'a>>> = $iter_reg.into();
                $body
            }
            Ty::MapStrFloat => {
                let $map_reg: Reg<runtime::StrMap<'a, Float>> = $map_reg.into();
                let $key_reg: Reg<Str<'a>> = $key_reg.into();
                let $val_reg: Reg<Float> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Str<'a>>> = $iter_reg.into();
                $body
            }
            Ty::MapStrStr => {
                let $map_reg: Reg<runtime::StrMap<'a, Str<'a>>> = $map_reg.into();
                let $key_reg: Reg<Str<'a>> = $key_reg.into();
                let $val_reg: Reg<Str<'a>> = $val_reg.into();
                let $iter_reg: Reg<runtime::Iter<Str<'a>>> = $iter_reg.into();
                $body
            }
            Ty::Null | Ty::Int | Ty::Float | Ty::Str | Ty::IterInt | Ty::IterStr => panic!(
                "attempting to perform map operations on non-map type: {:?}",
                map_ty
            ),
        }
    }};
}

pub(crate) struct Interp<'a, LR: LineReader = ClassicReader> {
    // index of `instrs` that contains "main"
    main_func: Stage<usize>,
    num_workers: usize,
    instrs: Vec<Vec<Instr<'a>>>,
    stack: Vec<(usize /*function*/, Label /*instr*/)>,
    // The locations of the instructions of each function.
    sites: Arc<Vec<Sites>>,

    line: LR::Line,
    read_files: runtime::FileRead<LR>,

    core: Core<'a>,

    // Core storage.
    // TODO: should these be smallvec<[T; 32]>? We never add registers, so could we allocate one
    // contiguous region ahead of time?
    pub(crate) floats: Storage<Float>,
    pub(crate) ints: Storage<Int>,
    pub(crate) strs: Storage<Str<'a>>,
    pub(crate) maps_int_float: Storage<runtime::IntMap<Float>>,
    pub(crate) maps_int_int: Storage<runtime::IntMap<Int>>,
    pub(crate) maps_int_str: Storage<runtime::IntMap<Str<'a>>>,

    pub(crate) maps_str_float: Storage<runtime::StrMap<'a, Float>>,
    pub(crate) maps_str_int: Storage<runtime::StrMap<'a, Int>>,
    pub(crate) maps_str_str: Storage<runtime::StrMap<'a, Str<'a>>>,

    pub(crate) iters_int: Storage<runtime::Iter<Int>>,
    pub(crate) iters_str: Storage<runtime::Iter<Str<'a>>>,
}

fn default_of<T: Default>(n: usize) -> Storage<T> {
    let mut regs = Vec::new();
    regs.resize_with(n, Default::default);
    Storage {
        regs,
        stack: Default::default(),
    }
}

impl<'a, LR: LineReader> Interp<'a, LR> {
    pub(crate) fn set_sites(&mut self, sites: Vec<Sites>) {
        self.sites = Arc::new(sites);
    }

    /// The location of instruction `pc` of function `func`.
    fn site_at(&self, func: usize, pc: usize) -> u32 {
        let sites = &self.sites[func];
        match sites.partition_point(|(start, _)| *start <= pc) {
            0 => 0,
            i => sites[i - 1].1,
        }
    }

    /// `err`, raised at instruction `pc` of function `func`, with where the program had got to.
    fn located_error(&self, err: CompileError, func: usize, pc: usize) -> CompileError {
        // Errors reading the input are not part of any statement.
        if err.is_fatal() {
            return err;
        }
        let mut calls: Vec<CallFrame> = self
            .stack
            .iter()
            .map(|(caller, Label(ret))| CallFrame {
                func: *caller as u32,
                // The instruction after the call may be in the next statement.
                site: self.site_at(*caller, ret.saturating_sub(1)),
            })
            .collect();
        let site = self.site_at(func, pc);
        calls.push(CallFrame {
            func: func as u32,
            site,
        });
        let input = self.core.worker_input();
        CompileError::new(render_runtime_error(&err.0, site, &calls, input))
    }

    pub(crate) fn set_uses_procinfo(&mut self, uses_procinfo: bool) {
        self.core.vars.uses_procinfo = uses_procinfo;
    }

    pub(crate) fn set_cancel_signal(&mut self, cancel_signal: CancelSignal) {
        self.core.cancel_signal = cancel_signal;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        instrs: Vec<Vec<Instr<'a>>>,
        main_func: Stage<usize>,
        num_workers: usize,
        regs: impl Fn(compile::Ty) -> usize,
        stdin: LR,
        ff: impl runtime::writers::FileFactory,
        used_fields: &FieldSet,
        named_columns: Option<Vec<&[u8]>>,
    ) -> Self {
        use compile::Ty::*;
        Interp {
            main_func,
            num_workers,
            instrs,
            stack: Default::default(),
            sites: Default::default(),
            floats: default_of(regs(Float)),
            ints: default_of(regs(Int)),
            // Unassigned string variables hold the uninitialized value.
            strs: Storage {
                regs: (0..regs(Str)).map(|_| runtime::Str::uninit()).collect(),
                stack: Default::default(),
            },
            core: Core::new(ff),

            line: Default::default(),
            read_files: runtime::FileRead::new(stdin, used_fields.clone(), named_columns),

            maps_int_float: default_of(regs(MapIntFloat)),
            maps_int_int: default_of(regs(MapIntInt)),
            maps_int_str: default_of(regs(MapIntStr)),

            maps_str_float: default_of(regs(MapStrFloat)),
            maps_str_int: default_of(regs(MapStrInt)),
            maps_str_str: default_of(regs(MapStrStr)),

            iters_int: default_of(regs(IterInt)),
            iters_str: default_of(regs(IterStr)),
        }
    }

    pub(crate) fn instrs(&self) -> &Vec<Vec<Instr<'a>>> {
        &self.instrs
    }

    fn format_arg(&self, (reg, ty): (NumTy, Ty), strnum: bool) -> Result<runtime::FormatArg<'a>> {
        Ok(match ty {
            Ty::Str => {
                let s = self.get(Reg::<Str<'a>>::from(reg)).clone();
                if strnum {
                    runtime::FormatArg::Strnum(s)
                } else {
                    s.into()
                }
            }
            Ty::Int => (*self.get(Reg::<Int>::from(reg))).into(),
            Ty::Float => (*self.get(Reg::<Float>::from(reg))).into(),
            Ty::Null => runtime::FormatArg::Null,
            _ => return err!("non-scalar (s)printf argument type {:?}", ty),
        })
    }

    /// The record this thread of a parallel program read last, see [`Core::last_record_pos`].
    fn last_record(&mut self) -> Option<(RecordPos, String)> {
        let pos = self.core.last_record_pos()?;
        let text = self
            .line
            .get_col(
                0,
                &self.core.vars.split_fs,
                &self.core.vars.ofs,
                &mut self.core.regexes,
            )
            .map(|s| s.to_string())
            .unwrap_or_default();
        Some((pos, text))
    }

    /// After the results of the workers are combined: `$0` (and so the fields and `NF`) in END
    /// is the record a serial run reads last, not the one this thread did.
    fn restore_last_record(&mut self) -> Result<()> {
        if let Some(text) = self.core.take_last_record() {
            self.line.set_col(
                0,
                &Str::from(text),
                &self.core.vars.split_fs,
                &mut self.core.regexes,
            )?;
        }
        Ok(())
    }

    fn reset_file_vars(&mut self) {
        self.core.vars.fnr = 0;
        self.core.vars.filename = self.read_files.stdin_filename().upcast();
        self.core.file_version = self.read_files.stdin_file_version();
        self.core.vars.load_message();
    }

    /// Run END (if any) after the other stages of a parallel program, then return the exit code:
    /// that of `exit`, if BEGIN, the main loop or END called it.
    fn run_end(&mut self, end: Option<usize>) -> Result<i32> {
        self.core.exiting = false;
        if let Some(end) = end {
            let rc = self.run_at(end)?;
            if rc != 0 {
                return Ok(rc);
            }
        }
        Ok(self.core.exit_code as i32)
    }

    /// The stages of a parallel program, run on this thread. `exit` in BEGIN skips the main loop.
    fn run_stages_serial(
        &mut self,
        begin: Option<usize>,
        main_loop: Option<usize>,
        end: Option<usize>,
    ) -> Result<i32> {
        for off in begin.into_iter().chain(main_loop) {
            if self.core.exiting {
                break;
            }
            let rc = self.run_at(off)?;
            if rc != 0 {
                return Ok(rc);
            }
        }
        self.run_end(end)
    }

    pub(crate) fn run_parallel(&mut self) -> Result<i32> {
        let (begin, middle, end) = match self.main_func {
            Stage::Par {
                begin,
                main_loop,
                end,
            } => (begin, main_loop, end),
            Stage::Main(_) => {
                return err!("unexpected Main-only configuration for parallel execution");
            }
        };
        if self.num_workers <= 1 || middle.is_none() {
            return self.run_stages_serial(begin, middle, end);
        }
        let handles = self.read_files.try_resize(self.num_workers - 1);
        if handles.is_empty() {
            return self.run_stages_serial(begin, middle, end);
        }
        let main_loop = middle.unwrap();
        if let Some(off) = begin {
            let rc = self.run_at(off)?;
            if rc != 0 {
                return Ok(rc);
            }
            if self.core.exiting {
                return self.run_end(end);
            }
        }
        if self.core.write_files.flush_stdout().is_err() {
            return Ok(1);
        }
        // With `--keep-order`, the workers (this thread included) hold back their stdout output
        // until the output of the chunks before theirs is written.
        self.core.write_files.start_ordered_output();
        // For handling the worker portion, we want to transfer the current stdin progress to a
        // worker thread, but to withhold any progress on other files open for read. We'll swap
        // these back in when we execute the `end` block, if there is one.
        let mut old_read_files = mem::take(&mut self.read_files.inputs);
        fn wrap_error<T, S>(r: std::result::Result<Result<T>, S>) -> Result<T> {
            match r {
                Ok(Ok(t)) => Ok(t),
                Ok(Err(e)) => Err(e),
                Err(_) => err!("error in executing worker thread"),
            }
        }
        let base_slots = self.core.base_slots();
        // The workers (this thread included) share the regexes they compile.
        self.core
            .regexes
            .join_shared(Arc::new(runtime::shared_regex::SharedRegexes::new()));
        let scope_res = scope(|s| {
            let (sender, receiver) = bounded(handles.len());
            let float_size = self.floats.regs.len();
            let ints_size = self.ints.regs.len();
            let strs_size = self.strs.regs.len();
            let maps_int_int_size = self.maps_int_int.regs.len();
            let maps_int_float_size = self.maps_int_float.regs.len();
            let maps_int_str_size = self.maps_int_str.regs.len();
            let maps_str_int_size = self.maps_str_int.regs.len();
            let maps_str_float_size = self.maps_str_float.regs.len();
            let maps_str_str_size = self.maps_str_str.regs.len();
            let iters_int_size = self.iters_int.regs.len();
            let iters_str_size = self.iters_str.regs.len();
            for (i, handle) in handles.into_iter().enumerate() {
                let sender = sender.clone();
                let core_shuttle = self.core.shuttle(i as Int + 2);
                let instrs = self.instrs.clone();
                let sites = self.sites.clone();
                s.spawn(move |_| {
                    if let Some(read_files) = handle() {
                        let mut interp = Interp {
                            main_func: Stage::Main(main_loop),
                            num_workers: 1,
                            instrs,
                            stack: Default::default(),
                            sites,
                            core: core_shuttle(),
                            line: Default::default(),
                            read_files,

                            floats: default_of(float_size),
                            ints: default_of(ints_size),
                            strs: default_of(strs_size),
                            maps_int_int: default_of(maps_int_int_size),
                            maps_int_float: default_of(maps_int_float_size),
                            maps_int_str: default_of(maps_int_str_size),
                            maps_str_int: default_of(maps_str_int_size),
                            maps_str_float: default_of(maps_str_float_size),
                            maps_str_str: default_of(maps_str_str_size),
                            iters_int: default_of(iters_int_size),
                            iters_str: default_of(iters_str_size),
                        };
                        runtime::writers::ordered::enter();
                        let res = interp.run_at(main_loop);
                        runtime::writers::ordered::leave();

                        // Ignore errors, as it means another thread executed with an error and we are
                        // exiting anyway.
                        let _ = match res {
                            Err(e) => {
                                // Stop the main thread and the other workers from reading the
                                // rest of the input, otherwise a streaming input never ends.
                                interp.core.cancel_signal.cancel(2);
                                sender.send(Err(e))
                            }
                            Ok(rc) => {
                                let record = interp.last_record();
                                sender.send(Ok(interp.core.extract_result(rc, record)))
                            }
                        };
                    }
                });
            }
            mem::drop(sender);
            self.core.vars.pid = 1;
            // On error, cancel the workers before leaving the scope: `scope` joins every worker,
            // and they would otherwise keep consuming (possibly unbounded) input.
            let cancel_signal = self.core.cancel_signal.clone();
            let cancel_on_err = |e: CompileError| {
                cancel_signal.cancel(2);
                e
            };
            Core::reset_last_record();
            runtime::writers::ordered::enter();
            let main_res = self.run_at(main_loop);
            runtime::writers::ordered::leave();
            let mut rc = main_res.map_err(cancel_on_err)?;
            self.core.vars.pid = 0;
            if let Some((pos, text)) = self.last_record() {
                let exit = self.core.exiting;
                self.core.keep_last_record(pos, text, exit, true);
            }
            while let Ok(res) = receiver.recv() {
                let res = res.map_err(cancel_on_err)?;
                let sub_rc = res.rc;
                self.core.combine(res, &base_slots);
                if rc == 0 && sub_rc != 0 {
                    rc = sub_rc;
                }
            }
            self.core.finish_input();
            self.core.finish_combine(&base_slots);
            self.restore_last_record()?;
            Ok(rc)
        });
        self.core.regexes.leave_shared();
        // Every worker has left: write the output still held back (after an `exit` or an error).
        runtime::writers::ordered::finish();
        let rc = wrap_error(scope_res)?;
        if rc != 0 {
            return Ok(rc);
        }
        if end.is_some() {
            mem::swap(&mut self.read_files.inputs, &mut old_read_files);
        }
        self.run_end(end)
    }

    pub(crate) fn run_serial(&mut self) -> Result<i32> {
        let offs: smallvec::SmallVec<[usize; 3]> = self.main_func.iter().cloned().collect();
        for off in offs.into_iter() {
            let rc = self.run_at(off)?;
            if rc != 0 {
                return Ok(rc);
            }
        }
        Ok(0)
    }

    pub(crate) fn run(&mut self) -> Result<i32> {
        match self.main_func {
            Stage::Main(_) => self.run_serial(),
            Stage::Par { .. } => self.run_parallel(),
        }
    }

    #[allow(clippy::never_loop)]
    pub(crate) fn run_at(&mut self, entry: usize) -> Result<i32> {
        let mut failed_at = (entry, 0);
        self.run_from(entry, &mut failed_at)
            .map_err(|err| self.located_error(err, failed_at.0, failed_at.1))
    }

    /// Applies `pick` (`min` or `max`) to the strings in `args`.
    fn pick_str(&self, args: &[Reg<Str<'a>>], pick: fn(&[&str]) -> String) -> String {
        let strs = args
            .iter()
            .map(|a| index(&self.strs, a).as_str())
            .collect::<smallvec::SmallVec<[_; 8]>>();
        let items = strs
            .iter()
            .map(|s| &**s)
            .collect::<smallvec::SmallVec<[&str; 8]>>();
        pick(&items)
    }

    /// Runs the program from the start of `cur_fn`. On an error, `failed_at` gets the function and
    /// instruction that failed.
    #[allow(clippy::never_loop)]
    fn run_from(&mut self, mut cur_fn: usize, failed_at: &mut (usize, usize)) -> Result<i32> {
        use Instr::*;
        let mut scratch: Vec<runtime::FormatArg> = Vec::new();
        // We are only accessing one vector at a time here, but it's hard to convince the borrow
        // checker of this fact, so we access the vectors through raw pointers.
        let mut instrs = (&mut self.instrs[cur_fn]) as *mut Vec<Instr<'a>>;
        let mut cur = 0;
        // Records where an error happened, on its way out.
        macro_rules! at {
            () => {
                |err: CompileError| {
                    *failed_at = (cur_fn, cur);
                    err
                }
            };
        }

        'outer: loop {
            // This somewhat ersatz structure is to allow 'cur' to be reassigned
            // in most but not all branches in the big match below.
            cur = loop {
                debug_assert!(cur < unsafe { (*instrs).len() });
                use Variable::*;
                match unsafe { (&(*instrs)).get_unchecked(cur) } {
                    StoreConstStr(sr, s) => {
                        let sr = *sr;
                        *self.get_mut(sr) = s.clone_str()
                    }
                    StoreConstInt(ir, i) => {
                        let ir = *ir;
                        *self.get_mut(ir) = *i
                    }
                    StoreConstFloat(fr, f) => {
                        let fr = *fr;
                        *self.get_mut(fr) = *f
                    }
                    IntToStr(sr, ir) => {
                        let s = runtime::convert::<_, Str>(*self.get(*ir));
                        let sr = *sr;
                        *self.get_mut(sr) = s;
                    }
                    FloatToStr(sr, fr) => {
                        let s = runtime::convert::<_, Str>(*self.get(*fr));
                        let sr = *sr;
                        *self.get_mut(sr) = s;
                    }
                    FloatToStrOfmt(sr, fr) => {
                        let s = Str::from_float_output(*self.get(*fr));
                        let sr = *sr;
                        *self.get_mut(sr) = s;
                    }
                    FloatToStrExact(sr, fr) => {
                        let s = Str::from(runtime::numfmt::float_to_text(*self.get(*fr)));
                        let sr = *sr;
                        *self.get_mut(sr) = s;
                    }
                    Uuid(dst, version) => {
                        let version = index(&self.strs, version);
                        let res = Str::from(runtime::math_util::uuid(&version.as_str()));
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    SnowFlake(dst, machine_id) => {
                        let machine_id: i64 = *self.get(*machine_id);
                        let res = runtime::math_util::snowflake(machine_id);
                        let dst = *dst;
                        *self.get_mut(dst) = res
                    }
                    Ulid(dst) => {
                        let ulid = Str::from(runtime::math_util::ulid());
                        *index_mut(&mut self.strs, dst) = ulid;
                    }
                    Tsid(dst) => {
                        let tsid = Str::from(runtime::math_util::tsid());
                        *index_mut(&mut self.strs, dst) = tsid;
                    }
                    Whoami(dst) => {
                        let username = Str::from(whoami::username().unwrap_or("".to_owned()));
                        *index_mut(&mut self.strs, dst) = username;
                    }
                    Version(dst) => {
                        let zawk_version = Str::from(builtins::VERSION);
                        *index_mut(&mut self.strs, dst) = zawk_version;
                    }
                    Os(dst) => {
                        let os = Str::from(runtime::os_util::os());
                        *index_mut(&mut self.strs, dst) = os;
                    }
                    OsFamily(dst) => {
                        let os_family = Str::from(runtime::os_util::os_family());
                        *index_mut(&mut self.strs, dst) = os_family;
                    }
                    Arch(dst) => {
                        let arch = Str::from(runtime::os_util::arch());
                        *index_mut(&mut self.strs, dst) = arch;
                    }
                    Pwd(dst) => {
                        let pwd = Str::from(runtime::os_util::pwd());
                        *index_mut(&mut self.strs, dst) = pwd;
                    }
                    UserHome(dst) => {
                        let user_home = Str::from(runtime::os_util::user_home());
                        *index_mut(&mut self.strs, dst) = user_home;
                    }
                    GetEnv(dst, name, default_value) => {
                        let name = index(&self.strs, name);
                        let default_value = index(&self.strs, default_value);
                        let value =
                            runtime::os_util::getenv(&name.as_str(), &default_value.as_str());
                        *index_mut(&mut self.strs, dst) = value.into();
                    }
                    LocalIp(dst) => {
                        let local_ip = Str::from(runtime::network::local_ip());
                        *index_mut(&mut self.strs, dst) = local_ip;
                    }
                    SystimeMs(dst) => {
                        let ms = runtime::date_time::systime_ms();
                        let dst = *dst;
                        *self.get_mut(dst) = ms;
                    }
                    Text(op, dst, a, b, c) => {
                        let res = runtime::text_funcs::eval_str(
                            *op,
                            index(&self.strs, a),
                            index(&self.strs, b),
                            index(&self.strs, c),
                        );
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    Ord(dst, s) => {
                        let res = index(&self.strs, s).with_bytes(runtime::text_funcs::ord);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Bar(dst, x, min, max, width) => {
                        let res = runtime::text_funcs::bar(
                            *self.get(*x),
                            *self.get(*min),
                            *self.get(*max),
                            *self.get(*width),
                        );
                        *index_mut(&mut self.strs, dst) = res.into();
                    }
                    Systime(dst) => {
                        let now = SystemTime::now()
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .unwrap();
                        let result: u64 = now.as_secs();
                        let ir = *dst;
                        *self.get_mut(ir) = result as Int;
                    }
                    Encode(dst, format, text) => {
                        let format = index(&self.strs, format);
                        let text = index(&self.strs, text);
                        let dt_text = text
                            .with_bytes(|bs| runtime::encoding::encode_bytes(&format.as_str(), bs));
                        *index_mut(&mut self.strs, dst) = Str::from_bytes(&dt_text);
                    }
                    Decode(dst, format, text) => {
                        let format = index(&self.strs, format);
                        let text = index(&self.strs, text);
                        let dt_text = text.with_bytes(|bs| runtime::encoding::decode(&format.as_str(), bs));
                        *index_mut(&mut self.strs, dst) = Str::from_bytes(&dt_text);
                    }
                    Digest(dst, algorithm, text) => {
                        let algorithm = index(&self.strs, algorithm);
                        let text = index(&self.strs, text);
                        let dt_text =
                            text.with_bytes(|bs| runtime::crypto::digest(&algorithm.as_str(), bs));
                        *index_mut(&mut self.strs, dst) = dt_text.into();
                    }
                    Escape(dst, format, text) => {
                        let format = index(&self.strs, format);
                        let text = index(&self.strs, text);
                        let escaped_text = text.escape(format);
                        *index_mut(&mut self.strs, dst) = escaped_text;
                    }
                    Color(dst, spec, text) => {
                        let spec = index(&self.strs, spec);
                        let text = index(&self.strs, text);
                        let colored_text = text.color(spec);
                        *index_mut(&mut self.strs, dst) = colored_text;
                    }
                    Hmac(dst, algorithm, key, text) => {
                        let algorithm = index(&self.strs, algorithm);
                        let key = index(&self.strs, key);
                        let text = index(&self.strs, text);
                        let dt_text = key.with_bytes(|key| {
                            text.with_bytes(|bs| {
                                runtime::crypto::hmac(&algorithm.as_str(), key, bs)
                            })
                        });
                        *index_mut(&mut self.strs, dst) = dt_text.into();
                    }
                    Jwt(dst, algorithm, key, payload) => {
                        let algorithm = index(&self.strs, algorithm);
                        let key = index(&self.strs, key);
                        let payload = self.get(*payload);
                        let token =
                            runtime::crypto::jwt(&algorithm.as_str(), &key.as_str(), payload);
                        *index_mut(&mut self.strs, dst) = token.into();
                    }
                    Dejwt(dst, key, token) => {
                        let key = index(&self.strs, key);
                        let token = index(&self.strs, token);
                        let res = runtime::crypto::dejwt(&key.as_str(), &token.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Encrypt(dst, mode, plain_text, key) => {
                        let mode = index(&self.strs, mode);
                        let plain_text = index(&self.strs, plain_text);
                        let key = index(&self.strs, key);
                        let encrypted_text = plain_text.with_bytes(|bs| {
                            runtime::crypto::encrypt(&mode.as_str(), bs, &key.as_str())
                        });
                        *index_mut(&mut self.strs, dst) = encrypted_text.into();
                    }
                    Decrypt(dst, mode, encrypted_text, key) => {
                        let mode = index(&self.strs, mode);
                        let encrypted_text = index(&self.strs, encrypted_text);
                        let key = index(&self.strs, key);
                        let plain_text = runtime::crypto::decrypt(
                            &mode.as_str(),
                            &encrypted_text.as_str(),
                            &key.as_str(),
                        );
                        *index_mut(&mut self.strs, dst) = Str::from_bytes(&plain_text);
                    }
                    Strftime(dst, format, timestamp, flags, tz) => {
                        let format = index(&self.strs, format);
                        let dt_text = runtime::date_time::awk_strftime(
                            &self.core.vars.procinfo,
                            format,
                            *self.get(*timestamp),
                            *self.get(*flags),
                            index(&self.strs, tz),
                        );
                        *index_mut(&mut self.strs, dst) = dt_text.into();
                    }
                    Mktime(dst, date_time_text, utc, timezone) => {
                        let dt_text = index(&self.strs, date_time_text);
                        let utc = *self.get(*utc) != 0;
                        let dt_timezone: i64 = *self.get(*timezone);
                        let result =
                            runtime::date_time::mktime(&dt_text.as_str(), utc, dt_timezone);
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    Duration(dst, expr) => {
                        let expr = index(&self.strs, expr);
                        let result = runtime::date_time::duration(&expr.as_str());
                        let ir = *dst;
                        *self.get_mut(ir) = result as Int;
                    }
                    Strptime(dst, text, format, timezone) => {
                        let text = index(&self.strs, text);
                        let format = index(&self.strs, format);
                        let timezone = index(&self.strs, timezone);
                        let result = runtime::date_time::strptime(
                            &text.as_str(),
                            &format.as_str(),
                            &timezone.as_str(),
                        );
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    UuidExtractTimestamp(dst, id, epoch_ms) => {
                        let id = index(&self.strs, id);
                        let epoch_ms = *self.get(*epoch_ms);
                        let result =
                            runtime::math_util::uuid_extract_timestamp(&id.as_str(), epoch_ms);
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    DateAdd(dst, timestamp, n, unit) => {
                        let timestamp = *self.get(*timestamp);
                        let n = *self.get(*n);
                        let unit = index(&self.strs, unit);
                        let result = runtime::date_time::date_add(timestamp, n, &unit.as_str());
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    DateAddStr(dst, date_time_text, n, unit) => {
                        let date_time_text = index(&self.strs, date_time_text);
                        let n = *self.get(*n);
                        let unit = index(&self.strs, unit);
                        let result = runtime::date_time::date_add_str(
                            &date_time_text.as_str(),
                            n,
                            &unit.as_str(),
                        );
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    DateDiff(dst, unit, start, end) => {
                        let unit = index(&self.strs, unit);
                        let start = *self.get(*start);
                        let end = *self.get(*end);
                        let result = runtime::date_time::date_diff(&unit.as_str(), start, end);
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    DateTrunc(dst, unit, timestamp) => {
                        let unit = index(&self.strs, unit);
                        let timestamp = *self.get(*timestamp);
                        let result = runtime::date_time::date_trunc(&unit.as_str(), timestamp);
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    ToIso8601(dst, timestamp) => {
                        let timestamp = *self.get(*timestamp);
                        *index_mut(&mut self.strs, dst) =
                            runtime::date_time::to_iso8601(timestamp).into();
                    }
                    ToIso8601Str(dst, date_time_text) => {
                        let result = runtime::date_time::to_iso8601_str(
                            &index(&self.strs, date_time_text).as_str(),
                        );
                        *index_mut(&mut self.strs, dst) = result.into();
                    }
                    DateDiffStr(dst, unit, start, end) => {
                        let unit = index(&self.strs, unit);
                        let start = index(&self.strs, start);
                        let end = index(&self.strs, end);
                        let result = runtime::date_time::date_diff_str(
                            &unit.as_str(),
                            &start.as_str(),
                            &end.as_str(),
                        );
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    DateTruncStr(dst, unit, date_time_text) => {
                        let unit = index(&self.strs, unit);
                        let date_time_text = index(&self.strs, date_time_text);
                        let result = runtime::date_time::date_trunc_str(
                            &unit.as_str(),
                            &date_time_text.as_str(),
                        );
                        let ir = *dst;
                        *self.get_mut(ir) = result;
                    }
                    MkBool(dst, text) => {
                        let text = index(&self.strs, text);
                        let result = runtime::math_util::mkbool(&text.as_str());
                        let ir = *dst;
                        *self.get_mut(ir) = result as Int;
                    }
                    MkPassword(dst, len) => {
                        let len: i64 = *self.get(*len);
                        let password =
                            runtime::string_util::generate_password(len).map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = password.into();
                    }
                    Fend(dst, src) => {
                        let res = index(&self.strs, src).fend();
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    Decimal(op, dst, a, b, c, d) => {
                        let res = runtime::decimal::eval(
                            *op,
                            &index(&self.strs, a).as_str(),
                            &index(&self.strs, b).as_str(),
                            &index(&self.strs, c).as_str(),
                            &index(&self.strs, d).as_str(),
                        );
                        *index_mut(&mut self.strs, dst) = Str::from(res);
                    }
                    DecCmp(dst, a, b) => {
                        let res = runtime::decimal::cmp(
                            &index(&self.strs, a).as_str(),
                            &index(&self.strs, b).as_str(),
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MapStrIntEval(dst, formula, context) => {
                        let formula = index(&self.strs, formula);
                        let context = self.get(*context);
                        let res = runtime::math_util::eval_int_context(&formula.as_str(), context);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MapStrFloatEval(dst, formula, context) => {
                        let formula = index(&self.strs, formula);
                        let context = self.get(*context);
                        let res =
                            runtime::math_util::eval_float_context(&formula.as_str(), context);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MapStrStrEval(dst, formula, context) => {
                        let formula = index(&self.strs, formula);
                        let context = self.get(*context);
                        let res = runtime::math_util::eval_context(&formula.as_str(), context);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Eval(dst, formula) => {
                        let formula = index(&self.strs, formula);
                        let res = runtime::math_util::eval(&formula.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Url(dst, src) => {
                        let res = index(&self.strs, src).url();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Pairs(dst, src, pair_sep, kv_sep) => {
                        let src = index(&self.strs, src);
                        let pair_sep = index(&self.strs, pair_sep);
                        let kv_sep = index(&self.strs, kv_sep);
                        let res = runtime::string_util::pairs(
                            &src.as_text(),
                            &pair_sep.as_text(),
                            &kv_sep.as_text(),
                        )
                        .unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Parse(dst, text, template) => {
                        let text = index(&self.strs, text);
                        let template = index(&self.strs, template);
                        let res =
                            runtime::string_util::parse(&text.as_text(), &template.as_text())
                                .unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    RegexParse(dst, text, template) => {
                        let text = index(&self.strs, text);
                        let template = index(&self.strs, template);
                        let res =
                            runtime::string_util::rparse(&text.as_text(), &template.as_text())
                                .unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Grok(dst, text, pattern, defs) => {
                        let text = index(&self.strs, text);
                        let pattern = index(&self.strs, pattern);
                        let defs = index(&self.strs, defs);
                        let res = runtime::string_util::grok(
                            &text.as_text(),
                            &pattern.as_text(),
                            &defs.as_text(),
                        )
                        .unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Record(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::string_util::record(&src.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Message(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::string_util::message(&src.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    SemVer(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::math_util::semver(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Path(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::os_util::path(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DataUrl(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::encoding::data_url(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DateTime(dst, timestamp) => {
                        let timestamp = index(&self.strs, timestamp);
                        let result = runtime::date_time::datetime(&timestamp.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = result;
                    }
                    Shlex(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::math_util::shlex(&text.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Tuple(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::math_util::tuple(&text.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Flags(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::math_util::flags(&text.as_text()).unescape_keys(|v| v);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    ParseArray(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::math_util::parse_array(&text.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Hex2Rgb(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::math_util::hex2rgb(&text.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Rgb2Hex(dst, red, green, blue) => {
                        let red: i64 = *self.get(*red);
                        let green: i64 = *self.get(*green);
                        let blue: i64 = *self.get(*blue);
                        let res = runtime::math_util::rgb2hex(red, green, blue);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    Variant(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::math_util::variant(&src.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Func(dst, text) => {
                        let text = index(&self.strs, text);
                        let res = runtime::string_util::func(&text.as_text()).unescape_text();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    HttpGet(dst, url, headers) => {
                        let url = index(&self.strs, url);
                        let headers = self.get(*headers);
                        let res = runtime::network::http_get(&url.as_str(), headers);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    HttpPost(dst, url, body, headers) => {
                        let url = index(&self.strs, url);
                        let headers = self.get(*headers);
                        let body = index(&self.strs, body);
                        let res = runtime::network::http_post(&url.as_str(), headers, body);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    SendMail(from, to, subject, body, url) => {
                        let from = index(&self.strs, from);
                        let to = index(&self.strs, to);
                        let subject = index(&self.strs, subject);
                        let body = index(&self.strs, body);
                        let url = index(&self.strs, url);
                        runtime::network::send_mail(
                            &from.as_str(),
                            &to.as_str(),
                            &subject.as_str(),
                            &body.as_str(),
                            &url.as_str(),
                        );
                    }
                    S3Get(dst, bucket, object_name) => {
                        let bucket = index(&self.strs, bucket);
                        let object_name = index(&self.strs, object_name);
                        let body = runtime::s3::s3_get(&bucket.as_str(), &object_name.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(body);
                    }
                    S3Put(dst, bucket, object_name, body) => {
                        let bucket = index(&self.strs, bucket);
                        let object_name = index(&self.strs, object_name);
                        let body = index(&self.strs, body);
                        let etag = runtime::s3::s3_put(
                            &bucket.as_str(),
                            &object_name.as_str(),
                            &body.as_str(),
                        );
                        *index_mut(&mut self.strs, dst) = Str::from(etag);
                    }
                    FromJson(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::json::from_json(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    JsonFlatten(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::json::json_flatten(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MapIntIntToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_int_int_to_json(arr));
                    }
                    MapIntIntToStrs(dst, arr) => {
                        let res = runtime::numfmt::exact_str_map_int(self.get(*arr));
                        *self.get_mut(*dst) = res;
                    }
                    MapIntFloatToStrs(dst, arr) => {
                        let res = runtime::numfmt::exact_str_map_float(self.get(*arr));
                        *self.get_mut(*dst) = res;
                    }
                    MapStrIntToStrs(dst, arr) => {
                        let res = runtime::numfmt::exact_str_map_int(self.get(*arr));
                        *self.get_mut(*dst) = res;
                    }
                    MapStrFloatToStrs(dst, arr) => {
                        let res = runtime::numfmt::exact_str_map_float(self.get(*arr));
                        *self.get_mut(*dst) = res;
                    }
                    MapIntFloatToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_int_float_to_json(arr));
                    }
                    MapIntStrToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_int_str_to_json(arr));
                    }
                    MapStrIntToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_str_int_to_json(arr));
                    }
                    MapStrFloatToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_str_float_to_json(arr));
                    }
                    MapStrStrToJson(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::map_str_str_to_json(arr));
                    }
                    StrToJson(dst, text) => {
                        let text = self.get(*text);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::str_to_json(&text.as_str()));
                    }
                    IntToJson(dst, num) => {
                        let num = *self.get(*num);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(num.to_string());
                    }
                    FloatToJson(dst, num) => {
                        let num = *self.get(*num);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::json::float_to_json(num));
                    }
                    NullToJson(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from("null");
                    }
                    JsonValue(dst, json_text, json_path) => {
                        let json_text = index(&self.strs, json_text);
                        let json_path = index(&self.strs, json_path);
                        let res =
                            runtime::json::json_value(&json_text.as_str(), &json_path.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    JsonHas(dst, json_text, key) => {
                        let json_text = index(&self.strs, json_text);
                        let key = index(&self.strs, key);
                        let res = runtime::json::json_has(&json_text.as_str(), &key.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    JsonGet(dst, json_text, key) => {
                        let json_text = index(&self.strs, json_text);
                        let key = index(&self.strs, key);
                        let res = runtime::json::json_get(&json_text.as_str(), &key.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    JsonSet(dst, json_text, key, value) => {
                        let json_text = index(&self.strs, json_text);
                        let key = index(&self.strs, key);
                        let value = index(&self.strs, value);
                        let res = runtime::json::json_set(
                            &json_text.as_str(),
                            &key.as_str(),
                            &value.as_str(),
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    JsonDel(dst, json_text, key) => {
                        let json_text = index(&self.strs, json_text);
                        let key = index(&self.strs, key);
                        let res = runtime::json::json_del(&json_text.as_str(), &key.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    JsonQuery(dst, json_text, json_path) => {
                        let json_text = index(&self.strs, json_text);
                        let json_path = index(&self.strs, json_path);
                        let res =
                            runtime::json::json_query(&json_text.as_str(), &json_path.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    HtmlValue(dst, html_text, selector) => {
                        let html_text = index(&self.strs, html_text);
                        let selector = index(&self.strs, selector);
                        let res =
                            runtime::html::html_value(&html_text.as_str(), &selector.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    HtmlQuery(dst, html_text, selector) => {
                        let html_text = index(&self.strs, html_text);
                        let selector = index(&self.strs, selector);
                        let res =
                            runtime::html::html_query(&html_text.as_str(), &selector.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    XmlValue(dst, xml_text, xpath) => {
                        let xml_text = index(&self.strs, xml_text);
                        let xpath = index(&self.strs, xpath);
                        let res = runtime::html::xml_value(&xml_text.as_str(), &xpath.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(res);
                    }
                    XmlQuery(dst, xml_text, xpath) => {
                        let xml_text = index(&self.strs, xml_text);
                        let xpath = index(&self.strs, xpath);
                        let res = runtime::html::xml_query(&xml_text.as_str(), &xpath.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DumpMapIntInt(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapIntInt: {}", runtime::json::map_int_int_to_json(arr));
                    }
                    DumpMapIntFloat(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapIntFloat: {}", runtime::json::map_int_float_to_json(arr));
                    }
                    DumpMapIntStr(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapIntStr: {}", runtime::json::map_int_str_to_json(arr));
                    }
                    DumpMapStrInt(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapStrInt: {}", runtime::json::map_str_int_to_json(arr));
                    }
                    DumpMapStrFloat(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapStrFloat: {}", runtime::json::map_str_float_to_json(arr));
                    }
                    DumpMapStrStr(arr) => {
                        let arr = self.get(*arr);
                        eprintln!("MapStrStr: {}", runtime::json::map_str_str_to_json(arr));
                    }
                    DumpStr(text) => {
                        let text = self.get(*text);
                        eprintln!("Str: {}", text.as_str());
                    }
                    DumpInt(num) => {
                        let num = *self.get(*num);
                        eprintln!("Int: {}", num);
                    }
                    DumpFloat(num) => {
                        let num = *self.get(*num);
                        eprintln!("Float: {}", num);
                    }
                    DumpNull() => {
                        eprintln!("Null");
                    }
                    MapIntIntJoin(dst, arr, sep) => {
                        let arr = self.get(*arr);
                        let sep = self.get(*sep);
                        let value = runtime::math_util::map_int_int_join(arr, &sep.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(value);
                    }
                    MapIntFloatJoin(dst, arr, sep) => {
                        let arr = self.get(*arr);
                        let sep = self.get(*sep);
                        let value = runtime::math_util::map_int_float_join(arr, &sep.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(value);
                    }
                    MapIntStrJoin(dst, arr, sep) => {
                        let arr = self.get(*arr);
                        let sep = self.get(*sep);
                        let value = runtime::math_util::map_int_str_join(arr, &sep.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(value);
                    }
                    MapIntIntMax(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_int_max(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntFloatMax(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_float_max(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntIntMin(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_int_min(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntFloatMin(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_float_min(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntIntSum(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = match runtime::math_util::map_int_int_sum(arr) {
                            Some(x) => x,
                            None => return err!("{}", runtime::INT_OVERFLOW_MSG).map_err(at!()),
                        };
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntFloatSum(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_float_sum(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    MapIntFloatMean(dst, arr) => {
                        let arr = self.get(*arr);
                        let value = runtime::math_util::map_int_float_mean(arr);
                        let dst = *dst;
                        *self.get_mut(dst) = value;
                    }
                    FromCsv(dst, src) => {
                        let src = index(&self.strs, src);
                        let res = runtime::csv::from_csv(&src.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MapIntIntToCsv(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::csv::map_int_int_to_csv(arr));
                    }
                    MapIntFloatToCsv(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::csv::map_int_float_to_csv(arr));
                    }
                    MapIntStrToCsv(dst, arr) => {
                        let arr = self.get(*arr);
                        let dst = *dst;
                        *self.get_mut(dst) = Str::from(runtime::csv::map_int_str_to_csv(arr));
                    }
                    KvGet(dst, namespace, key) => {
                        let namespace = index(&self.strs, namespace);
                        let key = index(&self.strs, key);
                        let value = runtime::kv::kv_get(&namespace.as_str(), &key.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(value);
                    }
                    KvPut(namespace, key, value) => {
                        let namespace = index(&self.strs, namespace);
                        let key = index(&self.strs, key);
                        let value = index(&self.strs, value);
                        runtime::kv::kv_put(&namespace.as_str(), &key.as_str(), &value.as_str());
                    }
                    KvDelete(namespace, key) => {
                        let namespace = index(&self.strs, namespace);
                        let key = index(&self.strs, key);
                        runtime::kv::kv_delete(&namespace.as_str(), &key.as_str());
                    }
                    KvClear(namespace) => {
                        let namespace = index(&self.strs, namespace);
                        runtime::kv::kv_clear(&namespace.as_str());
                    }
                    ReadAll(dst, path) => {
                        let path = index(&self.strs, path);
                        let value = runtime::string_util::read_all(&path.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(value);
                    }
                    WriteAll(path, content) => {
                        let path = index(&self.strs, path);
                        let content = index(&self.strs, content);
                        runtime::string_util::write_all(&path.as_str(), &content.as_str());
                    }
                    ReadConfig(dst, path) => {
                        let path = index(&self.strs, path);
                        let res = runtime::config_util::read_config(&path.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    LogDebug(message) => {
                        let file_name = &self.core.vars.filename;
                        let message = index(&self.strs, message);
                        runtime::logging::log_debug(&file_name.as_str(), &message.as_str());
                    }
                    LogInfo(message) => {
                        let file_name = &self.core.vars.filename;
                        let message = index(&self.strs, message);
                        runtime::logging::log_info(&file_name.as_str(), &message.as_str());
                    }
                    LogWarn(message) => {
                        let file_name = &self.core.vars.filename;
                        let message = index(&self.strs, message);
                        runtime::logging::log_warn(&file_name.as_str(), &message.as_str());
                    }
                    LogError(message) => {
                        let file_name = &self.core.vars.filename;
                        let message = index(&self.strs, message);
                        runtime::logging::log_error(&file_name.as_str(), &message.as_str());
                    }
                    SqliteQuery(dst, db_path, sql, params) => {
                        let db_path = index(&self.strs, db_path);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res = runtime::sqlite::sqlite_query(
                            &db_path.as_str(),
                            &sql.as_str(),
                            params,
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    SqliteExecute(dst, db_path, sql, params) => {
                        let db_path = index(&self.strs, db_path);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res = runtime::sqlite::sqlite_execute(
                            &db_path.as_str(),
                            &sql.as_str(),
                            params,
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MysqlQuery(dst, db_url, sql, params) => {
                        let db_url = index(&self.strs, db_url);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res =
                            runtime::mysql::mysql_query(&db_url.as_str(), &sql.as_str(), params);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    MysqlExecute(dst, db_url, sql, params) => {
                        let db_url = index(&self.strs, db_url);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res = runtime::mysql::mysql_execute(
                            &db_url.as_str(),
                            &sql.as_str(),
                            params,
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    PgQuery(dst, db_url, sql, params) => {
                        let db_url = index(&self.strs, db_url);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res =
                            runtime::postgres::pg_query(&db_url.as_str(), &sql.as_str(), params);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    PgExecute(dst, db_url, sql, params) => {
                        let db_url = index(&self.strs, db_url);
                        let sql = index(&self.strs, sql);
                        let params = self.get(*params);
                        let res = runtime::postgres::pg_execute(
                            &db_url.as_str(),
                            &sql.as_str(),
                            params,
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Publish(namespace, body) => {
                        let namespace = index(&self.strs, namespace);
                        let body = index(&self.strs, body);
                        runtime::network::publish(&namespace.as_str(), &body.as_str());
                    }
                    BloomFilterInsert(item, group) => {
                        let item = index(&self.strs, item);
                        let group = index(&self.strs, group);
                        item.with_bytes(|item| {
                            runtime::encoding::bf_insert(item, &group.as_str())
                        });
                    }
                    BloomFilterContains(dst, item, group) => {
                        let item = index(&self.strs, item);
                        let group = index(&self.strs, group);
                        let res = item.with_bytes(|item| {
                            runtime::encoding::bf_contains(item, &group.as_str())
                        });
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    BloomFilterContainsWithInsert(dst, item, group) => {
                        let item = index(&self.strs, item);
                        let group = index(&self.strs, group);
                        let res = item.with_bytes(|item| {
                            runtime::encoding::bf_icontains(item, &group.as_str())
                        });
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Jev(dst, record, instructions, threshold) => {
                        let record = index(&self.strs, record);
                        let instructions = index(&self.strs, instructions);
                        let threshold = *index(&self.floats, threshold);
                        let res = runtime::jev_functions::jev(
                            &record.as_str(),
                            &instructions.as_str(),
                            threshold,
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    JevProb(dst, record, instructions) => {
                        let record = index(&self.strs, record);
                        let instructions = index(&self.strs, instructions);
                        let res = runtime::jev_functions::jev_prob(
                            &record.as_str(),
                            &instructions.as_str(),
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    JevChoice(dst, record, instructions, options) => {
                        let record = index(&self.strs, record);
                        let instructions = index(&self.strs, instructions);
                        let options = index(&self.strs, options);
                        let res = runtime::jev_functions::jev_choice(
                            &record.as_str(),
                            &instructions.as_str(),
                            &options.as_str(),
                        );
                        *index_mut(&mut self.strs, dst) = Str::from(res);
                    }
                    JevScore(dst, record, instructions, levels) => {
                        let record = index(&self.strs, record);
                        let instructions = index(&self.strs, instructions);
                        let levels = index(&self.strs, levels);
                        let res = runtime::jev_functions::jev_score(
                            &record.as_str(),
                            &instructions.as_str(),
                            &levels.as_str(),
                        );
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Fake(dst, data, locale) => {
                        let data = index(&self.strs, data);
                        let locale = index(&self.strs, locale);
                        let res = runtime::faker::fake(&data.as_str(), &locale.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(res);
                    }
                    Min(dst, args) => {
                        let res = self.pick_str(args, runtime::math_util::min);
                        *index_mut(&mut self.strs, dst) = Str::from(res);
                    }
                    MinMaxInt(dst, args, is_max) => {
                        let items = args
                            .iter()
                            .map(|a| *index(&self.ints, a))
                            .collect::<smallvec::SmallVec<[Int; 8]>>();
                        *index_mut(&mut self.ints, dst) =
                            runtime::math_util::pick_int(&items, *is_max);
                    }
                    MinMaxFloat(dst, args, is_max) => {
                        let items = args
                            .iter()
                            .map(|a| *index(&self.floats, a))
                            .collect::<smallvec::SmallVec<[Float; 8]>>();
                        *index_mut(&mut self.floats, dst) =
                            runtime::math_util::pick_float(&items, *is_max);
                    }
                    Max(dst, args) => {
                        let res = self.pick_str(args, runtime::math_util::max);
                        *index_mut(&mut self.strs, dst) = Str::from(res);
                    }
                    RowHash(dst, args) => {
                        let cols = args
                            .iter()
                            .map(|a| index(&self.strs, a))
                            .collect::<smallvec::SmallVec<[&Str; 8]>>();
                        *index_mut(&mut self.ints, dst) = runtime::crypto::row_hash(&cols);
                    }
                    Bucket(dst, x, edges) => {
                        let x = *index(&self.floats, x);
                        let edges = edges
                            .iter()
                            .map(|e| *index(&self.floats, e))
                            .collect::<smallvec::SmallVec<[Float; 8]>>();
                        *index_mut(&mut self.ints, dst) = runtime::math_util::bucket(x, &edges);
                    }
                    DfStr(op, dst, args) => {
                        let vals: smallvec::SmallVec<[Str<'a>; 4]> =
                            args.iter().map(|a| index(&self.strs, a).clone()).collect();
                        let refs: smallvec::SmallVec<[&Str<'a>; 4]> = vals.iter().collect();
                        // An error writing the output ends the program silently, as for print.
                        let res = match runtime::df::call_str(&mut self.core, *op, &refs) {
                            Ok(res) => res,
                            Err(_) => return Ok(0),
                        };
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    DfInt(op, dst, args) => {
                        let vals: smallvec::SmallVec<[Str<'a>; 4]> =
                            args.iter().map(|a| index(&self.strs, a).clone()).collect();
                        let refs: smallvec::SmallVec<[&Str<'a>; 4]> = vals.iter().collect();
                        let res = match runtime::df::call_int(&mut self.core, *op, &refs) {
                            Ok(res) => res,
                            Err(_) => return Ok(0),
                        };
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DfColumns(dst, d, arr) => {
                        let d = index(&self.strs, d);
                        let arr = index(&self.maps_int_str, arr);
                        let res = runtime::df::columns(d, arr);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DfCol(dst, d, col, arr) => {
                        let d = index(&self.strs, d);
                        let col = index(&self.strs, col);
                        let arr = index(&self.maps_int_str, arr);
                        let res = runtime::df::col(d, col, arr);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DfRow(dst, d, row, arr) => {
                        let d = index(&self.strs, d);
                        let row = index(&self.strs, row);
                        let arr = index(&self.maps_str_str, arr);
                        let res = runtime::df::row(d, row, arr);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DfToMap(dst, d, key, val, arr) => {
                        let d = index(&self.strs, d);
                        let key = index(&self.strs, key);
                        let val = index(&self.strs, val);
                        let arr = index(&self.maps_str_str, arr);
                        let res = runtime::df::to_map(d, key, val, arr);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    DfFromArray(dst, arr, names) => {
                        let arr = index(&self.maps_str_str, arr);
                        let names = index(&self.strs, names);
                        let res = runtime::df::from_array(arr, names);
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    Seq(dst, start, step, end) => {
                        let start: Float = *self.get(*start);
                        let step: Float = *self.get(*step);
                        let end: Float = *self.get(*end);
                        let res = runtime::math_util::seq(start, step, end).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Uniq(dst, src, param) => {
                        let src = self.get(*src);
                        let param = index(&self.strs, param);
                        let res = runtime::math_util::uniq(src, &param.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    UniqInt(dst, src, param) => {
                        let src = self.get(*src);
                        let param = index(&self.strs, param);
                        let res = runtime::math_util::uniq(src, &param.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    UniqFloat(dst, src, param) => {
                        let src = self.get(*src);
                        let param = index(&self.strs, param);
                        let res = runtime::math_util::uniq(src, &param.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Trim(dst, src, pat) => {
                        let src = index(&self.strs, src);
                        let pat = index(&self.strs, pat);
                        let dt_text = src.trim(pat);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Truncate(dst, src, len, place_holder) => {
                        let src = index(&self.strs, src);
                        let len = *self.get(*len);
                        let place_holder = index(&self.strs, place_holder);
                        let truncated_text = src.truncate(len, place_holder);
                        *index_mut(&mut self.strs, dst) = truncated_text;
                    }
                    Strtonum(dst, text) => {
                        let text = index(&self.strs, text);
                        let num = text.with_bytes(runtime::str_to_num);
                        let dst = *dst;
                        *self.get_mut(dst) = num;
                    }
                    AwkStrtonum(dst, text, strnum) => {
                        let num = index(&self.strs, text)
                            .with_bytes(|bs| runtime::math_util::awk_strtonum(bs, *strnum));
                        let dst = *dst;
                        *self.get_mut(dst) = num;
                    }
                    FormatBytes(dst, size) => {
                        let size = *self.get(*size);
                        let text = runtime::math_util::format_bytes(size);
                        *index_mut(&mut self.strs, dst) = Str::from(text);
                    }
                    ToBytes(dst, text) => {
                        let text = index(&self.strs, text);
                        let size = runtime::math_util::to_bytes(&text.as_str());
                        let dst = *dst;
                        *self.get_mut(dst) = size;
                    }
                    StartsWith(dst, text, prefix) => {
                        let text = index(&self.strs, text);
                        let prefix = index(&self.strs, prefix);
                        let res = text.has_prefix(prefix) as Int;
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    EndsWith(dst, text, suffix) => {
                        let text = index(&self.strs, text);
                        let suffix = index(&self.strs, suffix);
                        let res = text.has_suffix(suffix) as Int;
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    TextContains(dst, text, child) => {
                        let text = index(&self.strs, text);
                        let child = index(&self.strs, child);
                        let res = text.has_substr(child) as Int;
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    EqIgnoreCase(dst, left, right) => {
                        let left = index(&self.strs, left);
                        let right = index(&self.strs, right);
                        let res = left.eq_ignore_case(right) as Int;
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Capitalize(dst, text) => {
                        let dt_text = index(&self.strs, text).capitalize();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    UnCapitalize(dst, text) => {
                        let dt_text = index(&self.strs, text).uncapitalize();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    CamelCase(dst, text) => {
                        let dt_text = index(&self.strs, text).camel_case();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    KebabCase(dst, text) => {
                        let dt_text = index(&self.strs, text).kebab_case();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    SnakeCase(dst, text) => {
                        let dt_text = index(&self.strs, text).snake_case();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    TitleCase(dst, text) => {
                        let dt_text = index(&self.strs, text).title_case();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    PascalCase(dst, text) => {
                        let dt_text = index(&self.strs, text).pascal_case();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Figlet(dst, text) => {
                        let text = index(&self.strs, text);
                        let art_text = runtime::string_util::figlet(&text.as_str());
                        *index_mut(&mut self.strs, dst) = Str::from(art_text);
                    }
                    PadLeft(dst, text, len, pad) => {
                        let text = index(&self.strs, text);
                        let len: Int = *self.get(*len);
                        let pad = index(&self.strs, pad);
                        let dt_text =
                            runtime::string_util::pad_left(&text.as_text(), len, &pad.as_text())
                                .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = Str::from_text(dt_text);
                    }
                    PadRight(dst, text, len, pad) => {
                        let text = index(&self.strs, text);
                        let len: Int = *self.get(*len);
                        let pad = index(&self.strs, pad);
                        let dt_text =
                            runtime::string_util::pad_right(&text.as_text(), len, &pad.as_text())
                                .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = Str::from_text(dt_text);
                    }
                    PadBoth(dst, text, len, pad) => {
                        let text = index(&self.strs, text);
                        let len: Int = *self.get(*len);
                        let pad = index(&self.strs, pad);
                        let dt_text =
                            runtime::string_util::pad_both(&text.as_text(), len, &pad.as_text())
                                .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = Str::from_text(dt_text);
                    }
                    StrCmp(dst, text1, text2) => {
                        let text1 = index(&self.strs, text1);
                        let text2 = index(&self.strs, text2);
                        let res = text1.with_bytes(|a| {
                            text2.with_bytes(|b| runtime::string_util::strcmp(a, b))
                        });
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Similar(dst, text1, text2) => {
                        let text1 = index(&self.strs, text1);
                        let text2 = index(&self.strs, text2);
                        let res = text1.with_bytes(|a| {
                            text2.with_bytes(|b| runtime::string_util::similar(a, b))
                        });
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Mask(dst, text) => {
                        let dt_text = index(&self.strs, text).mask();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Repeat(dst, text, n) => {
                        let n: Int = *self.get(*n);
                        let dt_text = index(&self.strs, text).repeat(n).map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Wrap(dst, text, width) => {
                        let width: Int = *self.get(*width);
                        let dt_text = index(&self.strs, text).wrap(width);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    DefaultIfEmpty(dst, text, default_value) => {
                        let default_value = self.get(*default_value);
                        let dt_text = index(&self.strs, text).default_if_empty(default_value);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    AppendIfMissing(dst, text, suffix) => {
                        let suffix = self.get(*suffix);
                        let dt_text = index(&self.strs, text).append_if_missing(suffix);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    PrependIfMissing(dst, text, prefix) => {
                        let prefix = self.get(*prefix);
                        let dt_text = index(&self.strs, text).prepend_if_missing(prefix);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    RemoveIfBegin(dst, text, prefix) => {
                        let prefix = self.get(*prefix);
                        let dt_text = index(&self.strs, text).remove_if_begin(prefix);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    RemoveIfEnd(dst, text, suffix) => {
                        let suffix = self.get(*suffix);
                        let dt_text = index(&self.strs, text).remove_if_end(suffix);
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Quote(dst, text) => {
                        let dt_text = index(&self.strs, text).quote();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    DoubleQuote(dst, text) => {
                        let dt_text = index(&self.strs, text).double_quote();
                        *index_mut(&mut self.strs, dst) = dt_text;
                    }
                    Words(dst, text) => {
                        let res = index(&self.strs, text).words();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Lines(dst, text) => {
                        let res = index(&self.strs, text).lines();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    TypeOfArray(dst) => {
                        *index_mut(&mut self.strs, dst) = Str::from("array");
                    }
                    TypeOfNumber(dst) => {
                        *index_mut(&mut self.strs, dst) = Str::from("number");
                    }
                    TypeOfString(dst, src, strnum) => {
                        let src = index(&self.strs, src);
                        let is_strnum = *strnum
                            && src.with_bytes(runtime::compare::looks_numeric).is_some();
                        let ty = if is_strnum {
                            "strnum"
                        } else if src.with_bytes(runtime::df::is_handle) {
                            "dataframe"
                        } else {
                            "string"
                        };
                        *index_mut(&mut self.strs, dst) = Str::from(ty);
                    }
                    TypeOfUnassigned(dst) => {
                        *index_mut(&mut self.strs, dst) = Str::from("unassigned");
                    }
                    IsArrayTrue(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 1;
                    }
                    IsArrayFalse(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 0;
                    }
                    IsIntTrue(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 1;
                    }
                    IsIntFalse(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 0;
                    }
                    IsStrInt(dst, text) => {
                        let text = index(&self.strs, text);
                        let dst = *dst;
                        if runtime::math_util::is_str_int(&text.as_str()) {
                            *self.get_mut(dst) = 1;
                        } else {
                            *self.get_mut(dst) = 0;
                        }
                    }
                    IsNumTrue(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 1;
                    }
                    IsNumFalse(dst) => {
                        let dst = *dst;
                        *self.get_mut(dst) = 0;
                    }
                    IsStrNum(dst, text) => {
                        let text = index(&self.strs, text);
                        let dst = *dst;
                        if runtime::math_util::is_str_num(&text.as_str()) {
                            *self.get_mut(dst) = 1;
                        } else {
                            *self.get_mut(dst) = 0;
                        }
                    }
                    IsFormat(dst, format, text) => {
                        let format = index(&self.strs, format);
                        let text = index(&self.strs, text);
                        let dst = *dst;
                        *self.get_mut(dst) =
                            runtime::string_util::is_format(&format.as_str(), &text.as_str());
                    }
                    IsNull(dst, text) => {
                        let is_null =
                            index(&self.strs, text).with_bytes(runtime::str_escape::is_null);
                        *self.get_mut(*dst) = is_null as Int;
                    }
                    StrToInt(ir, sr) => {
                        let sr = index(&self.strs, sr);
                        let num = sr.with_bytes(runtime::str_to_int);
                        let ir = *ir;
                        *self.get_mut(ir) = num;
                    }
                    HexStrToInt(ir, sr) => {
                        let i = self.get(*sr).with_bytes(runtime::hextoi);
                        let ir = *ir;
                        *self.get_mut(ir) = i;
                    }
                    StrToFloat(fr, sr) => {
                        let sr = index(&self.strs, sr);
                        let num = sr.with_bytes(runtime::str_to_num);
                        let fr = *fr;
                        *self.get_mut(fr) = num;
                    }
                    FloatToInt(ir, fr) => {
                        let i = runtime::convert::<_, Int>(*self.get(*fr));
                        let ir = *ir;
                        *self.get_mut(ir) = i;
                    }
                    FloatToBits(ir, fr) => {
                        let i = runtime::math_util::float_to_bits(*self.get(*fr));
                        let ir = *ir;
                        *self.get_mut(ir) = i;
                    }
                    IntToFloat(fr, ir) => {
                        let f = runtime::convert::<_, Float>(*self.get(*ir));
                        let fr = *fr;
                        *self.get_mut(fr) = f;
                    }
                    AddInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = match l.checked_add(r) {
                            Some(x) => x,
                            None => return err!("{}", runtime::INT_OVERFLOW_MSG).map_err(at!()),
                        };
                    }
                    AddFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = l + r;
                    }
                    MulInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = match l.checked_mul(r) {
                            Some(x) => x,
                            None => return err!("{}", runtime::INT_OVERFLOW_MSG).map_err(at!()),
                        };
                    }
                    MulFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = l * r;
                    }
                    MinusInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = match l.checked_sub(r) {
                            Some(x) => x,
                            None => return err!("{}", runtime::INT_OVERFLOW_MSG).map_err(at!()),
                        };
                    }
                    MinusFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = l - r;
                    }
                    ModInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        if r == 0 {
                            return Err(at!()(CompileError::new(
                                "division by zero attempted in `%'".into(),
                            )));
                        }
                        // wrapping_rem: i64::MIN % -1 overflows (the result is 0).
                        *self.get_mut(res) = l.wrapping_rem(r);
                    }
                    ModFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        if r == 0.0 {
                            return Err(at!()(CompileError::new(
                                "division by zero attempted in `%'".into(),
                            )));
                        }
                        *self.get_mut(res) = runtime::math_util::fmod(l, r);
                    }
                    Div(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        if r == 0.0 {
                            return Err(at!()(CompileError::new(
                                "division by zero attempted".into(),
                            )));
                        }
                        *self.get_mut(res) = l / r;
                    }
                    Pow(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = l.powf(r);
                    }
                    Not(res, ir) => {
                        let res = *res;
                        let i = *self.get(*ir);
                        *self.get_mut(res) = (i == 0) as Int;
                    }
                    NotStr(res, sr, strnum) => {
                        let res = *res;
                        let sr = *sr;
                        let is_false = self
                            .get(sr)
                            .with_bytes(|bs| runtime::compare::str_is_false(bs, *strnum));
                        *self.get_mut(res) = is_false as Int;
                    }
                    NegInt(res, ir) => {
                        let res = *res;
                        let i = *self.get(*ir);
                        *self.get_mut(res) = match i.checked_neg() {
                            Some(x) => x,
                            None => return err!("{}", runtime::INT_OVERFLOW_MSG).map_err(at!()),
                        };
                    }
                    NegFloat(res, fr) => {
                        let res = *res;
                        let f = *self.get(*fr);
                        *self.get_mut(res) = -f;
                    }
                    Float1(ff, dst, src) => {
                        let f = *index(&self.floats, src);
                        let dst = *dst;
                        *self.get_mut(dst) = ff.eval1(f);
                    }
                    Float2(ff, dst, x, y) => {
                        let fx = *index(&self.floats, x);
                        let fy = *index(&self.floats, y);
                        let dst = *dst;
                        *self.get_mut(dst) = ff.eval2(fx, fy);
                    }
                    Int1(bw, dst, src) => {
                        let i = *index(&self.ints, src);
                        let dst = *dst;
                        let Some(res) = bw.eval1(i) else {
                            return err!("{}", runtime::NEGATIVE_BITWISE_MSG).map_err(at!());
                        };
                        *self.get_mut(dst) = res;
                    }
                    Int2(bw, dst, x, y) => {
                        let ix = *index(&self.ints, x);
                        let iy = *index(&self.ints, y);
                        let dst = *dst;
                        let Some(res) = bw.eval2(ix, iy) else {
                            return err!("{}", runtime::NEGATIVE_BITWISE_MSG).map_err(at!());
                        };
                        *self.get_mut(dst) = res;
                    }
                    Rand(dst) => {
                        let res: f64 = self.core.rng.random_range(0.0..1.0);
                        *index_mut(&mut self.floats, dst) = res;
                    }
                    Srand(res, seed) => {
                        let old_seed = self.core.reseed(*index(&self.ints, seed) as u64);
                        *index_mut(&mut self.ints, res) = old_seed as Int;
                    }
                    ReseedRng(res) => {
                        *index_mut(&mut self.ints, res) = self.core.reseed_random() as Int;
                    }
                    StartsWithConst(res, s, bs) => {
                        let s_bytes = unsafe { &*index(&self.strs, s).get_bytes() };
                        *index_mut(&mut self.ints, res) =
                            (bs.len() <= s_bytes.len() && s_bytes[..bs.len()] == **bs) as Int;
                    }
                    Concat(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l).clone();
                        let r = self.get(*r).clone();
                        *self.get_mut(res) = Str::concat(l, r);
                    }
                    ConcatN(res, args) => {
                        let res = *res;
                        let s = {
                            let pieces = args
                                .iter()
                                .map(|a| self.get(*a))
                                .collect::<smallvec::SmallVec<[&Str; 8]>>();
                            Str::concat_n(&pieces)
                        };
                        *self.get_mut(res) = s;
                    }
                    Match(res, l, r) => {
                        *index_mut(&mut self.ints, res) = self
                            .core
                            .match_regex(index(&self.strs, l), index(&self.strs, r))
                            .map_err(at!())?;
                    }
                    IsMatch(res, l, r) => {
                        *index_mut(&mut self.ints, res) =
                            self.core
                                .is_match_regex(index(&self.strs, l), index(&self.strs, r))
                                .map_err(at!())? as Int;
                    }
                    // match(): the position of the match, also setting RSTART and RLENGTH.
                    MatchConst(res, x, pat) => {
                        *index_mut(&mut self.ints, res) = self
                            .core
                            .match_const_regex(index(&self.strs, x), pat)
                            .map_err(at!())?;
                    }
                    // `~`: 1 if the pattern matches, 0 otherwise.
                    IsMatchConst(res, x, pat) => {
                        *index_mut(&mut self.ints, res) =
                            runtime::RegexCache::program_regex_match(pat, index(&self.strs, x))
                                as Int;
                    }
                    SubstrIndex(res, s, t) => {
                        let res = *res;
                        let s = index(&self.strs, s);
                        let t = index(&self.strs, t);
                        *self.get_mut(res) = runtime::string_search::index_substr(t, s);
                    }
                    SubstrLastIndex(res, s, t) => {
                        let res = *res;
                        let s = index(&self.strs, s);
                        let t = index(&self.strs, t);
                        *self.get_mut(res) = runtime::string_search::last_index_substr(t, s);
                    }
                    Strlen(res, s) => {
                        let res = *res;
                        let s = *s;
                        // cannot exceed u32::max.
                        let len = self.get(s).bytes_len();
                        *self.get_mut(res) = len as Int;
                    }
                    LenStr(res, s) => {
                        let res = *res;
                        let s = *s;
                        // TODO consider doing a with_str here or enforce elsewhere that strings
                        // cannot exceed u32::max.
                        let len = self.get(s).len();
                        *self.get_mut(res) = len as Int;
                    }
                    Sub(res, pat, s, in_s) => {
                        let (subbed, new) = {
                            let pat = index(&self.strs, pat);
                            let s = index(&self.strs, s);
                            let in_s = index(&self.strs, in_s);
                            self.core
                                .regexes
                                .with_search(pat, in_s, |re| in_s.subst_first(re, s))
                                .map_err(at!())?
                        };
                        *index_mut(&mut self.strs, in_s) = subbed;
                        *index_mut(&mut self.ints, res) = new as Int;
                    }
                    GSub(res, pat, s, in_s) => {
                        let (subbed, subs_made) = {
                            let pat = index(&self.strs, pat);
                            let s = index(&self.strs, s);
                            let in_s = index(&self.strs, in_s);
                            self.core
                                .regexes
                                .with_search(pat, in_s, |re| in_s.subst_all(re, s))
                                .map_err(at!())?
                        };
                        *index_mut(&mut self.strs, in_s) = subbed;
                        *index_mut(&mut self.ints, res) = subs_made;
                    }
                    GenSubDynamic(res, pat, s, how, in_s) => {
                        let subbed = {
                            let pat = index(&self.strs, pat);
                            let s = index(&self.strs, s);
                            let how = index(&self.strs, how);
                            let in_s = index(&self.strs, in_s);
                            self.core
                                .regexes
                                .with_search(pat, in_s, |re| in_s.gen_subst_dynamic(re, s, how))
                                .map_err(at!())?
                        };
                        *index_mut(&mut self.strs, res) = subbed;
                    }
                    SubConst(res, pat, s, in_s) => {
                        let (subbed, new) = {
                            let s = index(&self.strs, s);
                            index(&self.strs, in_s).subst_first(&**pat, s)
                        };
                        *index_mut(&mut self.strs, in_s) = subbed;
                        *index_mut(&mut self.ints, res) = new as Int;
                    }
                    GSubConst(res, pat, s, in_s) => {
                        let (subbed, subs_made) = {
                            let s = index(&self.strs, s);
                            index(&self.strs, in_s).subst_all(&**pat, s)
                        };
                        *index_mut(&mut self.strs, in_s) = subbed;
                        *index_mut(&mut self.ints, res) = subs_made;
                    }
                    GenSubConst(res, pat, s, how, in_s) => {
                        let subbed = {
                            let s = index(&self.strs, s);
                            let how = index(&self.strs, how);
                            index(&self.strs, in_s).gen_subst_dynamic(&**pat, s, how)
                        };
                        *index_mut(&mut self.strs, res) = subbed;
                    }
                    EscapeCSV(res, s) => {
                        *index_mut(&mut self.strs, res) = {
                            let s = index(&self.strs, s);
                            runtime::escape_csv(s)
                        };
                    }
                    EscapeTSV(res, s) => {
                        *index_mut(&mut self.strs, res) = {
                            let s = index(&self.strs, s);
                            runtime::escape_tsv(s)
                        };
                    }
                    Substr(res, base, l, r) => {
                        let text = index(&self.strs, base);
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        let sub_str = runtime::string_util::substr(text, l, r);
                        *index_mut(&mut self.strs, res) = sub_str;
                    }
                    CharAt(dst, text, index) => {
                        let index = *self.get(*index);
                        // Indexes start at 1; out-of-range indexes yield "" like substr.
                        *index_mut(&mut self.strs, dst) = if index <= 0 {
                            Str::default()
                        } else {
                            self.get(*text).char_at((index - 1) as usize)
                        };
                    }
                    Chars(dst, text) => {
                        let res = index(&self.strs, text).chars();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    LastPart(res, s, sep) => {
                        let s = self.get(*s);
                        let sep = self.get(*sep);
                        let last_part =
                            runtime::string_util::last_part(&s.as_text(), &sep.as_text());
                        *index_mut(&mut self.strs, res) = Str::from_text(last_part);
                    }
                    LTFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l < r) as Int;
                    }
                    LTInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l < r) as Int;
                    }
                    CmpStr {
                        op,
                        dst,
                        l,
                        r,
                        l_kind,
                        r_kind,
                    } => {
                        use runtime::compare;
                        let code = compare::encode(*op, *l_kind, *r_kind);
                        let res = compare::cmp_str_str(self.get(*l), self.get(*r), code);
                        *self.get_mut(*dst) = res;
                    }
                    CmpStrNum {
                        op,
                        dst,
                        s,
                        n,
                        s_kind,
                        str_on_right,
                    } => {
                        use runtime::compare;
                        let code = compare::str_num_code(*op, *s_kind, *str_on_right);
                        let res = compare::cmp_str_num(self.get(*s), *self.get(*n), code);
                        *self.get_mut(*dst) = res;
                    }
                    LTStr(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l);
                        let r = self.get(*r);
                        let op = runtime::compare::CmpOp::Lt;
                        *self.get_mut(res) = l
                            .with_bytes(|l| r.with_bytes(|r| runtime::compare::cmp_bytes(op, l, r)))
                            as Int;
                    }
                    GTFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l > r) as Int;
                    }
                    GTInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l > r) as Int;
                    }
                    GTStr(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l);
                        let r = self.get(*r);
                        let op = runtime::compare::CmpOp::Gt;
                        *self.get_mut(res) = l
                            .with_bytes(|l| r.with_bytes(|r| runtime::compare::cmp_bytes(op, l, r)))
                            as Int;
                    }
                    LTEFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l <= r) as Int;
                    }
                    LTEInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l <= r) as Int;
                    }
                    LTEStr(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l);
                        let r = self.get(*r);
                        let op = runtime::compare::CmpOp::Lte;
                        *self.get_mut(res) = l
                            .with_bytes(|l| r.with_bytes(|r| runtime::compare::cmp_bytes(op, l, r)))
                            as Int;
                    }
                    GTEFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l >= r) as Int;
                    }
                    GTEInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l >= r) as Int;
                    }
                    GTEStr(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l);
                        let r = self.get(*r);
                        let op = runtime::compare::CmpOp::Gte;
                        *self.get_mut(res) = l
                            .with_bytes(|l| r.with_bytes(|r| runtime::compare::cmp_bytes(op, l, r)))
                            as Int;
                    }
                    EQFloat(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l == r) as Int;
                    }
                    EQInt(res, l, r) => {
                        let res = *res;
                        let l = *self.get(*l);
                        let r = *self.get(*r);
                        *self.get_mut(res) = (l == r) as Int;
                    }
                    EQStr(res, l, r) => {
                        let res = *res;
                        let l = self.get(*l);
                        let r = self.get(*r);
                        let eq = if runtime::awk_regex::ignore_case() {
                            let op = runtime::compare::CmpOp::Eq;
                            l.with_bytes(|l| {
                                r.with_bytes(|r| runtime::compare::cmp_bytes(op, l, r))
                            })
                        } else {
                            l == r
                        };
                        *self.get_mut(res) = eq as Int;
                    }
                    SetColumn(dst, src) => {
                        let col = *self.get(*dst);
                        let v = index(&self.strs, src);
                        self.line
                            .set_col(col, v, &self.core.vars.split_fs, &mut self.core.regexes)
                            .map_err(at!())?;
                    }
                    GetColumn(dst, src) => {
                        let col = *self.get(*src);
                        let dst = *dst;
                        let res = self
                            .line
                            .get_col(
                                col,
                                &self.core.vars.split_fs,
                                &self.core.vars.ofs,
                                &mut self.core.regexes,
                            )
                            .map_err(at!())?;
                        *self.get_mut(dst) = res;
                    }
                    JoinCSV(dst, start, end) => {
                        let nf = self
                            .line
                            .nf(&self.core.vars.split_fs, &mut self.core.regexes)
                            .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = {
                            let start = *index(&self.ints, start);
                            let end = *index(&self.ints, end);
                            self.line
                                .join_cols(start, end, &",".into(), nf, |s| runtime::escape_csv(&s))
                                .map_err(at!())?
                        };
                    }
                    JoinTSV(dst, start, end) => {
                        let nf = self
                            .line
                            .nf(&self.core.vars.split_fs, &mut self.core.regexes)
                            .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = {
                            let start = *index(&self.ints, start);
                            let end = *index(&self.ints, end);
                            self.line
                                .join_cols(start, end, &"\t".into(), nf, |s| {
                                    runtime::escape_tsv(&s)
                                })
                                .map_err(at!())?
                        };
                    }
                    RecordCSV(dst) => {
                        *index_mut(&mut self.strs, dst) = self
                            .line
                            .record(
                                &",".into(),
                                &self.core.vars.split_fs,
                                &self.core.vars.ofs,
                                &mut self.core.regexes,
                                |s| runtime::escape_csv(&s),
                            )
                            .map_err(at!())?;
                    }
                    RecordTSV(dst) => {
                        *index_mut(&mut self.strs, dst) = self
                            .line
                            .record(
                                &"\t".into(),
                                &self.core.vars.split_fs,
                                &self.core.vars.ofs,
                                &mut self.core.regexes,
                                |s| runtime::escape_tsv(&s),
                            )
                            .map_err(at!())?;
                    }
                    JoinColumns(dst, start, end, sep) => {
                        let nf = self
                            .line
                            .nf(&self.core.vars.split_fs, &mut self.core.regexes)
                            .map_err(at!())?;
                        *index_mut(&mut self.strs, dst) = {
                            let sep = index(&self.strs, sep);
                            let start = *index(&self.ints, start);
                            let end = *index(&self.ints, end);
                            self.line
                                .join_cols(start, end, sep, nf, |s| s)
                                .map_err(at!())?
                        };
                    }
                    ToUpperAscii(dst, src) => {
                        let res = index(&self.strs, src).to_upper_ascii();
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    ToLowerAscii(dst, src) => {
                        let res = index(&self.strs, src).to_lower_ascii();
                        *index_mut(&mut self.strs, dst) = res;
                    }
                    SplitInt(flds, to_split, arr, pat) => {
                        // Index manually here to defeat the borrow checker.
                        let to_split = index(&self.strs, to_split);
                        let arr = index(&self.maps_int_str, arr);
                        let pat = index(&self.strs, pat);
                        self.core
                            .regexes
                            .split_regex_intmap(pat, to_split, arr)
                            .map_err(at!())?;
                        let res = arr.len() as Int;
                        let flds = *flds;
                        *self.get_mut(flds) = res;
                    }
                    SplitIntConst(flds, to_split, arr, pat) => {
                        let arr = index(&self.maps_int_str, arr);
                        runtime::RegexCache::split_const_intmap(
                            pat,
                            index(&self.strs, to_split),
                            arr,
                        );
                        let res = arr.len() as Int;
                        *index_mut(&mut self.ints, flds) = res;
                    }
                    SplitStrConst(flds, to_split, arr, pat) => {
                        let arr = index(&self.maps_str_str, arr);
                        runtime::RegexCache::split_const_strmap(
                            pat,
                            index(&self.strs, to_split),
                            arr,
                        );
                        let res = arr.len() as Int;
                        *index_mut(&mut self.ints, flds) = res;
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
                        re,
                    } => {
                        let n = self
                            .split_seps(
                                *to_split,
                                *arr_ty,
                                *arr,
                                *pat,
                                *seps_ty,
                                *seps,
                                *patsplit,
                                re.as_deref(),
                            )
                            .map_err(at!())?;
                        *self.get_mut(*res) = n;
                    }
                    MatchArrStr(res, s, pat, arr, subsep) => {
                        let s = index(&self.strs, s);
                        let pat = index(&self.strs, pat);
                        let arr = index(&self.maps_str_str, arr);
                        let subsep = index(&self.strs, subsep);
                        let core = &mut self.core;
                        *index_mut(&mut self.ints, res) = core
                            .regexes
                            .regex_match_strmap(&mut core.vars, pat, s, arr, subsep)
                            .map_err(at!())?;
                    }
                    SplitStr(flds, to_split, arr, pat) => {
                        // Very similar to above
                        let to_split = index(&self.strs, to_split);
                        let arr = index(&self.maps_str_str, arr);
                        let pat = index(&self.strs, pat);
                        self.core
                            .regexes
                            .split_regex_strmap(pat, to_split, arr)
                            .map_err(at!())?;
                        let res = arr.len() as Int;
                        let flds = *flds;
                        *self.get_mut(flds) = res;
                    }
                    Sprintf {
                        dst,
                        fmt,
                        args,
                        strnum,
                    } => {
                        debug_assert_eq!(scratch.len(), 0);
                        for (a, strnum) in args.iter().zip(strnum.iter()) {
                            scratch.push(self.format_arg(*a, *strnum).map_err(at!())?);
                        }
                        let fmt_str = index(&self.strs, fmt);
                        let res = self
                            .core
                            .formats
                            .sprintf(fmt_str, &scratch[..])
                            .map_err(at!())?;
                        scratch.clear();
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    PrintAll { output, args } => {
                        let mut scratch_strs =
                            smallvec::SmallVec::<[&Str; 4]>::with_capacity(args.len());
                        for a in args {
                            scratch_strs.push(index(&self.strs, a));
                        }
                        let res = if let Some((out_path_reg, fspec)) = output {
                            let out_path = index(&self.strs, out_path_reg);
                            // Failing to open the output is fatal; write errors exit silently.
                            self.core
                                .write_files
                                .check_output(Some((out_path, *fspec)))
                                .map_err(at!())?;
                            self.core
                                .write_files
                                .write_all(&scratch_strs[..], Some((out_path, *fspec)))
                        } else {
                            self.core.write_files.write_all(&scratch_strs[..], None)
                        };
                        if res.is_err() {
                            return Ok(0);
                        }
                    }
                    Printf {
                        output,
                        fmt,
                        args,
                        strnum,
                    } => {
                        debug_assert_eq!(scratch.len(), 0);
                        for (a, strnum) in args.iter().zip(strnum.iter()) {
                            scratch.push(self.format_arg(*a, *strnum).map_err(at!())?);
                        }
                        let fmt_str = index(&self.strs, fmt);
                        // Format errors are fatal; write errors exit silently, as with print.
                        let text = self
                            .core
                            .formats
                            .printf(fmt_str, &scratch[..])
                            .map_err(at!())?;
                        let res = if let Some((out_path_reg, fspec)) = output {
                            let out_path = index(&self.strs, out_path_reg);
                            self.core
                                .write_files
                                .check_output(Some((out_path, *fspec)))
                                .map_err(at!())?;
                            self.core
                                .write_files
                                .write_printf(Some((out_path, *fspec)), text)
                        } else {
                            // print to stdout.
                            self.core.write_files.write_printf(None, text)
                        };
                        if res.is_err() {
                            return Ok(0);
                        }
                        scratch.clear();
                    }
                    Close(dst, file) => {
                        let file = index(&self.strs, file);
                        let out = self.core.write_files.close(file).map_err(at!())?;
                        let input = self.read_files.close(file);
                        let res = runtime::close_result(out, input);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Fflush(dst, file) => {
                        let file = index(&self.strs, file);
                        // Write errors exit silently, as with print.
                        let res = match self.core.write_files.fflush(file) {
                            Ok(res) => res,
                            Err(_) => return Ok(0),
                        };
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    RunCmd(dst, cmd) => {
                        // As in gawk, flush all output first so that it appears before the
                        // command's output. Write errors exit silently, as with print.
                        if self.core.write_files.flush_all().is_err() {
                            return Ok(0);
                        }
                        let cmd = index(&self.strs, cmd);
                        let res = cmd.with_bytes(runtime::run_command);
                        *index_mut(&mut self.ints, dst) = res;
                    }
                    RunCmd2(dst, cmd) => {
                        // Flush like `system()` so the command sees what the script has written
                        // so far. Write errors exit silently, as with print.
                        if self.core.write_files.flush_all().is_err() {
                            return Ok(0);
                        }
                        let cmd = index(&self.strs, cmd);
                        let res = cmd.with_bytes(runtime::run_command2);
                        let dst = *dst;
                        *self.get_mut(dst) = res;
                    }
                    Exit(code) => return Ok(*index(&self.ints, code) as i32),
                    SetExit(code, keep) => {
                        let code = *index(&self.ints, code);
                        let keep = *index(&self.ints, keep) != 0;
                        self.core.set_exit(code, keep);
                    }
                    Exiting(dst) => {
                        let exiting = self.core.exiting as Int;
                        *index_mut(&mut self.ints, dst) = exiting;
                    }
                    TryScope(dst, begin) => {
                        let ok = runtime::try_scope(*index(&self.ints, begin));
                        *index_mut(&mut self.ints, dst) = ok;
                    }
                    Lookup {
                        map_ty,
                        dst,
                        map,
                        key,
                    } => self.lookup(*map_ty, *dst, *map, *key),
                    Contains {
                        map_ty,
                        dst,
                        map,
                        key,
                    } => self.contains(*map_ty, *dst, *map, *key),
                    Delete { map_ty, map, key } => self.delete(*map_ty, *map, *key),
                    Clear { map_ty, map } => self.clear(*map_ty, *map),
                    Asort {
                        res,
                        src_ty,
                        src,
                        dst_ty,
                        dst,
                        strnum,
                        how,
                    } => self
                        .asort(*res, *src_ty, *src, *dst_ty, *dst, *strnum, *how)
                        .map_err(at!())?,
                    Asorti {
                        res,
                        src_ty,
                        src,
                        dst_ty,
                        dst,
                        how,
                    } => self
                        .asorti(*res, *src_ty, *src, *dst_ty, *dst, *how)
                        .map_err(at!())?,
                    Len { map_ty, map, dst } => self.len(*map_ty, *map, *dst),
                    ArrayStat {
                        res,
                        map_ty,
                        map,
                        kind,
                        q,
                    } => {
                        let (kind, q, map) = (*self.get(*kind), *self.get(*q), *map);
                        let v = map_regs!(*map_ty, map, {
                            runtime::array_stats::array_stat(self.get(map), kind, q)
                        });
                        *self.get_mut(*res) = v;
                    }
                    ArrayCountDistinct { res, map_ty, map } => {
                        let map = *map;
                        let v = map_regs!(*map_ty, map, {
                            runtime::array_stats::count_distinct(self.get(map))
                        });
                        *self.get_mut(*res) = v;
                    }
                    ArrayArg {
                        res,
                        map_ty,
                        map,
                        dir,
                    } => {
                        let (dir, map) = (*self.get(*dir), *map);
                        let v = map_regs!(*map_ty, map, {
                            runtime::array_stats::arg_ext(self.get(map), dir)
                        });
                        *self.get_mut(*res) = v;
                    }
                    ArrayTop {
                        res,
                        map_ty,
                        map,
                        k,
                    } => {
                        let (k, map) = (*self.get(*k), *map);
                        let v =
                            map_regs!(*map_ty, map, runtime::array_stats::top(self.get(map), k));
                        *self.get_mut(*res) = v;
                    }
                    Store {
                        map_ty,
                        map,
                        key,
                        val,
                    } => self.store_map(*map_ty, *map, *key, *val),
                    IncInt {
                        map_ty,
                        map,
                        key,
                        by,
                        dst,
                    } => self.inc_map_int(*map_ty, *map, *key, *by, *dst),
                    IncFloat {
                        map_ty,
                        map,
                        key,
                        by,
                        dst,
                    } => self.inc_map_float(*map_ty, *map, *key, *by, *dst),
                    LoadVarStr(dst, var) => {
                        let s = self.core.vars.load_str(*var).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = s;
                    }
                    StoreVarStr(var, src) => {
                        let src = *src;
                        let s = self.get(src).clone();
                        // As in awk, a new FS (or RS) applies from the next record: split the
                        // current one with the old separator first, as fields are split lazily.
                        if let FS | RS = *var {
                            self.line
                                .split_now(&self.core.vars.split_fs, &mut self.core.regexes)
                                .map_err(at!())?;
                        }
                        // A record whose fields were assigned is rebuilt with the old OFS.
                        if let OFS = *var {
                            self.line
                                .rebuild_now(
                                    &self.core.vars.split_fs,
                                    &self.core.vars.ofs,
                                    &mut self.core.regexes,
                                )
                                .map_err(at!())?;
                        }
                        self.core.vars.store_str(*var, s).map_err(at!())?;
                    }
                    LoadVarInt(dst, var) => {
                        // NF is the number of fields of the current record (which assignments to
                        // NF update, see StoreVarInt).
                        if let NF = *var {
                            self.core.vars.nf =
                                self.line
                                    .nf(&self.core.vars.split_fs, &mut self.core.regexes)
                                    .map_err(at!())? as Int;
                        }
                        let i = self.core.vars.load_int(*var).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = i;
                    }
                    StoreVarInt(var, src) => {
                        let src = *src;
                        let s = *self.get(src);
                        if let NF = *var {
                            // Assigning NF truncates or extends the fields and rebuilds $0.
                            self.line
                                .set_nf(s, &self.core.vars.split_fs, &mut self.core.regexes)
                                .map_err(at!())?;
                        }
                        self.core.vars.store_int(*var, s).map_err(at!())?;
                    }
                    LoadVarIntMap(dst, var) => {
                        let arr = self.core.vars.load_intmap(*var).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = arr;
                    }
                    StoreVarIntMap(var, src) => {
                        let src = *src;
                        let s = self.get(src).clone();
                        self.core.vars.store_intmap(*var, s).map_err(at!())?;
                    }
                    LoadVarStrMap(dst, var) => {
                        let arr = self.core.vars.load_strmap(*var).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = arr;
                    }
                    StoreVarStrMap(var, src) => {
                        let src = *src;
                        let s = self.get(src).clone();
                        self.core.vars.store_strmap(*var, s).map_err(at!())?;
                    }
                    LoadVarStrStrMap(dst, var) => {
                        let arr = self.core.vars.load_strstrmap(*var).map_err(at!())?;
                        let dst = *dst;
                        *self.get_mut(dst) = arr;
                    }
                    StoreVarStrStrMap(var, src) => {
                        let src = *src;
                        let s = self.get(src).clone();
                        self.core.vars.store_strstrmap(*var, s).map_err(at!())?;
                    }

                    IterBegin { map_ty, map, dst } => {
                        self.iter_begin(*map_ty, *map, *dst).map_err(at!())?
                    }
                    IterHasNext { iter_ty, dst, iter } => self.iter_has_next(*iter_ty, *dst, *iter),
                    IterGetNext { iter_ty, dst, iter } => self.iter_get_next(*iter_ty, *dst, *iter),

                    LoadSlot { ty, dst, slot } => self.load_slot(*ty, *dst, *slot),
                    StoreSlot { ty, src, slot } => self.store_slot(*ty, *src, *slot),
                    Mov(ty, dst, src) => self.mov(*ty, *dst, *src),
                    AllocMap(ty, reg) => self.alloc_map(*ty, *reg),

                    // TODO add error logging for these errors perhaps?
                    ReadErr(dst, file, is_file) => {
                        let dst = *dst;
                        let file = index(&self.strs, file);
                        let res = if *is_file {
                            self.read_files.read_err(file).map_err(at!())?
                        } else {
                            self.read_files.read_err_cmd(file).map_err(at!())?
                        };
                        *self.get_mut(dst) = res;
                    }
                    NextLine(dst, file, is_file) => {
                        let dst = *dst;
                        let file = index(&self.strs, file);
                        match self.core.regexes.get_line(
                            file,
                            &self.core.vars.rs,
                            &mut self.read_files,
                            *is_file,
                        ) {
                            Ok(l) => *self.get_mut(dst) = l,
                            Err(_) => *self.get_mut(dst) = "".into(),
                        };
                    }
                    ReadErrStdin(dst) => {
                        let dst = *dst;
                        let res = self.read_files.read_err_stdin();
                        *self.get_mut(dst) = res;
                    }
                    NextLineStdin(dst) => {
                        let dst = *dst;
                        let (changed, res) = self
                            .core
                            .regexes
                            .get_line_stdin(
                                &self.core.vars.rs,
                                &self.core.vars.filename,
                                &mut self.read_files,
                            )
                            .map_err(at!())?;
                        if changed {
                            self.reset_file_vars();
                        }
                        self.read_files.sync_named_columns(&self.core.vars.fi);
                        *self.get_mut(dst) = res;
                    }
                    NextLineStdinFused() => {
                        let changed = self
                            .core
                            .regexes
                            .get_line_stdin_reuse(
                                &self.core.vars.rs,
                                &self.core.vars.filename,
                                &mut self.read_files,
                                &mut self.line,
                            )
                            .map_err(at!())?;
                        if changed {
                            self.reset_file_vars()
                        }
                        self.read_files.sync_named_columns(&self.core.vars.fi);
                    }
                    NextFile() => {
                        self.read_files.next_file().map_err(at!())?;
                        self.reset_file_vars();
                    }
                    UpdateUsedFields() => {
                        let fi = &self.core.vars.fi;
                        self.read_files.update_named_columns(fi);
                    }
                    SetFI(key, val) => {
                        let key = *index(&self.ints, key);
                        let val = *index(&self.ints, val);
                        let col = self
                            .line
                            .get_col(
                                key,
                                &self.core.vars.split_fs,
                                &self.core.vars.ofs,
                                &mut self.core.regexes,
                            )
                            .map_err(at!())?;
                        self.core.vars.set_fi(col, val);
                    }
                    JmpIf(cond, lbl) => {
                        let cond = *cond;
                        if *self.get(cond) != 0 {
                            break lbl.0;
                        }
                    }
                    Jmp(lbl) => {
                        break lbl.0;
                    }
                    Push(ty, reg) => self.push_reg(*ty, *reg),
                    Pop(ty, reg) => self.pop_reg(*ty, *reg),
                    Call(func) => {
                        if self.stack.len().is_multiple_of(CALL_STACK_CHECK_INTERVAL)
                            && self.call_stack_bytes() >= crate::common::CALL_STACK_BUDGET
                        {
                            return err!("function call nesting too deep").map_err(at!());
                        }
                        self.stack.push((cur_fn, Label(cur + 1)));
                        cur_fn = *func;
                        instrs = &mut self.instrs[*func];
                        break 0;
                    }
                    Ret => {
                        if let Some((func, Label(inst))) = self.stack.pop() {
                            cur_fn = func;
                            instrs = &mut self.instrs[func];
                            break inst;
                        } else {
                            break 'outer Ok(0);
                        }
                    }
                };
                break cur + 1;
            };
        }
    }
    fn mov(&mut self, ty: Ty, dst: NumTy, src: NumTy) {
        match ty {
            Ty::Int => {
                let src = *index(&self.ints, &src.into());
                *index_mut(&mut self.ints, &dst.into()) = src;
            }
            Ty::Float => {
                let src = *index(&self.floats, &src.into());
                *index_mut(&mut self.floats, &dst.into()) = src;
            }
            Ty::Str => {
                let src = index(&self.strs, &src.into()).clone();
                *index_mut(&mut self.strs, &dst.into()) = src;
            }
            Ty::MapIntInt => {
                let src = index(&self.maps_int_int, &src.into()).clone();
                *index_mut(&mut self.maps_int_int, &dst.into()) = src;
            }
            Ty::MapIntFloat => {
                let src = index(&self.maps_int_float, &src.into()).clone();
                *index_mut(&mut self.maps_int_float, &dst.into()) = src;
            }
            Ty::MapIntStr => {
                let src = index(&self.maps_int_str, &src.into()).clone();
                *index_mut(&mut self.maps_int_str, &dst.into()) = src;
            }
            Ty::MapStrInt => {
                let src = index(&self.maps_str_int, &src.into()).clone();
                *index_mut(&mut self.maps_str_int, &dst.into()) = src;
            }
            Ty::MapStrFloat => {
                let src = index(&self.maps_str_float, &src.into()).clone();
                *index_mut(&mut self.maps_str_float, &dst.into()) = src;
            }
            Ty::MapStrStr => {
                let src = index(&self.maps_str_str, &src.into()).clone();
                *index_mut(&mut self.maps_str_str, &dst.into()) = src;
            }
            Ty::Null | Ty::IterInt | Ty::IterStr => {
                panic!("invalid type for move operation: {:?}", ty)
            }
        }
    }
    fn alloc_map(&mut self, ty: Ty, reg: NumTy) {
        map_regs!(ty, reg, *self.get_mut(reg) = Default::default())
    }
    fn lookup(&mut self, map_ty: Ty, dst: NumTy, map: NumTy, key: NumTy) {
        map_regs!(map_ty, map, key, dst, {
            let res = self.get(map).get(self.get(key));
            *self.get_mut(dst) = res;
        });
    }
    fn contains(&mut self, map_ty: Ty, dst: NumTy, map: NumTy, key: NumTy) {
        let _v = 0u32;
        let dst: Reg<Int> = dst.into();
        map_regs!(map_ty, map, key, _v, {
            let res = self.get(map).contains(self.get(key)) as Int;
            *self.get_mut(dst) = res;
        });
    }
    fn delete(&mut self, map_ty: Ty, map: NumTy, key: NumTy) {
        let _v = 0u32;
        map_regs!(map_ty, map, key, _v, {
            self.get(map).delete(self.get(key))
        });
    }
    fn clear(&mut self, map_ty: Ty, map: NumTy) {
        map_regs!(map_ty, map, self.get(map).clear());
    }

    #[allow(clippy::too_many_arguments)]
    fn asort(
        &mut self,
        res: Reg<Int>,
        src_ty: Ty,
        src: NumTy,
        dst_ty: Ty,
        dst: NumTy,
        strnum: bool,
        how: Reg<Str<'a>>,
    ) -> Result<()> {
        use runtime::{IntMap, StrMap};
        let how = index(&self.strs, &how);
        // The maps have the same value type: one case per pair of key types and value type.
        macro_rules! asort_maps {
            ($([$src_ty:ident, $src_map:ty, $dst_ty:ident, $dst_map:ty]),*) => {
                match (src_ty, dst_ty) {
                    $((Ty::$src_ty, Ty::$dst_ty) => {
                        let src: Reg<$src_map> = src.into();
                        let dst: Reg<$dst_map> = dst.into();
                        runtime::math_util::asort(self.get(src), self.get(dst), strnum, how)
                    })*
                    _ => panic!("invalid map types for asort: {:?}, {:?}", src_ty, dst_ty),
                }
            };
        }
        let n = asort_maps!(
            [MapIntInt, IntMap<Int>, MapIntInt, IntMap<Int>],
            [MapIntInt, IntMap<Int>, MapStrInt, StrMap<'a, Int>],
            [MapStrInt, StrMap<'a, Int>, MapIntInt, IntMap<Int>],
            [MapStrInt, StrMap<'a, Int>, MapStrInt, StrMap<'a, Int>],
            [MapIntFloat, IntMap<Float>, MapIntFloat, IntMap<Float>],
            [MapIntFloat, IntMap<Float>, MapStrFloat, StrMap<'a, Float>],
            [MapStrFloat, StrMap<'a, Float>, MapIntFloat, IntMap<Float>],
            [MapStrFloat, StrMap<'a, Float>, MapStrFloat, StrMap<'a, Float>],
            [MapIntStr, IntMap<Str<'a>>, MapIntStr, IntMap<Str<'a>>],
            [MapIntStr, IntMap<Str<'a>>, MapStrStr, StrMap<'a, Str<'a>>],
            [MapStrStr, StrMap<'a, Str<'a>>, MapIntStr, IntMap<Str<'a>>],
            [MapStrStr, StrMap<'a, Str<'a>>, MapStrStr, StrMap<'a, Str<'a>>]
        )?;
        *self.get_mut(res) = n;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn split_seps(
        &mut self,
        to_split: Reg<Str<'a>>,
        arr_ty: Ty,
        arr: NumTy,
        pat: Reg<Str<'a>>,
        seps_ty: Ty,
        seps: NumTy,
        patsplit: bool,
        re: Option<&AwkRegex>,
    ) -> Result<Int> {
        // Index the storages directly (rather than with `get`) to borrow them alongside the
        // regex cache.
        let to_split = index(&self.strs, &to_split);
        let pat = index(&self.strs, &pat);
        macro_rules! split_maps {
            ($([$arr_ty:ident, $arr_regs:ident, $seps_ty:ident, $seps_regs:ident]),*) => {
                match (arr_ty, seps_ty) {
                    $((Ty::$arr_ty, Ty::$seps_ty) => {
                        let arr = index(&self.$arr_regs, &arr.into());
                        let seps = index(&self.$seps_regs, &seps.into());
                        match re {
                            Some(re) => Ok(runtime::RegexCache::split_seps_maps_const(
                                re, to_split, arr, seps, patsplit,
                            )),
                            None => self.core.regexes.split_seps_maps(pat, to_split, arr, seps, patsplit),
                        }
                    })*
                    _ => panic!("invalid map types for split: {:?}, {:?}", arr_ty, seps_ty),
                }
            };
        }
        split_maps!(
            [MapIntStr, maps_int_str, MapIntStr, maps_int_str],
            [MapIntStr, maps_int_str, MapStrStr, maps_str_str],
            [MapStrStr, maps_str_str, MapIntStr, maps_int_str],
            [MapStrStr, maps_str_str, MapStrStr, maps_str_str]
        )
    }

    fn asorti(
        &mut self,
        res: Reg<Int>,
        src_ty: Ty,
        src: NumTy,
        dst_ty: Ty,
        dst: NumTy,
        how: Reg<Str<'a>>,
    ) -> Result<()> {
        use runtime::{IntMap, StrMap};
        let how = index(&self.strs, &how);
        macro_rules! asorti_maps {
            ($([$src_ty:ident, $src_map:ty]),*) => {
                match (src_ty, dst_ty) {
                    $(
                    (Ty::$src_ty, Ty::MapIntStr) => {
                        let src: Reg<$src_map> = src.into();
                        let dst: Reg<IntMap<Str<'a>>> = dst.into();
                        runtime::sorted_in::asorti(self.get(src), self.get(dst), how)
                    }
                    (Ty::$src_ty, Ty::MapStrStr) => {
                        let src: Reg<$src_map> = src.into();
                        let dst: Reg<StrMap<'a, Str<'a>>> = dst.into();
                        runtime::sorted_in::asorti(self.get(src), self.get(dst), how)
                    }
                    )*
                    _ => panic!("invalid map types for asorti: {:?}, {:?}", src_ty, dst_ty),
                }
            };
        }
        let n = asorti_maps!(
            [MapIntInt, IntMap<Int>],
            [MapIntFloat, IntMap<Float>],
            [MapIntStr, IntMap<Str<'a>>],
            [MapStrInt, StrMap<'a, Int>],
            [MapStrFloat, StrMap<'a, Float>],
            [MapStrStr, StrMap<'a, Str<'a>>]
        )?;
        *self.get_mut(res) = n;
        Ok(())
    }

    // Allowing this because it allows for easier use of the map_regs macro.
    #[allow(clippy::clone_on_copy)]
    fn store_map(&mut self, map_ty: Ty, map: NumTy, key: NumTy, val: NumTy) {
        map_regs!(map_ty, map, key, val, {
            let k = self.get(key).clone();
            let v = self.get(val).clone();
            self.get(map).insert(k, v);
        });
    }
    fn inc_map_int(&mut self, map_ty: Ty, map: NumTy, key: NumTy, by: Reg<Int>, dst: NumTy) {
        map_regs!(map_ty, map, key, dst, {
            let k = self.get(key);
            let m = self.get(map);
            let by = *self.get(by);
            let res = m.inc_int(k, by);
            *self.get_mut(dst) = res;
        })
    }
    fn inc_map_float(&mut self, map_ty: Ty, map: NumTy, key: NumTy, by: Reg<Float>, dst: NumTy) {
        map_regs!(map_ty, map, key, dst, {
            let k = self.get(key);
            let m = self.get(map);
            let by = *self.get(by);
            let res = m.inc_float(k, by);
            *self.get_mut(dst) = res;
        })
    }
    fn len(&mut self, map_ty: Ty, map: NumTy, dst: NumTy) {
        let len = map_regs!(map_ty, map, self.get(map).len() as Int);
        *index_mut(&mut self.ints, &dst.into()) = len;
    }
    fn iter_begin(&mut self, map_ty: Ty, map: NumTy, dst: NumTy) -> Result<()> {
        let order = self.core.vars.sorted_in()?;
        let _k = 0u32;
        let _v = 0u32;
        map_regs!(map_ty, map, _k, _v, dst, {
            let iter = runtime::sorted_in::sorted_keys(self.get(map), order)
                .into_iter()
                .collect();
            *self.get_mut(dst) = iter;
        });
        Ok(())
    }
    fn iter_has_next(&mut self, iter_ty: Ty, dst: NumTy, iter: NumTy) {
        match iter_ty {
            Ty::IterInt => {
                let res = index(&self.iters_int, &iter.into()).has_next() as Int;
                *index_mut(&mut self.ints, &dst.into()) = res;
            }
            Ty::IterStr => {
                let res = index(&self.iters_str, &iter.into()).has_next() as Int;
                *index_mut(&mut self.ints, &dst.into()) = res;
            }
            x => panic!("non-iterator type passed to has_next: {:?}", x),
        }
    }
    fn iter_get_next(&mut self, iter_ty: Ty, dst: NumTy, iter: NumTy) {
        match iter_ty {
            Ty::IterInt => {
                let res = unsafe { *index(&self.iters_int, &iter.into()).get_next() };
                *index_mut(&mut self.ints, &dst.into()) = res;
            }
            Ty::IterStr => {
                let res = unsafe { index(&self.iters_str, &iter.into()).get_next().clone() };
                *index_mut(&mut self.strs, &dst.into()) = res;
            }
            x => panic!("non-iterator type passed to get_next: {:?}", x),
        }
    }
    fn load_slot(&mut self, ty: Ty, dst: NumTy, slot: Int) {
        let slot = slot as usize;
        macro_rules! do_load {
            ($load_meth:tt, $reg_fld:tt) => {
                *index_mut(&mut self.$reg_fld, &dst.into()) = self.core.$load_meth(slot)
            };
        }
        match ty {
            Ty::Int => do_load!(load_int, ints),
            Ty::Float => do_load!(load_float, floats),
            Ty::Str => do_load!(load_str, strs),
            Ty::MapIntInt => do_load!(load_intint, maps_int_int),
            Ty::MapIntFloat => do_load!(load_intfloat, maps_int_float),
            Ty::MapIntStr => do_load!(load_intstr, maps_int_str),
            Ty::MapStrInt => do_load!(load_strint, maps_str_int),
            Ty::MapStrFloat => do_load!(load_strfloat, maps_str_float),
            Ty::MapStrStr => do_load!(load_strstr, maps_str_str),
            Ty::Null | Ty::IterInt | Ty::IterStr => {
                panic!("unexpected operand type to slot operation: {:?}", ty)
            }
        }
    }
    fn store_slot(&mut self, ty: Ty, src: NumTy, slot: Int) {
        let slot = slot as usize;
        macro_rules! do_store {
            ($store_meth:tt, $reg_fld:tt) => {
                self.core
                    .$store_meth(slot, index(&self.$reg_fld, &src.into()).clone())
            };
        }
        match ty {
            Ty::Int => do_store!(store_int, ints),
            Ty::Float => do_store!(store_float, floats),
            Ty::Str => do_store!(store_str, strs),
            Ty::MapIntInt => do_store!(store_intint, maps_int_int),
            Ty::MapIntFloat => do_store!(store_intfloat, maps_int_float),
            Ty::MapIntStr => do_store!(store_intstr, maps_int_str),
            Ty::MapStrInt => do_store!(store_strint, maps_str_int),
            Ty::MapStrFloat => do_store!(store_strfloat, maps_str_float),
            Ty::MapStrStr => do_store!(store_strstr, maps_str_str),
            Ty::Null | Ty::IterInt | Ty::IterStr => panic!("unsupported slot type: {:?}", ty),
        }
    }
    /// Bytes used by the interpreter's call stack and saved registers. They live on the heap, so
    /// recursion is bounded by this size rather than by the native stack: it is checked against
    /// the same budget the cranelift backend gets (see `stack_overflow`), so both backends allow
    /// recursion of a similar depth.
    fn call_stack_bytes(&self) -> usize {
        fn bytes<T>(s: &Storage<T>) -> usize {
            s.stack.len() * std::mem::size_of::<T>()
        }
        self.stack.len() * std::mem::size_of::<(usize, Label)>()
            + bytes(&self.ints)
            + bytes(&self.floats)
            + bytes(&self.strs)
            + bytes(&self.maps_int_int)
            + bytes(&self.maps_int_float)
            + bytes(&self.maps_int_str)
            + bytes(&self.maps_str_int)
            + bytes(&self.maps_str_float)
            + bytes(&self.maps_str_str)
    }

    fn push_reg(&mut self, ty: Ty, src: NumTy) {
        match ty {
            Ty::Int => push(&mut self.ints, &src.into()),
            Ty::Float => push(&mut self.floats, &src.into()),
            Ty::Str => push(&mut self.strs, &src.into()),
            Ty::MapIntInt => push(&mut self.maps_int_int, &src.into()),
            Ty::MapIntFloat => push(&mut self.maps_int_float, &src.into()),
            Ty::MapIntStr => push(&mut self.maps_int_str, &src.into()),
            Ty::MapStrInt => push(&mut self.maps_str_int, &src.into()),
            Ty::MapStrFloat => push(&mut self.maps_str_float, &src.into()),
            Ty::MapStrStr => push(&mut self.maps_str_str, &src.into()),
            Ty::Null | Ty::IterInt | Ty::IterStr => {
                panic!("unsupported register type for push operation: {:?}", ty)
            }
        }
    }
    fn pop_reg(&mut self, ty: Ty, dst: NumTy) {
        match ty {
            Ty::Int => *index_mut(&mut self.ints, &dst.into()) = pop(&mut self.ints),
            Ty::Float => *index_mut(&mut self.floats, &dst.into()) = pop(&mut self.floats),
            Ty::Str => *index_mut(&mut self.strs, &dst.into()) = pop(&mut self.strs),
            Ty::MapIntInt => {
                *index_mut(&mut self.maps_int_int, &dst.into()) = pop(&mut self.maps_int_int)
            }
            Ty::MapIntFloat => {
                *index_mut(&mut self.maps_int_float, &dst.into()) = pop(&mut self.maps_int_float)
            }
            Ty::MapIntStr => {
                *index_mut(&mut self.maps_int_str, &dst.into()) = pop(&mut self.maps_int_str)
            }
            Ty::MapStrInt => {
                *index_mut(&mut self.maps_str_int, &dst.into()) = pop(&mut self.maps_str_int)
            }
            Ty::MapStrFloat => {
                *index_mut(&mut self.maps_str_float, &dst.into()) = pop(&mut self.maps_str_float)
            }
            Ty::MapStrStr => {
                *index_mut(&mut self.maps_str_str, &dst.into()) = pop(&mut self.maps_str_str)
            }
            Ty::Null | Ty::IterInt | Ty::IterStr => {
                panic!("unsupported register type for pop operation: {:?}", ty)
            }
        }
    }
}

/// How often (in call depth) the interpreter measures its call stacks against
/// `CALL_STACK_BUDGET`; measuring on every call would slow down calls for no benefit.
const CALL_STACK_CHECK_INTERVAL: usize = 1 << 10;

// TODO: Add a pass that does checking of indexes once.
// That could justify no checking during interpretation.
#[cfg(debug_assertions)]
const CHECKED: bool = true;
#[cfg(not(debug_assertions))]
const CHECKED: bool = false;

#[inline(always)]
pub(crate) fn index<'a, T>(Storage { regs, .. }: &'a Storage<T>, reg: &Reg<T>) -> &'a T {
    if CHECKED {
        &regs[reg.index()]
    } else {
        debug_assert!(reg.index() < regs.len());
        unsafe { regs.get_unchecked(reg.index()) }
    }
}

#[inline(always)]
pub(crate) fn index_mut<'a, T>(
    Storage { regs, .. }: &'a mut Storage<T>,
    reg: &Reg<T>,
) -> &'a mut T {
    if CHECKED {
        &mut regs[reg.index()]
    } else {
        debug_assert!(reg.index() < regs.len());
        unsafe { regs.get_unchecked_mut(reg.index()) }
    }
}

pub(crate) fn push<T: Clone>(s: &mut Storage<T>, reg: &Reg<T>) {
    let v = index(s, reg).clone();
    s.stack.push(v);
}

pub(crate) fn pop<T: Clone>(s: &mut Storage<T>) -> T {
    s.stack.pop().expect("pop must be called on nonempty stack")
}

// Used in benchmarking code.

#[cfg(test)]
impl<T: Default> Storage<T> {
    #[cfg(feature = "unstable")]
    fn reset(&mut self) {
        self.stack.clear();
        for i in self.regs.iter_mut() {
            *i = Default::default();
        }
    }
}

#[cfg(test)]
impl<'a, LR: LineReader> Interp<'a, LR> {
    #[cfg(feature = "unstable")]
    pub(crate) fn reset(&mut self) {
        self.stack = Default::default();
        self.core.vars = Default::default();
        self.line = Default::default();
        self.core.regexes = Default::default();
        self.floats.reset();
        self.ints.reset();
        self.strs.reset();
        self.maps_int_int.reset();
        self.maps_int_float.reset();
        self.maps_int_str.reset();
        self.maps_str_int.reset();
        self.maps_str_float.reset();
        self.maps_str_str.reset();
        self.iters_int.reset();
        self.iters_str.reset();
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    fn map<K: ArrayKey, V>(entries: impl IntoIterator<Item = (K, V)>) -> HashMap<K, V> {
        entries.into_iter().collect()
    }

    fn order<K: Clone, V: Clone>(m: &HashMap<K, V>) -> Vec<(K, V)> {
        m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    #[test]
    fn sums_count_base_once() {
        // BEGIN set a[1] = 10: every worker starts from it, the main thread's value counts in
        // full and each other worker adds what it changed.
        let base = map([(1, 10), (2, 0)]);
        let first = map([(1, 13), (2, 1)]);
        let others = vec![map([(1, 15), (3, 7)]), map([(1, 10), (2, 4), (3, 1)])];
        let got = merge_maps(first, others, Some(&base));
        assert_eq!(got.len(), 3);
        assert_eq!(got[&1], 13 + 5);
        assert_eq!(got[&2], 1 + 4);
        assert_eq!(got[&3], 8);
    }

    #[test]
    fn deleting_a_begin_key() {
        // A worker deleted a key of BEGIN the others left alone: it is gone.
        let base = map([(1, 10), (2, 20)]);
        let first = map([(1, 10), (2, 20)]);
        let others = vec![map([(2, 20)]), map([(1, 10), (2, 21)])];
        let got = merge_maps(first, others, Some(&base));
        assert!(!got.contains_key(&1));
        assert_eq!(got[&2], 21);
        // The main thread deleted the whole array.
        let got = merge_maps(map([]), vec![map([(1, 10), (2, 20)])], Some(&base));
        assert!(got.is_empty());
        // Every thread deleted it.
        let got = merge_maps(map([(2, 20)]), vec![map([(2, 20)])], Some(&base));
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn strings_keep_a_value_a_worker_set() {
        let s = |x: &str| UniqueStr::from(Str::from(x.to_string()));
        let first = map([(s("a"), s("main")), (s("b"), s(""))]);
        let others = vec![map([(s("b"), s("w1")), (s("c"), s("w1"))])];
        let got = merge_maps(first, others, None);
        assert_eq!(got[&s("a")].bytes(), b"main");
        assert_eq!(got[&s("b")].bytes(), b"w1");
        assert_eq!(got[&s("c")].bytes(), b"w1");
    }

    #[test]
    fn order_depends_only_on_the_keys() {
        // The same counts shared out between workers in different ways: the merges sort in one
        // part or several, on one thread or several (`PARALLEL_MERGE_MIN`), and must agree.
        for n in [10i64, 1000, 50_000, 200_000] {
            let deal = |workers: usize, stride: usize| {
                let mut maps: Vec<HashMap<Int, Int>> = (0..workers).map(|_| map([])).collect();
                for (r, i) in (0..n * 3).enumerate() {
                    let key = i * 7919 % n;
                    *maps[(r / stride) % workers].entry(key).or_default() += 1;
                }
                let mut maps = maps.into_iter();
                let first = maps.next().unwrap();
                merge_maps(first, maps.collect(), None)
            };
            let want = order(&deal(1, 1));
            assert_eq!(want.len() as i64, n);
            assert!(want.iter().all(|&(_, c)| c == 3));
            for (workers, stride) in [(2, 1), (3, 17), (8, 64), (5, 1000)] {
                assert_eq!(order(&deal(workers, stride)), want, "n={n} -j {workers}");
            }
        }
    }
}
