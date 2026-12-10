use crate::common::{CancelSignal, ExecutionStrategy, FileSpec, Result};
use command::CommandReader;
// Fixed-seed hasher: keeps `for (k in a)` order reproducible across runs and backends.
pub(crate) type HashMap<K, V> = hashbrown::HashMap<K, V, foldhash::fast::FixedState>;
use awk_regex::AwkRegex;
use regex::bytes::Regex;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::hash::{BuildHasher, Hash};
use std::io;
use std::iter::FromIterator;
use std::mem;
use std::rc::Rc;
use std::str;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

pub(crate) mod array_stats;
pub mod avro_writer;
pub(crate) mod awk_regex;
pub(crate) mod command;
pub(crate) mod compare;
pub mod crypto;
pub mod date_time;
pub mod decimal;
pub mod df;
pub mod encoding;
pub mod float_parse;
pub mod math_util;
pub(crate) mod numfmt;
pub mod parquet_writer;

pub mod printf;
pub(crate) mod regex_memory;
pub(crate) mod shared_regex;
pub(crate) mod sorted_in;
pub mod splitter;
pub mod stats;
pub mod str_escape;
pub mod str_impl;
pub mod string_search;
pub(crate) mod typed_value;
pub mod utf8;
pub mod writers;
pub mod xlsx_writer;

pub mod config_util;
pub(crate) mod conn_pool;
pub mod csv;
pub mod decompress;
pub mod faker;
pub mod html;
pub mod http;
pub mod jev;
pub mod jev_functions;
pub mod json;
pub mod kv;
pub mod logging;
pub mod mysql;
pub mod network;
pub mod os_util;
pub mod postgres;
pub mod s3;
pub mod sqlite;
pub mod string_util;
pub mod text_funcs;
pub(crate) mod tls;

use crate::pushdown::FieldSet;
use splitter::ReaderState;
use splitter::batch::CSVReader;
use splitter::chunk::{ChunkProducer, OffsetChunk};
use splitter::regex::RegexSplitter;

pub(crate) use crate::builtins::Variables;
pub use command::run_command;
pub(crate) use command::run_command2;
pub(crate) use float_parse::{
    exact_int_literal, hextoi, parse_int_literal, parse_radix_literal, str_to_int, str_to_num, strtod,
};
pub(crate) use printf::FormatArg;
pub use splitter::{
    ChainedReader, Line, LineReader,
    batch::{escape_csv, escape_tsv},
};
pub use str_impl::{Str, UniqueStr};

/// How the memory of a compiled dynamic regex counts against `regex_memory`. Dynamic regexes can
/// come from input data (`$0 ~ $1`, `split($0, a, $2)`), so the caches are bounded by memory,
/// rather than by count so that programs matching against a few thousand distinct patterns
/// (e.g. from a lookup table) do not recompile on every record. Searching allocates the caches
/// of the regex engines, measured at up to about half the compiled size (more for Unicode
/// classes). Without the allocator's counters, a short pattern like `^us.r123$` is estimated
/// at about 16KB.
const REGEX_COST: EntryCost = EntryCost {
    measured_percent: 150,
    estimate: CostModel {
        base: 12 << 10,
        per_byte: 512,
    },
};

/// How the memory of a `LightMatcher` counts against `regex_memory`: measured while it is built
/// with the engine its first use builds (see `RegexCache::with_light_matcher`).
const LIGHT_COST: EntryCost = EntryCost {
    measured_percent: 100,
    estimate: CostModel {
        base: 4 << 10,
        per_byte: 256,
    },
};

pub struct RegexCache(
    // Compiled dynamic regexes. In a parallel run, copies of those shared by the workers (see the
    // last field).
    Registry<AwkRegex>,
    // Field separators that are a single character, which awk treats literally.
    Registry<AwkRegex>,
    // The IGNORECASE setting the regexes in the first and last registries were compiled with,
    // and the registries for the other setting, swapped back in when IGNORECASE changes again:
    // a program that toggles IGNORECASE per record keeps both sets of regexes cached.
    (bool, Registry<AwkRegex>, Registry<awk_regex::LightMatcher>),
    // Dynamic patterns that have not been used often enough yet to be worth compiling into the
    // first registry (see `with_light_matcher`).
    Registry<awk_regex::LightMatcher>,
    // The eviction round of `regex_memory` the registries last took part in.
    u64,
    // In a parallel run, the cache of compiled regexes shared by the workers: the first registry
    // is the first level, which needs no lock, and this the second (see `shared_lookup`).
    Option<Arc<shared_regex::SharedRegexes>>,
    // The dynamic patterns seen once, which the first registries admit when seen again (see
    // `with_light_matcher`).
    Doorkeeper,
);

/// The hashes of the dynamic patterns seen recently (in two generations, as `Ghosts`). A
/// pattern built from the input is often used once (`$0 ~ ("^ABC" $0 "[0-9]*$")`, one per
/// record): caching it costs more than the match (copying the key, measuring its memory,
/// eviction rounds), and pushes the patterns that are reused out of the cache. So a pattern is
/// cached when seen for the second time only.
#[derive(Default)]
struct Doorkeeper(Ghosts);

impl Doorkeeper {
    /// Whether the pattern with hash `hash` was seen recently, noting that it was seen now.
    fn seen(&mut self, hash: u64) -> bool {
        self.0.contains(hash) || {
            self.0.add(hash);
            false
        }
    }
}

/// A thread that takes a compiled regex from `SharedRegexes` counts this fraction of its memory
/// against its own budget: the compiled program is shared, but the copy has search caches of its
/// own (see `AwkRegex::share`), which the regex engines allocate on its first searches.
const SHARED_HIT_DIVISOR: usize = 3;

/// How many times a dynamic pattern is used with the cheap matcher (see
/// `awk_regex::LightMatcher`) before compiling it fully: a full regex takes 10–50 times longer to
/// build, but its prefilter and full DFA make matching faster.
const LIGHT_USES: u32 = 4;

impl Default for RegexCache {
    fn default() -> Self {
        RegexCache(
            Registry::with_memory_limit_and_ghosts(REGEX_COST),
            Registry::with_memory_limit(REGEX_COST),
            (
                false,
                Registry::with_memory_limit_and_ghosts(REGEX_COST),
                Registry::with_memory_limit_and_ghosts(LIGHT_COST),
            ),
            Registry::with_memory_limit_and_ghosts(LIGHT_COST),
            regex_memory::round(),
            None,
            Doorkeeper::default(),
        )
    }
}

/// A regex matching the single ASCII character `c` literally. IGNORECASE does not apply to it,
/// as in gawk (which only skips IGNORECASE for single-byte separators).
fn literal_regex(c: &str) -> Result<AwkRegex> {
    match Regex::new(&regex::escape(c)) {
        Ok(r) => Ok(AwkRegex::new(r)),
        Err(e) => err!("{}", e),
    }
}

/// Whether `pat` is a single ASCII character (other than " "), which awk treats literally (and
/// case-sensitively) when used as a field separator, in FS and in split(). A single multibyte
/// character is not: like gawk, it goes through the regex engine so that IGNORECASE applies
/// (it is never a regex metacharacter, so it still matches itself).
fn is_literal_separator(pat: &Str) -> bool {
    pat.with_bytes(|bs| matches!(bs, [b] if *b != b' ' && b.is_ascii()))
}

/// The blanks that separate fields under the default FS (`" "`). This is the same set the
/// main-input splitter uses (see `splitter::batch`), so a record splits the same way whether it
/// is read as main input, by `getline`, assigned to `$0` or passed to `split()`.
#[inline]
fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Whether any byte of the little-endian word `w` is a blank: the lowest set bit of the result
/// is the high bit of the first blank byte (bits above it may be false positives).
#[inline]
fn blank_bytes(w: u64) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let zero = |x: u64| x.wrapping_sub(LO) & !x & HI;
    zero(w ^ (LO * b' ' as u64))
        | zero(w ^ (LO * b'\t' as u64))
        | zero(w ^ (LO * b'\n' as u64))
        | zero(w ^ (LO * b'\r' as u64))
}

/// The index of the first blank in `bs[i..]` (or `bs.len()`), searched 8 bytes at a time
/// (SWAR). Out of line so the short-field loop of [`blank_fields`] stays small.
#[inline(never)]
fn find_blank(bs: &[u8], mut i: usize) -> usize {
    while let Some(word) = bs.get(i..i + 8) {
        let mask = blank_bytes(u64::from_le_bytes(word.try_into().unwrap()));
        if mask != 0 {
            return i + (mask.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < bs.len() && !is_blank(bs[i]) {
        i += 1;
    }
    i
}

/// The `(start, end)` byte ranges of the fields of `bs` under the default FS: the maximal runs
/// of non-blanks.
fn blank_fields(bs: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    // Most fields are short, and a plain byte loop is fastest for them; a field still running
    // after 16 bytes is finished by the word-at-a-time `find_blank`.
    const SCALAR_PREFIX: usize = 16;
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bs.len() && is_blank(bs[i]) {
            i += 1;
        }
        if i == bs.len() {
            return None;
        }
        let start = i;
        let scalar_end = bs.len().min(i + SCALAR_PREFIX);
        while i < scalar_end && !is_blank(bs[i]) {
            i += 1;
        }
        if i == scalar_end && i < bs.len() {
            i = find_blank(bs, i);
        }
        Some((start, i))
    })
}

/// Splits `s` by the default FS, pushing an empty string for fields projected away by
/// `used_fields`.
fn split_blanks<'a>(s: &Str<'a>, used_fields: &FieldSet, mut push: impl FnMut(Str<'a>)) {
    s.with_bytes(|bs| {
        for (i, (start, end)) in blank_fields(bs).enumerate() {
            push(if used_fields.get(i + 1) {
                s.slice_of(bs, start, end)
            } else {
                Str::default()
            });
        }
    })
}

/// The separator byte, when `pat` is a single ASCII character other than `" "` (one that awk
/// treats literally).
fn single_byte_separator(pat: &Str) -> Option<u8> {
    pat.with_bytes(|bs| match bs {
        [b] if *b != b' ' && b.is_ascii() => Some(*b),
        _ => None,
    })
}

/// Splits `s` at every occurrence of the byte `sep`, pushing an empty string for fields
/// projected away by `used_fields`. An empty `s` has no fields.
fn split_byte<'a>(s: &Str<'a>, sep: u8, used_fields: &FieldSet, mut push: impl FnMut(Str<'a>)) {
    s.with_bytes(|bs| {
        if bs.is_empty() {
            return;
        }
        let mut field = |i: usize, start: usize, end: usize| {
            push(if used_fields.get(i) {
                s.slice_of(bs, start, end)
            } else {
                Str::default()
            });
        };
        let mut prev = 0;
        let mut i = 1;
        for pos in memchr::memchr_iter(sep, bs) {
            field(i, prev, pos);
            prev = pos + 1;
            i += 1;
        }
        field(i, prev, bs.len());
    })
}

/// Splits `s` at the matches of `re`, as split() does for a regex separator.
fn split_with<'a>(
    re: &(impl awk_regex::Search + ?Sized),
    s: &Str<'a>,
    used_fields: &FieldSet,
    mut push: impl FnMut(Str<'a>),
) {
    s.split(
        re,
        |s, _| {
            push(s);
            1
        },
        used_fields,
    )
}

type FieldsAndSeps<'a> = (Vec<Str<'a>>, Vec<(Int, Str<'a>)>);

/// The fields and separators of `split(s, arr, re, seps)` for a regex separator `re` (see
/// `RegexCache::split_seps`).
fn split_seps_with<'a>(re: &(impl awk_regex::Search + ?Sized), s: &Str<'a>) -> FieldsAndSeps<'a> {
    let mut flds = Vec::new();
    let mut seps = Vec::new();
    if s.is_empty() {
        return (flds, seps);
    }
    s.with_bytes(|bs| {
        let mut prev = 0;
        for (start, end) in awk_regex::find_iter(re, bs) {
            // As in split(), empty matches do not separate fields.
            if start == end {
                continue;
            }
            flds.push(s.slice(prev, start));
            seps.push((flds.len() as Int, s.slice(start, end)));
            prev = end;
        }
        flds.push(s.slice(prev, bs.len()));
    });
    (flds, seps)
}

/// The fields and separators of `patsplit(s, arr, re, seps)` (see `RegexCache::patsplit_seps`).
fn patsplit_seps_with<'a>(
    re: &(impl awk_regex::Search + ?Sized),
    s: &Str<'a>,
) -> FieldsAndSeps<'a> {
    let mut flds = Vec::new();
    let mut seps = Vec::new();
    if s.is_empty() {
        return (flds, seps);
    }
    s.with_bytes(|bs| {
        let mut prev = 0;
        for (start, end) in awk_regex::find_iter(re, bs) {
            seps.push((flds.len() as Int, s.slice(prev, start)));
            flds.push(s.slice(start, end));
            prev = end;
        }
        seps.push((flds.len() as Int, s.slice(prev, bs.len())));
    });
    (flds, seps)
}

/// Replaces the contents of `arr` with `flds` (indexed from 1) and of `seps` with `sep_list`;
/// returns the number of fields.
fn fill_seps_maps<'a, K1, K2>(
    flds: Vec<Str<'a>>,
    sep_list: Vec<(Int, Str<'a>)>,
    arr: &SharedMap<K1, Str<'a>>,
    seps: &SharedMap<K2, Str<'a>>,
) -> Int
where
    K1: Hash + Eq + From<Int> + Detach,
    K2: Hash + Eq + From<Int> + Detach,
{
    let n = flds.len() as Int;
    arr.clear();
    for (i, f) in flds.into_iter().enumerate() {
        arr.insert(K1::from(i as Int + 1), f);
    }
    seps.clear();
    for (i, sep) in sep_list {
        seps.insert(K2::from(i), sep);
    }
    n
}

impl RegexCache {
    /// Switch to the regexes compiled with the current IGNORECASE setting, if it changed since the
    /// last lookup, and take part in the eviction rounds of `regex_memory` that started since: the
    /// registries evict their entries last used before the cutoff of the round, which may be
    /// none of them (see `Registry::evict_before`).
    fn sync(&mut self) {
        let ignore_case = awk_regex::ignore_case();
        if self.2.0 != ignore_case {
            std::mem::swap(&mut self.0, &mut self.2.1);
            std::mem::swap(&mut self.3, &mut self.2.2);
            self.2.0 = ignore_case;
        }
        let round = regex_memory::round();
        if self.4 != round {
            self.4 = round;
            self.0.sync_budget(round);
            self.1.sync_budget(round);
            self.2.1.sync_budget(round);
            self.2.2.sync_budget(round);
            self.3.sync_budget(round);
        }
    }
    pub(crate) fn with_regex<T>(
        &mut self,
        pat: &Str,
        mut f: impl FnMut(&AwkRegex) -> T,
    ) -> Result<T> {
        self.sync();
        if let Some(re) = self.0.lookup(pat) {
            return Ok(f(re));
        }
        if let Some(re) = self.shared_lookup(pat) {
            return Ok(f(re));
        }
        self.compile_and_cache(pat, |re| Ok(f(re)))
    }

