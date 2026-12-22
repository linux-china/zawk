zawk Standard Library
====================

Standard library for AWK with text, math, crypto, kv, database, network etc.

zawk stdlib Cheat Sheet: https://cheatography.com/linux-china/cheat-sheets/zawk/

Functions working with external services or user supplied keys (network, kv, crypto, ...) do not stop
the program on failure: they print a warning to stderr, such as
`zawk: warning: kv_get: failed to connect to redis://127.0.0.1:6379: Connection refused`, and return
an empty value (an empty string or array, or `0` for an HTTP status). Each distinct warning is printed
once (at most 1024 of them), and the number of warnings not shown is printed when the program exits.

The failure also sets `ERRNO` to the message without the `zawk: warning: ` prefix (for `http_get`/`http_post`,
a network error or a cut-off response body, which makes the status `0`; an HTTP error status such as `404` is not a failure), so a script can tell a failure from an empty result.
`ERRNO` is not cleared when a call succeeds, so clear it first:

```awk
ERRNO = ""
rows = sqlite_query("app.db", "select name from users")
if (ERRNO != "") { print "query failed: " ERRNO > "/dev/stderr"; exit 1 }
```

`try E else F` does the same in one expression, without printing the warning: the result is `F` when `E`
fails, and `F` can read `ERRNO` (see the reference):

```awk
rows = try sqlite_query("app.db", "select name from users") else fail("query failed: " ERRNO)
```

The same holds for the parse functions. A program error, such as an invalid regex (`rparse`, `grok`) or an unknown
format or algorithm (`escape`, `encode`, `is`, ...), gives a warning and an empty result. So does input that cannot
be parsed (`from_json`, `url`, `semver`, `shlex`, `datetime`, `decode`, ...); empty input is not an error and gives
an empty array silently.

A user-defined function with the same name as a stdlib function (such as `trim`, `max` or `abs`)
takes precedence over it in the whole program, so existing AWK programs that define these helpers
keep working. The builtin functions of POSIX awk and gawk (`length`, `substr`, `split`, `gsub`,
`sprintf`, ...) cannot be redefined, as in gawk.

# Text functions

Text is encoding with utf-8 by default.

### length

Get unicode character length of text: `length($1)`, `length("你好")` to `2`.

### strlen

Get byte length of text: `strlen($1)`, `strlen("你好")` to `6`.

### char_at

Get char at index: `char_at($1, 1)`, starts from 1. If index is out of range, return empty string.

### chars

Return char array of text: `ar=chars($1)`, starts from 1.

### match(text, re[, arr])

Returns the position of the leftmost match of `re` in `text`, or `0` if there is none. `RSTART` is set with the start
of the match and `RLENGTH` with its length (`-1` if there is no match).

As in gawk, the optional array `arr` receives the matched text in `arr[0]` and the groups in `arr[1]`, `arr[2]`, ...;
named groups `(?P<name>...)` are also stored as `arr["name"]`:
`match("ab12", /(?P<w>[a-z]+)([0-9]+)/, m)` gives `m[0]="ab12"`, `m[1]="ab"`, `m[2]="12"` and `m["w"]="ab"`.

### substr(text, i[, j])

The 1-indexed substring of string s starting from index i and continuing for the next j characters or until the end of s
if i+j exceeds the length of s or if s is not provided.
As in gawk, a start before the first character starts at the first character and keeps the length:
`substr("hello", 0, 3)` and `substr("hello", -1, 3)` are both `hel`. Positions count characters, not bytes.

### sub(re, repl[, target])

Substitutes `repl` for the first matching occurrence of regular expression `re` in `target` (`$0` by default), in place,
and returns the number of substitutions (0 or 1).

### gsub(re, repl[, target])

Like sub, but with all occurrences substituted, not just the first; returns the number of substitutions.

### index(haystack, needle)/last_index()

* `index(text, 's')`: the first index within haystack in which the string needle occurs, 0 if needle does not appear.
* `last_index(text,'s')`: the last index within haystack in which the string needle occurs, 0 if needle does not appear.

Positions count characters, as `length()` and `substr()` do: `index("中文abc", "a")` is `3`, so
`substr(s, index(s, x))` works on multibyte text. `match()`, `RSTART` and `RLENGTH` count characters too.

### split(text, arr[, fs[, seps]])

Splits the string s according to fs, placing the results in the array `arr`. If fs is not specified then the FS variable
is
used to split s.

As in gawk, the optional array `seps` receives the separators: `seps[i]` is the separator between `arr[i]` and
`arr[i+1]`. When fs is `" "`, leading and trailing blanks are kept in `seps[0]` and `seps[n]`, so the original text can be
rebuilt from the parts: `n = split("a=1; b=2", parts, /[=;]/, seps)`.

### patsplit(text, arr, re[, seps])

