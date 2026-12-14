use crate::runtime::conn_pool::{Dialect, Driver, SessionPool, is_read_only_sql};
use crate::runtime::csv::vec_to_csv;
use crate::runtime::numfmt::{f32_to_text, float_to_text};
use crate::runtime::str_escape::{is_null, null_input};
use crate::runtime::{Int, IntMap, Str, stdlib_warning};
use bytes::BytesMut;
use chrono::Utc;
use postgres::{Client, SimpleQueryMessage};
use postgres::types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use std::error::Error;
use std::fmt::Write;
use std::sync::LazyLock;
use tokio_postgres_rustls::MakeRustlsConnect;
use uuid::Uuid;

static PG_POOLS: LazyLock<SessionPool<Client>> =
    LazyLock::new(|| SessionPool::new(Dialect::Postgres));

/// Warn about each URL left inside a transaction (a `BEGIN` without `COMMIT`): the server rolls
/// it back when the connection is closed at exit, so its writes would otherwise be lost silently.
pub(crate) fn warn_open_transactions() {
    for url in PG_POOLS.open_transactions() {
        crate::runtime::warn_open_transaction("pg_execute", &url);
    }
}

/// Connect with TLS support, following libpq `sslmode` semantics:
/// `prefer`(default)/`require` encrypt without verifying the server certificate,
/// `verify-ca`/`verify-full` also verify the certificate, `disable` uses plain TCP.
/// Connecting times out after 30s unless the URL sets `connect_timeout`.
pub(crate) fn connect(db_url: &str) -> Result<Client, String> {
    let mut conn_str = if db_url.starts_with("postgres://") {
        db_url.replacen("postgres://", "postgresql://", 1)
    } else {
        db_url.to_string()
    };
    // tokio-postgres only understands disable/prefer/require
    let mut verify_cert = false;
    for mode in ["sslmode=verify-full", "sslmode=verify-ca"] {
        if conn_str.contains(mode) {
            conn_str = conn_str.replace(mode, "sslmode=require");
            verify_cert = true;
        }
    }
    let tls_config = if verify_cert {
        crate::runtime::tls::client_config()
    } else {
        crate::runtime::tls::client_config_no_verify()
    };
    let mut config: postgres::Config = conn_str.parse().map_err(error_text)?;
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(crate::runtime::network::CONNECT_TIMEOUT);
    }
    config
        .connect(MakeRustlsConnect::new(tls_config?))
        .map_err(error_text)
}

/// `postgres::Error` displays only its kind, such as "db error": append the cause.
pub(crate) fn error_text(e: postgres::Error) -> String {
    match e.source() {
        Some(cause) => format!("{}: {}", e, cause),
        None => e.to_string(),
    }
}

struct PgDriver;

impl Driver<Client, postgres::Error> for PgDriver {
    fn connect(&self, db_url: &str) -> Result<Client, String> {
        connect(db_url)
    }

    fn is_broken(&self, client: &Client, _e: &postgres::Error) -> bool {
        client.is_closed()
    }

    fn error_text(&self, e: postgres::Error) -> String {
        error_text(e)
    }

    fn rollback(&self, client: &mut Client) -> bool {
        client.batch_execute("ROLLBACK").is_ok()
    }
}

/// Run `f`, which runs `sql`, with a cached client for `db_url` that only the current thread
/// uses, connecting when none is idle. The client is taken out of the cache while `f` runs, so no
/// lock is held during network I/O. If a reused client fails because its connection was closed
/// (server restart, idle timeout), it is dropped so the next call reconnects. With `retry`, `f` is
/// also retried once with a new connection: only safe for reads, since a write may have been
/// committed before the connection was lost. Neither happens silently when a transaction was
/// open on it: see [`SessionPool`].
fn with_client<T>(
    db_url: &str,
    sql: &str,
    retry: bool,
    f: impl FnMut(&mut Client) -> Result<T, postgres::Error>,
) -> Result<T, String> {
    PG_POOLS.run(db_url, sql, retry, &PgDriver, f)
}

/// A positional parameter given as text, converted to the type the server inferred for it.
/// `position` is its 1-based `$n` placeholder number; `text` is `None` for a hole in the array,
/// bound as NULL.
#[derive(Debug)]
struct PgParam {
    position: usize,
    text: Option<String>,
}

