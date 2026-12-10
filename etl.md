# zawk ETL 能力 Review：查漏补缺

- Review 日期：2026-12-10
- 基线：`master` @ `87189eb4`（版本 0.8.0 之后，工作区干净）
- 范围：第三方整合、数据处理函数、数据处理体验、Agent / `zawk llm`
- 方法：通读 `README.md`、`llms.txt`、`skills/zawk/SKILL.md`、`website/docs/stdlib/*`、`CHANGELOG.md`、`src/llm.rs`、
  `src/templates/llm.md`、`src/runtime/{splitter,df,...}`；用 `cargo build --profile agent` 的二进制做冒烟测试。
  文中标 **[实测]** 的结论都是实际跑过的命令和输出。

---

## 0. 结论速览

zawk 作为 ETL 工具，**E（抽取）很强，T（转换）够用，L（加载）偏弱，"作业化"能力欠缺**：

| 环节 | 现状 | 评价 |
|---|---|---|
| Extract | CSV/TSV/JSON/JSONL/Parquet/Avro/Excel/Markdown/grok，本地/HTTP/S3/压缩文件，SQLite/MySQL/PG 表或 SQL，NATS/Kafka 流 | ✅ 覆盖面很广 |
| Transform | 160+ 内置函数、DataFrame（group/join/pivot/melt/sort）、`match`/f-string/`??`、dec_*、时间函数 | ✅ 主干完整；缺清洗/校验/窗口类函数 |
| Load | `-o` 支持 csv/tsv/jsonl/md/table/parquet/avro/xlsx；`df_write` 可写 S3；数据库只能逐行 `*_execute` | ⚠️ 输出端与输入端不对称，缺批量入库 |
| 作业化 | `--stats`、`--null`、`--lint`、并行 `-p` | ⚠️ 缺断点续传、坏行隔离、Schema 校验、增量抽取 |
| Agent | `zawk llm` 生成 prompt，`lint` 输出 JSON，`functions --json`，有 Skill | ⚠️ 只"出 prompt"，缺闭环（执行/校验/修复）和机器可读的 inspect |

最优先的 5 件事（详见第 5 节路线图）：

1. **输出端补齐**：`print > "s3://..."` / `--out-file s3://...` / `--out-file x.gz` 压缩输出，和 `df_write` 写数据库表（批量 INSERT / COPY / UPSERT）。
2. **CSV 方言**：`-i csv` 不能配 `-F`，分号/竖线分隔的带引号 CSV 无法正确解析。
3. ~~**字符集**：输入没有 `--encoding`（GBK/GB18030/Latin-1/UTF-16），`decode` 也不支持。~~ ✅ 已实现（见 3.1-2）
4. **坏数据处理**：`--reject-file`（坏行落地）、Schema 校验、`--limit N` 采样运行。
5. **`zawk llm` 闭环**：精简函数参考（按需注入）、`inspect -o json`、`zawk llm --run/--check` 或 MCP Server。

---

## 1. 第三方工具与框架整合

### 1.1 现状矩阵

| 系统 | 读（输入文件/函数） | 写（输出/函数） | 备注 |
|---|---|---|---|
| 本地文件 | ✅ 全格式，`.gz/.zst/.bz2/.xz/.lz4` 透明解压 | ⚠️ `--out-file` 不压缩 | 见 1.2-①② |
| HTTP(S) | ✅ 输入文件、`read_all`、`http_get` | ⚠️ 只有 `http_post` | 无 PUT/PATCH/DELETE |
| S3 | ✅ 输入文件、`s3_get`、`df_read` | ⚠️ `s3_put`、`df_write`；`print >`/`--out-file` 不支持 | 见 1.2-① |
| SQLite / MySQL / PostgreSQL | ✅ `url#table`、`url#select ...`、`*_query` | ⚠️ 只有逐行 `*_execute` | 无批量/COPY/UPSERT |
| Redis | ✅ `kv_get` | ✅ `kv_put` | 只有 KV，无 Stream/List/Hash |
| NATS | ✅ 订阅作输入、`kv_*` | ✅ `publish` | |
| Kafka | ✅ topic 作输入 | ✅ `publish`（逐条） | 无批量、无 offset 提交策略说明/控制 |
| MQTT | ❌ 不能作输入 | ✅ `publish` | 输入缺失 |
| SMTP | — | ✅ `send_mail` | |
| Prometheus | ✅ `zawk dump --prometheus` | — | |

