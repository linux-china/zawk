use crate::runtime::{SharedMap, Str, StrMap, stdlib_warning};
use aes::cipher::consts::U12;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode_header};
use serde_json::{Number, Value};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Cursor};
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

type HmacSha256 = Hmac<Sha256>;
type HmacSha384 = Hmac<Sha384>;
type HmacSha512 = Hmac<Sha512>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128Enc>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256Enc>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128Dec>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256Dec>;

/// `row_hash(c1, c2, ...)`: a stable xxh64 hash (seed 0) of the columns, for deduplication and
/// change detection. Each column is hashed as its text (numbers as they print), preceded by its
/// length in bytes (8 bytes, little endian), so the boundaries between columns count: `("ab", "c")`
/// and `("a", "bc")` differ, and so do `("", "x")` and `("x", "")`. The 64 bits of the hash are
/// returned as a signed integer, so it may be negative.
pub fn row_hash(cols: &[&Str]) -> crate::runtime::Int {
    let mut hasher = xxhash_rust::xxh64::Xxh64::new(0);
    for col in cols {
        col.with_bytes(|bs| row_hash_update(&mut hasher, bs));
    }
    hasher.digest() as crate::runtime::Int
}

fn row_hash_update(hasher: &mut xxhash_rust::xxh64::Xxh64, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Message Digest with md5, sha256, sha384, sha512, blake3, crc32, adler32, murmur3, xxh32, xxh64 and bcrypt.
/// Algorithm names are case-insensitive (`sha256`, `SHA-256`).
/// Returns an empty string (with a warning) for an unsupported algorithm.
pub fn digest(algorithm: &str, text: &[u8]) -> String {
    match algorithm.to_ascii_lowercase().as_str() {
        "md5" | "md-5" => format!("{:x}", md5::compute(text)),
        "adler32" => adler::adler32(BufReader::new(text)).unwrap().to_string(),
        "crc32" => crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC)
            .checksum(text)
            .to_string(),
        "blake3" => blake3::hash(text).to_string(),
        "sha256" | "sha-256" => hex::encode(Sha256::digest(text)),
        "sha384" | "sha-384" => hex::encode(Sha384::digest(text)),
        "sha512" | "sha-512" => hex::encode(Sha512::digest(text)),
        // bcrypt only uses the first 72 bytes of the input; longer input is truncated
        // (bcrypt 0.19 `hash` truncates rather than erroring).
        "bcrypt" => bcrypt::hash(text, bcrypt::DEFAULT_COST).unwrap_or_else(|e| {
            stdlib_warning("digest", format!("bcrypt: {}", e));
            String::new()
        }),
        "murmur3" => murmur3::murmur3_32(&mut Cursor::new(text), 0)
            .unwrap()
            .to_string(),
        "xxh32" => xxhash_rust::xxh32::xxh32(text, 0).to_string(),
        "xxh64" => xxhash_rust::xxh64::xxh64(text, 0).to_string(),
        _ => {
            stdlib_warning("digest", format!("unsupported algorithm {:?}", algorithm));
            String::new()
        }
    }
}

/// HMAC(Hash-based message authentication code) with HmacSHA256, HmacSHA384 and HmacSHA512.
/// Algorithm names are case-insensitive and the `Hmac` prefix is optional (`sha256`, `HmacSHA256`).
/// Returns an empty string (with a warning) for an unsupported algorithm.
pub fn hmac(algorithm: &str, key: &[u8], text: &[u8]) -> String {
    let name = algorithm.to_ascii_lowercase();
    let name = name.strip_prefix("hmac").unwrap_or(&name);
    let name = name.strip_prefix('-').unwrap_or(name);
    match name {
        "sha256" | "sha-256" => hmac_hex::<HmacSha256>(key, text),
        "sha384" | "sha-384" => hmac_hex::<HmacSha384>(key, text),
        "sha512" | "sha-512" => hmac_hex::<HmacSha512>(key, text),
        _ => {
            stdlib_warning("hmac", format!("unsupported algorithm {:?}", algorithm));
            String::new()
        }
    }
}

fn hmac_hex<M: Mac + KeyInit>(key: &[u8], text: &[u8]) -> String {
    let mut mac = <M as KeyInit>::new_from_slice(key).unwrap();
    mac.update(text);
    hex::encode(mac.finalize().into_bytes())
}

/// Create a JWT signed with `key`. Returns an empty string (with a warning) if the algorithm, the
/// key or a registered claim (`exp`, `nbf`, `iat`) is invalid.
pub(crate) fn jwt<'a>(algorithm: &str, key: &str, payload: &StrMap<'a, Str<'a>>) -> String {
    try_jwt(algorithm, key, payload).unwrap_or_else(|msg| {
        crate::runtime::stdlib_warning("jwt", msg);
        String::new()
    })
}

fn try_jwt<'a>(
    algorithm: &str,
    key: &str,
    payload: &StrMap<'a, Str<'a>>,
) -> Result<String, String> {
    let mut claims: BTreeMap<String, Value> = BTreeMap::new();
    let mut bad_claim = None;
    payload.iter(|map| {
        for (key, value) in map {
            let key = key.to_string();
            let value = value.to_string();
            if key == "exp" || key == "nbf" || key == "iat" {
                match value.parse::<u64>() {
                    Ok(seconds) => {
                        claims.insert(key, Value::Number(Number::from(seconds)));
                    }
                    Err(_) => {
                        bad_claim = Some(format!(
                            "invalid `{}` claim {:?}, expected seconds since the epoch",
                            key, value
                        ))
                    }
                }
            } else {
                claims.insert(key, claim_value(value));
            }
        }
    });
    if let Some(msg) = bad_claim {
        return Err(msg);
    }
    let jwt_algorithm = Algorithm::from_str(&algorithm.to_uppercase())
        .map_err(|_| format!("unsupported algorithm {:?}", algorithm))?;
    let bad_key = |e: jsonwebtoken::errors::Error| format!("invalid {} key: {}", algorithm, e);
    let encoding_key = match jwt_algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            // jsonwebtoken 12 rejects an empty secret (`InvalidKeyFormat`): say why in plain words,
            // anyone could forge a token signed with an empty HMAC secret
            if key.is_empty() {
                return Err(format!("empty {} secret", algorithm));
            }
            EncodingKey::from_secret(key.as_ref()).map_err(bad_key)?
        }
        Algorithm::ES256 | Algorithm::ES384 => {
            EncodingKey::from_ec_pem(key.as_ref()).map_err(bad_key)?
        }
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => EncodingKey::from_rsa_pem(key.as_ref()).map_err(bad_key)?,
        Algorithm::EdDSA => EncodingKey::from_ed_pem(key.as_ref()).map_err(bad_key)?,
        _ => return Err(format!("unsupported algorithm {:?}", algorithm)),
    };
    let header = Header::new(jwt_algorithm);
    jsonwebtoken::encode(&header, &claims, &encoding_key).map_err(|e| e.to_string())
}

/// A claim becomes a JSON number only if it is written in canonical form, i.e. formatting the
/// parsed number gives back the same text. Number-like strings such as `"007"`, `"+86138..."`,
/// `"1e3"` or `"1.50"` (IDs, zip codes, phone numbers) are kept as strings.
fn claim_value(value: String) -> Value {
    if let Ok(n) = value.parse::<i64>() {
        if n.to_string() == value {
            return Value::Number(Number::from(n));
        }
    } else if let Ok(f) = value.parse::<f64>() {
        // also rejects NaN and infinity, which are not JSON numbers
        if f.is_finite() && f.to_string() == value
            && let Some(number) = Number::from_f64(f) {
                return Value::Number(number);
            }
    }
    Value::String(value)
}