impl ToSql for PgParam {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        // the driver reports a 0-based index without the value: name the `$n`, value and type
        self.encode(ty, out).map_err(|e| {
            format!(
                "${}: {:?} is not a valid {}: {}",
                self.position,
                self.text.as_deref().unwrap_or(""),
                ty,
                e
            )
            .into()
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

impl PgParam {
    fn encode(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let Some(text) = self.text.as_deref() else {
            return Ok(IsNull::Yes);
        };
        if is_null(text.as_bytes()) {
            return Ok(IsNull::Yes);
        }
        if <&str as ToSql>::accepts(ty) || matches!(ty.kind(), Kind::Enum(_)) {
            // text-like types and enum labels are sent as is
            return text.to_sql(ty, out);
        }
        // an empty (uninitialized) value is NULL for non-text types
        if text.is_empty() {
            return Ok(IsNull::Yes);
        }
        let value = text.trim();
        match *ty {
            Type::BOOL => match value.to_ascii_lowercase().as_str() {
                "t" | "true" | "y" | "yes" | "on" | "1" => true.to_sql(ty, out),
                "f" | "false" | "n" | "no" | "off" | "0" => false.to_sql(ty, out),
                _ => Err(format!("invalid boolean: {}", text).into()),
            },
            Type::CHAR => (value.bytes().next().unwrap_or(0) as i8).to_sql(ty, out),
            Type::INT2 => i16::try_from(parse_integer(value)?)?.to_sql(ty, out),
            Type::INT4 => i32::try_from(parse_integer(value)?)?.to_sql(ty, out),
            Type::INT8 => parse_integer(value)?.to_sql(ty, out),
            Type::OID => u32::try_from(parse_integer(value)?)?.to_sql(ty, out),
            Type::FLOAT4 => value.parse::<f32>()?.to_sql(ty, out),
            Type::FLOAT8 => value.parse::<f64>()?.to_sql(ty, out),
            Type::NUMERIC => match encode_numeric(value) {
                Some(raw) => {
                    out.extend_from_slice(&raw);
                    Ok(IsNull::No)
                }
                None => Err(format!("invalid numeric: {}", text).into()),
            },
            Type::JSON | Type::JSONB => {
                serde_json::from_str::<serde_json::Value>(text)?.to_sql(ty, out)
            }
            Type::UUID => Uuid::parse_str(value)?.to_sql(ty, out),
            Type::INET => match encode_inet(value) {
                Some(raw) => {
                    out.extend_from_slice(&raw);
                    Ok(IsNull::No)
                }
                None => Err(format!("invalid inet: {}", text).into()),
            },
            // `\\x...` is hex, as in the text format of bytea
            Type::BYTEA => match value.strip_prefix("\\x") {
                Some(hex_text) => hex::decode(hex_text)?.to_sql(ty, out),
                None => text.as_bytes().to_sql(ty, out),
            },
            Type::DATE => chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")?.to_sql(ty, out),
            Type::TIME => parse_time(value)?.to_sql(ty, out),
            Type::TIMESTAMP => parse_timestamp(value)?.to_sql(ty, out),
            // without an offset the timestamp is taken as UTC
            Type::TIMESTAMPTZ => match chrono::DateTime::parse_from_rfc3339(value)
                .or_else(|_| chrono::DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%#z"))
            {
                Ok(dt) => dt.with_timezone(&Utc).to_sql(ty, out),
                Err(_) => parse_timestamp(value)?.and_utc().to_sql(ty, out),
            },
            _ => Err(format!(
                "unsupported parameter type, cast it in SQL, e.g. `${}::text::{}`",
                self.position, ty
            )
            .into()),
        }
    }
}

/// Parse an integer, also accepting the integral float forms awk produces, such as `5.0` or `1e3`.
/// The text is converted exactly (see [`crate::runtime::typed_value::parse_int`]), never through `f64`, so a
/// value such as `9007199254740993.0` is not rounded into a different key.
fn parse_integer(value: &str) -> Result<i64, Box<dyn Error + Sync + Send>> {
    crate::runtime::typed_value::parse_int(value).ok_or_else(|| {
        if value.parse::<f64>().is_err() {
            "not a number".into()
        } else {
            "not an integer".into()
        }
    })
}

fn parse_time(text: &str) -> Result<chrono::NaiveTime, chrono::ParseError> {
    chrono::NaiveTime::parse_from_str(text, "%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveTime::parse_from_str(text, "%H:%M"))
}

fn parse_timestamp(text: &str) -> Result<chrono::NaiveDateTime, chrono::ParseError> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .map(|d| d.and_time(chrono::NaiveTime::MIN))
        })
}

fn positional_params(params: &IntMap<Str>) -> Vec<PgParam> {
    crate::runtime::sqlite::positional_params(params)
        .into_iter()
        .enumerate()
        .map(|(i, text)| PgParam {
            position: i + 1,
            text,
        })
        .collect()
}

pub(crate) fn pg_query<'a>(db_url: &str, sql: &str, params: &IntMap<Str>) -> IntMap<Str<'a>> {
    let map: IntMap<Str> = IntMap::default();
    let params = positional_params(params);
    let params: Vec<&(dyn ToSql + Sync)> =
        params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
    let retry = is_read_only_sql(sql, Dialect::Postgres);
    let rows = match with_client(db_url, sql, retry, |client| client.query(sql, &params)) {
        Ok(rows) => rows,
        Err(e) => {
            stdlib_warning("pg_query", e);
            return map;
        }
    };
    let mut unsupported = UnsupportedColumns::default();
    for (index, row) in (1..).zip(rows) {
        let mut items: Vec<String> = vec![];
        for i in 0..row.len() {
            let text_value = if is_null_column(&row, i) {
                null_input().to_string()
            } else {
                reflective_get(&row, i, &mut unsupported)
            };
            items.push(text_value);
        }
        let v2: Vec<&str> = items.iter().map(|s| s as &str).collect();
        map.insert(index, Str::from(vec_to_csv(&v2)));
    }
    map
}

/// Runs `sql` and returns the number of rows it changed. With parameters `sql` is a single
/// statement (a prepared statement). Without, it may hold several statements separated by `;`
/// (e.g. `BEGIN; ...; COMMIT`), run with the simple query protocol as `psql` does, and the rows
/// of all of them are added up. As for `sqlite_execute` and `mysql_execute`, the first failing
/// statement stops the run; outside of an explicit transaction the statements of one call are
/// applied together or not at all, and a transaction the call opened is rolled back when it fails.
pub(crate) fn pg_execute(db_url: &str, sql: &str, params: &IntMap<Str>) -> Int {
    let params = positional_params(params);
    let params: Vec<&(dyn ToSql + Sync)> =
        params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
    let result = if params.is_empty() {
        with_client(db_url, sql, false, |client| {
            client.simple_query(sql).map(|messages| changed_rows(&messages))
        })
    } else {
        with_client(db_url, sql, false, |client| client.execute(sql, &params))
    };
    match result {
        Ok(n) => n as Int,
        Err(e) => {
            crate::runtime::db_write_failed("pg_execute", e);
            0
        }
    }
}

/// The rows changed (or returned) by the statements of a simple query, added up.
fn changed_rows(messages: &[SimpleQueryMessage]) -> u64 {
    messages
        .iter()
        .map(|m| match m {
            SimpleQueryMessage::CommandComplete(n) => *n,
            _ => 0,
        })
        .sum()
}

/// Accepts any value: tells NULL apart from the empty string.
struct Present;

impl<'a> FromSql<'a> for Present {
    fn from_sql(_: &Type, _: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Present)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
}

struct PgDate(String);

impl<'a> FromSql<'a> for PgDate {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw == i32::MAX.to_be_bytes().as_slice() {
            return Ok(PgDate("infinity".to_string()));
        }
        if raw == i32::MIN.to_be_bytes().as_slice() {
            return Ok(PgDate("-infinity".to_string()));
        }
        let value = <time::Date as FromSql>::from_sql(ty, raw)?;
        Ok(PgDate(value.to_string()))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::DATE
    }
}

/// `time` value formatted like PostgreSQL's text output: `HH:MM:SS`, with the fractional
/// seconds (trailing zeros trimmed) only when non-zero. Decoded from the raw wire value
/// (microseconds since midnight) so that `24:00:00` is supported too.
struct PgTime(String);

impl<'a> FromSql<'a> for PgTime {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        let bytes: [u8; 8] = raw.try_into().map_err(|_| "invalid time value")?;
        let micros = i64::from_be_bytes(bytes);
        if !(0..=86_400_000_000).contains(&micros) {
            return Err("invalid time value".into());
        }
        Ok(PgTime(format_pg_time(micros)))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIME
    }
}

