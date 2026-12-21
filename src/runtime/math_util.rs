use crate::runtime::compare::looks_numeric;
use crate::runtime::sorted_in::SortItem;
use crate::runtime::{Float, Int, IntMap, SharedMap, Str, StrMap, stdlib_warning};
use evalexpr::{DefaultNumericTypes, Value};
use semver::Version;
use snowflake::SnowflakeIdGenerator;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex};

/// Floating point remainder (the result has the sign of `x`, as with C's `fmod`). Integral
/// operands, the common case (`$1 % 100`), use integer division, which is much faster than `fmod`.
#[inline]
pub(crate) fn fmod(x: Float, y: Float) -> Float {
    const LIMIT: Float = 9007199254740992.0; // 2^53
    if x == x.trunc() && y == y.trunc() && x.abs() < LIMIT && y.abs() < LIMIT && y != 0.0 {
        let r = ((x as Int) % (y as Int)) as Float;
        // Keep the sign of a zero result, as fmod does: -4 % 2 is -0.
        return if r == 0.0 { r.copysign(x) } else { r };
    }
    x % y
}

pub fn min(items: &[&str]) -> String {
    pick(items, Ordering::Less)
}

pub fn max(items: &[&str]) -> String {
    pick(items, Ordering::Greater)
}

/// `min`/`max` of numbers (every argument an integer or a float, see `Function::type_sig`): the
/// smallest (largest with `is_max`) value, unchanged. On ties the earliest item wins, and a NaN
/// is only the result when every item is one. The JIT emits the same comparisons inline.
pub fn pick_float(items: &[Float], is_max: bool) -> Float {
    let mut best = items.first().copied().unwrap_or(0.0);
    for &x in items.iter().skip(1) {
        let better = if is_max { x > best } else { x < best };
        if better || best.is_nan() {
            best = x;
        }
    }
    best
}

/// [`pick_float`] for integers.
pub fn pick_int(items: &[Int], is_max: bool) -> Int {
    let mut best = items.first().copied().unwrap_or(0);
    for &x in items.iter().skip(1) {
        let better = if is_max { x > best } else { x < best };
        if better {
            best = x;
        }
    }
    best
}

/// The 1-based index of the interval `[edges[i-1], edges[i])` holding `x`, or 0 if `x` is in none
/// of them (below the first edge, at or above the last one, or NaN). Edges are expected in
/// ascending order; the first matching interval wins.
pub fn bucket(x: Float, edges: &[Float]) -> Int {
    edges
        .windows(2)
        .position(|w| x >= w[0] && x < w[1])
        .map_or(0, |i| i as Int + 1)
}

/// Pick the min/max item: compare as numbers if all items look numeric (by the same strnum rules
/// as comparisons: surrounding blanks allowed, hex such as `0x20`, but not a bare `inf`/`nan`),
/// otherwise as strings. On ties the earliest item wins; no items give "".
///
/// Numbers are compared as [`pick_float`] compares them, so that the result does not depend on
/// whether the arguments are typed as numbers or as strnums (fields): a NaN (`+nan`, `-nan`) is
/// skipped and only the result when every item is one (then the last, as for `pick_float`), and
/// `-0` and `0` are equal (a tie).
fn pick(items: &[&str], wanted: Ordering) -> String {
    if items.is_empty() {
        return String::new();
    }
    let nums: Option<Vec<f64>> = items
        .iter()
        .map(|item| looks_numeric(item.as_bytes()))
        .collect();
    let is_max = wanted == Ordering::Greater;
    let mut best = 0;
    for i in 1..items.len() {
        let better = match &nums {
            Some(nums) => {
                let (x, b) = (nums[i], nums[best]);
                (if is_max { x > b } else { x < b }) || b.is_nan()
            }
            None => items[i].cmp(items[best]) == wanted,
        };
        if better {
            best = i;
        }
    }
    items[best].to_string()
}

/// A value that `asort()` can sort, in gawk's order: numbers before strings, numbers in numeric
/// order and strings in string order. `strnum` is whether string values may be strnums.
pub(crate) trait AsortValue: Sized {
    fn asort_sort(items: &mut Vec<Self>, strnum: bool);
}

impl AsortValue for Int {
    fn asort_sort(items: &mut Vec<Self>, _strnum: bool) {
        items.sort_unstable();
    }
}

impl AsortValue for Float {
    fn asort_sort(items: &mut Vec<Self>, _strnum: bool) {
        // Equal under total_cmp means bitwise equal, so an unstable sort is fine.
        items.sort_unstable_by(|x, y| x.total_cmp(y));
    }
}

impl<'a> AsortValue for Str<'a> {
    fn asort_sort(items: &mut Vec<Self>, strnum: bool) {
        // Decorate-sort-undecorate: get the bytes (and, for strnums, the numeric value) of each
        // item once, rather than in every comparison, and sort indices into `items`.
        // The pointers stay valid while `items` is neither moved nor modified; `get_bytes` forces
        // Concat strings, so all of them are computed before any is dereferenced.
        let bytes: Vec<*const [u8]> = items.iter().map(|s| s.get_bytes()).collect();
        let bytes = |i: usize| unsafe { &*bytes[i] };
        let mut nums: Vec<(Float, usize)> = Vec::new();
        let mut strs: Vec<usize> = Vec::with_capacity(items.len());
        for i in 0..items.len() {
            // Strings are untyped at runtime, so strings that may be strnums (such as the
            // elements created by split()) sort as numbers when they look numeric.
            match if strnum {
                looks_numeric(bytes(i))
            } else {
                None
            } {
                Some(n) => nums.push((n, i)),
                None => strs.push(i),
            }
        }
        // Equal numbers keep their original order (as with a stable sort); equal strings are
        // indistinguishable, so their order does not matter.
        nums.sort_unstable_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        if crate::runtime::awk_regex::ignore_case() {
            // As in gawk, strings compare ignoring case, then (when equal ignoring case) by bytes.
            let mut folded: Vec<Vec<u8>> = vec![Vec::new(); items.len()];
            for &i in &strs {
                folded[i] = crate::runtime::compare::fold_key(bytes(i));
            }
            strs.sort_unstable_by(|&x, &y| {
                folded[x]
                    .cmp(&folded[y])
                    .then_with(|| bytes(x).cmp(bytes(y)))
            });
        } else {
            strs.sort_unstable_by(|&x, &y| bytes(x).cmp(bytes(y)));
        }
        let mut order: Vec<usize> = nums.iter().map(|&(_, i)| i).collect();
        drop(nums);
        order.extend(strs);
        // Permute in place so that `items[k]` becomes the old `items[order[k]]`, following each
        // cycle and marking the positions it fills as done (`order[j] == j`).
        for i in 0..order.len() {
            let mut j = i;
            while order[j] != i {
                let k = order[j];
                items.swap(j, k);
                order[j] = j;
                j = k;
            }
            order[j] = j;
        }
    }
}

/// `asort(src, dst)`: replaces the contents of `dst` with the values of `src` sorted, indexed from
/// 1, and returns their number. `src` and `dst` may be the same array (`asort(arr)`). `strnum` is
/// whether the string values of `src` may be strnums; if not, they sort as strings. A non-empty
/// `how` sorts in that predefined order instead (see `sorted_in::asort`).
pub(crate) fn asort<K1, K2, V>(
    src: &SharedMap<K1, V>,
    dst: &SharedMap<K2, V>,
    strnum: bool,
    how: &Str,
) -> crate::common::Result<Int>
where
    K1: Hash + Eq + SortItem + crate::runtime::Detach,
    K2: Hash + Eq + From<Int> + crate::runtime::Detach,
    V: AsortValue + SortItem + crate::runtime::Uninit + crate::runtime::Detach,
{
    if !how.is_empty() {
        return crate::runtime::sorted_in::asort(src, dst, how);
    }
    let mut items: Vec<V> = src.iter(|it| it.map(|(_, v)| v.clone()).collect());
    V::asort_sort(&mut items, strnum);
    dst.clear();
    let len = items.len() as Int;
    for (i, item) in items.into_iter().enumerate() {
        dst.insert(K2::from(i as Int + 1), item);
    }
    Ok(len)
}

pub(crate) fn map_int_int_join(obj: &IntMap<Int>, sep: &str) -> String {
    let mut items: Vec<String> = vec![];
    let mut keys = obj.to_vec().clone();
    keys.sort();
    for index in keys {
        items.push(obj.get(&index).to_string());
    }
    items.join(sep)
}

/// The values are converted as in string concatenation (CONVFMT), so `join` of a float array
/// gives the same text as `a[1] "," a[2]`: `0.3`, not `0.30000000000000004`.
pub(crate) fn map_int_float_join(obj: &IntMap<Float>, sep: &str) -> String {
    let mut items: Vec<String> = vec![];
    let mut keys = obj.to_vec().clone();
    keys.sort();
    for index in keys {
        items.push(crate::runtime::numfmt::number_to_string(obj.get(&index)));
    }
    items.join(sep)
}