### 1.2 已实测的缺口

① **输出端不支持远程目标** [实测]
```text
$ zawk 'BEGIN{print "a" > "s3://mj-artifacts/x.txt"}'
zawk: fatal: cannot redirect to `s3://mj-artifacts/x.txt': No such file or directory
$ zawk -o csv --out-file s3://mj-artifacts/y.csv 'BEGIN{print 1,2}'
zawk: fatal: failed to open s3://mj-artifacts/y.csv: No such file or directory
```
而 `df_write(d, "s3://...")` 是支持的——同一个项目里两套行为。建议：`--out-file`、`print >`、`df_write`
统一走 OpenDAL 的写入（本地缓冲，`close()`/退出时上传，S3 大文件用 multipart）。

② **压缩输出不对称** [实测]：`--out-file out.csv.gz` 写出的是明文（`file out.csv.gz` → ASCII text），
而输入的 `.gz` 能透明解压。建议按扩展名压缩（gz/zst/bz2/xz/lz4），`print > "x.gz"` 同理。

③ **数据库只能逐行写**：`sqlite_execute/mysql_execute/pg_execute` 一次一条 SQL，百万行入库要百万次往返
（虽然可以手写 `BEGIN/COMMIT`）。缺：
- `df_write(d, "postgres://...#table", "mode=append|replace|upsert;key=id;batch=1000")` [实测：当前报
  `cannot write 'sqlite://t.db#t2'`]；
- `-o` 直接入库：`zawk -i csv -H -o 'pg://...#people' '{print ...}'`（第一行为表头，复用 `:TYPE` 后缀建表）；
- PostgreSQL `COPY FROM STDIN`、MySQL 多值 INSERT、SQLite 事务批量 + prepared statement；
- `ON CONFLICT` / `ON DUPLICATE KEY` 的 upsert。

④ **对象存储只有 S3**：`opendal` 只开了 `services-s3`。GCS、Azure Blob、OSS/COS（S3 兼容但需 virtual-host 配置）、
HDFS、SFTP/FTP、WebDAV 都是 OpenDAL 现成的 service，开 feature 即可。建议做成 cargo feature，默认只开 S3 控体积。

⑤ **不能读目录/前缀/通配** [实测]：
```text
$ zawk -i csv '{n++} END{print n}' 's3://mj-artifacts/'
zawk: fatal: invalid S3 URL `s3://mj-artifacts/': expected s3://bucket/key
```
本地通配靠 shell，S3/HTTP 无法列举。ETL 最常见的"读一个分区目录"（`s3://b/dt=2026-12-*/*.parquet`）做不了。
建议支持 `s3://bucket/prefix/`、`s3://bucket/**/*.parquet`，并把 Hive 分区（`dt=2026-12-10`）解析成额外列。

⑥ **HTTP 不够做 API 抽取**：只有 `http_get/http_post`，缺 PUT/PATCH/DELETE、通用 `http_request(method, url, body, headers, opts)`、
重试/退避、分页（`Link: next`、cursor、offset）辅助，以及"HTTP 响应作为输入源"（`zawk -i json 'https://api/x#$.data'`
能读一页，不能自动翻页）。

### 1.3 尚未涉及、值得考虑的整合（按 ETL 价值排序）

