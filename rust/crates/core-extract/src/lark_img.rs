use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use aes_gcm::aead::consts::U12;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, REFERER, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::Url;

pub const IMG_MAX: usize = 12_000_000;
pub const IMG_FETCH_TIMEOUT_SECS: u64 = 15;
pub const LARK_FILE_HOST: &str = "internal-api-lark-file.feishu.cn";

type Aes192Gcm = AesGcm<aes_gcm::aes::Aes192, U12>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PbValue {
    Varint(u64),
    Bytes(Vec<u8>),
}

fn lark_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^img_[A-Za-z0-9_.-]+$").unwrap())
}

/// Identifies PNG / JPEG / GIF / WebP from leading magic bytes.
pub fn sniff_img(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("jpg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// Decodes and validates a base64-encoded image payload (<= 12 MB, valid image magic).
pub fn decode_img_b64(raw: &str) -> Result<(Vec<u8>, &'static str), String> {
    if raw.is_empty() {
        return Err("图片数据不对".to_string());
    }
    if raw.len() > IMG_MAX * 4 / 3 + 1024 {
        return Err(format!("这张超过 {} MB 了", IMG_MAX / 1024 / 1024));
    }
    let blob = STANDARD
        .decode(raw)
        .map_err(|_| "图片数据不对".to_string())?;
    finish_img_blob(blob)
}

fn finish_img_blob(blob: Vec<u8>) -> Result<(Vec<u8>, &'static str), String> {
    if blob.is_empty() {
        return Err("图片是空的".to_string());
    }
    if blob.len() > IMG_MAX {
        return Err(format!(
            "这张 {} MB，上限 {} MB",
            blob.len() / 1024 / 1024,
            IMG_MAX / 1024 / 1024
        ));
    }
    let ext = sniff_img(&blob).ok_or_else(|| "只收 png / jpg / gif / webp".to_string())?;
    Ok((blob, ext))
}

fn read_varint(raw: &[u8], i: &mut usize) -> Option<u64> {
    let mut v: u64 = 0;
    let mut shift: u32 = 0;
    while *i < raw.len() {
        let b = raw[*i];
        *i += 1;
        if shift < 64 {
            v |= ((b & 0x7F) as u64) << shift;
        }
        shift = shift.saturating_add(7);
        if b < 0x80 {
            return Some(v);
        }
    }
    Some(v)
}

/// Minimal protobuf decoder supporting varint (wire type 0) and length-delimited (wire type 2) fields.
pub fn parse_pb_map(raw: &[u8]) -> HashMap<u32, PbValue> {
    let mut out = HashMap::new();
    let mut i = 0usize;
    let n = raw.len();
    while i < n {
        let Some(tag) = read_varint(raw, &mut i) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                if let Some(v) = read_varint(raw, &mut i) {
                    out.insert(field_num, PbValue::Varint(v));
                }
            }
            2 => {
                let Some(len_u64) = read_varint(raw, &mut i) else {
                    break;
                };
                let len = usize::try_from(len_u64).unwrap_or(usize::MAX);
                let end = i.saturating_add(len).min(n);
                out.insert(field_num, PbValue::Bytes(raw[i..end].to_vec()));
                i = end;
            }
            _ => break,
        }
    }
    out
}

fn decode_b64_flexible(raw: &str) -> Option<Vec<u8>> {
    let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD
        .decode(&clean)
        .or_else(|_| STANDARD_NO_PAD.decode(&clean))
        .or_else(|_| URL_SAFE.decode(&clean))
        .or_else(|_| URL_SAFE_NO_PAD.decode(&clean))
        .ok()
}

/// Extracts `(aes_key, 12_byte_nonce)` from a base64-encoded Lark/Feishu `crypto` protobuf parameter.
pub fn lark_crypto_parts(raw64: &str) -> Option<(Vec<u8>, [u8; 12])> {
    if raw64.is_empty() {
        return None;
    }
    let decoded = decode_b64_flexible(raw64)?;
    let outer = parse_pb_map(&decoded);
    let inner_bytes = match outer.get(&2) {
        Some(PbValue::Bytes(b)) => b,
        _ => return None,
    };
    let inner = parse_pb_map(inner_bytes);
    let key = match inner.get(&1) {
        Some(PbValue::Bytes(b)) if matches!(b.len(), 16 | 24 | 32) => b.clone(),
        _ => return None,
    };
    let nonce = match inner.get(&2) {
        Some(PbValue::Bytes(b)) if b.len() == 12 => {
            let mut arr = [0u8; 12];
            arr.copy_from_slice(b);
            arr
        }
        _ => return None,
    };
    Some((key, nonce))
}

