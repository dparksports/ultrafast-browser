//! Resource loader: a blocking GET for http(s), file and data URLs, response
//! metadata, TLS error classification, and the UI-thread `Loader` (cookie
//! jar, cache, per-host certificate exceptions).

use std::error::Error as StdError;
use std::fmt;
use std::time::{Instant, SystemTime};

use crate::cache::ResourceCache;
use crate::client;
use crate::client_accepting_invalid_certs;
use crate::cookies::CookieStore;
use crate::decode_body;
use crate::mime_from_path;
use crate::redirect;

/// A fetched resource: final URL, status, response headers (names lowercased,
/// one entry per header line, e.g. several set-cookie), raw (decompressed)
/// body bytes.
#[derive(Debug, Clone)]
pub struct Resource {
    pub url: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub bytes: Vec<u8>,
}

impl Resource {
    /// First value of the named header; names compare case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The media type only, without parameters: `text/html; charset=utf-8`
    /// gives `text/html`.
    pub fn content_type(&self) -> Option<&str> {
        let media = self
            .header("content-type")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        (!media.is_empty()).then_some(media)
    }

    /// The body as text, decoded with the Content-Type header's charset.
    pub fn text(&self) -> String {
        decode_body(&self.bytes, self.header("content-type").unwrap_or(""))
    }
}

#[derive(Debug, Clone)]
pub enum LoadError {
    /// TLS certificate validation failed (the user may override per host).
    Certificate(String),
    Timeout(String),
    /// connection refused / DNS / network failure
    Connection(String),
    /// unsupported scheme, bad URL, unreadable file
    Unsupported(String),
    Other(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (label, detail) = match self {
            Self::Certificate(detail) => ("certificate check failed", detail),
            Self::Timeout(detail) => ("request timed out", detail),
            Self::Connection(detail) => ("connection failed", detail),
            Self::Unsupported(detail) => ("cannot load", detail),
            Self::Other(detail) => ("load failed", detail),
        };
        write!(f, "{label}: {detail}")
    }
}

impl StdError for LoadError {}

/// Text the TLS stacks leave in an error chain when the server certificate was
/// rejected. Matched on letters and digits only, lowercased: `BadCertificate`,
/// `bad-certificate` and `bad certificate` are one marker, and so are
/// `alert: CertificateUnknown` and "alert certificate".
const CERTIFICATE_ERROR_MARKERS: &[&str] = &[
    "invalid peer certificate",
    "certificate verify failed",
    "bad certificate",
    "unknown ca",
    "certificate expired",
    "certificate is validly signed but",
    "alert certificate",
    "not valid for name",
    "cert unknown",
];

/// Blocking GET with a shared client. `cookie_header` is sent as the Cookie
/// header when non-empty. `allow_invalid_certs` disables TLS verification
/// (only after the user accepted the risk for that host). Handles http,
/// https, file: and data: URLs; follows redirects.
///
/// With `allow_invalid_certs`, a redirect is only followed while it stays on
/// the scheme, host and port the exception was granted for. One that leads
/// elsewhere is not followed with verification off: it comes back as
/// `LoadError::Unsupported` naming the target, so that the user can decide
/// about the other host separately.
pub fn http_get(
    url: &str,
    cookie_header: &str,
    allow_invalid_certs: bool,
) -> Result<Resource, LoadError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| LoadError::Unsupported(format!("bad url {url:?}: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => http_get_over_network(&parsed, cookie_header, allow_invalid_certs),
        "file" => load_file(&parsed),
        "data" => decode_data_url(url).map(|(mime, bytes)| Resource {
            url: url.to_string(),
            status: 200,
            headers: vec![("content-type".to_string(), mime)],
            bytes,
        }),
        other => Err(LoadError::Unsupported(format!(
            "unsupported scheme: {other}"
        ))),
    }
}