| 优先级 | 目标 | 理由 / 建议形式 |
|---|---|---|
| P1 | **DuckDB**（可选 feature） | 补上 DataFrame "不支持 SQL" 的短板；`duckdb://` 作为输入/输出 URL，也能直接读 Iceberg/Delta/远程 Parquet。体积大，务必做成 feature |
| P1 | **ClickHouse** | 日志/埋点类 ETL 的头号落地库；HTTP 接口 + `FORMAT JSONEachRow/CSV` 实现成本低 |
| P1 | **GCS / Azure Blob / SFTP** | 见 ④，OpenDAL 现成 |
| P1 | **MQTT 输入、Redis Stream 输入** | 输入端与 `publish` 对称；与 NATS/Kafka 复用 `message.rs` 的 `MessageSource` trait |
| P2 | Elasticsearch / OpenSearch | `_bulk` 写入、`_search` scroll 读取，日志 ETL 常用 |
| P2 | MongoDB | 文档型源，`mongodb://...#collection` 作为 JSONL 输入 |
| P2 | Arrow IPC / Feather、ORC | 与 Python/Spark 生态交换；ORC 优先级较低 |
| P2 | Iceberg / Delta Lake（只读） | 可借 DuckDB 实现，不建议自研 |
| P2 | RabbitMQ (AMQP) / Pulsar | 与 NATS/Kafka 同一 trait |
| P2 | XML / YAML / TOML 作为**输入格式** | 目前只有 `xml_value/xml_query` 函数，`read_config` 只支持 ini/properties/json |
| P3 | 定宽文本（fixed-width） | `FIELDWIDTHS` 被列为不兼容项，但主机/银行数据常见，可做 `-i fixed --widths 3,10,8` |
| P3 | Protobuf / MessagePack | Kafka payload 常见编码 |
| P3 | Snowflake / BigQuery | 走 HTTP API，可放插件层 |
| P3 | OpenTelemetry / Loki / syslog | 日志管道的输出端 |

---

## 2. 数据处理函数：缺失清单

现有函数总体覆盖了文本、时间、JSON、加密、ID、统计等。下面是 ETL 场景常用但目前没有的。

### 2.1 清洗与规范化

| 函数（建议名） | 场景 | 现状 [实测] |
|---|---|---|
| `to_number(s[, locale])` / `parse_number` | `"1,234.5"`、`"1.234,5"`、`"¥1,200"`、`"12%"`、`"(100)"` 会计负数 | `"1,234.5"+0` 得 `1`，`isnum("1,234")` 为 0 |
| `parse_date(s[, hints])` | 自动识别多种日期格式，并能指定 `day_first` | `mktime("05/01/2024")` 被当作 5 月 1 日（美式），无法指定日在前 |
| `normalize_space(s)` | 折叠多余空白、去不可见字符（NBSP、零宽字符、BOM） | 只有 `trim` 系列 |
| `strip_accents(s)` / `slugify(s)` | 去重音、生成 URL/列名友好标识 | 有 `nfc_normalize`，无 NFD 去重音 |
| `to_halfwidth/to_fullwidth` | 中日韩数据全角/半角统一 | 无 |
| `nullif(a, b)` | 把 `"N/A"`、`"-"`、`"null"` 视为空 | 只有 `??`、`default_if_empty` |
| `split_part(s, sep, n)` | SQL 风格取第 n 段（支持负数） | 需 `split` + 数组 |
| `regex_extract(s, re[, group])` / `regex_extract_all` | 直接返回捕获组，免 `match` 三参数 | 有 `rparse`，但命名不直观 |
| `levenshtein(a, b)` / `soundex` | 模糊去重、实体匹配 | 只有 `similar`（Jaro-Winkler） |

### 2.2 校验类（数据质量）

`is_email`、`is_url`、`is_ip`/`is_ipv6`、`is_uuid`、`is_date(s, fmt)`、`is_json`、`luhn`（卡号）、`is_phone(s, region)`、
中国身份证/统一社会信用代码校验。现在只有 `isint/isnum/isnull/is`。建议在 `is(type, s)` 上扩展类型，而不是新增十几个函数。

### 2.3 网络 / 地理

`ip_in_cidr(ip, cidr)`、`ip2int/int2ip`、`ip_geo`（可选 MaxMind 数据库）、`haversine(lat1, lon1, lat2, lon2)`、
`geohash`。日志 ETL 中 IP 归属/网段过滤非常常见，目前完全没有 [实测：函数列表中无 cidr/geo 相关项]。

### 2.4 行级工具

