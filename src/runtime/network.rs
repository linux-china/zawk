use crate::runtime::conn_pool::{ConnPool, ConnSlots};
use crate::runtime::splitter::kafka;
use crate::runtime::{Str, StrMap, stdlib_warning};
use confluent_kafka::common::serialization::StringSerializer;
use confluent_kafka::producer::{KafkaProducer, Producer, ProducerConfig, ProducerRecord};
use lettre::Transport;
use reqwest::blocking::Response;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName};
use serde::Serialize;
use std::collections::HashMap;
use std::env;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use url::Url;

/// How long connecting to a server (http input, redis, mysql, postgres) may take, so that an
/// unreachable host fails instead of waiting for the TCP default of several minutes.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a streaming connection (http input, redis) may stay silent while a reply is expected.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Query parameters whose values are credentials, such as libpq's `?password=...`.
const SECRET_PARAMS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "sslpassword",
    "token",
    "access_token",
    "secret",
    "api_key",
    "apikey",
];

/// The byte offsets of the userinfo of `url` and of the `@` that ends it: `(3, 13)` for
/// `s://user:pw@host`. A raw password may contain `/`, `?`, `#` or `@` (`u:p/ss@h/db#t`): when
/// the authority (up to the first `/`, `?` or `#`) has no `@`, the userinfo ends at the last `@`
/// before the first `#` that follows an `@`, if it has a `:` and its user part has none of
/// `/?#` and no whitespace, so that an `@` in a path, query or SQL is not taken for one.
pub(crate) fn userinfo_range(url: &str) -> Option<(usize, usize)> {
    let start = url.find("://").map_or(0, |i| i + 3);
    let rest = &url[start..];
    let authority = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if let Some(at) = rest[..authority].rfind('@') {
        return Some((start, start + at));
    }
    let first_at = rest.find('@')?;
    let region = rest[first_at..]
        .find('#')
        .map_or(rest.len(), |i| first_at + i);
    let at = rest[..region].rfind('@')?;
    let userinfo = &rest[..at];
    let (user, _) = userinfo.split_once(':')?;
    if user.contains(['/', '?', '#']) || userinfo.contains(char::is_whitespace) {
        return None;
    }
    Some((start, start + at))
}

/// `url` with its credentials replaced by `***`, for error messages and logs:
/// `redis://user:secret@host/x` becomes `redis://user:***@host/x`. A userinfo without `:` (such
/// as a token in `nats://token@host`) is replaced as a whole, and so are the values of query
/// parameters named in `SECRET_PARAMS` (`postgres://h/db?password=secret#t` becomes
/// `postgres://h/db?password=***#t`). The fragment (a table or query of a database URL) is kept.
/// A raw password with `/`, `?`, `#` or `@` is found as `userinfo_range` tells.
pub(crate) fn redact_url(url: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut end = url.find("://").map_or(0, |i| i + 3);
    if let Some((start, at)) = userinfo_range(url) {
        let userinfo = &url[start..at];
        out.push_str(&url[..start]);
        match userinfo.split_once(':') {
            Some((user, _)) => {
                out.push_str(user);
                out.push_str(":***");
            }
            None => out.push_str("***"),
        }
        copied = at;
        end = at;
    }
    end = url[end..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| end + i);
    let fragment = url[end..].find('#').map_or(url.len(), |i| end + i);
    if let Some(q) = url[end..fragment].find('?') {
        let query_start = end + q + 1;
        let mut pos = query_start;
        for param in url[query_start..fragment].split('&') {
            if let Some((name, value)) = param.split_once('=')
                && !value.is_empty() && SECRET_PARAMS.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                    let value_start = pos + name.len() + 1;
                    out.push_str(&url[copied..value_start]);
                    out.push_str("***");
                    copied = value_start + value.len();
                }
            pos += param.len() + 1;
        }
    }
    if copied == 0 {
        return url.into();
    }
    out.push_str(&url[copied..]);
    out.into()
}

pub fn local_ip() -> String {
    if let Ok(my_ip) = local_ip_address::local_ip() {
        return my_ip.to_string();
    }
    "127.0.0.1".to_owned()
}

/// How long one wait of an HTTP request may last: for the response headers, then for each read
/// of the body.
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Shared HTTP client: reuses the connection pool across calls, with explicit timeouts.
static HTTP_CLIENT: LazyLock<reqwest::blocking::Client> =
    LazyLock::new(|| http_client(HTTP_READ_TIMEOUT));