    /// Joins the workers of a parallel run in sharing their compiled regexes through `shared`.
    pub(crate) fn join_shared(&mut self, shared: Arc<shared_regex::SharedRegexes>) {
        self.5 = Some(shared);
    }

    /// Leaves the parallel run joined with `join_shared`.
    pub(crate) fn leave_shared(&mut self) {
        self.5 = None;
    }

    /// The cache of compiled regexes shared by the workers of the parallel run this thread is
    /// part of, if any.
    pub(crate) fn shared(&self) -> Option<Arc<shared_regex::SharedRegexes>> {
        self.5.clone()
    }

    /// A copy of the compiled regex for `pat` from the cache shared by the workers of a parallel
    /// run, cached in the first registry. To be called after a miss there.
    fn shared_lookup(&mut self, pat: &Str) -> Option<&AwkRegex> {
        let shared = self.5.as_ref()?;
        let (re, cost) = pat.with_bytes(|bs| shared.get(self.2.0, bs))?;
        let re = AwkRegex::share(&re);
        self.0.insert(pat, re, Some(cost / SHARED_HIT_DIVISOR));
        self.sync();
        self.0.lookup(pat).map(|re| &*re)
    }

    /// Compiles `pat`, which is not cached, runs `f` with the regex and caches it, also in the
    /// cache shared by the workers of a parallel run.
    fn compile_and_cache<R>(
        &mut self,
        pat: &Str,
        f: impl FnOnce(&AwkRegex) -> Result<R>,
    ) -> Result<R> {
        let shared = self.5.clone();
        let ignore_case = self.2.0;
        // In a parallel run, the regex compiled, stored in `shared`; this worker uses a copy.
        let origin = Cell::new(None);
        let res = self.0.get_measured(
            pat,
            |s| match awk_regex::compile(s) {
                Ok(r) => Ok(match &shared {
                    Some(sh) => {
                        let r = Arc::new(r.counted_shared(sh.used_counter()));
                        let copy = AwkRegex::share(&r);
                        origin.set(Some(r));
                        copy
                    }
                    None => r.counted(),
                }),
                Err(e) => err!("{}", awk_regex::compile_error(s, &e)),
            },
            |re, measured| {
                if let (Some(sh), Some(origin)) = (&shared, origin.take()) {
                    let cost = measured.unwrap_or_else(|| REGEX_COST.estimate.cost(pat.len()));
                    let kept = pat.with_bytes(|bs| sh.insert(ignore_case, bs, &origin, cost));
                    // Another worker compiled it meanwhile: share theirs.
                    if !Arc::ptr_eq(&kept, &origin) {
                        *re = AwkRegex::share(&kept);
                    }
                }
                f(re)
            },
        );
        // Take part right away in an eviction round the new entry started.
        self.sync();
        res
    }
    /// Runs `f` with the regex that separates records for `rs`: a single ASCII character `RS` is
    /// matched literally (ignoring IGNORECASE), as in POSIX awk and gawk; longer values, and a
    /// single multibyte character (so that IGNORECASE applies to it, as in gawk), are regexes.
    pub(crate) fn with_record_separator<T>(
        &mut self,
        rs: &Str,
        mut f: impl FnMut(&AwkRegex) -> T,
    ) -> Result<T> {
        let single_char = rs.with_bytes(|bs| matches!(bs, [b] if b.is_ascii()));
        if single_char {
            self.sync();
            self.1.get(rs, literal_regex, |x| f(x))
        } else {
            self.with_regex(rs, f)
        }
    }
    /// Runs `f` with a searcher for the dynamic pattern `pat`, to search `s` (and only `s`, see
    /// `with_light_matcher`).
    pub(crate) fn with_search<T>(
        &mut self,
        pat: &Str,
        s: &Str,
        f: impl FnOnce(&dyn awk_regex::Search) -> T,
    ) -> Result<T> {
        self.with_search_fallible(pat, s, |re| Ok(f(re)))
    }
    pub(crate) fn with_search_fallible<T>(
        &mut self,
        pat: &Str,
        s: &Str,
        f: impl FnOnce(&dyn awk_regex::Search) -> Result<T>,
    ) -> Result<T> {
        // The cache comes first: a hit skips scanning the pattern for literal text, which
        // dynamic patterns are seldom cached as (only through paths without the literal check,
        // and `AwkRegex` then searches literal text without its regex anyway).
        self.sync();
        if let Some(re) = self.0.lookup(pat) {
            return f(re);
        }
        let mut f = Some(f);
        // Literal text (`gsub("eps", "E")`) needs no regex, cached or not.
        let literal = pat.with_bytes(|p| {
            let (kind, lit) = awk_regex::as_literal(p)?;
            Some(f.take().unwrap()(&awk_regex::LiteralSearch::new(kind, lit)))
        });
        if let Some(res) = literal {
            return res;
        }
        if let Some(re) = self.shared_lookup(pat) {
            return f.take().unwrap()(re);
        }
        let light = s.with_bytes(|bs| {
            let f = &mut f;
            self.with_light_matcher(pat, bs, |m| {
                if !m.may_match(bs) {
                    return Some(f.take().unwrap()(&awk_regex::NoMatch));
                }
                m.with_engine(bs, |e| f.take().unwrap()(e))
            })
        });
        if let Some(res) = light {
            return res;
        }
        // `f` was not called.
        let f = f.take().unwrap();
        self.compile_and_cache(pat, |re| f(re))
    }

    /// Runs `f` with the light matcher (see `awk_regex::LightMatcher`) for a dynamic pattern that
    /// is not compiled yet, with this use counted, to search `hay`; `None` once the pattern has
    /// been used `LIGHT_USES` times (it is then compiled fully), or when it does not parse
    /// (`compile` then reports the error), or when `f` returns `None`. Patterns built from the
    /// input are often each used once (`$0 ~ ("^[a-z]+ " $9)`, `match($0, "^" $1)`), so a new
    /// pattern starts with the matcher that is cheap to build; and the matcher for a pattern seen
    /// for the first time (see `Doorkeeper`) is not even cached, but dropped after this use.
    ///
    /// A pattern whose compiled regex was evicted recently is not compiled again (see `Ghosts`):
    /// when the patterns in use do not fit in the budget as compiled regexes, compiling them
    /// again (25–90µs) on every round through them costs more than matching with the light
    /// matcher, which also takes several times less memory, so that more of them stay cached.
    fn with_light_matcher<T>(
        &mut self,
        pat: &Str,
        hay: &[u8],
        f: impl FnOnce(&mut awk_regex::LightMatcher) -> Option<T>,
    ) -> Option<T> {
        let new = || {
            pat.with_bytes(|bs| {
                str::from_utf8(bs)
                    .ok()
                    .and_then(awk_regex::LightMatcher::new)
            })
        };
        let uses = match self.3.lookup(pat) {
            Some(m) => m.uses,
            None => {
                // A pattern seen for the first time is matched with a matcher that is dropped
                // after this use; so is one whose matcher was evicted recently, unless it fits
                // without evicting others: when the patterns in use do not fit in the budget even
                // as light matchers, building a matcher costs less than caching it only to evict
                // it (and others) again.
                let hash = pat.with_bytes(|bs| self.3.key_hash(bs));
                let thrashing = || {
                    self.3.was_evicted_hash(hash)
                        && !regex_memory::has_room(self.3.cost(pat.len(), None))
                };
                if !self.6.seen(hash) || thrashing() {
                    return f(&mut new()?);
                }
                // Measure the memory of the matcher with the engine its first use builds.
                let (m, measured) = regex_memory::measure(|| {
                    let mut m = new()?;
                    m.prepare(hay);
                    Some(m)
                });
                // Count the use that let the pattern in.
                self.3.insert(pat, m?, measured).uses = 1;
                // Take part right away in an eviction round the new entry started.
                self.sync();
                1
            }
        };
        if uses >= LIGHT_USES && !self.0.was_evicted(pat) {
            self.3.remove(pat);
            return None;
        }
        let m = self.3.lookup(pat)?;
        m.uses = m.uses.saturating_add(1);
        f(m)
    }