- `row_hash([cols...])` / `fingerprint`：对多个字段做稳定哈希，用于去重和 CDC 比对（现在要手写 `hash("xxh64", $1 SUBSEP $2 ...)`）。
- `bucket(x, edges...)` / `bin(x, width)`：数值分桶。
- `json_unflatten(arr)`：`json_flatten` 的逆操作，把 `a.b.c` 扁平键还原为嵌套 JSON（输出嵌套 JSON 时很需要）。
- `from_json` → `to_json` 往返有损（已在 `review.md` 第 8 项提出）：嵌套、布尔、null 变字符串，影响 JSON→JSON 的转换。
- 数据库查询结果 `*_query` 返回 `map[int]str`，每个元素是一行 CSV 文本 [实测：`1 1,x`]，还要再 `from_csv`；
  建议增加 `sqlite_query(db, sql, params, rows)` 填充 `rows[i, "col"]` 的形式，或返回 DataFrame 句柄（`df_query(url, sql)`）。

### 2.5 DataFrame 缺口

`website/docs/stdlib/dataframe.md` 已有 select/drop/filter/mutate/sort/group/join/pivot/melt/concat/distinct。缺：

| 功能 | 建议 API |
|---|---|
| 窗口函数 | `df_window(d, "partition by user order by ts", "row_number() as rn, lag(amount) as prev, sum(amount) as cum")` —— 去重取最新、环比、累计是 ETL 高频需求 |
| 重命名 / 类型转换 | `df_rename(d, "a as x")`（可用 select，但需列全）、`df_cast(d, "age:int, ts:timestamp")` |
| 空值处理 | `df_fillna(d, "age=0, city='unknown'")`、`df_dropna(d[, cols])`、前向填充 `ffill` |
| 展开 | `df_explode(d, "tags", ",")`、`df_unnest(d, "payload")`（JSON 列展开为多列） |
| 抽样 | `df_sample(d, n_or_frac[, seed])` |
| 数据库读写 | `df_query(url, sql, params...)`、`df_write(d, "pg://...#t", "mode=upsert;key=id")` |
| 增量 / 比对 | `df_diff(old, new, "id")` → 新增/删除/修改三张表（CDC、对账） |
| 剖析 / 质量 | `df_validate(d, "age >= 0 && email ~ /@/")` 返回违规行；`df_describe` 已有 |
| 大表 | 目前整表进内存；可考虑 `df_read(..., "limit=")` 之外的分块/外排序，或以 DuckDB 作可选后端 |

---

## 3. 数据处理体验

### 3.1 输入解析

1. **CSV 方言** [实测]：
   ```text
   $ printf 'a;b\n"x;y";2\n' | zawk -i csv -F';' -H '{print $FI["a"]}'
   error: the argument '--input-format ...' cannot be used with '--field-separator <FS>'
   ```
   欧洲 Excel 导出的分号 CSV、竖线分隔的带引号文件都无法用 `-i csv` 读。建议 `-i csv` 允许 `-F` 指定单字符分隔符，
   并增加 `--quote`、`--escape`、`--comment`（跳过 `#` 行）、`--skip-rows N`（跳过表头前的说明行）。
2. **字符集** ✅ 已实现：~~GBK 字节原样透传，`decode("gbk", ...)` 报 `unsupported format`。~~
   - `--encoding CHARSET`：基于 `encoding_rs` 把输入转成 UTF-8 后再切分记录，覆盖本地文件（含 `.gz` 等压缩）、HTTP/S3、
     标准输入和 `getline < file`；适用于文本、CSV/TSV、JSON/JSONL、grok 输入，`-p`/`-pr` 并行同样生效（转码时不走 pread）。
     名称按 WHATWG 标签、大小写不敏感：`gbk`、`gb18030`、`big5`、`shift_jis`、`euc-kr`、`latin1`（即 Windows-1252）、
     `utf-16le`、`utf-16be` 等；BOM 自动去除，非法序列替换为 U+FFFD，未知名称直接报错退出。数据库输入本身是 UTF-8，不转码。
   - `decode("gbk", s)` 把字符集字节转为 UTF-8 文本，`encode("gbk", s)` 把 UTF-8 文本转为该字符集字节（无法表示的字符变为 `&#NNNN;`）。
   ```text
   $ zawk --encoding gbk -i csv -H '{print $FI["姓名"], $2}' gbk.csv
   张三 北京
   $ zawk 'BEGIN{s=encode("gbk","中文"); print encode("hex", s), decode("gbk", s)}'
   d6d0cec4 中文
   ```
   未覆盖：`df_read` 的 `encoding=` 选项、输出端 `--out-encoding`（目前可用 `encode()` 手动转码）。BOM 已正确处理 ✅。
