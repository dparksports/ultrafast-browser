//! Networking: http(s) via reqwest (rustls), file://, charset detection,
//! URL resolution for links, the resource loader (cookies, cache,
//! certificate exceptions), a general request API, the WebSocket client's
//! handshake and frame codec, and origin-scoped storage.

mod base64;
mod cache;
mod cookies;
mod loader;
mod redirect;
mod sha1;
mod storage;
mod websocket;
mod ws_stream;

use std::io::Read;
use std::sync::OnceLock;

use encoding_rs::Encoding;

pub use loader::{decode_data_url, http_get, LoadError, Loader, Resource};
pub use request::{http_request, Request};
// `request` is a public module, not only re-exported, because its `Response`
// cannot go by that name at the root: `fetch` already returns one.
pub mod request;
pub use storage::{storage_origin, Storage, StorageError};
pub use websocket::{
    encode_close, encode_frame, handshake_request, validate_handshake_response, Frame,
    FrameDecoder, Opcode, WsError, MAX_MESSAGE_BYTES,
};
pub use ws_stream::{
    connect as websocket_connect, TransportError, WsConnection, WsEvent, WsMessage, WsSender,
};

#[derive(Debug, Clone)]
pub struct Response {
    pub url: String,
    pub status: u16,
    pub body: String,
    pub content_type: String,
}

impl Response {
    pub fn is_html(&self) -> bool {
        self.content_type.contains("text/html")
            || self.content_type.is_empty()
            || self.content_type.starts_with("text/plain") && looks_like_html(&self.body)
    }
}

pub fn looks_like_html(body: &str) -> bool {
    let head = body.trim_start().to_ascii_lowercase();
    head.starts_with("<!doctype") || head.starts_with("<html")
}

/// `User-Agent` of every client the crate builds.
const USER_AGENT: &str = concat!(
    "ultrafast-browser/",
    env!("CARGO_PKG_VERSION"),
    " (+rust engine)"
);

/// The one place a reqwest client is configured. Every client shares these
/// defaults; only the TLS verification and the redirect policy differ between
/// the two instances.
fn client_builder() -> reqwest::blocking::ClientBuilder {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("*/*"),
    );
    headers.insert(
        reqwest::header::ACCEPT_LANGUAGE,
        reqwest::header::HeaderValue::from_static("en"),
    );
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .timeout(std::time::Duration::from_secs(20))
}

fn client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| client_builder().build().expect("reqwest client"))
}

/// Shared client that skips TLS verification: for hosts the user accepted the
/// risk for only (`Loader::allow_invalid_certs_for`). Its redirect policy
/// keeps it on the scheme, host and port it was trusted for; the strict
/// client keeps reqwest's default one.
fn client_accepting_invalid_certs() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        client_builder()
            .danger_accept_invalid_certs(true)
            .redirect(redirect::policy())
            .build()
            .expect("reqwest client")
    })
}

/// Fetch a document (http/https/file). Charset from header, then <meta>,
/// then UTF-8 lossy.
pub fn fetch(url_str: &str) -> Result<Response, String> {
    let url = url::Url::parse(url_str).map_err(|e| format!("bad url {url_str:?}: {e}"))?;
    match url.scheme() {
        "http" | "https" => {
            let resp = client()
                .get(url.clone())
                .send()
                .map_err(|e| format!("fetch {url}: {e}"))?;
            let status = resp.status().as_u16();
            let final_url = resp.url().to_string();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let bytes = resp.bytes().map_err(|e| format!("read {url}: {e}"))?;
            let body = decode_body(&bytes, &content_type);
            Ok(Response {
                url: final_url,
                status,
                body,
                content_type,
            })
        }
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|_| format!("bad file url: {url}"))?;
            let mut f = std::fs::File::open(&path).map_err(|e| format!("open {path:?}: {e}"))?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)
                .map_err(|e| format!("read {path:?}: {e}"))?;
            let body = decode_body(&bytes, "");
            Ok(Response {
                url: url.to_string(),
                status: 200,
                body,
                content_type: "text/html".into(),
            })
        }
        other => Err(format!("unsupported scheme: {other}")),
    }
}