    pub(crate) fn get_line<'a, LR: LineReader>(
        &mut self,
        file: &Str<'a>,
        pat: &Str<'a>,
        reg: &mut FileRead<LR>,
        is_file: bool,
    ) -> Result<Str<'a>> {
        // Keep the read state for the read-error check of this getline (see `FileRead::read_err`):
        // getline then looks the reader up once rather than twice.
        reg.last_read_state = None;
        let (line, state) = if is_file {
            reg.with_file(file, |reader| {
                let line = reader.read_record(pat, self)?;
                Ok((line, reader.read_state()))
            })?
        } else {
            reg.with_cmd(file, |reader| {
                let line = reader.read_record(pat, self)?;
                Ok((line, reader.read_state()))
            })?
        };
        reg.last_read_state = Some((is_file, state));
        Ok(line.upcast())
    }

    // This only gets used if getline is invoked explicitly without an input file argument.
    /// Reads the next record of the main input. `filename` is the current FILENAME, see
    /// `FileRead::input_ended`.
    pub(crate) fn get_line_stdin<'a, LR: LineReader>(
        &mut self,
        pat: &Str<'a>,
        filename: &Str,
        reg: &mut FileRead<LR>,
    ) -> Result<(/* file changed */ bool, Str<'a>)> {
        let (mut changed, line) = reg.stdin.read_record(pat, self)?;
        match reg.stdin.read_state() {
            0 => changed |= reg.input_ended(filename),
            1 => stats::input_record(),
            _ => {}
        }
        Ok((changed, line.upcast()))
    }
    pub(crate) fn get_line_stdin_reuse<LR: LineReader>(
        &mut self,
        pat: &Str,
        filename: &Str,
        reg: &mut FileRead<LR>,
        old_line: &mut LR::Line,
    ) -> Result</*file changed */ bool> {
        // Read into the spare buffer (reusing its allocations), so that the current record is
        // still around if we reach the end of the input: awk keeps the last record ($0, NF and
        // the fields) in END.
        let spare = match &mut reg.spare_line {
            Some(spare) => spare,
            None => {
                let mut changed = reg.stdin.read_line_reuse(pat, self, old_line)?;
                match reg.stdin.read_state() {
                    0 => changed |= reg.input_ended(filename),
                    1 => stats::input_record(),
                    _ => {}
                }
                reg.spare_line = Some(old_line.clone());
                return Ok(changed);
            }
        };
        mem::swap(old_line, spare);
        let mut changed = reg.stdin.read_line_reuse(pat, self, old_line)?;
        match reg.stdin.read_state() {
            // End of input: no new record was read.
            0 => {
                mem::swap(old_line, spare);
                changed |= reg.input_ended(filename);
            }
            1 => stats::input_record(),
            _ => {}
        }
        Ok(changed)
    }
    fn split_internal<'a>(
        &mut self,
        pat: &Str,
        s: &Str<'a>,
        used_fields: &FieldSet,
        mut push: impl FnMut(Str<'a>),
    ) -> Result<()> {
        if pat.is_empty() {
            // An empty separator splits into characters (as in gawk).
            s.with_bytes(|bs| {
                let mut push_field = |i: usize, start: usize, end: usize| {
                    if used_fields.get(i + 1) {
                        push(s.slice(start, end));
                    } else {
                        push(Str::default());
                    }
                };
                // Same units as `chars()`/`length()`: bytes under `-b`, otherwise chars, with
                // each invalid UTF-8 sequence as one char (valid chars around it stay whole).
                if bs.is_ascii() || str_impl::characters_as_bytes() {
                    (0..bs.len()).for_each(|i| push_field(i, i, i + 1));
                } else {
                    let (mut i, mut start) = (0, 0);
                    while start < bs.len() {
                        let end = start + str_impl::char_width(&bs[start..]);
                        push_field(i, start, end);
                        i += 1;
                        start = end;
                    }
                }
            });
            return Ok(());
        }
        if pat == &Str::from(" ") {
            // The default FS: fields are separated by runs of blanks (see `is_blank`).
            split_blanks(s, used_fields, push);
            Ok(())
        } else if let Some(sep) = single_byte_separator(pat) {
            split_byte(s, sep, used_fields, push);
            Ok(())
        } else if is_literal_separator(pat) {
            self.sync();
            self.1.get(pat, literal_regex, |re| {
                s.split(
                    re,
                    |s, _| {
                        push(s);
                        1
                    },
                    used_fields,
                )
            })
        } else {
            self.with_search(pat, s, |re| split_with(re, s, used_fields, &mut push))
        }
    }
    pub(crate) fn split_regex<'a>(
        &mut self,
        pat: &Str,
        s: &Str<'a>,
        used_fields: &FieldSet,
        v: &mut Vec<Str<'a>>,
    ) -> Result<()> {
        self.split_internal(pat, s, used_fields, |s| v.push(s))
    }

    pub(crate) fn split_regex_intmap<'a>(
        &mut self,
        pat: &Str<'a>,
        s: &Str<'a>,
        m: &IntMap<Str<'a>>,
    ) -> Result<()> {
        let mut i = 0i64;
        let mut m_b = m.0.borrow_mut();
        m_b.clear();
        self.split_internal(pat, s, &FieldSet::all(), |s| {
            i += 1;
            m_b.insert(i, s);
        })
    }

    pub(crate) fn split_regex_strmap<'a>(
        &mut self,
        pat: &Str<'a>,
        s: &Str<'a>,
        m: &StrMap<'a, Str<'a>>,
    ) -> Result<()> {
        let mut i = 0i64;
        let mut m_b = m.0.borrow_mut();
        m_b.clear();
        self.split_internal(pat, s, &FieldSet::all(), |s| {
            i += 1;
            m_b.insert(convert::<i64, Str<'_>>(i), s);
        })
    }

    /// `split_regex_intmap` with a constant-folded regex (never one of the separators that
    /// `split_internal` treats specially).
    pub(crate) fn split_const_intmap<'a>(re: &AwkRegex, s: &Str<'a>, m: &IntMap<Str<'a>>) {
        let mut i = 0i64;
        let mut m_b = m.0.borrow_mut();
        m_b.clear();
        split_with(re, s, &FieldSet::all(), |s| {
            i += 1;
            m_b.insert(i, s);
        })
    }

    /// `split_regex_strmap` with a constant-folded regex.
    pub(crate) fn split_const_strmap<'a>(re: &AwkRegex, s: &Str<'a>, m: &StrMap<'a, Str<'a>>) {
        let mut i = 0i64;
        let mut m_b = m.0.borrow_mut();
        m_b.clear();
        split_with(re, s, &FieldSet::all(), |s| {
            i += 1;
            m_b.insert(convert::<i64, Str<'_>>(i), s);
        })
    }

    /// `split(s, arr, pat, seps)`: the fields of `s` and the separators, as gawk fills `seps`:
    /// `seps[i]` is the separator between field i and field i+1. With the default `" "`, leading
    /// and trailing blanks are kept as `seps[0]` and `seps[n]`; an empty `pat` splits into
    /// characters separated by empty strings.
    pub(crate) fn split_seps<'a>(
        &mut self,
        pat: &Str,
        s: &Str<'a>,
    ) -> Result<FieldsAndSeps<'a>> {
        let mut flds = Vec::new();
        let mut seps = Vec::new();
        if s.is_empty() {
            return Ok((flds, seps));
        }
        if pat.is_empty() {
            self.split_internal(pat, s, &FieldSet::all(), |f| flds.push(f))?;
            seps.extend((1..flds.len()).map(|i| (i as Int, Str::default())));
            return Ok((flds, seps));
        }
        if pat == &Str::from(" ") {
            s.with_bytes(|bs| {
                let mut prev = 0;
                for (start, end) in blank_fields(bs) {
                    if start > prev {
                        seps.push((flds.len() as Int, s.slice(prev, start)));
                    }
                    flds.push(s.slice(start, end));
                    prev = end;
                }
                if prev < bs.len() {
                    seps.push((flds.len() as Int, s.slice(prev, bs.len())));
                }
            });
            return Ok((flds, seps));
        }
        if is_literal_separator(pat) {
            self.sync();
            self.1.get(pat, literal_regex, |re| split_seps_with(re, s))
        } else {
            self.with_search(pat, s, |re| split_seps_with(re, s))
        }
    }

    /// `patsplit(s, arr, re, seps)`: the matches of `re` in `s` are the fields, and the text
    /// around them the separators, as gawk fills `seps`: `seps[0]` is the text before the first
    /// field and `seps[i]` the text after field i (both kept even when empty). An empty match is
    /// a field unless it directly follows another match.
    pub(crate) fn patsplit_seps<'a>(
        &mut self,
        pat: &Str,
        s: &Str<'a>,
    ) -> Result<FieldsAndSeps<'a>> {
        if s.is_empty() {
            return Ok(Default::default());
        }
        self.with_search(pat, s, |re| patsplit_seps_with(re, s))
    }

    /// `split(s, arr, pat, seps)` (or `patsplit` when `patsplit` is set): replaces the contents
    /// of `arr` with the fields of `s` (indexed from 1) and of `seps` with the separators;
    /// returns the number of fields.
    pub(crate) fn split_seps_maps<'a, K1, K2>(
        &mut self,
        pat: &Str,
        s: &Str<'a>,
        arr: &SharedMap<K1, Str<'a>>,
        seps: &SharedMap<K2, Str<'a>>,
        patsplit: bool,
    ) -> Result<Int>
    where
        K1: Hash + Eq + From<Int> + Detach,
        K2: Hash + Eq + From<Int> + Detach,
    {
        let (flds, sep_list) = if patsplit {
            self.patsplit_seps(pat, s)?
        } else {
            self.split_seps(pat, s)?
        };
        Ok(fill_seps_maps(flds, sep_list, arr, seps))
    }

    /// `split_seps_maps` with a constant-folded regex (for split(), never one of the separators
    /// that `split_seps` treats specially).
    pub(crate) fn split_seps_maps_const<'a, K1, K2>(
        re: &AwkRegex,
        s: &Str<'a>,
        arr: &SharedMap<K1, Str<'a>>,
        seps: &SharedMap<K2, Str<'a>>,
        patsplit: bool,
    ) -> Int
    where
        K1: Hash + Eq + From<Int> + Detach,
        K2: Hash + Eq + From<Int> + Detach,
    {
        let (flds, sep_list) = if patsplit {
            patsplit_seps_with(re, s)
        } else {
            split_seps_with(re, s)
        };
        fill_seps_maps(flds, sep_list, arr, seps)
    }

    pub(crate) fn regex_const_match_loc(
        vars: &mut Variables,
        re: &(impl awk_regex::Search + ?Sized),
        s: &Str,
    ) -> Result<Int> {
        Self::store_match_loc(vars, s, |bs| str_impl::find_first_char_aligned(re, bs))
    }
    /// Sets RSTART and RLENGTH to the match `find` reports in `s` and returns RSTART.
    fn store_match_loc(
        vars: &mut Variables,
        s: &Str,
        find: impl FnOnce(&[u8]) -> Option<(usize, usize)>,
    ) -> Result<Int> {
        use crate::builtins::Variable;
        // RSTART and RLENGTH count chars, as `length()` and `substr()` do.
        let (start, len) = s.with_bytes(|bs| match find(bs) {
            Some((from, to)) => {
                let start = s.chars_before(bs, from) as Int;
                let len = s.chars_between(bs, from, to) as Int;
                (start + 1, len)
            }
            None => (0, -1),
        });
        vars.store_int(Variable::RSTART, start)?;
        vars.store_int(Variable::RLENGTH, len)?;
        Ok(start)
    }
    /// The leftmost match of `pat` in `s` when `pat` is literal text (see `awk_regex::as_literal`),
    /// found without compiling a regex; `None` when `pat` is not literal.
    fn find_literal(pat: &Str, s: &Str) -> Option<Option<(usize, usize)>> {
        pat.with_bytes(|p| {
            let (kind, lit) = awk_regex::as_literal(p)?;
            Some(s.with_bytes(|bs| awk_regex::find_literal(kind, lit, bs)))
        })
    }
    pub(crate) fn regex_match_loc(
        &mut self,
        vars: &mut Variables,
        pat: &Str,
        s: &Str,
    ) -> Result<Int> {
        // `with_search_fallible` checks for literal text itself, after the cache.
        self.with_search_fallible(pat, s, |re| Self::regex_const_match_loc(vars, re, s))
    }

    /// gawk's `match(s, re, arr)`: like `match(s, re)`, and also clears `arr` and passes the whole
    /// match (group 0) and each participating capture group to `f` as (group, text, start, len),
    /// with the start (1-based) and length counted in chars, and the name of the group if it has one.
    fn regex_match_captures<'a>(
        &mut self,
        vars: &mut Variables,
        pat: &Str<'a>,
        s: &Str<'a>,
        mut f: impl FnMut(Int, Option<&str>, Str<'a>, Int, Int),
    ) -> Result<Int> {
        self.with_search_fallible(pat, s, |re| {
            let caps = s.with_bytes(|bs| {
                str_impl::find_first_char_aligned(re, bs)
                    .and_then(|(from, to)| awk_regex::captures_at(re, bs, from, to))
            });
            let groups: Vec<(usize, usize, usize)> = match &caps {
                Some(caps) => caps
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| m.map(|(from, to)| (i, from, to)))
                    .collect(),
                None => Vec::new(),
            };
            let (start, len) = s.with_bytes(|bs| {
                for &(i, from, to) in groups.iter() {
                    let start = s.chars_before(bs, from) as Int + 1;
                    let len = s.chars_between(bs, from, to) as Int;
                    let name = caps.as_ref().and_then(|c| c.name(i));
                    f(i as Int, name, s.slice(from, to), start, len);
                }
                match groups.first() {
                    Some(&(_, from, to)) => (
                        s.chars_before(bs, from) as Int + 1,
                        s.chars_between(bs, from, to) as Int,
                    ),
                    None => (0, -1),
                }
            });
            use crate::builtins::Variable;
            vars.store_int(Variable::RSTART, start)?;
            vars.store_int(Variable::RLENGTH, len)?;
            Ok(start)
        })
    }

    /// `match(s, re, arr)`: as gawk, `arr[n]` is the text of group `n`, and `arr[n, "start"]` and
    /// `arr[n, "length"]` (joined with `subsep`, the current SUBSEP) its position. A named group
    /// (`(?P<name>...)`) is also stored under its name: `arr["name"]`, `arr["name", "start"]`, ...
    pub(crate) fn regex_match_strmap<'a>(
        &mut self,
        vars: &mut Variables,
        pat: &Str<'a>,
        s: &Str<'a>,
        m: &StrMap<'a, Str<'a>>,
        subsep: &Str<'a>,
    ) -> Result<Int> {
        m.clear();
        let start_key = Str::concat(subsep.clone(), Str::from("start"));
        let length_key = Str::concat(subsep.clone(), Str::from("length"));
        self.regex_match_captures(vars, pat, s, |i, name, text, start, len| {
            let keys = std::iter::once(Str::from(i)).chain(name.map(|n| Str::from(n.to_string())));
            for n in keys {
                m.insert(n.clone(), text.clone());
                m.insert(Str::concat(n.clone(), start_key.clone()), Str::from(start));
                m.insert(Str::concat(n, length_key.clone()), Str::from(len));
            }
        })
    }

    pub(crate) fn regex_const_match(pat: &AwkRegex, s: &Str) -> bool {
        s.with_bytes(|bs| pat.is_match(bs))
    }

    /// `regex_const_match` for a regex embedded in the program (see `AwkRegex::const_is_match`).
    pub(crate) fn program_regex_match(pat: &AwkRegex, s: &Str) -> bool {
        s.with_bytes(|bs| pat.const_is_match(bs))
    }

    pub(crate) fn is_regex_match(&mut self, pat: &Str, s: &Str) -> Result<bool> {
        // The cache comes first, as in `with_search_fallible`.
        self.sync();
        if let Some(re) = self.0.lookup(pat) {
            return Ok(Self::regex_const_match(re, s));
        }
        if let Some(found) = Self::find_literal(pat, s) {
            return Ok(found.is_some());
        }
        // Patterns built from the input are often each used once (`$0 ~ ("^[a-z]+ " $9)`): see
        // `with_light_matcher`.
        if let Some(re) = self.shared_lookup(pat) {
            return Ok(Self::regex_const_match(re, s));
        }
        if let Some(res) = s.with_bytes(|bs| self.with_light_matcher(pat, bs, |m| m.is_match(bs))) {
            return Ok(res);
        }
        self.with_regex(pat, |re| Self::regex_const_match(re, s))
    }
}

#[derive(Clone)]
pub(crate) struct FileWrite(writers::Registry, StdoutState);

/// What was written to stdout, for `df_print`: with `-o`, stdout is a single table whose header is
/// its first line, so a table printed after other output must not write its header again.
#[derive(Clone, Default)]
struct StdoutState {
    /// Something (`print`, `printf`, `df_print`) was written to stdout.
    written: bool,
    /// The header line of the table `df_print` started stdout with, if it did.
    table_header: Option<Vec<u8>>,
}

impl Default for FileWrite {
    fn default() -> FileWrite {
        FileWrite::new(writers::default_factory())
    }
}

impl FileWrite {
    pub(crate) fn flush_all(&mut self) -> Result<()> {
        self.0.flush_all()
    }
    /// Whether the file `name` is open for output (`print > name` not yet closed).
    pub(crate) fn is_file_open(&self, name: &Str) -> bool {
        self.0.is_file_open(name)
    }
    /// awk's `fflush(name)`: 0 on success, -1 (with a warning, as in gawk, and `ERRNO` set like
    /// `close`) if `name` is not open for output.
    pub(crate) fn fflush(&mut self, name: &Str) -> Result<Int> {
        if self.0.flush_named(name)? {
            return Ok(0);
        }
        stdlib_warning(
            "fflush",
            format_args!("`{}' is not an open file or pipe", name.as_str()),
        );
        Ok(-1)
    }
    /// Check that the output of a redirection can be opened; see `Registry::check_output`.
    /// Callers treat an error as fatal, unlike errors from the write itself.
    pub(crate) fn check_output(&mut self, path: Option<(&Str, FileSpec)>) -> Result<()> {
        match path {
            Some((name, fspec)) => self.0.check_output(name, fspec),
            None => Ok(()),
        }
    }
    pub(crate) fn flush_stdout(&mut self) -> Result<()> {
        self.0.get_file(None)?.flush()
    }
    /// See [`writers::Registry::start_ordered_output`].
    pub(crate) fn start_ordered_output(&self) {
        self.0.start_ordered_output()
    }
    /// Close an output file or command. Returns the command's exit status, 0 for a file, or
    /// `None` if `path` was never opened for output.
    pub(crate) fn close(&mut self, path: &Str) -> Result<Option<Int>> {
        self.0.close(path)
    }
    pub(crate) fn new(ff: impl writers::FileFactory) -> FileWrite {
        FileWrite(writers::Registry::from_factory(ff), StdoutState::default())
    }

    /// Whether anything was written to stdout (`close` only flushes stdout, its writer stays).
    pub(crate) fn stdout_written(&self) -> bool {
        self.1.written
    }
    /// The header line of the table `df_print` started stdout with, if it did.
    pub(crate) fn stdout_table_header(&self) -> Option<&[u8]> {
        self.1.table_header.as_deref()
    }
    /// Records the header line of the table `df_print` starts stdout with.
    pub(crate) fn set_stdout_table_header(&mut self, header: Vec<u8>) {
        self.1.table_header = Some(header);
    }

    pub(crate) fn shutdown(&mut self) -> Result<()> {
        self.0.destroy_and_flush_all_files()
    }

    /// Write the output of a `printf` (already formatted with `printf::FormatCache::printf`).
    ///
    /// Formatting and writing are kept separate so that callers can report format errors while
    /// still exiting silently on write errors (e.g. a closed pipe).
    pub(crate) fn write_printf(&mut self, path: Option<(&Str, FileSpec)>, s: &[u8]) -> Result<()> {
        let (handle, fspec) = if let Some((out_file, fspec)) = path {
            if !matches!(fspec, FileSpec::Cmd) && writers::is_stdout(out_file) {
                stats::output_text(s);
                self.1.written = true;
            }
            (self.0.get_handle(Some(out_file), fspec)?, fspec)
        } else {
            stats::output_text(s);
            self.1.written = true;
            (
                self.0.get_handle(None, FileSpec::default())?,
                FileSpec::default(),
            )
        };
        handle.write_bytes(s, fspec)
    }
    pub(crate) fn write_all(
        &mut self,
        ss: &[&Str],
        out_spec: Option<(&Str, FileSpec)>,
    ) -> Result<()> {
        if let Some((path, spec)) = out_spec {
            if !matches!(spec, FileSpec::Cmd) && writers::is_stdout(path) {
                stats::output_records(1);
                self.1.written = true;
            }
            self.0.get_handle(Some(path), spec)?.write_all(ss, spec)
        } else {
            stats::output_records(1);
            self.1.written = true;
            self.0
                .get_handle(None, FileSpec::default())?
                .write_all(ss, FileSpec::Append)
        }
    }
}