const HMAC_ALGORITHMS: &[Algorithm] = &[Algorithm::HS256, Algorithm::HS384, Algorithm::HS512];
const RSA_ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
];

/// Build decoding key from PEM text, key type must match the algorithm
fn decoding_key_from_pem(alg: Algorithm, pem: &str) -> Option<DecodingKey> {
    match alg {
        Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(pem.as_ref()).ok(),
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => DecodingKey::from_rsa_pem(pem.as_ref()).ok(),
        Algorithm::EdDSA => DecodingKey::from_ed_pem(pem.as_ref()).ok(),
        // never use public PEM text as HMAC secret: algorithm confusion attack
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => None,
        _ => None,
    }
}

/// Algorithms allowed by JWK: decided by the key type and the optional `alg` of the JWK, not by the token
fn jwk_allowed_algorithms(jwk: &Jwk) -> Vec<Algorithm> {
    let by_key_type: Vec<Algorithm> = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => RSA_ALGORITHMS.to_vec(),
        AlgorithmParameters::EllipticCurve(params) => match params.curve {
            EllipticCurve::P256 => vec![Algorithm::ES256],
            EllipticCurve::P384 => vec![Algorithm::ES384],
            _ => vec![],
        },
        AlgorithmParameters::OctetKeyPair(_) => vec![Algorithm::EdDSA],
        AlgorithmParameters::OctetKey(_) => HMAC_ALGORITHMS.to_vec(),
        _ => vec![],
    };
    match jwk.common.key_algorithm {
        // KeyAlgorithm and Algorithm share the same names for signature algorithms
        Some(key_alg) => match Algorithm::from_str(&format!("{:?}", key_alg)) {
            Ok(alg) => by_key_type
                .into_iter()
                .filter(|item| *item == alg)
                .collect(),
            Err(_) => vec![], // encryption only key, e.g. RSA-OAEP
        },
        None => by_key_type,
    }
}

/// JWKS must be fetched over https, http is only allowed for loopback address(local test)
fn is_trusted_jwks_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', '#', '?']).next().unwrap_or("");
        let host = if host.starts_with('[') {
            // IPv6 literal: keep `[...]`, the optional port follows `]`
            match host.find(']') {
                Some(end) if host[end + 1..].is_empty() || host[end + 1..].starts_with(':') => {
                    &host[..=end]
                }
                _ => return false,
            }
        } else {
            host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
        };
        return host == "localhost" || host == "127.0.0.1" || host == "[::1]";
    }
    false
}

pub(crate) fn dejwt<'a>(key: &str, token: &str) -> StrMap<'a, Str<'a>> {
    let mut map = crate::runtime::HashMap::default();
    match verify_jwt(key, token) {
        Ok(claims) => {
            for (key, value) in claims {
                match value {
                    Value::Null => {}
                    Value::Bool(bool_value) => {
                        if bool_value {
                            map.insert(Str::from(key), Str::from("1".to_string()));
                        } else {
                            map.insert(Str::from(key), Str::from("0".to_string()));
                        }
                    }
                    Value::Number(num) => {
                        map.insert(Str::from(key), Str::from(num.to_string()));
                    }
                    Value::String(text) => {
                        map.insert(Str::from(key), Str::from(text));
                    }
                    Value::Array(arr) => {
                        map.insert(
                            Str::from(key),
                            Str::from(serde_json::to_string(&arr).unwrap()),
                        );
                    }
                    Value::Object(obj) => {
                        map.insert(
                            Str::from(key),
                            Str::from(serde_json::to_string(&obj).unwrap()),
                        );
                    }
                }
            }
        }
        // an invalid token and a wrong key/JWKS configuration both give an empty map, ERRNO tells why
        Err(msg) => stdlib_warning("dejwt", msg),
    }
    SharedMap::from(map)
}

/// Verify the signature and the time claims of a JWT: `exp` and `nbf` are optional,
/// but checked when present (60 seconds leeway), so a token without `exp` never expires.
fn verify_jwt(key: &str, token: &str) -> Result<BTreeMap<String, Value>, String> {
    let header = decode_header(token).map_err(|e| format!("invalid token header: {}", e))?;
    // allowed algorithms are decided by the key, and header.alg must be in the white list
    let decoding_key = if key.starts_with("https://") || key.starts_with("http://") {
        if !is_trusted_jwks_url(key) {
            return Err(format!(
                "JWKS URL must be https (http only for localhost): {}",
                key
            ));
        }
        let jwk = extract_jwk(key)?;
        if !jwk_allowed_algorithms(&jwk).contains(&header.alg) {
            return Err(format!(
                "algorithm {:?} of the token is not allowed by the JWK {}",
                header.alg, key
            ));
        }
        DecodingKey::from_jwk(&jwk).map_err(|e| format!("invalid JWK {}: {}", key, e))?
    } else if key.trim_start().starts_with("-----BEGIN") {
        decoding_key_from_pem(header.alg, key).ok_or_else(|| {
            format!(
                "PEM key is not a valid public key for algorithm {:?}",
                header.alg
            )
        })?
    } else if HMAC_ALGORITHMS.contains(&header.alg) {
        // jsonwebtoken 12 rejects an empty secret, check it first for a clear message
        if key.is_empty() {
            return Err("empty secret".to_string());
        }
        DecodingKey::from_secret(key.as_ref()).map_err(|e| format!("invalid secret: {}", e))?
    } else {
        return Err(format!(
            "algorithm {:?} needs a PEM public key or JWKS URL, not a secret",
            header.alg
        ));
    };
    let mut validation = Validation::new(header.alg);
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    validation.validate_nbf = true;
    jsonwebtoken::decode::<BTreeMap<String, Value>>(token, &decoding_key, &validation)
        .map(|token_data| token_data.claims)
        .map_err(|e| format!("invalid token: {}", e))
}

/// how long a failed JWKS fetch is cached, so an unreachable JWKS URL is not requested (and waited for
/// until timeout) again for every record
const JWK_FAILURE_TTL: Duration = Duration::from_secs(60);

enum JwkEntry {
    Found(Jwk),
    Failed(String, Instant),
}

/// JWKs by full JWKS URL (`https://host/jwks.json#kid`), including recent failures
static JWK_POOLS: LazyLock<Mutex<HashMap<String, JwkEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_jwk(full_http_url: &str) -> Option<Result<Jwk, String>> {
    let pools = JWK_POOLS.lock().unwrap_or_else(|e| e.into_inner());
    match pools.get(full_http_url)? {
        JwkEntry::Found(jwk) => Some(Ok(jwk.clone())),
        JwkEntry::Failed(msg, at) if at.elapsed() < JWK_FAILURE_TTL => Some(Err(msg.clone())),
        JwkEntry::Failed(..) => None,
    }
}

pub fn extract_jwk(full_http_url: &str) -> Result<Jwk, String> {
    if let Some(cached) = cached_jwk(full_http_url) {
        return cached;
    }
    let (http_url, kid) = full_http_url.split_once('#').ok_or_else(|| {
        format!(
            "JWKS URL needs the key id as fragment, e.g. {}#kid",
            full_http_url
        )
    })?;
    // fetch without holding the lock: parallel workers must not be serialized by one network request
    let result = fetch_jwk(http_url, kid);
    let entry = match &result {
        Ok(jwk) => JwkEntry::Found(jwk.clone()),
        Err(msg) => JwkEntry::Failed(msg.clone(), Instant::now()),
    };
    JWK_POOLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(full_http_url.to_string(), entry);
    result
}

