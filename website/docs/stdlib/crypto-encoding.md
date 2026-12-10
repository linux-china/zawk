---
title: Crypto, Encoding & IDs
sidebar_label: Crypto & Encoding
---

# Crypto, Encoding & IDs

## Digest and HMAC

```awk
digest("sha256", $0)        # hash() is an alias
hmac("HmacSHA256", "your-secret-key", $0)
```

Digest algorithms: `md5`, `sha256`, `sha384`, `sha512`, `bcrypt`, `murmur3`, `xxh32`, `xxh64`, `blake3`,
`crc32`, `adler32`. `bcrypt` is salted (different output on each call) and only uses the first 72 bytes of
input; longer input is truncated. HMAC: `HmacSHA256`, `HmacSHA384`, `HmacSHA512`. Names are case-insensitive.

## Row hash

```awk
!seen[row_hash($1, $2, $3)]++        # dedup by several columns
{ print $1, row_hash($2, $3, $4) }   # a fingerprint per row, for CDC comparison
```

`row_hash(c1, c2, ...)` returns a stable xxh64 hash (seed 0) of one or more columns as a number (a signed 64-bit
integer, possibly negative). Columns are strings or numbers, hashed as text (so `1` and `"1"` are equal), and
empty values are allowed. Each column is hashed with its length, so `row_hash("ab", "c")` and `row_hash("a", "bc")`
differ, even when columns contain `SUBSEP`.

## Encryption

```awk
secret = encrypt("aes-256-gcm", "Secret Text", "your_pass_key")
plain  = decrypt("aes-256-gcm", secret, "your_pass_key")
```

- Modes: `aes-128-gcm`, `aes-256-gcm` (recommended, authenticated), `aes-128-cbc`, `aes-256-cbc`
  (encrypt-then-MAC).
- The AES key is derived from the password with PBKDF2-HMAC-SHA256 (100,000 iterations) and a random salt.
  The salt is generated once per password per run, so `encrypt` derives the key once, not for every record.
- `decrypt` derives a key (tens of milliseconds) once per distinct salt, i.e. once per run that produced the
  ciphertexts. Derived keys are cached (LRU, 1024 entries), so decrypting data from more than 1024 different
  runs in one pass is slow: re-encrypt it in one run to share a single salt.
- A tampered ciphertext or a wrong key fails to decrypt: a warning, an empty result and `ERRNO`.

## JWT

```awk
payload["sub"] = "1234"; payload["exp"] = systime() + 3600
token  = jwt("HS256", "your-secret-key", payload)
claims = dejwt("your-secret-key", token)

token  = jwt("RS256", private_key_pem, payload)        # RS*, ES*, EdDSA
claims = dejwt(public_key_pem, token)
claims = dejwt("https://example.com/jwks.json#kid", token)   # JWKS
```

The allowed algorithms are decided by the key, not by the `alg` of the token header. `exp` and `nbf` are
checked when present. An HMAC secret must not be empty: `jwt("HS256", "", payload)` is `""` and
`dejwt("", token)` an empty map, with a warning and `ERRNO` (`jwt: empty HS256 secret`). This also catches an
unset `ENVIRON["JWT_SECRET"]`. Verify a token in a pipeline:

```shell
zawk '{ c = try dejwt(ENVIRON["JWT_SECRET"], $1) else NONE; print length(c) ? c["sub"] : "invalid" }' tokens.txt
```

## Encoding

`encode(format, s)` and `decode(format, s)`:

| Format | Notes |
|--------|-------|
| `hex`, `base32`, `base58`, `base62`, `base64`, `base64url` | |
| `url` | percent-encoding |
| `zlib2base64url` | zlib then base64url, for [PlantUML](https://plantuml.com/) and [Kroki](https://kroki.io/) |
| `hex-base64`, `hex-base64url`, `base64-hex`, `base64url-hex` | conversions |
| `gbk`, `gb18030`, `big5`, `shift_jis`, `euc-kr`, `latin1`, `utf-16le`, `utf-16be`, ... | character sets ([WHATWG labels](https://encoding.spec.whatwg.org/#names-and-labels)): `decode` turns bytes in that charset into UTF-8 text (a BOM is dropped, malformed sequences become U+FFFD), `encode` turns UTF-8 text into its bytes (a character it cannot hold becomes `&#NNNN;`) |

```shell
zawk '{ print encode("base64", $0) }' data.txt
zawk '{ print decode("gbk", $0) }' gbk.txt          # or: zawk --encoding gbk '{ print }' gbk.txt
zawk 'BEGIN { print "https://kroki.io/plantuml/svg/" encode("zlib2base64url", read_all("diagram.puml")) }'
```

## ID generators

```awk
uuid()          # v4
uuid("v7")      # time-ordered
ulid()          # 01ARZ3NDEKTSV4RRFFQ69G5FAV
tsid()
snowflake(1)    # machine id 0..1023
```

`uuid_extract_timestamp(id[, epoch_ms])` gives the Unix time at which a UUID v1/v6/v7, ULID, TSID or Snowflake ID was
made (`-1` with a warning for other text). A Snowflake ID counts from `epoch_ms`, Unix milliseconds: `0` by default as
`snowflake()`, `1288834974657` for X/Twitter, `1420070400000` for Discord.

```awk
strftime("%F %T", uuid_extract_timestamp(uuid("v7")))   # now
uuid_extract_timestamp("01ARZ3NDEKTSV4RRFFQ69G5FAV")    # 1469922850
```

## Fake data

```awk
fake("name"); fake("email"); fake("name", "cn")
```

Data kinds: `name`, `phone`, `cell`, `email`, `wechat`, `ip`, `creditcard`, `zipcode`, `plate`, `postcode`, `id`;
locales `EN` (default) and `CN`.

```shell
zawk -o csv 'BEGIN { print "id", "name", "email"; for (i in 1..=100) print uuid("v7"), fake("name"), fake("email") }' > users.csv
```
