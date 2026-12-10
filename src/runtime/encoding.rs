use crate::runtime;
use crate::runtime::HashMap;
use crate::runtime::{SharedMap, Str, stdlib_warning};
use base58;
use base58::{FromBase58, ToBase58};
use base64::{
    Engine as _, alphabet,
    engine::DecodePaddingMode,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD, URL_SAFE_NO_PAD},
};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use growable_bloom_filter::{GrowableBloom, GrowableBloomBuilder};
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock, Mutex};
use urlencoding::decode_binary as url_decode_binary;

/// Lenient decoding config: `=` padding is optional, as commonly omitted in JWT, URLs, etc.
const LENIENT_PAD: GeneralPurposeConfig =
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
/// Standard alphabet decoder accepting input with or without padding.
const STANDARD_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, LENIENT_PAD);
/// URL-safe alphabet decoder accepting input with or without padding.
const URL_SAFE_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, LENIENT_PAD);

pub fn encode(format: &str, text: &[u8]) -> String {
    match format {
        "base32" => data_encoding::BASE32_NOPAD.encode(text),
        "base32hex" => data_encoding::BASE32HEX_NOPAD.encode(text),
        "base58" => text.to_base58(),
        "base62" => base62_encode(text),
        "base64" => STANDARD.encode(text),
        "base85" => base85::encode(text),
        "base64url" => URL_SAFE_NO_PAD.encode(text),
        "zlib2base64url" => {
            let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
            e.write_all(text).unwrap();
            let compressed_bytes = e.finish().unwrap();
            URL_SAFE_NO_PAD.encode(compressed_bytes)
        }
        "url" => urlencoding::encode_binary(text).to_string(),
        "hex" => hex::encode(text),
        "hex-base64" => match hex::decode(text) {
            Ok(bytes) => STANDARD.encode(&bytes),
            Err(e) => encode_failed(format, e),
        },
        "hex-base64url" => match hex::decode(text) {
            Ok(bytes) => URL_SAFE_NO_PAD.encode(&bytes),
            Err(e) => encode_failed(format, e),
        },
        "base64-hex" => match STANDARD_LENIENT.decode(text) {
            Ok(bytes) => hex::encode(&bytes),
            Err(e) => encode_failed(format, e),
        },
        "base64url-hex" => match URL_SAFE_LENIENT.decode(text) {
            Ok(bytes) => hex::encode(&bytes),
            Err(e) => encode_failed(format, e),
        },
        &_ => {
            stdlib_warning("encode", format!("unsupported format {:?}", format));
            String::new()
        }
    }
}

fn encode_failed(format: &str, err: impl std::fmt::Display) -> String {
    stdlib_warning("encode", format!("{}: {}", format, err));
    String::new()
}

/// The character set named by `label` (a WHATWG label, case-insensitive: `gbk`, `gb18030`,
/// `big5`, `shift_jis`, `euc-kr`, `latin1`, `utf-16le`, `utf-16be`, ...), if it is one.
pub fn charset(label: &str) -> Option<&'static encoding_rs::Encoding> {
    encoding_rs::Encoding::for_label(label.trim().as_bytes())
}

/// `encode` for the runtime: a character set name (see [`charset`]) encodes the UTF-8 text
/// `text` into that charset's bytes (characters it cannot hold become `&#NNNN;`), any other
/// format is one of [`encode`]'s.
pub fn encode_bytes(format: &str, text: &[u8]) -> Vec<u8> {
    if let Some(enc) = charset(format).filter(|_| !is_byte_format(format)) {
        // encoding_rs only encodes into charsets the Web writes in: UTF-16 output is done here.
        let text = String::from_utf8_lossy(text);
        return match enc.name() {
            "UTF-16LE" => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            "UTF-16BE" => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            _ => enc.encode(&text).0.into_owned(),
        };
    }
    encode(format, text).into_bytes()
}

/// The character set of the input (`--encoding`), when it is not UTF-8.
static INPUT_ENCODING: std::sync::OnceLock<&'static encoding_rs::Encoding> =
    std::sync::OnceLock::new();