fn fetch_jwk(http_url: &str, kid: &str) -> Result<Jwk, String> {
    let resp = crate::runtime::network::fetch(http_url)
        .map_err(|e| format!("failed to fetch JWKS {}: {}", http_url, e.without_url()))?;
    let body = crate::runtime::network::read_body(resp)
        .map_err(|e| format!("failed to fetch JWKS {}: {}", http_url, e))?;
    let jwkset: JwkSet = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid JWKS {}: {}", http_url, e))?;
    jwkset
        .find(kid)
        .cloned()
        .ok_or_else(|| format!("key id {:?} not found in JWKS {}", kid, http_url))
}

/// Ciphertext formats, all with PBKDF2-HMAC-SHA256 derived keys except legacy:
/// - `v4:` + base64(salt + IV + ciphertext + HMAC-SHA256 tag), CBC only: encrypt-then-MAC, the tag covers
///   salt + IV + ciphertext, encryption and MAC keys are both derived from the PBKDF2 key by HMAC-SHA256
/// - `v3:` + base64(salt + IV/nonce + ciphertext), with a random 16 bytes salt (GCM, CBC decrypt only)
/// - `v2:` + base64(IV/nonce + ciphertext), with the fixed salt `PBKDF2_V2_SALT` (decrypt only)
/// - no prefix: legacy format, key is the password truncated or zero padded (decrypt only)
const ENCRYPT_V4_PREFIX: &str = "v4:";
const ENCRYPT_V3_PREFIX: &str = "v3:";
const ENCRYPT_V2_PREFIX: &str = "v2:";
const PBKDF2_V2_SALT: &[u8] = b"zawk-encrypt-v2";
const SALT_LEN: usize = 16;
const PBKDF2_ITERATIONS: u32 = 100_000;
const CBC_TAG_LEN: usize = 32;

/// max entries of `DERIVED_KEYS`: one entry per distinct (password, salt, key length), so `decrypt` of
/// ciphertexts from many runs (one random salt per run) would grow the cache without bound
const DERIVED_KEYS_CAPACITY: usize = 1024;

/// cache key for a password: HMAC-SHA256 with a per-process random key, so the caches never keep the
/// plaintext password, and the tag is useless outside this process
type PasswordTag = [u8; 32];

static PASSWORD_TAG_KEY: LazyLock<[u8; 32]> =
    LazyLock::new(|| random_bytes::<32>().unwrap_or_default());

/// A bounded cache shared across threads.
type SharedLru<K, V> = Mutex<lru::LruCache<K, V>>;

/// (password tag, salt, key length)
type DerivedKeyId = (PasswordTag, Vec<u8>, usize);

/// derived keys by (password tag, salt, key length), because derivation is slow by design;
/// least recently used keys are evicted beyond `DERIVED_KEYS_CAPACITY`
static DERIVED_KEYS: LazyLock<SharedLru<DerivedKeyId, Vec<u8>>> =
    LazyLock::new(|| {
        Mutex::new(lru::LruCache::new(
            std::num::NonZeroUsize::new(DERIVED_KEYS_CAPACITY).unwrap(),
        ))
    });
/// random salt used by `encrypt` for a (password tag, key length), generated once per process: a fresh salt
/// for every call would run the slow PBKDF2 on every record, and a per-process random salt already
/// defeats precomputed dictionaries shared by all users of zawk.
/// Bounded like `DERIVED_KEYS`: a program using a different password for every record would otherwise grow
/// it without bound; an evicted password just gets a new salt (and one more PBKDF2) on its next `encrypt`
static ENCRYPT_SALTS: LazyLock<SharedLru<(PasswordTag, usize), [u8; SALT_LEN]>> =
    LazyLock::new(|| {
        Mutex::new(lru::LruCache::new(
            std::num::NonZeroUsize::new(DERIVED_KEYS_CAPACITY).unwrap(),
        ))
    });

fn password_tag(key_pass: &str) -> PasswordTag {
    let mut mac = HmacSha256::new_from_slice(&*PASSWORD_TAG_KEY).unwrap();
    mac.update(key_pass.as_bytes());
    mac.finalize().into_bytes().into()
}