fn http_get_over_network(
    url: &url::Url,
    cookie_header: &str,
    allow_invalid_certs: bool,
) -> Result<Resource, LoadError> {
    let client = if allow_invalid_certs {
        client_accepting_invalid_certs()
    } else {
        client()
    };
    let mut request = client.get(url.clone());
    if !cookie_header.is_empty() {
        request = request.header(reqwest::header::COOKIE, cookie_header);
    }
    let response = request.send().map_err(|e| classify(&e))?;
    // the certificate-exception client stays on the origin it was trusted
    // for: a redirect away from it comes back as the 3xx response itself
    if allow_invalid_certs {
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        if let Some(target) = redirect::redirect_target(status, response.url(), location) {
            return Err(LoadError::Unsupported(format!(
                "redirect to another host is not followed with a certificate exception: {target}"
            )));
        }
    }
    let status = response.status().as_u16();
    let url = response.url().to_string();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let bytes = response.bytes().map_err(|e| classify(&e))?;
    Ok(Resource {
        url,
        status,
        headers,
        bytes: bytes.to_vec(),
    })
}

fn load_file(url: &url::Url) -> Result<Resource, LoadError> {
    let path = url
        .to_file_path()
        .map_err(|_| LoadError::Unsupported(format!("bad file url: {url}")))?;
    let bytes = std::fs::read(&path)
        .map_err(|e| LoadError::Unsupported(format!("open {}: {e}", path.display())))?;
    let mime = mime_from_path(&path.to_string_lossy());
    Ok(Resource {
        url: url.to_string(),
        status: 200,
        headers: vec![("content-type".to_string(), mime.to_string())],
        bytes,
    })
}

/// Decode a `data:` URL into its media type (defaulting to `text/plain`) and
/// bytes. Supports base64 and percent-encoded bodies.
pub fn decode_data_url(url: &str) -> Result<(String, Vec<u8>), LoadError> {
    let malformed = || LoadError::Unsupported("malformed data url".to_string());
    if !url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return Err(malformed());
    }
    // a fragment is not part of the data
    let body = url[5..].split('#').next().unwrap_or("");
    let (header, data) = body.split_once(',').ok_or_else(malformed)?;
    let (mime, is_base64) = parse_data_header(header);
    let bytes = if is_base64 {
        decode_base64(data)
            .ok_or_else(|| LoadError::Unsupported("malformed base64 in data url".to_string()))?
    } else {
        percent_decode(data)
    };
    Ok((mime, bytes))
}

/// The part before the `,` of a data URL: media type, and whether `;base64`
/// ends it.
fn parse_data_header(header: &str) -> (String, bool) {
    let header = header.trim();
    let mut media = header;
    let mut is_base64 = false;
    if let Some(rest) = header
        .to_ascii_lowercase()
        .trim_end_matches(' ')
        .strip_suffix("base64")
    {
        if let Some(prefix) = rest.strip_suffix(';') {
            media = header[..prefix.len()].trim_end();
            is_base64 = true;
        }
    }
    // `data:,x` is text/plain, as is `data:;charset=utf-8,x`
    let media = if media.is_empty() {
        "text/plain".to_string()
    } else if media.starts_with(';') {
        format!("text/plain{media}")
    } else {
        media.to_string()
    };
    (media, is_base64)
}

/// Forgive-everything base64 (the fetch spec's): whitespace ignored, the
/// URL-safe alphabet accepted, missing or trailing padding tolerated.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(u32::from(c - b'A')),
        b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for (i, c) in input.bytes().enumerate() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            // padding may only be followed by padding
            let rest_is_padding = input[i..]
                .bytes()
                .all(|rest| rest == b'=' || rest.is_ascii_whitespace());
            return (rest_is_padding && bits != 6).then_some(out);
        }
        buffer = (buffer << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    // one dangling character (6 bits) cannot form a byte
    (bits != 6).then_some(out)
}