/// The blocking client applies `timeout` to each wait: to `send`, and to each `Read::read` of the
/// body. Its `text()`/`bytes()`/`json()` wait once for the whole body, which turns the timeout
/// into a deadline for the transfer, so bodies are read with `read_body`/`read_text` instead:
/// a slow response that keeps sending is read to its end, a stalled one fails after `timeout`.
fn http_client(timeout: Duration) -> reqwest::blocking::Client {
    crate::runtime::tls::install_default_provider();
    reqwest::blocking::Client::builder()
        .user_agent(concat!("zawk/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .expect("Failed to build HTTP client")
}

/// Default largest HTTP response body read into memory: 1 GiB.
const DEFAULT_HTTP_MAX_BODY: u64 = 1 << 30;

/// Largest HTTP response body read into memory, in bytes: `ZAWK_HTTP_MAX_BODY` when set to a
/// positive integer, else [`DEFAULT_HTTP_MAX_BODY`]. Since the client timeout bounds each read and
/// not the transfer, a server that keeps sending would otherwise be read until memory runs out.
fn http_max_body() -> u64 {
    static LIMIT: LazyLock<u64> = LazyLock::new(|| {
        match std::env::var("ZAWK_HTTP_MAX_BODY") {
            Ok(v) => match v.trim().parse::<u64>() {
                Ok(n) if n > 0 => n,
                _ => {
                    eprintln!(
                        "zawk: warning: ignoring invalid ZAWK_HTTP_MAX_BODY {:?}, using {} bytes",
                        v, DEFAULT_HTTP_MAX_BODY
                    );
                    DEFAULT_HTTP_MAX_BODY
                }
            },
            Err(_) => DEFAULT_HTTP_MAX_BODY,
        }
    });
    *LIMIT
}

/// The whole body of `resp`, read with `Read` so that the client timeout bounds each read, not
/// the transfer (see `http_client`). A body over [`http_max_body`] bytes is an error.
pub(crate) fn read_body(resp: Response) -> std::io::Result<Vec<u8>> {
    read_body_limited(resp, http_max_body())
}

fn read_body_limited(resp: Response, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    if let Some(len) = resp.content_length()
        && len > limit
    {
        return Err(body_too_large(limit));
    }
    let mut body = Vec::new();
    // one byte past the limit tells a body of exactly `limit` bytes from a longer one
    resp.take(limit.saturating_add(1)).read_to_end(&mut body)?;
    if body.len() as u64 > limit {
        return Err(body_too_large(limit));
    }
    Ok(body)
}

fn body_too_large(limit: u64) -> std::io::Error {
    std::io::Error::other(format!(
        "response body exceeds {} bytes (set ZAWK_HTTP_MAX_BODY to raise the limit)",
        limit
    ))
}

/// The body of `resp` as text, decoded as reqwest's `text()` does: with the `charset` of
/// `Content-Type`, UTF-8 when absent or unknown, invalid sequences as U+FFFD.
///
/// reqwest decompresses gzip/deflate/zstd bodies (brotli is not built in) and then drops
/// `Content-Encoding`; one still present names a coding it cannot undo (`br`, `compress`,
/// `gzip, br`, ...), and such a body is an error rather than compressed bytes read as text.
/// `br` is removed from an `Accept-Encoding` set by a script, see `strip_unsupported_codings`.
pub(crate) fn read_text(resp: Response) -> std::io::Result<String> {
    if let Some(coding) = resp.headers().get(CONTENT_ENCODING) {
        let coding = String::from_utf8_lossy(coding.as_bytes());
        if !coding.trim().eq_ignore_ascii_case("identity") {
            return Err(std::io::Error::other(format!(
                "unsupported Content-Encoding {:?}: the body cannot be decoded as text",
                coding
            )));
        }
    }
    let encoding = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
        .and_then(|mime| {
            mime.get_param("charset")
                .and_then(|charset| encoding_rs::Encoding::for_label(charset.as_str().as_bytes()))
        })
        .unwrap_or(encoding_rs::UTF_8);
    let body = read_body(resp)?;
    Ok(encoding.decode(&body).0.into_owned())
}

/// The message of a body read error with its causes, e.g. `error decoding response body: operation
/// timed out`, so that a timeout is told from a reset connection.
fn body_error(e: &std::io::Error) -> String {
    let mut message = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// GET `url` with the shared client for functions that use the body as data (`read_all`,
/// `parse_prometheus`, JWKS, `-f URL`): error statuses (404, proxy errors, ...) are errors, so an
/// error page is never read as content.
pub(crate) fn fetch(url: &str) -> reqwest::Result<Response> {
    HTTP_CLIENT
        .get(url)
        .send()
        .and_then(|resp| resp.error_for_status())
}

/// The body at `url` as text, see `fetch`; the error leaves out the URL, which callers report.
pub(crate) fn fetch_text(url: &str) -> Result<String, String> {
    let resp = fetch(url).map_err(|e| e.without_url().to_string())?;
    read_text(resp).map_err(|e| format!("failed to read response body: {}", body_error(&e)))
}

pub(crate) fn http_get<'a>(url: &str, headers: &StrMap<'a, Str<'a>>) -> StrMap<'a, Str<'a>> {
    let resp_obj: StrMap<Str> = StrMap::default();
    let mut builder = HTTP_CLIENT.get(url);
    if headers.len() > 0 {
        builder = builder.headers(convert_to_http_headers(headers));
    }
    match builder.send() {
        Ok(resp) => fill_response("http_get", url, resp, &resp_obj),
        Err(e) => {
            // status 0 tells the failure; a warning and ERRNO tell why, as for other stdlib functions
            // reqwest errors carry the full URL, credentials included: report it redacted
            stdlib_warning(
                "http_get",
                format!("{}: {}", redact_url(url), e.without_url()),
            );
            resp_obj.insert(Str::from("status"), Str::from("0"));
        }
    }
    resp_obj
}

pub(crate) fn http_post<'a>(
    url: &str,
    headers: &StrMap<'a, Str<'a>>,
    body: &Str,
) -> StrMap<'a, Str<'a>> {
    let resp_obj: StrMap<Str> = StrMap::default();
    let mut builder = HTTP_CLIENT.post(url);
    // HeaderMap keys are case-insensitive, so `content-type` from the user counts as set
    let request_headers = convert_to_http_headers(headers);
    let has_content_type = request_headers.contains_key(CONTENT_TYPE);
    if !request_headers.is_empty() {
        builder = builder.headers(request_headers);
    }
    // the body is sent as raw bytes: non-UTF-8 text (GBK...) or binary data is not rewritten
    let body_bytes = body.with_bytes(|bs| bs.to_vec());
    if !body_bytes.is_empty() {
        if !has_content_type {
            builder = builder.header(CONTENT_TYPE, guess_body_content_type(&body_bytes));
        }
        builder = builder.body(body_bytes);
    }
    match builder.send() {
        Ok(resp) => fill_response("http_post", url, resp, &resp_obj),
        Err(e) => {
            // status 0 tells the failure; a warning and ERRNO tell why, as for other stdlib functions
            // reqwest errors carry the full URL, credentials included: report it redacted
            stdlib_warning(
                "http_post",
                format!("{}: {}", redact_url(url), e.without_url()),
            );
            resp_obj.insert(Str::from("status"), Str::from("0"));
        }
    }
    resp_obj
}

/// Content type of a POST body without a `Content-Type` header: `application/json` when it looks
/// like a JSON object or array (surrounding whitespace, such as a leading newline, is ignored),
/// `text/plain` otherwise.
fn guess_body_content_type(body: &[u8]) -> &'static str {
    match body.trim_ascii() {
        [b'{', .., b'}'] | [b'[', .., b']'] => "application/json",
        _ => "text/plain",
    }
}

/// `value` of an `Accept-Encoding` header without the codings reqwest cannot decompress (`br`,
/// brotli is not built in), so a server falls back to gzip & co. instead of sending a body that
/// `read_text` rejects: `gzip, deflate, br` (the value browsers send) is `gzip, deflate`. `None`
/// when no coding is left (`br`), then the header is dropped and reqwest sends its own.
fn strip_unsupported_codings(value: &str) -> Option<String> {
    let codings: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|coding| !coding.is_empty())
        .filter(|coding| {
            let name = coding.split(';').next().unwrap_or("").trim();
            !name.eq_ignore_ascii_case("br")
        })
        .collect();
    if codings.is_empty() {
        None
    } else {
        Some(codings.join(", "))
    }
}

/// Request headers from an awk array; invalid header names or values are skipped with a warning.
/// `br` is removed from `Accept-Encoding`, see `strip_unsupported_codings`.
fn convert_to_http_headers<'a>(headers: &StrMap<'a, Str<'a>>) -> HeaderMap {
    let mut request_headers = HeaderMap::new();
    for name in &headers.to_vec() {
        let name_text = name.to_string();
        let mut value_text = headers.get(name).to_string();
        if name_text.trim().eq_ignore_ascii_case(ACCEPT_ENCODING.as_str()) {
            match strip_unsupported_codings(&value_text) {
                Some(value) => value_text = value,
                None => continue,
            }
        }
        match (
            HeaderName::from_bytes(name_text.as_bytes()),
            value_text.parse(),
        ) {
            (Ok(header_name), Ok(header_value)) => {
                request_headers.insert(header_name, header_value);
            }
            _ => stdlib_warning(
                "http",
                format!("invalid HTTP header {:?}: {:?}", name_text, value_text),
            ),
        }
    }
    request_headers
}