fn format_pg_time(micros: i64) -> String {
    let secs = micros / 1_000_000;
    let frac = micros % 1_000_000;
    let mut text = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if frac != 0 {
        let digits = format!("{frac:06}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    text
}

struct PgTimestamp(String);

impl<'a> FromSql<'a> for PgTimestamp {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw == i64::MAX.to_be_bytes().as_slice() {
            return Ok(PgTimestamp("infinity".to_string()));
        }
        if raw == i64::MIN.to_be_bytes().as_slice() {
            return Ok(PgTimestamp("-infinity".to_string()));
        }
        let value = <chrono::NaiveDateTime as FromSql>::from_sql(ty, raw)?;
        Ok(PgTimestamp(value.to_string()))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMP
    }
}

struct PgTimestamptz(String);

impl<'a> FromSql<'a> for PgTimestamptz {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        if raw == i64::MAX.to_be_bytes().as_slice() {
            return Ok(PgTimestamptz("infinity".to_string()));
        }
        if raw == i64::MIN.to_be_bytes().as_slice() {
            return Ok(PgTimestamptz("-infinity".to_string()));
        }
        let value = <chrono::DateTime<Utc> as FromSql>::from_sql(ty, raw)?;
        Ok(PgTimestamptz(format!("{}+00", value.naive_utc())))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMPTZ
    }
}

