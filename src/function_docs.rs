//! Reference documentation of the builtin functions, used by `zawk functions [--json]`.
//!
//! Every public builtin (the keys of `builtins::FUNCTIONS`) must have an entry here: this is
//! checked by the tests below, which also check that `info/stdlib.md` mentions every function.
//!
//! A signature is written as `name(p1: type, p2: type[, p3: type[, p4: type]]) -> type`: the
//! parameters after the first `[` are optional. Types are `str`, `int`, `float`, `num`, `bool`
//! (an int `0` or `1`), `any`, `array` (any array) or `map[K]V` (an array with K keys and V
//! values), and `void` for a function without a meaningful return value.

use serde_json::{Value, json};

pub(crate) struct FunctionDoc {
    pub name: &'static str,
    pub category: &'static str,
    pub signature: &'static str,
    pub summary: &'static str,
    pub example: &'static str,
}

pub(crate) struct Param {
    pub name: String,
    pub ty: String,
    pub optional: bool,
}

const fn d(
    name: &'static str,
    category: &'static str,
    signature: &'static str,
    summary: &'static str,
    example: &'static str,
) -> FunctionDoc {
    FunctionDoc {
        name,
        category,
        signature,
        summary,
        example,
    }
}

const TEXT: &str = "Text";
const ESCAPE: &str = "Escape";
const PARSER: &str = "Parser";
const ID: &str = "ID";
const ARRAY: &str = "Array";
const MATH: &str = "Math";
const DECIMAL: &str = "Decimal";
const BITWISE: &str = "Bitwise";
const DATETIME: &str = "Date/Time";
const COLOR: &str = "Color";
const FAKE: &str = "Fake";
const DECISION: &str = "Decision";
const JSON: &str = "JSON";
const CSV: &str = "CSV";
const XML: &str = "XML";
const HTML: &str = "HTML";
const ENCODING: &str = "Encoding";
const CRYPTO: &str = "Crypto";
const KV: &str = "KV";
const NETWORK: &str = "Network";
const DATABASE: &str = "Database";
const OS: &str = "OS";
const IO: &str = "I/O";
const MISC: &str = "Misc";
const DATAFRAME: &str = "DataFrame";

/// The categories, in the order of the reference.
pub(crate) const CATEGORIES: &[&str] = &[
    TEXT, ESCAPE, PARSER, ID, ARRAY, MATH, DECIMAL, BITWISE, DATETIME, COLOR, FAKE, DECISION, JSON,
    CSV, XML, HTML, ENCODING, CRYPTO, KV, NETWORK, DATABASE, OS, IO, MISC, DATAFRAME,
];

/// The name of a category on the command line: lowercase letters and digits only, e.g.
/// `datetime` for "Date/Time" and `io` for "I/O".
pub(crate) fn category_slug(category: &str) -> String {
    category
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The category named `name` (a slug or the category itself, case-insensitive).
pub(crate) fn category_by_name(name: &str) -> Option<&'static str> {
    let slug = category_slug(name);
    CATEGORIES
        .iter()
        .copied()
        .find(|c| !slug.is_empty() && category_slug(c) == slug)
}