3. **多文件 schema 漂移**：多个 CSV 表头不同时，`FI` 是否按文件重建、列缺失如何处理，文档没说清；建议 `--union-by-name`。
4. **采样运行**：没有 `--limit N` / `--head N`（只处理前 N 条输入记录），调试大文件或让 Agent 试跑时很需要。

### 3.2 输出

1. 远程目标与压缩输出（见 1.2-①②）。
2. **`-o json`（JSON 数组）** 缺失，只有 JSONL；很多 API/前端要的是数组。
3. **嵌套 JSON 输出**：`-o jsonl` 只能扁平；配合 `json_unflatten` 或列名 `a.b` 约定生成嵌套对象。
4. **分区写出**：`print > ("out/dt=" $FI["dt"] "/part.parquet")` 对 Parquet 不可行（`-o` 只作用于 stdout）。
   建议 `--partition-by dt` 或 `df_write(d, "out/", "partition_by=dt;format=parquet")`。
5. **按大小/行数切分文件**：`--max-rows-per-file`、`--max-bytes-per-file`，下游（S3/Spark）对小文件/大文件都敏感。
6. **多输出格式并存**：一次运行同时写 parquet 到 S3、写 jsonl 到 Kafka——目前 `-o` 只能管 stdout。可以考虑
   `output("name", "parquet", "s3://...")` 注册命名 sink，`print > "@name"` 使用。

### 3.3 作业化（生产 ETL 必需）

| 能力 | 现状 | 建议 |
|---|---|---|
| 坏行隔离 | `--stats` 只计数 `rejected_records` | `--reject-file bad.jsonl`：写出原始行、文件、行号、原因 |
| Schema 校验 | 无 | `--schema schema.json`（或 `name:TYPE` 列表）：输入时校验类型/必填，违规行进 reject |
| 增量抽取 | 无 | 水位线：`--state state.json` + `STATE["last_id"]`，结束时持久化；数据库源支持 `#select ... where id > @last_id` |
| 断点 / 幂等 | 无 | 消息源（Kafka/NATS）手动提交 offset/ack，仅在 END 或 `commit()` 时提交 |
| 失败重试 | HTTP 有超时，无重试 | 网络类函数统一 `retry=N;backoff=...` 选项 |
| 运行指标 | `--stats` JSON ✅ | 增加按输出目标的写入数、字节数、错误数；可选 Prometheus pushgateway / OTLP |
| 机密管理 | `.env` + `ENVIRON` ✅ | 连接 URL 支持 `${ENV}` 引用，避免密码出现在命令行/进程列表；`redact_url` 已有 ✅ |
| Dry run | `--lint` ✅ | `--dry-run`：执行到首个输出前或只处理 `--limit` 条，不写远程目标 |

### 3.4 文档与发现性

- 缺一篇面向 ETL 的教程：CSV→清洗→Parquet→S3、MySQL→PG 同步、Kafka→ClickHouse 等端到端示例
  （`website/docs/tutorials/` 有 database/kafka/cloud-data，但都是单点功能）。
- ✅ `zawk functions --search "date"`（`-s`）模糊搜索已实现：按词（全部命中、忽略大小写）匹配函数名（精确/前缀/子串/子序列如 `strftm`/单字符拼写错误）、类别、说明、签名和示例，按相关度排序并标注类别；可与 `FILTER`、`--json` 组合，无结果退出码 1（Agent 也受益，`skills/zawk/SKILL.md` 已更新）。
- `zawk inspect` 只有 table/markdown 输出（见 4.2）。

---

## 4. Agent 结合：`zawk llm` 的欠缺

### 4.1 现状

`zawk llm [-i] [-H] [-F] [-o] FILE 'question'` 输出一段 prompt：命令行与选项含义、每个文件的样本/尾部/schema/统计、
语言差异说明、**全部内置函数参考**、`zawk lint` 校验指引和回答格式。配套有 `zawk lint`（JSON）、`zawk functions --json`、
`skills/zawk/SKILL.md`、`llms.txt`，Markdown 程序可直接 `zawk -f answer.md` 运行。设计扎实，但只做了"生成 prompt"这一步。