pub const CHUNK_SIZE: usize = 128 << 10;
/// The default chunk size with `-pr` (see `main`).
pub const PARALLEL_CHUNK_SIZE: usize = 512 << 10;

#[derive(Default)]
pub(crate) struct Inputs {
    files: Registry<GetlineFile>,
    commands: Registry<RegexSplitter<CommandReader>>,
}

pub(crate) struct FileRead<LR: LineReader = RegexSplitter<Box<dyn io::Read + Send>>> {
    pub(crate) inputs: Inputs,
    stdin: LR,
    // A second buffer for the main input's current record, see `get_line_stdin_reuse`. It is
    // initialized from the first record, so that it has the same field projection.
    spare_line: Option<LR::Line>,
    named_columns: Option<Vec<Str<'static>>>,
    used_fields: FieldSet,
    backup_used_fields: FieldSet,
    named_columns_applied: bool,
    // The read state of the last `getline < file` (is_file = true) or `cmd | getline`, which
    // the read-error check that follows it takes instead of looking the reader up a second time.
    last_read_state: Option<(/* is_file */ bool, Int)>,
    // Set once the main input is exhausted before a record of the last input file was read:
    // that file's name, for `FILENAME` (see `input_end_file`). Never set for the readers of the
    // workers of a parallel program, which do not see the whole input.
    end_filename: Option<Str<'static>>,
    is_worker: bool,
}

// Set when -H applies to more than one input file, see `FileRead::update_named_columns`.
static MULTI_FILE_HEADERS: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_multi_file_headers(multi: bool) {
    MULTI_FILE_HEADERS.store(multi, Ordering::Relaxed);
}

// The name and the position (1-based) of the last main input file, see `set_last_input_file`.
static LAST_INPUT_FILE: std::sync::OnceLock<(String, u32)> = std::sync::OnceLock::new();

/// Records the name (as in `FILENAME`) of the last main input file, and the number of input
/// files. When the input ends without a record of that file (it is empty), `FILENAME` is that
/// name and `FNR` is 0 in `END`, as in gawk: the readers skip empty files, so they never report
/// the switch to it.
pub(crate) fn set_last_input_file(name: &str, count: usize) {
    let _ = LAST_INPUT_FILE.set((name.to_string(), count as u32));
}

/// The `FILENAME` once the main input is exhausted (with `FNR` 0): `None` when `filename` (that
/// of the last record read) is already the last input file, or no input file was given.
pub(crate) fn input_end_file(filename: &Str) -> Option<Str<'static>> {
    let (last, _) = LAST_INPUT_FILE.get()?;
    if filename.with_bytes(|bs| bs == last.as_bytes()) {
        return None;
    }
    Some(Str::from(last.clone()).unmoor())
}

/// As `input_end_file`, for a parallel program once the results of its workers are combined:
/// `version` is the position of the last file a record was read from (see
/// `LineReader::file_version`) and `fnr` the number of records read from it. The name a worker
/// reports may already be that of the empty file that follows, so the position decides; a worker
/// that only saw the end of the input reports position 1 (or more) without a record.
pub(crate) fn input_end_file_version(version: u32, fnr: Int) -> Option<Str<'static>> {
    let (last, count) = LAST_INPUT_FILE.get()?;
    if version >= *count && fnr > 0 {
        return None;
    }
    Some(Str::from(last.clone()).unmoor())
}

impl<LR: LineReader> FileRead<LR> {
    pub(crate) fn try_resize(
        &self,
        size: usize,
    ) -> Vec<impl FnOnce() -> Option<Self> + Send + use<LR>> {
        self.stdin
            .request_handles(size)
            .into_iter()
            .map(|x| {
                let fields = self.used_fields.clone();
                move || {
                    let stdin = x();
                    if stdin.wait() {
                        Some(FileRead {
                            inputs: Default::default(),
                            spare_line: None,
                            named_columns: None,
                            used_fields: fields.clone(),
                            backup_used_fields: fields,
                            named_columns_applied: true,
                            last_read_state: None,
                            end_filename: None,
                            is_worker: true,
                            stdin,
                        })
                    } else {
                        None
                    }
                }
            })
            .collect()
    }

    /// Close an input file or command. Returns the command's exit status, 0 for a file, or
    /// `None` if `path` was not open for input.
    pub(crate) fn close(&mut self, path: &Str) -> Option<Int> {
        let file = self.inputs.files.remove(path);
        let cmd = self
            .inputs
            .commands
            .take(path)
            .map(|mut c| c.inner_mut().close());
        cmd.or(if file { Some(0) } else { None })
    }

    pub(crate) fn new(
        stdin: LR,
        used_fields: FieldSet,
        named_columns: Option<Vec<&[u8]>>,
    ) -> FileRead<LR> {
        let backup_used_fields = used_fields;
        let used_fields = if named_columns.is_some() {
            // In header-parsing mode we parse all columns until `update_named_columns` is called
            // to ensure that we parse the entire header. Otherwise we just use the same field set
            // as before.
            FieldSet::all()
        } else {
            backup_used_fields.clone()
        };
        let mut res = FileRead {
            inputs: Default::default(),
            spare_line: None,
            stdin,
            used_fields,
            backup_used_fields,
            named_columns_applied: false,
            last_read_state: None,
            end_filename: None,
            is_worker: false,
            named_columns: named_columns
                .map(|cs| cs.into_iter().map(|s| Str::from(s).unmoor()).collect()),
        };
        res.stdin.set_used_fields(&res.used_fields);
        res
    }

    pub(crate) fn update_named_columns<'a>(&mut self, fi: &StrMap<'a, Int>) {
        // Called once FI is built from a header line, which is not a data record.
        stats::input_header();
        let referenced_fi = self.backup_used_fields.has_fi();
        let have_columns = self.named_columns.is_some();

        // if we referenced FI, but we weren't able to analyze the columns accessed through FI,
        // then keep the blanket used-fields set; we can't say anything more about them.
        if referenced_fi && !have_columns {
            return;
        }
        // With several input files, the header of each file is read with the used-field set in
        // effect, and may name the columns in a different order: keep parsing all columns.
        if referenced_fi && MULTI_FILE_HEADERS.load(Ordering::Relaxed) {
            return;
        }
        // The header of a later input file: the used-field set is already in place.
        if self.named_columns_applied {
            return;
        }
        self.named_columns_applied = true;

        // Switch back to the original used-field set.
        mem::swap(&mut self.used_fields, &mut self.backup_used_fields);

        // We didn't use FI to reference columns, perhaps just using -H to trim the header.
        //
        // NB: We could optimize for this case, but given that we only ever read a single line of
        // input that's probably more trouble than it's worth.
        if !referenced_fi {
            return;
        }

        // We failed the initial check, and referenced_fi is true, so we must have columns.
        let cols = self.named_columns.as_ref().unwrap();

        // Merge in the named column indexes into our used-field list. Names missing from the
        // header are skipped rather than looked up: `get` would insert them into FI, and
        // `$FI["typo"]` would then read the whole record instead of "".
        for c in cols.iter() {
            let c_borrow: &Str<'a> = c.upcast_ref();
            if fi.contains(c_borrow) {
                self.used_fields.set(fi.get(c_borrow) as usize)
            }
        }
        self.stdin.set_used_fields(&self.used_fields)
    }

    /// Adds the columns named after the header (see `LineReader::new_columns`) to `fi`.
    pub(crate) fn sync_named_columns<'a>(&mut self, fi: &StrMap<'a, Int>) {
        self.stdin
            .new_columns(&mut |name, col| fi.insert(name.upcast(), col));
    }

    pub(crate) fn stdin_filename(&self) -> Str<'static> {
        match &self.end_filename {
            Some(name) => name.clone(),
            None => self.stdin.filename(),
        }
    }

    /// Called when a read of the main input reached its end, with the current FILENAME: whether
    /// the file changed, because the last input file is empty (see `input_end_file`). The reader
    /// cannot tell: it may already have taken the name of the empty file without reading a record.
    fn input_ended(&mut self, filename: &Str) -> bool {
        if self.is_worker || self.end_filename.is_some() {
            return false;
        }
        self.end_filename = input_end_file(filename);
        self.end_filename.is_some()
    }

    pub(crate) fn stdin_file_version(&self) -> u32 {
        self.stdin.file_version()
    }

    pub(crate) fn read_err_stdin(&mut self) -> Int {
        self.stdin.read_state()
    }

    // A getline lowers to a read followed by its read-error check on the same file or command,
    // so the check takes the state that the read left (see `RegexCache::get_line`), and only
    // looks the reader up if the read failed before reaching it.
    pub(crate) fn read_err(&mut self, path: &Str) -> Result<Int> {
        if let Some((true, state)) = self.last_read_state.take() {
            return Ok(state);
        }
        self.with_file(path, |reader| Ok(reader.read_state()))
    }
    pub(crate) fn read_err_cmd(&mut self, cmd: &Str) -> Result<Int> {
        if let Some((false, state)) = self.last_read_state.take() {
            return Ok(state);
        }
        self.with_cmd(cmd, |reader| Ok(reader.read_state()))
    }

    pub(crate) fn next_file(&mut self) -> Result<()> {
        let _ = self.stdin.next_file()?;
        Ok(())
    }

    fn with_cmd<R>(
        &mut self,
        cmd: &Str,
        f: impl FnMut(&mut RegexSplitter<CommandReader>) -> Result<R>,
    ) -> Result<R> {
        let check_utf8 = self.stdin.check_utf8();
        self.inputs.commands.get_fallible(
            cmd,
            |s| match command::command_for_read(s.as_bytes()) {
                Ok(r) => Ok(RegexSplitter::new(
                    r,
                    CHUNK_SIZE,
                    cmd.clone().unmoor(),
                    check_utf8,
                )),
                Err(e) => err!("failed to create command for reading: {}", e),
            },
            f,
        )
    }

    fn with_file<R>(
        &mut self,
        path: &Str,
        f: impl FnMut(&mut GetlineFile) -> Result<R>,
    ) -> Result<R> {
        let check_utf8 = self.stdin.check_utf8();
        let ifmt = self.stdin.getline_format();
        self.inputs.files.get_fallible(
            path,
            |s| {
                let file = InputFile::open(s);
                Ok(match ifmt {
                    // A file that failed to open stays a plain reader: its read error is -1.
                    Some(ifmt) if !matches!(file, InputFile::Failed(..)) => GetlineFile::Csv(
                        Box::new(CSVReader::new(
                            std::iter::once((file, s.to_string())),
                            ifmt,
                            CHUNK_SIZE,
                            check_utf8,
                            ExecutionStrategy::Serial,
                            CancelSignal::default(),
                        )),
                        None,
                    ),
                    _ => GetlineFile::Lines(RegexSplitter::new(
                        file,
                        CHUNK_SIZE,
                        path.clone().unmoor(),
                        check_utf8,
                    )),
                })
            },
            f,
        )
    }
}

/// The reader of a `getline < file`: records are lines (or separated by RS), or CSV/TSV records
/// when the main input is read as CSV/TSV (see `LineReader::getline_format`).
pub(crate) enum GetlineFile {
    Lines(RegexSplitter<InputFile>),
    // The read state once a read failed: as for plain lines, getline then returns -1 rather than
    // failing the program.
    Csv(
        Box<CSVReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>>,
        Option<Int>,
    ),
}

impl GetlineFile {
    fn read_record(&mut self, rs: &Str, rc: &mut RegexCache) -> Result<Str<'static>> {
        match self {
            GetlineFile::Lines(r) => r.read_record(rs, rc),
            GetlineFile::Csv(_, Some(_)) => Ok(Str::default()),
            GetlineFile::Csv(r, failed) => match r.read_record(rs, rc) {
                Ok((_, line)) => Ok(line),
                Err(e) if e.is_fatal() => Err(e),
                Err(_) => {
                    *failed = Some(ReaderState::Error as Int);
                    Ok(Str::default())
                }
            },
        }
    }
    fn read_state(&self) -> Int {
        match self {
            GetlineFile::Lines(r) => r.read_state(),
            GetlineFile::Csv(_, Some(state)) => *state,
            GetlineFile::Csv(r, None) => r.read_state(),
        }
    }
}

/// A file read by `getline < file`. In awk, failing to open the file is not fatal: getline
/// returns -1. We model that as a reader whose reads fail, which leaves the reader in its error
/// state just like any other read error (e.g. reading a directory).
pub(crate) enum InputFile {
    // A local file, an `s3://` object or an HTTP(S) URL, transparently decompressed.
    Open(Box<dyn io::Read + Send>),
    Stdin(io::Stdin),
    // The error from opening the file: its OS error code if it has one, else its kind.
    Failed(io::ErrorKind, Option<i32>),
}

impl InputFile {
    fn open(path: &str) -> InputFile {
        // As in gawk, `getline < "-"` reads standard input.
        if path == "-" {
            return InputFile::Stdin(io::stdin());
        }
        let opened = if s3::is_s3_url(path) {
            decompress::maybe_decompress(path, s3::S3Reader::new(path))
        } else if http::is_http_url(path) {
            http::open(path).and_then(|resp| decompress::maybe_decompress(path, resp))
        } else {
            File::open(path).and_then(|f| decompress::maybe_decompress(path, f))
        };
        match opened {
            Ok(r) => InputFile::Open(encoding::wrap_input(r)),
            Err(e) => {
                set_errno_io(&e);
                InputFile::Failed(e.kind(), e.raw_os_error())
            }
        }
    }
}

impl io::Read for InputFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let res = match self {
            InputFile::Open(r) => r.read(buf),
            InputFile::Stdin(r) => r.read(buf),
            InputFile::Failed(_, Some(code)) => Err(io::Error::from_raw_os_error(*code)),
            InputFile::Failed(kind, None) => Err((*kind).into()),
        };
        if let Err(e) = &res
            && e.kind() != io::ErrorKind::Interrupted {
                set_errno_io(e);
            }
        res
    }
}

/// Estimated memory of a cached value, from the length of its key.
#[derive(Clone, Copy)]
pub(crate) struct CostModel {
    pub(crate) base: usize,
    pub(crate) per_byte: usize,
}

impl CostModel {
    pub(crate) fn cost(&self, key_len: usize) -> usize {
        self.base + self.per_byte * key_len
    }
}