/// PBKDF2-HMAC-SHA256 (RFC 8018), checked against the RFC 7914 test vector in `test_pbkdf2_vector`
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    let prf = HmacSha256::new_from_slice(password).unwrap();
    for (i, chunk) in out.chunks_mut(32).enumerate() {
        let mut mac = prf.clone();
        mac.update(salt);
        mac.update(&((i as u32) + 1).to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u;
        for _ in 1..iterations {
            let mut mac = prf.clone();
            mac.update(&u);
            u = mac.finalize().into_bytes();
            t.iter_mut().zip(u.iter()).for_each(|(a, b)| *a ^= b);
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
}

/// derive key with PBKDF2, cached by (password, salt, key length) in a bounded LRU cache
fn derive_key(key_pass: &str, salt: &[u8], key_len: usize) -> Vec<u8> {
    let entry = (password_tag(key_pass), salt.to_vec(), key_len);
    if let Some(key) = DERIVED_KEYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
    {
        return key.clone();
    }
    // derive without holding the lock: parallel workers must not be serialized by the slow PBKDF2
    let mut key = vec![0u8; key_len];
    pbkdf2_hmac_sha256(key_pass.as_bytes(), salt, PBKDF2_ITERATIONS, &mut key);
    DERIVED_KEYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(entry, key.clone());
    key
}

/// random salt for `encrypt`, see `ENCRYPT_SALTS`
fn encrypt_salt(key_pass: &str, key_len: usize) -> Option<[u8; SALT_LEN]> {
    let mut salts = ENCRYPT_SALTS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = (password_tag(key_pass), key_len);
    if let Some(salt) = salts.get(&entry) {
        return Some(*salt);
    }
    let salt = random_bytes::<SALT_LEN>()?;
    salts.put(entry, salt);
    Some(salt)
}

/// (encryption key, MAC key) of the `v4:` CBC format, both derived from the PBKDF2 key
fn cbc_v4_keys(key: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let subkey = |label: &[u8]| {
        let mut mac = HmacSha256::new_from_slice(key).unwrap();
        mac.update(label);
        mac.finalize().into_bytes().to_vec()
    };
    let mut enc_key = subkey(b"zawk-encrypt-v4-enc");
    enc_key.truncate(key.len());
    (enc_key, subkey(b"zawk-encrypt-v4-mac"))
}

fn cbc_v4_mac(mac_key: &[u8], data: &[u8]) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(mac_key).unwrap();
    mac.update(data);
    mac
}

/// legacy key: password bytes truncated or zero padded to key length
fn legacy_key(key_pass: &str, key_len: usize) -> Vec<u8> {
    let mut key = vec![0u8; key_len];
    let bytes = key_pass.as_bytes();
    let n = bytes.len().min(key_len);
    key[..n].copy_from_slice(&bytes[..n]);
    key
}

/// returns (key length, is GCM), only the modes in the white list are accepted
fn parse_cipher_mode(mode: &str) -> Option<(usize, bool)> {
    match mode.to_ascii_lowercase().as_str() {
        "aes-128-cbc" => Some((16, false)),
        "aes-256-cbc" => Some((32, false)),
        "aes-128-gcm" => Some((16, true)),
        "aes-256-gcm" => Some((32, true)),
        _ => None,
    }
}

fn unsupported_mode(func: &str, mode: &str) {
    crate::runtime::stdlib_warning(
        func,
        format!(
            "unsupported mode {:?}, expected aes-128-gcm, aes-256-gcm, aes-128-cbc or aes-256-cbc",
            mode
        ),
    );
}

/// buffer with room for PKCS7 padding (always 1..=16 bytes)
fn cbc_padded_buf(plaintext: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; (plaintext.len() / 16 + 1) * 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    buf
}

/// random bytes from the OS CSPRNG, used as IV/nonce
fn random_bytes<const N: usize>() -> Option<[u8; N]> {
    use rand::{TryRng, rngs::SysRng};
    let mut buf = [0u8; N];
    SysRng.try_fill_bytes(&mut buf).ok()?;
    Some(buf)
}

fn encrypt_bytes(key: &[u8], gcm: bool, plaintext: &[u8]) -> Option<Vec<u8>> {
    use aes_gcm::{
        Aes128Gcm, Aes256Gcm, Nonce,
        aead::{Aead, KeyInit},
    };
    let bytes = match (key.len(), gcm) {
        (32, true) => {
            let nonce = Nonce::<U12>::from(random_bytes::<12>()?);
            let ct = Aes256Gcm::new_from_slice(key)
                .ok()?
                .encrypt(&nonce, plaintext)
                .ok()?;
            [nonce.to_vec(), ct].concat()
        }
        (16, true) => {
            let nonce = Nonce::<U12>::from(random_bytes::<12>()?);
            let ct = Aes128Gcm::new_from_slice(key)
                .ok()?
                .encrypt(&nonce, plaintext)
                .ok()?;
            [nonce.to_vec(), ct].concat()
        }
        (32, false) => {
            let iv = random_bytes::<16>()?;
            let cipher = Aes256CbcEnc::new_from_slices(key, &iv).ok()?;
            let mut buf = cbc_padded_buf(plaintext);
            let ct = cipher
                .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
                .ok()?;
            [iv.as_slice(), ct].concat()
        }
        (16, false) => {
            let iv = random_bytes::<16>()?;
            let cipher = Aes128CbcEnc::new_from_slices(key, &iv).ok()?;
            let mut buf = cbc_padded_buf(plaintext);
            let ct = cipher
                .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
                .ok()?;
            [iv.as_slice(), ct].concat()
        }
        _ => return None,
    };
    Some(bytes)
}

fn decrypt_bytes(key: &[u8], gcm: bool, data: &[u8]) -> Option<Vec<u8>> {
    use aes_gcm::{
        Aes128Gcm, Aes256Gcm, Nonce,
        aead::{Aead, KeyInit},
    };
    if gcm {
        // 12 bytes nonce + 16 bytes tag at least
        if data.len() < 12 + 16 {
            return None;
        }
        let (nonce, ciphertext) = data.split_at(12);
        let nonce = Nonce::<U12>::try_from(nonce).ok()?;
        match key.len() {
            32 => Aes256Gcm::new_from_slice(key)
                .ok()?
                .decrypt(&nonce, ciphertext)
                .ok(),
            16 => Aes128Gcm::new_from_slice(key)
                .ok()?
                .decrypt(&nonce, ciphertext)
                .ok(),
            _ => None,
        }
    } else {
        // 16 bytes IV + at least one block
        if data.len() < 32 || !data.len().is_multiple_of(16) {
            return None;
        }
        let (iv, ciphertext) = data.split_at(16);
        let mut buf = ciphertext.to_vec();
        match key.len() {
            32 => Aes256CbcDec::new_from_slices(key, iv)
                .ok()?
                .decrypt_padded::<Pkcs7>(&mut buf)
                .ok()
                .map(|pt| pt.to_vec()),
            16 => Aes128CbcDec::new_from_slices(key, iv)
                .ok()?
                .decrypt_padded::<Pkcs7>(&mut buf)
                .ok()
                .map(|pt| pt.to_vec()),
            _ => None,
        }
    }
}

/// Encrypt text with a random salt and IV/nonce, output is `v3:` + base64(salt + nonce + ciphertext) for GCM,
/// `v4:` + base64(salt + IV + ciphertext + HMAC tag) for CBC.
/// Key is derived from key_pass by PBKDF2-HMAC-SHA256. Returns empty string on failure.
pub fn encrypt(mode: &str, plaintext: &[u8], key_pass: &str) -> String {
    // Using a random IV(Initialization vector) / nonce for GCM has been specified as an official recommendation
    // Initialization Vector for Encryption: https://www.baeldung.com/java-encryption-iv
    let Some((key_len, gcm)) = parse_cipher_mode(mode) else {
        unsupported_mode("encrypt", mode);
        return String::new();
    };
    let Some(salt) = encrypt_salt(key_pass, key_len) else {
        return String::new();
    };
    let key = derive_key(key_pass, &salt, key_len);
    if gcm {
        return match encrypt_bytes(&key, true, plaintext) {
            Some(bytes) => format!(
                "{}{}",
                ENCRYPT_V3_PREFIX,
                STANDARD.encode([salt.as_slice(), &bytes].concat())
            ),
            None => String::new(),
        };
    }
    let (enc_key, mac_key) = cbc_v4_keys(&key);
    match encrypt_bytes(&enc_key, false, plaintext) {
        Some(bytes) => {
            let data = [salt.as_slice(), &bytes].concat();
            let tag = cbc_v4_mac(&mac_key, &data).finalize().into_bytes();
            format!(
                "{}{}",
                ENCRYPT_V4_PREFIX,
                STANDARD.encode([data.as_slice(), &tag].concat())
            )
        }
        None => String::new(),
    }
}

/// Decrypt text produced by `encrypt`, `v4:`, `v3:`, `v2:` and legacy formats are supported.
/// Returns the plaintext bytes, or empty (with a warning and `ERRNO` set) if the text is malformed or the key is wrong.
pub fn decrypt(mode: &str, encrypted_text: &str, key_pass: &str) -> Vec<u8> {
    let Some((key_len, gcm)) = parse_cipher_mode(mode) else {
        unsupported_mode("decrypt", mode);
        return vec![];
    };
    decrypt_text(key_len, gcm, encrypted_text, key_pass).unwrap_or_else(|reason| {
        crate::runtime::stdlib_warning("decrypt", reason);
        vec![]
    })
}

const DECRYPT_INVALID_BASE64: &str = "invalid base64 ciphertext";
const DECRYPT_TOO_SHORT: &str = "ciphertext is too short";
const DECRYPT_BAD_LENGTH: &str =
    "ciphertext length does not match a CBC mode (encrypted with GCM?)";
const DECRYPT_FAILED: &str = "authentication failed (wrong key or corrupted ciphertext)";

fn decrypt_text(
    key_len: usize,
    gcm: bool,
    encrypted_text: &str,
    key_pass: &str,
) -> Result<Vec<u8>, &'static str> {
    if let Some(encoded) = encrypted_text.strip_prefix(ENCRYPT_V4_PREFIX) {
        if gcm {
            return Err("`v4:` ciphertext requires a CBC mode");
        }
        let data = STANDARD
            .decode(encoded.trim())
            .map_err(|_| DECRYPT_INVALID_BASE64)?;
        if data.len() <= SALT_LEN + CBC_TAG_LEN {
            return Err(DECRYPT_TOO_SHORT);
        }
        // the tag is verified (in constant time) before any decryption: no padding oracle
        let (data, tag) = data.split_at(data.len() - CBC_TAG_LEN);
        let (enc_key, mac_key) = cbc_v4_keys(&derive_key(key_pass, &data[..SALT_LEN], key_len));
        cbc_v4_mac(&mac_key, data)
            .verify_slice(tag)
            .map_err(|_| DECRYPT_FAILED)?;
        return decrypt_bytes(&enc_key, false, &data[SALT_LEN..]).ok_or(DECRYPT_FAILED);
    }
    if encrypted_text.trim().is_empty() {
        // an empty field decrypts to an empty string, like `encrypt` of nothing
        return Ok(vec![]);
    }
    let (salt, encoded) = match encrypted_text.strip_prefix(ENCRYPT_V3_PREFIX) {
        Some(encoded) => (true, encoded),
        None => (
            false,
            encrypted_text
                .strip_prefix(ENCRYPT_V2_PREFIX)
                .unwrap_or(encrypted_text),
        ),
    };
    let mut data = STANDARD
        .decode(encoded.trim())
        .map_err(|_| DECRYPT_INVALID_BASE64)?;
    let salt = if salt {
        if data.len() <= SALT_LEN {
            return Err(DECRYPT_TOO_SHORT);
        }
        Some(data.drain(..SALT_LEN).collect::<Vec<u8>>())
    } else {
        None
    };
    check_ciphertext_shape(gcm, &data)?;
    // only well-formed input of an old format gets the notices below, not garbage or a wrong mode
    if !gcm {
        crate::runtime::stdlib_notice(
            "decrypt",
            "CBC ciphertext without `v4:` prefix has no integrity check, please re-encrypt it",
        );
    }
    let key = match salt {
        Some(salt) => derive_key(key_pass, &salt, key_len),
        None if encrypted_text.starts_with(ENCRYPT_V2_PREFIX) => {
            derive_key(key_pass, PBKDF2_V2_SALT, key_len)
        }
        None => {
            crate::runtime::stdlib_notice(
                "decrypt",
                "legacy ciphertext without `v3:` prefix is deprecated, please re-encrypt it",
            );
            legacy_key(key_pass, key_len)
        }
    };
    decrypt_bytes(&key, gcm, &data).ok_or(DECRYPT_FAILED)
}

