//! This module implements printf in awk.
//!
//! Format strings follow C's printf: `%[flags][width][.precision][length]conversion`, with `*`
//! widths and precisions taken from the arguments. Numeric conversions are formatted with the C
//! library's `snprintf` (with a format we build, so it is always well-formed); `%s` and `%c` are
//! formatted here, counting UTF-8 characters for widths and precisions, as gawk does.
//!
//! The `'` flag groups the integer digits of decimal conversions in thousands with `,` (as gawk
//! does in an English locale, but independently of the locale), and the `_` flag (a zawk
//! extension) groups them with `_`. Zero padding then fills with grouped zeros, as in Python
//! (`%'010d` of 1234 is `00,001,234`).
use crate::common::Result;
use crate::runtime::compare::looks_numeric;
use crate::runtime::{Float, Int, Str, convert};

use std::fmt;
use std::io::Write;
use std::str;

#[derive(Clone, Debug)]
pub(crate) enum FormatArg<'a> {
    S(Str<'a>),
    // A string that may be a strnum (e.g. a field): `%c` formats it as a number if it looks like
    // one.
    Strnum(Str<'a>),
    F(Float),
    I(Int),
    Null,
}

impl<'a> From<Str<'a>> for FormatArg<'a> {
    fn from(s: Str<'a>) -> FormatArg<'a> {
        FormatArg::S(s)
    }
}

impl<'a> From<&'a str> for FormatArg<'a> {
    fn from(s: &'a str) -> FormatArg<'a> {
        FormatArg::S(s.into())
    }
}

impl<'a> From<&'a [u8]> for FormatArg<'a> {
    fn from(bs: &'a [u8]) -> FormatArg<'a> {
        FormatArg::S(bs.into())
    }
}

impl<'a> From<Int> for FormatArg<'a> {
    fn from(i: Int) -> FormatArg<'a> {
        FormatArg::I(i)
    }
}

impl<'a> From<Float> for FormatArg<'a> {
    fn from(f: Float) -> FormatArg<'a> {
        FormatArg::F(f)
    }
}

impl<'a> FormatArg<'a> {
    fn to_float(&self) -> f64 {
        use FormatArg::*;
        match self {
            S(s) | Strnum(s) => convert::<_, f64>(s),
            F(f) => *f,
            I(i) => convert::<_, f64>(*i),
            Null => 0.0,
        }
    }
    fn to_int(&self) -> i64 {
        use FormatArg::*;
        match self {
            S(s) | Strnum(s) => convert::<_, i64>(s),
            F(f) => convert::<_, i64>(*f),
            I(i) => *i,
            Null => 0,
        }
    }
    fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        use FormatArg::*;
        let s: Str<'a> = match self {
            S(s) | Strnum(s) => return s.with_bytes(f),
            F(f) => convert::<_, Str>(*f),
            I(i) => convert::<_, Str>(*i),
            Null => return f(&[]),
        };
        s.with_bytes(f)
    }
}

/// A parsed conversion specification: `%[flags][width][.precision][length]conversion`.
#[derive(Default, Clone, Copy)]
struct Spec {
    minus: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    // The thousands separator of the `'` (`,`) or `_` flag.
    group: Option<u8>,
    width: Option<usize>,
    precision: Option<usize>,
    conv: u8,
}

impl Spec {
    /// The (NUL-terminated) C format string for this spec, for a numeric conversion `conv` with
    /// optional length modifier `len` (e.g. "ll").
    fn c_format(&self, len: &[u8], conv: u8) -> CFormat {
        let mut f = CFormat {
            buf: [0; 64],
            len: 0,
        };
        f.push(b"%");
        for (set, c) in [
            (self.minus, b"-"),
            (self.plus, b"+"),
            (self.space, b" "),
            (self.alt, b"#"),
            (self.zero, b"0"),
        ] {
            if set {
                f.push(c);
            }
        }
        if let Some(w) = self.width {
            f.push(itoa::Buffer::new().format(w).as_bytes());
        }
        if let Some(p) = self.precision {
            f.push(b".");
            f.push(itoa::Buffer::new().format(p).as_bytes());
        }
        f.push(len);
        f.push(&[conv]);
        f
    }

    /// Pad `s` (whose width in characters is `chars(s)`) to the field width with spaces.
    /// Characters are only counted when the width may call for padding.
    fn pad(&self, mut w: impl Write, s: &[u8], chars: impl FnOnce(&[u8]) -> usize) -> Result<()> {
        let fill = match self.width {
            // A UTF-8 character takes at most 4 bytes, so `s` has at least `len / 4` of them.
            Some(width) if width > s.len() / 4 => width.saturating_sub(chars(s)),
            _ => 0,
        };
        if self.minus {
            write_bytes(&mut w, s)?;
            write_repeated(&mut w, b' ', fill)
        } else {
            write_repeated(&mut w, b' ', fill)?;
            write_bytes(&mut w, s)
        }
    }

    /// C's "%d" conversion (with this spec's flags, width and precision) of `i`.
    fn write_int(&self, mut w: impl Write, i: Int) -> Result<()> {
        let mut digits_buf = itoa::Buffer::new();
        let mut digits = digits_buf.format(i.unsigned_abs()).as_bytes();
        if self.precision == Some(0) && i == 0 {
            // An explicit zero precision prints no digits for zero.
            digits = b"";
        }
        let zeros = self.precision.map_or(0, |p| p.saturating_sub(digits.len()));
        let sign: &[u8] = if i < 0 {
            b"-"
        } else if self.plus {
            b"+"
        } else if self.space {
            b" "
        } else {
            b""
        };
        let len = sign.len() + zeros + digits.len();
        let fill = self.width.unwrap_or(0).saturating_sub(len);
        if self.minus {
            write_bytes(&mut w, sign)?;
            write_repeated(&mut w, b'0', zeros)?;
            write_bytes(&mut w, digits)?;
            write_repeated(&mut w, b' ', fill)
        } else if self.zero && self.precision.is_none() {
            write_bytes(&mut w, sign)?;
            write_repeated(&mut w, b'0', zeros + fill)?;
            write_bytes(&mut w, digits)
        } else {
            write_repeated(&mut w, b' ', fill)?;
            write_bytes(&mut w, sign)?;
            write_repeated(&mut w, b'0', zeros)?;
            write_bytes(&mut w, digits)
        }
    }
}

impl Spec {
    /// An explicit zero precision prints no digits for zero (as in C), but gawk only does so
    /// for a value that is zero, not one that truncates to zero: `%.0d` of `0.5` is `0`.
    fn for_truncated_zero(&self, i: Int, arg: &FormatArg) -> Spec {
        if self.precision == Some(0) && i == 0 && arg.to_float() != 0.0 {
            Spec {
                precision: Some(1),
                ..*self
            }
        } else {
            *self
        }
    }