fn fill_response(func: &str, url: &str, resp: Response, resp_obj: &StrMap<Str>) {
    let status = resp.status();
    for (name, value) in merge_headers(resp.headers()) {
        resp_obj.insert(Str::from(name), Str::from(value));
    }
    // set after the headers, and even for an empty body, so a header named `status`/`text` cannot take their place
    // decoded with the `charset` of `Content-Type` (UTF-8 when absent or unknown), so GBK or Latin-1 pages
    // come out as UTF-8 text; invalid sequences become U+FFFD
    match read_text(resp) {
        Ok(text) => {
            resp_obj.insert(Str::from("status"), Str::from(status.as_u16().to_string()));
            resp_obj.insert(Str::from("text"), Str::from(text));
        }
        Err(e) => {
            // a body cut off by the timeout or a reset connection is a failure, not an empty success:
            // status 0, a warning and ERRNO as for a failed send
            stdlib_warning(
                func,
                format!(
                    "{}: failed to read response body: {}",
                    redact_url(url),
                    body_error(&e)
                ),
            );
            resp_obj.insert(Str::from("status"), Str::from("0"));
            resp_obj.insert(Str::from("text"), Str::from(""));
        }
    }
}

/// Response headers by name: the values of a repeated header are joined with `, `, or with `\n`
/// for `Set-Cookie`, whose values may contain commas.
fn merge_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .keys()
        .map(|name| {
            let separator = if name == reqwest::header::SET_COOKIE {
                "\n"
            } else {
                ", "
            };
            // header values are not necessarily ASCII
            let values: Vec<String> = headers
                .get_all(name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect();
            (name.to_string(), values.join(separator))
        })
        .collect()
}

/// All NATS requests run on this runtime. Its worker thread keeps driving the connections (PING/PONG,
/// reconnects) between calls, so pooled clients are not dropped by the server while the program is busy.
pub(crate) static NATS_RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("zawk-nats")
        .enable_all()
        .build()
        .expect("failed to build NATS runtime")
});

/// How long a NATS request waits for the server, e.g. while the client reconnects after losing it.
const NATS_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `request` on [`NATS_RUNTIME`]. A client reconnects forever after losing the server and its
/// requests wait for that, so every request that needs an answer from the server must go through here.
pub(crate) fn nats_block_on<T, E: std::fmt::Display>(
    request: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, String> {
    NATS_RUNTIME
        .block_on(async { tokio::time::timeout(NATS_TIMEOUT, request).await })
        .map_err(|_| {
            format!(
                "timed out after {:?} waiting for the NATS server",
                NATS_TIMEOUT
            )
        })?
        .map_err(|e| e.to_string())
}

pub(crate) static KAFKA_RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("zawk-kafka")
        .enable_all()
        .build()
        .expect("failed to build kafka runtime")
});

/// Whether `n` is 1, 10, 100, ...: warn at these counts only, not to flood stderr.
pub(crate) fn is_power_of_ten(mut n: u64) -> bool {
    while n != 0 && n.is_multiple_of(10) {
        n /= 10;
    }
    n == 1
}

// todo graceful shutdown
static NATS_CONNECTIONS: LazyLock<ConnSlots<async_nats::Client>> = LazyLock::new(ConnSlots::new);

/// The pooled NATS client of `conn_url` (`nats://[user:password@]host[:port]` or `tls://...`), connected if needed.
pub(crate) fn nats_client(conn_url: &str) -> std::result::Result<async_nats::Client, String> {
    NATS_CONNECTIONS.with_conn(
        conn_url,
        || nats_connect(conn_url),
        |client| Ok(client.clone()),
    )
}

fn nats_connect(conn_url: &str) -> std::result::Result<async_nats::Client, String> {
    let mut options = async_nats::ConnectOptions::new()
        .connection_timeout(Duration::from_secs(10))
        .event_callback(|event| async move {
            // a subscriber that cannot keep up: its buffer is full and the message is dropped
            if let async_nats::Event::SlowConsumer(_) = event {
                static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let dropped = DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if is_power_of_ten(dropped) {
                    eprintln_ignore!(
                        "zawk: warning: NATS messages dropped ({} so far): the program cannot keep up with the subject",
                        dropped
                    );
                }
            }
        });
    // async_nats ignores the userinfo of the server URL: pass `user:password@` / `token@` explicitly
    if let Ok(url) = Url::parse(conn_url) {
        let decode = |s: &str| {
            urlencoding::decode(s)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| s.to_string())
        };
        if !url.username().is_empty() {
            options = match url.password() {
                Some(password) => {
                    options.user_and_password(decode(url.username()), decode(password))
                }
                None => options.token(decode(url.username())),
            };
        }
    }
    NATS_RUNTIME
        .block_on(options.connect(conn_url))
        .map_err(|e| format!("failed to connect to {}: {}", redact_url(conn_url), e))
}

/// How long `publish` waits for the metadata of a Kafka topic, e.g. when the broker cannot be reached.
const KAFKA_MAX_BLOCK_MS: &str = "10000";

type KafkaStringProducer = KafkaProducer<String, String>;

static KAFKA_PRODUCERS: LazyLock<Mutex<HashMap<String, Arc<KafkaStringProducer>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The pooled Kafka producer of `bootstrap_servers` (`host:port`), created if needed.
fn kafka_producer(
    bootstrap_servers: &str,
) -> std::result::Result<Arc<KafkaStringProducer>, String> {
    // The lock is not held while the producer is created (which may block up to `max.block.ms`),
    // so that a slow broker does not hold back the publishing of other threads.
    let cached = KAFKA_PRODUCERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(bootstrap_servers)
        .cloned();
    if let Some(producer) = cached {
        return Ok(producer);
    }
    let props = HashMap::from([
        (
            ProducerConfig::BOOTSTRAP_SERVERS_CONFIG.to_string(),
            bootstrap_servers.to_string(),
        ),
        (ProducerConfig::ACKS_CONFIG.to_string(), "all".to_string()),
        // `publish` waits for each ack: there is no batch to wait for
        (
            ProducerConfig::LINGER_MS_CONFIG.to_string(),
            "0".to_string(),
        ),
        (
            ProducerConfig::MAX_BLOCK_MS_CONFIG.to_string(),
            KAFKA_MAX_BLOCK_MS.to_string(),
        ),
    ]);
    // the producer starts its sender task on the current runtime
    let producer = KAFKA_RUNTIME.block_on(async {
        let config = ProducerConfig::new(&props).map_err(|e| e.to_string())?;
        KafkaProducer::new(config, StringSerializer::new(), StringSerializer::new())
            .map_err(|e| e.to_string())
    })?;
    // another thread may have created one meanwhile: keep the first
    let producer = KAFKA_PRODUCERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(bootstrap_servers.to_string())
        .or_insert_with(|| Arc::new(producer))
        .clone();
    Ok(producer)
}

/// The topic (or NATS subject) in the path of a message broker URL, percent-decoded: `>` and spaces can
/// only be written encoded. It is empty if the URL has no path.
pub(crate) fn url_topic(url: &Url) -> std::result::Result<String, String> {
    let path = url.path().strip_prefix('/').unwrap_or(url.path());
    urlencoding::decode(path)
        .map(|topic| topic.into_owned())
        .map_err(|e| format!("invalid topic in {:?}: {}", redact_url(url.as_str()), e))
}