pub(crate) fn map_int_str_join(obj: &IntMap<Str>, sep: &str) -> String {
    let mut items: Vec<String> = vec![];
    let mut keys = obj.to_vec().clone();
    keys.sort();
    for index in keys {
        items.push(obj.get(&index).to_string());
    }
    items.join(sep)
}

// The first value is taken from the map itself, not from key 1: the keys need not start at 1.
pub(crate) fn map_int_int_max(obj: &IntMap<Int>) -> Int {
    obj.iter(|it| it.map(|(_, v)| *v).max()).unwrap_or(0)
}

pub(crate) fn map_int_float_max(obj: &IntMap<Float>) -> Float {
    obj.iter(|it| it.map(|(_, v)| *v).reduce(Float::max))
        .unwrap_or(0.0)
}

pub(crate) fn map_int_int_min(obj: &IntMap<Int>) -> Int {
    obj.iter(|it| it.map(|(_, v)| *v).min()).unwrap_or(0)
}

pub(crate) fn map_int_float_min(obj: &IntMap<Float>) -> Float {
    obj.iter(|it| it.map(|(_, v)| *v).reduce(Float::min))
        .unwrap_or(0.0)
}

/// The sum of the values of `obj`, or `None` when it leaves the 64-bit range (the caller reports
/// the same integer overflow error as `+`).
pub(crate) fn map_int_int_sum(obj: &IntMap<Int>) -> Option<Int> {
    obj.iter(|it| it.map(|(_, v)| *v).try_fold(0 as Int, Int::checked_add))
}

pub(crate) fn map_int_float_sum(obj: &IntMap<Float>) -> Float {
    let len = obj.len();
    if len == 0 {
        0f64
    } else {
        let mut total = 0f64;
        let items = obj.to_vec();
        for index in items {
            let item = obj.get(&index);
            total += item;
        }
        total
    }
}

pub(crate) fn map_int_float_mean(obj: &IntMap<Float>) -> Float {
    let len = obj.len();
    if len == 0 {
        0f64
    } else {
        let mut total = 0.0f64;
        let items = obj.to_vec();
        for index in items {
            let item = obj.get(&index);
            total += item;
        }
        total / (len as f64)
    }
}

/// The truth value of a string, shared by `mkbool` and the `boolean` columns of `-o jsonl` and
/// `-o parquet`: the words true/t/yes/y/on/✓ and false/f/no/n/off/𐄂 (in any case, with surrounding
/// blanks ignored), and otherwise the truth value of the string as an input field in a condition,
/// as in `if ($1)`: false when it is empty or looks like a number equal to zero (`"0"`, `"0.0"`,
/// `"0x0"`, `" -0 "`), true otherwise (`"2"`, `"abc"`).
pub(crate) fn parse_bool(s: &str) -> bool {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "false" | "f" | "no" | "n" | "off" | "𐄂" => false,
        "true" | "t" | "yes" | "y" | "on" | "✓" => true,
        _ => !crate::runtime::compare::str_is_false(t.as_bytes(), true),
    }
}

pub(crate) fn mkbool(text: &str) -> i64 {
    parse_bool(text) as i64
}

/// The array `[start, start + step, ...]` of the numbers up to `end` (down to `end` for a negative
/// `step`), like the `seq` command; empty if `end` lies on the other side of `start`. A zero or
/// NaN step, a step too small to change `start`, or more than
/// [`MAX_RESULT_LEN`](crate::runtime::MAX_RESULT_LEN) elements is an error.
///
/// The element count is computed up front, with a small tolerance so that rounding in
/// `(end - start) / step` does not drop the end point (`seq(0, 0.1, 0.3)` has 4 elements), and
/// element `i` is `start + i * step` rather than a running sum, so errors do not accumulate. An
/// element that rounding pushes just past `end` is clamped to `end`.
pub(crate) fn seq(start: Float, step: Float, end: Float) -> crate::common::Result<IntMap<Float>> {
    let result: IntMap<Float> = IntMap::default();
    if step == 0.0 || step.is_nan() {
        return err!("seq: step must not be zero, got {}", step);
    }
    let ascending = step > 0.0;
    if !(if ascending {
        start <= end
    } else {
        start >= end
    }) {
        return Ok(result);
    }
    let q = (end - start) / step;
    let count = (q + 1e-9 + q.abs() * 4.0 * Float::EPSILON).floor() + 1.0;
    crate::runtime::check_result_len("seq", "element count", count)?;
    if count > 1.0 && start + step == start {
        return err!("seq: step {} is too small to change start {}", step, start);
    }
    for i in 0..count as Int {
        let v = start + i as Float * step;
        result.insert(i + 1, if ascending { v.min(end) } else { v.max(end) });
    }
    Ok(result)
}

pub(crate) fn uuid(version: &str) -> String {
    match version {
        "v7" => uuid::Uuid::now_v7().to_string(),
        "v4" | &_ => uuid::Uuid::new_v4().to_string(),
    }
}

static SNOWFLAKES: LazyLock<Arc<Mutex<HashMap<u16, SnowflakeIdGenerator>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(HashMap::new())));

/// Snowflake ID for `machine_id`, which holds the 10 machine/node bits (0..=1023). Other values
/// are reduced modulo 1024 with a notice, so each machine/node pair has exactly one generator and
/// IDs never repeat within a millisecond.
pub(crate) fn snowflake(machine_id: Int) -> Int {
    let id = machine_id.rem_euclid(1024) as u16;
    if id as Int != machine_id {
        crate::runtime::stdlib_notice(
            "snowflake",
            format!(
                "machine_id {} is out of range 0..=1023, using {}",
                machine_id, id
            ),
        );
    }
    let mut pool = SNOWFLAKES.lock().unwrap();
    let generator = pool
        .entry(id)
        .or_insert_with(|| SnowflakeIdGenerator::new((id >> 5) as i32, (id & 31) as i32));
    generator.real_time_generate() as Int
}

pub(crate) fn ulid() -> String {
    ulid::Ulid::generate().to_string()
}

pub(crate) fn tsid() -> String {
    tsid::create_tsid().to_string()
}

/// The epoch of TSIDs: 2020-01-01T00:00:00Z, in Unix milliseconds.
const TSID_EPOCH_MS: i64 = 1_577_836_800_000;

/// `uuid_extract_timestamp(id[, epoch_ms])`: the Unix time (in seconds) at which a time-based
/// ID was made, `-1` with a warning when `id` is not one. The kind of ID is told by its form:
///
/// * a ULID: 26 Crockford base32 characters, the first 48 bits are Unix milliseconds;
/// * a TSID: 13 Crockford base32 characters, the first 42 bits are milliseconds since 2020-01-01;
/// * a Snowflake ID: a decimal number of 15 to 19 digits whose bits above the lowest 22 are
///   milliseconds since `epoch_ms` (Unix milliseconds, 0 by default as `snowflake()`;
///   1288834974657 for X/Twitter, 1420070400000 for Discord). Shorter numbers such as `1` or
///   `42` are not taken for Snowflake IDs;
/// * a UUID (with or without hyphens, braces or `urn:uuid:`) of version 1, 6 or 7.
pub(crate) fn uuid_extract_timestamp(id: &str, epoch_ms: Int) -> Int {
    match extract_timestamp_ms(id.trim(), epoch_ms) {
        Some(ms) => ms.div_euclid(1000),
        None => {
            stdlib_warning(
                "uuid_extract_timestamp",
                format!(
                    "not a time-based UUID, ULID, TSID or Snowflake ID: {:?}",
                    id
                ),
            );
            -1
        }
    }
}

/// The Unix time in milliseconds of the time-based ID `id`, see [uuid_extract_timestamp].
fn extract_timestamp_ms(id: &str, epoch_ms: Int) -> Option<i64> {
    match id.len() {
        26 => ulid::Ulid::from_string(id)
            .ok()
            .map(|u| u.timestamp_ms() as i64),
        // a TSID may be all digits: 13 digits are too few for a Snowflake ID of this century
        13 => {
            let n = tsid::TSID::try_from(id).ok()?.number();
            Some((n >> 22) as i64 + TSID_EPOCH_MS)
        }
        // a Snowflake ID of this era has 18 or 19 digits; 15 digits are hours after its epoch
        15..=19 if id.bytes().all(|b| b.is_ascii_digit()) => {
            let n = id.parse::<i64>().ok()?;
            epoch_ms.checked_add(n >> 22)
        }
        _ => {
            // v1, v6 and v7 carry a timestamp; other versions give None
            let (secs, nanos) = uuid::Uuid::try_parse(id).ok()?.get_timestamp()?.to_unix();
            Some(secs as i64 * 1000 + (nanos / 1_000_000) as i64)
        }
    }
}