    /// C's "%f" conversion (without the `#` flag) of a finite `f`. Rust's fixed-precision
    /// formatting is exact and rounds ties to even, as C does, and is much faster than
    /// `snprintf`.
    fn write_fixed(&self, mut w: impl Write, f: Float) -> Result<()> {
        let precision = self.precision.unwrap_or(6);
        let mut buf = [0u8; 64];
        let n = match fixed_small(f.abs(), precision, &mut buf) {
            Some(n) => n,
            None => {
                let mut cur = std::io::Cursor::new(&mut buf[..]);
                // `{:.*}` panics on precisions above u16::MAX; anything that long cannot fit the
                // buffer anyway.
                if precision >= 64 || write!(cur, "{:.*}", precision, f.abs()).is_err() {
                    // Too long for the buffer (huge values or precisions).
                    return snprintf_with(w, &self.c_format(b"", b'f'), CArg::Double(f));
                }
                cur.position() as usize
            }
        };
        let digits = &buf[..n];
        let sign: &[u8] = if f.is_sign_negative() {
            b"-"
        } else if self.plus {
            b"+"
        } else if self.space {
            b" "
        } else {
            b""
        };
        let fill = self
            .width
            .unwrap_or(0)
            .saturating_sub(sign.len() + digits.len());
        if self.minus {
            write_bytes(&mut w, sign)?;
            write_bytes(&mut w, digits)?;
            write_repeated(&mut w, b' ', fill)
        } else if self.zero {
            write_bytes(&mut w, sign)?;
            write_repeated(&mut w, b'0', fill)?;
            write_bytes(&mut w, digits)
        } else {
            write_repeated(&mut w, b' ', fill)?;
            write_bytes(&mut w, sign)?;
            write_bytes(&mut w, digits)
        }
    }
}

/// Powers of ten that are exact in an f64.
const POW10: [f64; 10] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9];

/// Write `f` (non-negative) with `precision` decimal places into `buf` using integer
/// arithmetic, for the common case of small values and precisions. Returns `None` when the
/// result could differ from exact rounding (values near a tie, or too large), so that the caller
/// falls back to exact formatting.
fn fixed_small(f: f64, precision: usize, buf: &mut [u8; 64]) -> Option<usize> {
    let scale = *POW10.get(precision)?;
    let scaled = f * scale;
    // Below 2^40 the product is within 2^-13 of the exact value (the power of ten is exact),
    // so if the fraction is not within 2^-10 of one half, rounding it gives the exact result.
    if scaled.is_nan() || scaled >= (1u64 << 40) as f64 {
        return None;
    }
    let floor = scaled.floor();
    let frac = scaled - floor;
    if (frac - 0.5).abs() < 1.0 / 1024.0 {
        return None;
    }
    let r = floor as u64 + (frac > 0.5) as u64;
    let pow = scale as u64;
    let mut ib = itoa::Buffer::new();
    let int_digits = ib.format(r / pow).as_bytes();
    let mut n = int_digits.len();
    buf[..n].copy_from_slice(int_digits);
    if precision > 0 {
        buf[n] = b'.';
        n += 1;
        let mut fb = itoa::Buffer::new();
        let frac_digits = fb.format(r % pow).as_bytes();
        let zeros = precision - frac_digits.len();
        buf[n..n + zeros].fill(b'0');
        n += zeros;
        buf[n..n + frac_digits.len()].copy_from_slice(frac_digits);
        n += frac_digits.len();
    }
    Some(n)
}

/// A NUL-terminated C format string built by `Spec::c_format`.
struct CFormat {
    buf: [u8; 64],
    len: usize,
}

impl CFormat {
    fn push(&mut self, bs: &[u8]) {
        // Leave room for the NUL terminator; formats are short (widths and precisions are at
        // most 20 digits each).
        let n = bs.len().min(self.buf.len() - 1 - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&bs[..n]);
        self.len += n;
    }
    fn as_ptr(&self) -> *const libc::c_char {
        debug_assert_eq!(self.buf[self.len], 0);
        self.buf.as_ptr() as *const libc::c_char
    }
}

/// Write `n` copies of `b`.
fn write_repeated(mut w: impl Write, b: u8, mut n: usize) -> Result<()> {
    let chunk = [b; 64];
    while n > 0 {
        let k = n.min(chunk.len());
        write_bytes(&mut w, &chunk[..k])?;
        n -= k;
    }
    Ok(())
}

/// Run `snprintf` with a format containing exactly one conversion, whose argument is `arg`, and
/// write the result.
fn snprintf_with(w: impl Write, fmt: &CFormat, arg: CArg) -> Result<()> {
    // Safety: `fmt` is built by `Spec::c_format` and has exactly one conversion, whose argument
    // type matches `arg`; `dst` has room for `len` bytes.
    let print = |dst: *mut u8, len: usize| unsafe {
        let dst = dst as *mut libc::c_char;
        match arg {
            CArg::Double(d) => libc::snprintf(dst, len, fmt.as_ptr(), d),
            CArg::ULongLong(u) => libc::snprintf(dst, len, fmt.as_ptr(), u),
        }
    };
    let mut buf = [0u8; 128];
    let n = print(buf.as_mut_ptr(), buf.len());
    if n < 0 {
        return Ok(());
    }
    let n = n as usize;
    if n < buf.len() {
        return write_bytes(w, &buf[..n]);
    }
    let mut big = vec![0u8; n + 1];
    let n = print(big.as_mut_ptr(), big.len()).max(0) as usize;
    write_bytes(w, &big[..n])
}

#[derive(Copy, Clone)]
enum CArg {
    Double(libc::c_double),
    ULongLong(libc::c_ulonglong),
}

/// Number of characters in `bs`, as `length()` counts them: each invalid UTF-8 sequence is one
/// char, and with `-b` each byte is.
fn char_count(bs: &[u8]) -> usize {
    super::str_impl::char_count(bs)
}

/// The first `n` characters of `bs`, as `substr(bs, 1, n)` takes them.
fn take_chars(bs: &[u8], n: usize) -> &[u8] {
    if bs.is_ascii() || super::str_impl::characters_as_bytes() {
        return &bs[..n.min(bs.len())];
    }
    match super::str_impl::char_byte_range(bs, 0, 0, 0, n) {
        Some((_, end)) => &bs[..end],
        None => &bs[..0],
    }
}