/// Idle MQTT connections, with the time of their last publish.
static MQTT_CONNECTIONS: LazyLock<ConnPool<(MqttClient, std::time::Instant)>> =
    LazyLock::new(ConnPool::new);

/// Key of a URL in `MQTT_CONNECTIONS`: one connection per broker (scheme://userinfo@host:port) and
/// protocol options (query), shared by all topics.
fn mqtt_pool_key(url: &Url) -> String {
    match url.query() {
        Some(query) => format!("{}?{}", &url[..url::Position::BeforePath], query),
        None => url[..url::Position::BeforePath].to_string(),
    }
}

/// An idle connection to publish on, unless it has been idle for too long. Nothing drives the event
/// loop between two calls of `publish`, so no PINGREQ is sent and the broker closes the connection
/// after 1.5 times the keep-alive. Writing to such a connection usually still succeeds (the error only
/// shows up later), and QoS 0 has no acknowledgement: the message would be lost without any error.
/// Such a connection is dropped here, and the caller connects again.
fn mqtt_take_fresh(key: &str) -> Option<MqttClient> {
    while let Some((cli, last_used)) = MQTT_CONNECTIONS.take(key) {
        if last_used.elapsed() < MQTT_MAX_IDLE {
            return Some(cli);
        }
    }
    None
}

/// Publish `body` to a NATS, Kafka or MQTT topic, or show it as a desktop notification. Failures are
/// reported as warnings.
pub(crate) fn publish(namespace: &str, body: &str) {
    if let Err(msg) = try_publish(namespace, body) {
        stdlib_warning("publish", msg);
    }
}

fn try_publish(namespace: &str, body: &str) -> std::result::Result<(), String> {
    // an unknown scheme or a malformed URL is an error: never fall back to another transport
    let scheme = match namespace.split_once("://") {
        Some((scheme, _)) => scheme.to_ascii_lowercase(),
        None => {
            return Err(format!(
                "invalid URL {:?}, expected nats://, nats+tls://, kafka://, mqtt://, mqtts:// or desktop://",
                redact_url(namespace),
            ));
        }
    };
    if scheme == "nats" || scheme == "nats+tls" {
        let url = Url::parse(namespace)
            .map_err(|e| format!("invalid URL {:?}: {}", redact_url(namespace), e))?;
        if url.host().is_none() {
            return Err(format!("missing host in {:?}", redact_url(namespace)));
        }
        let topic = url_topic(&url)?;
        // keep the userinfo (user:password@ / token@) and let async_nats default the port, same as `kv_*`
        let conn_url = url[..url::Position::BeforePath].replacen("nats+tls://", "tls://", 1);
        let client = nats_client(&conn_url)?;
        // publish only queues the message: flush so it is not lost when the script exits right after
        nats_block_on(async {
            client
                .publish(topic, body.to_string().into())
                .await
                .map_err(|e| format!("failed to publish: {}", e))?;
            client
                .flush()
                .await
                .map_err(|e| format!("failed to flush: {}", e))
        })
    } else if scheme == "mqtt" || scheme == "mqtts" {
        let url = Url::parse(namespace)
            .map_err(|e| format!("invalid URL {:?}: {}", redact_url(namespace), e))?;
        let topic = url_topic(&url)?;
        if topic.is_empty() {
            return Err(format!("missing topic in {:?}", redact_url(namespace)));
        }
        let key = mqtt_pool_key(&url);
        let (mut cli, reused) = match mqtt_take_fresh(&key) {
            Some(cli) => (cli, true),
            None => (mqtt_connect(&url)?, false),
        };
        let mut result = cli.publish(&topic, body);
        if result.is_err() && reused {
            // the pooled connection may have been dropped by the broker meanwhile: reconnect once.
            // No duplicate: `publish` succeeds as soon as rumqttc reports `Outgoing::Publish`, which
            // it does only once the packet is written and flushed; an error before that (read, write
            // or flush failure, timeout) means the packet did not fully reach the socket.
            cli = mqtt_connect(&url)?;
            result = cli.publish(&topic, body);
        }
        if result.is_ok() {
            MQTT_CONNECTIONS.put(&key, (cli, std::time::Instant::now()));
        }
        result
    } else if scheme == "kafka" {
        let url = Url::parse(namespace)
            .map_err(|e| format!("invalid URL {:?}: {}", redact_url(namespace), e))?;
        let (bootstrap_servers, topic) = kafka::endpoint(&url, namespace)?;
        let key = kafka::publish_key(&url, namespace)?;
        let producer = kafka_producer(&bootstrap_servers)?;
        // send only queues the record: wait for the ack so it is not lost when the script exits right after
        KAFKA_RUNTIME.block_on(async {
            let record = ProducerRecord::with_key(topic, key, Some(body.to_string()));
            let delivery = producer
                .send(record)
                .await
                .map_err(|e| format!("failed to publish: {}", e))?;
            delivery
                .get()
                .await
                .map(drop)
                .map_err(|e| format!("failed to publish: {}", e))
        })
    } else if scheme == "desktop" {
        // desktop://title: the title is shown in the notification center, so mask any secret in it
        let redacted = redact_url(namespace);
        let title = redacted.split_once("://").map_or("", |(_, title)| title);
        show_desktop_notification(if title.is_empty() { "zawk" } else { title }, body)
    } else {
        Err(format!(
            "unsupported scheme {:?}, expected nats://, nats+tls://, kafka://, mqtt://, mqtts:// or desktop://",
            scheme,
        ))
    }
}