pub(crate) static FUNCTION_DOCS: &[FunctionDoc] = &[
    // Text
    d(
        "length",
        TEXT,
        "length([x: any]) -> int",
        "Number of characters of x (default $0), or number of elements of an array.",
        r#"length("你好")"#,
    ),
    d(
        "strlen",
        TEXT,
        "strlen(s: str) -> int",
        "Byte length of s.",
        r#"strlen("你好")"#,
    ),
    d(
        "char_at",
        TEXT,
        "char_at(s: str, i: int) -> str",
        "Character at 1-based index i, empty if out of range.",
        r#"char_at("abc", 2)"#,
    ),
    d(
        "chars",
        TEXT,
        "chars(s: str) -> map[int]str",
        "Characters of s as an array, starting from 1.",
        r#"chars("abc")"#,
    ),
    d(
        "match",
        TEXT,
        "match(s: str, re: str[, arr: array]) -> int",
        "Position of the first match of re in s (0 if none); sets RSTART/RLENGTH, and the groups into arr (named groups `(?P<n>...)` also as arr[\"n\"]).",
        r#"match("foo123", /[0-9]+/)"#,
    ),
    d(
        "substr",
        TEXT,
        "substr(s: str, i: int[, n: int]) -> str",
        "Substring of s starting at 1-based character i, n characters or to the end.",
        r#"substr("hello", 2, 3)"#,
    ),
    d(
        "sub",
        TEXT,
        "sub(re: str, repl: str[, target: str]) -> int",
        "Replace the first match of re in target (default $0) in place; returns the number of replacements.",
        r#"sub(/o/, "0", s)"#,
    ),
    d(
        "gsub",
        TEXT,
        "gsub(re: str, repl: str[, target: str]) -> int",
        "Replace all matches of re in target (default $0) in place; returns the number of replacements.",
        r#"gsub(/o/, "0", s)"#,
    ),
    d(
        "gensub",
        TEXT,
        "gensub(re: str, repl: str, how: str[, target: str]) -> str",
        "gawk gensub: return target (default $0) with the how-th (or \"g\" all) matches replaced, \\1..\\9 refer to groups.",
        r#"gensub(/(a)(b)/, "\\2\\1", "g", "abab")"#,
    ),
    d(
        "index",
        TEXT,
        "index(s: str, t: str) -> int",
        "1-based character position of the first occurrence of t in s, 0 if absent.",
        r#"index("abcabc", "b")"#,
    ),
    d(
        "last_index",
        TEXT,
        "last_index(s: str, t: str) -> int",
        "1-based character position of the last occurrence of t in s, 0 if absent.",
        r#"last_index("abcabc", "b")"#,
    ),
    d(
        "split",
        TEXT,
        "split(s: str, arr: array[, fs: str[, seps: array]]) -> int",
        "Split s by fs (default FS) into arr, and the separators into seps (seps[i] follows arr[i]); returns the number of elements.",
        r#"split("a,b,c", arr, ",")"#,
    ),
    d(
        "patsplit",
        TEXT,
        "patsplit(s: str, arr: array, re: str[, seps: array]) -> int",
        "Split s into the matches of re (arr) and the text between them (seps[0] precedes arr[1], seps[i] follows arr[i]); returns the number of matches.",
        r#"patsplit("a1b22c", arr, /[0-9]+/)"#,
    ),
    d(
        "last_part",
        TEXT,
        "last_part(s: str[, sep: str]) -> str",
        "Last part of s split by sep; without sep, `/` is tried and then `.`.",
        r#"last_part("a/b/c")"#,
    ),
    d(
        "sprintf",
        TEXT,
        "sprintf(fmt: str, args: any...) -> str",
        "Format args according to the printf format fmt.",
        r#"sprintf("%05.2f", 3.14159)"#,
    ),
    d(
        "hex",
        TEXT,
        "hex(s: str) -> int",
        "Parse a hexadecimal number such as 0xFF or ff (64 bits, wrapping), 0 otherwise.",
        r#"hex("0xFF")"#,
    ),
    d(
        "join_fields",
        TEXT,
        "join_fields(i: int, j: int[, sep: str]) -> str",
        "Join columns i..j (inclusive) with sep (default OFS); i and j must be >= 1 (no negative indexes as in $(-1)), j is clamped to NF.",
        r#"join_fields(2, 4, "-")"#,
    ),
    d(
        "join_csv",
        TEXT,
        "join_csv(i: int, j: int) -> str",
        "Join columns i..j as a CSV row.",
        "join_csv(1, 3)",
    ),
    d(
        "join_tsv",
        TEXT,
        "join_tsv(i: int, j: int) -> str",
        "Join columns i..j as a TSV row.",
        "join_tsv(1, 3)",
    ),
    d(
        "tolower",
        TEXT,
        "tolower(s: str) -> str",
        "Lowercase s.",
        r#"tolower("HeLLo")"#,
    ),
    d(
        "toupper",
        TEXT,
        "toupper(s: str) -> str",
        "Uppercase s.",
        r#"toupper("HeLLo")"#,
    ),
    d(
        "trim",
        TEXT,
        "trim(s: str[, chars: str]) -> str",
        "Remove whitespace, or any of chars, from both ends of s.",
        r#"trim("[hello]", "[]")"#,
    ),
    d(
        "ltrim",
        TEXT,
        "ltrim(s: str[, chars: str]) -> str",
        "Remove whitespace, or any of chars, from the start of s.",
        r#"ltrim("xxhixx", "x")"#,
    ),
    d(
        "rtrim",
        TEXT,
        "rtrim(s: str[, chars: str]) -> str",
        "Remove whitespace, or any of chars, from the end of s.",
        r#"rtrim("xxhixx", "x")"#,
    ),
    d(
        "truncate",
        TEXT,
        "truncate(s: str, len: int[, suffix: str]) -> str",
        "Truncate s to len characters, ending with suffix (default \"...\") when cut.",
        r#"truncate("hello world", 8)"#,
    ),
    d(
        "capitalize",
        TEXT,
        "capitalize(s: str) -> str",
        "Uppercase the first character.",
        r#"capitalize("hello")"#,
    ),
    d(
        "uncapitalize",
        TEXT,
        "uncapitalize(s: str) -> str",
        "Lowercase the first character.",
        r#"uncapitalize("Hello")"#,
    ),
    d(
        "camel_case",
        TEXT,
        "camel_case(s: str) -> str",
        "Convert to camelCase.",
        r#"camel_case("hello world")"#,
    ),
    d(
        "kebab_case",
        TEXT,
        "kebab_case(s: str) -> str",
        "Convert to kebab-case.",
        r#"kebab_case("hello world")"#,
    ),
    d(
        "snake_case",
        TEXT,
        "snake_case(s: str) -> str",
        "Convert to snake_case.",
        r#"snake_case("hello world")"#,
    ),
    d(
        "title_case",
        TEXT,
        "title_case(s: str) -> str",
        "Convert to Title Case: words are split only by whitespace and punctuation (an apostrophe inside a word is kept), then the first letter of each word is uppercased and the rest kept as is, e.g. `hello wORLD` -> `Hello WORLD`, `NASA launch` -> `NASA Launch`.",
        r#"title_case("hello world")"#,
    ),
    d(
        "pascal_case",
        TEXT,
        "pascal_case(s: str) -> str",
        "Convert to PascalCase.",
        r#"pascal_case("hello_world")"#,
    ),
    d(
        "isint",
        TEXT,
        "isint(x: any) -> bool",
        "1 if x is an integer (or integer text).",
        r#"isint("123")"#,
    ),
    d(
        "isnum",
        TEXT,
        "isnum(x: any) -> bool",
        "1 if x is a number, or text that converts to one by strnum rules (bare \"inf\"/\"nan\" do not).",
        r#"isnum("1234.01")"#,
    ),
    d(
        "isnull",
        TEXT,
        "isnull(s: str) -> bool",
        "1 if s is the `--null` text, i.e. a NULL read from a database, JSON Lines, Parquet or Avro input; always 0 without `--null`.",
        r#"isnull($3)"#,
    ),
    d(
        "is",
        TEXT,
        "is(format: str, s: str) -> bool",
        "Validate s against a format: email, url, phone, ip, ipv4, ipv6, date, uuid, json, idcard_cn.",
        r#"is("email", "demo@example.com")"#,
    ),
    d(
        "starts_with",
        TEXT,
        "starts_with(s: str, prefix: str) -> bool",
        "1 if s starts with prefix.",
        r#"starts_with("https://a.com", "https://")"#,
    ),
    d(
        "ends_with",
        TEXT,
        "ends_with(s: str, suffix: str) -> bool",
        "1 if s ends with suffix.",
        r#"ends_with("a.com", ".com")"#,
    ),
    d(
        "contains",
        TEXT,
        "contains(s: str, t: str) -> bool",
        "1 if s contains t.",
        r#"contains("https://a.com", "//")"#,
    ),
    d(
        "eq_ignore_case",
        TEXT,
        "eq_ignore_case(a: str, b: str) -> bool",
        "1 if a and b are equal ignoring case.",
        r#"eq_ignore_case("Hello", "hELLO")"#,
    ),
    d(
        "mask",
        TEXT,
        "mask(s: str) -> str",
        "Mask the middle of sensitive text (email, phone, ...) with `*`.",
        r#"mask("abc@example.com")"#,
    ),
    d(
        "pad",
        TEXT,
        "pad(s: str, len: int[, fill: str]) -> str",
        "Pad both sides of s to len characters with the first char of fill (default space); s is returned unchanged if already len or longer.",
        r#"pad("hi", 6, "*")"#,
    ),
    d(
        "pad_start",
        TEXT,
        "pad_start(s: str, len: int[, fill: str]) -> str",
        "Pad the start of s to len characters with the first char of fill (default space); s is returned unchanged if already len or longer.",
        r#"pad_start("hi", 5, "*")"#,
    ),
    d(
        "pad_end",
        TEXT,
        "pad_end(s: str, len: int[, fill: str]) -> str",
        "Pad the end of s to len characters with the first char of fill (default space); s is returned unchanged if already len or longer.",
        r#"pad_end("hi", 5, "*")"#,
    ),
    d(
        "strcmp",
        TEXT,
        "strcmp(a: str, b: str) -> int",
        "Compare texts: -1, 0 or 1.",
        r#"strcmp("a", "b")"#,
    ),
    d(
        "similar",
        TEXT,
        "similar(a: str, b: str) -> float",
        "Jaro-Winkler similarity of the texts, from 0 (different) to 1 (the same); a common prefix counts more.",
        r#"similar("martha", "marhta")"#,
    ),
    d(
        "lines",
        TEXT,
        "lines(s: str) -> map[int]str",
        "Non-empty lines of s.",
        r#"lines("a\nb")"#,
    ),
    d(
        "words",
        TEXT,
        "words(s: str) -> map[int]str",
        "Words of s (CJK characters are separate words).",
        r#"words("hello world? 你好")"#,
    ),
    d(
        "repeat",
        TEXT,
        "repeat(s: str, n: int) -> str",
        "Repeat s n times.",
        r#"repeat("*", 3)"#,
    ),
    d(
        "reverse",
        TEXT,
        "reverse(s: str) -> str",
        "The characters of s in reverse order (grapheme clusters kept whole).",
        r#"reverse("hello")"#,
    ),
    d(
        "nfc_normalize",
        TEXT,
        "nfc_normalize(s: str) -> str",
        "s in Unicode Normalization Form C (a letter and its combining marks composed into one character), so that text from different sources compares and sorts alike.",
        r#"nfc_normalize("cafe\xcc\x81") == "café""#,
    ),
    d(
        "normalize_space",
        TEXT,
        "normalize_space(s: str) -> str",
        "Clean text: remove invisible characters (zero-width space, word joiner, BOM; ZWJ/ZWNJ outside emoji and non-Latin words), collapse every run of whitespace (also NBSP and other Unicode spaces) into one space, and trim the ends.",
        r#"normalize_space("\xef\xbb\xbf a\xc2\xa0\xc2\xa0b\t c ")"#,
    ),
    d(
        "replace",
        TEXT,
        "replace(s: str, from: str, to: str) -> str",
        "Replace every occurrence of the text from (not a regex) with to.",
        r#"replace("a.b.c", ".", "::")"#,
    ),
    d(
        "translate",
        TEXT,
        "translate(s: str, from: str, to: str) -> str",
        "Replace each character of s found in from with the one at the same position in to, or remove it if to is shorter (like tr).",
        r#"translate("hello", "el", "ip")"#,
    ),
    d(
        "left",
        TEXT,
        "left(s: str, n: int) -> str",
        "The first n characters of s; all but the last -n if n is negative.",
        r#"left("hello", 2)"#,
    ),
    d(
        "right",
        TEXT,
        "right(s: str, n: int) -> str",
        "The last n characters of s; all but the first -n if n is negative.",
        r#"right("hello", 2)"#,
    ),
    d(
        "chr",
        TEXT,
        "chr(n: int) -> str",
        "The character with Unicode code point n; empty if n is not a code point.",
        "chr(65)",
    ),
    d(
        "ord",
        TEXT,
        "ord(s: str) -> int",
        "The Unicode code point of the first character of s; 0 if s is empty.",
        r#"ord("A")"#,
    ),
    d(
        "bar",
        TEXT,
        "bar(x: num, min: num, max: num[, width: int]) -> str",
        "A text bar of width (default 80) characters, full at max and empty at min, drawn with Unicode blocks in 1/8 steps.",
        "bar(5, 0, 10, 20)",
    ),
    d(
        "wrap",
        TEXT,
        "wrap(s: str, width: int) -> str",
        "Word-wrap s into lines of at most width chars (80 when width <= 0); long words are split.",
        r#"wrap("hello world", 5)"#,
    ),
    d(
        "default_if_empty",
        TEXT,
        "default_if_empty(s: str, default: str) -> str",
        "default if s is empty or blank, s otherwise.",
        r#"default_if_empty("  ", "demo")"#,
    ),
    d(
        "append_if_missing",
        TEXT,
        "append_if_missing(s: str, suffix: str) -> str",
        "Append suffix if s does not end with it.",
        r#"append_if_missing("example.com", "/")"#,
    ),
    d(
        "prepend_if_missing",
        TEXT,
        "prepend_if_missing(s: str, prefix: str) -> str",
        "Prepend prefix if s does not start with it.",
        r#"prepend_if_missing("example.com", "https://")"#,
    ),
    d(
        "remove_if_end",
        TEXT,
        "remove_if_end(s: str, suffix: str) -> str",
        "Remove suffix if s ends with it.",
        r#"remove_if_end("demo.json", ".json")"#,
    ),
    d(
        "remove_if_begin",
        TEXT,
        "remove_if_begin(s: str, prefix: str) -> str",
        "Remove prefix if s starts with it.",
        r#"remove_if_begin("file://demo.json", "file://")"#,
    ),
    d(
        "quote",
        TEXT,
        "quote(s: str) -> str",
        "Shell-quote s: wrap in single quotes, inner ' becomes '\\''.",
        r#"quote("it's")"#,
    ),
    d(
        "double_quote",
        TEXT,
        "double_quote(s: str) -> str",
        "Wrap s in double quotes, escaping inner \" and \\ with a backslash.",
        r#"double_quote("say \"hi\"")"#,
    ),
    d(
        "parse",
        TEXT,
        "parse(s: str, pattern: str) -> map[str]str",
        "Extract named `{name}` placeholders of a wildcard pattern.",
        r#"parse("Hello World", "{greet} {name}")["name"]"#,
    ),
    d(
        "rparse",
        TEXT,
        "rparse(s: str, re: str) -> map[int]str",
        "Extract the groups of a regex match.",
        r#"rparse("Hello World", "(\\w+) (\\w+)")[2]"#,
    ),
    d(
        "format_bytes",
        TEXT,
        "format_bytes(n: float) -> str",
        "Human readable size of n bytes.",
        "format_bytes(1024)",
    ),
    d(
        "to_bytes",
        TEXT,
        "to_bytes(s: str) -> int",
        "Parse a human readable size (KB, MiB, 1e3KB, ...) into bytes; 0 with ERRNO set for an unknown unit.",
        r#"to_bytes("2 KB")"#,
    ),
    d(
        "mkpass",
        TEXT,
        "mkpass([len: int]) -> str",
        "Random password of len (default 8) characters with digits, letters and symbols.",
        "mkpass(12)",
    ),
    d(
        "figlet",
        TEXT,
        "figlet(s: str) -> str",
        "ASCII art banner of s (ASCII characters only); s longer than 1024 characters is returned unchanged with a warning.",
        r#"figlet("zawk")"#,
    ),
    // Escape
    d(
        "escape",
        ESCAPE,
        "escape(format: str, s: str) -> str",
        "Escape s for a format: json, csv, tsv, xml, html, sql (PostgreSQL/SQLite), mysql (MySQL/MariaDB), shell. For SQL prefer query parameters.",
        r#"escape("json", s)"#,
    ),
    d(
        "escape_csv",
        ESCAPE,
        "escape_csv(s: str) -> str",
        "Escape s as a CSV column.",
        r#"escape_csv("a,b")"#,
    ),
    d(
        "escape_tsv",
        ESCAPE,
        "escape_tsv(s: str) -> str",
        "Escape s as a TSV column.",
        r#"escape_tsv("a\tb")"#,
    ),
    // Parser
    d(
        "url",
        PARSER,
        "url(s: str) -> map[str]str",
        "Parse a URL: schema, user, password, host, port, path, query, fragment.",
        r#"url("https://example.com/user/1")["host"]"#,
    ),
    d(
        "data_url",
        PARSER,
        "data_url(s: str) -> map[str]str",
        "Parse a data URL: data (kept as written, not decoded; use `decode`), mime_type (`text/plain` when omitted), encoding (`base64` or absent), parameters (e.g. `charset=utf-8`).",
        r#"data_url("data:text/plain;base64,SGVsbG8=")["data"]"#,
    ),
    d(
        "shlex",
        PARSER,
        "shlex(s: str) -> map[int]str",
        "Split a command line like a POSIX shell.",
        r#"shlex("ls -l 'my dir'")"#,
    ),
    d(
        "path",
        PARSER,
        "path(s: str) -> map[str]str",
        "File path info: exists, full_path, parent, file_name, file_stem, file_ext, content_type.",
        r#"path("./demo.txt")["file_ext"]"#,
    ),
    d(
        "path_join",
        PARSER,
        "path_join(part: str, rest: str...) -> str",
        "Join path parts with a single /; empty parts are skipped and an absolute part (starting with /) restarts the path.",
        r#"path_join("logs", "2024", "app.log")"#,
    ),
    d(
        "semver",
        PARSER,
        "semver(s: str) -> map[str]str",
        "Parse a semantic version: major, minor, patch, pre, build.",
        r#"semver("1.2.3-alpha")["minor"]"#,
    ),
    d(
        "pairs",
        PARSER,
        "pairs(s: str[, sep: str[, kv_sep: str]]) -> map[str]str",
        "Parse key/value pairs (default `,` and `=`); with sep `&` values are URL decoded.",
        r#"pairs("id=1&name=Hello%20World", "&")["name"]"#,
    ),
    d(
        "record",
        PARSER,
        "record(s: str) -> map[str]str",
        "Parse a Prometheus/OpenMetrics style record.",
        r#"record("http_requests_total{method='post',code=200}")"#,
    ),
    d(
        "message",
        PARSER,
        "message(s: str) -> map[str]str",
        "Parse a record with a body: name, headers and body.",
        r#"message("login_event{method='post'}('a@example.com')")"#,
    ),
    d(
        "grok",
        PARSER,
        "grok(s: str, pattern: str[, defs: str]) -> map[str]str",
        "Match a grok expression (`%{IP:client}`) and return its named captures; defs adds `NAME regex` lines.",
        r#"grok("GET /index.html 200", "%{WORD:method} %{URIPATHPARAM:path} %{NUMBER:status:int}")["path"]"#,
    ),
    d(
        "func",
        PARSER,
        "func(s: str) -> map[int]str",
        "Parse a function invocation: [0] is the name, [1..] the arguments.",
        r#"func("hello(1,2,3)")[0]"#,
    ),
    d(
        "tuple",
        PARSER,
        "tuple(s: str) -> map[int]str",
        "Parse a tuple literal.",
        r#"tuple("(1,2,'first')")"#,
    ),
    d(
        "variant",
        PARSER,
        "variant(s: str) -> map[str]str",
        "Parse a variant such as `week(5)`.",
        r#"variant("week(5)")"#,
    ),
    d(
        "parse_array",
        PARSER,
        "parse_array(s: str) -> map[int]str",
        "Parse an array literal.",
        r#"parse_array("['first','second']")"#,
    ),
    d(
        "flags",
        PARSER,
        "flags(s: str) -> map[str]int",
        "Parse a flag set such as `{vip,top20}`.",
        r#"flags("{vip,top20}")["vip"]"#,
    ),
    // ID
    d(
        "uuid",
        ID,
        "uuid([version: str]) -> str",
        "UUID, version v4 (default) or v7.",
        r#"uuid("v7")"#,
    ),
    d(
        "ulid",
        ID,
        "ulid() -> str",
        "ULID: Universally Unique Lexicographically Sortable Identifier.",
        "ulid()",
    ),
    d(
        "tsid",
        ID,
        "tsid() -> str",
        "TSID: time-sorted ID.",
        "tsid()",
    ),
    d(
        "snowflake",
        ID,
        "snowflake([machine_id: int]) -> int",
        "64-bit Snowflake ID; machine_id defaults to 1, range 0..=1023 (others are reduced modulo 1024 with a warning).",
        "snowflake(2)",
    ),
    d(
        "uuid_extract_timestamp",
        ID,
        "uuid_extract_timestamp(id: str[, epoch_ms: int]) -> int",
        "Unix time at which a UUID v1/v6/v7, ULID, TSID or Snowflake ID (15 to 19 digits) was made, -1 with a warning for other text such as a plain number; a Snowflake ID counts from epoch_ms (Unix milliseconds, default 0 as snowflake(); 1288834974657 for X/Twitter).",
        r#"strftime("%F %T", uuid_extract_timestamp(uuid("v7")))"#,
    ),
    // Array
    d(
        "seq",
        ARRAY,
        "seq(a: num[, b: num[, c: num]]) -> map[int]float",
        "Number sequence like the seq command: seq(end) from 1, seq(start, end), seq(start, step, end); a negative step counts down.",
        "seq(1, 2, 9)",
    ),
    d(
        "uniq",
        ARRAY,
        "uniq(arr: map[int]str, how?: str) -> map[int]str",
        "Unique values of arr, indexed from 1: sorted like asort() by default (or \"asc\"), reversed with \"desc\", in first-appearance order with \"keep\".",
        r#"split("b a b", arr); u = uniq(arr)"#,
    ),
    d(
        "asort",
        ARRAY,
        "asort(src: array[, dest: array[, how: str]]) -> int",
        "Sort the values of src into dest (default in place) indexed from 1, in the order how (a predefined PROCINFO[\"sorted_in\"] order such as \"@val_num_desc\"; default: numbers before strings, ascending); returns the length.",
        r#"split("b c a", arr); n = asort(arr, out, "@val_str_desc")"#,
    ),
    d(
        "asorti",
        ARRAY,
        "asorti(src: array[, dest: array[, how: str]]) -> int",
        "Sort the indices of src into dest (default in place) indexed from 1, in the order how (default \"@ind_str_asc\"); returns the length.",
        r#"a["b"]; a["a"]; n = asorti(a, keys)"#,
    ),
    d(
        "_max",
        ARRAY,
        "_max(arr: array) -> num",
        "Max of the (numeric) values of an array; 0 if empty. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 5; m = _max(arr)",
    ),
    d(
        "_min",
        ARRAY,
        "_min(arr: array) -> num",
        "Min of the (numeric) values of an array; 0 if empty. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 5; m = _min(arr)",
    ),
    d(
        "_argmax",
        ARRAY,
        "_argmax(arr: array) -> str",
        "The key of the largest (numeric) value of an array, the first by string order on a tie; empty if the array is empty. Empty values are skipped.",
        r#"c["a"] = 3; c["b"] = 5; k = _argmax(c)"#,
    ),
    d(
        "_argmin",
        ARRAY,
        "_argmin(arr: array) -> str",
        "The key of the smallest (numeric) value of an array, the first by string order on a tie; empty if the array is empty. Empty values are skipped.",
        r#"c["a"] = 3; c["b"] = 5; k = _argmin(c)"#,
    ),
    d(
        "_sum",
        ARRAY,
        "_sum(arr: array) -> num",
        "Sum of the (numeric) values of an array. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 5; m = _sum(arr)",
    ),
    d(
        "_mean",
        ARRAY,
        "_mean(arr: array) -> num",
        "Mean of the (numeric) values of an array; 0 if empty. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 5; m = _mean(arr)",
    ),
    d(
        "_median",
        ARRAY,
        "_median(arr: array) -> float",
        "Median of the (numeric) values of an array; 0 if empty. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 1; arr[3] = 4; m = _median(arr)",
    ),
    d(
        "_quantile",
        ARRAY,
        "_quantile(arr: array, q: float) -> float",
        "q-quantile (0..1; another q is a warning and is clamped) of the values of an array, interpolated linearly between ranks; 0 if empty. Empty values are skipped.",
        "lat[1] = 120; lat[2] = 80; lat[3] = 300; p99 = _quantile(lat, 0.99)",
    ),
    d(
        "_var",
        ARRAY,
        "_var(arr: array) -> float",
        "Sample variance (n - 1) of the values of an array; 0 for fewer than 2 values. Empty values are skipped.",
        "arr[1] = 2; arr[2] = 4; v = _var(arr)",
    ),
    d(
        "_stddev",
        ARRAY,
        "_stddev(arr: array) -> float",
        "Sample standard deviation (n - 1) of the values of an array. Empty values are skipped.",
        "arr[1] = 2; arr[2] = 4; s = _stddev(arr)",
    ),
    d(
        "_mode",
        ARRAY,
        "_mode(arr: array) -> float",
        "Most frequent (numeric) value of an array, the smallest on a tie; 0 if empty. Empty values are skipped.",
        "arr[1] = 3; arr[2] = 3; arr[3] = 1; m = _mode(arr)",
    ),
    d(
        "_count_distinct",
        ARRAY,
        "_count_distinct(arr: array) -> int",
        "Number of distinct values of an array; empty values are skipped.",
        r#"split("a b a", ip); n = _count_distinct(ip)"#,
    ),
    d(
        "_top",
        ARRAY,
        "_top(arr: array, k: int) -> map[int]str",
        "The k keys with the largest numeric values, from the largest down, indexed from 1 (ties by key).",
        r#"c["a"] = 3; c["b"] = 5; t = _top(c, 1)"#,
    ),
    d(
        "_join",
        ARRAY,
        "_join(arr: map[int]any[, sep: str]) -> str",
        "Join array values with sep (default space).",
        r#"split("a b", arr); s = _join(arr, ",")"#,
    ),
    d(
        "bf_insert",
        ARRAY,
        "bf_insert(item: str[, group: str]) -> void",
        "Insert item into a bloom filter.",
        "bf_insert($1)",
    ),
    d(
        "bf_contains",
        ARRAY,
        "bf_contains(item: str[, group: str]) -> bool",
        "1 if item may be in the bloom filter.",
        "bf_contains($1)",
    ),
    d(
        "bf_icontains",
        ARRAY,
        "bf_icontains(item: str[, group: str]) -> bool",
        "Like bf_contains, and insert item if absent: handy for duplicate checks.",
        "!bf_icontains($1)",
    ),
    // Math
    d(
        "rand",
        MATH,
        "rand() -> float",
        "Uniform random number in [0, 1).",
        "rand()",
    ),
    d(
        "srand",
        MATH,
        "srand([seed: int]) -> int",
        "Seed the random generator (default: time); returns the old seed.",
        "srand(42)",
    ),
    d(
        "int",
        MATH,
        "int(x: any) -> int",
        "Truncate x toward zero.",
        r#"int("11.7")"#,
    ),
    d(
        "float",
        MATH,
        "float(s: str) -> float",
        "Parse a number, decimal or with a 0x prefix.",
        r#"float("0x11")"#,
    ),
    d(
        "strtonum",
        MATH,
        "strtonum(s: str) -> float",
        "gawk strtonum: 0x is hexadecimal and a leading 0 octal; zawk extension: 0o is octal and 0b binary (strtonum(\"0o52\") and strtonum(\"0b101010\") are 42). As in gawk, a string with a sign or blanks before `0x` is decimal, so strtonum(\"-0x10\") and strtonum(\" 0x10\") are 0 (while \"-0x10\"+0 is -16); a field or other input that looks numeric (strnum) keeps its value, so strtonum($1) is -16 for a field `-0x10` but strtonum(substr($1, 1)) is 0. zawk extension: decimal digits may be grouped by thousands with `,` or `_` (strtonum(\"1_000\") is 1000, while \"1_000\"+0 and float(\"1_000\") are 1).",
        r#"strtonum("0x11")"#,
    ),
    d(
        "abs",
        MATH,
        "abs(x: num) -> float",
        "Absolute value.",
        "abs(-1)",
    ),
    d(
        "ceil",
        MATH,
        "ceil(x: num) -> float",
        "Round up.",
        "ceil(4.5)",
    ),
    d(
        "floor",
        MATH,
        "floor(x: num) -> float",
        "Round down.",
        "floor(4.5)",
    ),
    d(
        "round",
        MATH,
        "round(x: num[, n: num]) -> float",
        "Round to n decimal places (default 0).",
        "round(3.14159, 2)",
    ),
    d(
        "exp",
        MATH,
        "exp(x: num) -> float",
        "e raised to x.",
        "exp(1)",
    ),
    d(
        "log",
        MATH,
        "log(x: num) -> float",
        "Natural logarithm.",
        "log(10)",
    ),
    d(
        "log2",
        MATH,
        "log2(x: num) -> float",
        "Base 2 logarithm.",
        "log2(8)",
    ),
    d(
        "log10",
        MATH,
        "log10(x: num) -> float",
        "Base 10 logarithm.",
        "log10(100)",
    ),
    d(
        "sqrt",
        MATH,
        "sqrt(x: num) -> float",
        "Square root.",
        "sqrt(2)",
    ),
    d(
        "sin",
        MATH,
        "sin(x: num) -> float",
        "Sine (radians).",
        "sin(0)",
    ),
    d(
        "tan",
        MATH,
        "tan(x: num) -> float",
        "Tangent (radians).",
        "tan(0)",
    ),
    d(
        "asin",
        MATH,
        "asin(x: num) -> float",
        "Arc sine, in radians; NaN outside [-1, 1].",
        "asin(1)",
    ),
    d(
        "acos",
        MATH,
        "acos(x: num) -> float",
        "Arc cosine, in radians; NaN outside [-1, 1].",
        "acos(0)",
    ),
    d(
        "pi",
        MATH,
        "pi() -> float",
        "The constant π (3.141592653589793).",
        "pi()",
    ),
    d(
        "sign",
        MATH,
        "sign(x: num) -> float",
        "-1, 0 or 1 by the sign of x.",
        "sign(-3.5)",
    ),
    d(
        "cos",
        MATH,
        "cos(x: num) -> float",
        "Cosine (radians).",
        "cos(0)",
    ),
    d(
        "atan",
        MATH,
        "atan(x: num) -> float",
        "Arc tangent.",
        "atan(1)",
    ),
    d(
        "atan2",
        MATH,
        "atan2(y: num, x: num) -> float",
        "Arc tangent of y/x.",
        "atan2(0, -1)",
    ),
    d(
        "intdiv0",
        MATH,
        "intdiv0(x: num, y: num) -> int",
        "Integer division truncated toward zero; 0 when y is 0.",
        "intdiv0(-7, 3)",
    ),
    d(
        "min",
        MATH,
        "min(a: any, b: any, rest: any...) -> any",
        "Smallest of 2 or more values: numbers stay numbers (all digits); with text, compared as texts if any is not numeric.",
        "min(1, 2, 3, 4)",
    ),
    d(
        "max",
        MATH,
        "max(a: any, b: any, rest: any...) -> any",
        "Largest of 2 or more values: numbers stay numbers (all digits); with text, compared as texts if any is not numeric.",
        r#"max("A", "B")"#,
    ),
    d(
        "bucket",
        MATH,
        "bucket(x: num, e1: num, e2: num, rest: num...) -> int",
        "Index (from 1) of the interval [e1, e2), [e2, e3), ... holding x; 0 if x is in none of them.",
        "bucket($2, 0, 10, 20, 30)",
    ),
    d(
        "eval",
        MATH,
        "eval(formula: str[, context: map[str]str]) -> float",
        "Evaluate an arithmetic/boolean expression, with variables from context: numeric values are floats (`x == 1` and `x == 1.0` both match 1), other text is a string (`name == \"Leo\"`); a malformed formula warns and gives 0.",
        r#"eval("a + 2", ctx)"#,
    ),
    d(
        "fend",
        MATH,
        "fend(expr: str) -> str",
        "Evaluate with the fend calculator (units supported).",
        r#"fend("1+2")"#,
    ),
    // Decimal
    d(
        "dec_add",
        DECIMAL,
        "dec_add(a: str, b: str) -> str",
        "Exact decimal sum of a and b, as text (no float rounding); \"\" is 0, so `t = dec_add(t, $3)` needs no initialization.",
        r#"dec_add("0.1", "0.2")"#,
    ),
    d(
        "dec_sub",
        DECIMAL,
        "dec_sub(a: str, b: str) -> str",
        "Exact decimal difference a - b, as text.",
        r#"dec_sub("1.00", "0.99")"#,
    ),
    d(
        "dec_mul",
        DECIMAL,
        "dec_mul(a: str, b: str) -> str",
        "Exact decimal product of a and b, as text; the scale is the sum of the scales (1.10 * 1.10 = 1.2100).",
        r#"dec_mul("19.99", 3)"#,
    ),
    d(
        "dec_div",
        DECIMAL,
        "dec_div(a: str, b: str[, scale: int[, mode: str]]) -> str",
        "Decimal quotient a / b (28 significant digits, trailing zeros removed), rounded to scale places with mode if given; \"\" with a warning when b is 0.",
        r#"dec_div(10, 3, 2)"#,
    ),
    d(
        "dec_round",
        DECIMAL,
        "dec_round(a: str[, scale: int[, mode: str]]) -> str",
        "Round decimal text to scale places (default 0, negative to the left of the point), padding with zeros (\"\" with a warning when the padded value exceeds 28 digits); mode: half_up (default), half_even, half_down, up, down, ceil, floor.",
        r#"dec_round("2.675", 2)"#,
    ),
    d(
        "dec_format",
        DECIMAL,
        "dec_format(a: str[, scale: int[, mode: str]]) -> str",
        "Decimal text with its integer digits grouped by thousands with `,`, rounded to scale places with mode if given.",
        r#"dec_format("1234567.5", 2)"#,
    ),
    d(
        "dec_cmp",
        DECIMAL,
        "dec_cmp(a: str, b: str) -> int",
        "Compare two decimals: -1, 0 or 1 as a is less than, equal to or greater than b (use it instead of `<`, `>` and `==`, which compare the text the dec_* functions return as strings); 0 with a warning and ERRNO set on invalid input, so check it with `try dec_cmp(a, b) else ...` for dirty data.",
        r#"dec_cmp("1.10", "1.1")"#,
    ),
    d(
        "mkbool",
        MATH,
        "mkbool(s: str) -> bool",
        "Parse a boolean: false/f/no/n/off/𐄂, empty and numeric zero are 0; true/t/yes/y/on/✓ and anything else are 1.",
        r#"mkbool("Yes")"#,
    ),
    // Bitwise
    d(
        "and",
        BITWISE,
        "and(a: int, b: int) -> int",
        "Bitwise and; negative values are an error.",
        "and(6, 3)",
    ),
    d(
        "or",
        BITWISE,
        "or(a: int, b: int) -> int",
        "Bitwise or; negative values are an error.",
        "or(6, 3)",
    ),
    d(
        "xor",
        BITWISE,
        "xor(a: int, b: int) -> int",
        "Bitwise xor; negative values are an error.",
        "xor(5, 3)",
    ),
    d(
        "compl",
        BITWISE,
        "compl(a: int) -> int",
        "Bitwise complement, as gawk (compl(0) is 2^53 - 1); negative values are an error.",
        "compl(0)",
    ),
    d(
        "lshift",
        BITWISE,
        "lshift(a: int, n: int) -> int",
        "Shift left; the result keeps 63 bits, counts of 64 and above give 0, negative values are an error.",
        "lshift(1, 4)",
    ),
    d(
        "rshift",
        BITWISE,
        "rshift(a: int, n: int) -> int",
        "Shift right; counts of 64 and above give 0, negative values are an error.",
        "rshift(16, 2)",
    ),
    d(
        "rshiftl",
        BITWISE,
        "rshiftl(a: int, n: int) -> int",
        "Logical shift right of the 64-bit pattern, a may be negative; counts of 64 and above give 0, a negative count is an error.",
        "rshiftl(-1, 60)",
    ),
    // Date/Time
    d(
        "systime",
        DATETIME,
        "systime() -> int",
        "Current Unix time in seconds.",
        "systime()",
    ),
    d(
        "systime_ms",
        DATETIME,
        "systime_ms() -> int",
        "Current Unix time in milliseconds.",
        "systime_ms()",
    ),
    d(
        "strftime",
        DATETIME,
        "strftime([format: str[, timestamp: int[, utc: any]]]) -> str",
        "Format a Unix time (default now) with chrono strftime format, local time unless utc is true; a utc naming an IANA time zone (\"Asia/Shanghai\") or a signed UTC offset (\"+08:00\") formats in that zone; an unknown zone name means UTC with a warning and ERRNO set.",
        r#"strftime("%Y-%m-%d %H:%M:%S", 0, 1)"#,
    ),
    d(
        "mktime",
        DATETIME,
        "mktime(s: str[, utc: bool[, tz_offset: int]]) -> int",
        "Parse date time text to a Unix time, -1 if invalid; tz_offset in hours.",
        r#"mktime("2024-01-01 10:00:00", 0, 8)"#,
    ),
    d(
        "strptime",
        DATETIME,
        "strptime(s: str, format: str[, tz: str]) -> int",
        "Parse s with a chrono strftime format to a Unix time, -1 if it does not match; text without %z or %s is local time, or in tz: an IANA time zone name, a signed UTC offset (\"+08:00\", \"-0500\"), or UTC for a number or \"true\" (an unknown zone name is UTC with a warning); a %Z name must be UTC/GMT or one tz uses then, else -1.",
        r#"strptime("02/01/2024", "%d/%m/%Y", "UTC")"#,
    ),
    d(
        "datetime",
        DATETIME,
        "datetime([time: any]) -> map[str]int",
        "Date/time parts (year, month, monthday, hour, minute, second, yearday, weekday) of a timestamp or text, default now.",
        r#"datetime("2020-02-02")["year"]"#,
    ),
    d(
        "duration",
        DATETIME,
        "duration(s: str) -> int",
        "Parse a duration expression into seconds.",
        r#"duration("2min + 12sec")"#,
    ),
    d(
        "date_add",
        DATETIME,
        "date_add(time: int|str, n: int, unit: str) -> int",
        "Unix time n units later (earlier if n < 0) in local time; time may also be date text, parsed as mktime; unit: second, minute, hour, day, week, month, quarter, year; a month end is clamped (Jan 31 + 1 month = Feb 28/29).",
        r#"date_add(mktime("2024-01-31"), 1, "month")"#,
    ),
    d(
        "date_diff",
        DATETIME,
        "date_diff(unit: str, start: int|str, end: int|str) -> int",
        "Number of complete units from start to end (negative if end is earlier), as MySQL TIMESTAMPDIFF; times may also be date text, parsed as mktime; units as date_add.",
        r#"date_diff("day", mktime("2024-01-01"), mktime("2024-03-01"))"#,
    ),
    d(
        "date_trunc",
        DATETIME,
        "date_trunc(unit: str, time: int|str) -> int",
        "Unix time truncated to the start of its unit in local time (week starts on Monday); time may also be date text, parsed as mktime; units as date_add; format it with strftime.",
        r#"strftime("%F", date_trunc("month", mktime("2024-02-15 10:30:00")))"#,
    ),
    d(
        "to_iso8601",
        DATETIME,
        "to_iso8601(time: int|str) -> str",
        "Unix time as an ISO 8601 UTC date time (YYYY-MM-DDTHH:mm:ss.sssZ), as JavaScript toISOString; time is in whole seconds (a fraction is dropped, so milliseconds are always .000) and may also be date text, parsed as mktime.",
        "to_iso8601(0)",
    ),
    // Color
    d(
        "hex2rgb",
        COLOR,
        "hex2rgb(s: str) -> map[int]int",
        "Hex color to array [r, g, b].",
        r##"hex2rgb("#FF0000")"##,
    ),
    d(
        "rgb2hex",
        COLOR,
        "rgb2hex(r: int[, g: int[, b: int]]) -> str",
        "RGB to hex color.",
        "rgb2hex(255, 0, 0)",
    ),
    d(
        "color",
        COLOR,
        "color(spec: str, s: str) -> str",
        "Color and style s for a terminal; spec joins a color (red green blue yellow magenta cyan white black) and styles (bold underline italic dimmed reversed blink hidden strikethrough) with + or spaces, unknown names are ignored; plain text when stdout is not a terminal or NO_COLOR is set; checked once per process, so `> \"file\"` or `| \"cmd\"` output still gets escape codes when stdout is a terminal.",
        r#"color("red+bold", "error")"#,
    ),
    // Fake
    d(
        "fake",
        FAKE,
        "fake(kind: str[, locale: str]) -> str",
        "Fake data: name, phone, cell, email, wechat, ip, creditcard, zipcode, plate, postcode, id (a Chinese resident ID card number for any locale); locale EN or CN.",
        r#"fake("name", "cn")"#,
    ),
    // Decision
    d(
        "jev",
        DECISION,
        "jev(input: any, question: str[, threshold: float]) -> bool",
        "Yes/no decision by the TypeSafe API (TYPESAFE_API_KEY); threshold defaults to jev_threshold or 0.5.",
        r#"jev($0, "the name is European")"#,
    ),
    d(
        "jev_prob",
        DECISION,
        "jev_prob(input: any, question: str) -> float",
        "Probability of yes, 0 to 1.",
        r#"jev_prob($0, "the customer is angry")"#,
    ),
    d(
        "jev_choice",
        DECISION,
        "jev_choice(input: any, question: str, options: any) -> str",
        "Pick one of options (array or comma separated text).",
        r#"jev_choice($0, "which team should handle this?", "billing,tech")"#,
    ),
    d(
        "jev_score",
        DECISION,
        "jev_score(input: any, question: str, levels: any) -> float",
        "Probability-weighted position on the levels, 0 to length(levels) - 1.",
        r#"jev_score($0, "how luxurious is this?", "budget,mid,premium")"#,
    ),
    // JSON
    d(
        "from_json",
        JSON,
        "from_json(s: str) -> map[str]str",
        "Parse JSON text into an array.",
        r#"from_json("{\"id\":1}")["id"]"#,
    ),
    d(
        "json_flatten",
        JSON,
        "json_flatten(s: str) -> map[str]str",
        "Flatten nested JSON into an array keyed by leaf paths like `a.b[1].c` (array indexes from 1); `.`, `[`, `]` and `\\` inside a key are escaped with `\\`, e.g. key `a.b` gives `a\\.b`.",
        r#"json_flatten(s)["data.account.name"]"#,
    ),
    d(
        "to_json",
        JSON,
        "to_json(x: any) -> str",
        "Encode a value or array as JSON.",
        "to_json(arr)",
    ),
    d(
        "json_value",
        JSON,
        "json_value(json: str, path: str) -> str",
        "Single value selected by a JSONPath.",
        r#"json_value(s, "$.store.book[0].title")"#,
    ),
    d(
        "json_query",
        JSON,
        "json_query(json: str, path: str) -> map[int]str",
        "Values selected by a JSONPath.",
        r#"json_query(s, "$.store.book[*].title")"#,
    ),
    d(
        "json_has",
        JSON,
        "json_has(json: str, key: str) -> bool",
        "1 if the JSON object has the key.",
        r#"json_has(s, "id")"#,
    ),
    d(
        "json_get",
        JSON,
        "json_get(json: str, key: str) -> str",
        "Value of a key of the JSON object, \"\" if missing.",
        r#"json_get(s, "name")"#,
    ),
    d(
        "json_set",
        JSON,
        "json_set(json: str, key: str, value: str) -> str",
        "Set a key of the JSON object; valid JSON value text is kept as JSON, other text becomes a string.",
        r#"json_set(s, "age", 18)"#,
    ),
    d(
        "json_del",
        JSON,
        "json_del(json: str, key: str) -> str",
        "Remove a key from the JSON object.",
        r#"json_del(s, "password")"#,
    ),
    // CSV
    d(
        "from_csv",
        CSV,
        "from_csv(s: str) -> map[int]str",
        "Parse a CSV row.",
        r#"from_csv("a,\"b,c\"")"#,
    ),
    d(
        "to_csv",
        CSV,
        "to_csv(arr: array) -> str",
        "Encode array values as a CSV row.",
        r#"split("a b", arr); s = to_csv(arr)"#,
    ),
    // XML
    d(
        "xml_value",
        XML,
        "xml_value(xml: str, xpath: str) -> str",
        "Inner text of the node selected by an XPath.",
        r#"xml_value(s, "/book/title")"#,
    ),
    d(
        "xml_query",
        XML,
        "xml_query(xml: str, xpath: str) -> map[int]str",
        "String values of nodes selected by an XPath.",
        r#"xml_query(s, "//title")"#,
    ),
    // HTML
    d(
        "html_value",
        HTML,
        "html_value(html: str, selector: str) -> str",
        "Inner text of the first node matching a CSS selector.",
        r#"html_value(s, "head > title")"#,
    ),
    d(
        "html_query",
        HTML,
        "html_query(html: str, selector: str) -> map[int]str",
        "Inner texts of nodes matching a CSS selector.",
        r#"html_query(s, "ul > li")"#,
    ),
    // Encoding
    d(
        "encode",
        ENCODING,
        "encode(format: str, s: str) -> str",
        "Encode: hex, base32, base58, base62, base64, base64url, zlib2base64url, url, hex-base64, base64-hex, ...; a charset (gbk, gb18030, latin1, utf-16le, ...) encodes UTF-8 text to its bytes.",
        r#"encode("base64", "hi")"#,
    ),
    d(
        "decode",
        ENCODING,
        "decode(format: str, s: str) -> str",
        "Decode, same formats as encode; a charset (gbk, gb18030, latin1, utf-16le, ...) decodes its bytes to UTF-8.",
        r#"decode("base64", "aGk=")"#,
    ),
    // Crypto
    d(
        "digest",
        CRYPTO,
        "digest(algorithm: str, s: str) -> str",
        "Hash: md5, sha256, sha512, bcrypt, murmur3, xxh32, xxh64, blake3, crc32, adler32.",
        r#"digest("sha256", "hello")"#,
    ),
    d(
        "hash",
        CRYPTO,
        "hash(algorithm: str, s: str) -> str",
        "Alias of digest.",
        r#"hash("md5", "hello")"#,
    ),
    d(
        "row_hash",
        CRYPTO,
        "row_hash(c1: str, rest: str...) -> int",
        "Stable xxh64 hash of 1 or more columns (as text, column boundaries kept), for dedup and CDC.",
        "row_hash($1, $2, $3)",
    ),
    d(
        "hmac",
        CRYPTO,
        "hmac(algorithm: str, key: str, s: str) -> str",
        "HMAC signature: HmacSHA256, HmacSHA512.",
        r#"hmac("HmacSHA256", "secret", "hello")"#,
    ),
    d(
        "encrypt",
        CRYPTO,
        "encrypt(mode: str, plaintext: str, key: str) -> str",
        "Encrypt with aes-128-gcm, aes-256-gcm (recommended), aes-128-cbc or aes-256-cbc; output `v3:` + base64(salt + nonce + ciphertext), CBC `v4:` with an HMAC-SHA256 tag.",
        r#"encrypt("aes-256-gcm", "Secret Text", "pass")"#,
    ),
    d(
        "decrypt",
        CRYPTO,
        "decrypt(mode: str, ciphertext: str, key: str) -> str",
        "Decrypt the output of encrypt, empty on failure.",
        r#"decrypt("aes-256-gcm", s, "pass")"#,
    ),
    d(
        "jwt",
        CRYPTO,
        "jwt(algorithm: str, key: str, payload: map[str]str) -> str",
        "Sign a JWT: HS256/384/512 with a secret, RS*/ES*/EdDSA with a PEM private key.",
        r#"payload["sub"] = "1"; token = jwt("HS256", "secret", payload)"#,
    ),
    d(
        "dejwt",
        CRYPTO,
        "dejwt(key: str, token: str) -> map[str]str",
        "Verify a JWT with a secret, PEM public key or JWKS URL; exp/nbf checked when present. Returns the payload, empty if invalid (ERRNO tells why).",
        r#"dejwt("secret", token)["sub"]"#,
    ),
    // KV
    d(
        "kv_get",
        KV,
        "kv_get(namespace: str, key: str) -> str",
        "Get a value; namespace is a SQLite db name, redis://, rediss:// or nats:// URL.",
        r#"kv_get("ns1", "nick")"#,
    ),
    d(
        "kv_put",
        KV,
        "kv_put(namespace: str, key: str, value: str) -> void",
        "Put a value.",
        r#"kv_put("ns1", "nick", "jackie")"#,
    ),
    d(
        "kv_delete",
        KV,
        "kv_delete(namespace: str, key: str) -> void",
        "Delete a key.",
        r#"kv_delete("ns1", "nick")"#,
    ),
    d(
        "kv_clear",
        KV,
        "kv_clear(namespace: str) -> void",
        "Delete all keys of a namespace.",
        r#"kv_clear("ns1")"#,
    ),
    // Network
    d(
        "http_get",
        NETWORK,
        "http_get(url: str[, headers: map[str]str]) -> map[str]str",
        "HTTP GET; response has status (0 on network error), text and header names.",
        r#"http_get("https://httpbin.org/get")["status"]"#,
    ),
    d(
        "http_post",
        NETWORK,
        "http_post(url: str[, body: str[, headers: map[str]str]]) -> map[str]str",
        "HTTP POST; a JSON body sets Content-Type: application/json.",
        r#"http_post("https://httpbin.org/post", "{\"id\":1}")["text"]"#,
    ),
    d(
        "send_mail",
        NETWORK,
        "send_mail(from: str, to: str, subject: str, body: str[, smtp_url: str]) -> void",
        "Send email by SMTP (smtp_url or SMTP_URL, smtps://user:password@host:465), MailerSend (MLSN_API_KEY) or Resend (RESEND_API_KEY); to is comma separated.",
        r#"send_mail("a@example.com", "b@example.com", "Hi", "Hello", "smtp://localhost:1025")"#,
    ),
    d(
        "send_email",
        NETWORK,
        "send_email(from: str, to: str, subject: str, body: str[, smtp_url: str]) -> void",
        "Deprecated alias of send_mail.",
        r#"send_email("a@example.com", "b@example.com", "Hi", "Hello")"#,
    ),
    d(
        "smtp_send",
        NETWORK,
        "smtp_send(smtp_url: str, from: str, to: str, subject: str, body: str) -> void",
        "Deprecated: use send_mail(from, to, subject, body, smtp_url).",
        r#"smtp_send("smtp://localhost:1025", "a@example.com", "b@example.com", "Hi", "Hello")"#,
    ),
    d(
        "s3_get",
        NETWORK,
        "s3_get(bucket: str, object: str) -> str",
        "Get an S3 object as text (S3_* or AWS_* env).",
        r#"s3_get("bucket1", "demo.txt")"#,
    ),
    d(
        "s3_put",
        NETWORK,
        "s3_put(bucket: str, object: str, body: str) -> str",
        "Put text as an S3 object.",
        r#"s3_put("bucket1", "demo.txt", "hello")"#,
    ),
    d(
        "publish",
        NETWORK,
        "publish(url: str, body: str) -> void",
        "Publish a message to NATS (nats://, nats+tls://), Kafka (kafka://, ?key=value sets the record key), MQTT (mqtt://, mqtts://) or a desktop notification (desktop://title); other schemes warn and set ERRNO.",
        r#"publish("nats://localhost:4222/topic", "hello")"#,
    ),
    d(
        "local_ip",
        NETWORK,
        "local_ip() -> str",
        "Local IP address.",
        "local_ip()",
    ),
    // Database
    d(
        "sqlite_query",
        DATABASE,
        "sqlite_query(db: str, sql: str[, params: map[int]str]) -> map[int]str",
        "Query SQLite; one row per element; params bind `?` in order.",
        r#"sqlite_query("sqlite.db", "select nick, email from user")"#,
    ),
    d(
        "sqlite_execute",
        DATABASE,
        "sqlite_execute(db: str, sql: str[, params: map[int]str]) -> int",
        "Execute SQL on SQLite; returns affected rows. Without params, runs `;`-separated statements in order; a transaction opened by a failing batch is rolled back. Rows returned by a statement (`RETURNING`, `PRAGMA`) are dropped.",
        r#"sqlite_execute("sqlite.db", "delete from user where nick = ?", arr)"#,
    ),
    d(
        "pg_query",
        DATABASE,
        "pg_query(url: str, sql: str[, params: map[int]str]) -> map[int]str",
        "Query PostgreSQL. A plain read is retried once if the cached connection was closed; run a `SELECT` that calls a writing function with `pg_execute`.",
        r#"pg_query("postgresql://postgres:postgres@localhost/db", "select id from people")"#,
    ),
    d(
        "pg_execute",
        DATABASE,
        "pg_execute(url: str, sql: str[, params: map[int]str]) -> int",
        "Execute SQL on PostgreSQL.",
        r#"pg_execute("postgresql://postgres:postgres@localhost/db", "delete from people")"#,
    ),
    d(
        "mysql_query",
        DATABASE,
        "mysql_query(url: str, sql: str[, params: map[int]str]) -> map[int]str",
        "Query MySQL.",
        r#"mysql_query("mysql://root:123456@localhost:3306/test", "select id from people")"#,
    ),
    d(
        "mysql_execute",
        DATABASE,
        "mysql_execute(url: str, sql: str[, params: map[int]str]) -> int",
        "Execute SQL on MySQL.",
        r#"mysql_execute("mysql://root:123456@localhost:3306/test", "delete from people")"#,
    ),
    // OS
    d(
        "whoami",
        OS,
        "whoami() -> str",
        "Current user name.",
        "whoami()",
    ),
    d(
        "os",
        OS,
        "os() -> str",
        "Operating system, such as linux or macos.",
        "os()",
    ),
    d(
        "os_family",
        OS,
        "os_family() -> str",
        "OS family, such as unix or windows.",
        "os_family()",
    ),
    d(
        "arch",
        OS,
        "arch() -> str",
        "CPU architecture, such as x86_64 or aarch64.",
        "arch()",
    ),
    d(
        "pwd",
        OS,
        "pwd() -> str",
        "Current working directory.",
        "pwd()",
    ),
    d(
        "user_home",
        OS,
        "user_home() -> str",
        "Home directory of the user.",
        "user_home()",
    ),
    d(
        "getenv",
        OS,
        "getenv(name: str[, default: str]) -> str",
        "Environment variable (`.env` is loaded) or default.",
        r#"getenv("HOME", "/tmp")"#,
    ),
    d(
        "system",
        OS,
        "system(cmd: str) -> int",
        "Run a shell command; returns its exit status.",
        r#"system("ls")"#,
    ),
    d(
        "system2",
        OS,
        "system2(cmd: str) -> map[str]str",
        "Run a shell command; returns code, stdout and stderr (raw bytes, one trailing newline removed). code is 127 and ERRNO is set if the command cannot be started.",
        r#"system2("echo hi")["stdout"]"#,
    ),
    // I/O
    d(
        "read_all",
        IO,
        "read_all(path: str) -> str",
        "Read a local file, http(s) URL or s3:// object as text; invalid UTF-8 becomes U+FFFD. Returns an empty string with a warning (ERRNO set) if it cannot be read, including an HTTP error status.",
        r#"read_all("demo.txt")"#,
    ),
    d(
        "write_all",
        IO,
        "write_all(path: str, s: str) -> void",
        "Write text to a file, replacing it.",
        r#"write_all("demo.txt", "hello")"#,
    ),
    d(
        "read_config",
        IO,
        "read_config(path: str) -> map[str]str",
        "Read an .ini, .properties or .json file; JSON must be an object, flattened like json_flatten.",
        r#"read_config("demo.ini")"#,
    ),
    d(
        "close",
        IO,
        "close(name: str) -> int",
        "Close a file, command or pipe opened by redirection or getline.",
        r#"close("sort")"#,
    ),
    d(
        "fflush",
        IO,
        "fflush([name: str]) -> int",
        "Flush an output file or pipe, or all output.",
        "fflush()",
    ),
    // Misc
    d(
        "typeof",
        MISC,
        "typeof(x: any) -> str",
        "gawk type name: number, string, strnum, array, untyped, ...",
        "typeof(x)",
    ),
    d(
        "isarray",
        MISC,
        "isarray(x: any) -> bool",
        "1 if x is an array.",
        "isarray(x)",
    ),
    d(
        "var_dump",
        MISC,
        "var_dump(x: any) -> void",
        "Dump a value or array to stderr.",
        "var_dump(arr)",
    ),
    d(
        "pprint",
        MISC,
        "pprint(x: any) -> void",
        "Alias of var_dump.",
        "pprint(arr)",
    ),
    d(
        "log_debug",
        MISC,
        "log_debug(msg: str) -> void",
        "Log at debug level to stderr (RUST_LOG).",
        r#"log_debug("start")"#,
    ),
    d(
        "log_info",
        MISC,
        "log_info(msg: str) -> void",
        "Log at info level to stderr.",
        r#"log_info("start")"#,
    ),
    d(
        "log_warn",
        MISC,
        "log_warn(msg: str) -> void",
        "Log at warn level to stderr.",
        r#"log_warn("slow")"#,
    ),
    d(
        "log_error",
        MISC,
        "log_error(msg: str) -> void",
        "Log at error level to stderr.",
        r#"log_error("failed")"#,
    ),
    d(
        "version",
        MISC,
        "version() -> str",
        "zawk version.",
        "version()",
    ),
    d(
        "assert",
        MISC,
        "assert(cond: bool[, msg: str]) -> void",
        "A statement, not usable in an expression: if cond is false (tested as by if), print msg (by default the source of cond and its location) to stderr and exit with code 2.",
        "assert(NF == 5, f\"line {NR}: expect 5 fields, got {NF}\")",
    ),
    d(
        "assert_eq",
        MISC,
        "assert_eq(left: any, right: any[, msg: str]) -> void",
        "A statement, not usable in an expression: if left == right is false, print msg, both values and the location to stderr and exit with code 2.",
        "assert_eq(trim(\" a \"), \"a\", \"trim should strip spaces\")",
    ),
    d(
        "exit",
        MISC,
        "exit([code: int]) -> void",
        "Exit with code (default 0), running END actions.",
        "exit(1)",
    ),    // DataFrame
    d(
        "df_read",
        DATAFRAME,
        "df_read(path: str[, format: str[, options: str]]) -> str",
        "Load a table (csv, tsv, json, jsonl, parquet, avro, xlsx `book.xlsx#Sheet2`, markdown, `sqlite://db#table`, `mysql://`, `postgres://`, http(s), s3, compressed) and return its handle `df#N`; the format comes from the extension or the content by default. Options: `infer_types=1;header=0;limit=N;columns=a,b`. CSV/TSV text stays strnum text unless `infer_types=1`.",
        "d = df_read(\"orders.csv\")",
    ),
    d(
        "df_new",
        DATAFRAME,
        "df_new([schema: str]) -> str",
        "An empty table with the columns of schema (`name,age:int,city`; `:TYPE` as for `-o parquet`).",
        "d = df_new(\"city,amount:float\")",
    ),
    d(
        "df_append",
        DATAFRAME,
        "df_append(d: str, values: any...) -> int",
        "Append a row (missing values are null, extra ones add columns cN); returns the number of rows. A value not of a declared column's type is stored as null with a warning (ERRNO is set). Collects rows in the main loop.",
        "df_append(d, $FI[\"city\"], $FI[\"amount\"])",
    ),
    d(
        "df_append_record",
        DATAFRAME,
        "df_append_record(d: str) -> int",
        "Append the fields $1..$NF of the current record; an empty table first gets the columns of the header (FI), or takes the record as its header without -H (an error in the main rules of -p, where the first record to come is not the first line: use -H or df_new(\"a,b,...\")). Returns the number of rows.",
        "d = df_new(); df_append_record(d)",
    ),
    d(
        "df_select",
        DATAFRAME,
        "df_select(d: str, columns: str) -> str",
        "A table of the given columns, in that order (`a, b as x`, `$\"first name\"`, `$3`).",
        "df_select(d, \"name, age as years\")",
    ),
    d(
        "df_drop",
        DATAFRAME,
        "df_drop(d: str, columns: str) -> str",
        "A table without the given columns.",
        "df_drop(d, \"password\")",
    ),
    d(
        "df_filter",
        DATAFRAME,
        "df_filter(d: str, expr: str, params: any...) -> str",
        "The rows for which expr (an awk expression over the columns, with strnum comparisons, `~` regexes, `in (...)` and @name parameters given as name/value pairs) is true.",
        "df_filter(d, \"age > @min && city ~ /^B/\", \"min\", 30)",
    ),
    d(
        "df_mutate",
        DATAFRAME,
        "df_mutate(d: str, assignments: str, params: any...) -> str",
        "Add or replace columns: `x = a * 2, y = upper(name)`; an assignment may use the columns assigned before it; `$2 = ...` replaces the 2nd column. Arithmetic on a missing value is null, as in SQL (use `coalesce(x, 0)` for 0).",
        "df_mutate(d, \"total = price * qty\")",
    ),
    d(
        "df_sort",
        DATAFRAME,
        "df_sort(d: str, keys: str) -> str",
        "A stable sort on the keys, each `asc` (default) or `desc`, compared as awk compares; `num`/`str` or `@val_num_desc` force the comparison. Nulls and missing values (`\"\"`) come first ascending, last with `desc`.",
        "df_sort(d, \"total desc, name\")",
    ),
    d(
        "df_head",
        DATAFRAME,
        "df_head(d: str[, n: int]) -> str",
        "The first n rows (10 by default).",
        "df_head(d, 5)",
    ),
    d(
        "df_tail",
        DATAFRAME,
        "df_tail(d: str[, n: int]) -> str",
        "The last n rows (10 by default).",
        "df_tail(d, 5)",
    ),
    d(
        "df_slice",
        DATAFRAME,
        "df_slice(d: str, from: int[, n: int]) -> str",
        "n rows (all by default) from row from (1-based).",
        "df_slice(d, 11, 10)",
    ),
    d(
        "df_distinct",
        DATAFRAME,
        "df_distinct(d: str[, columns: str]) -> str",
        "The first row of each distinct value of the columns (all by default), in order.",
        "df_distinct(d, \"user_id\")",
    ),
    d(
        "df_group",
        DATAFRAME,
        "df_group(d: str, keys: str[, aggregates: str]) -> str",
        "One row per distinct key (in order of appearance) with the aggregates sum mean min max median quantile(x, q) var stddev mode count count_distinct first last concat(x, sep) of expressions (`sum(amount) as total, count() as n`); missing values are skipped as by `_sum`. Keys \"\" aggregate the whole table; the default aggregate is count().",
        "df_group(d, \"city\", \"sum(amount) as total, count() as n\")",
    ),
    d(
        "df_join",
        DATAFRAME,
        "df_join(a: str, b: str, on: str[, how: str]) -> str",
        "Hash join of two tables on key columns (`id`, `user_id=id`, `a,b`); how is inner (default), left, right, full, semi or anti.",
        "df_join(orders, users, \"user_id=id\", \"left\")",
    ),
    d(
        "df_concat",
        DATAFRAME,
        "df_concat(a: str, b: str, rest: str...) -> str",
        "The rows of the tables one after the other, with columns matched by name.",
        "df_concat(jan, feb)",
    ),
    d(
        "df_pivot",
        DATAFRAME,
        "df_pivot(d: str, rows: str, column: str, aggregate: str) -> str",
        "A wide table: one row per value of the rows columns, one column per value of column (sorted), cells aggregated (`sum(n)`).",
        "df_pivot(d, \"day\", \"level\", \"sum(n)\")",
    ),
    d(
        "df_melt",
        DATAFRAME,
        "df_melt(d: str, ids: str[, variable: str[, value: str]]) -> str",
        "A long table: the id columns, the name of each other column (variable) and its value (value).",
        "df_melt(d, \"day\")",
    ),
    d(
        "df_nrow",
        DATAFRAME,
        "df_nrow(d: str) -> int",
        "Number of rows.",
        "for (i = 1; i <= df_nrow(d); i++) print df_get(d, i, \"name\")",
    ),
    d(
        "df_ncol",
        DATAFRAME,
        "df_ncol(d: str) -> int",
        "Number of columns.",
        "df_ncol(d)",
    ),
    d(
        "df_get",
        DATAFRAME,
        "df_get(d: str, row: int, column: str) -> str",
        "The cell at row (1-based) of column (a name or a 1-based number), as awk sees it.",
        "df_get(d, 1, \"name\")",
    ),
    d(
        "df_schema",
        DATAFRAME,
        "df_schema(d: str) -> str",
        "The columns and their types: `name:string,age:int64` (a name with `,`, `:` or `\"` is quoted as a CSV field).",
        "print df_schema(d)",
    ),
    d(
        "df_describe",
        DATAFRAME,
        "df_describe(d: str) -> str",
        "A summary of each column (type, count, nulls, distinct, min, max, mean, std) as a table.",
        "print df_describe(d)",
    ),
    d(
        "df_to_csv",
        DATAFRAME,
        "df_to_csv(d: str) -> str",
        "The table as CSV text, with a header line.",
        "csv = df_to_csv(d)",
    ),
    d(
        "df_to_json",
        DATAFRAME,
        "df_to_json(d: str) -> str",
        "The table as a JSON array of objects.",
        "json = df_to_json(d)",
    ),
    d(
        "df_print",
        DATAFRAME,
        "df_print(d: str[, format: str]) -> int",
        "Print the table to stdout, through the same output as print: in format (csv, tsv, json, jsonl, markdown, table), else as the `-o` output (one table: the header is written only when it starts stdout), else as text separated by OFS with a header line. Returns the number of rows.",
        "df_print(df_head(d, 10), \"table\")",
    ),
    d(
        "df_write",
        DATAFRAME,
        "df_write(d: str, path: str[, format: str]) -> int",
        "Write the table to a file or s3:// object as csv, tsv, json, jsonl, markdown, table, parquet, avro or xlsx (from the extension by default; .gz compresses), as `-o` writes them. Returns the number of rows.",
        "df_write(d, \"out.parquet\")",
    ),
    d(
        "df_free",
        DATAFRAME,
        "df_free(d: str) -> int",
        "Release a table: 1 if it existed. Tables are released at exit anyway.",
        "df_free(d)",
    ),
    d(
        "df_columns",
        DATAFRAME,
        "df_columns(d: str, arr: map[int]str) -> int",
        "The column names in arr[1..n]; returns n.",
        "n = df_columns(d, names)",
    ),
    d(
        "df_col",
        DATAFRAME,
        "df_col(d: str, column: str, arr: map[int]str) -> int",
        "The values of a column in arr[1..n]; returns n. Then use `_median(arr)` and the other array functions.",
        "df_col(d, \"latency\", lat); print _median(lat)",
    ),
    d(
        "df_row",
        DATAFRAME,
        "df_row(d: str, row: int, arr: map[str]str) -> int",
        "Row row (1-based) in arr[column name]; returns the number of columns.",
        "df_row(d, i, row); print row[\"name\"]",
    ),
    d(
        "df_to_map",
        DATAFRAME,
        "df_to_map(d: str, key: str, value: str, arr: map[str]str) -> int",
        "arr[key] = value for each row (a later row wins); returns the number of rows.",
        "df_to_map(users, \"id\", \"name\", names)",
    ),
    d(
        "df_from_array",
        DATAFRAME,
        "df_from_array(arr: map[str]str[, names: str]) -> str",
        "A table of the keys and values of an array (columns `key,value` by default), sorted by key.",
        "d = df_from_array(count, \"word,n\")",
    ),
];