/// Whether column `index` of `row` is NULL.
pub(crate) fn is_null_column(row: &postgres::Row, index: usize) -> bool {
    row.try_get::<_, Option<Present>>(index)
        .ok()
        .flatten()
        .is_none()
}

/// Text representation of an `inet`/`cidr` value decoded from the binary wire format,
/// formatted like PostgreSQL's text output: `inet` omits a full-length mask, `cidr` always has it.
struct PgInet(String);

impl<'a> FromSql<'a> for PgInet {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        decode_inet(raw)
            .map(PgInet)
            .ok_or_else(|| "invalid inet value".into())
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INET || *ty == Type::CIDR
    }
}

/// Wire format: family (2 = IPv4, 3 = IPv6), mask bits, is_cidr, address length, address bytes.
fn decode_inet(raw: &[u8]) -> Option<String> {
    let [family, bits, is_cidr, len, addr @ ..] = raw else {
        return None;
    };
    let (ip, max_bits): (std::net::IpAddr, u8) = match (*family, *len, addr.len()) {
        (2, 4, 4) => (<[u8; 4]>::try_from(addr).ok()?.into(), 32),
        (3, 16, 16) => (<[u8; 16]>::try_from(addr).ok()?.into(), 128),
        _ => return None,
    };
    if *bits > max_bits {
        return None;
    }
    if *is_cidr == 0 && *bits == max_bits {
        Some(ip.to_string())
    } else {
        Some(format!("{}/{}", ip, bits))
    }
}

/// Encode `addr` or `addr/mask` as an `inet` value in the binary wire format.
fn encode_inet(text: &str) -> Option<Vec<u8>> {
    let (addr, mask) = match text.split_once('/') {
        Some((addr, mask)) => (addr, Some(mask)),
        None => (text, None),
    };
    let (family, max_bits, octets): (u8, u8, Vec<u8>) = match addr.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(v4) => (2, 32, v4.octets().to_vec()),
        std::net::IpAddr::V6(v6) => (3, 128, v6.octets().to_vec()),
    };
    let bits = match mask {
        Some(mask) => mask.parse::<u8>().ok().filter(|b| *b <= max_bits)?,
        None => max_bits,
    };
    let mut raw = vec![family, bits, 0, octets.len() as u8];
    raw.extend_from_slice(&octets);
    Some(raw)
}

/// Text representation of a `numeric` value decoded from the binary wire format.
struct PgNumeric(String);