/// A cache keyed by strings with a memory budget, for caches whose keys can come from input data
/// and that `Registry` cannot serve (`Send` values behind a global lock, or keys built from
/// several arguments). Once inserting an entry would take the estimated memory of the entries
/// past the budget, the least recently used half is evicted (see `evict_lru`). A cache
/// counted against `regex_memory` evicts in its eviction rounds instead (see `evict_round`).
pub(crate) struct StrLru<V> {
    // Each value is paired with the `clock` value of its last use and its memory.
    cached: HashMap<String, (V, u64, usize)>,
    // The memory budget, or `None` for a cache counted against `regex_memory`.
    budget: Option<usize>,
    cost: CostModel,
    // The memory of the entries.
    used: usize,
    clock: u64,
}

impl<V> StrLru<V> {
    pub(crate) fn new(budget: usize, cost: CostModel) -> Self {
        StrLru {
            cached: HashMap::default(),
            budget: Some(budget),
            cost,
            used: 0,
            clock: 0,
        }
    }
    /// A cache counted against `regex_memory`, whose entries are measured when built (see
    /// `insert_measured`), or estimated with `cost` when the allocator does not tell.
    pub(crate) fn with_regex_memory(cost: CostModel) -> Self {
        StrLru {
            budget: None,
            ..StrLru::new(0, cost)
        }
    }
    /// The tick of a use of an entry: from the clock of the caches counted against
    /// `regex_memory`, which order their entries together, for such a cache.
    fn next_tick(&mut self) -> u64 {
        if self.budget.is_none() {
            return regex_memory::tick();
        }
        self.clock += 1;
        self.clock
    }
    pub(crate) fn get(&mut self, key: &str) -> Option<&V> {
        let clock = self.next_tick();
        let counted = self.budget.is_none();
        self.cached.get_mut(key).map(|(v, tick, cost)| {
            if counted {
                regex_memory::touch(*tick, clock, *cost);
            }
            *tick = clock;
            &*v
        })
    }
    pub(crate) fn insert(&mut self, key: String, v: V) -> &V {
        self.insert_measured(key, v, None)
    }
    /// Inserts `v`, which took `measured` bytes to build (if known; see
    /// `regex_memory::measure`).
    pub(crate) fn insert_measured(&mut self, key: String, v: V, measured: Option<usize>) -> &V {
        let cost = measured.unwrap_or_else(|| self.cost.cost(key.len()));
        if let Some((_, tick, old)) = self.cached.remove(&key) {
            self.used -= old;
            if self.budget.is_none() {
                regex_memory::release_entry(tick, old);
            }
        }
        match self.budget {
            Some(budget) if self.used + cost > budget => self.evict_lru(),
            Some(_) => {}
            None => {
                if regex_memory::make_room(cost) {
                    self.evict_round();
                }
            }
        }
        let tick = self.next_tick();
        if self.budget.is_none() {
            regex_memory::charge_entry(tick, cost);
        }
        self.used += cost;
        &self.cached.entry(key).insert((v, tick, cost)).into_mut().0
    }
    /// The value for `key`, created by `new` when it is not cached.
    pub(crate) fn get_or_try_insert<E>(
        &mut self,
        key: &str,
        new: impl FnOnce() -> std::result::Result<V, E>,
    ) -> std::result::Result<&V, E> {
        if self.cached.contains_key(key) {
            return Ok(self.get(key).unwrap());
        }
        let v = new()?;
        Ok(self.insert(key.to_owned(), v))
    }
    /// Evicts the least recently used half of the entries.
    fn evict_lru(&mut self) {
        let mut ticks: Vec<u64> = self.cached.values().map(|(_, tick, _)| *tick).collect();
        if ticks.is_empty() {
            return;
        }
        let mid = ticks.len() / 2;
        let (_, &mut threshold, _) = ticks.select_nth_unstable(mid);
        self.evict_before(threshold + 1);
    }
    /// For a cache counted against `regex_memory`, takes part in its current eviction round:
    /// evicts the entries last used before `regex_memory::cutoff`.
    pub(crate) fn evict_round(&mut self) {
        self.evict_before(regex_memory::cutoff());
    }
    fn evict_before(&mut self, cutoff: u64) {
        let counted = self.budget.is_none();
        let mut used = self.used;
        self.cached.retain(|_, (_, tick, cost)| {
            let keep = *tick >= cutoff;
            if !keep {
                used -= *cost;
                if counted {
                    regex_memory::release_entry(*tick, *cost);
                }
            }
            keep
        });
        self.used = used;
    }
}

/// A borrowed key for looking up a `Registry`: it hashes and compares like the `Str` with the
/// same bytes, so a lookup needs neither a clone of the key nor an `unmoor` (which copies a
/// literal).
struct BytesKey<'a>(&'a [u8]);

impl Hash for BytesKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // As in `Hash for Str`.
        self.0.hash(state)
    }
}

impl hashbrown::Equivalent<Str<'static>> for BytesKey<'_> {
    fn equivalent(&self, key: &Str<'static>) -> bool {
        key.with_bytes(|bs| bs == self.0)
    }
}

pub(crate) struct Registry<T> {
    // TODO(ezr): we could potentially increase speed here if we did pointer equality (and
    // length) for lookups.
    // We could be fine having duplicates for Regex. We could also also intern strings
    // as we go by swapping out one Rc for another as we encounter them. That would keep the
    // fast path fast, but we would have to make sure we weren't keeping any Refs alive.
    // Each value is paired with the `clock` value of its last use and its memory as counted
    // against `regex_memory` (0 when `limit` is not set).
    cached: HashMap<Str<'static>, (T, u64, usize)>,
    // When set, the entries count against the budget of `regex_memory`, their ticks come from
    // its clock, and the entries last used before the cutoff of each eviction round are evicted
    // (see `sync_budget`).
    limit: Option<EntryCost>,
    // The memory of the entries, when `limit` is set.
    used: usize,
    // The eviction round of `regex_memory` the registry last took part in.
    round: u64,
    // The clock of a registry not counted against `regex_memory`.
    clock: u64,
    // When set, the hashes of the keys evicted recently (see `was_evicted`).
    ghosts: Option<Ghosts>,
}
impl<T> Default for Registry<T> {
    fn default() -> Self {
        Registry {
            cached: Default::default(),
            limit: None,
            used: 0,
            round: 0,
            clock: 0,
            ghosts: None,
        }
    }
}

/// The hashes of the keys a registry evicted recently, in two generations: once the current one
/// holds `GHOSTS_PER_GENERATION` hashes, it becomes the previous one, whose hashes are forgotten.
/// A key that is used again soon after it was evicted shows that the entries in use do not fit in
/// the budget (cycling through a table of patterns, `for (i in rules) if ($0 ~ rules[i])`): the
/// least recently used one is then always the next one needed, and rebuilding the entries is
/// what the time goes to (see `RegexCache::with_light_matcher`). Hashes take 8 bytes rather than the
/// entry's ~20KB, so the ghosts remember many more keys than the registry holds.
#[derive(Default)]
struct Ghosts {
    current: hashbrown::HashSet<u64, foldhash::fast::FixedState>,
    previous: hashbrown::HashSet<u64, foldhash::fast::FixedState>,
}

const GHOSTS_PER_GENERATION: usize = 1 << 14;

impl Ghosts {
    fn add(&mut self, hash: u64) {
        if self.current.len() >= GHOSTS_PER_GENERATION {
            self.previous = mem::take(&mut self.current);
        }
        self.current.insert(hash);
    }
    fn contains(&self, hash: u64) -> bool {
        self.current.contains(&hash) || self.previous.contains(&hash)
    }
}

impl<T> Drop for Registry<T> {
    fn drop(&mut self) {
        if self.limit.is_some() {
            for (_, tick, cost) in self.cached.values() {
                regex_memory::release_entry(*tick, *cost);
            }
        }
    }
}

/// How a registry counted against `regex_memory` accounts for the memory of an entry.
#[derive(Clone, Copy)]
pub(crate) struct EntryCost {
    /// The percentage of the memory measured while building an entry (see `Registry::get`) to
    /// count: a compiled regex allocates its search caches when first used.
    measured_percent: usize,
    /// The estimate, from the length of the key, when the allocator does not tell.
    estimate: CostModel,
}

impl<T> Registry<T> {
    fn with_memory_limit(cost: EntryCost) -> Self {
        Registry {
            cached: Default::default(),
            limit: Some(cost),
            used: 0,
            round: regex_memory::round(),
            clock: 0,
            ghosts: None,
        }
    }
    /// `with_memory_limit` for a registry that remembers the keys it evicts (see `was_evicted`).
    fn with_memory_limit_and_ghosts(cost: EntryCost) -> Self {
        let mut r = Registry::with_memory_limit(cost);
        r.ghosts = Some(Ghosts::default());
        r
    }
    fn key_hash(&self, bs: &[u8]) -> u64 {
        self.cached.hasher().hash_one(BytesKey(bs))
    }
    /// Whether `s` was evicted recently (see `Ghosts`); always false for a registry without
    /// ghosts.
    fn was_evicted(&self, s: &Str) -> bool {
        self.ghosts.is_some() && s.with_bytes(|bs| self.was_evicted_hash(self.key_hash(bs)))
    }
    /// `was_evicted` for the key with hash `hash` (see `key_hash`).
    fn was_evicted_hash(&self, hash: u64) -> bool {
        self.ghosts.as_ref().is_some_and(|g| g.contains(hash))
    }
    /// The memory to count for an entry for a key of `key_len` bytes, of which building took
    /// `measured` bytes (if known), not counting `measured_percent`. A measured entry also counts
    /// its key and its slot in the table (twice, as the table can be half empty).
    fn cost(&self, key_len: usize, measured: Option<usize>) -> usize {
        let slot = 2 * mem::size_of::<(Str<'static>, (T, u64, usize))>() + key_len;
        self.limit.map_or(0, |limit| {
            measured.map_or_else(|| limit.estimate.cost(key_len), |m| m + slot)
        })
    }
    fn remove(&mut self, s: &Str) -> bool {
        self.take(s).is_some()
    }
    fn take(&mut self, s: &Str) -> Option<T> {
        let (t, tick, cost) = s.with_bytes(|bs| self.cached.remove(&BytesKey(bs)))?;
        self.used -= cost;
        if self.limit.is_some() {
            regex_memory::release_entry(tick, cost);
        }
        Some(t)
    }
    /// Evicts the entries last used before `cutoff`, for an eviction round of `regex_memory`
    /// (see `regex_memory::make_room`). The rounds evict the least recently used half of the
    /// memory of all the caches counted against it, as ordered by its clock: a registry that
    /// adds entries all the time pushes out its own old ones rather than the entries in use in
    /// the others. Evicting in batches keeps cache hits down to a counter update while making
    /// eviction amortized O(1) per insertion.
    fn evict_before(&mut self, cutoff: u64) {
        let mut used = self.used;
        let ghosts = &mut self.ghosts;
        let hasher = self.cached.hasher().clone();
        self.cached.retain(|k, (_, tick, cost)| {
            let keep = *tick >= cutoff;
            if !keep {
                used -= *cost;
                regex_memory::release_entry(*tick, *cost);
                if let Some(ghosts) = ghosts {
                    ghosts.add(k.with_bytes(|bs| hasher.hash_one(BytesKey(bs))));
                }
            }
            keep
        });
        self.used = used;
    }
    /// Takes part in the eviction rounds of `regex_memory` that started since the last call.
    fn sync_budget(&mut self, round: u64) {
        if self.limit.is_some() && self.round != round {
            self.round = round;
            self.evict_before(regex_memory::cutoff());
        }
    }
    /// The tick of a use of an entry: from the clock of `regex_memory`, which orders the entries
    /// of all the caches counted against it, for such a registry.
    #[inline]
    fn next_tick(&mut self) -> u64 {
        if self.limit.is_some() {
            return regex_memory::tick();
        }
        self.clock += 1;
        self.clock
    }
    /// The entry for `s`, if any, marked as just used.
    fn lookup(&mut self, s: &Str) -> Option<&mut T> {
        let clock = self.next_tick();
        let (val, tick, cost) = s.with_bytes(|bs| self.cached.get_mut(&BytesKey(bs)))?;
        regex_memory::touch(*tick, clock, *cost);
        *tick = clock;
        Some(val)
    }
    /// Adds an entry for `s`, which must not have one yet, that took `measured` bytes to build
    /// (if known; see `regex_memory::measure`).
    fn insert(&mut self, s: &Str, val: T, measured: Option<usize>) -> &mut T {
        let cost = self.cost(s.len(), measured);
        if self.limit.is_some() && regex_memory::make_room(cost) {
            self.sync_budget(regex_memory::round());
        }
        // A tick after the cutoff of the round: the entry stays.
        let tick = self.next_tick();
        if self.limit.is_some() {
            regex_memory::charge_entry(tick, cost);
        }
        self.used += cost;
        &mut self
            .cached
            .entry(s.clone().unmoor())
            .insert((val, tick, cost))
            .into_mut()
            .0
    }
    fn get<R>(
        &mut self,
        s: &Str,
        new: impl FnMut(&str) -> Result<T>,
        getter: impl FnOnce(&mut T) -> R,
    ) -> Result<R> {
        self.get_fallible(s, new, |t| Ok(getter(t)))
    }
    fn get_fallible<R>(
        &mut self,
        s: &Str,
        new: impl FnMut(&str) -> Result<T>,
        getter: impl FnOnce(&mut T) -> Result<R>,
    ) -> Result<R> {
        self.get_measured(s, new, |t, _| getter(t))
    }
    /// `get_fallible`, also passing `getter` the memory it took to build a new entry (if
    /// measured, as counted against `regex_memory`), or `None` on a hit.
    fn get_measured<R>(
        &mut self,
        s: &Str,
        mut new: impl FnMut(&str) -> Result<T>,
        getter: impl FnOnce(&mut T, Option<usize>) -> Result<R>,
    ) -> Result<R> {
        let clock = self.next_tick();
        // Look up with the borrowed bytes: only a miss pays for an owned key.
        let hit = s.with_bytes(|bs| self.cached.get_mut(&BytesKey(bs)));
        if let Some((val, tick, cost)) = hit {
            regex_memory::touch(*tick, clock, *cost);
            *tick = clock;
            return getter(val, None);
        }
        let percent = self.limit.map(|limit| limit.measured_percent);
        let (val, res, measured) = s.with_bytes(|raw_str| {
            let s = match str::from_utf8(raw_str) {
                Ok(s) => s,
                Err(e) => return err!("invalid UTF-8 for file or regex: {}", e),
            };
            let (val, measured) = match percent {
                Some(percent) => {
                    let (val, measured) = regex_memory::measure(|| new(s));
                    (val, measured.map(|m| m * percent / 100))
                }
                None => (new(s), None),
            };
            let mut val = val?;
            let res = getter(&mut val, measured);
            Ok((val, res, measured))
        })?;
        self.insert(s, val, measured);
        res
    }
}

pub(crate) struct _Carrier;

pub(crate) trait Convert<S, T> {
    fn convert(s: S) -> T;
}

impl Convert<Float, Int> for _Carrier {
    fn convert(f: Float) -> Int {
        f as Int
    }
}
impl Convert<Int, Float> for _Carrier {
    fn convert(i: Int) -> Float {
        i as Float
    }
}

// See str_impl.rs for how these first two are implemented.
impl<'a> Convert<Int, Str<'a>> for _Carrier {
    fn convert(i: Int) -> Str<'a> {
        i.into()
    }
}
impl<'a> Convert<Float, Str<'a>> for _Carrier {
    fn convert(f: Float) -> Str<'a> {
        f.into()
    }
}
impl<'a> Convert<Str<'a>, Float> for _Carrier {
    fn convert(s: Str<'a>) -> Float {
        s.with_bytes(str_to_num)
    }
}
impl<'a> Convert<Str<'a>, Int> for _Carrier {
    fn convert(s: Str<'a>) -> Int {
        s.with_bytes(str_to_int)
    }
}
impl<'b, 'a> Convert<&'b Str<'a>, Float> for _Carrier {
    fn convert(s: &'b Str<'a>) -> Float {
        s.with_bytes(str_to_num)
    }
}
impl<'b, 'a> Convert<&'b Str<'a>, Int> for _Carrier {
    fn convert(s: &'b Str<'a>) -> Int {
        s.with_bytes(str_to_int)
    }
}