/// Show a desktop notification. On macOS it runs `osascript` instead of linking AppKit (via notify-rust),
/// which would slow down every zawk startup; title and body are passed as arguments, not spliced into the script.
#[cfg(target_os = "macos")]
fn show_desktop_notification(title: &str, body: &str) -> std::result::Result<(), String> {
    let output = std::process::Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            title,
            body,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("failed to show notification: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "failed to show notification: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(not(target_os = "macos"))]
fn show_desktop_notification(title: &str, body: &str) -> std::result::Result<(), String> {
    notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .show()
        .map(drop)
        .map_err(|e| format!("failed to show notification: {}", e))
}

/// Timeout to connect to the broker and flush a published message.
const MQTT_TIMEOUT: Duration = Duration::from_secs(10);

/// Keep-alive sent to the broker, which closes a connection silent for 1.5 times as long.
const MQTT_KEEP_ALIVE: Duration = Duration::from_secs(60);

/// A pooled connection idle for longer is not used again, see `mqtt_take_fresh`. Half of the keep-alive:
/// far below the time the broker waits, even if it shortens the keep-alive (MQTT 5 server keep-alive).
const MQTT_MAX_IDLE: Duration = Duration::from_secs(30);

/// MQTT client with its (synchronously driven) event loop. MQTT 3.1/3.1.1 use the v4 protocol, otherwise v5.
enum MqttClient {
    // The connections are boxed: they are large (about 1KB), and differ in size between versions.
    V4(rumqttc::Client, Box<rumqttc::Connection>),
    V5(rumqttc::v5::Client, Box<rumqttc::v5::Connection>),
}

impl MqttClient {
    /// Publish `body` with QoS 0, then drive the event loop (connecting if needed) until the message is
    /// written to the network, so it is not lost when the script exits right after.
    fn publish(&mut self, topic: &str, body: &str) -> std::result::Result<(), String> {
        macro_rules! publish_and_flush {
            ($client:expr, $conn:expr, $qos:expr, $event:path, $payload:expr) => {{
                $client
                    .publish(topic, $qos, false, $payload)
                    .map_err(|e| format!("failed to publish: {}", e))?;
                let deadline = std::time::Instant::now() + MQTT_TIMEOUT;
                loop {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    match $conn.recv_timeout(remaining) {
                        Ok(Ok($event(rumqttc::Outgoing::Publish(_)))) => return Ok(()),
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => return Err(format!("MQTT connection error: {}", e)),
                        Err(_) => return Err("timed out publishing MQTT message".to_string()),
                    }
                }
            }};
        }
        match self {
            MqttClient::V4(client, conn) => {
                publish_and_flush!(
                    client,
                    conn,
                    rumqttc::QoS::AtMostOnce,
                    rumqttc::Event::Outgoing,
                    body.as_bytes().to_vec()
                )
            }
            MqttClient::V5(client, conn) => {
                publish_and_flush!(
                    client,
                    conn,
                    rumqttc::v5::mqttbytes::QoS::AtMostOnce,
                    rumqttc::v5::Event::Outgoing,
                    body.to_string()
                )
            }
        }
    }
}

fn mqtt_connect(url: &Url) -> std::result::Result<MqttClient, String> {
    let tls = url.scheme() == "mqtts";
    let host = match url
        .host()
        .ok_or_else(|| format!("missing host in {:?}", redact_url(url.as_str())))?
    {
        url::Host::Domain(domain) => domain.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    let port = url.port().unwrap_or(if tls { 8883 } else { 1883 });
    // MQTT 3.1.1 limits client ids to 23 characters
    let client_id = format!("zawk-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
    // username + password, or a token (JWT style) as the password only; userinfo is percent-encoded in the URL
    let decode = |s: &str| {
        urlencoding::decode(s)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| s.to_string())
    };
    let user_name = url.username();
    let credentials = if user_name.is_empty() {
        None
    } else if let Some(password) = url.password() {
        Some((decode(user_name), decode(password)))
    } else {
        Some((String::new(), decode(user_name)))
    };
    let is_v5 = !url
        .query_pairs()
        .any(|(key, version)| key == "version" && version.contains("3.1"));
    let transport = if tls {
        rumqttc::Transport::tls_with_config(crate::runtime::tls::client_config()?.into())
    } else {
        rumqttc::Transport::tcp()
    };
    let keep_alive = MQTT_KEEP_ALIVE;
    if is_v5 {
        let mut options = rumqttc::v5::MqttOptions::new(client_id, host, port);
        options
            .set_keep_alive(keep_alive)
            .set_clean_start(true)
            .set_transport(transport);
        if let Some((user_name, password)) = credentials {
            options.set_credentials(user_name, password);
        }
        let (client, conn) = rumqttc::v5::Client::new(options, 10);
        Ok(MqttClient::V5(client, Box::new(conn)))
    } else {
        let mut options = rumqttc::MqttOptions::new(client_id, host, port);
        options
            .set_keep_alive(keep_alive)
            .set_clean_session(true)
            .set_transport(transport);
        if let Some((user_name, password)) = credentials {
            options.set_credentials(user_name, password);
        }
        let (client, conn) = rumqttc::Client::new(options, 10);
        Ok(MqttClient::V4(client, Box::new(conn)))
    }
}

#[derive(Debug, Serialize)]
struct MailerSendRequest {
    from: MailAddress,
    to: Vec<MailAddress>,
    subject: String,
    text: String,
}

#[derive(Debug, Serialize)]
struct MailAddress {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub email: String,
}

impl MailAddress {
    pub fn new(email: &str) -> Self {
        MailAddress {
            name: None,
            email: email.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ResendRequest {
    from: String,
    to: Vec<String>,
    subject: String,
    text: String,
}

/// Send a mail. The transport is the SMTP server `smtp_url` when given, then the `SMTP_URL`,
/// `MLSN_API_KEY` (MailerSend) or `RESEND_API_KEY` (Resend) environment variable. Failures are
/// reported as warnings.
pub fn send_mail(from: &str, to: &str, subject: &str, text: &str, smtp_url: &str) {
    if let Err(msg) = try_send_mail(from, to, subject, text, smtp_url) {
        stdlib_warning("send_mail", msg);
    }
}

fn try_send_mail(
    from: &str,
    to: &str,
    subject: &str,
    text: &str,
    smtp_url: &str,
) -> std::result::Result<(), String> {
    let smtp_url = if smtp_url.is_empty() {
        env::var("SMTP_URL").unwrap_or_default()
    } else {
        smtp_url.to_owned()
    };
    let (api_url, api_key) = if !smtp_url.is_empty() {
        (smtp_url, String::new())
    } else if let Ok(api_key) = env::var("MLSN_API_KEY") {
        ("https://api.mailersend.com/v1/email".to_owned(), api_key)
    } else if let Ok(api_key) = env::var("RESEND_API_KEY") {
        ("https://api.resend.com/emails".to_owned(), api_key)
    } else {
        return Err(
            "no mail transport: pass smtp_url or set SMTP_URL, MLSN_API_KEY or RESEND_API_KEY"
                .to_owned(),
        );
    };
    if env::var("DRY_RUN").is_ok() {
        println_ignore!("====DRY_RUN MODE====");
        // Do not print SMTP credentials: smtps://user:password@host:465
        println_ignore!("API URL: {}", redact_url(&api_url));
        return Ok(());
    }
    if api_url.starts_with("smtp://") || api_url.starts_with("smtps://") {
        return try_smtp_send(&api_url, from, to, subject, text);
    }
    let mut builder = HTTP_CLIENT
        .post(&api_url)
        .header("Authorization", format!("Bearer {}", api_key));
    if api_url.starts_with("https://api.resend.com") {
        let receivers: Vec<String> = to.split(',').map(|s| s.trim().to_string()).collect();
        let req = ResendRequest {
            from: from.to_string(),
            to: receivers,
            subject: subject.to_string(),
            text: text.to_string(),
        };
        builder = builder.json(&req);
    } else {
        let receivers = to
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|email| MailAddress::new(email.trim()))
            .collect();
        let req = MailerSendRequest {
            from: MailAddress::new(from),
            to: receivers,
            subject: subject.to_string(),
            text: text.to_string(),
        };
        builder = builder.json(&req);
    }
    let resp = builder
        .send()
        .map_err(|e| format!("failed to send mail via {}: {}", redact_url(&api_url), e))?;
    let status = resp.status();
    if !status.is_success() {
        let body = read_text(resp)
            .unwrap_or_else(|e| format!("(failed to read response body: {})", body_error(&e)));
        return Err(format!(
            "failed to send mail via {}: HTTP {} {}",
            redact_url(&api_url),
            status,
            body
        ));
    }
    Ok(())
}

fn try_smtp_send(
    url: &str,
    from: &str,
    to: &str,
    subject: &str,
    text: &str,
) -> std::result::Result<(), String> {
    let address = |text: &str| {
        text.trim()
            .parse::<lettre::message::Mailbox>()
            .map_err(|e| format!("invalid mail address {:?}: {}", text, e))
    };
    let mut builder = lettre::Message::builder()
        .from(address(from)?)
        .subject(subject);
    for email_address in to.split(",") {
        if email_address.contains('@') {
            builder = builder.to(address(email_address.trim())?);
        }
    }
    let email = builder
        .header(lettre::message::header::ContentType::TEXT_PLAIN)
        .body(String::from(text))
        .map_err(|e| e.to_string())?;
    let mailer = lettre::SmtpTransport::from_url(url)
        .map_err(|e| format!("invalid SMTP URL: {}", e))?
        .build();
    mailer
        .send(&email)
        .map(drop)
        .map_err(|e| format!("failed to send mail: {}", e))
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use local_ip_address::local_ip;

    #[test]
    fn test_guess_body_content_type() {
        assert_eq!(guess_body_content_type(b"{\"a\":1}"), "application/json");
        assert_eq!(guess_body_content_type(b"\n  [1, 2]\r\n"), "application/json");
        assert_eq!(guess_body_content_type(b"{"), "text/plain");
        assert_eq!(guess_body_content_type(b"name=zawk"), "text/plain");
        // GBK bytes for "中文" stay as they are and are not taken as JSON
        assert_eq!(guess_body_content_type(&[0xd6, 0xd0, 0xce, 0xc4]), "text/plain");
    }

    #[test]
    fn test_merge_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            "set-cookie",
            "a=1; Expires=Wed, 21 Oct 2026 07:28:00 GMT"
                .parse()
                .unwrap(),
        );
        headers.append("set-cookie", "b=2".parse().unwrap());
        headers.append("vary", "Accept".parse().unwrap());
        headers.append("vary", "Origin".parse().unwrap());
        headers.append("content-type", "text/plain".parse().unwrap());
        let merged: HashMap<String, String> = merge_headers(&headers).into_iter().collect();
        assert_eq!(
            merged["set-cookie"],
            "a=1; Expires=Wed, 21 Oct 2026 07:28:00 GMT\nb=2"
        );
        assert_eq!(merged["vary"], "Accept, Origin");
        assert_eq!(merged["content-type"], "text/plain");
    }

    #[test]
    fn test_url_topic() {
        let topic = |url: &str| url_topic(&Url::parse(url).unwrap());
        for scheme in ["nats", "kafka", "mqtt"] {
            assert_eq!(topic(&format!("{scheme}://h/a%20b")).unwrap(), "a b");
            assert_eq!(topic(&format!("{scheme}://h/a/b%2Ec")).unwrap(), "a/b.c");
            assert_eq!(topic(&format!("{scheme}://h")).unwrap(), "");
            assert!(
                topic(&format!("{scheme}://u:s3cret@h/%FF")).is_err_and(|e| !e.contains("s3cret"))
            );
        }
    }

    #[test]
    fn test_redact_url() {
        assert_eq!(
            redact_url("redis://user:s3cret@127.0.0.1:1/h"),
            "redis://user:***@127.0.0.1:1/h"
        );
        assert_eq!(
            redact_url("redis://:s3cret@127.0.0.1"),
            "redis://:***@127.0.0.1"
        );
        assert_eq!(
            redact_url("nats://token@127.0.0.1:4222"),
            "nats://***@127.0.0.1:4222"
        );
        assert_eq!(
            redact_url("smtps://u%40x.com:p@ss@smtp.x.com:465"),
            "smtps://u%40x.com:***@smtp.x.com:465"
        );
        assert_eq!(
            redact_url("http://127.0.0.1/a@b?x=@"),
            "http://127.0.0.1/a@b?x=@"
        );
        assert_eq!(redact_url("127.0.0.1:4222"), "127.0.0.1:4222");
        // raw passwords with reserved characters
        assert_eq!(
            redact_url("mysql://root:p/ss@127.0.0.1:3306/test#people"),
            "mysql://root:***@127.0.0.1:3306/test#people"
        );
        assert_eq!(
            redact_url("mysql://root:p?ss@127.0.0.1:3306/test#people"),
            "mysql://root:***@127.0.0.1:3306/test#people"
        );
        assert_eq!(
            redact_url("mysql://root:p#ss@127.0.0.1:3306/test#people"),
            "mysql://root:***@127.0.0.1:3306/test#people"
        );
        assert_eq!(
            redact_url("redis://u:a/b?c#d@e@h:6379/0"),
            "redis://u:***@h:6379/0"
        );
        assert_eq!(
            redact_url("mysql://u:p#w@h/db#select * from t where e = 'a@b'"),
            "mysql://u:***@h/db#select * from t where e = 'a@b'"
        );
        assert_eq!(
            redact_url("postgres://u:p/w@h/db?password=x#t"),
            "postgres://u:***@h/db?password=***#t"
        );
        // an `@` in a path or a query is not a userinfo
        assert_eq!(
            redact_url("https://registry.npmjs.org/@types/node"),
            "https://registry.npmjs.org/@types/node"
        );
        assert_eq!(
            redact_url("http://h/x?email=a@b.com"),
            "http://h/x?email=a@b.com"
        );
        assert_eq!(
            redact_url("postgres://127.0.0.1:1/db?user=u&password=secret#people"),
            "postgres://127.0.0.1:1/db?user=u&password=***#people"
        );
        assert_eq!(
            redact_url("postgres://u:p@h/db?sslmode=disable&PWD=x&token=t&secret=#t"),
            "postgres://u:***@h/db?sslmode=disable&PWD=***&token=***&secret=#t"
        );
        assert_eq!(
            redact_url("http://h/x?passwords=a&key=b"),
            "http://h/x?passwords=a&key=b"
        );
        assert_eq!(
            redact_url("mysql://root:123456@127.0.0.1:3306/test#people"),
            "mysql://root:***@127.0.0.1:3306/test#people"
        );
        assert_eq!(
            redact_url("sqlite://./a.db#select * from t where e = 'a@b' and q = '?password=1'"),
            "sqlite://./a.db#select * from t where e = 'a@b' and q = '?password=1'"
        );
    }

    #[test]
    fn test_local_ip() {
        let my_local_ip = local_ip().unwrap();
        println!("This is my local IP address: {:?}", my_local_ip);
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_get() {
        let url = "http://127.0.0.1:18080/ip";
        let headers: StrMap<Str> = StrMap::default();
        let resp = http_get(url, &headers);
        println!("{}", resp.get(&Str::from("text")));
    }

    /// Serves one HTTP response with the given `Content-Type` and body on a local port, returning its URL.
    fn serve_once(content_type: &'static str, body: &'static [u8]) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                content_type,
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });
        format!("http://{}/", addr)
    }

    #[test]
    fn test_http_get_charset() {
        let headers: StrMap<Str> = StrMap::default();
        // "中文" in GBK
        let url = serve_once("text/html; charset=gbk", &[0xD6, 0xD0, 0xCE, 0xC4]);
        let resp = http_get(&url, &headers);
        assert_eq!(resp.get(&Str::from("status")), Str::from("200"));
        assert_eq!(resp.get(&Str::from("text")), Str::from("中文"));
        // "café" in ISO-8859-1
        let url = serve_once("text/plain; charset=iso-8859-1", b"caf\xE9");
        let resp = http_get(&url, &headers);
        assert_eq!(resp.get(&Str::from("text")), Str::from("café"));
        // no charset: UTF-8
        let url = serve_once("text/plain", "中文".as_bytes());
        let resp = http_get(&url, &headers);
        assert_eq!(resp.get(&Str::from("text")), Str::from("中文"));
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_post() {
        let url = "http://127.0.0.1:18080/post";
        let headers: StrMap<Str> = StrMap::default();
        let body = Str::from(r#"{"status": "ok"}"#);
        let resp = http_post(url, &headers, &body);
        println!("{}", resp.get(&Str::from("text")));
    }

    #[test]
    fn test_publish_unknown_scheme() {
        assert!(
            try_publish("redis://127.0.0.1:6379/x", "hello")
                .unwrap_err()
                .contains("unsupported scheme \"redis\"")
        );
        assert!(
            try_publish("nats//typo", "hello")
                .unwrap_err()
                .contains("invalid URL")
        );
        assert!(
            try_publish("notification", "hello")
                .unwrap_err()
                .contains("invalid URL")
        );
        let err = try_publish("ftp://user:secret@host/x", "hello").unwrap_err();
        assert!(!err.contains("secret"));
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_publish_nats() {
        let url = "nats://127.0.0.1:14222/topic1";
        publish(url, "Hello World!");
    }

    /// A server that accepts one connection, answers until the first message, then goes away for good.
    fn nats_server_closing_after_first_message() -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            stream
                .write_all(b"INFO {\"server_id\":\"mock\",\"server_name\":\"mock\",\"version\":\"2.10.0\",\"proto\":1,\"host\":\"127.0.0.1\",\"port\":4222,\"headers\":true,\"max_payload\":1048576}\r\n")
                .unwrap();
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = stream.read(&mut buf) {
                let request = String::from_utf8_lossy(&buf[..n]);
                if request.contains("PING") {
                    stream.write_all(b"PONG\r\n").unwrap();
                }
                if request.contains("PUB ") {
                    break;
                }
            }
        });
        port
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_publish_nats_times_out_when_server_is_gone() {
        let url = format!(
            "nats://127.0.0.1:{}/topic1",
            nats_server_closing_after_first_message()
        );
        try_publish(&url, "first").unwrap();
        // let the client see the closed connection: it now reconnects forever
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            try_publish(&url, "second")
                .unwrap_err()
                .contains("timed out")
        );
    }

    /// Serves one response whose body is `lines` lines sent `gap` apart.
    fn trickle_server(lines: usize, gap: Duration) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                lines * 5
            );
            let _ = stream.write_all(head.as_bytes());
            for i in 0..lines {
                std::thread::sleep(gap);
                let _ = stream.write_all(format!("{:04}\n", i).as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{}/", port)
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_slow_body_outlives_read_timeout() {
        // 8 lines 250ms apart: the transfer takes ~2s, twice the read timeout, but no single wait
        // reaches it, so the whole body arrives
        let client = http_client(Duration::from_secs(1));
        let url = trickle_server(8, Duration::from_millis(250));
        let body = read_text(client.get(&url).send().unwrap()).unwrap();
        assert_eq!(body.lines().count(), 8, "{body:?}");
    }

    /// Serves one response with a `body_len`-byte body; `Content-Length` is sent only when
    /// `with_length`, else the body ends with the connection.
    fn sized_server(body_len: usize, with_length: bool) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let length = if with_length {
                format!("Content-Length: {}\r\n", body_len)
            } else {
                String::new()
            };
            let head = format!("HTTP/1.1 200 OK\r\n{}Connection: close\r\n\r\n", length);
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&vec![b'x'; body_len]);
        });
        format!("http://127.0.0.1:{}/", port)
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_body_size_limit() {
        let client = http_client(Duration::from_secs(5));
        for with_length in [true, false] {
            // exactly at the limit: read whole
            let resp = client.get(sized_server(100, with_length)).send().unwrap();
            assert_eq!(read_body_limited(resp, 100).unwrap().len(), 100);
            // one byte over: an error naming the limit
            let resp = client.get(sized_server(101, with_length)).send().unwrap();
            let err = read_body_limited(resp, 100).unwrap_err();
            assert!(body_error(&err).contains("exceeds 100 bytes"), "{}", body_error(&err));
        }
    }

    /// Serves one response with `body` sent as is under `Content-Encoding: coding`; the request
    /// head is sent back on the channel.
    fn encoded_server(
        coding: &'static str,
        body: Vec<u8>,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (head_tx, head_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = head_tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Encoding: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                coding,
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        });
        (format!("http://127.0.0.1:{}/", port), head_rx)
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_gzip_body_is_decompressed() {
        let client = http_client(Duration::from_secs(5));
        let text = "hello, 世界\n".repeat(50);
        // the client asks for compressed bodies by itself
        let (url, head) = encoded_server("gzip", gzip(text.as_bytes()));
        let resp = client.get(&url).send().unwrap();
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
        assert_eq!(read_text(resp).unwrap(), text);
        let head = head.recv().unwrap().to_ascii_lowercase();
        assert!(head.contains("accept-encoding:") && head.contains("gzip"), "{head}");
        // and decompresses them when the script sets Accept-Encoding itself
        let (url, _) = encoded_server("gzip", gzip(text.as_bytes()));
        let resp = client
            .get(&url)
            .header("Accept-Encoding", "gzip")
            .send()
            .unwrap();
        assert_eq!(read_text(resp).unwrap(), text);
    }

    #[test]
    fn test_strip_unsupported_codings() {
        assert_eq!(
            strip_unsupported_codings("gzip, deflate, br").as_deref(),
            Some("gzip, deflate")
        );
        assert_eq!(
            strip_unsupported_codings("br;q=1.0, gzip;q=0.8, *;q=0.1").as_deref(),
            Some("gzip;q=0.8, *;q=0.1")
        );
        assert_eq!(strip_unsupported_codings("BR").as_deref(), None);
        assert_eq!(strip_unsupported_codings(" br , ").as_deref(), None);
        assert_eq!(strip_unsupported_codings("zstd").as_deref(), Some("zstd"));
        // a coding that only starts with `br` is kept
        assert_eq!(strip_unsupported_codings("brx").as_deref(), Some("brx"));
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_accept_encoding_br_is_removed() {
        let client = http_client(Duration::from_secs(5));
        let text = "hello, 世界\n".repeat(50);
        // `gzip, deflate, br` from the script is sent without `br`, and gzip is decompressed
        let headers: StrMap<Str> = StrMap::default();
        headers.insert(Str::from("Accept-Encoding"), Str::from("gzip, deflate, br"));
        let request_headers = convert_to_http_headers(&headers);
        assert_eq!(request_headers.get(ACCEPT_ENCODING).unwrap(), "gzip, deflate");
        let (url, head) = encoded_server("gzip", gzip(text.as_bytes()));
        let resp = client.get(&url).headers(request_headers).send().unwrap();
        assert_eq!(read_text(resp).unwrap(), text);
        let head = head.recv().unwrap().to_ascii_lowercase();
        assert!(head.contains("accept-encoding: gzip, deflate\r\n"), "{head}");
        // `br` alone drops the header: reqwest sends its own, without `br`
        let headers: StrMap<Str> = StrMap::default();
        headers.insert(Str::from("accept-encoding"), Str::from("br"));
        let request_headers = convert_to_http_headers(&headers);
        assert!(request_headers.get(ACCEPT_ENCODING).is_none());
        let (url, head) = encoded_server("gzip", gzip(text.as_bytes()));
        let resp = client.get(&url).headers(request_headers).send().unwrap();
        assert_eq!(read_text(resp).unwrap(), text);
        let head = head.recv().unwrap().to_ascii_lowercase();
        let line = head
            .lines()
            .find(|line| line.starts_with("accept-encoding:"))
            .unwrap_or_default()
            .to_string();
        assert!(line.contains("gzip") && !line.contains("br"), "{head}");
        // a br body (a server that ignores Accept-Encoding) is an error, not bytes read as text
        let (url, _) = encoded_server("br", vec![0x0b, 0x02, 0x80]);
        let resp = client.get(&url).send().unwrap();
        let err = read_text(resp).unwrap_err();
        assert!(body_error(&err).contains("unsupported Content-Encoding"));
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_unsupported_encoding_is_error() {
        let client = http_client(Duration::from_secs(5));
        let (url, _) = encoded_server("compress", vec![0x1f, 0x9d, 0x90, 0x00]);
        let resp = client.get(&url).send().unwrap();
        let err = read_text(resp).unwrap_err();
        assert!(
            body_error(&err).contains("unsupported Content-Encoding"),
            "{}",
            body_error(&err)
        );
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_http_stalled_body_times_out() {
        let client = http_client(Duration::from_millis(500));
        let url = trickle_server(2, Duration::from_secs(3));
        let start = std::time::Instant::now();
        let resp = client.get(&url).send().unwrap();
        let err = read_text(resp).unwrap_err();
        assert!(body_error(&err).contains("timed out"), "{}", body_error(&err));
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }

    /// A server that accepts connections and never answers, so that a client waits for its timeout.
    /// Sends one message on the channel for each connection accepted.
    fn silent_server() -> (u16, std::sync::mpsc::Receiver<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut streams = Vec::new();
            while let Ok((stream, _)) = listener.accept() {
                streams.push(stream);
                let _ = accepted_tx.send(());
            }
        });
        (port, accepted_rx)
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_nats_connect_does_not_block_other_urls() {
        let (silent_port, accepted) = silent_server();
        std::thread::spawn(move || nats_client(&format!("nats://127.0.0.1:{}", silent_port)));
        accepted.recv_timeout(Duration::from_secs(5)).unwrap();
        // the connection above is still waiting for the server: this one must not wait for it
        let url = format!(
            "nats://127.0.0.1:{}",
            nats_server_closing_after_first_message()
        );
        let start = std::time::Instant::now();
        nats_client(&url).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    /// An MQTT 3.1.1 broker that accepts connections and takes any message.
    fn mqtt_broker() -> u16 {
        mqtt_broker_counting().0
    }

    /// Same as `mqtt_broker`, with the number of connections accepted so far.
    fn mqtt_broker_counting() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                accepted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let mut connected = false;
                    while let Ok(1..) = stream.read(&mut buf) {
                        if !connected {
                            connected = true;
                            // CONNACK: session not present, connection accepted
                            stream.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap();
                        }
                    }
                });
            }
        });
        (port, connections)
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_mqtt_publish_reconnects_after_idle() {
        use std::sync::atomic::Ordering;
        let (port, connections) = mqtt_broker_counting();
        let url = format!("mqtt://127.0.0.1:{}/t?version=3.1.1", port);
        let key = mqtt_pool_key(&Url::parse(&url).unwrap());
        try_publish(&url, "first").unwrap();
        // used again right away: same connection
        try_publish(&url, "second").unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        // make the pooled connection look idle for longer than the limit
        let (cli, last_used) = MQTT_CONNECTIONS.take(&key).unwrap();
        let Some(long_ago) = last_used.checked_sub(MQTT_MAX_IDLE + Duration::from_secs(1)) else {
            return; // the clock started less than MQTT_MAX_IDLE ago
        };
        MQTT_CONNECTIONS.put(&key, (cli, long_ago));
        // the broker may have closed it: not used again, a new connection is made
        try_publish(&url, "third").unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        // and the stale one is gone, only the new one is pooled
        assert!(MQTT_CONNECTIONS.take(&key).is_some());
        assert!(MQTT_CONNECTIONS.take(&key).is_none());
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_mqtt_publish_does_not_block_other_urls() {
        let (silent_port, accepted) = silent_server();
        let silent = format!("mqtt://127.0.0.1:{}/t?version=3.1.1", silent_port);
        std::thread::spawn(move || try_publish(&silent, "lost"));
        accepted.recv_timeout(Duration::from_secs(5)).unwrap();
        // the publish above is still waiting for the broker: this one must not wait for it
        let url = format!("mqtt://127.0.0.1:{}/t?version=3.1.1", mqtt_broker());
        let start = std::time::Instant::now();
        try_publish(&url, "hello").unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        // the connection went back to the pool, and is used again
        try_publish(&url, "hello again").unwrap();
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_publish_mqtt() {
        let url = "mqtt://127.0.0.1:1883/topic1";
        publish(url, "Hello World!");
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_send_email() {
        dotenvy::dotenv().ok();
        let from = "support@trial-3zxk54v3ykzgjy6v.mlsender.net";
        let to = "linux_china@hotmail.com";
        let subject = "demo.csv processed successfully by zawk";
        let text = "rows: 180, total: 1000";
        send_mail(from, to, subject, text, "");
    }

    #[test]
    #[cfg(feature = "network-tests")]
    fn test_send_smtp() {
        dotenvy::dotenv().ok();
        let smtp_url = env::var("SMTP_URL").unwrap();
        println!("SMTP_URL: {}", smtp_url);
        let from = "libing.chen@example";
        let to = "linux_china@example.com";
        let subject = "demo.csv processed successfully by zawk";
        let text = "rows: 180, total: 1000";
        send_mail(from, to, subject, text, &smtp_url);
    }
}