/// gawk's `strtonum`. `strnum` is whether the argument may be a strnum (input such as a field):
/// one that looks like a decimal number is that number (`strtonum($1)` is 17 for the field
/// "017"). Otherwise a leading `0x` or `0X` starts a hexadecimal number, and (a zawk extension)
/// `0o`/`0O` an octal one and `0b`/`0B` a binary one, read up to the first digit that does not
/// belong (`strtonum("0b101")` is 5, `strtonum("0o17")` is 15, `strtonum("0b12")` is 1). A
/// leading `0` alone also starts an octal number (`strtonum("017")` is 15), unless the digits
/// continue with `8`, `9`, `.` or an exponent, which make it decimal (`"018"` is 18, `"017.5"` is
/// 17.5). Leading blanks or a sign make it decimal, as in gawk, so `strtonum("-0x10")` and
/// `strtonum("-0b1")` are 0; for a strnum they keep a prefixed number (`strtonum($1)` is -16 for
/// the field " -0x10" and -5 for the field "-0b101").
///
/// A decimal number may group its integer digits by thousands with `,` or `_` (one kind per
/// number): `strtonum("1,234.5")` and `strtonum("1_234.5")` are 1234.5. The first group has one
/// to three digits and every later group exactly three, so `"1,2"` is still 1.
pub(crate) fn awk_strtonum(bs: &[u8], strnum: bool) -> Float {
    use crate::runtime::float_parse::strtod;
    if strnum
        && let Some(n) = crate::runtime::compare::looks_numeric(bs) {
            return n;
        }
    let decimal = |bs: &[u8]| {
        let start = bs
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
        start.map_or(0.0, |i| match strip_thousands(&bs[i..]) {
            Some(digits) => strtod(&digits),
            None => strtod(&bs[i..]),
        })
    };
    let start = bs
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    let trimmed = start.map_or(&bs[bs.len()..], |i| &bs[i..]);
    let (negative, unsigned) = match trimmed {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, trimmed),
    };
    let radix = match unsigned {
        [b'0', b'x' | b'X', ..] => Some(16),
        [b'0', b'o' | b'O', ..] => Some(8),
        [b'0', b'b' | b'B', ..] => Some(2),
        _ => None,
    };
    if let Some(radix) = radix {
        if !strnum && unsigned.len() != bs.len() {
            // `-0x10` or ` 0x10` in a string: the decimal number `-0` or `0`, as in gawk.
            return 0.0;
        }
        let n = crate::runtime::float_parse::radix_digits(&unsigned[2..], radix).0;
        return if negative && n != 0.0 { -n } else { n };
    }
    match bs {
        [b'0', rest @ ..] => {
            let mut n = 0.0;
            for b in rest {
                match b {
                    b'0'..=b'7' => n = n * 8.0 + (b - b'0') as Float,
                    b'8' | b'9' | b'.' | b'e' | b'E' => return decimal(bs),
                    _ => break,
                }
            }
            n
        }
        _ => decimal(bs),
    }
}

/// `bs` (without leading blanks) with the thousands separators of its integer part removed, or
/// `None` if it has none or they are not grouped by three: an optional sign, one to three
/// digits, then one or more groups of `,` or `_` (the same one throughout) and three digits.
fn strip_thousands(bs: &[u8]) -> Option<Vec<u8>> {
    let sign = usize::from(matches!(bs.first(), Some(b'-' | b'+')));
    let digits = |from: usize| bs[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let first = digits(sign);
    if !(1..=3).contains(&first) {
        return None;
    }
    let sep = *bs.get(sign + first).filter(|b| matches!(b, b',' | b'_'))?;
    let mut res = bs[..sign + first].to_vec();
    let mut i = sign + first;
    while bs.get(i) == Some(&sep) && digits(i + 1) == 3 {
        res.extend_from_slice(&bs[i + 1..i + 4]);
        i += 4;
    }
    if i == sign + first
        || bs
            .get(i)
            .is_some_and(|b| matches!(b, b'0'..=b'9' | b',' | b'_'))
    {
        return None;
    }
    res.extend_from_slice(&bs[i..]);
    Some(res)
}

/// Converts a number to the two's complement pattern used by the bitwise functions: the value is
/// truncated toward zero and reduced modulo 2^63, so `2^63` becomes 0 instead of saturating to
/// `i64::MAX`. The sign is kept, as the bitwise functions reject negative values: `-0.5` becomes
/// -1, not 0. NaN and positive infinity become 0.
pub(crate) fn float_to_bits(f: Float) -> Int {
    const TWO_63: Float = 9223372036854775808.0;
    const TWO_64: Float = 18446744073709551616.0;
    if f.abs() < TWO_63 {
        if f < 0.0 {
            (f as Int).min(-1)
        } else {
            f as Int
        }
    } else {
        let bits = f.trunc().rem_euclid(TWO_64) as u64 as Int;
        if f < 0.0 {
            bits | Int::MIN
        } else {
            bits & Int::MAX
        }
    }
}

/// The hexadecimal digits of `text` if it is a `0x` number with an optional sign.
fn hex_digits_of(text: &str) -> Option<&str> {
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
}

pub(crate) fn is_str_int(text: &str) -> bool {
    let text = text.trim();
    match hex_digits_of(text) {
        // Parse the magnitude unsigned, then apply the sign before the range check, so that
        // `-0x8000000000000000` (i64::MIN) is an integer just like `-9223372036854775808`.
        Some(h) if h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let neg = text.starts_with('-');
            u64::from_str_radix(h, 16).is_ok_and(|m| {
                if neg {
                    m <= i64::MIN.unsigned_abs()
                } else {
                    m <= i64::MAX as u64
                }
            })
        }
        Some(_) => false,
        None => text.parse::<i64>().is_ok(),
    }
}

/// Whether `text` is numeric text, by the same rules that make input a strnum
/// ([`looks_numeric`](crate::runtime::compare::looks_numeric)): `isnum(x)` is true exactly when
/// `x + 0` takes the value `x` spells, so a bare `"inf"` or `"nan"` (which convert to 0) is not a
/// number, while a signed `"+inf"` or `"-nan"` is.
pub(crate) fn is_str_num(text: &str) -> bool {
    crate::runtime::compare::looks_numeric(text.as_bytes()).is_some()
}

/// A value that `uniq()` can deduplicate: values with the same key are the same value.
pub(crate) trait UniqValue: AsortValue + Clone + crate::runtime::Uninit + crate::runtime::Detach {
    type Key: Eq + Hash;
    fn uniq_key(&self) -> Self::Key;
}

impl UniqValue for Int {
    type Key = Int;
    fn uniq_key(&self) -> Int {
        *self
    }
}

impl UniqValue for Float {
    type Key = u64;
    /// Numbers that compare equal are the same value: `-0` is `0`, and all NaNs are one value.
    fn uniq_key(&self) -> u64 {
        if *self == 0.0 {
            0.0f64.to_bits()
        } else if self.is_nan() {
            Float::NAN.to_bits()
        } else {
            self.to_bits()
        }
    }
}

impl<'a> UniqValue for Str<'a> {
    type Key = Str<'a>;
    fn uniq_key(&self) -> Str<'a> {
        self.clone()
    }
}

/// `uniq(arr[, how])`: the distinct values of `arr`, indexed from 1, with the value type of `arr`.
/// By default (`how` is `""` or `"asc"`) they are sorted as `asort()` sorts them: numbers in
/// numeric order and, for string values, numeric-looking values first in numeric order, then the
/// other strings in string order. `"desc"` reverses that order, and `"keep"` keeps the order in
/// which values first appear (by ascending index).
pub(crate) fn uniq<V: UniqValue>(obj: &IntMap<V>, how: &str) -> IntMap<V> {
    let mut keys = obj.to_vec();
    keys.sort_unstable();
    let mut seen = hashbrown::HashSet::new();
    let mut items: Vec<V> = Vec::with_capacity(keys.len());
    for key in keys {
        let item = obj.get(&key);
        if seen.insert(item.uniq_key()) {
            items.push(item);
        }
    }
    match how {
        "keep" => {}
        "" | "asc" | "desc" => {
            V::asort_sort(&mut items, true);
            if how == "desc" {
                items.reverse();
            }
        }
        _ => {
            stdlib_warning(
                "uniq",
                format!(
                    "unknown order {:?}, expected \"asc\", \"desc\" or \"keep\"",
                    how
                ),
            );
            V::asort_sort(&mut items, true);
        }
    }
    let result: IntMap<V> = IntMap::default();
    for (i, item) in items.into_iter().enumerate() {
        result.insert(i as Int + 1, item);
    }
    result
}

pub(crate) fn shlex<'a>(text: &str) -> IntMap<Str<'a>> {
    let args = shlex::split(text).unwrap_or_else(|| {
        stdlib_warning(
            "shlex",
            format!("unbalanced quotes or trailing backslash in {:?}", text),
        );
        vec![]
    });
    let result: IntMap<Str> = IntMap::default();
    for (index, item) in (1_i64..).zip(args) {
        result.insert(index, Str::from(item));
    }
    result
}