/// Infinities and NaNs are written as in gawk (and padded like strings): in upper case for the
/// upper case conversions `%E`, `%F`, `%G`, `%A` and `%X` (`+INF`, `-NAN`).
fn special_float(f: f64, conv: u8) -> Option<&'static [u8]> {
    let upper = matches!(conv, b'E' | b'F' | b'G' | b'A' | b'X');
    if f.is_nan() {
        Some(match (f.is_sign_negative(), upper) {
            (true, false) => b"-nan",
            (false, false) => b"+nan",
            (true, true) => b"-NAN",
            (false, true) => b"+NAN",
        })
    } else if f.is_infinite() {
        Some(match (f < 0.0, upper) {
            (true, false) => b"-inf",
            (false, false) => b"+inf",
            (true, true) => b"-INF",
            (false, true) => b"+INF",
        })
    } else {
        None
    }
}

impl<'a> FormatArg<'a> {
    /// The value of an argument for an integer conversion, which may not fit in an i64.
    fn to_integer(&self) -> std::result::Result<Int, f64> {
        let f = match self {
            FormatArg::I(i) => return Ok(*i),
            FormatArg::Null => return Ok(0),
            _ => self.to_float().trunc(),
        };
        if f.is_finite() && (-9.223372036854776e18..9.223372036854776e18).contains(&f) {
            Ok(f as Int)
        } else {
            Err(f)
        }
    }
}

/// Writes `s`, a formatted number (or, for `%s`, a string) with no padding, with its integer
/// digits grouped by `sep`, zero-padded to `width` if `zero` (the zeros are grouped too, and the
/// result never starts with a separator). Returns `None` if `s` does not start with digits after
/// an optional sign.
fn group_digits(s: &[u8], sep: u8, zero: bool, width: usize) -> Option<Vec<u8>> {
    let sign = s
        .iter()
        .take_while(|c| matches!(c, b'+' | b'-' | b' '))
        .count()
        .min(1);
    let digits = s[sign..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let (int, rest) = s[sign..].split_at(digits);
    let grouped_len = |n: usize| n + (n - 1) / 3;
    let mut n = digits;
    if zero {
        while sign + grouped_len(n) + rest.len() < width {
            n += 1;
        }
    }
    let mut res = Vec::with_capacity(sign + grouped_len(n) + rest.len());
    res.extend_from_slice(&s[..sign]);
    for k in 0..n {
        if k > 0 && (n - k) % 3 == 0 {
            res.push(sep);
        }
        res.push(if k < n - digits {
            b'0'
        } else {
            int[k - (n - digits)]
        });
    }
    res.extend_from_slice(rest);
    Some(res)
}

/// The bytes a numeric `%c` writes for `code`, a number as given by [`FormatArg::to_integer`]:
/// the UTF-8 encoding of the character with that code point or, with `bytes` (`-b`), the
/// code's low byte, as gawk in a single-byte locale.
///
/// Anything that is not a code point is a NUL byte: a negative number, a surrogate, a code above
/// U+10FFFF, inf and NaN, and (also with `-b`) a number beyond the range of an i64. gawk writes
/// NUL for inf, NaN and the huge numbers too; it never writes the low byte of a saturated or
/// wrapped code (`0xFF` for inf, an invalid UTF-8 byte, or `A` for `0x110041`).
fn char_code_bytes(code: std::result::Result<Int, f64>, bytes: bool) -> Vec<u8> {
    match code {
        Ok(code) if bytes => vec![if code < 0 { 0 } else { code as u8 }],
        Ok(code) => match u32::try_from(code).ok().and_then(char::from_u32) {
            Some(c) => c.encode_utf8(&mut [0; 4]).as_bytes().to_vec(),
            None => vec![0],
        },
        Err(_) => vec![0],
    }
}

fn process_spec(mut w: impl Write, spec: &Spec, arg: &FormatArg) -> Result<()> {
    if let Some(sep) = spec.group
        && matches!(
            spec.conv,
            b'd' | b'i' | b'u' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b's'
        ) {
            let plain = Spec {
                group: None,
                width: None,
                minus: false,
                zero: false,
                ..*spec
            };
            let mut buf = Vec::new();
            process_spec(&mut buf, &plain, arg)?;
            // Strings are grouped (and zero-padded) only if they look like numbers.
            let grouped = if spec.conv == b's' && looks_numeric(&buf).is_none() {
                None
            } else {
                group_digits(&buf, sep, spec.zero && !spec.minus, spec.width.unwrap_or(0))
            };
            let buf = grouped.unwrap_or(buf);
            return spec.pad(&mut w, &buf, char_count);
        }
    match spec.conv {
        b'd' | b'i' => match arg.to_integer() {
            Ok(i) => spec.for_truncated_zero(i, arg).write_int(w, i),
            Err(f) => match special_float(f, spec.conv) {
                Some(s) => spec.pad(w, s, <[u8]>::len),
                // Integral values beyond the range of an i64, written with `%.0f`. As in gawk,
                // `#` does not add a trailing `.`, and a precision disables the `0` flag.
                None => {
                    let fmt = Spec {
                        precision: Some(0),
                        alt: false,
                        zero: spec.zero && spec.precision.is_none(),
                        ..*spec
                    };
                    snprintf_with(w, &fmt.c_format(b"", b'f'), CArg::Double(f))
                }
            },
        },
        b'o' | b'u' | b'x' | b'X' => {
            // Negative values are written as their two's complement, as in gawk.
            let u = match arg.to_integer() {
                Ok(i) => i as u64,
                // `u64::MAX as f64` rounds up to 2^64 itself, so the bound must be exclusive.
                Err(f) if f > 0.0 && f < 18446744073709551616.0 => f as u64,
                Err(f) => {
                    return match special_float(f, spec.conv) {
                        Some(s) => spec.pad(w, s, <[u8]>::len),
                        // Values beyond the range of a u64 (or negative ones beyond an i64) are
                        // written with `%g`, as in gawk: without the precision, which also
                        // disables the `0` flag.
                        None => {
                            let fmt = Spec {
                                precision: None,
                                zero: spec.zero && spec.precision.is_none(),
                                ..*spec
                            };
                            snprintf_with(w, &fmt.c_format(b"", b'g'), CArg::Double(f))
                        }
                    };
                }
            };
            let fmt = spec.for_truncated_zero(u as Int, arg);
            snprintf_with(w, &fmt.c_format(b"ll", spec.conv), CArg::ULongLong(u))
        }
        b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b'a' | b'A' => {
            let f = arg.to_float();
            match special_float(f, spec.conv) {
                Some(s) => spec.pad(w, s, <[u8]>::len),
                None if matches!(spec.conv, b'f' | b'F') && !spec.alt => spec.write_fixed(w, f),
                None => snprintf_with(w, &spec.c_format(b"", spec.conv), CArg::Double(f)),
            }
        }
        b'c' => {
            // A strnum that looks like a number counts as a number. `to_integer` truncates the
            // code towards zero, and gives `Err` for inf, NaN and numbers beyond an i64 instead
            // of saturating them to a code whose low byte is not the number's.
            let code = match arg {
                FormatArg::S(_) => None,
                FormatArg::Strnum(s) => s
                    .with_bytes(looks_numeric)
                    .map(|f| FormatArg::F(f).to_integer()),
                _ => Some(arg.to_integer()),
            };
            let bytes: Vec<u8> = match code {
                Some(code) => char_code_bytes(code, super::str_impl::characters_as_bytes()),
                // A string: its first character (a NUL byte for an empty string, as in gawk).
                None => arg.with_bytes(|bs| {
                    if bs.is_empty() {
                        vec![0]
                    } else {
                        take_chars(bs, 1).to_vec()
                    }
                }),
            };
            // gawk pads a numeric `%c` by its bytes (a multi-byte character counts as several
            // columns) but a string's first character as one column.
            if code.is_some() {
                spec.pad(w, &bytes, <[u8]>::len)
            } else {
                spec.pad(w, &bytes, |_| 1)
            }
        }
        b's' => arg.with_bytes(|bs| {
            let bs = match spec.precision {
                Some(p) => take_chars(bs, p),
                None => bs,
            };
            spec.pad(w, bs, char_count)
        }),
        c => err!("unsupported format specifier: {}", c as char),
    }
}

/// The number of distinct format strings a [`FormatCache`] keeps parsed.
const CACHE_SIZE: usize = 16;

/// Parsed format strings, so that a `printf` or `sprintf` in a loop parses its format once,
/// and a scratch buffer for the output of `printf`.
///
/// Format strings are looked up by their bytes: almost all of them are literals, and the few
/// built at run time are usually repeated as well.
#[derive(Default)]
pub(crate) struct FormatCache {
    formats: Vec<Format>,
    /// The index of the format used last, checked first.
    last: usize,
    /// The slot of `formats` replaced next once it is full.
    next_evict: usize,
    /// The output of the last `printf`.
    buf: Vec<u8>,
}

impl FormatCache {
    /// The parsed form of `fmt`.
    fn get(&mut self, fmt: &[u8]) -> &Format {
        if self.formats.get(self.last).is_some_and(|f| *f.text == *fmt) {
            return &self.formats[self.last];
        }
        if let Some(ix) = self.formats.iter().position(|f| *f.text == *fmt) {
            self.last = ix;
            return &self.formats[ix];
        }
        let parsed = Format::parse(fmt);
        let ix = if self.formats.len() < CACHE_SIZE {
            self.formats.push(parsed);
            self.formats.len() - 1
        } else {
            let ix = self.next_evict;
            self.next_evict = (ix + 1) % CACHE_SIZE;
            self.formats[ix] = parsed;
            ix
        };
        self.last = ix;
        &self.formats[ix]
    }

    /// Write `fmt` formatted with `args` to `w`, for `func` (`printf` or `sprintf`), which names
    /// it in the warning about missing arguments.
    fn write(&mut self, w: impl Write, func: &str, fmt: &Str, args: &[FormatArg]) -> Result<()> {
        fmt.with_bytes(|bs| {
            let format = self.get(bs);
            if format.write(w, args)? {
                warn_missing(func, bs);
            }
            Ok(())
        })
    }

    /// `sprintf(fmt, args...)`.
    pub(crate) fn sprintf<'b>(&mut self, fmt: &Str, args: &[FormatArg]) -> Result<Str<'b>> {
        let mut buf = crate::runtime::str_impl::DynamicBuf::default();
        self.write(&mut buf, "sprintf", fmt, args)?;
        Ok(buf.into_str())
    }

    /// The output of `printf fmt, args...`, valid until the next call.
    pub(crate) fn printf(&mut self, fmt: &Str, args: &[FormatArg]) -> Result<&[u8]> {
        let mut buf = std::mem::take(&mut self.buf);
        // Don't hold on to a buffer grown by an unusually large output.
        if buf.capacity() > 64 << 10 {
            buf = Vec::new();
        } else {
            buf.clear();
        }
        let res = self.write(&mut buf, "printf", fmt, args);
        self.buf = buf;
        res?;
        Ok(&self.buf[..])
    }
}

/// Format `spec` with `args` for `func` (`printf` or `sprintf`), which names it in the warning
/// about missing arguments, without caching the parsed format.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn format<'a>(func: &str, spec: &Str, args: &[FormatArg]) -> Result<Str<'a>> {
    let mut buf = crate::runtime::str_impl::DynamicBuf::default();
    spec.with_bytes(|bs| {
        if printf(&mut buf, bs, args)? {
            warn_missing(func, bs);
        }
        Ok(())
    })?;
    Ok(buf.into_str())
}