/// Decode bytes to a String. Priority: BOM, charset= in content-type,
/// <meta charset> sniff, UTF-8 lossy.
pub fn decode_body(bytes: &[u8], content_type: &str) -> String {
    // BOM
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return encoding_rs::UTF_16LE.decode(&bytes[2..]).0.into_owned();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return encoding_rs::UTF_16BE.decode(&bytes[2..]).0.into_owned();
    }
    // header charset
    let lower_ct = content_type.to_ascii_lowercase();
    if let Some(pos) = lower_ct.find("charset=") {
        let rest = &content_type[pos + 8..];
        let name: String = rest
            .trim_start_matches(['=', ' ', '"', '\''])
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if let Some(enc) = Encoding::for_label(name.as_bytes()) {
            return enc.decode(bytes).0.into_owned();
        }
    }
    // <meta charset=...> in the first 2048 bytes (ASCII-compatible sniff)
    let sniff_lossy = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    for needle in ["charset=", "charset ="] {
        if let Some(pos) = sniff_lossy.find(needle) {
            let rest = &sniff_lossy[pos + needle.len()..];
            let name: String = rest
                .trim_start_matches(['"', '\'', ' ', '='])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if let Some(enc) = Encoding::for_label(name.as_bytes()) {
                return enc.decode(bytes).0.into_owned();
            }
        }
    }
    // try strict UTF-8, fall back to windows-1252-ish lossy
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            decoded.into_owned()
        }
    }
}

/// Resolve a possibly-relative href against a base URL.
pub fn resolve(base: &str, href: &str) -> Option<String> {
    let base = url::Url::parse(base).ok()?;
    // Url::join applies a bare fragment to the base, replacing any it has
    base.join(href).ok().map(|u| u.to_string())
}

/// Guess a content type for file:// responses by extension.
pub fn mime_from_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".bmp") {
        "image/bmp"
    } else {
        "text/html"
    }
}

/// Fixed-seed xorshift, so that the smoke tests which feed pseudo-random
/// input to the decoders are reproducible.
#[cfg(test)]
pub(crate) struct XorShift(pub(crate) u64);

#[cfg(test)]
impl XorShift {
    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// A number below `bound`, which is at least 1.
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_charset_from_header() {
        let latin1 = b"caf\xE9 ol\xE9";
        let out = decode_body(latin1, "text/html; charset=windows-1252");
        assert_eq!(out, "café olé");
        let out = decode_body(latin1, "text/html; charset=iso-8859-1");
        assert_eq!(out, "café olé");
    }

    #[test]
    fn decodes_meta_sniff() {
        let bytes = b"<html><head><meta charset=\"gb2312\"></head></html>".to_vec();
        // gb2312 for a UTF-8 doc would produce replacement chars but must not crash
        let _ = decode_body(&bytes, "");
        let mut utf16le: Vec<u8> = vec![0xFF, 0xFE]; // LE BOM required for detection
        for c in "<html>hi</html>".encode_utf16() {
            utf16le.extend_from_slice(&c.to_le_bytes());
        }
        assert_eq!(decode_body(&utf16le, ""), "<html>hi</html>");
    }