/// Percent-decode, leaving an ill-formed `%` as it is.
fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |offset: usize| {
            bytes
                .get(i + offset)
                .and_then(|b| (*b as char).to_digit(16))
        };
        if let (b'%', Some(high), Some(low)) = (bytes[i], hex(1), hex(2)) {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// UI-thread state: cookie jar + in-memory cache + per-host certificate
/// exceptions.
#[derive(Debug, Default)]
pub struct Loader {
    cookies: CookieStore,
    cache: ResourceCache,
    /// lowercase hosts the user accepted an invalid certificate for
    unverified_hosts: Vec<String>,
}

impl Loader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cookie header value to send for this request (cookies matching the URL).
    pub fn cookie_header_for(&self, url: &str) -> String {
        self.cookies.header_for(url, Instant::now())
    }

    /// Record a response: store Set-Cookie cookies and cache the resource
    /// when cacheable.
    pub fn note_response(&mut self, resource: &Resource) {
        self.note_response_clock(resource, Instant::now(), SystemTime::now());
    }

    /// Fresh cached copy for a GET of `url`, if any.
    pub fn cached(&self, url: &str) -> Option<Resource> {
        self.cache.get(url, Instant::now())
    }

    /// True when the user accepted an invalid certificate for this URL's host.
    pub fn invalid_certs_allowed(&self, url: &str) -> bool {
        host_key(url).is_some_and(|host| self.unverified_hosts.contains(&host))
    }

    /// Remember that the user accepted the risk for this host.
    pub fn allow_invalid_certs_for(&mut self, url: &str) {
        if let Some(host) = host_key(url).filter(|host| !self.unverified_hosts.contains(host)) {
            self.unverified_hosts.push(host);
        }
    }

    /// [`Loader::note_response`] with the monotonic clock given, for tests.
    #[cfg(test)]
    fn note_response_at(&mut self, resource: &Resource, now: Instant) {
        self.note_response_clock(resource, now, SystemTime::now());
    }

    /// `now` drives Max-Age lifetimes and cache freshness; `today` places
    /// absolute `Expires` dates on the same clock.
    fn note_response_clock(&mut self, resource: &Resource, now: Instant, today: SystemTime) {
        self.cookies.store(resource, now, today);
        self.cache.store(resource, now);
    }

    #[cfg(test)]
    fn cookie_header_for_at(&self, url: &str, now: Instant) -> String {
        self.cookies.header_for(url, now)
    }

    #[cfg(test)]
    fn cached_at(&self, url: &str, now: Instant) -> Option<Resource> {
        self.cache.get(url, now)
    }
}