fn wrap_result<T>(r: std::result::Result<T, impl fmt::Display>) -> Result<()> {
    match r {
        Ok(_) => Ok(()),
        Err(e) => err!("formatter: {}", e),
    }
}

fn write_bytes(mut w: impl Write, bs: &[u8]) -> Result<()> {
    wrap_result(w.write_all(bs))
}

/// Parse a positional argument reference (`N$`, with N >= 1) at `fmt[*i..]`, advancing `i` past
/// it. Returns the zero-based argument index.
fn parse_position(fmt: &[u8], i: &mut usize) -> Option<usize> {
    let start = *i;
    let mut j = start;
    while fmt.get(j).is_some_and(u8::is_ascii_digit) {
        j += 1;
    }
    if j == start || fmt.get(j) != Some(&b'$') {
        return None;
    }
    let n: usize = str::from_utf8(&fmt[start..j]).ok()?.parse().ok()?;
    if n == 0 {
        return None;
    }
    *i = j + 1;
    Some(n - 1)
}

/// Parse the conversion specification at `fmt[i..]` (just after a `%`), recording its `*` widths
/// and precisions in `stars`. Returns the spec, the positional index of its value (`%N$...`) if
/// any, and the index after it, or `None` if it is not a valid specification (in which case it is
/// written literally, as in awk; its `*`s still take their arguments).
fn parse_spec(fmt: &[u8], mut i: usize, stars: &mut Stars) -> Option<(Spec, Option<usize>, usize)> {
    let mut spec = Spec::default();
    // `%N$...`: the value is argument N, as in gawk and POSIX.
    let position = parse_position(fmt, &mut i);
    while let Some(c) = fmt.get(i) {
        match c {
            b'-' => spec.minus = true,
            b'+' => spec.plus = true,
            b' ' => spec.space = true,
            b'#' => spec.alt = true,
            b'0' => spec.zero = true,
            b'\'' => spec.group = Some(b','),
            b'_' => spec.group = Some(b'_'),
            _ => break,
        }
        i += 1;
    }
    let number = |i: &mut usize| -> Option<usize> {
        let start = *i;
        while fmt.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        if *i == start {
            None
        } else {
            // Numbers too large for a usize saturate; they are rejected by `check_limits`.
            Some(
                str::from_utf8(&fmt[start..*i])
                    .ok()?
                    .parse()
                    .unwrap_or(usize::MAX),
            )
        }
    };
    if fmt.get(i) == Some(&b'*') {
        i += 1;
        stars.width = Some(parse_position(fmt, &mut i));
    } else {
        spec.width = number(&mut i);
    }
    if fmt.get(i) == Some(&b'.') {
        i += 1;
        if fmt.get(i) == Some(&b'*') {
            i += 1;
            stars.precision = Some(parse_position(fmt, &mut i));
        } else {
            spec.precision = Some(number(&mut i).unwrap_or(0));
        }
    }
    // Length modifiers are accepted and ignored.
    while matches!(
        fmt.get(i),
        Some(b'h' | b'l' | b'L' | b'q' | b'j' | b'z' | b't')
    ) {
        i += 1;
    }
    let conv = *fmt.get(i)?;
    if !matches!(
        conv,
        b'd' | b'i'
            | b'o'
            | b'u'
            | b'x'
            | b'X'
            | b'e'
            | b'E'
            | b'f'
            | b'F'
            | b'g'
            | b'G'
            | b'a'
            | b'A'
            | b'c'
            | b's'
            | b'%'
    ) {
        return None;
    }
    spec.conv = conv;
    Some((spec, position, i + 1))
}