    #[test]
    fn utf8_bom() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("héllo".as_bytes());
        assert_eq!(decode_body(&bytes, ""), "héllo");
    }

    #[test]
    fn resolve_relative() {
        let base = "https://example.com/a/b/page.html";
        assert_eq!(
            resolve(base, "other.html").as_deref(),
            Some("https://example.com/a/b/other.html")
        );
        assert_eq!(
            resolve(base, "/root.html").as_deref(),
            Some("https://example.com/root.html")
        );
        assert_eq!(
            resolve(base, "https://other.com/x").as_deref(),
            Some("https://other.com/x")
        );
        assert_eq!(
            resolve(base, "#frag").as_deref(),
            Some("https://example.com/a/b/page.html#frag")
        );
        assert_eq!(resolve("not a url", base), None);
    }

    #[test]
    fn resolve_replaces_the_base_fragment() {
        assert_eq!(
            resolve("https://example.com/page#old", "#new").as_deref(),
            Some("https://example.com/page#new")
        );
        assert_eq!(
            resolve("https://example.com/page?a=1#old", "other.html").as_deref(),
            Some("https://example.com/other.html")
        );
        assert_eq!(
            resolve("https://example.com/page?a=1#old", "#new").as_deref(),
            Some("https://example.com/page?a=1#new")
        );
    }

    #[test]
    fn user_agent_carries_the_crate_version() {
        assert_eq!(
            USER_AGENT,
            concat!(
                "ultrafast-browser/",
                env!("CARGO_PKG_VERSION"),
                " (+rust engine)"
            )
        );
    }

    #[test]
    fn html_detection() {
        assert!(looks_like_html("  <!DOCTYPE html><html>"));
        assert!(looks_like_html("<html lang=en>"));
        assert!(!looks_like_html("just text"));
        assert!(!looks_like_html("<p>fragment</p>"));
    }

    #[test]
    fn mime_by_extension() {
        assert_eq!(mime_from_path("C:\\pics\\Shot.PNG"), "image/png");
        assert_eq!(mime_from_path("/a/b.jpeg"), "image/jpeg");
        assert_eq!(mime_from_path("/a/b.css"), "text/html");
    }

    #[test]
    fn file_scheme() {
        // write a temp file next to the crate
        let dir = std::env::temp_dir().join("uf-net-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("page.html");
        std::fs::write(&path, "<p>from disk</p>").unwrap();
        let url = url::Url::from_file_path(&path).unwrap();
        let resp = fetch(url.as_str()).expect("file fetch");
        assert_eq!(resp.status, 200);
        assert!(resp.body.contains("from disk"));
    }

    #[test]
    fn unsupported_scheme_errors() {
        assert!(fetch("ftp://example.com/x").is_err());
    }

    #[test]
    #[ignore] // needs network
    fn https_fetch() {
        let resp = fetch("https://example.com/").expect("network");
        assert_eq!(resp.status, 200);
        assert!(resp.body.contains("Example Domain"));
    }

    impl XorShift {
        /// A random string of URL- and header-ish characters.
        fn string(&mut self, max_len: usize) -> String {
            const ALPHABET: &[u8] =
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:/?#.%@&=-_~+,[]!;=\" ";
            (0..self.below(max_len + 1))
                .map(|_| char::from(ALPHABET[self.below(ALPHABET.len())]))
                .collect()
        }
    }

    #[test]
    fn fuzz_smoke() {
        let started = std::time::Instant::now();
        let mut rng = XorShift(0x2545_F491_4F6C_DD1D);
        for _ in 0..20_000 {
            // some inputs start with a byte-order mark (any length may follow it)
            let bom: &[u8] = match rng.below(8) {
                0 => &[0xEF, 0xBB, 0xBF],
                1 => &[0xFF, 0xFE],
                2 => &[0xFE, 0xFF],
                _ => &[],
            };
            let mut bytes = bom.to_vec();
            bytes.extend((0..rng.below(512)).map(|_| (rng.next() >> 33) as u8));
            if rng.below(4) == 0 {
                bytes
                    .extend_from_slice(format!("<meta charset=\"{}\">", rng.string(12)).as_bytes());
            }
            let content_type = match rng.below(4) {
                0 => format!("text/html; charset={}", rng.string(12)),
                1 => String::new(),
                _ => rng.string(24),
            };
            decode_body(&bytes, &content_type);
            resolve(&rng.string(48), &rng.string(48));
            let data = match rng.below(3) {
                0 => format!("data:{}", rng.string(64)),
                1 => format!("data:;base64,{}", rng.string(64)),
                _ => format!("DATA:text/html,{}", rng.string(64)),
            };
            let _ = decode_data_url(&data);
        }
        eprintln!("fuzz smoke: 20,000 rounds in {:?}", started.elapsed());
    }
}
