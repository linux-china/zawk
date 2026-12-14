---
title: New Operators
sidebar_label: ??, try, !in
---

# New Operators

## Default value: `??`

`l ?? r` is `r` when `l` is "empty", and `l` otherwise. `l` is evaluated once.

```shell
zawk '{ print "Hello " $2 ?? "Guest" }'      # "Hello " ($2 ?? "Guest")
zawk '{ n = cnt[$1] ?? -1 }'                 # an array element is not created by ??
zawk -v port=8080 'BEGIN { print host ?? "localhost", port ?? 80 }'
```

- **Empty** means uninitialized, `""`, or a number that is zero. A string that looks like zero (`"0"`, `"0.0"`,
  `"+0"`) is empty too, even a string constant: this differs from conditions, where `if ("0")` is true as in
  POSIX awk (only a strnum such as a field is tested as a number).
- A field holding `0` is therefore replaced: for numeric columns where `0` is valid data, write
  `($3 == "" ? 0 : $3)`.
- An array element on the left is only read when it exists, as with `k in a`: `a[k] ?? "none"` does not create `a[k]`.
- `??` binds tighter than any other operator except `++`/`--`, and is left associative:
  `-u ?? 5` is `-(u ?? 5)`, `1 + u ?? 5` is `1 + (u ?? 5)`, `x ?? y ?? "z"` is `(x ?? y) ?? "z"`.
- The right operand is a term: parenthesize compound expressions, `u ?? (a + 1)`.

## Default assignment: `??=`

`l ??= r` is `l ?? (l = r)`: `r` is evaluated and assigned only when `l` is empty. The subscript of an array
element is evaluated once.

```awk
{
    OFS ??= ","
    total[$1] ??= 0
    first_seen[$1] ??= NR
}
```

## `try ... else`

Standard library functions that talk to the outside world (HTTP, databases, KV, S3, crypto keys, parsers) never
stop your program: on failure they print a warning to stderr, set `ERRNO` and return an empty value.
`try E else F` turns this into an expression:

```awk
body = try read_all(url) else ""
id   = try json_value(s, "$.id") else error_handler(ERRNO)
rows = try sqlite_query("app.db", "select name from users") else fail("query failed: " ERRNO)
try save(rec) else log_error(ERRNO)        # as a statement
```

How it works:

1. `ERRNO` is cleared and `E` is evaluated, **without printing warnings**.
2. If no stdlib function, `getline` or `close` failed inside `E`, the result is `E`, and `ERRNO` gets back its
   value from before the `try`.
3. Otherwise the result is `F`, which can read `ERRNO` (and `ERRNO` keeps the error).

Rules worth knowing:

- `else` is required, and `try` is a keyword.
- `E` may return an array (`http_get`, `sqlite_query`, `from_json`, ...): when it fails, a scalar `F` gives an
  empty array (`F` is still evaluated, e.g. to report the error), and an array `F` is the result. So both
  `try http_get(url) else ""` and `try http_get(url)["text"] else ""` work. A scalar `E` with an array `F` is an
  error.
- `F` extends to the end of the expression: `x = try f() else g() + 1` falls back to `g() + 1`. As an operand of
  another operator, parenthesize: `"id: " (try f() else "none")`.
- A failure handled by an inner `try` doesn't count for an outer one.
- `try` is not exception handling: fatal errors (division by zero, an array used as a scalar) still end the program.

:::tip
`http_get`/`http_post` only fail on a network error: an HTTP 404 or 500 is a valid response. Check
`r["status"]`, or use `try read_all(url) else ""`, which fails on a status ≥ 400.
:::

## Negated membership: `!in`

Like Kotlin's `!in` (Python's `not in`): `k !in arr` is the same as `!(k in arr)`.

```shell
zawk '$1 !in seen { seen[$1]; print }' data.txt       # first record of each key
zawk 'NR == FNR { block[$1]; next } $1 !in block' blocklist.txt users.txt
```

Multi-dimensional keys work with both forms: `(i, j) in arr`, `(i, j) !in arr`.

## Digit separators

A `_` between two digits of a numeric literal is ignored: `1_000_000`, `1_000.5`, `1e1_0`, `0xFF_FF`,
`0b1111_0000`, `0o7_777`. This is for
source only: `"1_000" + 0` and a field `1_000` are `1`.

## Hexadecimal numbers

Hexadecimal literals are recognized in source and in input data wherever a string becomes a number:
`0x10` is 16, and `$1 == 16` is true for a field `0x10`. A leading zero is decimal (`010` is 10); use
`strtonum("017")` for octal.

`strtonum` follows gawk here and is stricter than `+ 0`: in a string (not a field), `0x` after a sign or
blanks is not hexadecimal, so `strtonum("-0x10")` and `strtonum(" 0x10")` are `0` while `"-0x10" + 0` is
`-16`. A field `-0x10` keeps its value (`strtonum($1)` is `-16`), but a string made from it does not
(`strtonum(substr($1, 1))` is `0`).

## Binary and octal numbers

Binary literals start with `0b` (or `0B`) and octal literals with `0o` (or `0O`):

```awk
local n = 0b101010
print(n)                  # 42
print 0o52, 0o755         # 42 493
print and(0b1100, 0b1010) # 8
```

A digit that does not belong to the base is a syntax error: `0b102` and `0o78` are rejected rather than read as
`0b10` followed by `2`. Large literals behave as hexadecimal ones: beyond 2^53 they become floating-point numbers.

Unlike hexadecimal, these prefixes are for source only: input data and plain conversions do not read them
(`"0b101" + 0` and `float("0b101")` are `0`, and a field `0b101` compares as a string, not as `5`).
Use `strtonum` to parse such strings: `strtonum("0b101010")` and `strtonum("0o52")` are `42`, following the same
sign rules as `0x` above (`strtonum("-0b1")` is `0`, while a field `-0b1` gives `-1`).

## Bitwise functions

Following gawk, bitwise operations are functions: `and`, `or`, `xor`, `compl`, `lshift`, `rshift`, plus
`rshiftl` for a logical right shift of the 64-bit pattern. As in gawk, a negative value is a fatal error, except
for the first argument of `rshiftl`, and `compl(0)` is `2^53 - 1`. Numbers and results keep their low 63 bits.