impl FunctionDoc {
    pub(crate) fn params(&self) -> Vec<Param> {
        let start = self.signature.find('(').map_or(0, |i| i + 1);
        let end = self.signature.rfind(") -> ").unwrap_or(start).max(start);
        let mut params = vec![];
        let mut push = |param: &mut String, optional: bool| {
            let text = std::mem::take(param);
            let text = text.trim();
            if !text.is_empty() {
                let (name, ty) = text.split_once(':').unwrap_or((text, "any"));
                params.push(Param {
                    name: name.trim().to_string(),
                    ty: ty.trim().to_string(),
                    optional,
                });
            }
        };
        // A `[` makes this and the following parameters optional, except in a `map[K]V` type.
        let mut optional = false;
        let mut param = String::new();
        let mut chars = self.signature[start..end].chars();
        while let Some(c) = chars.next() {
            match c {
                '[' if param.ends_with("map") => {
                    param.push(c);
                    for c in chars.by_ref() {
                        param.push(c);
                        if c == ']' {
                            break;
                        }
                    }
                }
                '[' => {
                    push(&mut param, optional);
                    optional = true;
                }
                ']' => {}
                ',' => push(&mut param, optional),
                _ => param.push(c),
            }
        }
        push(&mut param, optional);
        params
    }

    pub(crate) fn returns(&self) -> &'static str {
        self.signature
            .rsplit_once("->")
            .map_or("void", |(_, r)| r.trim())
    }

    pub(crate) fn to_json(&self) -> Value {
        let params: Vec<Value> = self
            .params()
            .iter()
            .map(|p| json!({"name": p.name, "type": p.ty, "optional": p.optional}))
            .collect();
        json!({
            "name": self.name,
            "category": self.category,
            "signature": self.signature,
            "params": params,
            "returns": self.returns(),
            "summary": self.summary,
            "example": self.example,
        })
    }
}