impl<'a> FromSql<'a> for PgNumeric {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        decode_numeric(raw)
            .map(PgNumeric)
            .ok_or_else(|| "invalid numeric value".into())
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

/// Enum value, sent as its label text on the wire.
struct PgEnum(String);

impl<'a> FromSql<'a> for PgEnum {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(PgEnum(std::str::from_utf8(raw)?.to_string()))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Enum(_))
    }
}

/// Binary wire format of a `numeric` from decimal text such as `-12.50`: base 10000 digits with
/// the weight of the first one; the inverse of `decode_numeric`.
fn encode_numeric(text: &str) -> Option<Vec<u8>> {
    let (negative, body) = match text.strip_prefix('-') {
        Some(body) => (true, body),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let header = |ndigits: usize, weight: i16, sign: u16, dscale: u16| {
        let mut raw = Vec::with_capacity(8 + ndigits * 2);
        raw.extend((ndigits as u16).to_be_bytes());
        raw.extend(weight.to_be_bytes());
        raw.extend(sign.to_be_bytes());
        raw.extend(dscale.to_be_bytes());
        raw
    };
    if body.eq_ignore_ascii_case("nan") {
        return Some(header(0, 0, 0xC000, 0));
    }
    let (int_part, frac_part) = body.split_once('.').unwrap_or((body, ""));
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part
            .bytes()
            .chain(frac_part.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int_part = int_part.trim_start_matches('0');
    let dscale = u16::try_from(frac_part.len()).ok()?;
    // pad the integer part on the left and the fraction on the right to groups of 4 digits
    let int_pad = (4 - int_part.len() % 4) % 4;
    let frac_pad = (4 - frac_part.len() % 4) % 4;
    let text = format!(
        "{}{}{}{}",
        "0".repeat(int_pad),
        int_part,
        frac_part,
        "0".repeat(frac_pad)
    );
    let mut digits: Vec<u16> = text
        .as_bytes()
        .chunks(4)
        .map(|group| group.iter().fold(0, |n, b| n * 10 + (b - b'0') as u16))
        .collect();
    let mut weight = ((int_pad + int_part.len()) / 4) as i64 - 1;
    let leading_zeros = digits.iter().take_while(|&&d| d == 0).count();
    digits.drain(..leading_zeros);
    weight -= leading_zeros as i64;
    while digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        weight = 0;
    }
    let sign = if negative && !digits.is_empty() {
        0x4000
    } else {
        0
    };
    let mut raw = header(digits.len(), i16::try_from(weight).ok()?, sign, dscale);
    for d in digits {
        raw.extend(d.to_be_bytes());
    }
    Some(raw)
}

fn decode_numeric(raw: &[u8]) -> Option<String> {
    let read_u16 = |pos: usize| {
        raw.get(pos..pos + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let ndigits = read_u16(0)? as usize;
    let weight = read_u16(2)? as i16 as i32;
    let sign = read_u16(4)?;
    let dscale = read_u16(6)? as usize;
    match sign {
        0xC000 => return Some("NaN".to_string()),
        0xD000 => return Some("Infinity".to_string()),
        0xF000 => return Some("-Infinity".to_string()),
        _ => {}
    }
    let digits = (0..ndigits)
        .map(|i| read_u16(8 + i * 2))
        .collect::<Option<Vec<u16>>>()?;
    let digit = |i: i32| {
        if i >= 0 {
            digits.get(i as usize).copied().unwrap_or(0)
        } else {
            0
        }
    };
    let mut text = String::new();
    if sign == 0x4000 {
        text.push('-');
    }
    if weight < 0 {
        text.push('0');
    } else {
        for i in 0..=weight {
            if i == 0 {
                write!(text, "{}", digit(i)).ok()?;
            } else {
                write!(text, "{:04}", digit(i)).ok()?;
            }
        }
    }
    if dscale > 0 {
        let mut frac = String::new();
        let mut i = weight + 1;
        while frac.len() < dscale {
            write!(frac, "{:04}", digit(i)).ok()?;
            i += 1;
        }
        frac.truncate(dscale);
        text.push('.');
        text.push_str(&frac);
    }
    Some(text)
}

/// Columns of one query whose unsupported type was already reported by
/// [`warn_unsupported_type`]: the warning (and `ERRNO`) is given on the first row only, not on
/// every row of a large result.
#[derive(Default)]
pub(crate) struct UnsupportedColumns(Vec<bool>);

impl UnsupportedColumns {
    /// Whether column `index` is reported for the first time in this query.
    fn first(&mut self, index: usize) -> bool {
        if self.0.len() <= index {
            self.0.resize(index + 1, false);
        }
        !std::mem::replace(&mut self.0[index], true)
    }
}

/// Warn that a column of a type zawk can't decode is read as an empty string, so the developer
/// casts it to text in the SQL instead of getting empty data. Called once per column and query
/// (see [`UnsupportedColumns`]).
fn warn_unsupported_type(column: &postgres::Column) {
    fn type_name(ty: &Type) -> String {
        match ty.kind() {
            // arrays are named `_int4` in pg_type, show them as `int4[]`
            Kind::Array(inner) => format!("{}[]", type_name(inner)),
            _ if ty.schema() == "pg_catalog" || ty.schema() == "public" => ty.name().to_string(),
            _ => format!("{}.{}", ty.schema(), ty.name()),
        }
    }
    stdlib_warning(
        "postgres",
        format!(
            "column \"{}\" has unsupported type {}, read as empty string; \
             cast it to text in the SQL, e.g. `col::text`",
            column.name(),
            type_name(column.type_())
        ),
    );
}

/// The value of column `index` of `row` as text; `unsupported` remembers, across the rows of one
/// query, the columns already reported as of an unsupported type.
pub(crate) fn reflective_get(
    row: &postgres::Row,
    index: usize,
    unsupported: &mut UnsupportedColumns,
) -> String {
    let column_type = row.columns().get(index).map(|c| c.type_().name()).unwrap();
    // see https://docs.rs/sqlx/0.8.2/sqlx/postgres/types/index.html
    let value = match column_type {
        "bool" => {
            // awk truthiness: the text "false" is a true value, so booleans are 1/0 like sqlite,
            // mysql and parquet
            let v: Option<bool> = row.get(index);
            v.map(|v| if v { "1" } else { "0" }.to_string())
        }
        "varchar" | "bpchar" | "text" | "name" => {
            let v: Option<String> = row.get(index);
            v
        }
        "char" => {
            let v: Option<i8> = row.get(index);
            v.map(|v| String::from((v as u8) as char))
        }
        "int2" | "smallserial" | "smallint" => {
            let v: Option<i16> = row.get(index);
            v.map(|v| v.to_string())
        }
        "int" | "int4" | "serial" => {
            let v: Option<i32> = row.get(index);
            v.map(|v| v.to_string())
        }
        "int8" | "bigserial" | "bigint" => {
            let v: Option<i64> = row.get(index);
            v.map(|v| v.to_string())
        }
        "float4" | "real" => {
            let v: Option<f32> = row.get(index);
            v.map(f32_to_text)
        }
        "float8" | "double precision" => {
            let v: Option<f64> = row.get(index);
            v.map(float_to_text)
        }
        "date" => {
            let v: Option<PgDate> = row.try_get(index).ok().flatten();
            v.map(|v| v.0)
        }
        "time" => {
            let v: Option<PgTime> = row.try_get(index).ok().flatten();
            v.map(|v| v.0)
        }
        "timestamp" => {
            let v: Option<PgTimestamp> = row.try_get(index).ok().flatten();
            v.map(|v| v.0)
        }
        "timestamptz" => {
            let v: Option<PgTimestamptz> = row.try_get(index).ok().flatten();
            v.map(|v| v.0)
        }
        "numeric" => {
            let v: Option<PgNumeric> = row.get(index);
            v.map(|v| v.0)
        }
        "json" | "jsonb" => {
            // with-serde_json feature is needed for this
            let v: Option<serde_json::Value> = row.get(index);
            v.map(|v| v.to_string())
        }
        "bytea" => {
            let v: Option<Vec<u8>> = row.get(index);
            v.map(|v| format!("\\x{}", hex::encode(v)))
        }
        "oid" => {
            let v: Option<u32> = row.get(index);
            v.map(|v| v.to_string())
        }
        "inet" | "cidr" => {
            let v: Option<PgInet> = row.get(index);
            v.map(|v| v.0)
        }
        "uuid" => {
            let v: Option<Uuid> = row.get(index);
            v.map(|v| v.to_string())
        }
        // enums and text-compatible types (citext etc.), otherwise empty with a warning
        &_ => {
            let value = match row.columns()[index].type_().kind() {
                Kind::Enum(_) => row.try_get::<_, Option<PgEnum>>(index).map(|v| v.map(|v| v.0)),
                _ => row.try_get::<_, Option<String>>(index),
            };
            match value {
                Ok(v) => v,
                Err(_) => {
                    if unsupported.first(index) {
                        warn_unsupported_type(&row.columns()[index]);
                    }
                    None
                }
            }
        }
    };
    value.unwrap_or("".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spike() {}

    #[test]
    fn integer_parameters_are_exact() {
        assert_eq!(parse_integer("42").unwrap(), 42);
        assert_eq!(parse_integer("1e3").unwrap(), 1000);
        assert_eq!(parse_integer("-2.0").unwrap(), -2);
        assert_eq!(parse_integer("9223372036854775807.0").unwrap(), i64::MAX);
        assert_eq!(parse_integer("-9223372036854775808.0").unwrap(), i64::MIN);
        // not rounded through f64
        assert_eq!(parse_integer("9007199254740993.0").unwrap(), 9007199254740993);
        assert!(parse_integer("1.00000000000000001").is_err());
        assert!(parse_integer("-9223372036854775809").is_err());
        assert!(parse_integer("9223372036854775808.0").is_err());
        assert!(parse_integer("1.5").is_err());
        assert!(parse_integer("1e400").is_err());
        assert_eq!(parse_integer("abc").unwrap_err().to_string(), "not a number");
        assert_eq!(parse_integer("1.5").unwrap_err().to_string(), "not an integer");
    }

    #[test]
    fn unsupported_column_reported_once() {
        let mut unsupported = UnsupportedColumns::default();
        assert!(unsupported.first(3));
        assert!(!unsupported.first(3));
        assert!(unsupported.first(0));
        assert!(!unsupported.first(0));
        assert!(!unsupported.first(3));
    }

    #[test]
    fn inet_wire_format() {
        // inet keeps a partial mask, omits a full one; cidr always shows it
        assert_eq!(decode_inet(&[2, 24, 0, 4, 192, 168, 0, 0]).unwrap(), "192.168.0.0/24");
        assert_eq!(decode_inet(&[2, 32, 0, 4, 10, 0, 0, 1]).unwrap(), "10.0.0.1");
        assert_eq!(decode_inet(&[2, 32, 1, 4, 10, 0, 0, 1]).unwrap(), "10.0.0.1/32");
        let mut v6 = vec![3, 64, 0, 16, 0x20, 0x01, 0x0d, 0xb8];
        v6.extend([0; 12]);
        assert_eq!(decode_inet(&v6).unwrap(), "2001:db8::/64");
        assert!(decode_inet(&[2, 33, 0, 4, 1, 2, 3, 4]).is_none());
        assert!(decode_inet(&[2, 24, 0, 4, 1, 2]).is_none());
        // round trip through the encoder
        for text in ["192.168.0.0/24", "10.0.0.1", "2001:db8::/64", "::1"] {
            assert_eq!(decode_inet(&encode_inet(text).unwrap()).unwrap(), text);
        }
        assert_eq!(decode_inet(&encode_inet("10.0.0.1/32").unwrap()).unwrap(), "10.0.0.1");
        assert!(encode_inet("10.0.0.1/33").is_none());
        assert!(encode_inet("not-an-ip").is_none());
    }

    #[test]
    fn postgres_time_text_format() {
        let time = |micros: i64| PgTime::from_sql(&Type::TIME, &micros.to_be_bytes()).unwrap().0;
        assert_eq!(time(0), "00:00:00");
        assert_eq!(time(3_723_000_000), "01:02:03");
        assert_eq!(time(3_723_500_000), "01:02:03.5");
        assert_eq!(time(3_723_000_123), "01:02:03.000123");
        assert_eq!(time(86_399_999_999), "23:59:59.999999");
        assert_eq!(time(86_400_000_000), "24:00:00");
        assert!(PgTime::from_sql(&Type::TIME, &(-1i64).to_be_bytes()).is_err());
        assert!(PgTime::from_sql(&Type::TIME, &[0, 1]).is_err());
    }

    #[test]
    fn postgres_infinity_date_and_timestamp_wire_values() {
        assert_eq!(
            PgDate::from_sql(&Type::DATE, &i32::MAX.to_be_bytes())
                .unwrap()
                .0,
            "infinity"
        );
        assert_eq!(
            PgDate::from_sql(&Type::DATE, &i32::MIN.to_be_bytes())
                .unwrap()
                .0,
            "-infinity"
        );
        assert_eq!(
            PgTimestamp::from_sql(&Type::TIMESTAMP, &i64::MAX.to_be_bytes())
                .unwrap()
                .0,
            "infinity"
        );
        assert_eq!(
            PgTimestamp::from_sql(&Type::TIMESTAMP, &i64::MIN.to_be_bytes())
                .unwrap()
                .0,
            "-infinity"
        );
        assert_eq!(
            PgTimestamptz::from_sql(&Type::TIMESTAMPTZ, &i64::MAX.to_be_bytes())
                .unwrap()
                .0,
            "infinity"
        );
        assert_eq!(
            PgTimestamptz::from_sql(&Type::TIMESTAMPTZ, &i64::MIN.to_be_bytes())
                .unwrap()
                .0,
            "-infinity"
        );
    }

    fn numeric_raw(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut raw = vec![];
        raw.extend((digits.len() as u16).to_be_bytes());
        raw.extend(weight.to_be_bytes());
        raw.extend(sign.to_be_bytes());
        raw.extend(dscale.to_be_bytes());
        for d in digits {
            raw.extend(d.to_be_bytes());
        }
        raw
    }

    #[test]
    fn test_decode_numeric() {
        // 12345.678
        assert_eq!(
            decode_numeric(&numeric_raw(1, 0, 3, &[1, 2345, 6780])).unwrap(),
            "12345.678"
        );
        // -0.00012
        assert_eq!(
            decode_numeric(&numeric_raw(-2, 0, 8, &[1200])).unwrap(),
            "0.00001200"
        );
        assert_eq!(
            decode_numeric(&numeric_raw(-1, 0x4000, 5, &[1, 2000])).unwrap(),
            "-0.00012"
        );
        // 100000000 (trailing zero groups stripped)
        assert_eq!(
            decode_numeric(&numeric_raw(2, 0, 0, &[1])).unwrap(),
            "100000000"
        );
        // 0.00
        assert_eq!(decode_numeric(&numeric_raw(0, 0, 2, &[])).unwrap(), "0.00");
        assert_eq!(
            decode_numeric(&numeric_raw(0, 0xC000, 0, &[])).unwrap(),
            "NaN"
        );
    }

    #[test]
    fn test_encode_numeric() {
        for text in [
            "12345.678",
            "0.00012",
            "-0.00012",
            "100000000",
            "0.00",
            "3.14",
            "-12.50",
            "0",
            "7",
            "NaN",
        ] {
            assert_eq!(
                decode_numeric(&encode_numeric(text).unwrap()).unwrap(),
                text
            );
        }
        assert_eq!(
            decode_numeric(&encode_numeric("+007.10").unwrap()).unwrap(),
            "7.10"
        );
        assert_eq!(
            decode_numeric(&encode_numeric(".5").unwrap()).unwrap(),
            "0.5"
        );
        assert_eq!(decode_numeric(&encode_numeric("-0").unwrap()).unwrap(), "0");
        for text in ["", ".", "abc", "1e5", "1.2.3", "--1"] {
            assert!(encode_numeric(text).is_none(), "{}", text);
        }
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_query() {
        let sql = "SELECT name FROM people";
        let db_url = "postgres://postgres:123456@127.0.0.1:15432/demo_db";
        let rows = pg_query(db_url, sql, &IntMap::default());
        for key in rows.to_vec() {
            let value = rows.get(&key);
            println!("{}: {}", key, value.to_string());
        }
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_query_bool() {
        let db_url = "postgres://postgres:123456@127.0.0.1:15432/demo_db";
        let rows = pg_query(db_url, "select true, false", &IntMap::default());
        assert_eq!(rows.get(&1).to_string(), "1,0");
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_delete_row() {
        let sql = "delete from people where id = 11";
        let db_url = "postgres://postgres:123456@127.0.0.1:15432/demo_db";
        let _ = pg_execute(db_url, sql, &IntMap::default());
    }
}