/// Set the character set of the input files, standard input and `getline < file` from
/// `--encoding`. Errors on a name that is no character set; UTF-8 leaves the input as is.
pub fn set_input_encoding(label: &str) -> Result<(), String> {
    let enc = charset(label).ok_or_else(|| {
        format!(
            "unsupported encoding {:?} (expected a character set such as utf-8, gbk, gb18030, \
             big5, shift_jis, euc-kr, latin1, utf-16le or utf-16be)",
            label
        )
    })?;
    if enc != encoding_rs::UTF_8 {
        let _ = INPUT_ENCODING.set(enc);
    }
    Ok(())
}

/// Whether the input is transcoded to UTF-8 (`--encoding` names another character set).
pub fn input_transcoded() -> bool {
    INPUT_ENCODING.get().is_some()
}

/// `input`, transcoded to UTF-8 from the character set of `--encoding` if it is set.
pub fn wrap_input<'a>(input: impl Read + Send + 'a) -> Box<dyn Read + Send + 'a> {
    match INPUT_ENCODING.get() {
        Some(enc) => Box::new(DecodeReader::new(input, enc)),
        None => Box::new(input),
    }
}

/// A reader of the UTF-8 text of `inner`, bytes in a character set: a leading BOM is dropped,
/// malformed sequences become U+FFFD.
pub struct DecodeReader<R> {
    inner: R,
    decoder: encoding_rs::Decoder,
    input: Box<[u8]>,
    in_start: usize,
    in_end: usize,
    eof: bool,
    output: Vec<u8>,
    out_pos: usize,
    done: bool,
}

impl<R: Read> DecodeReader<R> {
    pub fn new(inner: R, encoding: &'static encoding_rs::Encoding) -> Self {
        DecodeReader {
            inner,
            decoder: encoding.new_decoder_with_bom_removal(),
            input: vec![0; 64 << 10].into_boxed_slice(),
            in_start: 0,
            in_end: 0,
            eof: false,
            output: Vec::new(),
            out_pos: 0,
            done: false,
        }
    }
}

impl<R: Read> Read for DecodeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.out_pos < self.output.len() {
                let n = buf.len().min(self.output.len() - self.out_pos);
                buf[..n].copy_from_slice(&self.output[self.out_pos..self.out_pos + n]);
                self.out_pos += n;
                return Ok(n);
            }
            if self.done || buf.is_empty() {
                return Ok(0);
            }
            if self.in_start == self.in_end && !self.eof {
                let n = loop {
                    match self.inner.read(&mut self.input) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        res => break res?,
                    }
                };
                self.in_start = 0;
                self.in_end = n;
                self.eof = n == 0;
            }
            let src = &self.input[self.in_start..self.in_end];
            let cap = self
                .decoder
                .max_utf8_buffer_length(src.len())
                .unwrap_or(src.len() * 3 + 16)
                .max(16);
            self.output.clear();
            self.output.resize(cap, 0);
            self.out_pos = 0;
            let (res, read, written, _) =
                self.decoder.decode_to_utf8(src, &mut self.output, self.eof);
            self.in_start += read;
            self.output.truncate(written);
            if self.eof && res == encoding_rs::CoderResult::InputEmpty {
                self.done = true;
            }
        }
    }
}

/// The formats of `encode`/`decode` that are not character sets.
fn is_byte_format(format: &str) -> bool {
    matches!(
        format,
        "base32"
            | "base32hex"
            | "base58"
            | "base62"
            | "base64"
            | "base85"
            | "base64url"
            | "zlib2base64url"
            | "url"
            | "hex"
            | "hex-base64"
            | "hex-base64url"
            | "base64-hex"
            | "base64url-hex"
    )
}

/// Decode `text` from `format` into raw bytes, which need not be valid UTF-8. A character set
/// name (see [`charset`]) decodes `text`, bytes in that charset, to UTF-8 (a leading BOM is
/// dropped, malformed sequences become U+FFFD). Returns no bytes (with a warning) if the format
/// is unknown or `text` is malformed.
pub fn decode(format: &str, text: impl AsRef<[u8]>) -> Vec<u8> {
    let text = text.as_ref();
    if let Some(enc) = charset(format).filter(|_| !is_byte_format(format)) {
        return enc
            .decode_with_bom_removal(text)
            .0
            .into_owned()
            .into_bytes();
    }
    let text = String::from_utf8_lossy(text);
    match try_decode(format, &text) {
        Ok(text) => text,
        Err(msg) => {
            stdlib_warning("decode", msg);
            Vec::new()
        }
    }
}