/// The minimum and maximum number of arguments of the builtin `name`, from its documented
/// signature; `None` for an undocumented or variadic function.
pub(crate) fn arg_range(name: &str) -> Option<(usize, usize)> {
    let doc = FUNCTION_DOCS.iter().find(|f| f.name == name)?;
    let params = doc.params();
    if params.iter().any(|p| p.ty.ends_with("...")) {
        return None;
    }
    let required = params.iter().filter(|p| !p.optional).count();
    Some((required, params.len()))
}

/// The docs whose name contains `filter`, or whose category is `filter` (case-insensitive, also
/// as a slug such as `datetime`).
pub(crate) fn find(filter: Option<&str>) -> Vec<&'static FunctionDoc> {
    FUNCTION_DOCS
        .iter()
        .filter(|f| match filter {
            None => true,
            Some(q) => {
                f.name.contains(q)
                    || f.category.eq_ignore_ascii_case(q)
                    || category_by_name(q) == Some(f.category)
            }
        })
        .collect()
}

/// Fuzzy search: the docs that match every whitespace-separated term of `query`, best first.
///
/// A term matches a function by its name (exactly, as a prefix, as a substring, as a
/// subsequence like `strftm` for `strftime`, or with one typo against a `_`-separated part of
/// the name), by its category, or by a word in its summary, signature or example; all
/// comparisons ignore case. Functions with equal scores keep their reference order.
pub(crate) fn search<'a>(docs: &[&'a FunctionDoc], query: &str) -> Vec<&'a FunctionDoc> {
    let terms: Vec<String> = query.split_whitespace().map(|t| t.to_lowercase()).collect();
    if terms.is_empty() {
        return docs.to_vec();
    }
    let mut scored: Vec<(u32, usize, &FunctionDoc)> = docs
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let mut total = 0;
            for term in &terms {
                let score = term_score(f, term);
                if score == 0 {
                    return None;
                }
                total += score;
            }
            Some((total, i, *f))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, f)| f).collect()
}