pub(crate) fn tuple<'a>(text: &str) -> IntMap<Str<'a>> {
    let result: IntMap<Str> = IntMap::default();
    crate::runtime::string_util::parse_list_items("tuple", text, '(', ')', &result, 1);
    result
}

pub(crate) fn parse_array<'a>(text: &str) -> IntMap<Str<'a>> {
    let result: IntMap<Str> = IntMap::default();
    crate::runtime::string_util::parse_list_items("parse_array", text, '[', ']', &result, 1);
    result
}

pub(crate) fn semver<'a>(text: &str) -> StrMap<'a, Str<'a>> {
    let version_obj: StrMap<Str> = StrMap::default();
    if text.is_empty() {
        return version_obj;
    }
    let version = match Version::parse(text) {
        Ok(version) => version,
        Err(e) => {
            stdlib_warning("semver", format!("invalid version {:?}: {}", text, e));
            return version_obj;
        }
    };
    version_obj.insert(Str::from("major"), Str::from(version.major.to_string()));
    version_obj.insert(Str::from("minor"), Str::from(version.minor.to_string()));
    version_obj.insert(Str::from("patch"), Str::from(version.patch.to_string()));
    if !version.pre.is_empty() {
        version_obj.insert(Str::from("pre"), Str::from(version.pre.to_string()));
    }
    if !version.build.is_empty() {
        version_obj.insert(Str::from("build"), Str::from(version.build.to_string()));
    }
    version_obj
}

pub(crate) fn variant<'a>(text: &str) -> StrMap<'a, Str<'a>> {
    let version_obj: StrMap<Str> = StrMap::default();
    let text = text.trim();
    if let Some(offset) = text.find('(') {
        let name = text[0..offset].trim();
        let inner = &text[offset + 1..];
        let mut value = inner.strip_suffix(')').unwrap_or(inner).trim().to_string();
        let quoted = |q: char| value.len() >= 2 && value.starts_with(q) && value.ends_with(q);
        if quoted('"') || quoted('\'') {
            value = value[1..value.len() - 1].to_string();
        }
        version_obj.insert(Str::from("name".to_owned()), Str::from(name.to_string()));
        version_obj.insert(Str::from("value".to_owned()), Str::from(value));
    } else {
        version_obj.insert(Str::from("name".to_owned()), Str::from(text.to_string()));
    }
    version_obj
}

pub(crate) fn flags<'a>(text: &str) -> StrMap<'a, Int> {
    let flags_obj: StrMap<Int> = StrMap::default();
    let text = text.trim();
    if let Some(inner) = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        for part in inner.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            flags_obj.insert(Str::from(part.to_string()), 1);
        }
    }
    flags_obj
}

const SUFFIX: [&str; 9] = ["B", "KB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
const UNIT: f64 = 1024.0;

fn trim_float(value: f64) -> String {
    let mut buffer = ryu::Buffer::new();
    buffer.format(value).trim_end_matches(".0").to_string()
}

pub fn format_bytes(size: f64) -> String {
    if !size.is_finite() {
        return format!("{} B", size);
    }
    let sign = if size < 0.0 { "-" } else { "" };
    let mut value = size.abs();
    let mut idx = 0;
    while value >= UNIT && idx < SUFFIX.len() - 1 {
        value /= UNIT;
        idx += 1;
    }
    let mut rounded = (value * 10.0).round() / 10.0;
    // rounding may carry over to the next unit, e.g. 1023.96 KB -> 1 MB
    if rounded >= UNIT && idx < SUFFIX.len() - 1 {
        rounded = ((value / UNIT) * 10.0).round() / 10.0;
        idx += 1;
    }
    if idx == 0 {
        // plain bytes: keep the original precision
        rounded = value;
    }
    format!("{}{} {}", sign, trim_float(rounded), SUFFIX[idx])
}

/// text: 111 B, 11.2 KB, 110KB, 1.5GB, 2 MiB, 3k, 1e3KB
///
/// The number may have a sign, a fraction and an exponent (`1e3`, `2.5E-1`); the unit is
/// optional and case-insensitive (`k`, `KB`, `KiB` are all 1024). An unparsable number or an
/// unknown unit returns 0 with a stdlib warning (and `ERRNO` set) instead of a silent guess, and so
/// does a size outside the `i64` range (e.g. `1YB`), rather than saturating to `i64::MAX`.
pub fn to_bytes(text: &str) -> i64 {
    let text = text.trim();
    if text.is_empty() {
        return 0;
    }
    let offset = number_prefix_len(text.as_bytes());
    let Ok(size) = text[..offset].parse::<f64>() else {
        stdlib_warning("to_bytes", format!("invalid size {:?}", text));
        return 0;
    };
    let mut unit = text[offset..].trim().to_uppercase().replace('I', "");
    if unit.is_empty() {
        return checked_bytes(size, text);
    }
    if !unit.ends_with('B') {
        unit.push('B');
    }
    let Some(index) = SUFFIX.iter().position(|&r| r == unit) else {
        stdlib_warning(
            "to_bytes",
            format!(
                "unknown unit {:?} in {:?}, expected B, KB, MB, GB, TB, PB, EB, ZB or YB",
                text[offset..].trim(),
                text
            ),
        );
        return 0;
    };
    checked_bytes(size * UNIT.powi(index as i32), text)
}

/// Truncates `bytes` to `i64`, or warns and returns 0 when it is outside the `i64` range: the
/// `as` cast would otherwise saturate silently. `2^63` is exact in f64, so `>=` is the bound.
fn checked_bytes(bytes: f64, text: &str) -> i64 {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0; // 2^63
    if bytes.is_nan() || bytes >= LIMIT || bytes < -LIMIT {
        stdlib_warning("to_bytes", format!("size {:?} is out of range", text));
        return 0;
    }
    bytes as i64
}

/// Length of the leading decimal number in `bs`: `[+-]digits[.digits][(e|E)[+-]digits]`. The
/// exponent is taken only when digits follow it, so `1EB` is 1 exabyte, not a bad exponent.
fn number_prefix_len(bs: &[u8]) -> usize {
    let digits = |mut i: usize| {
        while i < bs.len() && bs[i].is_ascii_digit() {
            i += 1;
        }
        i
    };
    let mut i = 0;
    if i < bs.len() && (bs[i] == b'+' || bs[i] == b'-') {
        i += 1;
    }
    i = digits(i);
    if i < bs.len() && bs[i] == b'.' {
        i = digits(i + 1);
    }
    if i < bs.len() && (bs[i] == b'e' || bs[i] == b'E') {
        let mut j = i + 1;
        if j < bs.len() && (bs[j] == b'+' || bs[j] == b'-') {
            j += 1;
        }
        let end = digits(j);
        if end > j {
            i = end;
        }
    }
    i
}

pub(crate) fn hex2rgb(text: &str) -> IntMap<Int> {
    let result: IntMap<Int> = IntMap::default();
    // convert hex str to decimal
    let hex_text = text.trim_start_matches("#");
    if !hex_text.bytes().all(|b| b.is_ascii_hexdigit()) {
        stdlib_warning("hex2rgb", format!("invalid hex color {:?}", text));
        return result;
    }
    // #rgb / #rgba shorthand: repeat each digit once; #rrggbb / #rrggbbaa as is; alpha is ignored
    let hex_text = match hex_text.len() {
        3 | 4 => hex_text.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 | 8 => hex_text.to_string(),
        _ => {
            stdlib_warning(
                "hex2rgb",
                format!(
                    "invalid hex color {:?}, expected 3, 4, 6 or 8 hex digits",
                    text
                ),
            );
            return result;
        }
    };
    for (i, key) in (1..=3).enumerate() {
        let value = i64::from_str_radix(&hex_text[i * 2..i * 2 + 2], 16).unwrap_or(0);
        result.insert(key, value);
    }
    result
}

pub fn rgb2hex(red: i64, green: i64, blue: i64) -> String {
    let red = red.clamp(0, 255);
    let green = green.clamp(0, 255);
    let blue = blue.clamp(0, 255);
    format!("#{:02X}{:02X}{:02X}", red, green, blue)
}

/// eval context with https://lib.rs/crates/evalexpr
pub(crate) fn eval_int_context<'a>(formula: &str, context: &StrMap<'a, Int>) -> Float {
    use evalexpr::*;
    let mut eval_context = HashMapContext::<DefaultNumericTypes>::new();
    context.iter(|map| {
        for (key, value) in map {
            let value: f64 = *value as f64;
            eval_context
                .set_value(key.to_string(), Value::Float(value))
                .unwrap();
        }
    });
    run_eval(formula, &mut eval_context).map_or(0.0, |result| value_to_float(&result))
}