/// Report the failure of a stdlib function (network, database, crypto, ...) on stderr, e.g.
/// `zawk: warning: jwt: unsupported algorithm "NOPE"`, and set `ERRNO` to `func: msg`. The
/// function then returns an empty value instead of aborting the program, so a script tells a
/// failure from an empty result with `ERRNO = ""; r = f(...); if (ERRNO != "") ...`.
pub(crate) fn stdlib_warning(func: &str, msg: impl std::fmt::Display) {
    let msg = format!("{}: {}", func, msg);
    // Inside `try E else F` the script handles the failure: only ERRNO is set.
    if !in_try() {
        warn_once(&msg);
    }
    set_errno(msg);
}

/// Like [`stdlib_warning`], for a notice about a call that still succeeded (`ERRNO` is unchanged).
pub(crate) fn stdlib_notice(func: &str, msg: impl std::fmt::Display) {
    if in_try() {
        return;
    }
    warn_once(&format!("{}: {}", func, msg));
}

/// Most distinct warnings [`warn_once`] remembers: messages often carry a URL, a path or a SQL
/// statement, so a function failing on every record must not grow the set without bound.
const MAX_DISTINCT_WARNINGS: usize = 1024;

#[derive(Default)]
struct Warnings {
    seen: std::collections::HashSet<String>,
    /// Warnings not printed: repeats of a printed message, and new messages past the limit.
    suppressed: u64,
}

impl Warnings {
    /// Whether `msg` is to be printed: the first time it is seen, while fewer than
    /// [`MAX_DISTINCT_WARNINGS`] messages were; otherwise it is counted as suppressed.
    fn note(&mut self, msg: &str) -> bool {
        if self.seen.contains(msg) || self.seen.len() >= MAX_DISTINCT_WARNINGS {
            self.suppressed += 1;
            false
        } else {
            self.seen.insert(msg.to_string())
        }
    }
}

static WARNINGS: LazyLock<std::sync::Mutex<Warnings>> = LazyLock::new(Default::default);

/// Print `zawk: warning: {msg}` the first time `msg` is seen, so that a function failing on every
/// record does not flood stderr; later repeats are counted and summed up at exit by
/// [`report_suppressed_warnings`].
fn warn_once(msg: &str) {
    let first = WARNINGS.lock().map_or(true, |mut w| w.note(msg));
    if first {
        eprintln_ignore!("zawk: warning: {}", msg);
    }
}

/// Failed calls of `sqlite_execute`, `mysql_execute` and `pg_execute` outside of `try`, by
/// function, summed up at exit by [`report_failed_db_writes`].
static FAILED_DB_WRITES: LazyLock<std::sync::Mutex<std::collections::BTreeMap<&'static str, u64>>> =
    LazyLock::new(Default::default);

/// Report the failure of a database write as [`stdlib_warning`] does, and count it: a failure
/// repeated on many records (`database is locked`, a constraint) is shown once, so the count of
/// the writes that were lost is given at exit.
pub(crate) fn db_write_failed(func: &'static str, msg: impl std::fmt::Display) {
    if !in_try()
        && let Ok(mut failed) = FAILED_DB_WRITES.lock()
    {
        *failed.entry(func).or_default() += 1;
    }
    stdlib_warning(func, msg);
}

/// Report, once, how many database writes failed, when more than one did (a single failure was
/// already shown by its warning).
pub(crate) fn report_failed_db_writes() {
    let failed = FAILED_DB_WRITES.lock().map(|mut f| mem::take(&mut *f)).unwrap_or_default();
    let total: u64 = failed.values().sum();
    if total > 1 {
        let calls: Vec<String> = failed.iter().map(|(f, n)| format!("{} {}", f, n)).collect();
        eprintln_ignore!(
            "zawk: warning: {} database writes failed and were not applied ({}); test ERRNO after a call to handle each failure",
            total,
            calls.join(", ")
        );
    }
}

/// Warn that `func` left a transaction open on `url` (a path or a URL, shown without its
/// password): it is rolled back when the program exits.
pub(crate) fn warn_open_transaction(func: &str, url: &str) {
    stdlib_warning(
        func,
        format!(
            "{}: a transaction was never committed (BEGIN without COMMIT): its changes are rolled back",
            crate::runtime::network::redact_url(url)
        ),
    );
}

/// Report, once, how many stdlib warnings [`warn_once`] did not print.
pub(crate) fn report_suppressed_warnings() {
    let suppressed = WARNINGS
        .lock()
        .map_or(0, |mut w| mem::take(&mut w.suppressed));
    if suppressed > 0 {
        eprintln_ignore!(
            "zawk: warning: {} more stdlib warning{} not shown (each message is shown once); test ERRNO after a call to detect each failure",
            suppressed,
            if suppressed == 1 { "" } else { "s" }
        );
    }
}

/// The value of awk's `close`: the exit status of an output or input command (0 for a file), and
/// -1 if nothing named that way was open.
pub(crate) fn close_result(output: Option<Int>, input: Option<Int>) -> Int {
    output.or(input).unwrap_or_else(|| {
        set_errno("close of redirection that was never opened".into());
        -1
    })
}

thread_local! {
    // gawk's ERRNO: the message of the last failed `getline`, `close` or stdlib function (see
    // `stdlib_warning`). It is not cleared when a later call succeeds. Each worker of a parallel
    // program has its own.
    static ERRNO: RefCell<String> = const { RefCell::new(String::new()) };
    // How many failures (non-empty ERRNO assignments) happened so far, see `try_end`.
    static FAILURES: Cell<u64> = const { Cell::new(0) };
    // One frame per `try E else F` evaluating its `E`: the ERRNO before the `try` and the value of
    // FAILURES then.
    static TRY_STACK: RefCell<Vec<(String, u64)>> = const { RefCell::new(Vec::new()) };
}

/// Whether a `try E else F` is evaluating its `E`: stdlib failures are not reported on stderr.
fn in_try() -> bool {
    TRY_STACK.with(|t| !t.borrow().is_empty())
}

/// Enter the `E` of `try E else F`: save ERRNO (without copying it) and clear it.
fn try_begin() {
    let old = ERRNO.with(|e| mem::take(&mut *e.borrow_mut()));
    TRY_STACK.with(|t| t.borrow_mut().push((old, FAILURES.with(Cell::get))));
}

/// Leave the `E` of `try E else F`, returning 1 if it succeeded: no failure happened since
/// [`try_begin`], other than ones an inner `try` handled. ERRNO is then restored; otherwise it
/// keeps the message of the failure for `F`, and the failure counts as handled.
fn try_end() -> Int {
    let frame = TRY_STACK.with(|t| t.borrow_mut().pop());
    debug_assert!(frame.is_some(), "try_end without try_begin");
    let Some((old, failures)) = frame else {
        return 1;
    };
    if FAILURES.with(Cell::get) == failures {
        ERRNO.with(|e| *e.borrow_mut() = old);
        1
    } else {
        FAILURES.with(|f| f.set(failures));
        0
    }
}

/// The `try_scope` builtin: [`try_begin`] (returning 0) if `op` is 1, [`try_end`] if it is 0.
/// With -1 (`exit`, maybe inside the `E` of a `try` that then never ends), leave every `try`, so
/// that warnings are reported again (in `END`).
pub(crate) fn try_scope(op: Int) -> Int {
    match op {
        1 => {
            try_begin();
            0
        }
        0 => try_end(),
        _ => {
            TRY_STACK.with(|t| t.borrow_mut().clear());
            0
        }
    }
}

pub(crate) fn errno() -> String {
    ERRNO.with(|e| e.borrow().clone())
}

pub(crate) fn set_errno(msg: String) {
    if !msg.is_empty() {
        FAILURES.with(|f| f.set(f.get() + 1));
    }
    ERRNO.with(|e| *e.borrow_mut() = msg);
}

/// Set ERRNO from an I/O error, as the C library's `strerror` describes it (without Rust's
/// " (os error N)" suffix), e.g. "No such file or directory".
pub(crate) fn set_errno_io(e: &io::Error) {
    let mut msg = e.to_string();
    if let Some(code) = e.raw_os_error()
        && let Some(stripped) = msg.strip_suffix(&format!(" (os error {})", code)) {
            msg = stripped.to_string();
        }
    set_errno(msg);
}

/// Largest result a stdlib function may build: a string of this many bytes (`repeat`) or chars
/// (`pad`, `pad_start`, `pad_end`), or an array of this many elements (`seq`). It matches the
/// printf limit on field widths, so that a typo such as `repeat("ab", 1e12)` is a fatal error
/// instead of an attempt to allocate terabytes (which gets the process killed).
pub(crate) const MAX_RESULT_LEN: usize = 64 << 20;

/// Fail unless `len`, the size of the result `func` is about to build, is within
/// [`MAX_RESULT_LEN`].
/// An integral `len` is shown as an integer (`9223372036854775808`, not `9223372036854776000`).
pub(crate) fn check_result_len(func: &str, what: &str, len: Float) -> Result<()> {
    if len > MAX_RESULT_LEN as Float {
        let shown = if len.is_finite() && len.fract() == 0.0 {
            format!("{:.0}", len)
        } else {
            len.to_string()
        };
        return err!(
            "{}: {} {} is too large (maximum {})",
            func,
            what,
            shown,
            MAX_RESULT_LEN
        );
    }
    Ok(())
}

/// [`check_result_len`] for an integer `len`, shown exactly.
pub(crate) fn check_result_len_int(func: &str, what: &str, len: Int) -> Result<()> {
    if len > MAX_RESULT_LEN as Int {
        return err!(
            "{}: {} {} is too large (maximum {})",
            func,
            what,
            len,
            MAX_RESULT_LEN
        );
    }
    Ok(())
}

/// Fail unless a record may hold `count` fields: `NF = count` or `$count = ...` would otherwise
/// resize the field list without bound, so a data-driven `NF = $1` with `1e20` panicked on
/// capacity overflow and `NF = 1e12` got the process OOM-killed. Uses the same limit as
/// [`check_result_len`].
pub(crate) fn check_field_count(what: &str, count: Int) -> Result<()> {
    if count > MAX_RESULT_LEN as Int {
        return err!(
            "{}{} is too large (maximum {} fields)",
            what,
            count,
            MAX_RESULT_LEN
        );
    }
    Ok(())
}

/// Error reported when integer addition or subtraction leaves the 64-bit range.
pub(crate) const INT_OVERFLOW_MSG: &str =
    "integer overflow: result exceeds the 64-bit integer range";

/// Error reported when a bitwise function is given a negative value.
pub(crate) const NEGATIVE_BITWISE_MSG: &str = "negative value is not allowed in a bitwise function";

pub(crate) trait Inc {
    fn inc_int(&mut self, by: Int);
    fn inc_float(&mut self, by: Float);
}

impl Inc for Int {
    fn inc_int(&mut self, by: Int) {
        *self += by;
    }
    fn inc_float(&mut self, by: Float) {
        *self += by as Int;
    }
}

impl Inc for Float {
    fn inc_int(&mut self, by: Int) {
        *self += by as Float;
    }
    fn inc_float(&mut self, by: Float) {
        *self += by;
    }
}

impl<'a> Inc for Str<'a> {
    fn inc_int(&mut self, by: Int) {
        *self = convert::<_, Self>(convert::<_, Int>(self as &_) + by);
    }
    fn inc_float(&mut self, by: Float) {
        *self = convert::<_, Self>(convert::<_, Float>(self as &_) + by);
    }
}

pub(crate) fn convert<S, T>(s: S) -> T
where
    _Carrier: Convert<S, T>,
{
    _Carrier::convert(s)
}

// AWK arrays are inherently shared and mutable, so we have to do this, even if it is a code smell.
// NB These are repr(transparent) because we pass them around as void* when compiling with LLVM.
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct SharedMap<K, V>(pub(crate) Rc<RefCell<HashMap<K, V>>>);

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> SharedMap<K, V> {
        SharedMap(Rc::new(RefCell::new(Default::default())))
    }
}

impl<K, V> Clone for SharedMap<K, V> {
    fn clone(&self) -> Self {
        SharedMap(self.0.clone())
    }
}

impl<K: Hash + Eq, V> SharedMap<K, V> {
    pub(crate) fn len(&self) -> usize {
        self.0.borrow().len()
    }
    pub(crate) fn insert(&self, k: K, v: V)
    where
        K: Detach,
        V: Detach,
    {
        self.borrow_mut().insert(k.detach(), v.detach());
    }
    pub(crate) fn delete(&self, k: &K) {
        self.borrow_mut().remove(k);
    }
    pub(crate) fn iter<F, R>(&self, f: F) -> R
    where
        F: FnOnce(hashbrown::hash_map::Iter<K, V>) -> R,
    {
        f(self.0.borrow().iter())
    }
    pub(crate) fn clear(&self) {
        self.borrow_mut().clear();
    }
}