/// Check the length of `data` (IV/nonce + ciphertext) against the mode, as `decrypt_bytes` does.
fn check_ciphertext_shape(gcm: bool, data: &[u8]) -> Result<(), &'static str> {
    if gcm {
        // 12 bytes nonce + 16 bytes tag at least
        if data.len() < 12 + 16 {
            return Err(DECRYPT_TOO_SHORT);
        }
    } else {
        // 16 bytes IV + at least one block
        if data.len() < 32 {
            return Err(DECRYPT_TOO_SHORT);
        }
        if !data.len().is_multiple_of(16) {
            return Err(DECRYPT_BAD_LENGTH);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn row_hash_is_stable_and_keeps_boundaries() {
        use super::row_hash;
        use crate::runtime::Str;
        let h = |cols: &[&str]| {
            let strs: Vec<Str> = cols.iter().map(|c| Str::from(c.to_string())).collect();
            let refs: Vec<&Str> = strs.iter().collect();
            row_hash(&refs)
        };
        // the length-prefixed encoding, hashed with xxh64 seed 0
        let mut bytes = Vec::new();
        for c in ["a", "bc"] {
            bytes.extend_from_slice(&(c.len() as u64).to_le_bytes());
            bytes.extend_from_slice(c.as_bytes());
        }
        assert_eq!(h(&["a", "bc"]), xxhash_rust::xxh64::xxh64(&bytes, 0) as i64);
        assert_eq!(h(&["a", "bc"]), h(&["a", "bc"]));
        assert_ne!(h(&["a", "bc"]), h(&["ab", "c"]));
        assert_ne!(h(&["", "x"]), h(&["x", ""]));
        assert_ne!(h(&["x"]), h(&["x", ""]));
        assert_ne!(h(&["a\x1cb"]), h(&["a", "b"]));
        assert_ne!(h(&["a", "b"]), h(&["b", "a"]));
    }

    use super::*;
    use crate::runtime::encoding::encode;
    use jsonwebtoken::jwk::JwkSet;
    use std::io::BufReader;

    #[test]
    fn test_jwt_invalid_input() {
        // invalid input gives an empty token (and a warning) instead of a panic
        let claims: StrMap<Str> = StrMap::default();
        claims.insert(Str::from("name"), Str::from("Jackie"));
        assert_eq!(jwt("NOPE", "key", &claims), "");
        assert_eq!(jwt("RS256", "not a PEM key", &claims), "");
        assert_eq!(jwt("ES256", "not a PEM key", &claims), "");
        claims.insert(Str::from("ratio"), Str::from("nan"));
        assert!(!jwt("HS256", "key", &claims).is_empty());
        claims.insert(Str::from("exp"), Str::from("tomorrow"));
        assert_eq!(jwt("HS256", "key", &claims), "");
    }

    #[test]
    fn test_jwt_empty_secret() {
        // jsonwebtoken 12 rejects an empty HMAC secret: jwt gives "" and dejwt an empty map,
        // both with a warning and ERRNO; a one-byte secret is still accepted
        let claims: StrMap<Str> = StrMap::default();
        claims.insert(Str::from("sub"), Str::from("1"));
        for alg in ["HS256", "HS384", "HS512", "hs256"] {
            crate::runtime::set_errno(String::new());
            assert_eq!(jwt(alg, "", &claims), "", "{alg}");
            assert!(
                crate::runtime::errno().contains("empty"),
                "{alg}: {}",
                crate::runtime::errno()
            );
        }
        let token = jwt("HS256", "k", &claims);
        assert!(!token.is_empty());
        assert_eq!(dejwt("k", &token).get(&Str::from("sub")).as_str(), "1");
        crate::runtime::set_errno(String::new());
        assert_eq!(dejwt("", &token).len(), 0);
        assert!(
            crate::runtime::errno().contains("empty secret"),
            "{}",
            crate::runtime::errno()
        );
    }

    #[test]
    fn test_jwt_claim_types() {
        // only canonical numbers become JSON numbers; number-like strings are kept verbatim
        for text in ["42", "-7", "0", "1.5", "-0.25"] {
            assert!(claim_value(text.to_string()).is_number(), "{text}");
        }
        for text in [
            "007",
            "+8613800000000",
            "1e3",
            "1.50",
            "1.0",
            "-0",
            ".5",
            "nan",
            "inf",
            " 1",
            "abc",
        ] {
            assert_eq!(
                claim_value(text.to_string()),
                Value::String(text.to_string()),
                "{text}"
            );
        }
        let claims: StrMap<Str> = StrMap::default();
        claims.insert(Str::from("sub"), Str::from("007"));
        claims.insert(Str::from("zip"), Str::from("1e3"));
        claims.insert(Str::from("phone"), Str::from("+8613800000000"));
        claims.insert(Str::from("age"), Str::from("48"));
        claims.insert(Str::from("exp"), Str::from("4102444800"));
        let token = jwt("HS256", "key", &claims);
        let payload = token.split('.').nth(1).unwrap();
        let payload =
            String::from_utf8(crate::runtime::encoding::decode("base64url", payload)).unwrap();
        assert_eq!(
            payload,
            r#"{"age":48,"exp":4102444800,"phone":"+8613800000000","sub":"007","zip":"1e3"}"#
        );
    }

    #[test]
    fn test_md5() {
        let digest_message = digest("md5", b"hello");
        println!("{}", digest_message);
    }

    #[test]
    fn test_sha_256() {
        let digest_message = digest("sha256", b"hello");
        println!("{}", digest_message);
    }

    #[test]
    fn test_digest_case_insensitive() {
        let sha256 = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(digest("sha256", b"hello"), sha256);
        assert_eq!(digest("SHA256", b"hello"), sha256);
        assert_eq!(digest("SHA-256", b"hello"), sha256);
        let sha384 = "59e1748777448c69de6b800d7a33bbfb9ff1b463e44354c3553bcdb9c666fa90125a3c79f90397bdf5f6a13de828684f";
        assert_eq!(digest("sha384", b"hello"), sha384);
        assert_eq!(digest("SHA-384", b"hello"), sha384);
        assert_eq!(digest("MD5", b"hello"), "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(digest("unknown", b"hello"), "");
    }

    #[test]
    fn test_sha_512() {
        let digest_message = digest("sha512", b"hello");
        println!("{}", digest_message);
    }

    #[test]
    fn test_hmac_sha_256() {
        let signature = hmac(
            "HmacSha256",
            b"7f4ebc75-7476-453e-b8d2-bebe17352b0a",
            b"hello",
        );
        println!("{}", signature);
    }

    #[test]
    fn test_hmac_algorithms() {
        // RFC 4231 test case 2
        let (key, text) = (
            b"Jefe".as_slice(),
            b"what do ya want for nothing?".as_slice(),
        );
        let sha256 = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        let sha384 = "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649";
        let sha512 = "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737";
        for name in [
            "HmacSHA256",
            "hmacsha256",
            "sha256",
            "SHA-256",
            "hmac-sha256",
        ] {
            assert_eq!(hmac(name, key, text), sha256, "{name}");
        }
        assert_eq!(hmac("HmacSHA384", key, text), sha384);
        assert_eq!(hmac("sha384", key, text), sha384);
        assert_eq!(hmac("HmacSHA512", key, text), sha512);
        assert_eq!(hmac("sha512", key, text), sha512);
        assert_eq!(hmac("HmacMD5", key, text), "");
        assert_eq!(hmac("", key, text), "");
    }

    #[test]
    fn test_jwt_hs256() {
        let header_payload = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let jwt_token = encode(
            "hex-base64url",
            hmac("HmacSha256", b"123456", header_payload.as_bytes()).as_bytes(),
        );
        println!("{}", jwt_token);
    }

    #[test]
    fn test_murmur3() {
        use std::io::Cursor;
        let hash_result = murmur3::murmur3_32(&mut Cursor::new("Hello"), 0);
        println!("{}", hash_result.unwrap());
    }

    #[test]
    fn test_xxh32() {
        let hash_result = xxhash_rust::xxh32::xxh32("hello".as_bytes(), 0).to_string();
        println!("{}", hash_result);
    }

    #[test]
    fn test_adler32() {
        let result = adler::adler32(BufReader::new("demo2".as_bytes())).unwrap();
        println!("{}", result);
    }

    #[test]
    fn test_crc32() {
        // CRC-32/ISO-HDLC, same as zlib.crc32 / Java CRC32 / MySQL CRC32()
        assert_eq!(digest("crc32", b"123456789"), "3421780262");
        assert_eq!(digest("crc32", b"abc"), "891568578");
        assert_eq!(digest("crc32", b""), "0");
    }

    #[test]
    fn test_blake3() {
        println!("{}", digest("blake3", b"demo"));
    }

    #[test]
    fn test_jwt() {
        let payload: StrMap<Str> = StrMap::default();
        payload.insert(Str::from("name"), Str::from("John Doe"));
        payload.insert(
            Str::from("user_uuid"),
            Str::from("8456ea54-62e8-4a31-9cce-18de7a6a890d"),
        );
        payload.insert(Str::from("user_id"), Str::from("112344"));
        payload.insert(Str::from("rate"), Str::from("11.11"));
        payload.insert(Str::from("exp"), Str::from("1208234234234"));
        let token = jwt("HS256", "123456", &payload);
        println!("HS256: {}", token);
        let pem_text = include_str!("../../tests/jwt-keys/ECDSA-private.pem");
        let token = jwt("ES256", pem_text, &payload);
        println!("ES256: {}", token);
    }

    #[test]
    fn test_dejwt() {
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJleHAiOjEyMDgyMzQyMzQyMzQsIm5hbWUiOiJKb2huIERvZSIsInJhdGUiOjExLjExLCJ1c2VyX2lkIjoxMTIzNDQsInVzZXJfdXVpZCI6Ijg0NTZlYTU0LTYyZTgtNGEzMS05Y2NlLTE4ZGU3YTZhODkwZCJ9.CoS6EPR3qt3-SiMmtU3H3VsndMmO0CWU4s7h9flP184";
        let payload = dejwt("123456", token);
        let value = payload.get(&Str::from("exp"));
        println!("{}", value);
    }

    #[test]
    fn test_dejwt_es256() {
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJleHAiOjEyMDgyMzQyMzQyMzQsIm5hbWUiOiJKb2huIERvZSIsInJhdGUiOjExLjExLCJ1c2VyX2lkIjoxMTIzNDQsInVzZXJfdXVpZCI6Ijg0NTZlYTU0LTYyZTgtNGEzMS05Y2NlLTE4ZGU3YTZhODkwZCJ9.rgIm0ep_VZ1LaoySp0U4dktnMtIhrrXtoo2udzpmYhh_1hQS8-LqgC5j4FRYaXtu8piSZfhCod1aarO_cYDh9Q";
        let pem_text = include_str!("../../tests/jwt-keys/ECDSA-pub.pem");
        let payload = dejwt(pem_text, token);
        assert_eq!(payload.get(&Str::from("exp")).as_str(), "1208234234234");
    }

    #[test]
    fn test_dejwt_alg_confusion() {
        // HS256 token signed with the public PEM text as HMAC secret must be rejected
        let pem_text = include_str!("../../tests/jwt-keys/ECDSA-pub.pem");
        let payload: StrMap<Str> = StrMap::default();
        payload.insert(Str::from("name"), Str::from("attacker"));
        let token = jwt("HS256", pem_text, &payload);
        let claims = dejwt(pem_text, &token);
        assert_eq!(claims.len(), 0);
        // plain secret must not be used for asymmetric algorithms
        let claims = dejwt("123456", "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.e30.sig");
        assert_eq!(claims.len(), 0);
        // invalid token should not panic
        assert_eq!(dejwt("123456", "not-a-token").len(), 0);
    }

    #[test]
    fn test_dejwt_exp_optional() {
        // a token without exp is valid
        let payload: StrMap<Str> = StrMap::default();
        payload.insert(Str::from("sub"), Str::from("1"));
        let token = jwt("HS256", "secret", &payload);
        assert_eq!(dejwt("secret", &token).get(&Str::from("sub")).as_str(), "1");
        // an expired token is rejected, and ERRNO tells why
        payload.insert(Str::from("exp"), Str::from("1000"));
        let token = jwt("HS256", "secret", &payload);
        crate::runtime::set_errno(String::new());
        assert_eq!(dejwt("secret", &token).len(), 0);
        assert!(
            crate::runtime::errno().contains("ExpiredSignature"),
            "{}",
            crate::runtime::errno()
        );
        // wrong secret
        crate::runtime::set_errno(String::new());
        assert_eq!(dejwt("other", &token).len(), 0);
        assert!(crate::runtime::errno().starts_with("dejwt: invalid token"));
    }

    #[test]
    #[ignore]
    fn test_trusted_jwks_url() {
        assert!(is_trusted_jwks_url("https://example.com/jwks.json#kid"));
        assert!(is_trusted_jwks_url("http://localhost:8000/jwks.json#kid"));
        assert!(!is_trusted_jwks_url("http://example.com/jwks.json#kid"));
        assert!(!is_trusted_jwks_url(
            "http://localhost.evil.com/jwks.json#kid"
        ));
    }

    #[test]
    fn test_trusted_jwks_url_ipv6_loopback() {
        assert!(is_trusted_jwks_url("http://[::1]/jwks.json"));
        assert!(is_trusted_jwks_url("http://[::1]:18080/jwks.json"));
        assert!(is_trusted_jwks_url("http://[::1]#kid"));
        assert!(is_trusted_jwks_url("http://127.0.0.1/jwks.json"));
        assert!(!is_trusted_jwks_url("http://[::2]/jwks.json"));
        assert!(!is_trusted_jwks_url("http://[::1]evil.com/jwks.json"));
        assert!(!is_trusted_jwks_url("http://[::1/jwks.json"));
    }

    #[test]
    fn test_jwks_fetch_failure_is_cached() {
        // nothing listens on port 1: the first call fails and the failure is cached for a while,
        // so later records get the same error without another request
        let url = "http://127.0.0.1:1/jwks.json#kid";
        let err = extract_jwk(url).unwrap_err();
        assert!(matches!(
            JWK_POOLS.lock().unwrap().get(url),
            Some(JwkEntry::Failed(msg, _)) if *msg == err
        ));
        assert_eq!(cached_jwk(url), Some(Err(err.clone())));
        assert_eq!(extract_jwk(url).unwrap_err(), err);
        // an expired failure is fetched again; `Instant` may not reach back
        // JWK_FAILURE_TTL right after boot, so skip that check if it can't
        if let Some(expired_at) = Instant::now().checked_sub(JWK_FAILURE_TTL) {
            JWK_POOLS
                .lock()
                .unwrap()
                .insert(url.to_string(), JwkEntry::Failed(err, expired_at));
            assert_eq!(cached_jwk(url), None);
        }
    }

    #[test]
    #[ignore]
    fn test_jwks_url() {
        // cd tests/jwt-keys && python3 -m http.server
        let full_http_url = "http://localhost:8000/jwks.json#ec-1";
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJleHAiOjEyMDgyMzQyMzQyMzQsIm5hbWUiOiJKb2huIERvZSIsInJhdGUiOjExLjExLCJ1c2VyX2lkIjoxMTIzNDQsInVzZXJfdXVpZCI6Ijg0NTZlYTU0LTYyZTgtNGEzMS05Y2NlLTE4ZGU3YTZhODkwZCJ9.rgIm0ep_VZ1LaoySp0U4dktnMtIhrrXtoo2udzpmYhh_1hQS8-LqgC5j4FRYaXtu8piSZfhCod1aarO_cYDh9Q";
        let payload = dejwt(full_http_url, token);
        let value = payload.get(&Str::from("exp"));
        println!("{}", value);
    }

    #[test]
    fn test_jwks() {
        let keys = include_str!("../../tests/jwt-keys/jwks.json");
        let jwkset: JwkSet = serde_json::from_str(keys).unwrap();
        let jwk = jwkset.find("ec-1").unwrap();
        println!("{:?}", jwk);
        let decoding_key = DecodingKey::from_jwk(jwk).unwrap();
        let token = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJleHAiOjEyMDgyMzQyMzQyMzQsIm5hbWUiOiJKb2huIERvZSIsInJhdGUiOjExLjExLCJ1c2VyX2lkIjoxMTIzNDQsInVzZXJfdXVpZCI6Ijg0NTZlYTU0LTYyZTgtNGEzMS05Y2NlLTE4ZGU3YTZhODkwZCJ9.rgIm0ep_VZ1LaoySp0U4dktnMtIhrrXtoo2udzpmYhh_1hQS8-LqgC5j4FRYaXtu8piSZfhCod1aarO_cYDh9Q";
        let validation = Validation::new(Algorithm::ES256);
        let token_data =
            jsonwebtoken::decode::<BTreeMap<String, Value>>(token, &decoding_key, &validation)
                .unwrap();
        println!("{:?}", token_data.claims);
    }

    #[test]
    fn test_aes_cbc() {
        let key_pass = "0123456789abcdef";
        let plaintext = b"Hello World";
        let encrypted_text = encrypt("aes-256-cbc", plaintext, key_pass);
        println!("{}", encrypted_text);
        let plaintext2 = decrypt("aes-256-cbc", &encrypted_text, key_pass);
        assert_eq!(plaintext2, plaintext);
    }

    #[test]
    fn test_aes() {
        let key_pass = "0123456789abcdef";
        let plaintext = b"Hello World";
        let encrypted_text = encrypt("aes-128-gcm", plaintext, key_pass);
        println!("{}", encrypted_text);
        let plaintext2 = decrypt("aes-128-gcm", &encrypted_text, key_pass);
        assert_eq!(plaintext2, plaintext);
    }

    #[test]
    fn test_aes_256_gcm() {
        let key_pass = "0123456789abcdef";
        let plaintext = b"Hello World";
        let encrypted_text = encrypt("aes-256-gcm", plaintext, key_pass);
        println!("{}", encrypted_text);
        let plaintext2 = decrypt("aes-256-gcm", &encrypted_text, key_pass);
        assert_eq!(plaintext2, plaintext);
    }

    #[test]
    fn test_encrypt_long_and_multibyte() {
        let long_text = "x".repeat(5000);
        let key_pass = "密码密码密码密码密码密码密码密码"; // multi-byte chars across byte 16/32
        for mode in ["aes-128-cbc", "aes-256-cbc", "aes-128-gcm", "aes-256-gcm"] {
            let encrypted_text = encrypt(mode, long_text.as_bytes(), key_pass);
            assert!(encrypted_text.starts_with(if mode.ends_with("gcm") { "v3:" } else { "v4:" }));
            assert_eq!(
                decrypt(mode, &encrypted_text, key_pass),
                long_text.as_bytes()
            );
            assert!(decrypt(mode, &encrypted_text, "wrong").is_empty());
            assert!(decrypt(mode, "", key_pass).is_empty());
            assert!(decrypt(mode, "v2:AAAA", key_pass).is_empty());
            assert!(decrypt(mode, "v3:AAAA", key_pass).is_empty());
            assert!(decrypt(mode, "not base64!", key_pass).is_empty());
        }
    }

    #[test]
    fn test_decrypt_failure_sets_errno() {
        use crate::runtime::{errno, set_errno};
        let check = |mode: &str, text: &str, key_pass: &str, reason: &str| {
            set_errno(String::new());
            assert!(decrypt(mode, text, key_pass).is_empty());
            assert_eq!(errno(), format!("decrypt: {}", reason), "{mode} {text}");
        };
        for mode in ["aes-128-cbc", "aes-256-cbc", "aes-128-gcm", "aes-256-gcm"] {
            let text = encrypt(mode, b"hello", "k1");
            check(mode, &text, "k2", DECRYPT_FAILED);
            check(mode, "garbage", "k1", DECRYPT_INVALID_BASE64);
            check(mode, "v3:AAAA", "k1", DECRYPT_TOO_SHORT);
        }
        let text = encrypt("aes-128-cbc", b"hello", "k1");
        check(
            "aes-128-gcm",
            &text,
            "k1",
            "`v4:` ciphertext requires a CBC mode",
        );
        check("aes-128-cbc", "v4:!!", "k1", DECRYPT_INVALID_BASE64);
        check("aes-128-cbc", "v4:AAAA", "k1", DECRYPT_TOO_SHORT);
        // GCM `v3:` ciphertext decrypted with a CBC mode is rejected before any deprecation notice
        let text = encrypt("aes-128-gcm", b"hello", "k1");
        check("aes-128-cbc", &text, "k1", DECRYPT_BAD_LENGTH);
        // empty input is not an error
        set_errno(String::new());
        assert!(decrypt("aes-128-gcm", "", "k1").is_empty());
        assert_eq!(errno(), "");
    }

    #[test]
    fn test_decrypt_legacy() {
        let key_pass = "0123456789abcdef";
        for mode in ["aes-128-cbc", "aes-256-cbc", "aes-128-gcm", "aes-256-gcm"] {
            let (key_len, gcm) = parse_cipher_mode(mode).unwrap();
            let bytes = encrypt_bytes(&legacy_key(key_pass, key_len), gcm, b"Hello World").unwrap();
            assert_eq!(
                decrypt(mode, &STANDARD.encode(bytes), key_pass),
                b"Hello World"
            );
        }
    }

    #[test]
    fn test_cbc_v4_tamper() {
        for mode in ["aes-128-cbc", "aes-256-cbc"] {
            let text = encrypt(mode, b"Hello World", "pass");
            let data = STANDARD.decode(text.strip_prefix("v4:").unwrap()).unwrap();
            assert_eq!(data.len(), SALT_LEN + 16 + 16 + CBC_TAG_LEN);
            // flipping any byte (salt, IV, ciphertext or tag) fails the MAC check
            for i in 0..data.len() {
                let mut tampered = data.clone();
                tampered[i] ^= 1;
                assert!(
                    decrypt(mode, &format!("v4:{}", STANDARD.encode(&tampered)), "pass").is_empty(),
                    "{mode} byte {i}"
                );
            }
            // truncated tag, or a v4 ciphertext with a GCM mode
            assert!(
                decrypt(
                    mode,
                    &format!("v4:{}", STANDARD.encode(&data[..data.len() - 1])),
                    "pass"
                )
                .is_empty()
            );
            assert!(decrypt("aes-256-gcm", &text, "pass").is_empty());
        }
    }

    #[test]
    fn test_decrypt_cbc_v3() {
        // CBC ciphertext from versions before `v4:` still decrypts
        let salt = [3u8; SALT_LEN];
        for mode in ["aes-128-cbc", "aes-256-cbc"] {
            let (key_len, _) = parse_cipher_mode(mode).unwrap();
            let bytes =
                encrypt_bytes(&derive_key("pass", &salt, key_len), false, b"Hello World").unwrap();
            let text = format!("v3:{}", STANDARD.encode([salt.as_slice(), &bytes].concat()));
            assert_eq!(decrypt(mode, &text, "pass"), b"Hello World");
        }
    }

    #[test]
    fn test_decrypt_v2() {
        let key_pass = "0123456789abcdef";
        for mode in ["aes-128-cbc", "aes-256-cbc", "aes-128-gcm", "aes-256-gcm"] {
            let (key_len, gcm) = parse_cipher_mode(mode).unwrap();
            let bytes = encrypt_bytes(
                &derive_key(key_pass, PBKDF2_V2_SALT, key_len),
                gcm,
                b"Hello World",
            )
            .unwrap();
            let text = format!("v2:{}", STANDARD.encode(bytes));
            assert_eq!(decrypt(mode, &text, key_pass), b"Hello World");
        }
    }

    #[test]
    fn test_encrypt_v3_salt() {
        let encrypted_text = encrypt("aes-256-gcm", b"Hello World", "pass");
        let data = STANDARD
            .decode(encrypted_text.strip_prefix("v3:").unwrap())
            .unwrap();
        // salt + nonce + ciphertext + tag
        assert_eq!(data.len(), SALT_LEN + 12 + 11 + 16);
        assert_ne!(&data[..SALT_LEN], PBKDF2_V2_SALT);
        // a ciphertext with another salt still decrypts: the salt is read from the ciphertext
        let salt = [7u8; SALT_LEN];
        let bytes = encrypt_bytes(&derive_key("pass", &salt, 32), true, b"Hello World").unwrap();
        let text = format!("v3:{}", STANDARD.encode([salt.as_slice(), &bytes].concat()));
        assert_eq!(decrypt("aes-256-gcm", &text, "pass"), b"Hello World");
        assert!(decrypt("aes-256-gcm", &text, "wrong").is_empty());
    }

    #[test]
    fn test_unsupported_cipher_mode() {
        for mode in ["aes-256gcm", "des", "aes-256-ctr", "aes-512-gcm", ""] {
            assert!(parse_cipher_mode(mode).is_none(), "{}", mode);
            assert_eq!(encrypt(mode, b"Hello World", "pass"), "");
            assert!(decrypt(mode, "v3:AAAA", "pass").is_empty());
        }
        assert_eq!(parse_cipher_mode("AES-256-GCM"), Some((32, true)));
    }

    #[test]
    fn test_pbkdf2_vector() {
        // RFC 7914 section 11 PBKDF2-HMAC-SHA256 test vector
        let mut out = [0u8; 64];
        pbkdf2_hmac_sha256(b"passwd", b"salt", 1, &mut out);
        assert_eq!(hex::encode(&out[..16]), "55ac046e56e3089fec1691c22544b605");
    }

    #[test]
    fn test_encrypt_salts_bounded() {
        let salt = encrypt_salt("salt-bounded", 32).unwrap();
        assert_eq!(encrypt_salt("salt-bounded", 32), Some(salt));
        for i in 0..DERIVED_KEYS_CAPACITY + 10 {
            encrypt_salt(&format!("salt-bounded-{i}"), 16).unwrap();
        }
        assert!(ENCRYPT_SALTS.lock().unwrap().len() <= DERIVED_KEYS_CAPACITY);
    }

    #[test]
    fn test_derived_keys_bounded() {
        for i in 0..DERIVED_KEYS_CAPACITY + 10 {
            let salt = (i as u64).to_be_bytes();
            let entry = (password_tag("bounded"), salt.to_vec(), 16);
            DERIVED_KEYS.lock().unwrap().put(entry, vec![0u8; 16]);
        }
        assert!(DERIVED_KEYS.lock().unwrap().len() <= DERIVED_KEYS_CAPACITY);
        // a cached key equals a freshly derived one, and the cache key is not the plaintext password
        let salt = random_bytes::<SALT_LEN>().unwrap();
        let mut fresh = vec![0u8; 32];
        pbkdf2_hmac_sha256(b"pass", &salt, PBKDF2_ITERATIONS, &mut fresh);
        assert_eq!(derive_key("pass", &salt, 32), fresh);
        assert_eq!(derive_key("pass", &salt, 32), fresh);
        assert_ne!(password_tag("pass"), password_tag("pass2"));
    }

    #[test]
    fn test_generate_nonce() {
        let nonce = random_bytes::<12>().unwrap();
        let iv = hex::encode(nonce);
        println!("iv1: {}", iv);
        println!("iv2: {}", hex::encode(get_iv()));
    }

    /// Creates an initial vector (iv). This is also called a nonce
    fn get_iv() -> Vec<u8> {
        let mut iv = vec![];
        for _ in 0..12 {
            let r = rand::random();
            iv.push(r);
        }
        iv
    }
}