fn term_score(f: &FunctionDoc, term: &str) -> u32 {
    let name = f.name.to_lowercase();
    let category = f.category.to_lowercase();
    if name == *term {
        return 100;
    }
    let mut score = 0;
    if name.starts_with(term) {
        score = score.max(70);
    } else if name.contains(term) {
        score = score.max(50);
    }
    if category == *term || category.split('/').any(|c| c == term) {
        score = score.max(45);
    } else if category.contains(term) {
        score = score.max(30);
    }
    let summary = f.summary.to_lowercase();
    if contains_word(&summary, term) {
        score = score.max(25);
    } else if starts_word(&summary, term) {
        score = score.max(15);
    }
    if score > 0 {
        // more mentions in the summary and example rank higher among equals
        let mentions = summary.matches(term).count() + f.example.to_lowercase().matches(term).count();
        return score + mentions.min(5) as u32;
    }
    if f.signature.to_lowercase().contains(term) || f.example.to_lowercase().contains(term) {
        return 10;
    }
    if term.chars().count() >= 3 && is_subsequence(term, &name) {
        return 8;
    }
    if term.chars().count() >= 4 && name.split('_').any(|part| within_one_edit(term, part)) {
        return 6;
    }
    0
}

/// Whether `text` contains `word` delimited by non-identifier characters.
fn contains_word(text: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, w)| {
        !text[..i].chars().next_back().is_some_and(is_ident)
            && !text[i + w.len()..].chars().next().is_some_and(is_ident)
    })
}