fn try_decode(format: &str, text: &str) -> Result<Vec<u8>, String> {
    let bytes = match format {
        "base32" => base32_decode_lenient(&data_encoding::BASE32_NOPAD, text),
        "base32hex" => base32_decode_lenient(&data_encoding::BASE32HEX_NOPAD, text),
        "base58" => text.from_base58().map_err(|e| format!("{:?}", e)),
        "base62" => base62_decode(text).ok_or_else(|| "invalid base62 text".to_string()),
        "base64" => STANDARD_LENIENT.decode(text).map_err(|e| e.to_string()),
        "base85" => base85::decode(text).map_err(|e| e.to_string()),
        "base64url" => URL_SAFE_LENIENT.decode(text).map_err(|e| e.to_string()),
        "zlib2base64url" => URL_SAFE_LENIENT
            .decode(text)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                let mut d = ZlibDecoder::new(bytes.as_slice());
                let mut out = Vec::new();
                d.read_to_end(&mut out)
                    .map(|_| out)
                    .map_err(|e| e.to_string())
            }),
        "url" => Ok(url_decode_binary(text.as_bytes()).into_owned()),
        "hex" => hex::decode(text).map_err(|e| e.to_string()),
        _ => {
            return Err(format!(
                "unsupported format {:?} (expected base32, base58, base62, base64, base64url, \
                 base85, hex, url, zlib2base64url or a character set such as gbk, gb18030, \
                 latin1, utf-16le)",
                format
            ));
        }
    };
    bytes.map_err(|e| format!("{}: {}", format, e))
}

/// Lenient base32 decoding: trailing `=` padding is optional (RFC 4648 output of `base32`, TOTP
/// secrets and most libraries carry it, while `encode` omits it) and lowercase letters are
/// accepted, mirroring the padding-indifferent base64 decoders above.
fn base32_decode_lenient(encoding: &data_encoding::Encoding, text: &str) -> Result<Vec<u8>, String> {
    let unpadded = text.trim_end_matches('=');
    let decoded = if unpadded.bytes().any(|b| b.is_ascii_lowercase()) {
        encoding.decode(unpadded.to_ascii_uppercase().as_bytes())
    } else {
        encoding.decode(unpadded.as_bytes())
    };
    decoded.map_err(|e| e.to_string())
}

pub(crate) fn data_url<'b>(text: &str) -> runtime::StrMap<'b, Str<'b>> {
    let mut map: HashMap<Str, Str> = HashMap::default();
    if text.starts_with("data:") {
        let parts: Vec<&str> = text.splitn(2, ",").collect();
        if parts.len() == 2 {
            let data = parts[1];
            map.insert(Str::from("data"), Str::from(data.to_string()));
            // RFC 2397: data:[<mediatype>][;<param>=<value>]*[;base64],<data>
            // Only a trailing `base64` token is the encoding; everything between
            // the media type and it is kept as parameters.
            let mut metadata: Vec<&str> = parts[0][5..].split(';').collect();
            // RFC 2397: an omitted media type means `text/plain;charset=US-ASCII`, and
            // `data:;charset=utf-8,...` is `text/plain` with that charset
            let mime_type = metadata.remove(0);
            let default_type = mime_type.is_empty();
            let mime_type = if default_type { "text/plain" } else { mime_type };
            map.insert(Str::from("mime_type"), Str::from(mime_type.to_string()));
            if metadata
                .last()
                .is_some_and(|last| last.eq_ignore_ascii_case("base64"))
            {
                metadata.pop();
                map.insert(Str::from("encoding"), Str::from("base64"));
            }
            if !metadata.is_empty() {
                map.insert(Str::from("parameters"), Str::from(metadata.join(";")));
            } else if default_type {
                map.insert(Str::from("parameters"), Str::from("charset=US-ASCII"));
            }
        }
    }
    SharedMap::from(map)
}

static BLOOM_FILTERS: LazyLock<Arc<Mutex<HashMap<String, GrowableBloom>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(HashMap::default())));

pub fn bf_insert(item: &[u8], group: &str) {
    let mut filters = BLOOM_FILTERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let filter = filters
        .entry(group.to_string())
        .or_insert_with(|| GrowableBloomBuilder::new().build());
    filter.insert(item);
}

