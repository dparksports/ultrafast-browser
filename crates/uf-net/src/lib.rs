//! Networking: http(s) via reqwest (rustls), file://, charset detection,
//! URL resolution for links.

use std::io::Read;
use std::sync::OnceLock;

use encoding_rs::Encoding;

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

fn looks_like_html(body: &str) -> bool {
    let head = body.trim_start().to_ascii_lowercase();
    head.starts_with("<!doctype") || head.starts_with("<html")
}

fn client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .user_agent("ultrafast-browser/0.1 (+rust engine)")
            .timeout(std::time::Duration::from_secs(20))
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
    if href.starts_with('#') {
        return Some(format!("{base}{href}"));
    }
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
}