/// Decrypts AES-GCM (`ciphertext || 16-byte tag`) with a 128/192/256-bit key and 12-byte nonce.
pub fn aes_gcm_decrypt(key: &[u8], nonce: &[u8], blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() < 17 || nonce.len() != 12 {
        return None;
    }
    let nonce = Nonce::from_slice(nonce);
    match key.len() {
        16 => Aes128Gcm::new_from_slice(key)
            .ok()?
            .decrypt(nonce, blob)
            .ok(),
        24 => Aes192Gcm::new_from_slice(key)
            .ok()?
            .decrypt(nonce, blob)
            .ok(),
        32 => Aes256Gcm::new_from_slice(key)
            .ok()?
            .decrypt(nonce, blob)
            .ok(),
        _ => None,
    }
}

/// Validates and strips `_MIDDLE_WEBP` from a Lark image key.
pub fn lark_img_key(raw: &str) -> String {
    let mut key = raw.trim();
    if let Some(stripped) = key.strip_suffix("_MIDDLE_WEBP") {
        key = stripped;
    }
    if lark_key_re().is_match(key) {
        key.to_string()
    } else {
        String::new()
    }
}

fn form_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, name: &str) -> String {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if form_decode(k) == name {
            return form_decode(v);
        }
    }
    String::new()
}