pub(crate) fn eval_float_context<'a>(formula: &str, context: &StrMap<'a, Float>) -> Float {
    use evalexpr::*;
    let mut eval_context = HashMapContext::<DefaultNumericTypes>::new();
    context.iter(|map| {
        for (key, value) in map {
            eval_context
                .set_value(key.to_string(), Value::Float(*value))
                .unwrap();
        }
    });
    run_eval(formula, &mut eval_context).map_or(0.0, |result| value_to_float(&result))
}
pub(crate) fn eval_context<'a>(formula: &str, context: &StrMap<'a, Str<'a>>) -> Float {
    use evalexpr::*;
    let mut eval_context = HashMapContext::<DefaultNumericTypes>::new();
    context.iter(|map| {
        for (key, value) in map {
            // Numeric text (awk rules) is a number, and a missing value (empty or blank text, or
            // the `--null` text) is 0 as an unset awk variable, so an empty CSV cell does not
            // turn `a + b` into a type error; anything else stays a string, so `name == "Leo"`
            // works and `name + 1` is an error instead of a silent 0.
            let value = value.with_bytes(|bs| {
                if let Some(n) = looks_numeric(bs) {
                    Value::Float(n)
                } else if is_missing_eval_value(bs) {
                    Value::Float(0.0)
                } else {
                    Value::String(String::from_utf8_lossy(bs).into_owned())
                }
            });
            eval_context.set_value(key.to_string(), value).unwrap();
        }
    });
    run_eval(formula, &mut eval_context).map_or(0.0, |result| value_to_float(&result))
}

/// A context value of `eval` that is missing: empty or blank text, or the `--null` text.
fn is_missing_eval_value(bs: &[u8]) -> bool {
    bs.iter().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c'))
        || crate::runtime::str_escape::is_null(bs)
}

pub fn eval(formula: &str) -> Float {
    use evalexpr::*;
    let mut eval_context = HashMapContext::<DefaultNumericTypes>::new();
    run_eval(formula, &mut eval_context).map_or(0.0, |result| value_to_float(&result))
}

/// Evaluates `formula`, warning (once) and returning `None` if it is malformed.
fn run_eval(
    formula: &str,
    context: &mut evalexpr::HashMapContext<evalexpr::DefaultNumericTypes>,
) -> Option<evalexpr::Value<evalexpr::DefaultNumericTypes>> {
    let result = evalexpr::build_operator_tree::<evalexpr::DefaultNumericTypes>(formula)
        .and_then(|mut tree| {
            float_int_literals_in_division_and_equality(&mut tree, context);
            tree.eval_with_context_mut(context)
        });
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            crate::runtime::stdlib_warning("eval", format!("{:?}: {}", formula, e));
            None
        }
    }
}

/// Makes integer literals behave as awk numbers (floats), as context variables do, where
/// evalexpr's integer semantics would give a different result. Children are rewritten first, so
/// an equality sees the float result of a division below it (`10 / 5 == 2`).
///
/// - `/`: evalexpr divides two integers with integer division (`7 / 2` is `3`), while `x / 2`
///   with a context variable `x = 7` is `3.5`. The integer literals of both operands are turned
///   into floats, so `7 / 2` and `len(s) / 2` are float divisions. `%` is left alone: integer
///   and float remainders have the same value.
/// - `==`/`!=`: evalexpr never treats `Int(1)` and `Float(1.0)` as equal, so `x == 1` would
///   always be false. When one side is a float expression (a float variable or literal, or
///   arithmetic over one), integer literals on the other side are turned into floats.
///   Integer-only expressions (`len(s) == 3`) are kept.
fn float_int_literals_in_division_and_equality(
    node: &mut evalexpr::Node<DefaultNumericTypes>,
    context: &evalexpr::HashMapContext<DefaultNumericTypes>,
) {
    use evalexpr::Operator;
    for child in node.children_mut() {
        float_int_literals_in_division_and_equality(child, context);
    }
    if matches!(node.operator(), Operator::Div) {
        node.children_mut().iter_mut().for_each(float_int_literals);
    } else if matches!(node.operator(), Operator::Eq | Operator::Neq) {
        if let [lhs, rhs] = node.children_mut().as_mut_slice() {
            if is_float_expr(lhs, context) {
                float_int_literals(rhs);
            } else if is_float_expr(rhs, context) {
                float_int_literals(lhs);
            }
        }
    }
}

/// Whether `node` is known to evaluate to a float: evalexpr arithmetic yields a float as soon
/// as one operand is a float (and `^` always does).
fn is_float_expr(
    node: &evalexpr::Node<DefaultNumericTypes>,
    context: &evalexpr::HashMapContext<DefaultNumericTypes>,
) -> bool {
    use evalexpr::{Context, Operator};
    match node.operator() {
        Operator::Const { value } => matches!(value, Value::Float(_)),
        Operator::VariableIdentifierRead { identifier } => {
            matches!(context.get_value(identifier), Some(Value::Float(_)))
        }
        Operator::Exp => true,
        Operator::RootNode
        | Operator::Neg
        | Operator::Add
        | Operator::Sub
        | Operator::Mul
        | Operator::Div
        | Operator::Mod => node.children().iter().any(|c| is_float_expr(c, context)),
        _ => false,
    }
}

/// Turns the integer literals of an arithmetic expression (`1`, `-1`, `(2 * 3)`) into floats,
/// leaving function arguments and non-arithmetic operands alone.
fn float_int_literals(node: &mut evalexpr::Node<DefaultNumericTypes>) {
    use evalexpr::Operator;
    match node.operator_mut() {
        Operator::Const { value } => {
            if let Value::Int(n) = *value {
                *value = Value::Float(n as Float);
            }
        }
        Operator::RootNode
        | Operator::Neg
        | Operator::Add
        | Operator::Sub
        | Operator::Mul
        | Operator::Div
        | Operator::Mod
        | Operator::Exp => node.children_mut().iter_mut().for_each(float_int_literals),
        _ => {}
    }
}