/// Largest field width or numeric precision accepted by printf. Larger values are fatal errors
/// rather than attempts to produce (and buffer) gigabytes of padding or digits.
const MAX_WIDTH: usize = 64 << 20;

impl Spec {
    fn check_limits(&self) -> Result<()> {
        if let Some(w) = self.width.filter(|w| *w > MAX_WIDTH) {
            return err!(
                "printf: field width {} is too large (maximum {})",
                w,
                MAX_WIDTH
            );
        }
        // A string precision only truncates, so any value is harmless.
        if self.conv != b's'
            && let Some(p) = self.precision.filter(|p| *p > MAX_WIDTH) {
                return err!(
                    "printf: precision {} is too large (maximum {})",
                    p,
                    MAX_WIDTH
                );
            }
        Ok(())
    }
}

/// Warn (once per format) that `fmt` uses more arguments than given; gawk makes this fatal.
fn warn_missing(func: &str, fmt: &[u8]) {
    crate::runtime::stdlib_notice(
        func,
        format!(
            "not enough arguments for format \"{}\": the missing ones print as empty",
            String::from_utf8_lossy(fmt).escape_debug()
        ),
    );
}

/// The `*` widths and precisions of a conversion: `None` if there is none, or the zero-based
/// index of the argument of a positional `*N$` (`Some(Some(N - 1))`), or `Some(None)` for the
/// next argument.
#[derive(Default, Clone, Copy)]
struct Stars {
    width: Option<Option<usize>>,
    precision: Option<Option<usize>>,
}

impl Stars {
    fn args(&self) -> impl Iterator<Item = Option<usize>> {
        self.width.into_iter().chain(self.precision)
    }
}

/// A part of a parsed format string.
enum Piece {
    /// Text written as is: `text[start..end]` of the format.
    Literal(usize, usize),
    /// A literal `%`: `%%` (with any flags or width), or a `%` that does not start a valid
    /// conversion. Its `*`s still take their arguments.
    Percent(Stars),
    /// A conversion of the argument at `position` (zero-based, for `%N$...`), or the next one.
    Conv {
        spec: Spec,
        stars: Stars,
        position: Option<usize>,
    },
}

/// A parsed format string.
struct Format {
    text: Box<[u8]>,
    pieces: Vec<Piece>,
    /// The index of the conversion (in `pieces`) at which positional and sequential arguments
    /// are first mixed, which is fatal (as in gawk).
    mixed_at: Option<usize>,
}

impl Format {
    fn parse(fmt: &[u8]) -> Format {
        let mut pieces = Vec::new();
        let mut i = 0;
        let mut raw_start = 0;
        while let Some(off) = memchr::memchr(b'%', &fmt[i..]) {
            i += off;
            if raw_start < i {
                pieces.push(Piece::Literal(raw_start, i));
            }
            let mut stars = Stars::default();
            match parse_spec(fmt, i + 1, &mut stars) {
                Some((spec, position, end)) if spec.conv != b'%' => {
                    pieces.push(Piece::Conv {
                        spec,
                        stars,
                        position,
                    });
                    i = end;
                }
                Some((_, _, end)) => {
                    pieces.push(Piece::Percent(stars));
                    i = end;
                }
                None => {
                    // Not a conversion: write the `%` literally and continue after it.
                    pieces.push(Piece::Percent(stars));
                    i += 1;
                }
            }
            raw_start = i;
        }
        if raw_start < fmt.len() {
            pieces.push(Piece::Literal(raw_start, fmt.len()));
        }
        // Whether any conversion (or `*`) took a positional / sequential argument so far.
        let (mut positional, mut sequential) = (false, false);
        let mut mixed_at = None;
        for (ix, piece) in pieces.iter().enumerate() {
            let (stars, position) = match piece {
                Piece::Literal(..) => continue,
                Piece::Percent(stars) => (stars, None),
                Piece::Conv {
                    stars, position, ..
                } => (stars, Some(*position)),
            };
            for pos in stars.args().chain(position) {
                positional |= pos.is_some();
                sequential |= pos.is_none();
            }
            if position.is_some() && positional && sequential {
                mixed_at = Some(ix);
                break;
            }
        }
        Format {
            text: fmt.into(),
            pieces,
            mixed_at,
        }
    }

    /// Write this format with `args`, returning whether a conversion had no argument.
    fn write(&self, mut w: impl Write, args: &[FormatArg]) -> Result<bool> {
        // Missing arguments are empty strings (as in onetrue awk).
        let default = FormatArg::S(Default::default());
        let mut missing = false;
        let mut arg_ix = 0;
        // Positional references (`%2$s`, `*2$`) take the given argument and leave the sequential
        // position unchanged.
        let mut next_arg = |pos: Option<usize>| {
            let arg = match pos {
                Some(p) => args.get(p),
                None => {
                    arg_ix += 1;
                    args.get(arg_ix - 1)
                }
            };
            missing |= arg.is_none();
            arg
        };
        for (ix, piece) in self.pieces.iter().enumerate() {
            match piece {
                Piece::Literal(start, end) => write_bytes(&mut w, &self.text[*start..*end])?,
                Piece::Percent(stars) => {
                    for pos in stars.args() {
                        next_arg(pos);
                    }
                    write_bytes(&mut w, b"%")?;
                }
                Piece::Conv {
                    spec,
                    stars,
                    position,
                } => {
                    let mut spec = *spec;
                    if let Some(pos) = stars.width {
                        let width = next_arg(pos).map_or(0, FormatArg::to_int);
                        if width < 0 {
                            spec.minus = true;
                        }
                        spec.width = Some(width.unsigned_abs() as usize);
                    }
                    if let Some(pos) = stars.precision {
                        let p = next_arg(pos).map_or(0, FormatArg::to_int);
                        // A negative precision is taken as if it were omitted.
                        spec.precision = if p < 0 { None } else { Some(p as usize) };
                    }
                    spec.check_limits()?;
                    if self.mixed_at == Some(ix) {
                        return err!("must use `count$' on all formats or none");
                    }
                    let arg = next_arg(*position);
                    process_spec(&mut w, &spec, arg.unwrap_or(&default))?;
                }
            }
        }
        Ok(missing)
    }
}