/// Normalizes a Lark `native-resource://`, `imkey://`, or Feishu CDN URL into `(https_url, crypto)`.
pub fn lark_normalize_img_url(url: &str) -> (String, String) {
    let url = url.trim();
    if url.is_empty() {
        return (String::new(), String::new());
    }
    let Some((scheme_raw, rest)) = url.split_once(':') else {
        return (String::new(), String::new());
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let without_frag = rest.split('#').next().unwrap_or("");
    let (auth_and_path, query) = match without_frag.split_once('?') {
        Some((ap, q)) => (ap, q),
        None => (without_frag, ""),
    };
    let crypto = query_param(query, "crypto");
    let mut key = lark_img_key(&query_param(query, "key"));

    if scheme == "native-resource" || scheme == "imkey" {
        if key.is_empty() {
            // Preserve exact original casing of image key in host/path.
            let body = auth_and_path.strip_prefix("//").unwrap_or(auth_and_path);
            let last_seg = body.trim_start_matches('/').rsplit('/').next().unwrap_or("");
            key = lark_img_key(last_seg);
        }
        if key.is_empty() {
            return (String::new(), String::new());
        }
        return (
            format!("https://{}/static-resource/v1/{}", LARK_FILE_HOST, key),
            crypto,
        );
    }

    if scheme == "http" || scheme == "https" {
        let Ok(parsed) = Url::parse(url) else {
            return (String::new(), String::new());
        };
        let Some(host) = parsed.host_str() else {
            return (String::new(), String::new());
        };
        if key.is_empty() {
            if let Some(last) = parsed.path().split('/').filter(|s| !s.is_empty()).last() {
                key = lark_img_key(last);
            }
        }
        if !key.is_empty() && host.to_ascii_lowercase().contains("feishu") {
            return (
                format!("https://{}/static-resource/v1/{}", LARK_FILE_HOST, key),
                crypto,
            );
        }
        return (url.to_string(), crypto);
    }

    (String::new(), String::new())
}

/// Attempts AES-GCM decryption if `blob` is not already a recognized image and `crypto` is provided.
pub fn maybe_lark_decrypt(blob: Vec<u8>, crypto: &str) -> Vec<u8> {
    if blob.is_empty() || sniff_img(&blob).is_some() || crypto.is_empty() {
        return blob;
    }
    let Some((key, nonce)) = lark_crypto_parts(crypto) else {
        return blob;
    };
    match aes_gcm_decrypt(&key, &nonce, &blob) {
        Some(pt) if !pt.is_empty() => pt,
        _ => blob,
    }
}

/// Downloads an HTTP/HTTPS or Lark encrypted image URL, blocking non-HTTP(S) schemes/redirects
/// and enforcing the 12 MB size cap.
pub fn fetch_img_url(raw_url: &str) -> Result<(Vec<u8>, &'static str), String> {
    let raw_url = raw_url.trim();
    let lower_scheme = raw_url
        .split_once(':')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();

    let (fetch_url, crypto) = if lower_scheme == "native-resource" || lower_scheme == "imkey" {
        let (u, c) = lark_normalize_img_url(raw_url);
        if u.is_empty() {
            return Err("只收 http / https 图片地址".to_string());
        }
        (u, c)
    } else if lower_scheme == "http" || lower_scheme == "https" {
        let parsed = Url::parse(raw_url).map_err(|_| "只收 http / https 图片地址".to_string())?;
        let host = parsed
            .host_str()
            .ok_or_else(|| "只收 http / https 图片地址".to_string())?;
        if host.to_ascii_lowercase().contains("feishu")
            && parsed.path().contains("static-resource")
        {
            let (u, c) = lark_normalize_img_url(raw_url);
            if u.is_empty() {
                return Err("只收 http / https 图片地址".to_string());
            }
            (u, c)
        } else {
            let c = parsed
                .query()
                .map(|q| query_param(q, "crypto"))
                .unwrap_or_default();
            (raw_url.to_string(), c)
        }
    } else {
        return Err("只收 http / https 图片地址".to_string());
    };

    let parsed = Url::parse(&fetch_url).map_err(|_| "只收 http / https 图片地址".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("只收 http / https 图片地址".to_string());
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
        ),
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("image/avif,image/webp,image/apng,image/*,*/*;q=0.8"),
    );

    let host_low = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host_low.contains("feishu")
        || host_low.contains("larksuite")
        || host_low.ends_with(".lark.com")
        || host_low.contains("larkoffice")
    {
        headers.insert(REFERER, HeaderValue::from_static("https://www.feishu.cn/"));
    }

    let redirect_policy = Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if matches!(attempt.url().scheme(), "http" | "https") {
            attempt.follow()
        } else {
            attempt.error("non-http redirect blocked")
        }
    });

    let client = Client::builder()
        .timeout(Duration::from_secs(IMG_FETCH_TIMEOUT_SECS))
        .redirect(redirect_policy)
        .default_headers(headers)
        .build()
        .map_err(|_| "拉不下来这张图".to_string())?;

    let mut resp = client
        .get(&fetch_url)
        .send()
        .map_err(|_| "拉不下来这张图".to_string())?;

    let status = resp.status().as_u16();
    if !(200..400).contains(&status) {
        return Err("拉不下来这张图".to_string());
    }
    if !matches!(resp.url().scheme(), "http" | "https") {
        return Err("这个地址不是图片".to_string());
    }

    let mut blob = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = resp
            .read(&mut buf)
            .map_err(|_| "拉不下来这张图".to_string())?;
        if n == 0 {
            break;
        }
        if blob.len() + n > IMG_MAX {
            return Err(format!("这张超过 {} MB 了", IMG_MAX / 1024 / 1024));
        }
        blob.extend_from_slice(&buf[..n]);
    }

    let blob = maybe_lark_decrypt(blob, &crypto);
    finish_img_blob(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_pb_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_pb_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
        encode_pb_varint(((field as u64) << 3) | 2, out);
        encode_pb_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    #[test]
    fn test_sniff_img_and_decode_b64() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let jpg = b"\xff\xd8\xff\xe0\x00\x10JFIF";
        let gif = b"GIF89a\x01\x00";
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";

        assert_eq!(sniff_img(png), Some("png"));
        assert_eq!(sniff_img(jpg), Some("jpg"));
        assert_eq!(sniff_img(gif), Some("gif"));
        assert_eq!(sniff_img(webp), Some("webp"));
        assert_eq!(sniff_img(b"not an image"), None);

        let b64 = STANDARD.encode(png);
        let (decoded, ext) = decode_img_b64(&b64).unwrap();
        assert_eq!(decoded, png);
        assert_eq!(ext, "png");

        assert!(decode_img_b64("not!!base64").is_err());
        assert!(decode_img_b64(&STANDARD.encode(b"plain text")).is_err());
    }

    #[test]
    fn test_protobuf_and_aes_256_gcm_roundtrip() {
        let key = [0x42u8; 32];
        let nonce = [0x11u8; 12];
        let plaintext = b"\x89PNG\r\n\x1a\nhello_lark_encrypted_png";

        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce), plaintext.as_ref())
            .unwrap();

        let mut inner = Vec::new();
        encode_pb_bytes(1, &key, &mut inner);
        encode_pb_bytes(2, &nonce, &mut inner);
        let mut outer = Vec::new();
        encode_pb_varint((1 << 3) | 0, &mut outer);
        encode_pb_varint(1, &mut outer);
        encode_pb_bytes(2, &inner, &mut outer);

        let pb = parse_pb_map(&outer);
        assert_eq!(pb.get(&1), Some(&PbValue::Varint(1)));
        assert_eq!(pb.get(&2), Some(&PbValue::Bytes(inner.clone())));

        let crypto_b64 = STANDARD.encode(&outer);
        let (k, n) = lark_crypto_parts(&crypto_b64).unwrap();
        assert_eq!(k, key);
        assert_eq!(n, nonce);

        let decrypted = aes_gcm_decrypt(&k, &n, &ciphertext).unwrap();
        assert_eq!(decrypted, plaintext);

        let decrypted2 = maybe_lark_decrypt(ciphertext, &crypto_b64);
        assert_eq!(decrypted2, plaintext);
        assert_eq!(sniff_img(&decrypted2), Some("png"));
    }

    #[test]
    fn test_lark_normalize_img_url_and_scheme_reject() {
        let (u, c) = lark_normalize_img_url(
            "native-resource://img_v2_AbC123_MIDDLE_WEBP?crypto=abc%2Bdef%3D",
        );
        assert_eq!(
            u,
            "https://internal-api-lark-file.feishu.cn/static-resource/v1/img_v2_AbC123"
        );
        assert_eq!(c, "abc+def=");

        let (u2, c2) = lark_normalize_img_url(
            "https://internal-api-drive-stream.feishu.cn/static-resource/v1/img_v3_999?crypto=XYZ",
        );
        assert_eq!(
            u2,
            "https://internal-api-lark-file.feishu.cn/static-resource/v1/img_v3_999"
        );
        assert_eq!(c2, "XYZ");

        assert!(fetch_img_url("file:///etc/passwd").is_err());
        assert!(fetch_img_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_aes_128_192_gcm_and_tamper_rejected() {
        let nonce = [0x22u8; 12];
        let pt = b"secret image payload";

        let k16 = [0x11u8; 16];
        let ct16 = Aes128Gcm::new_from_slice(&k16)
            .unwrap()
            .encrypt(Nonce::from_slice(&nonce), pt.as_ref())
            .unwrap();
        assert_eq!(aes_gcm_decrypt(&k16, &nonce, &ct16).as_deref(), Some(pt.as_slice()));

        let k24 = [0x33u8; 24];
        let mut ct24 = Aes192Gcm::new_from_slice(&k24)
            .unwrap()
            .encrypt(Nonce::from_slice(&nonce), pt.as_ref())
            .unwrap();
        assert_eq!(aes_gcm_decrypt(&k24, &nonce, &ct24).as_deref(), Some(pt.as_slice()));

        // Flip a tag bit -> must fail authentication.
        let last = ct24.len() - 1;
        ct24[last] ^= 0x01;
        assert_eq!(aes_gcm_decrypt(&k24, &nonce, &ct24), None);
    }

    #[test]
    fn test_fetch_img_url_local_http_and_redirect_guard() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRtest".to_vec();
        let key = [0x5Au8; 32];
        let nonce = [0xA5u8; 12];
        let enc_png = Aes256Gcm::new_from_slice(&key)
            .unwrap()
            .encrypt(Nonce::from_slice(&nonce), png.as_ref())
            .unwrap();

        let mut inner = Vec::new();
        encode_pb_bytes(1, &key, &mut inner);
        encode_pb_bytes(2, &nonce, &mut inner);
        let mut outer = Vec::new();
        encode_pb_bytes(2, &inner, &mut outer);
        let crypto_b64 = STANDARD.encode(&outer);
        let crypto_pct = crypto_b64
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let png_clone = png.clone();
        let enc_clone = enc_png.clone();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/plain.png") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_clone.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&png_clone);
                } else if first_line.contains("/enc.bin") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        enc_clone.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&enc_clone);
                } else {
                    let hdr = "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(hdr.as_bytes());
                }
            }
        });

        let (b1, ext1) = fetch_img_url(&format!("http://{}/plain.png", addr)).unwrap();
        assert_eq!(b1, png);
        assert_eq!(ext1, "png");

        let (b2, ext2) =
            fetch_img_url(&format!("http://{}/enc.bin?crypto={}", addr, crypto_pct)).unwrap();
        assert_eq!(b2, png);
        assert_eq!(ext2, "png");

        let redir_err = fetch_img_url(&format!("http://{}/redir", addr));
        assert!(redir_err.is_err());

        let _ = server.join();
    }
}