pub fn bf_contains(item: &[u8], group: &str) -> i64 {
    let filters = BLOOM_FILTERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(filter) = filters.get(group) {
        return filter.contains(item) as i64;
    }
    0
}

pub fn bf_icontains(item: &[u8], group: &str) -> i64 {
    let mut filters = BLOOM_FILTERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let filter = filters
        .entry(group.to_string())
        .or_insert_with(|| GrowableBloomBuilder::new().build());
    if filter.contains(item) {
        1
    } else {
        filter.insert(item);
        0
    }
}

const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Base62 in the format of the `base-62` crate: the bytes, prefixed with `0x01` to keep leading
/// zeros, are a big-endian number written in base 62 with the least significant digit first.
fn base62_encode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut num = Vec::with_capacity(bytes.len() + 1);
    num.push(1u8);
    num.extend_from_slice(bytes);
    let mut result = String::with_capacity(bytes.len() * 4 / 3 + 2);
    let mut start = 0;
    while start < num.len() {
        // divide num[start..] by 62 in place, keeping the remainder
        let mut rem = 0u32;
        for byte in &mut num[start..] {
            let acc = (rem << 8) | *byte as u32;
            *byte = (acc / 62) as u8;
            rem = acc % 62;
        }
        result.push(BASE62_ALPHABET[rem as usize] as char);
        while start < num.len() && num[start] == 0 {
            start += 1;
        }
    }
    result
}