fn value_to_float(value: &Value<DefaultNumericTypes>) -> Float {
    if let Ok(value) = value.as_float() {
        value
    } else if let Ok(value) = value.as_int() {
        value as f64
    } else if let Ok(value) = value.as_boolean() {
        if value { 1f64 } else { 0f64 }
    } else {
        0f64
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bucket_half_open_intervals() {
        use super::bucket;
        let edges = [0.0, 10.0, 20.0, 30.0];
        assert_eq!(bucket(5.0, &edges), 1);
        assert_eq!(bucket(15.0, &edges), 2);
        assert_eq!(bucket(50.0, &edges), 0);
        assert_eq!(bucket(0.0, &edges), 1);
        assert_eq!(bucket(10.0, &edges), 2);
        assert_eq!(bucket(30.0, &edges), 0);
        assert_eq!(bucket(-0.1, &edges), 0);
        assert_eq!(bucket(f64::NAN, &edges), 0);
        assert_eq!(bucket(f64::INFINITY, &[0.0, f64::INFINITY]), 0);
        assert_eq!(bucket(1e300, &[0.0, f64::INFINITY]), 1);
    }

    use super::*;

    #[test]
    fn test_flags() {
        let m = flags(" {vip, top20,,} ");
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(&Str::from("vip")), 1);
        assert_eq!(m.get(&Str::from("top20")), 1);
        assert_eq!(flags("{好,a}").get(&Str::from("好")), 1);
        assert_eq!(flags("{a,好").len(), 0);
        assert_eq!(flags("x{a}").len(), 0);
        assert_eq!(flags("{}").len(), 0);
    }

    #[test]
    fn pick_numbers() {
        assert_eq!(pick_float(&[1234567.81, 1234567.89], false), 1234567.81);
        assert_eq!(pick_float(&[1234567.81, 1234567.89], true), 1234567.89);
        assert_eq!(pick_float(&[3.0, -1.5, 2.0], false), -1.5);
        // ties keep the earliest item (-0 and 0 are equal)
        assert!(pick_float(&[-0.0, 0.0], true).is_sign_negative());
        assert!(pick_float(&[0.0, -0.0], false).is_sign_positive());
        // a NaN gives way to any other item, wherever it is
        assert_eq!(pick_float(&[f64::NAN, 1.0], true), 1.0);
        assert_eq!(pick_float(&[1.0, f64::NAN], true), 1.0);
        assert_eq!(pick_float(&[2.0, f64::NAN, 1.0], false), 1.0);
        assert!(pick_float(&[f64::NAN, f64::NAN], false).is_nan());
        assert_eq!(pick_float(&[f64::INFINITY, 5.0], true), f64::INFINITY);
        // integers past 2^53 stay exact
        assert_eq!(pick_int(&[9007199254740993, 9007199254740992], true), 9007199254740993);
        assert_eq!(pick_int(&[3, -7, 5], false), -7);
        assert_eq!(pick_int(&[Int::MIN, Int::MAX], true), Int::MAX);
    }

    #[test]
    fn test_min_max() {
        // numbers
        assert_eq!(min(&["2", "1"]), "1");
        assert_eq!(max(&["2", "10"]), "10");
        assert_eq!(min(&["2", "1", "1"]), "1");
        assert_eq!(min(&["1", "1", "2"]), "1");
        assert_eq!(max(&["1", "2", "2"]), "2");
        assert_eq!(max(&["3", "3", "1"]), "3");
        assert_eq!(min(&["-1.5", "0", "2"]), "-1.5");
        // any number of items
        assert_eq!(min(&["4", "2", "8", "1", "5"]), "1");
        assert_eq!(max(&["4", "2", "8", "1", "5"]), "8");
        assert_eq!(max(&["7"]), "7");
        // a NaN is skipped, as by `pick_float` (B4): only the result when every item is one, then
        // the last; `-0` and `0` are a tie, so the earliest stays
        assert_eq!(max(&["+nan", "1"]), "1");
        assert_eq!(max(&["1", "+nan"]), "1");
        assert_eq!(min(&["-nan", "1"]), "1");
        assert_eq!(min(&["1", "-nan"]), "1");
        assert_eq!(max(&["-nan", "+nan", "3", "-nan", "5", "+nan"]), "5");
        assert_eq!(min(&["2", "+nan", "-nan", "1"]), "1");
        assert_eq!(max(&["+nan", "-inf"]), "-inf");
        assert_eq!(min(&["-nan", "+inf"]), "+inf");
        assert_eq!(max(&["+nan", "-nan"]), "-nan");
        assert_eq!(min(&["-nan", "+nan"]), "+nan");
        assert_eq!(max(&["-0", "0"]), "-0");
        assert_eq!(min(&["0", "-0"]), "0");
        // the same values as numbers give the same item
        for (strs, nums) in [
            (&["+nan", "1"][..], &[f64::NAN, 1.0][..]),
            (&["-nan", "1"], &[-f64::NAN, 1.0]),
            (&["2", "+nan", "-nan", "1"], &[2.0, f64::NAN, -f64::NAN, 1.0]),
            (&["-0", "0"], &[-0.0, 0.0]),
            (&["0", "-0"], &[0.0, -0.0]),
        ] {
            for (pick_str, is_max) in [(min as fn(&[&str]) -> String, false), (max, true)] {
                let picked = pick_str(strs);
                let i = strs.iter().position(|s| *s == picked).unwrap();
                let num = pick_float(nums, is_max);
                assert_eq!(num.to_bits(), nums[i].to_bits(), "{strs:?} max={is_max}");
            }
        }
        // strnum rules: blanks, hex, signed inf/nan; a bare inf/nan is a string
        assert_eq!(max(&[" 5", "10"]), "10");
        assert_eq!(max(&["5", "10", "0x20"]), "0x20");
        assert_eq!(min(&["inf", "10", "9"]), "10");
        assert_eq!(max(&["+inf", "5"]), "+inf");
        assert_eq!(min(&["-inf", "5"]), "-inf");
        assert_eq!(min(&[]), "");
        // ties keep the earliest item
        assert_eq!(min(&["1.0", "1"]), "1.0");
        assert_eq!(max(&["1", "1.0", "0"]), "1");
        // strings
        assert_eq!(max(&["a", "b"]), "b");
        assert_eq!(min(&["b", "a"]), "a");
        assert_eq!(min(&["b", "c", "a"]), "a");
        assert_eq!(max(&["b", "c", "a"]), "c");
        assert_eq!(min(&["b", "b", "a"]), "a");
        assert_eq!(max(&["A", "B", "c", "d", "e"]), "e");
        // an empty string is an item like any other
        assert_eq!(min(&["b", "a", ""]), "");
        assert_eq!(max(&["", "", ""]), "");
        // mixed numbers and strings compare as strings, over all the items
        assert_eq!(min(&["10", "9", "x"]), "10");
        assert_eq!(max(&["10", "9", "x"]), "x");
        assert_eq!(min(&["10", "9", "x", "2"]), "10");
        assert_eq!(max(&["10", "9", "x", "2"]), "x");
    }

    #[test]
    fn test_mkbool() {
        assert_eq!(mkbool("true"), 1);
        assert_eq!(mkbool("True"), 1);
        assert_eq!(mkbool(" 0 "), 0);
        assert_eq!(mkbool("0.0"), 0);
        assert_eq!(mkbool("yes"), 1);
        assert_eq!(mkbool(""), 0);
        assert_eq!(mkbool("✓"), 1);
        assert_eq!(mkbool("𐄂"), 0);
        for no in ["off", "n", "F", "-0", "0.000", " 0x0 ", "No"] {
            assert_eq!(mkbool(no), 0, "{no}");
        }
        for yes in ["on", "t", "2", "abc", "0o0", "0b0"] {
            assert_eq!(mkbool(yes), 1, "{yes}");
        }
    }

    #[test]
    fn test_uuid() {
        println!("{}", uuid("v7"));
    }

    #[test]
    fn test_uuid_extract_timestamp() {
        // UUID v7 and v1, with and without hyphens
        assert_eq!(
            uuid_extract_timestamp("01a1cdc8-83b3-70d6-8c17-c61c18edc85f", 0),
            1794453832
        );
        assert_eq!(
            uuid_extract_timestamp("01a1cdc883b370d68c17c61c18edc85f", 0),
            1794453832
        );
        assert_eq!(
            uuid_extract_timestamp("c232ab00-9414-11ec-b3c8-9f6bdeced846", 0),
            1645557742
        );
        // ULID, TSID (case-insensitive) and Snowflake IDs
        assert_eq!(
            uuid_extract_timestamp("01ARZ3NDEKTSV4RRFFQ69G5FAV", 0),
            1469922850
        );
        let ms = 1_700_000_000_123_i64;
        let tsid = tsid::TSID::from(((ms - TSID_EPOCH_MS) as u64) << 22 | 12345).to_string();
        assert_eq!(uuid_extract_timestamp(&tsid, 0), 1_700_000_000);
        assert_eq!(
            uuid_extract_timestamp(&tsid.to_lowercase(), 0),
            1_700_000_000
        );
        assert_eq!(
            uuid_extract_timestamp(&((ms << 22) | 7).to_string(), 0),
            1_700_000_000
        );
        // X/Twitter Snowflake IDs count from 2010-11-04
        assert_eq!(
            uuid_extract_timestamp("1541815603606036480", 1288834974657),
            1656432460
        );
        let now = uuid_extract_timestamp(&snowflake(3).to_string(), 0);
        assert!((now - crate::runtime::date_time::systime_ms() / 1000).abs() <= 1);
        // not time-based
        assert_eq!(
            uuid_extract_timestamp("550e8400-e29b-41d4-a716-446655440000", 0),
            -1
        );
        assert_eq!(uuid_extract_timestamp("hello", 0), -1);
        assert_eq!(uuid_extract_timestamp("", 0), -1);
        // plain numbers are too short for Snowflake IDs, or too long for an i64
        for n in ["0", "1", "42", "1700000000", "12345678901234", "12345678901234567890"] {
            assert_eq!(uuid_extract_timestamp(n, 0), -1, "{n}");
        }
        assert_eq!(
            uuid_extract_timestamp("100000000000000", 0),
            (100_000_000_000_000_i64 >> 22) / 1000
        );
    }

    #[test]
    fn test_tsid() {
        println!("{}", tsid());
    }

    #[test]
    fn test_seq() {
        let values = |start, step, end| {
            let arr = seq(start, step, end).unwrap();
            (1..=arr.len() as Int)
                .map(|i| arr.get(&i))
                .collect::<Vec<Float>>()
        };
        assert_eq!(values(1.0, 1.0, 5.0), vec![1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(values(3.0, -1.0, 1.0), vec![3.0, 2.0, 1.0]);
        assert_eq!(values(1.0, -0.5, 0.0), vec![1.0, 0.5, 0.0]);
        assert!(values(1.0, 1.0, 0.0).is_empty());
        assert!(values(1.0, -1.0, 2.0).is_empty());
        assert!(seq(1.0, 0.0, 1.0).is_err());
        assert!(seq(1.0, Float::NAN, 1.0).is_err());
    }

    #[test]
    fn test_awk_strtonum() {
        let n = |s: &str| awk_strtonum(s.as_bytes(), false);
        assert_eq!(n("0x1F"), 31.0);
        assert_eq!(n("0X1f"), 31.0);
        assert_eq!(n("0x1Fzz"), 31.0);
        assert_eq!(n("0x"), 0.0);
        assert_eq!(n("017"), 15.0);
        assert_eq!(n("0017"), 15.0);
        assert_eq!(n("017abc"), 15.0);
        assert_eq!(n("018"), 18.0);
        assert_eq!(n("0179"), 179.0);
        assert_eq!(n("017.5"), 17.5);
        assert_eq!(n("017e1"), 170.0);
        assert_eq!(n("00"), 0.0);
        assert_eq!(n("08"), 8.0);
        assert_eq!(n(" 017"), 17.0);
        assert_eq!(n("+017"), 17.0);
        assert_eq!(n("-017"), -17.0);
        assert_eq!(n("12abc"), 12.0);
        assert_eq!(n("abc"), 0.0);
        assert_eq!(n(""), 0.0);
        // A sign or leading blanks before `0x` make it decimal (0), as in gawk; not for a strnum.
        assert_eq!(n("-0x10"), 0.0);
        assert_eq!(n("+0x10"), 0.0);
        assert_eq!(n(" 0x10"), 0.0);
        assert_eq!(n(" -0x10 "), 0.0);
        assert_eq!(n("-0x"), 0.0);
        assert_eq!(n("0x10 "), 16.0);
        assert_eq!(awk_strtonum(b" -0x10 ", true), -16.0);
        assert_eq!(awk_strtonum(b"-0x10", true), -16.0);
        assert_eq!(awk_strtonum(b"-0x1g", true), -1.0);
        // A strnum that looks like a number is that number; other strnums follow the rules above.
        assert_eq!(awk_strtonum(b"017", true), 17.0);
        // Hexadecimal input is a number too (as everywhere in zawk).
        assert_eq!(awk_strtonum(b" 0x11 ", true), 17.0);
        assert_eq!(awk_strtonum(b"0x11", true), 17.0);
        assert_eq!(awk_strtonum(b"017abc", true), 15.0);
        // Binary and octal prefixes (zawk extension).
        assert_eq!(n("0b101010"), 42.0);
        assert_eq!(n("0B11"), 3.0);
        assert_eq!(n("0b12"), 1.0);
        assert_eq!(n("0b"), 0.0);
        assert_eq!(n("0o52"), 42.0);
        assert_eq!(n("0O17"), 15.0);
        assert_eq!(n("0o78"), 7.0);
        assert_eq!(n("0o"), 0.0);
        assert_eq!(n("-0b1"), 0.0);
        assert_eq!(n(" 0o17"), 0.0);
        assert_eq!(awk_strtonum(b"-0b101", true), -5.0);
        assert_eq!(awk_strtonum(b" 0o17 ", true), 15.0);
        assert_eq!(n(&format!("0b1{}", "0".repeat(70))), 2f64.powi(70));
        // Thousands separators in decimal numbers.
        assert_eq!(n("1,234.5"), 1234.5);
        assert_eq!(n("1_234.5"), 1234.5);
        assert_eq!(n("-1,234,567"), -1234567.0);
        assert_eq!(n(" +12_345e1"), 123450.0);
        assert_eq!(n("1,234abc"), 1234.0);
        assert_eq!(awk_strtonum(b"1,234", true), 1234.0);
        // Not grouped by three, or mixed separators: parsing stops at the separator as before.
        assert_eq!(n("1,2"), 1.0);
        assert_eq!(n("1,2345"), 1.0);
        assert_eq!(n("1234,567"), 1234.0);
        assert_eq!(n("1,234_567"), 1.0);
        assert_eq!(n("1,234,"), 1.0);
        assert_eq!(n(",234"), 0.0);
        assert_eq!(n("0,123"), 0.0);
    }

    #[test]
    fn test_shlex() {
        let text = "echo hello world";
        let args = shlex(text);
        println!("{:?}", args);
    }

    #[test]
    fn test_isint() {
        assert!(is_str_int("11"));
        assert!(is_str_int("0x11"));
        assert!(is_str_int("-0X1f"));
        assert!(!is_str_int("0x-5"));
        assert!(!is_str_int("0x"));
        assert!(is_str_int("-0x8000000000000000"));
        assert!(is_str_int("0x7fffffffffffffff"));
        assert!(is_str_int("+0x7fffffffffffffff"));
        assert!(!is_str_int("0x8000000000000000"));
        assert!(!is_str_int("-0x8000000000000001"));
        assert!(!is_str_int("0xffffffffffffffff"));
        assert!(!is_str_int("-0x10000000000000000"));
        assert!(!is_str_int("0b11"));
        assert!(!is_str_int("11.1"));
    }

    #[test]
    fn test_isnum() {
        assert!(is_str_num("11.01"));
        assert!(is_str_num("0x11"));
        assert!(!is_str_num("0x"));
        assert!(!is_str_num("0o17"));
        assert!(!is_str_num("u11.1"));
        assert!(is_str_num(" 1e5 "));
        assert!(is_str_num("-inf"));
        assert!(is_str_num("+nan"));
        assert!(!is_str_num("inf"));
        assert!(!is_str_num("nan"));
        assert!(!is_str_num("infinity"));
        assert!(!is_str_num(""));
    }

    #[test]
    fn test_snowflake() {
        // ids that share the same 10 machine/node bits share one generator, so they never collide
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2000 {
            for machine_id in [7, 7 + 1024, 7 - 1024] {
                assert!(seen.insert(snowflake(machine_id)));
            }
        }
    }

    #[test]
    fn test_semver() {
        let map = semver("1.2.3-beta1");
        println!("{:?}", map);
    }

    #[test]
    fn test_machine_node() {
        let machine_id = 64;
        let new_machine_id = machine_id >> 5;
        let new_node_id = machine_id & (32 - 1);
        println!("{} {}", new_machine_id, new_node_id);
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(110.0), "110 B");
        assert_eq!(format_bytes(0.0), "0 B");
        assert_eq!(format_bytes(1024.0), "1 KB");
        assert_eq!(format_bytes(1536.0), "1.5 KB");
        assert_eq!(format_bytes(-2048.0), "-2 KB");
        assert_eq!(format_bytes(-100.0), "-100 B");
        assert_eq!(format_bytes(1e30), "827180.6 YB");
        assert_eq!(format_bytes(1048575.0), "1 MB");
    }

    #[test]
    fn test_to_bytes() {
        assert_eq!(to_bytes("123"), 123);
        assert_eq!(to_bytes("111 B"), 111);
        assert_eq!(to_bytes("123 kb"), 123 * 1024);
        assert_eq!(to_bytes("1.5GB"), 1610612736);
        assert_eq!(to_bytes("1.5 GB"), 1610612736);
        assert_eq!(to_bytes(" 2 MiB "), 2 * 1024 * 1024);
        assert_eq!(to_bytes("3k"), 3 * 1024);
        assert_eq!(to_bytes("0.5KB"), 512);
        assert_eq!(to_bytes("abc"), 0);
        assert_eq!(to_bytes(""), 0);
        assert_eq!(to_bytes("1e3KB"), 1000 * 1024);
        assert_eq!(to_bytes("1e3"), 1000);
        assert_eq!(to_bytes("2.5E-1KB"), 256);
        assert_eq!(to_bytes("1EB"), 1 << 60);
        assert_eq!(to_bytes("-2 KB"), -2048);
        assert_eq!(to_bytes("5 apples"), 0);
        assert_eq!(to_bytes("1XB"), 0);
        assert_eq!(to_bytes("1e"), 1 << 60); // `e` alone is the exabyte unit, like `k`
        assert_eq!(to_bytes("."), 0);
        // out of the i64 range: 0 with a warning, not a saturated i64::MAX/MIN
        assert_eq!(to_bytes("1YB"), 0);
        assert_eq!(to_bytes("1ZB"), 0);
        assert_eq!(to_bytes("8EB"), 0);
        assert_eq!(to_bytes("-9EB"), 0);
        assert_eq!(to_bytes("999999999999999999999999"), 0);
        assert_eq!(to_bytes("1e400"), 0);
        assert_eq!(to_bytes("-8EB"), i64::MIN);
        assert_eq!(to_bytes("7.5EB"), 15 << 59);
        assert_eq!(to_bytes("9223372036854774784"), 9223372036854774784);
    }

    #[test]
    fn test_parse_array() {
        let text = "[0 1 'two' 3]";
        let array = parse_array(text);
        assert_eq!(array.len(), 4);
        assert_eq!(array.get(&3).as_str(), "two");
    }

    #[test]
    fn test_parse_array_signs_escapes_nested() {
        let items = |m: IntMap<Str>| {
            (1..=m.len() as i64)
                .map(|i| m.get(&i).as_str().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            items(parse_array(r#"[-1, -2.5, "x\"y", [2,3], 1e-3, +4]"#)),
            vec!["-1", "-2.5", "x\"y", "[2,3]", "1e-3", "+4"]
        );
        assert_eq!(
            items(parse_array(r#"['it\'s', "a,b", "", (1, [2]), {"k": "]"}]"#)),
            vec!["it's", "a,b", "", "(1, [2])", r#"{"k": "]"}"#]
        );
        assert_eq!(parse_array("[]").len(), 0);
        assert_eq!(items(tuple(r#"(-1, "a")"#)), vec!["-1", "a"]);
        assert_eq!(items(tuple("(1, (2, 3))")), vec!["1", "(2, 3)"]);
        // malformed input keeps what was parsed before the error
        assert_eq!(items(parse_array(r#"[1, "abc"#)), vec!["1", "abc"]);
        assert_eq!(items(parse_array("[1, [2, 3]")), vec!["1", "[2, 3]"]);
    }

    #[test]
    fn test_hex2rgb() {
        let rgb_of = |text: &str| {
            let rgb = hex2rgb(text);
            (1..=3).map(|i| rgb.get(&i)).collect::<Vec<_>>()
        };
        assert_eq!(rgb_of("#FFaa55"), vec![255, 170, 85]);
        assert_eq!(rgb_of("#fff"), vec![255, 255, 255]);
        assert_eq!(rgb_of("f0a"), vec![255, 0, 170]);
        assert_eq!(rgb_of("#f0a8"), vec![255, 0, 170]);
        assert_eq!(rgb_of("#FF000080"), vec![255, 0, 0]);
        assert_eq!(hex2rgb("#FFaa5").len(), 0);
        assert_eq!(hex2rgb("#").len(), 0);
        assert_eq!(hex2rgb("#FFaa5566a").len(), 0);
    }

    #[test]
    fn test_uniq() {
        let arr: IntMap<Str> = IntMap::default();
        for (i, v) in ["b", "10", "a", "b", "9", "10"].iter().enumerate() {
            arr.insert(i as Int + 1, Str::from(*v));
        }
        let values = |how: &str| {
            let u = uniq(&arr, how);
            (1..=u.len() as Int)
                .map(|i| u.get(&i).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(values(""), ["9", "10", "a", "b"]);
        assert_eq!(values("asc"), ["9", "10", "a", "b"]);
        assert_eq!(values("desc"), ["b", "a", "10", "9"]);
        assert_eq!(values("keep"), ["b", "10", "a", "9"]);
    }

    #[test]
    fn test_uniq_numbers() {
        let ints: IntMap<Int> = IntMap::default();
        for (i, v) in [3, 1, 3, 10, 1].iter().enumerate() {
            ints.insert(i as Int + 1, *v);
        }
        let ivals = |how: &str| {
            let u = uniq(&ints, how);
            (1..=u.len() as Int).map(|i| u.get(&i)).collect::<Vec<_>>()
        };
        assert_eq!(ivals(""), [1, 3, 10]);
        assert_eq!(ivals("desc"), [10, 3, 1]);
        assert_eq!(ivals("keep"), [3, 1, 10]);

        let floats: IntMap<Float> = IntMap::default();
        for (i, v) in [2.5, -0.0, 0.0, 2.5, -1.0].iter().enumerate() {
            floats.insert(i as Int + 1, *v);
        }
        let u = uniq(&floats, "keep");
        let fvals: Vec<Float> = (1..=u.len() as Int).map(|i| u.get(&i)).collect();
        assert_eq!(fvals, [2.5, -0.0, -1.0]);
        let u = uniq(&floats, "");
        let fvals: Vec<Float> = (1..=u.len() as Int).map(|i| u.get(&i)).collect();
        assert_eq!(fvals, [-1.0, -0.0, 2.5]);
    }
    #[test]
    fn test_map_int_float_join_uses_convfmt() {
        let floats: IntMap<Float> = IntMap::default();
        for (i, v) in [0.1 + 0.2, 1.0 / 3.0, 3.0, 1234567.5, -0.0].iter().enumerate() {
            floats.insert(i as Int + 1, *v);
        }
        assert_eq!(map_int_float_join(&floats, ","), "0.3,0.333333,3,1.23457e+06,0");
    }
    #[test]
    fn test_rgb2hex() {
        let red = 255;
        let green = 170;
        let blue = 85;
        let hex = rgb2hex(red, green, blue);
        println!("{}", hex);
    }

    #[test]
    fn test_eval_context_result_conversion() {
        let ints: StrMap<Int> = StrMap::default();
        ints.insert(Str::from("x"), 1);
        let floats: StrMap<Float> = StrMap::default();
        floats.insert(Str::from("x"), 1.0);
        let strings: StrMap<Str> = StrMap::default();
        strings.insert(Str::from("x"), Str::from("1"));

        for (formula, expected) in [
            ("x > 0", 1.0),
            ("x < 0", 0.0),
            ("x == 1.0", 1.0),
            ("x == 2.0", 0.0),
            ("x == 1", 1.0),
            ("1 == x", 1.0),
            ("x != 1", 0.0),
            ("x == 2", 0.0),
            ("x * 3 == 3", 1.0),
            ("-x == -1", 1.0),
            ("x == (2 - 1)", 1.0),
            ("x / 2 == 0.5", 1.0),
            ("x + 2", 3.0),
            ("2 + 3", 5.0),
            ("2.5 + 0.25", 2.75),
            (r#""text""#, 0.0),
        ] {
            assert_eq!(eval_int_context(formula, &ints), expected, "int: {formula}");
            assert_eq!(
                eval_float_context(formula, &floats),
                expected,
                "float: {formula}"
            );
            assert_eq!(
                eval_context(formula, &strings),
                expected,
                "string: {formula}"
            );
        }
        assert_eq!(eval("1 > 0"), 1.0);
        assert_eq!(eval("1 < 0"), 0.0);
        assert_eq!(eval("1 == 1"), 1.0);
        assert_eq!(eval("7 / 2"), 3.5);
    }

    #[test]
    fn test_eval_division_of_integer_literals_is_float() {
        assert_eq!(eval("10 / 4"), 2.5);
        assert_eq!(eval("-7 / 2"), -3.5);
        assert_eq!(eval("(5 + 2) / 2"), 3.5);
        assert_eq!(eval("1 / 2 * 4"), 2.0);
        assert_eq!(eval("1 / 3 * 3"), 1.0);
        assert_eq!(eval("floor(7 / 2)"), 3.0);
        assert_eq!(eval(r#"len("abc") / 2"#), 1.5);
        // the float result of a division still equals an integer literal
        assert_eq!(eval("10 / 5 == 2"), 1.0);
        assert_eq!(eval("2 == 10 / 5"), 1.0);
        assert_eq!(eval("7 / 2 == 3"), 0.0);
        assert_eq!(eval(r#"len("abcd") / 2 == 2"#), 1.0);
        // `%` keeps integer semantics, its value is the same as with floats
        assert_eq!(eval("7 % 2"), 1.0);
        assert_eq!(eval("-7 % 2"), -1.0);
        // integer-only equality is unchanged
        assert_eq!(eval(r#"len("abc") == 3"#), 1.0);

        // a formula has the same value with literals and with context variables
        let ints: StrMap<Int> = StrMap::default();
        ints.insert(Str::from("x"), 10);
        ints.insert(Str::from("y"), 4);
        let floats: StrMap<Float> = StrMap::default();
        floats.insert(Str::from("x"), 10.0);
        floats.insert(Str::from("y"), 4.0);
        let strings: StrMap<Str> = StrMap::default();
        strings.insert(Str::from("x"), Str::from("10"));
        strings.insert(Str::from("y"), Str::from("4"));
        for (literal, variable) in [
            ("10 / 4", "x / 4"),
            ("10 / 4", "x / y"),
            ("10 / 4", "10 / y"),
            ("1 / 3 * 3", "1 / 3 * 3 + x - x"),
            ("10 / 4 * 4 == 10", "x / 4 * 4 == x"),
        ] {
            let expected = eval(literal);
            assert_eq!(eval_int_context(variable, &ints), expected, "int: {variable}");
            assert_eq!(eval_float_context(variable, &floats), expected, "float: {variable}");
            assert_eq!(eval_context(variable, &strings), expected, "string: {variable}");
        }
    }

    #[test]
    fn test_eval_context_strings_and_int_only_equality() {
        let strings: StrMap<Str> = StrMap::default();
        strings.insert(Str::from("name"), Str::from("Leo"));
        strings.insert(Str::from("age"), Str::from(" 24 "));
        strings.insert(Str::from("hex"), Str::from("0x10"));
        assert_eq!(eval_context(r#"name == "Leo""#, &strings), 1.0);
        assert_eq!(eval_context(r#"name != "Leo""#, &strings), 0.0);
        assert_eq!(eval_context("age == 24", &strings), 1.0);
        assert_eq!(eval_context("hex == 16", &strings), 1.0);
        // integer-only sides keep evalexpr's int semantics
        assert_eq!(eval_context("len(name) == 3", &strings), 1.0);
        assert_eq!(eval_context(r#"len(name) == 3 && name == "Leo""#, &strings), 1.0);
        // a non-numeric string in arithmetic is an error (warning, result 0), not a silent 0
        assert_eq!(eval_context("name + 1", &strings), 0.0);
        assert_eq!(eval_context("age + 1", &strings), 25.0);
    }

    #[test]
    fn test_eval_context_missing_values_are_zero() {
        let strings: StrMap<Str> = StrMap::default();
        strings.insert(Str::from("a"), Str::from("5"));
        strings.insert(Str::from("b"), Str::from(""));
        strings.insert(Str::from("c"), Str::from("  "));
        assert_eq!(eval_context("a + b", &strings), 5.0);
        assert_eq!(eval_context("a + c", &strings), 5.0);
        assert_eq!(eval_context("b == 0", &strings), 1.0);
        assert_eq!(eval_context("a * b", &strings), 0.0);
    }
}
