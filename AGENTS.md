# Project overview

This is your zawk project that is a modern AWK language implementation with Rust, and it's modern AWK + stdlib + Rust.

## Features:

* Modern syntax
* AWK/gawk mostly compatible
* stdlib: 160+ functions built-in
* High performance: parallel + SIMD
* Multi input/output formats: csv/tsv, Excel, Parquet, Avro etc.
* Third-party Integration: Databases(SQLite3, MySQL, PostgreSQL), HTTP/S3, Kafka/NATS, MQTT, SMTP, Redis

## Tech Stack:

- AWK parser: [LALRPOP](https://github.com/lalrpop/lalrpop) - LR(1) parser generator for Rust
- Compiler backend: Cranelift
- Apache OpenDAL: operator for object storage, file systems

## Development environment

macOS arm64 with M5 chip and Rosetta installed for x64 testing.

All configuration are in the `.env`, and you can read it if necessary.

- redis: `redis://127.0.0.1:6379`
- nats: `nats://127.0.0.1:14222/topic1`
- kafka: `kafka://127.0.0.1:9092/topic1`
- mqtt: `mqtt://127.0.0.1:1883/topic1`
- smtp url: `smtp://127.0.0.1:3535` it's a fake smtp server, and it's ok to send emails.
- s3 objects: `s3://mj-artifacts/demo.csv`
- http testing: use `http://127.0.0.1:18080` httpbin service
- mysql: `mysql://root:123456@127.0.0.1:3306/test`
- postgresql: `postgres://postgres:123456@127.0.0.1:15432/demo_db`

if above services not running, please use `docker compose up -d` to start them.

database schema for mysql and postgresql:

```sql
create table people
(
    id   int,
    name varchar(255),
    age  int
);

insert into people(id, name, age) values (1, 'Jackie', 48);
insert into people(id, name, age) values (2, 'Love', 48);
insert into people(id, name, age) values (3, 'Leo', 24);
insert into people(id, name, age) values (4, 'Lucas', 10);
insert into people(id, name, age) values (5, 'Laura', 8);
insert into people(id, name, age) values (11, 'test', 18);
```

## Rust Build Rules

Verifying changes (after every edit)

1. Run `cargo check --all-targets --profile agent` first (alias: `cargo av`).
2. To run tests, use `cargo test --profile agent` (alias: `cargo at`).
3. If you need a binary for a smoke test, run `cargo build --profile agent`. The output is in `target/agent/`.

## Misc

Please ignore the following differences with gawk：

- `BEGINFILE` / `ENDFILE`， `next`/`nextfile`
- `FIELDWIDTHS` / `FPAT`
- `RT`
- readonly
- `a[i][j]`
- ignore f-string difference
- readonly variables `$0`, `$1`, `NF`, `NR`, `ARGV`/`ARGC`, just lint not syntax error，$0 re-assign not support
- `$$1`, `$++i` not support
- `@/re/`

Attentions:

- `f`: f could not be used as function or variable name
- `r`: r could not be used as function or variable name

Security:

- http is allowed
- No taint check required to execute command, and it is supported by third sandbox tool.

Architecture:

- BLOB in Database: not support now, and treated as empty string

Notes:

- `Z` is the alias of `target/release/zawk`
- DO NOT use `--release` option for `cargo test`
- DO NOT use `f` or `r` as function name for test, and it's reserved for f-string.

Hardware is not good enough in the host, and no docker installed. Just compile and run single test, and don't run integration test on the host.