/// Whether a word of `text` starts with `prefix`.
fn starts_word(text: &str, prefix: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(prefix)
        .any(|(i, _)| !text[..i].chars().next_back().is_some_and(is_ident))
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|c| chars.any(|h| h == c))
}

/// Whether `a` and `b` differ by at most one insertion, deletion or substitution.
fn within_one_edit(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    if long.len() - short.len() > 1 {
        return false;
    }
    let prefix = short.iter().zip(long.iter()).take_while(|(x, y)| x == y).count();
    if prefix == short.len() {
        return true;
    }
    let skip = if short.len() == long.len() { 1 } else { 0 };
    short[prefix + skip..] == long[prefix + 1..]
}

/// NDJSON with one function per line: compact for agents, streamable, and still greppable.
pub(crate) fn render_ndjson(docs: &[&FunctionDoc]) -> String {
    docs.iter().map(|f| format!("{}\n", f.to_json())).collect()
}

/// Search results in rank order, each with its category, since a ranked list is not grouped.
pub(crate) fn render_ranked(docs: &[&FunctionDoc]) -> String {
    docs.iter()
        .map(|f| {
            format!(
                "{}  [{}]\n    {}  e.g. {}\n",
                f.signature, f.category, f.summary, f.example
            )
        })
        .collect()
}