### 4.2 缺口

1. ~~**Prompt 太大** [实测]：3 行的 CSV，`zawk llm` 输出 **48 KB**（约 12k token），绝大部分是全量函数参考。~~
   - ✅ 已实现 `--functions all|none|CATEGORY,...`（默认 `all`）：只放入所选类别的函数参考，并在 prompt 中提示模型用
     `zawk functions --search WORDS` / `zawk functions NAME|CATEGORY` 自查其余函数，同时列出未包含的类别名。
     实测（3 行 CSV）：`all` 48.5 KB → `math,datetime` 11 KB → `none` 5.5 KB。未知类别报错（退出码 2）并列出可用类别。
   - 类别名（大小写不敏感，也接受原名如 `Date/Time`，`zawk llm --help` 中列出；`zawk functions CATEGORY` 同样可用）：
     `text`, `escape`, `parser`, `id`, `array`, `math`, `decimal`, `bitwise`, `datetime`, `color`, `fake`, `decision`,
     `json`, `csv`, `xml`, `html`, `encoding`, `crypto`, `kv`, `network`, `database`, `os`, `io`, `misc`, `dataframe`。
     例：`zawk llm --functions text,datetime,dataframe -i csv -H orders.csv 'monthly revenue by region'`。
   - 待定：`auto`（按问题关键字 + 列类型自动挑选类别）、`--budget TOKENS` 控制样本行数和函数参考的取舍。
2. **没有闭环**：生成程序、`lint`、试跑、看结果、修复，目前全靠外部 Agent 编排。建议：
   - `zawk llm --provider anthropic|openai|ollama --model ... --run`：内置调用模型 → 提取代码块 → `lint` → `--limit` 试跑 →
     把错误回传重试（最多 N 次）→ 输出最终程序和结果；
   - 或至少 `zawk llm --check answer.md`：对 LLM 的回答做提取 + lint + 试跑，输出 JSON 报告，方便外部 Agent 使用。
3. **没有 MCP Server**：建议 `zawk mcp` 以 stdio 暴露工具：`inspect(file)`、`functions(query)`、`lint(program, opts)`、
   `run(program, opts, files, limit)`（带超时、输出截断、默认禁用 `system`/网络写操作的沙箱模式）。这是把 zawk 接入
   Claude Code / 其他 Agent 最直接的方式，比让 Agent 拼 shell 命令更可靠。
4. **inspect 没有 JSON 输出** [实测：`-o` 只有 table/markdown]：Agent 需要结构化 schema（列名、推断类型、空值率、基数、样本值、
   min/max）。建议 `zawk inspect -o json`，`zawk llm` 也可提供 `--format json` 输出上下文而不是 Markdown prompt。
5. **选项覆盖不全**：`zawk llm` 不支持 `--grok`、`--grok-defs`、`--null`、`--infer-types`、`--out-file`，主命令能用的输入方式
   在 llm 里描述不了（例如日志文件 + grok 的问题）。
6. **只面向"回答问题"**：模板目标是"写一个回答问题的程序"。ETL 场景还需要：
   - **目标 schema 驱动**：`zawk llm --target schema.json` / `--target-sample out.jsonl`，"把输入转成这个结构"；
   - **转换规则描述**：如"手机号脱敏、日期统一 ISO8601、金额转分"；
   - **多文件关系**：多个输入时提示 join 键候选（列名相同/值域重叠），目前每个文件各自描述。
7. **数据隐私**：样本行原样进入 prompt。建议 `--redact`（对识别出的邮箱/手机/身份证/卡号调用 `mask`）、`--no-samples`
   （只给 schema 和统计），以及数据库/S3 URL 已有的 `redact_url` ✅ 继续保持。
8. **语义化函数（LLM 作为转换算子）**：ETL 里越来越常见的"分类/抽取/翻译/打标签"目前只能 `http_post` 手拼 API。可考虑
   `llm(prompt[, opts])` / `llm_extract(text, schema)` / `embed(text)` 内置函数（可选 feature，带缓存、并发上限、速率限制、
   成本统计进 `--stats`），与 `-p` 并行和 `kv_*` 缓存配合。这是与其他 AWK 实现的明显差异化点。