impl<K: Hash + Eq + Clone + Detach, V: Inc + Default + Clone> SharedMap<K, V> {
    pub(crate) fn inc_int(&self, k: &K, by: Int) -> V {
        self.with_inserted(k, |kref| {
            kref.inc_int(by);
            kref.clone()
        })
    }

    pub(crate) fn inc_float(&self, k: &K, by: Float) -> V {
        self.with_inserted(k, |kref| {
            kref.inc_float(by);
            kref.clone()
        })
    }

    fn with_inserted<R>(&self, k: &K, f: impl FnOnce(&mut V) -> R) -> R {
        let mut slf = self.0.borrow_mut();
        if let Some(k) = slf.get_mut(k) {
            f(k)
        } else {
            f(slf.entry(k.clone().detach()).or_default())
        }
    }
}

// When sending SharedMaps across threads we have to clone them and clone their contents, as Rc is
// not thread-safe (and we don't want to pay the cost of Arc clones during normal execution).
pub(crate) struct Shuttle<T>(T);
impl<'a> From<Shuttle<HashMap<Int, UniqueStr<'a>>>> for IntMap<Str<'a>> {
    fn from(sh: Shuttle<HashMap<Int, UniqueStr<'a>>>) -> Self {
        SharedMap(Rc::new(RefCell::new(
            sh.0.into_iter().map(|(x, y)| (x, y.into_str())).collect(),
        )))
    }
}

impl<'a> From<Shuttle<HashMap<UniqueStr<'a>, Int>>> for StrMap<'a, Int> {
    fn from(sh: Shuttle<HashMap<UniqueStr<'a>, Int>>) -> Self {
        SharedMap(Rc::new(RefCell::new(
            sh.0.into_iter().map(|(x, y)| (x.into_str(), y)).collect(),
        )))
    }
}

impl<'a> From<Shuttle<HashMap<UniqueStr<'a>, UniqueStr<'a>>>> for StrMap<'a, Str<'a>> {
    fn from(sh: Shuttle<HashMap<UniqueStr<'a>, UniqueStr<'a>>>) -> Self {
        SharedMap(Rc::new(RefCell::new(
            sh.0.into_iter()
                .map(|(x, y)| (x.into_str(), y.into_str()))
                .collect(),
        )))
    }
}

impl<K, V> SharedMap<K, V> {
    fn borrow_mut(&self) -> impl std::ops::DerefMut<Target = HashMap<K, V>> + '_ {
        // Unlike the full std::collections APIs, we are careful not to hand out any references
        // internal to a SharedMap from a public function. That means that functions which mutate
        // the map are "Cell"-like, in that they swap out values or drop them in, but never hold
        // onto a mutable reference that could be aliased down the line.
        //
        // Still, we do the checked mutable borrow in debug builds to catch future violations of
        // this invariant.
        #[cfg(debug_assertions)]
        {
            self.0.borrow_mut()
        }
        #[cfg(not(debug_assertions))]
        {
            unsafe { &mut *self.0.as_ptr() }
        }
    }
}

impl<K: Hash + Eq, V: Clone> SharedMap<K, V> {
    pub(crate) fn contains(&self, k: &K) -> bool {
        #[cfg(debug_assertions)]
        {
            self.0.borrow().get(k).is_some()
        }
        #[cfg(not(debug_assertions))]
        {
            unsafe { &mut *self.0.as_ptr() }.get(k).is_some()
        }
    }
}

/// Values that an array stores as keys or elements. Strings sliced out of the input are copied
/// out of their chunk first (see [`Str::detached`]), so that an array holding a few fields does
/// not keep every input chunk they came from alive.
pub(crate) trait Detach {
    fn detach(self) -> Self;
}

impl Detach for Int {
    #[inline(always)]
    fn detach(self) -> Int {
        self
    }
}

impl Detach for Float {
    #[inline(always)]
    fn detach(self) -> Float {
        self
    }
}

impl<'a> Detach for Str<'a> {
    #[inline(always)]
    fn detach(self) -> Str<'a> {
        self.detached()
    }
}

/// The value of a missing array element.
pub(crate) trait Uninit {
    fn uninit() -> Self;
}

impl Uninit for Int {
    fn uninit() -> Int {
        0
    }
}

impl Uninit for Float {
    fn uninit() -> Float {
        0.0
    }
}

impl<'a> Uninit for Str<'a> {
    fn uninit() -> Str<'a> {
        Str::uninit()
    }
}

impl<K: Hash + Eq + Clone + Detach, V: Clone + Uninit> SharedMap<K, V> {
    pub(crate) fn get(&self, k: &K) -> V {
        self.borrow_mut()
            .raw_entry_mut()
            .from_key(k)
            .or_insert_with(|| (k.clone().detach(), V::uninit()))
            .1
            .clone()
    }
}

impl<'a> IntMap<Str<'a>> {
    pub(crate) fn shuttle(&self) -> Shuttle<HashMap<Int, UniqueStr<'a>>> {
        Shuttle(
            self.0
                .borrow()
                .iter()
                .map(|(x, y)| (*x, UniqueStr::from(y.clone())))
                .collect(),
        )
    }
}

impl<'a> StrMap<'a, Int> {
    pub(crate) fn shuttle(&self) -> Shuttle<HashMap<UniqueStr<'a>, Int>> {
        Shuttle(
            self.0
                .borrow()
                .iter()
                .map(|(x, y)| (UniqueStr::from(x.clone()), *y))
                .collect(),
        )
    }
}

impl<'a> StrMap<'a, Str<'a>> {
    pub(crate) fn shuttle(&self) -> Shuttle<HashMap<UniqueStr<'a>, UniqueStr<'a>>> {
        Shuttle(
            self.0
                .borrow()
                .iter()
                .map(|(x, y)| (UniqueStr::from(x.clone()), UniqueStr::from(y.clone())))
                .collect(),
        )
    }
}

impl<K: Hash + Eq + Clone, V> SharedMap<K, V> {
    pub(crate) fn to_vec(&self) -> Vec<K> {
        self.0.borrow().keys().cloned().collect()
    }
}

impl<K: Hash + Eq, V> From<HashMap<K, V>> for SharedMap<K, V> {
    fn from(m: HashMap<K, V>) -> SharedMap<K, V> {
        SharedMap(Rc::new(RefCell::new(m)))
    }
}

impl<K: Hash + Eq, V> FromIterator<(K, V)> for SharedMap<K, V> {
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = (K, V)>,
    {
        SharedMap(Rc::new(RefCell::new(
            iter.into_iter().collect::<HashMap<K, V>>(),
        )))
    }
}

pub(crate) type Int = i64;
pub(crate) type Float = f64;
pub(crate) type IntMap<V> = SharedMap<Int, V>;

impl<'a> IntMap<Str<'a>> {
    /// Undo [`Str::as_text`] on the values of a map built from `as_text` input.
    pub(crate) fn unescape_text(self) -> Self {
        for v in self.borrow_mut().values_mut() {
            *v = v.unescape_text();
        }
        self
    }
}

impl<'a, V> StrMap<'a, V> {
    /// Undo [`Str::as_text`] on the keys of a map built from `as_text` input, and on the values
    /// with `value`.
    pub(crate) fn unescape_keys(self, value: impl Fn(V) -> V) -> Self {
        let entries: Vec<_> = self.borrow_mut().drain().collect();
        let mut map = self.borrow_mut();
        for (k, v) in entries {
            map.insert(k.unescape_text(), value(v));
        }
        drop(map);
        self
    }
}

impl<'a> StrMap<'a, Str<'a>> {
    /// Undo [`Str::as_text`] on both the keys and the values of a map built from `as_text` input.
    pub(crate) fn unescape_text(self) -> Self {
        self.unescape_keys(|v| v.unescape_text())
    }
}
pub(crate) type StrMap<'a, V> = SharedMap<Str<'a>, V>;

pub(crate) struct Iter<S> {
    cur: Cell<usize>,
    items: Vec<S>,
}

impl<S> Default for Iter<S> {
    fn default() -> Iter<S> {
        None.into_iter().collect()
    }
}

impl<S> FromIterator<S> for Iter<S> {
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = S>,
    {
        Iter {
            cur: Cell::new(0),
            items: Vec::from_iter(iter),
        }
    }
}