The counterpart of `split()` (and of gawk's `FPAT`, which zawk does not support): the matches of the regex `re` in the
string become the elements of `arr`, and the text around them goes to the optional array `seps`, as in gawk:
`seps[0]` is the text before `arr[1]` and `seps[i]` the text after `arr[i]` (both kept even when empty). An empty
match is a field unless it directly follows another match. Returns the number of matches.

```awk
n = patsplit("a1b22c333", nums, /[0-9]+/)               # 3: nums[1]="1", nums[2]="22", nums[3]="333"
n = patsplit("x,\"y,z\",,w", f, /([^,]*)|("[^"]+")/)    # CSV-like fields: x, "y,z", "", w
```

### last_part(s [, sep])

Get last part with sep: `last_part("a/b/c", "/")` to `c`.

If sep is not provided, zawk will use `/` to search first, if not found, zawk will use `.` to search.

* `last_part("a/b/c")` to `c`
* `last_part("a.b.c")` to `c`

### sprintf(fmt, s, ...)

Returns a string formatted according to fmt and provided arguments. The goal is to provide the semantics of the libc
sprintf function.

### printf(fmt, s, ...) [>[>] out]

Like sprintf but the result of the operation is written to standard output, or to out according to the append or
overwrite semantics specified by > or >>. Like print, printf can be called without parentheses around its arguments,
though arguments are parsed differently in this mode to avoid ambiguities.

### gensub(re, repl, how[, target])

As in gawk: returns target (`$0` by default) with the `how`-th match of re replaced by repl, or all matches if `how`
starts with `g`. Target is not changed, and `\1`..`\9` in repl refer to the groups of re:
`gensub(/(a)(b)/, "\\2\\1", "g", "abab")` is `baba`.

### hex(s)

Returns the hexadecimal integer (e.g. 0x123abc or ff, after optional blanks and sign) encoded in s, or 0 otherwise.
The digits are read as a 64-bit unsigned value (wrapping around beyond 16 digits) with the same bits as the result,
so a 64-bit hash or id keeps all its bits: `hex("ffffffffffffffff")` returns -1.

`hex("0xFF")` returns 255. Please use `strtonum("0x11")` instead.

### join_fields(i, j[, sep])

Returns columns i through j (1-indexed, inclusive) concatenated together, joined by sep, or by OFS if sep is not
provided.

### join_csv(i, j)

Like join_fields but with columns joined by , and escaped using escape_csv.

### join_tsv(i, j)

Like join_fields but with columns joined by tabs and escaped using escape_tsv.

### tolower(s)

Returns a copy of s where all uppercase characters are replaced with their lowercase counterparts. It is Unicode aware:
`tolower("ÄBC")` is `äbc`.

### toupper(s)

Returns a copy of s where all lowercase characters are replaced with their uppercase counterparts (Unicode aware).

### strtonum:

The numeric value of a string, as in gawk: `strtonum("0x11")` is `17` (hexadecimal) and `strtonum("017")` is `15`
(octal, a leading `0`). Digits `8` or `9`, a `.` or an exponent make the number decimal: `strtonum("018")` is `18`.
Input that looks like a decimal number, such as the field `017`, is decimal: `strtonum($1)` is `17`, while
`strtonum($1 "")` is `15`.

As a zawk extension, `strtonum()` also reads octal numbers with a `0o`/`0O` prefix and binary numbers with a
`0b`/`0B` prefix, up to the first digit that does not belong: `strtonum("0o52")` and `strtonum("0b101010")` are
`42`, `strtonum("0b12")` is `1`. As for `0x`, a sign or leading blanks before the prefix make a string decimal
(`strtonum("-0b1")` is `0`), while input such as the field `-0b101` keeps its sign (`strtonum($1)` is `-5`).
Only `strtonum()` reads these prefixes: `float("0b101")` and `"0b101"+0` are `0`.

As a zawk extension, a decimal number may group its integer digits by thousands with `,` or `_` (one kind per
number): `strtonum("1_000")` and `strtonum("1,234.5")` are `1000` and `1234.5`. The first group has one to three
digits and every later group exactly three, so `strtonum("1,2")` is `1`. Plain conversion does not do this:
`"1_000"+0` and `float("1_000")` are both `1`.

### trim

Trim text with space by default. `trim($1)`.
Trim text with chars with `trim($1, "[]()")`

### ltrim/rtrim

Like `trim`, but only at the start (`ltrim`) or at the end (`rtrim`) of the text, as DuckDB's `ltrim`/`rtrim`:

```awk
ltrim("  hi  ")          # "hi  "
rtrim("  hi  ")          # "  hi"
ltrim("xxhixx", "x")     # "hixx"
rtrim("0.500", "0")      # "0.5"
```

### reverse

`reverse(s)`: the characters of `s` in reverse order. A character with combining marks or an emoji sequence
(a grapheme cluster) stays whole, and bytes that are not valid UTF-8 are kept.

```awk
reverse("hello")         # "olleh"
reverse("你好世界")       # "界世好你"
```

### replace

`replace(s, from, to)`: every occurrence of the text `from` replaced by `to`. Unlike `gsub`, `from` is plain text and
not a regex, so `.`, `$`, `(` and `\` need no escaping, and `to` has no special `&`. An empty `from` changes nothing.

```awk
replace("a.b.c", ".", "::")           # "a::b::c"
replace("price: $10", "$", "USD ")    # "price: USD 10"
```

### translate

`translate(s, from, to)`: each character of `s` that is in `from` is replaced by the character at the same position
in `to`, or removed when `to` is shorter, like the `tr` command and DuckDB's `translate`:

```awk
translate("hello", "el", "ip")    # "hippo"
translate("12345", "143", "ax")   # "a2x5": 1 -> a, 4 -> x, 3 is removed
translate("2024/01/15", "/", "-") # "2024-01-15"
```

### left/right

`left(s, n)`: the first `n` characters of `s`, and `right(s, n)` the last `n`. A negative `n` gives all but the last
(`left`) or first (`right`) `-n` characters. Characters, not bytes, are counted.

```awk
left("hello", 2)      # "he"
right("hello", 2)     # "lo"
left("hello", -2)     # "hel"
right("hello", -2)    # "llo"
right("你好世界", 2)   # "世界"
```

### nfc_normalize

`nfc_normalize(s)`: `s` in Unicode Normalization Form C (NFC), as DuckDB's `nfc_normalize`: a letter followed by combining
marks is composed into one character when Unicode has one. The same text may come either way from different sources
(macOS file names are decomposed, for example), so normalize it before comparing, grouping or sorting.
Bytes that are not valid UTF-8 are kept.

```awk
nfc_normalize("cafe\xcc\x81") == "café"   # 1: "e" + U+0301 COMBINING ACUTE ACCENT (bytes CC 81) is "é" (U+00E9)
{ count[nfc_normalize($1)]++ }            # "é" counted once, however it is encoded
```

### normalize_space

`normalize_space(s)`: `s` cleaned for comparing, grouping and joining, a common data-cleaning step for text copied from
web pages, Excel or other systems:

- invisible characters are removed: zero-width space U+200B, word joiner U+2060 (and U+2061-U+2064), BOM / zero-width
  no-break space U+FEFF, Mongolian vowel separator U+180E. The zero-width non-joiner U+200C and joiner U+200D are removed
  too, except between two non-ASCII characters, where they are part of the text (emoji sequences such as `👨‍👩‍👧`,
  Persian or Indic words);
- every run of whitespace, ASCII (space, `\t`, `\n`, `\r`, `\v`, `\f`) or Unicode (NBSP U+00A0, narrow NBSP U+202F,
  U+2000-U+200A, ideographic space U+3000, ...), is collapsed into one ASCII space;
- leading and trailing whitespace is trimmed.

Bytes that are not valid UTF-8 are kept.

```awk
normalize_space("\xef\xbb\xbf  Jackie\xc2\xa0\xc2\xa0Chan\t")   # "Jackie Chan": BOM, NBSP and tab cleaned
{ count[normalize_space($1)]++ }                              # "Leo Chen", " Leo  Chen" and "Leo\u200bChen" ... counted once
```

### chr/ord

`chr(n)`: the character with the Unicode code point `n`, `""` when `n` is not a code point.
`ord(s)`: the code point of the first character of `s`, `0` for an empty string (and the value of the byte when it is
not valid UTF-8). Same as gawk's `ordchr` extension.

```awk
chr(65)        # "A"
chr(0x4F60)    # "你"
ord("A")       # 65
ord("你好")    # 20320
```

### bar

`bar(x, min, max[, width])`: a horizontal bar of `width` characters (80 by default), empty for `min` and full for
`max` (`x` is clamped to the range), drawn with Unicode blocks in steps of 1/8 of a character and padded with spaces
to `width`, as DuckDB's `bar`. Handy for reports in the terminal:

```awk
# requests per host as a bar chart
{ count[$1]++ }
END { for (h in count) printf "%-15s %s %d\n", h, bar(count[h], 0, _max(count), 30), count[h] }
```

`bar(5, 0, 10, 10)` is `"█████     "`.

### truncate

`truncate($1, 10)` or `truncate($1, 10, "...")`

### capitalize/uncapitalize:

`capitalize("hello") # Hello` or `uncapitalize("Hello") # hello`

### camel_case: functions/attribute names

`camel_case("hello World") # helloWorld`

### kebab_case: file names

`kebab_case("hello world") # hello-world`

### snake_case: functions/attribute names

`snake_case("hello world") # hello_world`

### pascal_case: types/class/component names

`pascal_case("hello_world") # HelloWorld`

### title_case: headlines

`title_case("hello world") # Hello World`

Note: words are split only by whitespace and punctuation (an apostrophe inside a word is kept: `title_case("don't stop") # Don't Stop`),
then the first letter of each word is uppercased and the rest kept as is, so acronyms and inner capitals survive:
`title_case("NASA launch") # NASA Launch`, `title_case("hello wORLD") # Hello WORLD`.

**Word boundaries** for `camel_case`, `pascal_case`, `snake_case` and `kebab_case`: any non-letter/digit character, a lowercase
letter or digit followed by an uppercase letter, and the last capital of an acronym followed by a lowercase letter, so all four
agree on `HTTPServer`: `httpServer`, `HttpServer`, `http_server`, `http-server`.

### isint

`isint("123")`

### isnum

`isnum("1234.01")`

`isnum(x)` uses the same rules as strnum conversion, so it is true exactly when `x + 0` gives the number `x` spells:
decimal (with optional exponent) or `0x` hex, with optional sign and surrounding blanks. A bare `inf`/`nan` converts to 0, so
`isnum("inf")` is 0, while the signed forms `+inf`, `-nan` are numbers.

### isnull

`isnull($3)`: 1 if the value is the `--null` text, that is a NULL read from a database, JSON Lines, Parquet or Avro input.
Without `--null`, NULLs are read as the empty string and `isnull()` is always 0.

```shell
# NULL and '' are told apart; -o jsonl writes NULL as null, -o tsv as \N (for PostgreSQL COPY / MySQL LOAD DATA)
zawk --null '\N' -o jsonl 'BEGIN{print "name","age:number"} {print $1, $2}' 'postgresql://...#select name, age from people'
zawk --null '\N' '{print isnull($FI["age"]) ? "unknown" : $FI["age"]}' 'sqlite://./demo.db#user'
```

With `--null text`:

- NULLs of database tables/queries (`sqlite://`, `mysql://`, `postgresql://` input and `*_query` results), and `null`
  of JSON Lines, Parquet and Avro input are read as `text`; a missing JSON key is still the empty string.
- A field that is `text` is written as `\N` by `-o tsv` (other backslashes are escaped as `\\`), and as null by
  `-o jsonl`, `-o parquet` and `-o avro` (for every column type, including strings); `-o csv` and plain output write
  `text` as is.
- A query parameter (`sqlite_execute`, `mysql_execute`, `pg_execute`, `*_query`) that is `text` is bound as NULL.

### is(format,txt)

Validate text format, such as: `is("email", "demo@example.com")`. Format list:

- email
- url: an absolute `http`/`https`/`ftp` URL with a non-empty host, so `http://` and `mailto:a@b.com` are rejected
- phone: the whole text is a `+` or digit followed by 5-16 digits or `-`, such as `+86-186-6713-5137`
- ip: IP v4/v6
- ipv4: IP v4 only
- ipv6: IP v6 only
- date: a real calendar date in ISO form, optionally with a time: `2024-02-29`, `2024-02-29 13:45:00`,
  `2024-02-29T13:45:00.123`, `2024-02-29T13:45:00+08:00`, `2024-02-29T13:45:00Z`. Fields must be zero-padded and unsigned,
  without surrounding whitespace, so `2024-1-5`, ` 2024-01-05` and `2024-01-05 1:2:3` are rejected
- uuid: such as `67e55044-10b1-426f-9247-bb680e5fe0c8`, simple/braced/urn forms are accepted too
- json: valid JSON text
- idcard_cn: Chinese resident identity card number (18 chars, birth date and check digit verified)

### starts_with/ends_with/contains

The return value is `1` or `0`. An empty prefix, suffix or substring always matches (returns `1`), as in Python/JS/Rust
and like `index(s, "")` being `1`.

- `starts_with($1, "https://")`
- `ends_with($1, ".com")`
- `contains($1, "//")`

Why not use regex? Because starts_with/ends_with/contains are easy to use and understand.
Most libraries include these functions, and I don't want AWK stdlib weird.

**Tips**: You can use regex expression for `is_xxx()`、`contains()`、`starts_with()`、`ends_with()` functions.

- is_int: `/^\d+$/`
- contains: `/xxxx/`
- starts_with: `/^xxxx/`
- ends_with: `/xxxx$/`

### eq_ignore_case

`eq_ignore_case(a, b)` is `1` if `a` and `b` are equal ignoring case, as `tolower(a) == tolower(b)` but without building the lowercase strings, and `0` otherwise.
Two empty strings are equal. Non-ASCII letters are compared too, bytes that are not valid UTF-8 are compared as they are, and `IGNORECASE` is not needed.

```awk
eq_ignore_case("Hello", "hELLO")   # 1
eq_ignore_case("CAFÉ", "café")     # 1
eq_ignore_case("cafe", "café")     # 0
eq_ignore_case("", "")             # 1
```

### mask

`mask("abc@example.com")`, `mask("186612347")`

- Text of 4 chars or fewer is fully masked: `mask("1234")` to `****`.
- Otherwise `len / 4` chars (at most 3) are kept at each end, so at least half is masked:
  `mask("secret")` to `s****t`, `mask("13800138000")` to `13*******00`, `mask("abc@example.com")` to `abc*********com`.

### pad

- pad:  `pad($1, 10, "*")` to `***hello**`, `pad_start($1, 10, "*")` to `***hello`, `pad_end($1, 10, "**")`
  to `hello***`
- Only the first char of fill is used: `pad_start("ab", 5, "xy")` to `xxxab`.
- Text already `len` characters or longer is returned unchanged, e.g. `pad_start("abcdef", 2)` to `abcdef`; use `truncate()` to shorten.

### strcmp:

text compare `strcmp($1, $2)` return -1, 0, 1

### similar

Similarity of two texts with [Jaro-Winkler](https://en.wikipedia.org/wiki/Jaro%E2%80%93Winkler_distance): `similar(a, b)`, a float from `0` (nothing in common) to `1` (the same text).
A common prefix counts more, which suits names and typos; characters are compared, not bytes.

```awk
similar("martha", "marhta")   # 0.961111
similar("abc", "abc")         # 1
similar("abc", "xyz")         # 0
# fuzzy match: records whose first field looks like "apple"
similar($1, "apple") > 0.8 { print }
```

### lines

Split text to none-empty lines: `lines(text)`: array of text.

### words

text to words: `words("hello world? 你好") # ["hello", "world", "你", "好"]`

### repeat

`repeat("*",3) # ***`

### wrap

Word-wrap text into lines of at most `width` display columns: `wrap(s, width)`.

- `width <= 0` uses the default 80, and a float `width` is truncated to an integer
- width is measured in display columns: CJK and other wide chars count as 2
- existing newlines are kept, and each line is handled on its own: a line that fits is kept as is
  (including its whitespace); a longer line breaks at whitespace (runs of whitespace collapse), and a word wider than `width` is split

`wrap("hello world", 5) # hello\nworld`

`wrap("日本語日本語", 4) # 日本\n語日\n本語`

### default_if_empty

Return default value if text is empty or not exist.

`default_if_empty("   ", "demo") # demo` or `default_if_empty(var_is_null, "demo") # demo`

### append_if_missing/prepend_if_missing

Add suffix/prefix if missing/present

- `append_if_missing("nats://example.com","/") # nats://example.com/`
- `prepend_if_missing("example.com","https://") # https://example.com`
- `remove_if_end("demo.json", ".json") # demo`
- `remove_if_begin("demo.json", "file://./") # demo.json`

### quote/double_quote

Always wrap text in quotes and escape what is inside, so the result is safe to embed in a shell command or a quoted literal.

- `quote`: shell single-quote, inner `'` becomes `'\''` - `quote("it's") # 'it'\''s'`, e.g. `system("ls " quote(f))`
- `double_quote`: inner `"` and `\` are escaped with a backslash - `double_quote("say \"hi\"") # "say \"hi\""`

### parse/rparse

- parse: use wild match - `parse("Hello World","{greet} {name}")["greet"]`
- rparse: use regex group - `rparse("Hello World","(\\w+) (\\w+)")[1]`; an invalid regex gives an empty array with a
  warning and `ERRNO` set, while text that does not match gives an empty array silently; the text and the regex
  are each limited to 1024 characters, a longer one gives an empty array with a warning and `ERRNO` set

### format_bytes/to_bytes

Convert bytes to human-readable format, and vice versa. Units(case-insensitive):
`B`, `KB`, `MB`, `GB`, `TB`, `PB`, `EB`, `ZB`, `YB`, `kib`, `mib`, `gib`, `tib`, `pib`, `eib`, `zib`, `yib`.

- `format_bytes(1024)`: 1 KB
- `format_bytes(-2048)`: -2 KB (negative sizes are scaled by absolute value)
- `format_bytes(1e30)`: 827180.6 YB (argument is a float, so it is not saturated to an int)
- `to_bytes("2 KB")`: 2048 (`KB` and `KiB` are both 1024 bytes)

### mkpass

Generate password with numbers, lowercase/uppercase letters, and special chars.

- `mkpass()`: 8 chars password
- `mkpass(12)`: 12 chars password

### figlet

Help you to generate ASCII art text with figlet: `BEGIN { print figlet("Hello zawk"); }`.

**Attention**: ascii characters only, don't use i18n characters. :)

# Text Escape

- escape: `escape("format", $1)`:  support `json`, `csv`, `tsv`, `xml`, `html`, `sql`, `shell`; any other format
  gives an empty string with a warning (use `encode("url", s)` for URL encoding)
- escape_csv(s): Returns s escaped as a CSV column per RFC 4180: adds quotes if s contains `"`, `,`, a line break or
  leading/trailing spaces, and doubles quotes. Line breaks are kept as is inside the quotes.
- escape_tsv(s): Returns s escaped as a TSV column: backslash, tab, newline and carriage return characters are
  replaced with \\, \t, \n and \r, the escapes that `-i tsv` reverses. `escape("tsv", s)` is the same.

# Text Parser

If you want to see the returned data structure, you can use the var_dump function, such
as `var_dump(semver("1.2.3-alpha.1+zstd.1.5.0"))`.

### URL

`url(url_text)` to parse url and return array with following fields:

- schema
- user: percent-decoded, e.g. `p%40ss` -> `p@ss`
- password: percent-decoded
- host
- port
- path
- query
- fragment

examples: `url("https://example.com/user/1")`, `url("jdbc:mysql://localhost:3306/test")`

### Data URL(MapStrStr):

`data_url("data:text/plain;base64,SGVsbG8sIFdvcmxkIQ==")`

- data: kept as written, not percent-decoded or base64-decoded; use `decode("base64", ...)` / `decode("url", ...)`
- mime_type: `text/plain` when omitted (RFC 2397)
- encoding: `base64` or absent
- parameters: e.g. `charset=utf-8`; `charset=US-ASCII` when the media type is omitted

### Command line(MapIntStr)

`shlex("ls -l")`, https://crates.io/crates/shlex

### Path(MapStrStr)

`path("./demo.txt")`

- exists: `0` or `1`
- full_path: canonical absolute path, only available when the path exists
- parent: parent of `full_path` when the path exists, otherwise the literal parent of the given path
- file_name
- file_stem
- file_ext
- content_type

### path_join

`path_join(part, ...)`: the parts joined with a single `/`. Empty parts are skipped, and a part starting with `/` is
absolute and restarts the path, as Python's `os.path.join`.

```awk
path_join("logs", "2024", "app.log")   # "logs/2024/app.log"
path_join("/data/", $1)                # "/data/" and $1, with one "/"
path_join("a", "/etc/hosts")           # "/etc/hosts"
```

### Semantic Versioning(MapStrStr):

`semver("1.2.3-alpha")`, `semver("1.2.3-alpha.1+zstd.1.5.0")`

array fields:

- major:
- minor
- patch
- pre
- build

### Pairs

Parse pairs text to array(MapStrStr), for example:

* URL query string `id=1&name=Hello%20World1`
* Trace Context tracestate: `congo=congosSecondPosition,rojo=rojosFirstPosition`
* Cookies: `pairs(cookies_text, ";", "=")`, such
  as: `_device_id=c49fdb13b5c41be361ee80236919ba50; user_session=qDSJ7GlA3aLriNnDG-KJsqw_QIFpmTBjt0vcLy5Vq2ay6StZ;`

Usage: `pairs("a=b,c=d")`, `pairs("id=1&name=Hello%20World","&")`,  `pairs("a=b;c=d",";","=")`.

**Tips**: if `pairs("id=1&name=Hello%20World","&")`, text will be treated as URL query string, and URL decode will
be introduced to decode the value automatically.

A key without value (`flag` in `a=1&flag`) or with an empty value (`b=`) is kept with the value `""`: `q = pairs("a=1&flag", "&"); print ("flag" in q)` prints `1`.

Keys are trimmed (values are kept as-is), so `pairs("a=1, b=2")` gives the keys `a` and `b`.

### Grok

`grok(s, pattern[, defs])`: match a grok expression and return its named captures as array(MapStrStr).

* `grok("GET /index.html 200", "%{WORD:method} %{URIPATHPARAM:path} %{NUMBER:status:int}")["path"]`: `/index.html`
* `grok($0, "%{COMMONAPACHELOG}")`: `clientip`, `ident`, `auth`, `timestamp`, `verb`, `request`, `httpversion`, `response`, `bytes`
* `grok($0, "%{PHONE:phone}", "PHONE \\+?[0-9][0-9-]{6,15}")`: custom patterns, one `NAME regex` per line (Logstash patterns file format, `#` comments allowed)

Only `%{NAME:key}` captures are returned; a `:type` suffix only names the key. A capture that did not participate
in the match is left out, and text that does not match gives an empty array. The parts of one expression match in
order: call `grok` once per value when their order is unknown. An unknown pattern, an invalid regex or a bad
definition gives an empty array with a warning and `ERRNO` set. Compiled expressions are cached per thread.

To split every input line with a grok expression, use `--grok PATTERN` (with `--grok-defs FILE` for custom
patterns) instead: the named captures become the columns, referenced as `$FI["name"]`, and lines that do not match
are skipped, e.g. `zawk --grok '%{COMMONAPACHELOG}' '{ print $FI["clientip"], $FI["response"] }' access.log`.

For more patterns, please refer: https://docs.rs/grok/latest/grok/patterns/index.html

### Records

Prometheus/OpenMetrics text format, such as `http_requests_total{method="post",code="200"}`

Usage:

* `record("http_requests_total{method='post',code=200}")`
* `record("mysql{host=localhost user=root password=123456 database=test}")`
* `record("table1(id int, age int)")`: DB table design

Pairs are `key=value` or `key: value`, separated by `,`, `;` or whitespace. A bare value is kept as written up to the
next separator or `}` (`-5`, `example.com`, `10.0.0.1:8080`); a quoted value (`"..."` or `'...'`) may contain any
character and decodes `\"`, `\'`, `\\`, `\n`, `\t` and `\r`. Empty values (`a=`, `a=""`) are kept. The name is
stored under `_`, and a `(body)` after `}` under `_body`. Malformed input (a key without a value, an unterminated
quote or `{`) is reported as a warning, and the pairs parsed so far are returned.

### Message

A message(record with body) always contains name, headers and body, and text format is
like `http_requests_total{method="post",code="200"}(100)`

Usage:

* `message("http_requests_total{method='post',code=200}(100)")`
* `message("login_event{method='post',code=200}('xxx@example.com')")`

The name is stored under `_`, each header under its own key, and the body under `_body`: the first example gives
`_=http_requests_total`, `method=post`, `code=200`, `_body=100`. The body is the text between the parentheses as
written, with one pair of surrounding quotes removed (`'xxx@example.com'` gives `xxx@example.com`).

### Function invocation

Parse function invocation format into `IntMap<Str>`, and 0 indicates function name.

* `arr=func("hello(1,2,3)")`: `arr[0]=>hello`, `arr[1]=>1`
* `arr=func("welcome('Jackie Chan',3)")`: `arr[0]=>welcome`, `arr[1]=>Jackie Chan`

Items are separated by commas or whitespace. Numbers keep their sign and exponent (`-1`, `-2.5`, `1e-3`), quoted strings (`"..."` or `'...'`) may contain escapes such as `\"`, `\'`, `\\`, `\n`, and a nested `[...]`, `(...)` or `{...}` is one item holding its text. Malformed input (unterminated string or bracket) gives a warning, sets `ERRNO`, and keeps the items before the error.

# ID generator

### uuid

uuid : `uuid()`, `uuid("v7")`

ID specs:

* length:  128 bits
* version: v4, v7, and default is v4.

### ulid

ulid: Universally Unique Lexicographically Sortable Identifier, please refer https://github.com/ulid/spec for detail.

`ulid() #01ARZ3NDEKTSV4RRFFQ69G5FAV`

ID specs:

* length: 128 bits

### tsid

[tsid](https://github.com/jakudlaty/tsid/): TSID generator `tsid()`

### snowflake

[Snowflake ID](https://en.wikipedia.org/wiki/Snowflake_ID) is a form of unique identifier used in distributed computing.

`snowflake(machine_id)`, and `machine_id` is in range `0..=1023`; other values are reduced modulo 1024 with a warning.

ID specs:

* length: 64 bits
* machine_id: 10 bits, `0..=1023`, and `1` by default

### uuid_extract_timestamp

`uuid_extract_timestamp(id[, epoch_ms])`: the Unix time (in seconds) at which a time-based ID was made, to be formatted
with `strftime`. The kind of ID is told by its form:

* UUID v1, v6 or v7 (with or without hyphens): the timestamp in the UUID
* ULID: 26 Crockford base32 characters, the first 48 bits are Unix milliseconds
* TSID: 13 Crockford base32 characters, the first 42 bits are milliseconds since `2020-01-01T00:00:00Z`
* Snowflake ID: a decimal number of 15 to 19 digits, the bits above the lowest 22 are milliseconds since `epoch_ms`,
  the Unix time in milliseconds: `0` by default, as `snowflake()`; `1288834974657` for X/Twitter, `1420070400000` for
  Discord

Other text (a UUID v4, or a plain number such as `42`, say) gives a warning and `-1`.

```awk
strftime("%F %T", uuid_extract_timestamp(uuid("v7")))      # now
uuid_extract_timestamp("01ARZ3NDEKTSV4RRFFQ69G5FAV")       # 1469922850
uuid_extract_timestamp("1541815603606036480", 1288834974657)  # 1656432460: an X/Twitter post ID
```

# Array functions

### length

`length(arr)`

### delete

- delete item: `delete arr[1]`
- delete array: `delete arr`

### seq

`seq` command compatible, returns an array indexed from 1:

- `seq(end)`: `1, 2, ..., end`
- `seq(start, end)`: `start, start + 1, ..., end`
- `seq(start, step, end)`: `start, start + step, ...` up to `end`; a negative step counts down, e.g. `seq(3, -1, 1)` is `3, 2, 1`

The result is empty when `end` lies on the other side of `start` (e.g. `seq(0)`, or `seq(1, -1, 2)`); a zero step is an error.

Note: `seq(n)` starts from 1 like the `seq` command (it started from 0 before).

### uniq

Unique values of arr, indexed from 1:

`uniq(arr[, how])`: IntMap<Str> -> IntMap<Str>

- `how` is `""` or `"asc"` (default): sorted as `asort()` sorts them, numeric-looking values first in numeric order, then the other strings in string order
- `"desc"`: the reverse of the default order
- `"keep"`: the order in which values first appear (by ascending index)

Example: `split("b 10 a b 9", arr); u = uniq(arr)` gives `9 10 a b`; `uniq(arr, "keep")` gives `b 10 a 9`.

### asort

`n = asort(src[, dest[, how]])`: sort the values of `src` into `dest` (default: in place, replacing `src`), indexed from 1,
and return their number. `how` is one of gawk's predefined orders (`"@val_num_asc"`, `"@val_str_desc"`, ...);
user-defined comparison functions are not supported.

### asorti

`n = asorti(src[, dest[, how]])`: sort the indices of `src` into `dest` (default: in place, replacing `src`), indexed from 1,
and return their number. `how` is one of gawk's predefined orders (`"@ind_str_asc"` by default, `"@ind_num_desc"`,
`"@val_num_asc"`, ...); user-defined comparison functions are not supported.

```awk
{ count[$1]++ }
END { n = asorti(count, keys); for (i = 1; i <= n; i++) print keys[i], count[keys[i]] }
```

### _max/_min/_sum/_mean

Max, min, sum and mean of the values of any array (string values are converted to numbers, keys may be strings); 0 for an empty array.
`_max`/`_min`/`_sum` return an integer for an integer array (e.g. `a[NR] = $1 + 0` with integral values), otherwise a float; `_mean` always returns a float.

```awk
{ bytes[$1] += $2; latency[NR] = $3 }
END { print _sum(bytes), _max(latency), _min(latency), _mean(latency) }
```

### _median/_quantile/_var/_stddev/_mode

Exact statistics over the values of any array (string values are converted to numbers, keys may be strings); 0 for an empty array.

* `_median(arr)`: median
* `_quantile(arr, q)`: q-quantile, `0 <= q <= 1`, interpolated linearly between ranks (as R's type 7 and numpy)
* `_var(arr)`, `_stddev(arr)`: sample variance and standard deviation (divided by `n - 1`)
* `_mode(arr)`: most frequent value, the smallest one on a tie

```awk
{ latency[NR] = $3 }
END { print _median(latency), _quantile(latency, 0.99), _stddev(latency) }
```

### _count_distinct/_top

* `_count_distinct(arr)`: number of distinct values of an array; empty values (and the `--null` text) are skipped, as by `count_distinct(x)` of `df_group`
* `_top(arr, k)`: the `k` keys with the largest numeric values, from the largest down, as an array indexed from 1; keys with equal values are ordered by key

```awk
{ count[$1]++ }
END { t = _top(count, 10); for (i = 1; i <= length(t); i++) print t[i], count[t[i]] }
```

### _argmax/_argmin

`_argmax(arr)`: the key of the largest (numeric) value of an array, and `_argmin(arr)` the key of the smallest one, as
DuckDB's `arg_max`/`arg_min`. On a tie, the first key by string order is returned; `""` for an empty array.

```awk
# the slowest endpoint and the busiest host
{ latency[$2] = $3; hits[$1]++ }
END { print _argmax(latency), _argmax(hits), _argmin(latency) }
```

### _join

`_join(arr, ",")` IntMap -> Str

### parse_array

`parse_array("['first','second','third']")`: IntMap<Str>

`parse_array("[-1, \"x\\\"y\", [2,3]]")`: `-1`, `x"y`, `[2,3]`. The items follow the rules of `func()`.

### tuple

`tuple("(1,2,'first','second')")`: IntMap<Str>, the items follow the rules of `func()`

### variant

`variant("week(5)")`: StrMap<Str>

### flags

`flags("{vip,top20}")`: StrMap<Int>

### bloom filter

* `bf_insert(item)` or `bf_insert(item, group)`
* `bf_contains(item)` or `bf_contains(item, group)`
* `bf_icontains(item)` or `bf_icontains(item, group)`: Insert if not found. It's useful for duplication check.

Find unique phone numbers: `!bf_icontains(phone) { }`

# DataFrame

In-memory tables behind string handles (`d = df_read("orders.csv")` is `"df#1"`, `typeof(d)` is
`"dataframe"`): grouping, joins, multi-key sorts and pivots in END, without new syntax. Every
transform returns a new handle; rows and columns are 1-based; errors are warnings (`try ... else`
catches them). See [website/docs/stdlib/dataframe.md](../website/docs/stdlib/dataframe.md).

### Build: df_read/df_new/df_append/df_append_record/df_from_array

* `df_read(path[, format[, options]])`: csv, tsv, json, jsonl, parquet, avro, xlsx (`book.xlsx#Sheet2`), markdown, `sqlite://db#table`, `mysql://`, `postgres://`, http(s), s3, compressed files; options `infer_types=1;header=0;limit=N;columns=a,b`. CSV/TSV values stay strnum text unless `infer_types=1`. CSV/TSV (also when sniffed from the content) are split as `-i csv -H` / `-i tsv -H` split them (lenient quotes: `"say "hi" now",x` reads `say "hi" now` and `x`; non-UTF-8 bytes kept).
* `df_new("name,age:int,city")`: an empty table (`:TYPE` as for `-o parquet`)
* `df_append(d, v1, v2, ...)`: append a row, returns the row count; a number keeps all of its digits (`1234567.89`, not `CONVFMT`'s `1.23457e+06`), also as the value of an `@name` parameter of `df_filter`/`df_mutate`; in a column without a type it is that text (declare `x:double` to have it printed with `OFMT`)
* `df_append_record(d)`: append `$1..$NF` (columns from the `-H` header)
* `df_from_array(arr[, "key,value"])`: the keys and values of an array, sorted by key (the two names must differ: `"k,k"` is an error); an array of numbers (`count[$1]++`) stays one, its values are read with all of their digits

```awk
BEGIN { d = df_new("city,amount:float") }
$FI["status"] == "paid" { df_append(d, $FI["city"], $FI["amount"]) }
END { df_print(df_sort(df_group(d, "city", "sum(amount) as total, count() as n"), "total desc")) }
```

### Transform: df_select/df_drop/df_filter/df_mutate/df_sort/df_head/df_tail/df_slice/df_distinct/df_concat

* `df_select(d, "a, b as x")`, `df_drop(d, "a, b")`
* `df_filter(d, "age > @min && city ~ /^B/", "min", 30)`: an awk expression over the columns (strnum comparisons, `~`, `in (...)`, `@name` parameters as name/value pairs)
* `df_mutate(d, "total = price * qty, name = upper(name)")`
* `df_sort(d, "total desc, name")`: stable; `num`/`str` or `@val_num_desc` force the comparison; nulls first
* `df_head(d[, n])`, `df_tail(d[, n])`, `df_slice(d, from[, n])`, `df_distinct(d[, cols])`, `df_concat(a, b, ...)`

### Aggregate and reshape: df_group/df_join/df_pivot/df_melt

* `df_group(d, "keys", "sum(amount) as total, median(latency), count() as n")`: sum mean min max median quantile(x, q) var stddev mode count count_distinct first last concat(x, sep); missing values skipped, statistics identical to `_median` & co.; a group whose values are all missing gets null (count/count_distinct: 0); `mode` of text is the most frequent text.
* `df_join(a, b, "user_id=id"[, "inner|left|right|full|semi|anti"])`
* `df_pivot(d, "day", "level", "sum(n)")`, `df_melt(d, "id"[, var[, value]])`

### Access: df_nrow/df_ncol/df_get/df_schema/df_columns/df_col/df_row/df_to_map

```awk
for (i = 1; i <= df_nrow(d); i++) { df_row(d, i, row); print row["name"], df_get(d, i, "age") }
df_col(d, "latency", lat); print _median(lat)
n = df_columns(d, names); print df_ncol(d), df_schema(d)
df_to_map(users, "id", "name", user_name)
```

### Output: df_print/df_write/df_describe/df_to_csv/df_to_json/df_free

* `df_print(d[, format])`: to stdout through the same output as `print`: as the `-o` format, else OFS-separated text with a header; `format` is csv, tsv, json, jsonl, markdown or table
* `df_write(d, path[, format])`: csv, tsv, json, jsonl, markdown, table, parquet, avro, xlsx (by extension; `.gz` compresses; `s3://` works), written as `-o` writes them; `"-"`/`"/dev/stdout"`/`"/dev/stderr"` go through the output of `print` (in program order; to stdout without a format, `-o csv/tsv` writes that format with one header line, as `df_print` does, and no `-o` writes CSV); pending `print` output is flushed first, and a file still open with `print >` is refused (`close` it first)
* `df_describe(d)`: per-column summary table; `df_to_csv(d)`, `df_to_json(d)`: the table as text
* `df_free(d)`: release a table (tables are released at exit)

# Math

Floating-point operations: `sin(x)`, `cos(x)`, `tan(x)`, `asin(x)`, `acos(x)`, `atan(x)`, `atan2(y, x)`, `log(x)`,
`log2(x)`, `log10(x)`, `sqrt(x)`, `exp(x)` are delegated to the Rust standard library. Angles are in radians, and
`asin`/`acos` give NaN outside `[-1, 1]`.

### pi()

The constant π: `pi() # 3.14159...`, instead of `atan2(0, -1)`.

### sign(x)

`-1`, `0` or `1` by the sign of `x`: `sign(-3.5) # -1`, `sign(0) # 0`.

### intdiv0(x, y)

Integer division truncated toward zero: `intdiv0(7, 3)` is `2`, `intdiv0(-7, 3)` is `-2`.
Returns `0` instead of failing when `y` is `0`.

### rand()

Returns a uniform random floating-point number between 0 and 1.

### srand(x)

Seeds the random number generator used by rand, returns the old seed.

### Bitwise operations

All of these operations coerce their operands to integers before being evaluated.

- `and(x, y)`, `or(x, y)`, `xor(x, y)`: bitwise and/or/xor
- `compl(x)`: bitwise complement, as gawk: `compl(0)` is `2^53 - 1`
- `lshift(x, n)`: shift left, `rshift(x, n)`: shift right, `rshiftl(x, n)`: logical shift right of the 64-bit pattern, `x` may be negative
- Negative values are a fatal error, as in gawk, except for the `x` of `rshiftl`. Numbers and results keep their low 63 bits

### abs

`abs(-1) # 1`,

### floor

`floor(4.5) # 4`

### ceil

`ceil(4.5) # 5`

### round

Round to `n` decimal places (`0` by default), with ties away from zero. A negative `n` rounds to the left of the decimal
point, and a string `x` is converted to a number.

`round(4.4) # 4`, `round(3.14159, 2) # 3.14`, `round(1234.5, -2) # 1200`, `round("3.14159", 2) # 3.14`

Rounding works on the binary value of `x` scaled by `10^n`, so, as with `sprintf`, a value like `1.005` may not round the
way its decimal form suggests: `round(1.005, 2) # 1`.

### eval

`eval("1+2")` or `eval("a + 2", context)`, and return type is Float.

Please refer https://github.com/isibboi/evalexpr for more.

**Attention**: Now only Int/Float/Boolean are supported, and boolean will be converted to 0/1.

### fend

`fend("1+2") # 3`

Please refer https://printfn.github.io/fend/documentation/ for more.

### Decimal: dec_add, dec_sub, dec_mul, dec_div, dec_round, dec_format, dec_cmp

awk numbers are 64-bit floats, so `0.1 + 0.2` is `0.30000000000000004` and money columns drift. The `dec_*` functions
take decimal text and return decimal text, computing exactly in between (28 significant digits):

```awk
dec_add("0.1", "0.2")              # 0.3
dec_sub("1.00", "0.99")            # 0.01
dec_mul("19.99", 3)                # 59.97, the scale is the sum of the scales: dec_mul("1.10", "1.10") is 1.2100
dec_div(10, 3, 2)                  # 3.33; without a scale: 28 significant digits, trailing zeros removed
dec_round("2.675", 2)              # 2.68 (round(2.675, 2) is 2.67 on floats)
dec_round("2.665", 2, "half_even") # 2.66
dec_round("1250", -2)              # 1300
dec_format("1234567.5", 2)         # 1,234,567.50
dec_cmp("1.10", "1.1")             # 0; -1 or 1 when the first is smaller or greater
```

* Inputs: blanks, a sign, digits with an optional fraction and exponent (`1.5e3`), and integer digits optionally grouped
  by thousands with `,` or `_` (`1,234.50`). An empty string is 0: `t[$1] = dec_add(t[$1], $2)` needs no
  initialization.
* Rounding modes: `half_up` (default, as Excel `ROUND`), `half_even` (banker's rounding), `half_down`, `up`, `down`,
  `ceil`, `floor`. A scale is an integer from -28 to 28.
* Invalid text, a division by zero, a bad scale or mode, and an overflow return `""` (`0` for `dec_cmp`) with a
  warning, and set `ERRNO`.
* Pass amounts as fields or strings (their original text), not as float expressions. A float argument is converted to
  its shortest round-trip text, not with `CONVFMT`, so `x = 1234567.89; dec_add(x, 0)` is `1234567.89`; but the
  arithmetic before the call is still binary floating point: `dec_add(t, $3 * 1.06)` adds the float product, and
  `dec_add(0.1 + 0.2, 0)` is `0.30000000000000004`. Compute with the `dec_*` functions instead
  (`dec_add(t, dec_mul($3, "1.06"))`); `zawk lint` warns about arithmetic in a `dec_*` argument (W123).
* The results are text, so compare them with `dec_cmp`, not with `<`, `>` or `==`: `dec_mul("40", "1.0") > 5` is false
  (`"40.0" < "5"` as strings), and `if (dec_sub(a, b))` is true for `0.00`. Write `dec_cmp(t, 5) > 0`; `zawk lint` warns
  about the comparison (W132).

### min/max

`min(1,2,3,4)`, `max("A","B", "c", "d", "e")`,

* Takes one or more arguments and returns the smallest/largest one, unchanged (`max(" 5", 10)` is `10`,
  `max("0x20", 10)` is `0x20`). On ties the earliest argument wins; no arguments give `""`.
* The result compares as the arguments do: for fields and other input that look like numbers it is a number
  (`max($1, $2) > 9` is true for the line `10 9`, and `if (max($1, $2))` is false for `0 0`), while the result of string
  constants is a string.
* When every argument is a number (a numeric constant or the result of arithmetic, not a field or other text), the
  result is that number with all of its digits: `min(1234567.81, 1234567.89) * 100` is `123456781`, `print` writes it
  with `OFMT`, and `if (max(0, 0))` is false. An unassigned variable among numbers is `0`, so start a running maximum
  of computed values with the first one (`m = NR == 1 ? x : max(m, x)`); `max(m, $3)` with a field compares text. A
  NaN gives way to any other number.
* If every argument looks like a number, they compare as numbers; otherwise all of them compare as strings, and a
  number argument is converted with `CONVFMT` first (write `$1 + 0` to compare a field with computed numbers as numbers).
  "Looks like a number" follows the same strnum rules as comparisons: surrounding blanks are allowed, hex such as
  `0x20` is 32, and signed `+inf`/`-inf`/`+nan`/`-nan` are numbers, but a bare `inf`, `nan` or `infinity` is a string
  (so `min("inf", 10, 9)` compares as strings and is `10`).

### bucket

`bucket(x, e1, e2, ...)`: put a number into buckets. The edges `e1 < e2 < ...` (at least 2) define the half-open
intervals `[e1, e2)`, `[e2, e3)`, ..., and the result is the 1-based index of the interval holding `x`, i.e. `i` for
`x >= e(i) && x < e(i+1)`; `0` when `x` is below the first edge, at or above the last one, or not a number.

```awk
BEGIN { print bucket(5, 0, 10, 20, 30), bucket(15, 0, 10, 20, 30), bucket(50, 0, 10, 20, 30) }  # 1 2 0
{ count[bucket($3, 0, 18, 40, 65, 200)]++ }
```

### mkbool

the return value is `0` or `1` for `mkbool(s)`.

**hint**: the words `false`, `f`, `no`, `n`, `off`, `𐄂` (any case), an empty or blank string, and a string that
looks like a number equal to zero (`0`, `0.0`, `-0`, `0x0`) return 0; the words `true`, `t`, `yes`, `y`, `on`, `✓`
and any other string return 1. The same rules apply to `:boolean` columns of `-o jsonl`, `-o parquet`, `-o avro` and
`-o xlsx`.

examples: `mkbool("true")`, `mkbool("false")`, `mkbool("1")`, `mkbool("0")`, `mkbool("0.0")` `mkbool("  0  ")`,
`mkbool("Y")`, `mkbool("Yes")`, `mkbool("")`,
`mkbool("✓")`

### int/float

`int("11") # 11`,
`float("11.2") # 11.2`

`float()` reads decimal numbers and hexadecimal numbers with a `0x` prefix (and an optional sign), the same way
as every other string-to-number conversion: `float("0x11")` and `"0x11" + 0` are both `17`, `float("-0x11")` is `-17`.
A leading `0` alone is decimal: `float("017")` is `17`. Octal (`0o`) and binary (`0b`) prefixes are not read:
`float("0b101")` is `0`; use `strtonum("0b101")` (`5`) for strings, or a `0b101` literal in the program.

# Date/Time

Times are Unix timestamps (seconds), and dates are formatted and parsed in the local time zone (set `TZ` for another
zone) unless a function is asked for UTC.

### systime

`systime()`: current Unix time

### systime_ms

`systime_ms()`: current Unix time in milliseconds, for timing and log timestamps.

```awk
BEGIN { start = systime_ms() }
END { printf "took %d ms\n", systime_ms() - start }
```

### strftime

https://docs.rs/chrono/latest/chrono/format/strftime/index.html

`strftime([format [, timestamp [, utc]]])`, as in gawk:

* `strftime("%Y-%m-%d %H:%M:%S")`: the current time.
* `strftime("%Y-%m-%d", 0)`: a unix timestamp; negative timestamps are dates before 1970.
* `strftime("%H:%M", 0, 1)`: in UTC when the third argument is nonzero or a nonempty string, local time otherwise.
* `strftime("%Y-%m-%d %H:%M %Z", 0, "Asia/Shanghai")`: in the time zone named by the third argument, an IANA time zone
  name such as `Asia/Shanghai`, `America/New_York` or `UTC` (daylight saving time included):
  `1970-01-01 08:00 CST`. A signed UTC offset (`"+08:00"`, `"-0500"`, `"+08"`) is that fixed offset. A string that is
  not a time zone name (`"Asia/Shangai"`, `"08:00"`) means UTC, with a warning and `ERRNO` set.
* `strftime()`: the current time in the format of `PROCINFO["strftime"]` (`%a %b %e %H:%M:%S %Z %Y` by default).
* `strftime("%+")`: ISO 8601 / RFC 3339 date & time format.

`%Z` prints the UTC offset of the time zone (`+08:00`) rather than its abbreviation.

### mktime

please refer https://docs.rs/dateparser/latest/dateparser/#accepted-date-formats

- `mktime("2012 12 21 0 0 0")`:
- `mktime("2019-11-29 08:08-08")`:
- `mktime("1970 01 02 00 00 00", 1)`: `86400`, the 2nd argument is gawk's utc-flag: nonzero to parse text without an explicit offset as UTC, local time otherwise.
- `mktime("2024-01-01 10:00:00", 0, 8)`: `1704074400`, the 3rd argument is the UTC offset in hours (e.g. `8`, `-5`) for text without an explicit offset, and wins over the utc-flag.

`mktime()` returns `-1` if the text cannot be parsed, as gawk does.
The gawk format `"YYYY MM DD HH MM SS [DST]"` is tried first, and out-of-range values are normalized (e.g. month `13`).

### strptime

`strptime(s, format[, tz])`: parse `s` with a [chrono strftime format](https://docs.rs/chrono/latest/chrono/format/strftime/index.html)
to a Unix time, `-1` if the text does not match the format. Unlike `mktime` nothing is guessed, so `01/02/2024` is
January 2 or February 1 as the format says. A format without a time of day means midnight.

Text with a UTC offset (`%z`) or a Unix time (`%s`) is an instant. Other text is a local time in `tz`: the local time
zone when `tz` is missing, `""` or `0`; the time zone it names in the IANA database (`Asia/Shanghai`, `UTC`, daylight
saving time included); the fixed offset of a signed UTC offset (`+08:00`, `-0500`); UTC for any other true value (`1`),
as in `strftime`.

- `strptime("01/02/2024", "%m/%d/%Y", "UTC")`: `1704153600`, January 2
- `strptime("01/02/2024", "%d/%m/%Y", "UTC")`: `1706745600`, February 1
- `strptime("2024-01-02 08:00", "%Y-%m-%d %H:%M", "Asia/Shanghai")`: `1704153600`
- `strptime("02/Jan/2024:08:00:00 +0800", "%d/%b/%Y:%H:%M:%S %z")`: `1704153600`, an access log time

### date_add and date_diff

Date arithmetic on Unix timestamps, in local time (set `TZ` for another zone):

- `date_add(mktime("2024-01-31 10:00:00"), 1, "month")`: `2024-02-29 10:00:00`, `n` units later (earlier if `n` is negative). A month end is clamped to the end of a shorter month.
  The time may also be date text, parsed as `mktime` does: `date_add("2024-01-31 10:00:00", 1, "month")` is the same; a numeric string such as a field `"1706713200"` is a Unix timestamp. Text that cannot be parsed gives a warning and `-1`.
- `date_diff("day", mktime("2024-01-01"), mktime("2024-03-01"))`: `60`, the number of complete units from start to end (negative if end is earlier), as MySQL's `TIMESTAMPDIFF`: `date_diff("month", mktime("2024-01-31 10:00"), mktime("2024-02-29"))` is `0`.
  The times may also be date text, as for `date_add`: `date_diff("day", "2024-01-01", "2024-03-01")` is `60`; text that cannot be parsed gives a warning and `0`.

Units: `second`/`s`/`sec`, `minute`/`m`/`min`, `hour`/`h`, `day`/`d`, `week`/`w`/`wk`, `month`/`mo`/`mon`, `quarter`/`q`, `year`/`y`/`yr` (plural forms too, case is ignored).
Seconds, minutes and hours are fixed lengths of time; days and weeks follow the wall clock (a day across a DST change is 23 or 25 hours).
An unknown unit gives a warning, `-1` for `date_add` and `0` for `date_diff`.

### date_trunc

`date_trunc(unit, time)` truncates a Unix timestamp to the start of its unit in local time and returns a Unix timestamp,
to be formatted with `strftime`, e.g. to group records by month: `count[strftime("%Y-%m", date_trunc("month", mktime($1)))]++`.

- `date_trunc("hour", mktime("2024-02-15 10:37:42"))`: `2024-02-15 10:00:00`
- `date_trunc("week", mktime("2024-02-15 10:37:42"))`: `2024-02-12 00:00:00`, the Monday of the week (ISO 8601)
- `date_trunc("quarter", mktime("2024-08-20"))`: `2024-07-01 00:00:00`

The time may also be date text, as for `date_add`: `date_trunc("month", "2024-02-15 10:30:00")`.
Units as `date_add`. An unknown unit or text that cannot be parsed gives a warning and `-1`.

### to_iso8601

`to_iso8601(time)` formats a Unix timestamp as an ISO 8601 UTC date time (`YYYY-MM-DDTHH:mm:ss.sssZ`),
the format of JavaScript's `Date.prototype.toISOString` and `JSON.stringify`, e.g. `to_iso8601(0)` is `1970-01-01T00:00:00.000Z`.
The time is in whole seconds, as for `strftime`: a numeric argument is truncated to an integer (`to_iso8601(1.9)` is `1970-01-01T00:00:01.000Z`),
and date text is parsed to whole seconds as `mktime` does, so the milliseconds are always `.000`.

- `to_iso8601(mktime("2024-02-15 10:37:42 +08:00"))`: `2024-02-15T02:37:42.000Z`

- `to_iso8601("2024-02-15 10:37:42 +08:00")`: the same, date text is parsed as `mktime` does (a numeric string is a Unix timestamp)

A timestamp out of range or text that cannot be parsed gives a warning and an empty string.

### Duration

Convert duration to seconds: `duration("2min + 12sec") # 132`. Time
units: `sec, secs`, `min, minute, minutes`, `hour, h`, `day, d`, `week, wk`, `month, mo`, `year, yr`.

* Nushell Durations: https://www.nushell.sh/book/types_of_data.html#durations
* Fend: https://github.com/printfn/fend/blob/main/core/src/units/builtin.rs

# Color

Convert between hex and rgb.

- `hex2rgb("#FF0000") # [255,0,0]`: result is array `[r,g,b]`. `#rgb`/`#rgba` shorthand is expanded (`#fff` → `[255,255,255]`), alpha of `#rgba`/`#rrggbbaa` is ignored, other lengths give a warning and an empty array
- `rgb2hex(255,0,0) # #FF0000`

Color and style text for the terminal: `color("red", "this is red")` or `color("red+bold", "this is red")`.

* colors: `red`, `green`, `blue`, `yellow`, `magenta`, `cyan`, `white`, `black`.
* styles: `bold`, `underline`, `italic`, `dimmed`, `reversed`, `blink`, `hidden`, `strikethrough`.
* Color and styles are separated by `+` or spaces, in any order and case-insensitive: `red bold` is the same as `bold+red`.
* An unknown color or style is ignored, so `color("pink", s)` returns `s` unchanged.
* Escape codes are emitted only when zawk's stdout is a terminal; `NO_COLOR` disables them and `CLICOLOR_FORCE=1` forces them (e.g. `CLICOLOR_FORCE=1 zawk ... | less -R`).
* The check is made once for the whole process, not per output: `color()` returns a string and cannot know where it goes. When stdout is a terminal, `print color("red", s) > "out.txt"`, `print ... | "cmd"` or a `sprintf()` result still holds escape codes, so only color text meant for the terminal.

# Fake

Generate fake data for testing: `fake("name")` or `fake("name","cn")`.

* locale: `EN`(default) and `CN` are supported now.
* data: `name`, `phone`, `cell`, `email`, `wechat`, `ip`, `creditcard`, `zipcode`, `plate`, `postcode`, `id`(身份证).

# Decision(jev)

Typed decision with [TypeSafe System One API](https://docs.typesafe.ai/api), and `TYPESAFE_API_KEY` environment variable is required.
The first argument is a text or an array, and an array is sent as a JSON object.

* filter: `jev(text_or_array, "the name is European")`: 1 or 0, 1 when the probability of yes is above `jev_threshold`
  (awk variable, then `JEV_THRESHOLD` environment variable, default `0.5`).
* rank: `jev_prob(text_or_array, "the customer is angry")`: probability of yes, from 0 to 1.
* classify: `jev_choice(text_or_array, "which team should handle this?", options)`: the picked option.
* score: `jev_score(text_or_array, "how luxurious is this product?", levels)`: probability-weighted position on the levels, from 0 to `length(levels) - 1`.

Options/levels are an array, such as `split("budget,mid-range,premium,luxury", levels, ",")`, or a comma separated text.
For an array entry whose key and value differ (not an index), the value is the description of the key, e.g. `opts["security"] = "account access, passwords"`.
Levels of `jev_score` are ordered by index, so use an indexed array or a text for them.
Failed requests are reported to stderr, and the functions return `0`, `-1` or empty text.

```shell
zawk 'jev($0, "the name is European")' names.txt
```

You can use state object(array) instead of text:  

```shell
zawk 'BEGIN{ state["city"] = "Peking";  print jev(state, "the capital of China or not?") }'
```

# JSON

Booleans are the same in every JSON function: `from_json`, `json_flatten`, `json_get`, `json_value` and `json_query` all give the text `true`/`false`. In a condition any non-empty string is true (except strings that look like zero, such as `"0"` and `"0.0"`), so test `v == "true"` or `mkbool(v)` (`mkbool("false")` is `0`), not `if (v)`.

### from_json

`from_json(json_text)`: parse a JSON object (keys) or array (keys `1..n`) into an array.
Strings are decoded, `true`/`false` stay as the text `true`/`false`, `null` becomes `""`, nested arrays/objects stay as JSON text (keys in their original order).
Numbers keep their text as written, like `json_value` and `json_flatten`: big integers and long decimals are not rounded, and `1.0` stays `1.0`.

### json_flatten

`json_flatten(json_text)`: flatten a nested JSON object (or array) into an array whose keys are the paths to the leaf values:
object keys are joined with `.` and array items are indexed from 1, e.g. `data.account.name`, `metadata[1].key`, `matrix[1][2]`.

```shell
echo '{"data":{"account":{"name":"Jackie"}},"status":"active","metadata":[{"key":"x","value":"y"}]}' \
  | zawk '{ r = json_flatten($0); print r["data.account.name"], r["metadata[1].key"] }'
```

- Leaf values follow `from_json`: strings are decoded, `true`/`false` stay as text, `null` becomes `""` (the key is kept).
- Empty objects/arrays are kept as `{}`/`[]` text, e.g. `{"tags":[]}` → `r["tags"] == "[]"`.
- A top-level array gives keys like `[1].name`.
- Keys are not escaped: `{"a.b":1}` and `{"a":{"b":1}}` both give `a.b` (the later one wins).
- Empty text, a scalar (`"abc"`, `42`) or invalid JSON (with a warning and `ERRNO`) gives an empty array.

### to_json

`to_json(array)`: arrays whose keys are exactly the integers `1..n` become JSON arrays (ordered by key), other arrays
become JSON objects with keys sorted (integer keys in numeric order), so the output is stable across runs and
`from_json` reads the same keys back, e.g. `b[1]=1; b[3]=3` → `{"1":1,"3":3}`. Empty values are kept. Values follow the array's inferred type:
a string-valued array (e.g. `a["n"]=1; a["s"]="x"`) infers each value matching finite JSON number syntax as a number (`{"n":1,"s":"x"}`). Values such as `"007"`, `"+1"`, `"0x10"`, `"1e999"`, booleans, and empty strings remain JSON strings.

### json_value

`json_value(json_text, json_path)`: return only one text value - `json_value(json_text, '$.store.book[0].title')`.
Strings are decoded (escapes resolved, no quotes), `null` becomes `""`, numbers/booleans/arrays/objects are returned as JSON text.

**Tips**: [RFC 9535 JSONPath: Query Expressions for JSON](https://www.rfc-editor.org/rfc/rfc9535.html)

### json_query

`json_query(json_text, json_path)`: return array with text value, decoded with the same rules as `json_value`

### json_has

`json_has(json_text, key)`: 1 if the JSON object has the top-level key, else 0 - `json_has(json_text, "id")`.

### json_get

`json_get(json_text, key)`: value of the top-level key, `""` if not found, decoded with the same rules as `json_value` - `json_get(json_text, "name")`.

### json_set

`json_set(json_text, key, value)`: new JSON text with the key set - `json_set(json_text, "age", 18)`.
A value that is valid JSON text (`18`, `true`, `null`, `"text"`, `[1,2]`, `{"a":1}`) is kept as JSON, any other text is stored as a JSON string.
Empty `json_text` starts a new object; text that is not a JSON object is returned unchanged.

### json_del

`json_del(json_text, key)`: new JSON text without the key - `json_del(json_text, "password")`.

# CSV

### from_csv

`from_csv(csv_row)`: array of text value for one rows

### to_csv

`to_csv(array)`: csv row

For an array indexed from 1, missing indexes are kept as empty cells: `c[1]="a"; c[3]="c"; to_csv(c)` gives `a,,c`.

Numbers are written as in string concatenation (`CONVFMT`), whatever the type of the array: `a[1]=0.1+0.2; to_csv(a)` gives `0.3`, as `print a[1]` does. The same holds for `_join`.

# XML

### xml_value

`xml_value(xml_text, xpath)`: node's inner_text

**Attention**: Please refer [XPath cheatsheet](https://quickref.me/xpath.html) for xpath syntax.

### xml_query

`xml_query(xml_text, xpath)`: array of element's string value

# HTML

### html_value

`html_value(html_text, selector)`: node's inner_text

**Attention**: please follow standard CSS selector syntax.

### html_query

`html_query(html_text, selector)`: array of node's inner_text

# Encoding/Decoding

`encode("format",$1) `, and `decode("format",$1)` for the reverse.

Formats:

- `hex`,
- `base32`, `base32hex`(RFC4648, encoded without padding; decoding accepts optional `=` padding and lowercase),
- `base58`
- `base62`
- `base64`,
- `base64url`: url safe without pad
- `zlib2base64url`: zlib then base64url, good for online diagram service, such
  as [PlantUML](https://plantuml.com/), [Kroki](https://kroki.io/)
- `url`,
- `hex-base64`,
- `hex-base64url`,
- `base64-hex`,
- `base64url-hex`

# Crypto

### Digest

`digest("algorithm",$1)`, `hash("algorithm",$1)` is an alias.

Algorithms:

- `md5`
- `sha256`,
- `sha384`,
- `sha512`,
- `bcrypt`: salted, so the output differs on each call; only the first 72 bytes of input are used (longer input is truncated)
- `murmur3`,
- `xxh32` or `xxh64`
- `blake3`
- `crc32`: CRC-32/ISO-HDLC checksum, same as zlib/gzip, Python `zlib.crc32`, Java `CRC32`, MySQL `CRC32()`
- `adler32`: checksum

Algorithm names are case-insensitive (`SHA256`, `sha-256`). Unsupported algorithms print a warning and return an empty string.

### row_hash

`row_hash(c1, c2, ...)`: a stable 64-bit hash (xxh64, seed 0) of one or more columns, for deduplication and CDC
comparison, instead of `hash("xxh64", $1 SUBSEP $2 ...)`. The result is a number (a signed 64-bit integer, so it
may be negative), the same on every run and machine.

- Columns are strings or numbers, hashed as their text: `row_hash(1)`, `row_hash("1")` and `row_hash($1)` with
  `$1` being `1` are equal. Empty values are allowed. Arrays are not.
- Column boundaries count: each column is hashed with its length, so `row_hash("ab", "c")` differs from
  `row_hash("a", "bc")`, and `row_hash("", "x")` from `row_hash("x", "")`, even if columns contain `SUBSEP`.
- Order counts: `row_hash($1, $2)` differs from `row_hash($2, $1)`.

```awk
!seen[row_hash($1, $2, $3)]++                     # drop duplicate rows by 3 columns
{ print $1, row_hash($2, $3, $4) }                # id and a fingerprint, to compare snapshots
```

### crypto

- hmac: `hmac("HmacSHA256","your-secret-key", $1)`, `hmac("HmacSHA384", ...)` or `hmac("HmacSHA512", ...)`. Algorithm names are case-insensitive and the `Hmac` prefix is optional (`sha256`). Unsupported algorithms print a warning and return an empty string.
- encrypt:  `encrypt("aes-128-cbc", "Secret Text", "your_pass_key")`,
  `encrypt("aes-256-gcm", "Secret Text", "your_pass_key")`
- decrypt:  `decrypt("aes-128-cbc", encrypted_text, "your_pass_key")`

Explain for `encrypt` and `decrypt`:

* mode — Encryption mode, only `aes-128-gcm`, `aes-256-gcm`, `aes-128-cbc`, `aes-256-cbc` are supported (case-insensitive);
  any other mode is an error: a warning, `ERRNO` is set and the result is empty.
  **Use GCM** (`aes-256-gcm` recommended): it is authenticated, a tampered ciphertext fails to decrypt.
  CBC is kept for compatibility: since `v4:` it is encrypt-then-MAC (HMAC-SHA256), so a tampered ciphertext also fails to decrypt.
* plaintext — Text that need to be encrypted.
* key — Password of any length. The AES key is derived with PBKDF2-HMAC-SHA256 (100,000 iterations) and a random 16 bytes salt.

Output format is `v3:` + Base64(salt + nonce + ciphertext) for GCM, and `v4:` + Base64(salt + IV + ciphertext + HMAC-SHA256 tag)
for CBC (the tag is checked before decryption); a random IV/nonce is used for every call,
and the random salt is generated once per password per run (so PBKDF2 runs once, not for every record).
Performance note: `decrypt` runs PBKDF2 (tens of milliseconds) once for every distinct salt, i.e. once per zawk run that
produced the ciphertexts, not once per record. Derived keys are kept in an LRU cache of 1024 entries (keyed by a
per-process HMAC of the password, never the plaintext password), so decrypting ciphertexts from more than 1024 different
runs in one pass re-derives keys and is slow; re-encrypt such data in one run to share a single salt.
`encrypt` costs one PBKDF2 per distinct password (and key length), so a different password for every record is slow
(tens of milliseconds per record); the per-password salts are also kept in an LRU table of 1024 entries, a password
evicted from it gets a new salt and one more PBKDF2 when it is used again.
`decrypt` also accepts older formats: CBC `v3:` (no MAC, a warning is printed), `v2:` (PBKDF2 with a fixed salt) and legacy ciphertext without prefix
(key = password bytes truncated/zero padded to 16 or 32 bytes, deprecated: a warning is printed, please re-encrypt it).
`decrypt` returns an empty string when the input is malformed or the key is wrong, prints a warning and sets `ERRNO`
(e.g. `decrypt: invalid base64 ciphertext`, `decrypt: authentication failed (wrong key or corrupted ciphertext)`); an empty input decrypts to an empty string.

### JWT

Hmac signature: `HS256`, `HS384`, `HS512`:

- jwt: `jwt("HS256","your-secret-key", payload_map)`
- dejwt: `dejwt("your-secret-key", token)`, return payload map.
- The secret must not be empty: `jwt("HS256", "", payload)` returns `""` and `dejwt("", token)` an empty map,
  both with a warning (`jwt: empty HS256 secret`, `dejwt: empty secret`) and `ERRNO`. Any non-empty secret is accepted.

RSA/ECDSA/EdDSA: `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA`:

- jwt: `jwt("RS256", private_key_pem_text, payload_map)`
- dejwt: `dejwt(public_key_pem_text, token)`

JWK: `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `ES512`,

- dejwt: `dejwt("https://example.com/jwks.json#kid", token)`: please add kid as anchor.
  JWKS URL must use `https://`, and `http://` is only allowed for `localhost`/`127.0.0.1` for local test.

**Security**: the allowed algorithms are decided by the key, not by the `alg` in token header:
a PEM key only accepts `RS*`/`PS*`/`ES*`/`EdDSA`, a plain secret only accepts `HS*`,
and a JWK only accepts algorithms matching its key type and `alg`. An empty map is returned if verification fails.

**Claim types** (`jwt`): `exp`, `nbf` and `iat` must be seconds since the epoch and are written as JSON numbers.
Other values become JSON numbers only when written in canonical form (`42`, `-7`, `1.5`);
number-like strings such as `"007"`, `"+8613800000000"`, `"1e3"` or `"1.50"` are kept as JSON strings.

**Claims**: `exp` and `nbf` are optional, and checked when present (with 60 seconds leeway):
an expired token, or one not valid yet, is rejected; a token without `exp` never expires.

**Errors**: on failure (bad signature, expired token, wrong key type, JWKS fetch error, non-https JWKS URL, ...)
`dejwt` prints a warning on stderr and sets `ERRNO`, e.g. `dejwt: invalid token: ExpiredSignature`:

```awk
claims = try dejwt("secret", token) else invalid_jwt(ERRNO)
```

**Tips**: you can use https://jwkset.com/generate to generate JWK json and keys PEM text.

# KV

Key/Value Functions:

- `kv_get(namespace, key)`
- `kv_put(namespace, key, text)`
- `kv_delete(namespace, key)`
- `kv_clear(namespace)`

### KV with SQLite

namespace is SQLite db name, and db path is `$HOME/.awk/sqlite.db`.

examples: `kv_get("namespace1", "nick")`.

### KV with Redis

namespace is Redis URL: `redis://localhost:6379/namespace`, or `redis://localhost:6379/0/namespace`
namespace is key name for Hash data structure.
For TLS, use `rediss://host:6380/namespace` (`redis+tls://` is an alias).

A namespace with an unsupported `scheme://` (e.g. `mongodb://...`) is reported as a warning,
and is not stored in the local SQLite database.

`kv_get("redis://user:password@host:6379/db/namespace")`

### KV with NATS

namespace is NATS URL: `nats://localhost:4222/bucket_name` (`nats+tls://` for TLS). The JetStream key-value bucket is
created on first use if it does not exist (JetStream must be enabled on the server).

`kv_get("nats://localhost:4222/bucket_name/nick")`

# Network

### HTTP

`http_get(url,headers)`, `http_post(url, body, headers)`.

you can ignore headers if not required.

response array:

- status: such as `200`,`404`. `0` means network error.
- text: response as text, `""` for an empty body
- HTTP header names: response headers in lower case, such as `content-type`. The values of a repeated header
  are joined with `, `, and with `\n` for `set-cookie`. A response header named `status` or `text` is overridden.

**Attention**: If body is json text that starts with `{` or `[` and ends with `{` or `[`,
and `Content-Type = application/json` will be added as HTTP header by default.

### email

`send_mail(from, to, subject, body[, smtp_url])`: send email, and `to` could be multiple emails separated by `,`.
Failures are reported as warnings on stderr.

The transport is chosen in this order:

- `smtp_url` argument: send by SMTP
- `SMTP_URL` environment variable: send by SMTP
- `MLSN_API_KEY` environment variable: API key for [MailerSend](https://www.mailersend.com/)
- `RESEND_API_KEY` environment variable: API key for [Resend](https://resend.com/)

Deprecated aliases: `send_email()` is the same as `send_mail()`, and `smtp_send(smtp_url, from, to, subject, body)`
is the same as `send_mail(from, to, subject, body, smtp_url)`.

SMTP URL format:

- SMTP basic: `smtp://localhost:1025`
- SMTP with auth: `smtp://user:password@host:25`
- SMTP + TLS `smtps://user:password@host:465`

### S3

- `s3_get(bucket, object_name)`: get object, and return value is text. Invalid UTF-8 sequences are replaced by U+FFFD, same as `read_all("s3://bucket/object_name")`.
- `s3_put(bucket, object_name, body)`: put object, and body is text

Environment variables for S3 access:

- S3_ENDPOINT, OPENDAL_S3_ENDPOINT
- S3_ACCESS_KEY_ID, OPENDAL_S3_ACCESS_KEY_ID
- S3_ACCESS_KEY_SECRET, OPENDAL_S3_SECRET_ACCESS_KEY
- S3_REGION, OPENDAL_S3_REGION

The AWS style names `AWS_ENDPOINT_URL`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_REGION` are also supported.
Input files can be read from S3 directly: `zawk -i csv '{print $1}' s3://bucket1/demo.csv`.

### Kafka

Read the messages of a Kafka topic as input: `zawk '{ print $1 }' 'kafka://localhost:9092/topic1'`.
It works as for a NATS subject (see below): messages are read until Ctrl+C, each one is an input file of its own in
the input format given by `-i`, with `MSG_SUBJECT` (the topic), `MSG_HEADERS` and `MSG_BODY`. A `kafka://` topic must
be the only input file. TLS and SASL are not supported.

Reading a topic needs Kafka 4.0 or newer, with or without `?group=`: zawk always joins a consumer group with the KIP-848
protocol (`group.protocol=consumer`), and the classic protocol is not available. On an older broker the input ends with a
warning. `publish` also works with Kafka 3.9.

Publish events to Kafka: `publish("kafka://localhost:9092/topic1", body)`. The port defaults to `9092`; `publish` returns
once the broker has acknowledged the message, and a failure is reported in `ERRNO`. Without a key, the producer picks
the partition itself.

- `?key=value` (`publish` only): the record key, e.g. `kafka://localhost:9092/orders?key=user1`. Messages with the same
  key go to the same partition, so they stay in order. The value is URL-decoded: use `encode("url", s)` for a computed key.
  An empty key and any other query parameter are rejected.
- `?group=name` (input only): join the consumer group `name`, e.g. `kafka://localhost:9092/orders?group=workers`: the members share
  the partitions and a later run resumes at the committed offset. Without it, zawk joins a new group of its own.
- `?offset=earliest` (input only): start at the oldest message when the group has no committed offset; `latest` (the default) only
  reads the messages sent from now on. Other query parameters are rejected.

### NATS

Publish events to NATS: `publish("nats://host:4222/topic", body)`

Read the messages of a NATS subject as input: `zawk 'MSG_SUBJECT ~ /demo/ { print }' 'nats://localhost:4222/logs.>'`.
The subject may contain wildcards: `orders.*.created` (one token) or `orders.>` (one or more tokens).
zawk reads messages until it receives SIGINT (Ctrl+C), then runs `END` and exits; the output of each message
is written at once. A `nats://` subject must be the only input file (JetStream and request/reply are not supported).

- Ctrl+C is handled while zawk waits for the next message: if `BEGIN` or a rule is still busy (a long loop,
  a slow `http_post`), zawk prints a notice and runs `END` once the current message is processed.
  A second Ctrl+C exits at once (status 130) without running `END`.
- `?queue=name`: subscribe as a member of the queue group `name`, e.g. `nats://localhost:4222/orders.>?queue=workers`;
  each message goes to one member of the group only. Other query parameters are rejected.
- If the program cannot keep up with the subject, the client buffer fills up and NATS drops messages:
  zawk warns at the 1st, 10th, 100th, ... dropped message.

- `MSG_SUBJECT`: the subject of the message
- `MSG_HEADERS`: the headers of the message, e.g. `MSG_HEADERS["content-type"]` (repeated headers are joined with `, `)
- `MSG_BODY`: the payload of the message

Each message is read as an input file of its own, in the input format given by `-i`: `FNR` restarts at 1 and
`FILENAME` is the subject.

- text (default): one record per line of the payload, split with `FS`
- `-i json`/`-i jsonl`: `$FI["name"]`, as for files
- `-i csv`/`-i tsv`: `$1`, `$2`, ...; with `-H`, the first line of each payload is its header and `$FI["name"]` works

A payload that cannot be parsed (invalid JSON for `-i json`, invalid UTF-8 with `--utf8`) is reported as a warning
and in `ERRNO`, which is cleared when a new message starts.

### MQTT

Publish events to MQTT: `publish("mqtt://servername:1883/topic", body)`

- CloudFlare Pub/Sub: `mqtts://BROKER_TOKEN@YOUR-BROKER.YOUR-NAMESPACE.cloudflarepubsub.com/topic`

### Desktop notification

Show a desktop notification: `publish("desktop://Job finished", "rows: 180")`, the text after `desktop://` is the title.

`publish` accepts only `nats://`, `nats+tls://`, `kafka://`, `mqtt://`, `mqtts://` and `desktop://` (the scheme is matched ignoring case);
any other URL is reported with a warning and sets `ERRNO`, so `try publish(url, body) else ...` catches a typo.
The topic in the URL is percent-decoded for every protocol: `a%20b` is the topic `a b`.

### local_ip

`local_ip() # 192.168.1.3`

# Database

All database functions take an optional third argument `params`, an array of positional parameters
bound to a prepared statement in key order (`arr[1]`, `arr[2]`...), so values containing `'` work
and untrusted input cannot inject SQL. **Do not build SQL by concatenating field values.**

```awk
BEGIN { sqlite_execute("app.db", "begin") }
{
  params[1] = $1; params[2] = $2
  sqlite_execute("app.db", "insert into users(id, name) values(?, ?)", params)
}
END { sqlite_execute("app.db", "commit") }
```

Each statement is committed on its own unless a transaction is open: wrap bulk inserts in `begin`/`commit`
as above (for SQLite about 150 times faster: 20,000 rows in 0.03s instead of 4s).

Placeholders: `?` or `?1` for SQLite, `?` for MySQL, `$1`, `$2`... for PostgreSQL.
Parameters are passed as text: SQLite/MySQL convert them by column type, PostgreSQL converts them
to the inferred parameter type (bool, integers, floats, numeric, json, uuid, inet, bytea, date/time types;
empty value is NULL for non-text types; with `--null text`, a parameter that is `text` is NULL for every database
and type, see `isnull`). For other PostgreSQL types, cast in SQL, such as `$1::text::interval`.
Result columns of a PostgreSQL type zawk can't read (arrays, `interval`, `timetz`, `money`, `macaddr`, `xml`,
ranges, ...) are empty strings with a warning (once per column and type) and `ERRNO` set: cast them in SQL, such as
`select tags::text, duration::text from t`.

Connections are cached per URL for the whole run. A PostgreSQL or Redis (`kv_*`) connection that was closed
(server restart, idle timeout, network failure) is reconnected once on the next call, so long-running input
such as `tail -f` keeps working. `pg_query` is then retried on the new connection, but a `pg_execute` that hits a
closed connection fails (warning and `ERRNO`) without being retried, since the write may already have been applied.
Only plain reads are retried: a `pg_query` whose SQL writes (`INSERT/UPDATE/DELETE ... RETURNING`, a data-modifying
`WITH`, `SELECT ... INTO`) or calls a built-in function with a side effect (`nextval`, `setval`, `pg_advisory_*`,
`pg_notify`, `set_config`, ...) is not retried. A user-defined function that writes cannot be detected, so the retry
assumes such a `SELECT` has no side effects: run it with `pg_execute` instead.
In parallel mode (`-p r`/`-p f`), calls to the same kind of database share one
lock and are run one at a time, so heavy database work does not speed up with more workers.

### SQLite

url: `sqlite.db` db path

- `sqlite_query("sqlite.db", "select nick,email,age from user")`:
  `sqlite_query("sqlite.db", "select nick,email,age from user")[1]`
- `sqlite_execute("sqlite.db", "update users set nick ='demo' where id = 1")`
- `split("demo,1", p, ","); sqlite_execute("sqlite.db", "update users set nick = ? where id = ?", p)`

### PostgreSQL

url: `postgresql://postgres:postgres@localhost/db_name`

- `pg_query(url, "select id, name from people")`,
- `pg_execute(url,"update users set nick ='demo' where id = 1")`
- `split("demo,1", p, ","); pg_execute(url, "update users set nick = $1 where id = $2", p)`

### MySQL

url: `mysql://root:123456@localhost:3306/test`

- `mysql_query(url, "select id, name from people")`,
- `mysql_execute(url,"update users set nick ='demo' where id = 1")`
- `split("demo,1", p, ","); mysql_execute(url, "update users set nick = ? where id = ?", p)`

# Data Time

Local time zone by default (set `TZ` to change it), see [Date/Time](#datetime).

functions:

- systime: current Unix time
- strftime: `strftime("%Y-%m-%dT%H:%M:%S")` https://docs.rs/chrono/latest/chrono/format/strftime/index.html
- mktime: `mktime("2021-05-01T01:17:02")` https://docs.rs/dateparser/latest/dateparser/#accepted-date-formats

### Date time parse

Parse date time text to array: `datetime()`, `datetime(1621530000)["year"]`, `datetime("2020-02-02")["year"]`

- no argument or `""`: current time
- all-digit text is a Unix timestamp: `datetime("20240115")` is 1970-08-23, use `datetime("2024-01-15")` for a date
- unparsable text returns an empty array, with a warning and `ERRNO` set

datetime text format:

- systemd.time: https://www.freedesktop.org/software/systemd/man/latest/systemd.time.html
- dateparser: https://github.com/waltzofpearls/dateparser

date/time array:

- year: 2024
- quarter： 1-4
- week: ISO 8601 week number
- isoyear: ISO 8601 week year number
- month: 1, 2
- monthday: 24
- month_lastday: last day of the month, 28-31
- hour: 0-23
- althour: 1-12
- minute
- second
- yearday
- weekday: 0-6, Sunday is 0

# OS

- `whoami()`,
- `os()`,
- `arch()`,
- `os_family()`,
- `pwd()`,
- `user_home()`

### getenv

`getenv()` is a function for `ENVIRON["NAME"]` with default value: `getenv("NAME", "default value")`.

**Attention**: zawk reads `.env` file and injects them as environment variables by default

### system2

`system2(cmd)` is different from `system(cmd)`, and it will return array with `code`, `stdout`, `stderr`.
Like `cmd | getline`, one trailing newline (`\n` or `\r\n`) is removed from `stdout` and `stderr`,
so `system2("echo hi")["stdout"] == "hi"`. Other whitespace and inner newlines are kept.

To capture output of a command, and ou can use `getline` and pipe to get the output:

```
function  get_output(command) {
    while (command | getline line) {
        lines[i++] = line
    }
    return lines
}
```

With new `system2` function, you can get the output directly:

```
    result = system2("curl ifconfig.me")
    print result["stdout"]
```

**Attention**: If you don't want to capture output, you can use `system` function.

# I/O

### File

- read file into text: `read_all(file_path)`, `read_all("https://example.com/text.txt")`
- write text into file: `write_all(file_path, text)`  Replace if file exists.

**Tips**: `read_all` reads a local file, an `http://`/`https://` URL or an `s3://bucket/key` object as text. Compressed
content is not decompressed, and other schemes (`ftp://`, ...) are not supported. If the content can't be read
(missing file, network failure, HTTP error status such as 404 or 500), a warning is printed, `ERRNO` is set and an
empty string is returned: the body of an error response is never returned as content.

Invalid UTF-8 is not an error: for all three sources each invalid sequence is replaced by U+FFFD (`�`), so the result
is not byte-exact for binary or non-UTF-8 files. An HTTP body is first decoded with the `charset` of its
`Content-Type` (UTF-8 if absent). `s3_get` decodes the same way as `read_all("s3://...")`.

### read_config

Read config file to StrStrMap: `read_config("tests/demo.ini")`.
Supported formats: `*.ini`, `*.properties` and `*.json`; any other extension gives a warning, sets `ERRNO`
and returns an empty array.

An INI config gives `section.key` entries, and section and key names keep their case: `[Database]` with
`Host=localhost` is `cfg["Database.Host"]`, not `cfg["database.host"]`. Keys of the default section (keys before
any section header, or a `[DEFAULT]` header in any case) are available as `default.key` and as plain `key`.

A JSON config must be an object at the top level (an array, string, number, boolean or `null` gives a warning,
sets `ERRNO` and returns an empty array). It is flattened like `json_flatten()`: nested object keys are joined
with `.` and array items use 1-based `[n]`, e.g. `{"db":{"host":"localhost","ports":[80,443]}}` gives
`db.host`, `db.ports[1]` and `db.ports[2]`.

**Tips**: zawk will load `.env` as environment variables automatically if it exists in the current directory.

### close/fflush

- `close(name)`: close a file, command or pipe opened by redirection or `getline`, as in POSIX awk.
- `fflush([name])`: flush an output file or pipe, or all output if name is not provided.

### getline

Please visit: https://www.gnu.org/software/gawk/manual/html_node/Getline.html
and http://awk.freeshell.org/AllAboutGetline

# Misc

### Diagnose

- dump: `var_dump(name)`, `pprint(name)` is an alias.
- logging: `log_debug(msg)`, `log_info()`, `log_warn()`, `log_error()`

**Attention**: dump/logging output will be directed to std err to avoid std output pollution.

Logs from AWK scripts use the `zawk` target (`zawk:<FILENAME>` while processing an input file) and are enabled
at debug level by default, while dependencies only report warnings.
Use `RUST_LOG` (also loaded from `.env`) to adjust it, for example:

* `RUST_LOG=zawk=warn`: only output `log_warn()` and `log_error()`
* `RUST_LOG=zawk=off`: disable logs from AWK scripts
* `RUST_LOG=reqwest=debug`: debug HTTP requests made by `http_get()`/`http_post()`

### Reflection

- `isarray(x)`,
- `typeof(x)` https://www.gnu.org/software/gawk/manual/html_node/Type-Functions.html

### zawk

- `version()`: return zawk version
- `exit([code])`: exit with code (`0` by default), END actions are still executed, as in POSIX awk.
- `assert(cond[, msg])`: if `cond` is false (tested as by `if`), print `msg` to stderr and exit at once with code `2`. Without `msg`, print the source of `cond` and its location.
  Unlike `exit 2`, the `END` block is not run (in serial and parallel mode alike), e.g. `{ assert(NF == 5, f"line {NR}: expect 5 fields, got {NF}") }`.
  `assert` is a statement: it can't be used in an expression such as `x = assert(...)` or `c && assert(...)`.
- `assert_eq(left, right[, msg])`: as `assert(left == right, msg)` (values compare as with `==`), printing `left`, `right` and the location of the assertion. Each side is evaluated once, and `msg` only on a failure. Also a statement.
- `zawk functions [--json] [FILTER]`: list builtin functions with signatures, descriptions and examples.
- `zawk inspect [-i FORMAT] [-o table|markdown] [-n ROWS] [--max-rows N] FILE...`: look at a CSV, TSV, JSON Lines, Parquet, Avro or
  Excel (xlsx) file, or a database table or query (`sqlite://app.db#user`), before writing a program for it: the schema (field number,
  name and type of each column; a CSV header of `name:TYPE` declares the type), the first rows (10 by default; and the last 10 rows of an
  input with more than 50 rows) and a summary of each column like DuckDB's `SUMMARIZE` (min, max, approx_unique, avg, std, q25, q50, q75,
  count, null_percentage). The format comes from `-i`, the file extension or the content; compressed files, URLs and S3 objects are supported.
  `-o markdown` prints Markdown tables, handy for AI agents.
- `zawk llm [-i FORMAT] [-H] [-F FS] [-o FORMAT] [-n ROWS] [--max-rows N] [FILE...] QUESTION`: print a prompt asking an LLM to write
  a zawk program that answers `QUESTION` (the last argument) about the input files, to be piped to an LLM tool, e.g.
  `zawk llm -i csv -H family.csv 'how many adults?' | llm -x`. The prompt has the command line of the run and what its options mean
  (input format, FS, header, output format), the first lines of every input file (10 by default; the first rows of a Parquet file),
  the schema and the summary of `zawk inspect` for CSV, TSV, JSON, JSON Lines, Parquet, Avro and Excel input, the zawk language notes and builtin
  functions, how to check the program with `zawk lint`, and the question. The summary reads the first 100,000 rows (`--max-rows`).

# Credits

thanks to:

* DuckDB Functions: https://duckdb.org/docs/sql/functions/overview
* ClickHouse String Functions: https://clickhouse.com/docs/en/sql-reference/functions/string-functions
* Golang stdlib: https://pkg.go.dev/std
* Rust stdlib: https://doc.rust-lang.org/std/
* Deno stdlib: https://deno.land/std
* PHP stdlib: https://www.php.net/manual/en/book.strings.php
* sttr: https://github.com/abhimanyu003/sttr
* Java:
    - [commons-lang](https://commons.apache.org/proper/commons-lang/apidocs/org/apache/commons/lang3/StringUtils.html)
    - [SpringFramework StringUtils](https://docs.spring.io/spring-framework/docs/current/javadoc-api/org/springframework/util/StringUtils.html)