9. **可复用产出**：LLM 生成的程序可以通过 `zawk init`/`zawk test` 固化，但缺"保存为带 help 的脚本 + 生成测试样例"的一步，
   建议 `zawk llm --save etl_orders.awk` 同时写出 `test_*` 函数，用当前样本作为期望输出。

---

## 5. 路线图建议

### P0（短期，补齐明显短板，改动小）

- [ ] `-i csv`/`-i tsv` 允许 `-F` 单字符分隔；增加 `--skip-rows`、`--comment`。
- [x] `--encoding`（基于已有的 `encoding_rs`），`decode`/`encode` 支持字符集。
- [ ] `--out-file` 与 `print >` 支持 `.gz/.zst` 压缩和 `s3://`（与 `df_write` 统一实现）。
- [ ] `--limit N`（只读前 N 条输入记录）。
- [ ] `zawk inspect -o json`。
- [ ] `zawk llm --functions auto|none|CATEGORY`，默认缩减 prompt；补 `--grok`/`--null`/`--infer-types`。
- [ ] `to_number(s[, locale])`、`is(type, s)` 扩展校验类型、`ip_in_cidr`。

### P1（中期，形成完整 ETL 链路）

- [ ] 数据库批量写：`df_write(d, "pg|mysql|sqlite://...#table", "mode=append|replace|upsert;key=...")`，PG 用 COPY。
- [ ] S3 前缀/通配读取 + Hive 分区列；`--partition-by` 分区写出。
- [ ] `--reject-file`、`--schema` 校验、`--state` 增量水位线。
- [ ] DataFrame：`df_window`、`df_fillna/dropna`、`df_cast`、`df_explode`、`df_query`、`df_diff`。
- [ ] `http_request` 通用方法 + 重试 + 分页辅助。
- [ ] `zawk mcp`（inspect/functions/lint/run 四个工具）与 `zawk llm --check`。
- [ ] OpenDAL 开启 GCS/Azure Blob/SFTP（cargo feature）；ClickHouse 读写；MQTT/Redis Stream 输入。

### P2（长期 / 可选 feature）

- [ ] DuckDB 可选后端（DataFrame SQL、Iceberg/Delta 只读）。
- [ ] `llm()`/`llm_extract()`/`embed()` 语义函数；`zawk llm --run` 内置模型调用闭环。
- [ ] Elasticsearch、MongoDB、AMQP/Pulsar、Arrow IPC、XML/YAML 输入格式、定宽文本。
- [ ] 多 sink 命名输出（一次运行写多个目标、多种格式）。
- [ ] 端到端 ETL 教程与示例仓库。

---

## 附录：本次冒烟测试记录

| 测试 | 结果 |
|---|---|
| `print > "s3://..."` | ❌ `cannot redirect ... No such file or directory` |
| `--out-file s3://...` | ❌ `failed to open` |
| `--out-file out.csv.gz` | ⚠️ 写出明文 |
| `-i csv` 读 `.csv.gz` / `-i jsonl` 读 `.jsonl.gz` | ✅ |
| 带引号参数的通配 `'in*.csv.gz'` | ❌ 不展开（依赖 shell） |
| `-i csv -F';'` | ❌ 参数冲突 |
| UTF-8 BOM 表头 | ✅ 正确去除 |
| GBK 输入 / `decode("gbk", ...)` | ❌ 原样透传 / unsupported format |
| `"1,234.5"+0`、`isnum("1,234")` | ⚠️ `1`、`0` |
| `mktime("05/01/2024")` | ⚠️ 按月/日/年解析，无法指定日在前 |
| `df_write(d, "sqlite://t.db#t2")` | ❌ 当作本地路径 |
| `s3://bucket/` 前缀作为输入 | ❌ `expected s3://bucket/key` |
| `sqlite_execute` 带参数 + `sqlite_query` | ✅（结果为 CSV 文本行） |
| `dec_add("0.1","0.2")`、`dec_round("2.345",2)` | ✅ `0.3`、`2.35` |
| `zawk llm -i csv -H p.csv 'adults?'`（3 行数据） | ⚠️ prompt 48,241 字节 |