/// The parsed URL when it is http(s): cookies and cache entries exist for no
/// other scheme.
pub(crate) fn http_url(url: &str) -> Option<url::Url> {
    let url = url::Url::parse(url).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Lowercase host of a URL; `None` when it does not parse or has no host.
fn host_key(url: &str) -> Option<String> {
    Some(url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase())
}

/// Map a transport error onto `LoadError`. reqwest only says "error sending
/// request"; whether the certificate was to blame is buried in the `source()`
/// chain, so every link's Display and Debug text is searched for the markers.
fn classify(err: &(dyn StdError + 'static)) -> LoadError {
    let mut text = chain_text(err);
    let (mut timed_out, mut connect_failed) = (false, false);
    let mut link = Some(err);
    if let Some(request) = err.downcast_ref::<reqwest::Error>() {
        timed_out = request.is_timeout();
        connect_failed = request.is_connect();
        // reqwest's own text ("error sending request for url (...)") is a
        // generic wrapper, and carries the URL, which must not read as a
        // marker: look at its cause instead.
        if let Some(cause) = request.source() {
            text = chain_text(cause);
            link = Some(cause);
        }
    }
    if timed_out {
        return LoadError::Timeout(text);
    }
    let mut debug_only = false;
    while let Some(current) = link {
        let shown = current.to_string();
        if is_certificate_text(&shown) {
            return LoadError::Certificate(shown);
        }
        debug_only |= is_certificate_text(&format!("{current:?}"));
        link = current.source();
    }
    if debug_only {
        return LoadError::Certificate(text);
    }
    if connect_failed {
        return LoadError::Connection(text);
    }
    LoadError::Other(text)
}

/// Display text of every link in the error chain, outermost first, without
/// consecutive repeats.
fn chain_text(err: &(dyn StdError + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut link = Some(err);
    while let Some(current) = link {
        let shown = current.to_string();
        if !shown.is_empty() && parts.last().is_none_or(|last| *last != shown) {
            parts.push(shown);
        }
        link = current.source();
    }
    parts.join(": ")
}

fn is_certificate_text(text: &str) -> bool {
    let squashed = squash(text);
    CERTIFICATE_ERROR_MARKERS
        .iter()
        .any(|marker| squashed.contains(&squash(marker)))
}

/// Lowercase, reduced to its ASCII letters and digits.
fn squash(text: &str) -> String {
    text.bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;
    use std::fmt;
    use std::time::{Duration, Instant, SystemTime};

    use super::*;

    const URL: &str = "https://example.com/app/page.html";

    /// A directory the file tests may write to.
    fn scratch_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("uf-net-tests");
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn response(url: &str, headers: &[(&str, &str)]) -> Resource {
        Resource {
            url: url.to_string(),
            status: 200,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            bytes: b"<p>body</p>".to_vec(),
        }
    }

    #[test]
    fn resource_header_helpers() {
        let res = response(
            URL,
            &[
                ("Content-Type", "text/html; charset=windows-1252"),
                ("X-Tag", "a"),
                ("x-tag", "b"),
            ],
        );
        assert_eq!(res.header("x-TAG"), Some("a"));
        assert_eq!(res.header("set-cookie"), None);
        assert_eq!(res.content_type(), Some("text/html"));
        assert_eq!(
            response(URL, &[("content-type", "; charset=utf-8")]).content_type(),
            None
        );
        let mut res = response(URL, &[("content-type", "text/plain; charset=iso-8859-1")]);
        res.bytes = b"caf\xE9".to_vec();
        assert_eq!(res.text(), "café");
    }

    #[test]
    fn load_error_display() {
        let all = [
            LoadError::Certificate("expired".into()),
            LoadError::Timeout("slow".into()),
            LoadError::Connection("refused".into()),
            LoadError::Unsupported("ftp".into()),
            LoadError::Other("odd".into()),
        ];
        let shown: Vec<String> = all.iter().map(|e| e.to_string()).collect();
        assert_eq!(
            shown,
            [
                "certificate check failed: expired",
                "request timed out: slow",
                "connection failed: refused",
                "cannot load: ftp",
                "load failed: odd",
            ]
        );
        fn is_error(_: &dyn StdError) {}
        is_error(&all[0]);
    }

    /// The variant and its message.
    fn parts(error: &LoadError) -> (&'static str, &str) {
        match error {
            LoadError::Certificate(msg) => ("certificate", msg),
            LoadError::Timeout(msg) => ("timeout", msg),
            LoadError::Connection(msg) => ("connection", msg),
            LoadError::Unsupported(msg) => ("unsupported", msg),
            LoadError::Other(msg) => ("other", msg),
        }
    }

    /// An error with an optional cause, to build error chains by hand.
    #[derive(Debug)]
    struct Link(&'static str, Option<Box<dyn StdError>>);

    impl fmt::Display for Link {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl StdError for Link {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.1.as_deref()
        }
    }

    fn boxed(link: Link) -> Box<dyn StdError> {
        Box::new(link)
    }

    /// Something whose cause is only recognizable by its Debug text.
    #[derive(Debug)]
    struct AlertReceived(BadCertificate);
    #[derive(Debug)]
    struct BadCertificate;

    impl fmt::Display for AlertReceived {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("the TLS handshake failed")
        }
    }

    impl StdError for AlertReceived {}

    #[test]
    fn certificate_errors_are_recognized_in_the_chain() {
        // the shape reqwest produces: a generic wrapper, the failure further down
        let err = Link(
            "error sending request",
            Some(boxed(Link(
                "client error (Connect)",
                Some(boxed(Link("invalid peer certificate: UnknownIssuer", None))),
            ))),
        );
        assert_eq!(
            parts(&classify(&err)),
            ("certificate", "invalid peer certificate: UnknownIssuer")
        );
        // letters and digits only: "BadCertificate" is the "bad certificate" marker
        let err = Link(
            "outer",
            Some(boxed(Link("received fatal alert: BadCertificate", None))),
        );
        assert_eq!(
            parts(&classify(&err)),
            ("certificate", "received fatal alert: BadCertificate")
        );
        // the other markers, in the texts the TLS stacks actually emit
        for marker in [
            "certificate verify failed",
            "certificate is validly signed but not valid for any name",
            "NotValidForNameContext",
            "received fatal alert: CertificateUnknown",
            "received fatal alert: UnknownCA",
        ] {
            assert_eq!(
                parts(&classify(&Link(marker, None))).0,
                "certificate",
                "{marker}"
            );
        }
        let err = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            AlertReceived(BadCertificate),
        );
        assert_eq!(
            parts(&classify(&err)),
            ("certificate", "the TLS handshake failed")
        );
        // an expired certificate, the way rustls words it
        let rustls =
            "invalid peer certificate: certificate expired: verification time 1780000000 (UNIX), \
                      but certificate is not valid after 1700000000 (80000000 seconds ago)";
        assert_eq!(parts(&classify(&Link(rustls, None))).0, "certificate");
    }

    #[test]
    fn other_errors_keep_their_causes() {
        let err = Link(
            "error sending request",
            Some(boxed(Link("dns error: no such host", None))),
        );
        assert_eq!(
            parts(&classify(&err)),
            ("other", "error sending request: dns error: no such host")
        );
        assert_eq!(
            parts(&classify(&Link("too many redirects", None))),
            ("other", "too many redirects")
        );
        // a TLS alert that is not about certificates is not a certificate error
        assert_eq!(
            parts(&classify(&Link(
                "received fatal alert: HandshakeFailure",
                None
            )))
            .0,
            "other"
        );
    }

    #[test]
    fn real_reqwest_errors_are_classified() {
        // a builder error needs no network
        let client = reqwest::blocking::Client::new();
        let err = client
            .get("http://bad host/")
            .build()
            .expect_err("invalid url");
        assert_eq!(
            parts(&classify(&err)),
            ("other", "invalid international domain name")
        );
    }

    #[test]
    fn cookies_are_set_and_sent() {
        let mut loader = Loader::new();
        assert_eq!(loader.cookie_header_for(URL), "");
        loader.note_response(&response(
            URL,
            &[
                ("Set-Cookie", "session=abc"),
                ("set-cookie", "theme=dark; Path=/"),
            ],
        ));
        assert_eq!(loader.cookie_header_for(URL), "session=abc; theme=dark");
        assert_eq!(
            loader.cookie_header_for("https://example.com/app/list"),
            "session=abc; theme=dark"
        );
        assert_eq!(
            loader.cookie_header_for("https://example.com/other"),
            "theme=dark"
        );
        // no Domain: the cookies stay on the exact host
        assert_eq!(
            loader.cookie_header_for("https://www.example.com/app/x"),
            ""
        );
        assert_eq!(loader.cookie_header_for("https://other.com/app/x"), "");
        // a new value replaces the old cookie
        loader.note_response(&response(URL, &[("set-cookie", "session=new")]));
        assert_eq!(loader.cookie_header_for(URL), "session=new; theme=dark");
    }

    #[test]
    fn cookie_domain_attribute() {
        let mut loader = Loader::new();
        let shop = "https://shop.example.com/app/page.html";
        loader.note_response(&response(
            shop,
            &[
                ("set-cookie", "wide=1; Domain=.example.com; Path=/"),
                ("set-cookie", "bad=1; Domain=other.com; Path=/"),
                ("set-cookie", "worse=1; Domain=ample.com; Path=/"),
                ("set-cookie", "upper=1; Domain=EXAMPLE.com; Path=/"),
                ("set-cookie", "hostonly=1; Path=/"),
            ],
        ));
        for url in ["https://example.com/", "https://a.example.com/x"] {
            assert_eq!(loader.cookie_header_for(url), "wide=1; upper=1");
        }
        assert_eq!(
            loader.cookie_header_for(shop),
            "wide=1; upper=1; hostonly=1"
        );
        assert_eq!(loader.cookie_header_for("https://notexample.com/"), "");
        // an IP host is never a subdomain of anything
        loader.note_response(&response(
            "http://127.0.0.1:8080/",
            &[("set-cookie", "ip=1; Path=/")],
        ));
        assert_eq!(loader.cookie_header_for("http://127.0.0.1:8080/x"), "ip=1");
        // a Domain for the IP itself is still fine
        loader.note_response(&response(
            "http://[::1]:8080/",
            &[("set-cookie", "six=1; Domain=[::1]")],
        ));
        assert_eq!(loader.cookie_header_for("http://[::1]:8080/x"), "six=1");
        // a Domain spelled in Unicode matches the punycoded request host
        let puny = "https://xn--bcher-kva.example/";
        loader.note_response(&response(
            puny,
            &[
                ("set-cookie", "idn=1; Domain=bücher.example; Path=/"),
                ("set-cookie", "odd=1; Domain=bücher example; Path=/"),
            ],
        ));
        assert_eq!(
            loader.cookie_header_for("https://www.xn--bcher-kva.example/"),
            "idn=1"
        );
        assert_eq!(
            loader.cookie_header_for("https://example.com/"),
            "wide=1; upper=1"
        );
    }

    #[test]
    fn cookie_path_matching() {
        let mut loader = Loader::new();
        loader.note_response(&response(
            "https://example.com/app/dir/page.html",
            &[
                ("set-cookie", "deep=1; Path=/app/dir/"),
                ("set-cookie", "app=1; Path=/app"),
                ("set-cookie", "root=1; Path=/"),
                ("set-cookie", "default=1"),
                ("set-cookie", "relative=1; Path=app"),
            ],
        ));
        // cookie paths "/app/dir/", "/app", "/", and the default "/app/dir"
        // twice ("relative" has no usable Path)
        assert_eq!(
            loader.cookie_header_for("https://example.com/app/dir/x.css"),
            "deep=1; default=1; relative=1; app=1; root=1"
        );
        assert_eq!(
            loader.cookie_header_for("https://example.com/app/dir"),
            "default=1; relative=1; app=1; root=1"
        );
        assert_eq!(
            loader.cookie_header_for("https://example.com/app/directory"),
            "app=1; root=1"
        );
        assert_eq!(
            loader.cookie_header_for("https://example.com/appl"),
            "root=1"
        );
        assert_eq!(loader.cookie_header_for("https://example.com/"), "root=1");
    }

    #[test]
    fn secure_cookies_only_over_https() {
        let mut loader = Loader::new();
        loader.note_response(&response(
            URL,
            &[("set-cookie", "tok=1; Secure"), ("set-cookie", "plain=1")],
        ));
        assert_eq!(
            loader.cookie_header_for("https://example.com/app/x"),
            "tok=1; plain=1"
        );
        assert_eq!(
            loader.cookie_header_for("http://example.com/app/x"),
            "plain=1"
        );
    }

    #[test]
    fn cookies_expire_and_are_deleted() {
        let mut loader = Loader::new();
        let now = Instant::now();
        loader.note_response_at(
            &response(
                URL,
                &[
                    ("set-cookie", "gone=1; Max-Age=0"),
                    ("set-cookie", "soon=1; Max-Age=60"),
                    ("set-cookie", "forever=1; Max-Age=99999999999999999999"),
                    ("set-cookie", "session=1"),
                ],
            ),
            now,
        );
        let expected = "soon=1; forever=1; session=1";
        assert_eq!(loader.cookie_header_for_at(URL, now), expected);
        assert_eq!(
            loader.cookie_header_for_at(URL, now + Duration::from_secs(59)),
            expected
        );
        assert_eq!(
            loader.cookie_header_for_at(URL, now + Duration::from_secs(60)),
            "forever=1; session=1"
        );
        // a non-positive Max-Age deletes whatever is stored under that name
        let later = now + Duration::from_secs(30);
        loader.note_response_at(
            &response(
                URL,
                &[
                    ("set-cookie", "forever=2; Max-Age=0"),
                    ("set-cookie", "bad=1; Max-Age=-5"),
                ],
            ),
            later,
        );
        assert_eq!(loader.cookie_header_for_at(URL, later), "soon=1; session=1");
    }

    #[test]
    fn expires_attribute() {
        let mut loader = Loader::new();
        let now = Instant::now();
        // 1994-11-06T08:49:37Z on the wall clock
        let today = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        loader.note_response_clock(
            &response(
                URL,
                &[
                    (
                        "set-cookie",
                        "fresh=1; Expires=Sun, 06 Nov 1994 08:50:37 GMT",
                    ),
                    (
                        "set-cookie",
                        "stale=1; Expires=Sun, 06 Nov 1994 08:49:37 GMT",
                    ),
                    ("set-cookie", "nonsense=1; Expires=never"),
                    (
                        "set-cookie",
                        "wins=1; Expires=Sun, 06 Nov 1994 08:50:37 GMT; Max-Age=10",
                    ),
                    (
                        "set-cookie",
                        "future=1; Expires=Fri, 01 Jan 2100 00:00:00 GMT",
                    ),
                ],
            ),
            now,
            today,
        );
        let expected = "fresh=1; nonsense=1; future=1";
        assert_eq!(
            loader.cookie_header_for_at(URL, now),
            "fresh=1; nonsense=1; wins=1; future=1"
        );
        assert_eq!(
            loader.cookie_header_for_at(URL, now + Duration::from_secs(10)),
            expected
        );
        assert_eq!(
            loader.cookie_header_for_at(URL, now + Duration::from_secs(59)),
            expected
        );
        assert_eq!(
            loader.cookie_header_for_at(URL, now + Duration::from_secs(60)),
            "nonsense=1; future=1"
        );
    }

    #[test]
    fn expires_on_the_real_clock() {
        let mut loader = Loader::new();
        loader.note_response(&response(
            URL,
            &[
                (
                    "set-cookie",
                    "past=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
                ),
                ("set-cookie", "far=1; Expires=Fri, 01 Jan 2100 00:00:00 GMT"),
                ("set-cookie", "session=1"),
            ],
        ));
        // a date in the past never stores the cookie
        assert_eq!(loader.cookie_header_for(URL), "far=1; session=1");
        loader.note_response(&response(
            URL,
            &[(
                "set-cookie",
                "session=2; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            )],
        ));
        // and deletes one that exists
        assert_eq!(loader.cookie_header_for(URL), "far=1");
    }

    #[test]
    fn unusable_cookies_are_ignored() {
        let mut loader = Loader::new();
        loader.note_response(&response(
            URL,
            &[
                ("set-cookie", "novalue"),
                ("set-cookie", "=blank"),
                ("set-cookie", "bad name=1"),
                ("set-cookie", "weird=a\rb"),
            ],
        ));
        assert_eq!(loader.cookie_header_for(URL), "weird=ab");
    }

    #[test]
    fn only_http_responses_reach_the_jar_and_cache() {
        let mut loader = Loader::new();
        for url in ["file:///C:/x.html", "data:text/html,hi", "uf:welcome"] {
            loader.note_response(&response(
                url,
                &[("set-cookie", "a=1"), ("cache-control", "max-age=60")],
            ));
            assert!(loader.cached(url).is_none());
            assert_eq!(loader.cookie_header_for(url), "");
        }
        assert_eq!(loader.cookie_header_for("not a url"), "");
        assert!(loader.cached("not a url").is_none());
    }

    #[test]
    fn cache_keeps_fresh_responses() {
        let mut loader = Loader::new();
        let now = Instant::now();
        let url = "https://example.com/a.css";
        assert!(loader.cached(url).is_none());
        loader.note_response_at(
            &response(
                url,
                &[
                    ("Cache-Control", "max-age=60, public"),
                    ("content-type", "text/css"),
                ],
            ),
            now,
        );
        let hit = loader
            .cached_at(url, now + Duration::from_secs(59))
            .expect("fresh");
        assert_eq!(hit.content_type(), Some("text/css"));
        assert_eq!(hit.bytes, b"<p>body</p>");
        // the fragment is not part of the cache identity
        assert!(loader
            .cached_at("https://example.com/a.css#top", now)
            .is_some());
        assert!(loader.cached_at("http://example.com/a.css", now).is_none());
        assert!(loader.cached_at("https://example.com/b.css", now).is_none());
        assert!(loader
            .cached_at(url, now + Duration::from_secs(60))
            .is_none());
        // a newer response replaces the entry
        let mut newer = response(url, &[("cache-control", "max-age=5")]);
        newer.bytes = b"new".to_vec();
        loader.note_response_at(&newer, now + Duration::from_secs(30));
        assert_eq!(
            loader
                .cached_at(url, now + Duration::from_secs(34))
                .unwrap()
                .bytes,
            b"new"
        );
        assert!(loader
            .cached_at(url, now + Duration::from_secs(35))
            .is_none());
    }

    #[test]
    fn cache_only_takes_explicitly_fresh_responses() {
        let mut loader = Loader::new();
        let now = Instant::now();
        let uncacheable = [
            vec![],
            vec![("cache-control", "max-age=0")],
            vec![("cache-control", "no-store, max-age=60")],
            vec![("cache-control", "no-cache, max-age=60")],
            vec![("cache-control", "max-age=60"), ("set-cookie", "a=1")],
            vec![("cache-control", "s-maxage=60")],
            vec![("cache-control", "max-age=lots")],
        ];
        for (i, headers) in uncacheable.into_iter().enumerate() {
            let url = format!("https://example.com/{i}.js");
            loader.note_response_at(&response(&url, &headers), now);
            assert!(loader.cached_at(&url, now).is_none(), "cached {url}");
        }
        loader.note_response_at(
            &response(
                "https://example.com/ok.js",
                &[("CACHE-CONTROL", "Max-Age=\"60\"")],
            ),
            now,
        );
        assert!(loader.cached_at("https://example.com/ok.js", now).is_some());
    }

    #[test]
    fn certificate_exceptions_are_per_host() {
        let mut loader = Loader::new();
        assert!(!loader.invalid_certs_allowed("https://self-signed.example/"));
        loader.allow_invalid_certs_for("https://Self-Signed.example:8443/page");
        assert!(loader.invalid_certs_allowed("https://self-signed.example/other"));
        assert!(!loader.invalid_certs_allowed("https://sub.self-signed.example/"));
        assert!(!loader.invalid_certs_allowed("https://other.example/"));
        // one entry per host; URLs without one are ignored
        loader.allow_invalid_certs_for("https://self-signed.example/");
        loader.allow_invalid_certs_for("not a url");
        loader.allow_invalid_certs_for("file:///C:/x.html");
        assert_eq!(loader.unverified_hosts, ["self-signed.example"]);
    }

    #[test]
    fn data_urls_decode() {
        let plain = "text/plain".to_string();
        assert_eq!(
            decode_data_url("data:,Hello%20world%21").unwrap(),
            (plain.clone(), b"Hello world!".to_vec())
        );
        assert_eq!(
            decode_data_url("data:;base64,QUJD").unwrap(),
            (plain.clone(), b"ABC".to_vec())
        );
        assert_eq!(
            decode_data_url("DATA:text/html;base64,PGI+aGk8L2I+#frag").unwrap(),
            ("text/html".to_string(), b"<b>hi</b>".to_vec())
        );
        assert_eq!(
            decode_data_url("data:;base64,\nSGVs\r\nbG8=").unwrap().1,
            b"Hello"
        );
        assert_eq!(decode_data_url("data:;base64,QQ==").unwrap().1, b"A");
        assert_eq!(decode_data_url("data:;base64,_w==").unwrap().1, [0xFF]);
        assert_eq!(
            decode_data_url("data:;charset=utf-8,a%3Db%25c").unwrap(),
            ("text/plain;charset=utf-8".to_string(), b"a=b%c".to_vec())
        );
        // an ill-formed `%` stays
        assert_eq!(decode_data_url("data:,100%+zz%").unwrap().1, b"100%+zz%");
        assert_eq!(
            decode_data_url("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>")
                .unwrap()
                .0,
            "image/svg+xml"
        );
    }

    #[test]
    fn malformed_data_urls_are_unsupported() {
        for url in [
            "",
            "file:,x",
            "data:nocomma",
            "data:;base64,!!!",
            "data:;base64,QUJD=x",
            "data:;base64,Q=",
        ] {
            assert!(
                matches!(decode_data_url(url), Err(LoadError::Unsupported(_))),
                "{url:?}"
            );
        }
    }

    #[test]
    fn http_get_reads_files_and_data_urls() {
        let path = scratch_dir().join("pixel.png");
        std::fs::write(&path, [0x89, 0x50, 0x4E, 0x47]).unwrap();
        let url = url::Url::from_file_path(&path).unwrap();
        let res = http_get(url.as_str(), "", false).expect("file");
        assert_eq!(res.url, url.as_str());
        assert_eq!(
            (res.status, res.content_type(), res.bytes.as_slice()),
            (200, Some("image/png"), &[0x89, 0x50, 0x4E, 0x47][..])
        );

        let res = http_get("data:text/plain;base64,SGk=", "a=1", false).expect("data");
        assert_eq!(
            (res.status, res.header("content-type"), res.bytes.as_slice()),
            (200, Some("text/plain"), b"Hi".as_slice())
        );
    }

    #[test]
    fn http_get_refuses_what_it_cannot_load() {
        assert!(matches!(
            http_get("ftp://example.com/x", "", false),
            Err(LoadError::Unsupported(_))
        ));
        assert!(matches!(
            http_get("https://", "", false),
            Err(LoadError::Unsupported(_))
        ));
        let missing = url::Url::from_file_path(scratch_dir().join("missing-file.png")).unwrap();
        let err = http_get(missing.as_str(), "", false).unwrap_err();
        assert!(
            matches!(err, LoadError::Unsupported(ref msg) if msg.contains("missing-file.png")),
            "{err}"
        );
    }
}