fn base62_decode(text: &str) -> Option<Vec<u8>> {
    // big-endian bytes of the number, without leading zeros
    let mut num: Vec<u8> = Vec::with_capacity(text.len() * 3 / 4 + 1);
    for c in text.bytes().rev() {
        let digit = match c {
            b'0'..=b'9' => c - b'0',
            b'A'..=b'Z' => c - b'A' + 10,
            b'a'..=b'z' => c - b'a' + 36,
            _ => return None,
        };
        // num = num * 62 + digit
        let mut carry = digit as u32;
        for byte in num.iter_mut().rev() {
            let acc = *byte as u32 * 62 + carry;
            *byte = acc as u8;
            carry = acc >> 8;
        }
        while carry > 0 {
            num.insert(0, carry as u8);
            carry >>= 8;
        }
    }
    // drop the 0x01 prefix
    if !num.is_empty() {
        num.remove(0);
    }
    Some(num)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_charsets() {
        // GBK / GB18030 bytes of "中文"
        let gbk = b"\xd6\xd0\xce\xc4";
        assert_eq!(decode("gbk", gbk), "中文".as_bytes());
        assert_eq!(decode("GB18030", gbk), "中文".as_bytes());
        assert_eq!(encode_bytes("gbk", "中文".as_bytes()), gbk);
        assert_eq!(decode("latin1", b"caf\xe9"), "café".as_bytes());
        assert_eq!(encode_bytes("latin1", "café".as_bytes()), b"caf\xe9");
        // UTF-16, with and without a BOM
        assert_eq!(encode_bytes("utf-16le", "hé".as_bytes()), b"h\0\xe9\0");
        assert_eq!(encode_bytes("utf-16be", "h".as_bytes()), b"\0h");
        assert_eq!(decode("utf-16le", b"\xff\xfeh\0\xe9\0"), "hé".as_bytes());
        assert_eq!(decode("utf-16le", b"h\0"), b"h");
        // malformed input is replaced, not dropped
        assert_eq!(decode("utf-8", b"a\xff"), "a\u{FFFD}".as_bytes());
        // byte formats win over charset labels, unknown formats still fail
        assert_eq!(decode("hex", "6869"), b"hi");
        assert!(decode("no-such-charset", "x").is_empty());
    }

    #[test]
    fn test_decode_reader() {
        // "中文\n" in GBK, read one byte at a time so characters straddle reads
        struct OneByte<'a>(&'a [u8]);
        impl Read for OneByte<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let mut out = String::new();
        let gbk = b"\xd6\xd0\xce\xc4\na,\xb1\xb1\n";
        DecodeReader::new(OneByte(gbk), encoding_rs::GBK)
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "中文\na,北\n");
        // UTF-16LE with a BOM, and a truncated last code unit
        let mut out = String::new();
        let utf16 = b"\xff\xfea\0,\0b\0\n\0c";
        DecodeReader::new(&utf16[..], encoding_rs::UTF_16LE)
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "a,b\n\u{FFFD}");
    }

    #[test]
    fn test_base62_roundtrip() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![1],
            vec![0, 0],
            vec![0, 1],
            vec![1, 0],
            vec![0, 0, 0, 1],
            vec![62; 10],
            vec![63; 10],
            vec![0; 10],
            vec![255; 33],
            vec![0xDE, 0xAD, 0xBE, 0xEF],
        ];
        for input in cases {
            let encoded = base62_encode(&input);
            assert_eq!(base62_decode(&encoded), Some(input));
        }
        // values produced by the `base-62` crate
        assert_eq!(base62_encode(&[0xDE, 0xAD, 0xBE, 0xEF]), "JsoUl8");
        assert_eq!(
            base62_encode(b"Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt"),
            "Inj62xrWzFT5RgFoP72ZkfbrMabXdyZeYGijtTt8zuBN4XvHvEw6x2pk2BtdepGle57axcSeY2ixeXqOvwpE2VaEE3pHeeumHvIbZf0qUUxRBg99NrIALFCE"
        );
        assert_eq!(base62_decode("abc-"), None);
        assert_eq!(base62_decode("jSO+uL8"), None);
    }

    #[test]
    fn test_non_utf8() {
        let text = b"caf\xe9x";
        assert_eq!(encode("hex", text), "636166e978");
        assert_eq!(encode("base64", text), "Y2Fm6Xg=");
        assert_eq!(encode("url", text), "caf%E9x");
        assert_eq!(decode("hex", "636166e978"), text);
        assert_eq!(decode("url", "caf%E9x"), text);
    }

    #[test]
    fn test_base32() {
        let text = "Hello";
        let encode_text = encode("base32", text.as_bytes());
        let plain = decode("base32", &encode_text);
        assert_eq!(plain, text.as_bytes());
    }

    #[test]
    fn test_base62() {
        let text = "Hello";
        let encoded_text = encode("base62", text.as_bytes());
        assert_eq!(encoded_text, "Rs8MZpO");
        let text2 = decode("base62", &encoded_text);
        assert_eq!(text2, text.as_bytes());
    }

    #[test]
    fn test_base64() {
        let encode_text = encode("base64", "Hello".as_bytes());
        println!("{}", encode_text);
        assert_eq!(encode_text, "SGVsbG8=")
    }

    #[test]
    fn test_un_base64() {
        let encoded_text = "SGVsbG8=";
        let plain_text = decode("base64", encoded_text);
        assert_eq!(plain_text, b"Hello")
    }

    #[test]
    fn test_base64_decode_padding_optional() {
        assert_eq!(decode("base64", "aGVsbG8"), b"hello");
        assert_eq!(decode("base64", "aGVsbG8="), b"hello");
        assert_eq!(decode("base64url", "aGVsbG8"), b"hello");
        assert_eq!(decode("base64url", "aGVsbG8="), b"hello");
        assert_eq!(encode("base64-hex", b"aGVsbG8"), "68656c6c6f");
        assert_eq!(encode("base64url-hex", b"aGVsbG8="), "68656c6c6f");
        // malformed input is still rejected
        assert!(decode("base64", "aGVsbG8==").is_empty());
        assert!(decode("base64", "a").is_empty());
    }

    #[test]
    fn test_url_encode() {
        let encode_text = encode("url", "Hello World".as_bytes());
        println!("{}", encode_text);
        assert_eq!(encode_text, "Hello%20World")
    }

    #[test]
    fn test_url_decode() {
        let encoded_text = "Hello%20World";
        let plain_text = decode("url", encoded_text);
        assert_eq!(plain_text, b"Hello World")
    }

    #[test]
    fn test_hex2base64() {
        let base64_text = encode(
            "hex-base64",
            "91e1fa4f7c75cfb9a684a2f54f7afdb10740c7177307ab227a618caffe993b05".as_bytes(),
        );
        println!("{}", base64_text);
    }

    #[test]
    fn test_data_url() {
        let text = "data:text/plain;base64,SGVsbG8sIFdvcmxkIQ==";
        let text2 = "data:text/html,%3Ch1%3EHello%2C%20World%21%3C%2Fh1%3E";
        let map = data_url(text);
        let map2 = data_url(text2);
        fn get(m: &runtime::StrMap<'_, Str<'_>>, k: &str) -> String {
            m.get(&Str::from(k.to_string())).as_str().to_string()
        }
        assert_eq!(get(&map, "mime_type"), "text/plain");
        assert_eq!(get(&map, "encoding"), "base64");
        assert_eq!(get(&map, "parameters"), "");
        assert_eq!(get(&map2, "mime_type"), "text/html");
        assert_eq!(get(&map2, "encoding"), "");
        assert_eq!(get(&map2, "data"), "%3Ch1%3EHello%2C%20World%21%3C%2Fh1%3E");

        let map3 = data_url("data:text/plain;charset=utf-8;base64,SGk=");
        assert_eq!(get(&map3, "mime_type"), "text/plain");
        assert_eq!(get(&map3, "encoding"), "base64");
        assert_eq!(get(&map3, "parameters"), "charset=utf-8");
        assert_eq!(get(&map3, "data"), "SGk=");

        // Parameters without base64: no encoding, nothing leaks into it.
        let map4 = data_url("data:text/plain;charset=US-ASCII;foo=bar,Hi");
        assert_eq!(get(&map4, "encoding"), "");
        assert_eq!(get(&map4, "parameters"), "charset=US-ASCII;foo=bar");

        // Empty media type, base64 only.
        let map5 = data_url("data:;base64,SGk=");
        assert_eq!(get(&map5, "mime_type"), "text/plain");
        assert_eq!(get(&map5, "parameters"), "charset=US-ASCII");
        assert_eq!(get(&map5, "encoding"), "base64");
    }

    #[test]
    fn test_zlib_base64() {
        let text = r#"@startuml
Bob -> Alice : hello
@enduml
        "#
        .trim();
        let encoded_text = encode("zlib2base64url", text.as_bytes());
        println!("encode: {}", encoded_text);
        let plain_text = decode("zlib2base64url", &encoded_text);
        assert_eq!(text.as_bytes(), plain_text);
    }

    #[test]
    fn test_bf_insert() {
        bf_insert(b"first", "_");
        assert_eq!(bf_contains(b"first", "_"), 1);
    }

    #[test]
    fn test_icontains() {
        println!("first: {}", bf_icontains(b"first", "_"));
        println!("second: {}", bf_icontains(b"second", "_"));
        println!("first: {}", bf_icontains(b"first", "_"));
    }

    #[test]
    fn test_bloom_filter() {
        use growable_bloom_filter::GrowableBloomBuilder;
        let mut bloom = GrowableBloomBuilder::new().build();
        bloom.insert("first");
        assert!(bloom.contains("first"));
        assert_eq!(bloom.contains("second"), false);
    }

    #[test]
    fn test_base32hex() {
        let text = "Hello";
        let encoded_text = encode("base32hex", text.as_bytes());
        let plain_text = decode("base32hex", &encoded_text);
        assert_eq!(plain_text, text.as_bytes());
    }

    #[test]
    fn test_base32_decode_lenient() {
        // encode stays unpadded
        assert_eq!(encode("base32", b"foo"), "MZXW6");
        // unpadded, RFC 4648 padded, and lowercase input all decode
        assert_eq!(decode("base32", "MZXW6"), b"foo");
        assert_eq!(decode("base32", "MZXW6==="), b"foo");
        assert_eq!(decode("base32", "MY======"), b"f");
        assert_eq!(decode("base32", "mzxw6==="), b"foo");
        assert_eq!(decode("base32", "NBSWY3DP"), b"hello");
        assert_eq!(decode("base32hex", "CPNMU==="), b"foo");
        assert_eq!(decode("base32hex", "cpnmu"), b"foo");
        assert_eq!(decode("base32", ""), b"");
        // still rejected: characters outside the alphabet, padding in the middle
        assert_eq!(decode("base32", "MZXW6!"), b"");
        assert_eq!(decode("base32", "MZ==XW6"), b"");
    }

    #[test]
    fn test_base85() {
        let text = "Hello";
        let encoded_text = base85::encode(text.as_bytes());
        println!("{}", encoded_text);
        let bytes = base85::decode(&encoded_text).unwrap();
        let plain_text = String::from_utf8(bytes).unwrap();
        assert_eq!(plain_text, text);
    }
}