pub(crate) fn render_text(docs: &[&FunctionDoc]) -> String {
    let mut out = String::new();
    let mut category = "";
    for f in docs {
        if f.category != category {
            category = f.category;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("# {}\n", category));
        }
        out.push_str(&format!(
            "{}\n    {}  e.g. {}\n",
            f.signature, f.summary, f.example
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories() {
        // Every function is in a listed category, and every category has functions.
        for f in FUNCTION_DOCS {
            assert!(CATEGORIES.contains(&f.category), "{}: {}", f.name, f.category);
        }
        for c in CATEGORIES {
            assert!(FUNCTION_DOCS.iter().any(|f| f.category == *c), "{}", c);
        }
        assert_eq!(category_by_name("datetime"), Some(DATETIME));
        assert_eq!(category_by_name("Date/Time"), Some(DATETIME));
        assert_eq!(category_by_name("IO"), Some(IO));
        assert_eq!(category_by_name("dataframe"), Some(DATAFRAME));
        assert_eq!(category_by_name("nope"), None);
        assert_eq!(category_by_name("/"), None);
    }
    use crate::builtins::FUNCTIONS;
    use hashbrown::HashSet;

    /// Builtins that are parsed as syntax rather than looked up in `FUNCTIONS`.
    const SYNTAX_FUNCTIONS: &[&str] = &["sprintf", "assert", "assert_eq"];

    #[test]
    fn search_functions() {
        let all = find(None);
        let names = |q: &str| -> Vec<&str> { search(&all, q).iter().map(|f| f.name).collect() };
        // exact name first
        assert_eq!(names("strftime")[0], "strftime");
        // category match
        let date = names("date");
        assert!(date.contains(&"strftime") && date.contains(&"mktime"), "{:?}", date);
        // case-insensitive, multiple terms are ANDed
        let parsed = names("DATE parse");
        assert!(!parsed.is_empty() && parsed.len() < date.len(), "{:?}", parsed);
        // subsequence and typo
        assert!(names("strftm").contains(&"strftime"));
        assert!(names("timestmp").iter().any(|n| n.contains("timestamp") || n.contains("time")));
        assert!(names("no-such-function-zz").is_empty());
        assert_eq!(names("  ").len(), all.len());
    }

    #[test]
    fn one_edit() {
        assert!(within_one_edit("abc", "abc"));
        assert!(within_one_edit("abc", "abd"));
        assert!(within_one_edit("abc", "ab"));
        assert!(within_one_edit("ac", "abc"));
        assert!(!within_one_edit("abc", "xyz"));
        assert!(!within_one_edit("a", "abc"));
    }

    #[test]
    fn docs_cover_all_builtins() {
        let documented: HashSet<&str> = FUNCTION_DOCS.iter().map(|f| f.name).collect();
        assert_eq!(
            documented.len(),
            FUNCTION_DOCS.len(),
            "duplicate function docs"
        );
        let mut missing: Vec<_> = FUNCTIONS
            .keys()
            .filter(|k| !documented.contains(*k))
            .collect();
        missing.sort();
        assert!(
            missing.is_empty(),
            "builtins without docs in function_docs.rs: {:?}",
            missing
        );
        let mut unknown: Vec<_> = documented
            .iter()
            .filter(|n| !FUNCTIONS.contains_key(*n) && !SYNTAX_FUNCTIONS.contains(n))
            .collect();
        unknown.sort();
        assert!(
            unknown.is_empty(),
            "docs for unknown functions: {:?}",
            unknown
        );
    }

    #[test]
    fn signatures_are_well_formed() {
        for f in FUNCTION_DOCS {
            assert!(
                f.signature.starts_with(&format!("{}(", f.name)),
                "bad signature: {}",
                f.signature
            );
            assert!(
                f.signature.contains(") -> "),
                "missing return type: {}",
                f.signature
            );
            assert!(
                f.example.contains(f.name),
                "example of {} does not call it: {}",
                f.name,
                f.example
            );
            assert!(!f.summary.is_empty(), "missing summary: {}", f.name);
            for p in f.params() {
                assert!(
                    !p.name.is_empty() && !p.ty.is_empty(),
                    "bad param in {}",
                    f.signature
                );
            }
        }
    }

    #[test]
    fn signature_params() {
        let optional = |name: &str| -> Vec<bool> {
            let f = FUNCTION_DOCS.iter().find(|f| f.name == name).unwrap();
            f.params().iter().map(|p| p.optional).collect()
        };
        assert_eq!(optional("trim"), [false, true]);
        assert_eq!(optional("strftime"), [true, true, true]);
        assert_eq!(optional("pairs"), [false, true, true]);
        assert_eq!(optional("gensub"), [false, false, false, true]);
        assert!(optional("ulid").is_empty());
        let jwt = FUNCTION_DOCS.iter().find(|f| f.name == "jwt").unwrap();
        assert_eq!(jwt.params()[2].ty, "map[str]str");
        assert_eq!(jwt.returns(), "str");
    }

    #[test]
    fn stdlib_md_covers_all_builtins() {
        let stdlib = include_str!("../info/stdlib.md");
        let is_ident = |c: char| c.is_alphanumeric() || c == '_';
        // `name(` not preceded by an identifier character, so that `for(` is not `or(`
        let called = |name: &str| {
            let call = format!("{}(", name);
            stdlib
                .match_indices(&call)
                .any(|(i, _)| !stdlib[..i].chars().next_back().is_some_and(is_ident))
        };
        let mentioned = |name: &str| {
            stdlib.contains(&format!("`{}`", name))
                || called(name)
                || stdlib.lines().any(|l| {
                    l.starts_with('#')
                        && l.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                            .any(|w| w == name)
                })
        };
        let mut missing: Vec<_> = FUNCTION_DOCS
            .iter()
            .map(|f| f.name)
            .filter(|n| !mentioned(n))
            .collect();
        missing.sort();
        assert!(
            missing.is_empty(),
            "functions not documented in info/stdlib.md: {:?}",
            missing
        );
    }
}