impl<S> Iter<S> {
    pub(crate) fn has_next(&self) -> bool {
        self.cur.get() < self.items.len()
    }
    pub(crate) unsafe fn get_next(&self) -> &S {
        debug_assert!(self.has_next());
        let cur = self.cur.get();
        let res = self.items.get_unchecked(cur);
        self.cur.set(cur + 1);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_fields_with_and_without_cr() {
        fn fields(bs: &[u8]) -> Vec<&[u8]> {
            blank_fields(bs).map(|(s, e)| &bs[s..e]).collect()
        }
        assert_eq!(fields(b"  a\tbb \n ccc  "), vec![&b"a"[..], b"bb", b"ccc"]);
        assert_eq!(fields(b"a\r\nb\rc d"), vec![&b"a"[..], b"b", b"c", b"d"]);
        assert_eq!(fields(b"tail"), vec![&b"tail"[..]]);
        assert!(fields(b" \t\r\n ").is_empty());
        let long = format!(" {} b\t{}", "x".repeat(40), "y".repeat(16));
        let want = vec![
            "x".repeat(40).into_bytes(),
            b"b".to_vec(),
            "y".repeat(16).into_bytes(),
        ];
        assert_eq!(fields(long.as_bytes()), want);
        let long_cr = format!("{}\r{} z", "x".repeat(20), "y".repeat(20));
        assert_eq!(fields(long_cr.as_bytes()).len(), 3);
    }

    #[test]
    fn warnings_are_bounded() {
        let mut w = Warnings::default();
        assert!(w.note("a"));
        assert!(!w.note("a"));
        for i in 0..2 * MAX_DISTINCT_WARNINGS {
            w.note(&format!("failure {}", i));
        }
        assert_eq!(w.seen.len(), MAX_DISTINCT_WARNINGS);
        assert_eq!(w.suppressed, 1 + MAX_DISTINCT_WARNINGS as u64 + 1);
        assert!(!w.note("a"));
    }

    #[test]
    fn str_lru_is_bounded() {
        const COST: CostModel = CostModel {
            base: 100,
            per_byte: 1,
        };
        let budget = 100 * COST.cost(8);
        let mut lru = StrLru::new(budget, COST);
        lru.insert("hot".to_owned(), 0);
        for i in 0..10_000 {
            assert_eq!(lru.get("hot"), Some(&0));
            let key = format!("k{:07}", i);
            assert_eq!(lru.get_or_try_insert(&key, || Ok::<_, ()>(i)), Ok(&i));
            assert!(lru.used <= budget);
            assert!(lru.cached.len() <= 100);
        }
        // A frequently used key survives evictions; reinserting a key does not count it twice.
        assert_eq!(lru.get("hot"), Some(&0));
        let used = lru.used;
        lru.insert("hot".to_owned(), 1);
        assert_eq!((lru.used, lru.get("hot")), (used, Some(&1)));
        assert_eq!(lru.get_or_try_insert("bad", || Err("parse")), Err("parse"));
        assert_eq!(lru.get("bad"), None);
    }

    // Room for a few hundred short patterns.
    const TEST_BUDGET: usize = 2 << 20;

    /// A regex cache with `TEST_BUDGET` as the memory budget of this thread's regex caches.
    fn test_cache() -> RegexCache {
        regex_memory::set_budget(TEST_BUDGET);
        RegexCache::default()
    }

    #[test]
    fn regex_cache_is_bounded() {
        let mut rc = test_cache();
        for i in 0..(TEST_BUDGET / REGEX_COST.estimate.cost(4) * 3) {
            let pat = Str::from(format!("x{}", i));
            assert!(rc.with_regex(&pat, |re| re.is_match(b"x0")).is_ok());
            assert!(regex_memory::used() <= TEST_BUDGET);
        }
        // Entries still hit after the cache has been cleared.
        let pat = Str::from("x0".to_string());
        assert!(rc.with_regex(&pat, |re| re.is_match(b"x0")).unwrap());
    }

    #[test]
    fn regex_cache_counts_measured_memory() {
        // `[[:alpha:]]` compiles to `\p{Alphabetic}`, about 100KB: the budget holds a few dozen
        // such regexes, whatever the length of the pattern, rather than the ~70 short patterns
        // the estimate from its length would allow.
        let mut rc = test_cache();
        let hay = Str::from("中文 abc");
        for i in 0..200 {
            let pat = Str::from(format!("[[:alpha:]]+x{}", i));
            assert!(!rc.with_regex(&pat, |re| re.is_match(b"x")).unwrap());
            assert!(
                !rc.is_regex_match(&Str::from(format!("[[:alpha:]]+y{}", i)), &hay)
                    .unwrap()
            );
            assert!(regex_memory::used() <= TEST_BUDGET);
        }
        if regex_memory::measure(|| vec![0u8; 1024]).1.is_some() {
            assert!(
                rc.0.cached.len() < 40,
                "{} regexes cached",
                rc.0.cached.len()
            );
        }
        // The longest-match machinery, built on the first search, counts against the budget too.
        for i in 0..200 {
            let pat = Str::from(format!("[[:alpha:]]+(a|ab){}", i));
            rc.with_regex(&pat, |re| awk_regex::find_at(re, b"ab0", 0))
                .unwrap();
            assert!(regex_memory::used() <= TEST_BUDGET);
        }
    }

    #[test]
    fn workers_share_compiled_regexes() {
        // Needs the leftmost-longest machinery: `ab` rather than `a`.
        const PAT: &str = "(a|ab)c?[0-9]+";
        let shared = Arc::new(shared_regex::SharedRegexes::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                let pat = Str::from(PAT);
                let mut rc = RegexCache::default();
                rc.join_shared(shared.clone());
                assert!(rc.with_regex(&pat, |re| re.is_match(b"ab1")).unwrap());
                rc.leave_shared();
            });
        });
        let (first, _) = shared.get(false, PAT.as_bytes()).unwrap();
        assert!(!first.longest_built());
        // Another worker finds it compiled: every kind of lookup takes a copy of the shared
        // regex, with search caches of its own.
        std::thread::scope(|s| {
            s.spawn(|| {
                let pat = Str::from(PAT);
                let hay = Str::from("xab12");
                let lookups: [&dyn Fn(&mut RegexCache) -> bool; 3] = [
                    &|rc| rc.is_regex_match(&pat, &hay).unwrap(),
                    &|rc| rc.with_regex(&pat, |re| re.is_match(b"ab1")).unwrap(),
                    &|rc| {
                        rc.with_search(&pat, &hay, |re| {
                            awk_regex::find_at(re, b"xab12", 0) == Some((1, 5))
                        })
                        .unwrap()
                    },
                ];
                for lookup in lookups {
                    let mut rc = RegexCache::default();
                    rc.join_shared(shared.clone());
                    assert!(lookup(&mut rc));
                    let copy = rc.0.lookup(&pat).unwrap();
                    assert!(Arc::ptr_eq(copy.origin().unwrap(), &first));
                    assert!(rc.3.lookup(&pat).is_none(), "used the light matcher");
                    rc.leave_shared();
                }
            });
        });
        // The leftmost-longest machinery is built once, by the shared regex.
        assert!(first.longest_built());
        // Under IGNORECASE, the pattern is compiled again.
        let pat = Str::from(PAT);
        let mut rc = RegexCache::default();
        rc.join_shared(shared.clone());
        awk_regex::set_ignore_case(true);
        let found = rc.with_regex(&pat, |re| re.is_match(b"AB1")).unwrap();
        awk_regex::set_ignore_case(false);
        assert!(found);
        assert!(!Arc::ptr_eq(
            rc.0.lookup(&pat).unwrap().origin().unwrap(),
            &first
        ));
        rc.leave_shared();
    }

    #[test]
    fn shared_regexes_are_bounded() {
        const BUDGET: usize = 1 << 20;
        let shared = Arc::new(shared_regex::SharedRegexes::with_budget(BUDGET));
        let mut rc = RegexCache::default();
        rc.join_shared(shared.clone());
        for i in 0..2000 {
            let pat = Str::from(format!("[a-z]+(x|xy){}", i));
            rc.with_regex(&pat, |re| awk_regex::find_at(re, b"axy0", 0))
                .unwrap();
            // An insert may overshoot by the entry it adds and the machinery of one search.
            assert!(shared.used() <= BUDGET + (512 << 10), "{}", shared.used());
        }
        rc.leave_shared();
        drop(rc);
        assert!(Arc::strong_count(&shared) == 1);
    }

    #[test]
    fn regex_cache_stops_compiling_thrashing_patterns() {
        // Cycling through more patterns than fit in the budget as compiled regexes
        // (`for (i in rules) if ($0 ~ rules[i])`): once a compiled pattern has been evicted, it
        // stays with the light matcher rather than being compiled again on every round, so that
        // the cache settles instead of evicting (and recompiling) on every pass.
        const BUDGET: usize = 4 << 20;
        regex_memory::set_budget(BUDGET);
        let mut rc = RegexCache::default();
        let hay = Str::from("alpha::beta::12::gamma");
        let pats: Vec<Str> = (0..300)
            .map(|i| Str::from(format!("beta::[0-9]*{}::", i)))
            .collect();
        let pass = |rc: &mut RegexCache| {
            for p in &pats {
                rc.is_regex_match(p, &hay).unwrap();
                assert!(regex_memory::used() <= BUDGET);
            }
        };
        for _ in 0..20 {
            pass(&mut rc);
        }
        assert!(
            pats.iter().any(|p| rc.0.was_evicted(p)),
            "nothing was evicted"
        );
        if regex_memory::measure(|| vec![0u8; 1024]).1.is_some() {
            let round = regex_memory::round();
            for _ in 0..10 {
                pass(&mut rc);
            }
            assert_eq!(regex_memory::round(), round, "the cache keeps evicting");
        }
        // The answers are unchanged.
        assert!(rc.is_regex_match(&pats[12], &hay).unwrap());
        assert!(!rc.is_regex_match(&pats[13], &hay).unwrap());
        // Ghosts are bounded.
        let mut g = Ghosts::default();
        for h in 0..3 * GHOSTS_PER_GENERATION as u64 {
            g.add(h);
        }
        assert!(g.current.len() + g.previous.len() <= 2 * GHOSTS_PER_GENERATION);
        assert!(g.contains(3 * GHOSTS_PER_GENERATION as u64 - 1) && !g.contains(0));
    }

    #[test]
    fn patterns_used_once_skip_the_cache() {
        // One pattern per record (`$0 ~ ("^ABC" $0 "[0-9]*$")`): matched, but neither cached nor
        // evicting anything.
        let mut rc = test_cache();
        let round = regex_memory::round();
        for i in 0..5000 {
            let s = Str::from(format!("ABC{}", i));
            let pat = Str::from(format!("^ABC{}[0-9]*$", i));
            assert!(rc.is_regex_match(&pat, &s).unwrap());
            let pat = Str::from(format!("^XYZ{}[0-9]*$", i));
            assert!(!rc.is_regex_match(&pat, &s).unwrap());
            let pat = Str::from(format!("B(C{})[0-9]*", i));
            let found = rc.with_search(&pat, &s, |re| {
                s.with_bytes(|bs| awk_regex::captures_at(re, bs, 1, bs.len()).map(|g| g.get(1)))
            });
            assert_eq!(found.unwrap(), Some(Some((2, s.len()))));
        }
        assert!(rc.3.cached.is_empty() && rc.0.cached.is_empty());
        assert_eq!(
            regex_memory::round(),
            round,
            "patterns used once caused evictions"
        );
        // A pattern seen again is cached, and compiled after `LIGHT_USES` uses in all.
        let pat = Str::from("^ABC[0-9]*7$");
        let s = Str::from("ABC77");
        for i in 0..LIGHT_USES {
            assert!(rc.is_regex_match(&pat, &s).unwrap());
            let cached = (i > 0) as usize;
            assert_eq!(
                (rc.0.cached.len(), rc.3.cached.len()),
                (0, cached),
                "use {}",
                i + 1
            );
        }
        assert!(rc.is_regex_match(&pat, &s).unwrap());
        assert_eq!((rc.0.cached.len(), rc.3.cached.len()), (1, 0));
        // Invalid patterns report the error of `compile` on their first use.
        let err = rc
            .is_regex_match(&Str::from("b("), &Str::from("b"))
            .unwrap_err();
        assert!(format!("{}", err).contains("invalid regex /b(/"), "{}", err);
    }

    #[test]
    fn regex_cache_admits_cycling_patterns() {
        // Patterns used in turn (`$0 ~ pats[NR % K]`) are all seen again, and cached.
        regex_memory::set_budget(64 << 20);
        let mut rc = RegexCache::default();
        let hay = Str::from("alpha::beta::12::gamma");
        let pats: Vec<Str> = (0..3000)
            .map(|i| Str::from(format!("beta::[0-9]*{}::", i)))
            .collect();
        for _ in 0..2 {
            for p in &pats {
                rc.is_regex_match(p, &hay).unwrap();
            }
        }
        assert_eq!(rc.3.cached.len(), pats.len());
        // When they do not fit even as light matchers, those evicted are cached again only when
        // they fit without evicting others: rather than a few eviction rounds per pass (each
        // evicting half of the light matchers, which are then built again), a round every few
        // passes.
        drop(rc);
        regex_memory::set_budget(2 << 20);
        let mut rc = RegexCache::default();
        // `beta::[0-9]*2::` and `beta::[0-9]*12::` match.
        let pass = |rc: &mut RegexCache| {
            for (i, p) in pats.iter().enumerate() {
                assert_eq!(
                    rc.is_regex_match(p, &hay).unwrap(),
                    i == 2 || i == 12,
                    "{}",
                    i
                );
            }
        };
        for _ in 0..8 {
            pass(&mut rc);
        }
        assert!(
            pats.iter().any(|p| rc.3.was_evicted(p)),
            "nothing was evicted"
        );
        if regex_memory::measure(|| vec![0u8; 1024]).1.is_some() {
            let round = regex_memory::round();
            for _ in 0..4 {
                pass(&mut rc);
            }
            let rounds = regex_memory::round() - round;
            assert!(rounds <= 4, "the cache keeps evicting: {} rounds", rounds);
        }
    }

    #[test]
    fn eviction_rounds_spare_registries_in_use() {
        // Light matchers for patterns from the input, each used a couple of times, fill the
        // budget: the eviction rounds evict them, the least recently used memory, rather than
        // half of the compiled regexes in use too.
        let mut rc = test_cache();
        let hay = Str::from("alpha::beta::12::gamma");
        let hot: Vec<Str> = (0..8)
            .map(|i| Str::from(format!("beta::[0-9]*{}::", i)))
            .collect();
        for _ in 0..=LIGHT_USES {
            for p in &hot {
                rc.is_regex_match(p, &hay).unwrap();
            }
        }
        assert!(
            hot.iter()
                .all(|p| rc.0.cached.contains_key(&p.clone().unmoor()))
        );
        let round = regex_memory::round();
        for i in 0..20_000 {
            for p in &hot {
                rc.is_regex_match(p, &hay).unwrap();
            }
            let p = Str::from(format!("gamma::[a-z]*{}$", i));
            for _ in 0..2 {
                assert!(!rc.is_regex_match(&p, &hay).unwrap());
            }
            assert!(regex_memory::used() <= TEST_BUDGET);
            for p in &hot {
                assert!(
                    rc.0.cached.contains_key(&p.clone().unmoor()),
                    "{} evicted at {}",
                    p,
                    i
                );
            }
        }
        assert!(regex_memory::round() > round, "nothing was evicted");
    }

    #[test]
    fn regex_cache_keeps_recently_used() {
        let mut rc = test_cache();
        let hot = Str::from("hot".to_string());
        for i in 0..(TEST_BUDGET / REGEX_COST.estimate.cost(4) * 3) {
            assert!(rc.with_regex(&hot, |re| re.is_match(b"hot")).unwrap());
            let pat = Str::from(format!("x{}", i));
            assert!(rc.with_regex(&pat, |re| re.is_match(b"x0")).is_ok());
            // A frequently used regex survives evictions.
            assert!(rc.0.cached.contains_key(&hot.clone().unmoor()));
        }
    }

    #[test]
    fn regex_cache_keeps_both_ignorecase_settings() {
        let mut rc = test_cache();
        let pat = Str::from("ab+c");
        let s = Str::from("xABBC");
        for _ in 0..3 {
            for ic in [false, true] {
                awk_regex::set_ignore_case(ic);
                assert_eq!(rc.with_regex(&pat, |re| re.is_match(b"xABBC")).unwrap(), ic);
                assert_eq!(rc.is_regex_match(&pat, &s).unwrap(), ic);
            }
        }
        // Toggling IGNORECASE swaps the caches instead of recompiling: each setting keeps its
        // compiled regex.
        assert_eq!((rc.0.cached.len(), rc.2.1.cached.len()), (1, 1));
        awk_regex::set_ignore_case(false);
    }

    #[test]
    fn literal_patterns_skip_the_cache() {
        let mut rc = test_cache();
        let cases: &[(&str, &str, bool)] = &[
            ("user1", "a user12", true),
            ("^user1", "user12", true),
            ("^user1", "a user1", false),
            ("user1$", "a user1", true),
            ("user1$", "user12", false),
            ("^user1$", "user1", true),
            ("^user1$", "user12", false),
            ("", "x", true),
            ("^$", "", true),
            ("^$", "x", false),
            ("^", "x", true),
            ("$", "x", true),
        ];
        for &(pat, s, want) in cases {
            let got = rc.is_regex_match(&Str::from(pat), &Str::from(s)).unwrap();
            assert_eq!(got, want, "{:?} ~ {:?}", s, pat);
        }
        assert!(rc.0.cached.is_empty() && rc.3.cached.is_empty());
        // Patterns with operators still go through a regex engine: the cheap one for the first
        // `LIGHT_USES` uses (cached from the second, see `Doorkeeper`), then a fully compiled
        // regex.
        let pat = Str::from("^u.er$");
        for i in 0..LIGHT_USES {
            assert!(rc.is_regex_match(&pat, &Str::from("user")).unwrap());
            assert_eq!(
                (rc.0.cached.len(), rc.3.cached.len()),
                (0, (i > 0) as usize)
            );
        }
        assert!(!rc.is_regex_match(&pat, &Str::from("users")).unwrap());
        assert_eq!((rc.0.cached.len(), rc.3.cached.len()), (1, 0));
        assert!(rc.is_regex_match(&pat, &Str::from("uber")).unwrap());
        // Invalid patterns report the error of `compile`.
        let err = rc
            .is_regex_match(&Str::from("a("), &Str::from("a"))
            .unwrap_err();
        assert!(format!("{}", err).contains("invalid regex /a(/"), "{}", err);
    }

    #[test]
    fn searches_start_with_light_matchers() {
        let mut rc = test_cache();
        let find = |rc: &mut RegexCache, pat: &str, s: &str| {
            let s = Str::from(s);
            rc.with_search(&Str::from(pat), &s, |re| {
                s.with_bytes(|bs| {
                    let spans: Vec<_> = awk_regex::find_iter(re, bs).collect();
                    let groups = spans
                        .first()
                        .and_then(|&(from, to)| awk_regex::captures_at(re, bs, from, to));
                    (spans, groups.map(|g| g.iter().collect::<Vec<_>>()))
                })
            })
            .unwrap()
        };
        // The same results from the light matcher (ASCII and other text, and text its literals
        // rule out), and from the compiled regex once the pattern has been used `LIGHT_USES` times.
        let cases: &[(
            &str,
            &str,
            Vec<(usize, usize)>,
            Option<Vec<Option<(usize, usize)>>>,
        )] = &[
            (
                "(x|xy)(z?)",
                "a xyz xz",
                vec![(2, 5), (6, 8)],
                Some(vec![Some((2, 5)), Some((2, 4)), Some((4, 5))]),
            ),
            (
                "(x|xy)(z?)",
                "é xyz xz",
                vec![(3, 6), (7, 9)],
                Some(vec![Some((3, 6)), Some((3, 5)), Some((5, 6))]),
            ),
            ("(x|xy)(z?)", "abc", vec![], None),
            (
                "^(a+)(b)?",
                "aab",
                vec![(0, 3)],
                Some(vec![Some((0, 3)), Some((0, 2)), Some((2, 3))]),
            ),
        ];
        for (pat, s, spans, groups) in cases {
            for i in 0..=LIGHT_USES {
                assert_eq!(
                    &find(&mut rc, pat, s),
                    &(spans.clone(), groups.clone()),
                    "/{}/ on {:?}",
                    pat,
                    s
                );
                assert_eq!(
                    rc.0.cached.len() == 1,
                    i == LIGHT_USES,
                    "/{}/ use {}",
                    pat,
                    i + 1
                );
            }
            // Start the next case afresh: the doorkeeper would count the uses of this one.
            rc.0.cached.clear();
            rc.6 = Doorkeeper::default();
        }
        let err = rc
            .with_search(&Str::from("a("), &Str::from("a"), |_| ())
            .unwrap_err();
        assert!(format!("{}", err).contains("invalid regex /a(/"), "{}", err);
    }
}