/// Write `fmt` formatted with `args`, returning whether a conversion had no argument.
#[cfg(test)]
fn printf(w: impl Write, fmt: &[u8], args: &[FormatArg]) -> Result<bool> {
    Format::parse(fmt).write(w, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Cursor;

    macro_rules! sprintf {
        ($fmt:expr $(, $e:expr)*) => {{
            let mut v = Vec::<u8>::new();
            let w = Cursor::new(&mut v);
            printf(w, $fmt, &[$( $e.into() ),*]).expect("printf failure");
            String::from_utf8(v).expect("printf should produce valid utf8")
        }}
    }

    #[test]
    fn basic_printf() {
        use FormatArg::*;
        let mut v = Vec::<u8>::new();
        let w = Cursor::new(&mut v);
        // We don't use the macro here to test the truncation semantics here.
        printf(
            w,
            b"Hi %s, to my %d friends %f percent of the time: %g!",
            &[S("there".into()), F(2.5), I(1), F(1.25369E23)],
        )
        .expect("printf failed");
        let s = str::from_utf8(&v[..]).unwrap();
        assert_eq!(
            s,
            "Hi there, to my 2 friends 1.000000 percent of the time: 1.25369e+23!"
        );

        let s2 = sprintf!(b"%e %d ~~ %s", 12535, 3, "hi");
        assert_eq!(s2.as_str(), "1.253500e+04 3 ~~ hi");
    }

    #[test]
    fn widths_count_chars_as_length_does() {
        // An invalid UTF-8 sequence is one char, as for `length()` and `substr()`.
        assert_eq!(char_count(b"\xc3\xa9\xff"), 2);
        assert_eq!(char_count(b"a\xe4\xbdb"), 3);
        assert_eq!(char_count("é".as_bytes()), 1);
        assert_eq!(take_chars(b"\xc3\xa9\xffa", 2), b"\xc3\xa9\xff");
        assert_eq!(take_chars(b"a\xe4\xbdb", 2), b"a\xe4\xbd");
        assert_eq!(take_chars(b"\xff\xc3\xa9", 1), b"\xff");
        assert_eq!(take_chars(b"\xc3\xa9", 5), "é".as_bytes());
        assert_eq!(take_chars(b"\xc3\xa9", 0), b"");
        assert_eq!(take_chars(b"", 3), b"");
    }

    #[test]
    fn width_and_precision_limits() {
        use FormatArg::*;
        let run = |fmt: &[u8], args: &[FormatArg]| printf(Vec::<u8>::new(), fmt, args);
        assert!(run(b"%999999999999d", &[I(1)]).is_err());
        assert!(run(b"%99999999999999999999999999d", &[I(1)]).is_err());
        assert!(run(b"%.999999999999f", &[F(1.0)]).is_err());
        assert!(run(b"%*d", &[I(1 << 40), I(1)]).is_err());
        assert!(run(b"%*d", &[I(-(1 << 40)), I(1)]).is_err());
        assert!(run(b"%.*f", &[I(1 << 40), F(1.0)]).is_err());
        // A string precision only truncates.
        assert_eq!(sprintf!(b"%.999999999999s", "abc"), "abc");
        assert_eq!(sprintf!(b"%.*s", 1i64 << 40, "abc"), "abc");
        assert_eq!(sprintf!(b"%*d|", 1000, 1).len(), 1001);
    }

    #[test]
    fn unsigned_out_of_range() {
        let (inf, nan) = (f64::INFINITY, f64::NAN);
        assert_eq!(
            sprintf!(b"%x|%x|%o|%u", -inf, inf, nan, -inf),
            "-inf|+inf|+nan|-inf"
        );
        assert_eq!(
            sprintf!(b"%x|%u|%x", -1e30, 1e30, -1e19),
            "-1e+30|1e+30|-1e+19"
        );
        assert_eq!(
            sprintf!(b"[%10x][%-6u][%#x]", 1e30, nan, 1e30),
            "[     1e+30][+nan  ][1.00000e+30]"
        );
        assert_eq!(
            sprintf!(b"%x|%x|%x", 1.5e19, -1, 2f64.powi(64)),
            "d02ab486cedc0000|ffffffffffffffff|1.84467e+19"
        );
        // 2^64 itself does not fit in a u64 and falls back to `%g`; the largest double below it fits.
        assert_eq!(
            sprintf!(b"%u|%o|%X|%x", 2f64.powi(64), 2f64.powi(64), 2f64.powi(64), 18446744073709549568.0),
            "1.84467e+19|1.84467e+19|1.84467e+19|fffffffffffff800"
        );
        // `%g` drops the precision, which also disables the `0` flag (gawk's output).
        assert_eq!(
            sprintf!(b"[%+012.10u][%012x][%012.3X]", 1e300, 1e300, 1e300),
            "[     +1e+300][0000001e+300][      1e+300]"
        );
    }

    #[test]
    fn signed_out_of_range() {
        // Expected values are gawk's output: `#` adds no trailing `.`, and a precision disables
        // the `0` flag.
        assert_eq!(
            sprintf!(b"%#d|%#20d|%-#23.2d|", 1e20, 1e20, 1e20),
            "100000000000000000000|100000000000000000000|100000000000000000000  |"
        );
        assert_eq!(
            sprintf!(b"%025d|%025.3d|%#025d", 1e20, 1e20, 1e20),
            "0000100000000000000000000|    100000000000000000000|0000100000000000000000000"
        );
    }

    #[test]
    fn zero_precision_zero() {
        use FormatArg::*;
        // Expected values are gawk's output: a zero precision prints no digits for a value that
        // is zero, but prints `0` for one that only truncates to zero.
        assert_eq!(
            sprintf!(b"[%.0d][%.0x][%.0u][%.0o][%5.0d]", 0, 0, 0, I(0), Null),
            "[][][][][     ]"
        );
        assert_eq!(
            sprintf!(b"[%.0d][%.0x][%.0u][%.0d][%5.0d]", 0.5, 0.2, 0.5, -0.3, 0.5),
            "[0][0][0][0][    0]"
        );
        assert_eq!(sprintf!(b"[%.0d][%.0d][%.0d]", "0", "0.5", "abc"), "[][0][]");
    }

    #[test]
    fn positional_arguments() {
        // Expected values are gawk's output.
        assert_eq!(sprintf!(b"%2$s %1$s", "a", "b"), "b a");
        assert_eq!(sprintf!(b"%1$s-%1$s", "x"), "x-x");
        assert_eq!(
            sprintf!(b"[%2$*1$d][%3$.*1$f]", 5, 42, 1.23456),
            "[   42][1.23456]"
        );
        assert_eq!(sprintf!(b"[%1$-5s|%1$05d]", 7), "[7    |00007]");
        // A missing argument is empty; `0$` is not a positional reference.
        assert_eq!(sprintf!(b"[%3$s][%0$s]", "a"), "[][%0$s]");
        // Mixing positional and sequential arguments is fatal, as in gawk.
        let mixed = |fmt: &[u8]| printf(Vec::<u8>::new(), fmt, &["a".into(), 5.into()]).is_err();
        assert!(mixed(b"%1$s %s"));
        assert!(mixed(b"%s %1$s"));
        assert!(mixed(b"%*2$s"));
        assert!(mixed(b"%1$*d"));
        assert!(!mixed(b"%1$s 100%% %2$d"));
    }

    #[test]
    fn missing_arguments() {
        use FormatArg::*;
        let missing = |fmt: &[u8], args: &[FormatArg]| printf(Vec::<u8>::new(), fmt, args).unwrap();
        assert!(missing(b"%s %s", &[S("a".into())]));
        assert!(missing(b"%*d", &[I(5)]));
        assert!(missing(b"%2$s", &[S("a".into())]));
        assert!(!missing(b"%s %s", &[S("a".into()), S("b".into())]));
        assert!(!missing(b"%1$s-%1$s 100%%", &[S("a".into())]));
        assert!(!missing(b"no conversions", &[]));
    }

    #[test]
    fn truncation_padding() {
        let s1 = sprintf!(b"%06o |%-10.3s|", 98, "February");
        assert_eq!(s1.as_str(), "000142 |Feb       |");
        let s2 = sprintf!(b"|%-10.");
        assert_eq!(s2.as_str(), "|%-10.");
    }

    #[test]
    fn digit_grouping() {
        let s = sprintf!(
            b"%'d|%_d|%'010.2f|%-'10d|%'s|%'s|%'d",
            1234567,
            1234567,
            1234.5,
            1234,
            "9876543",
            "abc12345",
            -999
        );
        assert_eq!(
            s.as_str(),
            "1,234,567|1_234_567|001,234.50|1,234     |9,876,543|abc12345|-999"
        );
        let s = sprintf!(b"%'08d|%'+d|%'14.1f|%'e", 1234, 1000, -1234567.25, 1234.5);
        assert_eq!(s.as_str(), "0,001,234|+1,000|  -1,234,567.2|1.234500e+03");
    }

    #[test]
    fn float_rounding() {
        let s1 = sprintf!(b"%02.2f", 2.375);
        assert_eq!(s1.as_str(), "2.38");
        let s2 = sprintf!(b"%.2f", 2.375);
        assert_eq!(s2.as_str(), "2.38");
    }

    #[test]
    fn c_conversions() {
        // Expected values are gawk's output.
        assert_eq!(
            sprintf!(
                b"%e %E %.2e %g %G %g %g %#g",
                12345.678,
                1e-10,
                0,
                100000,
                1e-10,
                0.0001,
                123456789,
                1
            ),
            "1.234568e+04 1.000000E-10 0.00e+00 100000 1E-10 0.0001 1.23457e+08 1.00000"
        );
        assert_eq!(
            sprintf!(b"%i %u %X %#x %#o %+d % d", 3.9, -1, 255, 255, 8, 5, 5),
            "3 18446744073709551615 FF 0xff 010 +5  5"
        );
        assert_eq!(
            sprintf!(b"[%*d][%-*d][%.*f][%*d]", 5, 42, 4, 42, 2, 1.23456, -4, 7),
            "[   42][42  ][1.23][7   ]"
        );
        assert_eq!(
            sprintf!(b"[%d][%x][%5%][%z]", 9.223372036854775808e18, -1),
            "[9223372036854775808][ffffffffffffffff][%][%z]"
        );
        assert_eq!(
            sprintf!(b"[%f][%5.1f]", f64::INFINITY, f64::NAN),
            "[+inf][ +nan]"
        );
        assert_eq!(
            sprintf!(b"%G|%E|%F|%X|%g|%6G", f64::INFINITY, -f64::INFINITY, f64::NAN, f64::INFINITY, f64::INFINITY, -f64::INFINITY),
            "+INF|-INF|+NAN|+INF|+inf|  -INF"
        );
    }

    #[test]
    fn native_int_matches_snprintf() {
        let values = [0, 1, -1, 7, -7, 42, 12345, -12345, i64::MAX, i64::MIN];
        for flags in 0..32u32 {
            for width in [None, Some(0), Some(1), Some(5), Some(12), Some(25)] {
                for precision in [None, Some(0), Some(1), Some(3), Some(8), Some(21)] {
                    let spec = Spec {
                        minus: flags & 1 != 0,
                        plus: flags & 2 != 0,
                        space: flags & 4 != 0,
                        alt: flags & 8 != 0,
                        zero: flags & 16 != 0,
                        group: None,
                        width,
                        precision,
                        conv: b'd',
                    };
                    for &i in &values {
                        let mut native = Vec::new();
                        spec.write_int(&mut native, i).unwrap();
                        let fmt = spec.c_format(b"ll", b'd');
                        let mut buf = [0u8; 128];
                        let n = unsafe {
                            libc::snprintf(
                                buf.as_mut_ptr() as *mut libc::c_char,
                                buf.len(),
                                fmt.as_ptr(),
                                i as libc::c_longlong,
                            )
                        } as usize;
                        assert_eq!(
                            String::from_utf8_lossy(&native),
                            String::from_utf8_lossy(&buf[..n]),
                            "{} with {}",
                            i,
                            String::from_utf8_lossy(&fmt.buf[..fmt.len])
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn native_fixed_matches_snprintf() {
        let mut values = vec![
            0.0,
            -0.0,
            0.5,
            1.5,
            2.5,
            -2.5,
            0.125,
            0.375,
            2.375,
            -0.001,
            1e-7,
            0.1,
            0.7,
            1.005,
            123456.789,
            -98765.4321,
            1e15,
            1.7976931348623157e308,
            5e-324,
            9.999999,
            0.05,
            0.45,
        ];
        let mut x: u64 = 0x9e3779b97f4a7c15;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mant = (x >> 11) as f64 / (1u64 << 53) as f64;
            let exp = (x % 24) as i32 - 8;
            let v = mant * 10f64.powi(exp);
            values.push(if x & 1 == 0 { v } else { -v });
            // Ties at a few decimal places.
            values.push(((x % 100000) as f64 + 0.5) / 100.0);
        }
        for flags in [0u32, 1, 2, 4, 16, 17, 18, 20] {
            for width in [None, Some(0), Some(5), Some(12)] {
                for precision in [None, Some(0), Some(1), Some(2), Some(3), Some(10), Some(30)] {
                    let spec = Spec {
                        minus: flags & 1 != 0,
                        plus: flags & 2 != 0,
                        space: flags & 4 != 0,
                        alt: false,
                        zero: flags & 16 != 0,
                        group: None,
                        width,
                        precision,
                        conv: b'f',
                    };
                    for &f in &values {
                        let mut native = Vec::new();
                        spec.write_fixed(&mut native, f).unwrap();
                        let mut c = Vec::new();
                        snprintf_with(&mut c, &spec.c_format(b"", b'f'), CArg::Double(f)).unwrap();
                        assert_eq!(
                            String::from_utf8_lossy(&native),
                            String::from_utf8_lossy(&c),
                            "{:e} with {}",
                            f,
                            String::from_utf8_lossy(&spec.c_format(b"", b'f').buf)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn strings_and_chars() {
        assert_eq!(
            sprintf!(
                b"[%05s][%.2s][%5.1s][%c][%c][%c][%3c]",
                "ab",
                "h\u{e9}llo",
                "xyz",
                "hello",
                65,
                256,
                "x"
            ),
            "[   ab][h\u{e9}][    x][h][A][\u{100}][  x]"
        );
        assert_eq!(
            sprintf!(b"%5s|%-5s|", "\u{4f60}\u{597d}", "\u{4f60}\u{597d}"),
            "   \u{4f60}\u{597d}|\u{4f60}\u{597d}   |"
        );
        assert_eq!(sprintf!(b"[%c]", ""), "[\0]");
        // Negative codes are not code points: a NUL byte, as in gawk.
        assert_eq!(
            sprintf!(b"[%c][%c][%c]", -1, -200, -4294967231i64),
            "[\0][\0][\0]"
        );
    }

    #[test]
    fn char_of_invalid_code() {
        use FormatArg::*;
        let inf = f64::INFINITY;
        // inf, NaN and numbers beyond an i64 are a NUL byte, as in gawk, not the low byte
        // (`0xFF`, invalid UTF-8) of a saturated code. `sprintf!` asserts valid UTF-8.
        assert_eq!(
            sprintf!(b"[%c][%c][%c][%c]", inf, -inf, f64::NAN, -f64::NAN),
            "[\0][\0][\0][\0]"
        );
        assert_eq!(
            sprintf!(
                b"[%c][%c][%c][%c]",
                2f64.powi(63),
                2f64.powi(64),
                1e30,
                -1e30
            ),
            "[\0][\0][\0][\0]"
        );
        // Codes above U+10FFFF and surrogates are a NUL byte too, not their low byte (`A` for
        // 0x110041 and 0xD841), nor the character of a code wrapped to a u32 (2^32 + 65).
        assert_eq!(
            sprintf!(
                b"[%c][%c][%c][%c][%c][%c]",
                0x110000,
                0x110041,
                I(0xD800),
                0xD841,
                0xDFFF,
                I(4294967361)
            ),
            "[\0][\0][\0][\0][\0][\0]"
        );
        assert_eq!(
            sprintf!(b"[%c][%c]", 2f64.powi(32) + 65.0, 2f64.powi(62)),
            "[\0][\0]"
        );
        // The code points around them are characters.
        assert_eq!(
            sprintf!(b"[%c][%c][%c][%c]", 0x10FFFF, 0xD7FF, 0xE000, 65.9),
            "[\u{10FFFF}][\u{D7FF}][\u{E000}][A]"
        );
        // A strnum that looks like inf or NaN is a number (a NUL byte), one that does not is a
        // string (its first character).
        let strnum = |s: &'static str| Strnum(s.into());
        assert_eq!(
            sprintf!(
                b"[%c][%c][%c][%c][%c][%c]",
                strnum("+inf"),
                strnum("-inf"),
                strnum("+nan"),
                strnum(" 1e30 "),
                strnum("1114112"),
                strnum("inf")
            ),
            "[\0][\0][\0][\0][\0][i]"
        );
        // The NUL byte is padded as one column.
        assert_eq!(sprintf!(b"[%3c][%-3c]", inf, I(0x110000)), "[  \0][\0  ]");
    }

    #[test]
    fn char_code_bytes_with_and_without_b() {
        // Without `-b`: the UTF-8 encoding of a code point, NUL for anything else.
        assert_eq!(char_code_bytes(Ok(65), false), b"A");
        assert_eq!(char_code_bytes(Ok(0x4f60), false), "\u{4f60}".as_bytes());
        assert_eq!(
            char_code_bytes(Ok(0x10FFFF), false),
            "\u{10FFFF}".as_bytes()
        );
        for code in [
            -1,
            0,
            0xD800,
            0xDFFF,
            0x110000,
            0x110041,
            4294967361,
            Int::MAX,
            Int::MIN,
        ] {
            assert_eq!(char_code_bytes(Ok(code), false), [0], "{code}");
        }
        // With `-b`: the low byte of the code, as gawk in a single-byte locale, but NUL for a
        // negative code (as without `-b`).
        assert_eq!(char_code_bytes(Ok(65), true), b"A");
        assert_eq!(char_code_bytes(Ok(255), true), [0xFF]);
        assert_eq!(char_code_bytes(Ok(256), true), [0]);
        assert_eq!(char_code_bytes(Ok(321), true), b"A");
        assert_eq!(char_code_bytes(Ok(0x110041), true), b"A");
        assert_eq!(char_code_bytes(Ok(-1), true), [0]);
        assert_eq!(char_code_bytes(Ok(Int::MIN), true), [0]);
        // inf, NaN and numbers beyond an i64 are NUL with and without `-b` (gawk writes NUL in
        // both locales; the low byte of a double that large is 0 anyway).
        for f in [
            f64::INFINITY,
            -f64::INFINITY,
            f64::NAN,
            2f64.powi(63),
            1e30,
            -1e30,
        ] {
            assert_eq!(char_code_bytes(Err(f), false), [0], "{f}");
            assert_eq!(char_code_bytes(Err(f), true), [0], "{f}");
        }
    }

    #[test]
    fn literal_percent() {
        assert_eq!(sprintf!(b"100%%").as_str(), "100%");
        assert_eq!(sprintf!(b"%%").as_str(), "%");
        // "%%" must not consume an argument.
        assert_eq!(sprintf!(b"%d%% of %s", 5, "x").as_str(), "5% of x");
        assert_eq!(sprintf!(b"%%%d%%", 7).as_str(), "%7%");
    }
}
