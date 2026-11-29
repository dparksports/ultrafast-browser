//! The general request API: any of the standard methods, the caller's own
//! headers and a body, over http(s) with reqwest — plus the file: and data:
//! paths, which [`http_get`] shares.

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Method;

use crate::client;
use crate::client_accepting_invalid_certs;
use crate::loader::{classify, decode_data_url, load_file, LoadError, Resource};
use crate::redirect;

/// A request: one of the standard methods, an http, https, file or data
/// URL, the headers to send next to the crate's own defaults, and a body.
#[derive(Debug, Clone)]
pub struct Request {
    /// `GET`, `HEAD`, `POST`, `PUT`, `DELETE`, `PATCH`, `OPTIONS` or `TRACE`,
    /// in any case. Anything else is `LoadError::Unsupported`.
    pub method: String,
    pub url: String,
    /// Sent as given: names and values are only checked for being legal
    /// header syntax. The crate's `User-Agent`, `Accept` and
    /// `Accept-Language` are added; a header of the caller with one of
    /// those names takes its place.
    pub headers: Vec<(String, String)>,
    /// Sent with every method; empty means no body.
    pub body: Vec<u8>,
}

/// What came back: the URL after any redirect, the status, the response
/// headers (names lowercased, one entry per header line, e.g. several
/// set-cookie) and the raw, decompressed body. [`Resource`] is the same
/// information with the helpers the loader works with; they convert into
/// each other.
#[derive(Debug, Clone)]
pub struct Response {
    pub url: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl From<Response> for Resource {
    fn from(response: Response) -> Self {
        Self {
            url: response.url,
            status: response.status,
            headers: response.headers,
            bytes: response.body,
        }
    }
}

impl From<Resource> for Response {
    fn from(resource: Resource) -> Self {
        Self {
            url: resource.url,
            status: resource.status,
            headers: resource.headers,
            body: resource.bytes,
        }
    }
}

/// Send `req`. `cookie_header` is sent as the Cookie header when non-empty,
/// after the headers of `req`; `allow_invalid_certs` disables TLS
/// verification (only after the user accepted the risk for that host).
///
/// http and https go over the network; file: and data: URLs answer GET and
/// HEAD only, as in the Fetch standard (HEAD without a body), and any other
/// method on them is `LoadError::Unsupported`.
///
/// With `allow_invalid_certs`, a redirect is only followed while it stays on
/// the scheme, host and port the exception was granted for. One that leads
/// elsewhere is not followed with verification off: it comes back as
/// `LoadError::Unsupported` naming the target, whatever the method.
///
/// # Redirects
///
/// reqwest follows them itself. This is what it does, read off its source
/// (reqwest 0.12.28 leaves the mechanics to tower-http 0.6.11,
/// `follow_redirect/mod.rs`, `ResponseFuture::poll`; the header policy is
/// reqwest's own `redirect.rs`):
///
/// * **301 and 302** turn only a POST into a GET, dropping the body and
///   with it Content-Type, Content-Length, Content-Encoding and
///   Transfer-Encoding. Every other method keeps its method and body.
/// * **303** turns everything but HEAD into a GET, body and those headers
///   dropped. HEAD stays HEAD.
/// * **307 and 308** keep method and body, and send the body again: a
///   `Vec<u8>` body is reusable. (A streaming body could not be sent twice;
///   the chain would then end with the 3xx response.)
/// * The caller's other headers travel along every hop. On a redirect to
///   another host or port reqwest removes `Authorization`, `Cookie`,
///   `cookie2`, `Proxy-Authorization` and `WWW-Authenticate`, and by default
///   it sets `Referer` to the URL that redirected — replacing a Referer of
///   the caller, except on an https-to-http redirect, where that is kept.
///   `Origin` is left as it was: unlike a browser on a cross-origin redirect
///   it is not changed to `null`.
/// * More than 10 redirects is an error (`LoadError::Other`, "too many
///   redirects").
pub fn http_request(
    req: &Request,
    cookie_header: &str,
    allow_invalid_certs: bool,
) -> Result<Response, LoadError> {
    let method = parse_method(&req.method)?;
    let url = url::Url::parse(&req.url)
        .map_err(|e| LoadError::Unsupported(format!("bad url {:?}: {e}", req.url)))?;
    match url.scheme() {
        "http" | "https" => send(method, &url, req, cookie_header, allow_invalid_certs),
        "file" | "data" => load_locally(method, &url, &req.url),
        other => Err(LoadError::Unsupported(format!(
            "unsupported scheme: {other}"
        ))),
    }
}

/// One of the eight methods, matched without regard to case (`get` is sent
/// as `GET`); any other method is unsupported.
fn parse_method(method: &str) -> Result<Method, LoadError> {
    const METHODS: [(&str, Method); 8] = [
        ("GET", Method::GET),
        ("HEAD", Method::HEAD),
        ("POST", Method::POST),
        ("PUT", Method::PUT),
        ("DELETE", Method::DELETE),
        ("PATCH", Method::PATCH),
        ("OPTIONS", Method::OPTIONS),
        ("TRACE", Method::TRACE),
    ];
    METHODS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(method))
        .map(|(_, method)| method.clone())
        .ok_or_else(|| LoadError::Unsupported(format!("unsupported method: {method}")))
}

fn send(
    method: Method,
    url: &url::Url,
    req: &Request,
    cookie_header: &str,
    allow_invalid_certs: bool,
) -> Result<Response, LoadError> {
    let client = if allow_invalid_certs {
        client_accepting_invalid_certs()
    } else {
        client()
    };
    let request = build_request(client, method, url, &req.headers, &req.body, cookie_header)?;
    let response = client.execute(request).map_err(|e| classify(&e))?;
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
    let body = response.bytes().map_err(|e| classify(&e))?.to_vec();
    Ok(Response {
        url,
        status,
        headers,
        body,
    })
}

/// The request as reqwest sends it on the first hop. The crate's default
/// headers are not in it yet: reqwest adds those when the request is sent,
/// for each name the request does not already carry (its `client.rs`,
/// `execute_request`).
fn build_request(
    client: &reqwest::blocking::Client,
    method: Method,
    url: &url::Url,
    headers: &[(String, String)],
    body: &[u8],
    cookie_header: &str,
) -> Result<reqwest::blocking::Request, LoadError> {
    let mut builder = client.request(method, url.clone());
    for (name, value) in wire_headers(headers, cookie_header)? {
        builder = builder.header(name, value);
    }
    if !body.is_empty() {
        builder = builder.body(body.to_vec());
    }
    builder.build().map_err(|e| classify(&e))
}

/// The headers of the first hop in sending order: the caller's, then the
/// Cookie header. A name that is not an HTTP token or a value with a control
/// character (CR and LF above all: no header injection) is refused rather
/// than sent; anything else goes on the wire byte for byte, non-ASCII
/// included.
fn wire_headers(
    headers: &[(String, String)],
    cookie_header: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>, LoadError> {
    let mut wire = Vec::with_capacity(headers.len() + usize::from(!cookie_header.is_empty()));
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| LoadError::Unsupported(format!("invalid header name: {name:?}")))?;
        let value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| {
            LoadError::Unsupported(format!("invalid value for header {name}: {value:?}"))
        })?;
        wire.push((name, value));
    }
    if !cookie_header.is_empty() {
        let value = HeaderValue::from_bytes(cookie_header.as_bytes()).map_err(|_| {
            LoadError::Unsupported(format!("invalid cookie header: {cookie_header:?}"))
        })?;
        wire.push((reqwest::header::COOKIE, value));
    }
    Ok(wire)
}

/// A scheme without a server answers GET and HEAD, as in the Fetch standard;
/// HEAD gets what the GET would, without a body.
fn load_locally(method: Method, url: &url::Url, url_str: &str) -> Result<Response, LoadError> {
    if method != Method::GET && method != Method::HEAD {
        return Err(LoadError::Unsupported(format!(
            "method {method} is not supported for {} urls",
            url.scheme()
        )));
    }
    let resource = match url.scheme() {
        "file" => load_file(url)?,
        _ => decode_data_url(url_str).map(|(mime, bytes)| Resource {
            url: url_str.to_string(),
            status: 200,
            headers: vec![("content-type".to_string(), mime)],
            bytes,
        })?,
    };
    let mut response = Response::from(resource);
    if method == Method::HEAD {
        response.body.clear();
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory the file tests may write to.
    fn scratch_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("uf-net-tests");
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn request(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Request {
        Request {
            method: method.to_string(),
            url: url.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: body.to_vec(),
        }
    }

    /// Headers as (lowercase name, value) pairs.
    fn pairs(headers: &[(HeaderName, HeaderValue)]) -> Vec<(String, String)> {
        headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect()
    }

    fn unsupported<T>(result: &Result<T, LoadError>) -> bool {
        matches!(result, Err(LoadError::Unsupported(_)))
    }

    #[test]
    fn the_eight_methods_in_any_case() {
        for method in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE",
        ] {
            assert_eq!(parse_method(method).unwrap().as_str(), method);
        }
        assert_eq!(parse_method("get").unwrap().as_str(), "GET");
        assert_eq!(parse_method("Head").unwrap().as_str(), "HEAD");
        assert_eq!(parse_method("pOsT").unwrap().as_str(), "POST");
        for other in ["", "CONNECT", "LINK", "PROPFIND", "get ", "G ET", "get\nx"] {
            assert!(
                unsupported(&parse_method(other)),
                "{other:?} must be unsupported"
            );
        }
    }

    #[test]
    fn other_methods_and_schemes_are_unsupported() {
        // a method is refused before its URL is looked at
        for url in ["https://example.com/", "file:///C:/x.html", "data:,x"] {
            assert!(unsupported(&http_request(
                &request("CONNECT", url, &[], b""),
                "",
                false
            )));
            assert!(unsupported(&http_request(
                &request("PROPFIND", url, &[], b""),
                "",
                true
            )));
        }
        for url in [
            "ftp://example.com/x",
            "ws://example.com/socket",
            "wss://example.com/socket",
            "about:blank",
            "blob:https://example.com/uuid",
            "not a url",
            "https://",
        ] {
            assert!(
                unsupported(&http_request(&request("GET", url, &[], b""), "", false)),
                "{url}"
            );
        }
        let err = http_request(&request("GET", "not a url", &[], b""), "", false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot load: bad url \"not a url\": relative URL without a base"
        );
    }

    #[test]
    fn headers_go_on_the_wire_as_given() {
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Authorization".to_string(), "Bearer token".to_string()),
            ("X-Count".to_string(), "1".to_string()),
            ("x-count".to_string(), "2".to_string()),
            ("Origin".to_string(), "https://example.com".to_string()),
            (
                "Referer".to_string(),
                "https://example.com/page".to_string(),
            ),
            ("X-Requested-With".to_string(), "XMLHttpRequest".to_string()),
            ("X-Non-Ascii".to_string(), "café 中文".to_string()),
            ("X-Tab".to_string(), "a\tb".to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        let expected = [
            ("content-type", "application/json"),
            ("authorization", "Bearer token"),
            ("x-count", "1"),
            ("x-count", "2"),
            ("origin", "https://example.com"),
            ("referer", "https://example.com/page"),
            ("x-requested-with", "XMLHttpRequest"),
            ("x-non-ascii", "café 中文"),
            ("x-tab", "a\tb"),
            ("accept", "application/json"),
            ("cookie", "a=1; b=2"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(
            pairs(&wire_headers(&headers, "a=1; b=2").unwrap()),
            expected
        );
        // no cookie header when there are none
        let without_cookie: Vec<_> = expected[..expected.len() - 1].to_vec();
        assert_eq!(pairs(&wire_headers(&headers, "").unwrap()), without_cookie);
        assert!(wire_headers(&[], "").unwrap().is_empty());
        assert_eq!(
            pairs(&wire_headers(&[], "sid=abc").unwrap()),
            [("cookie".to_string(), "sid=abc".to_string())]
        );
    }

    #[test]
    fn headers_that_cannot_be_sent_are_refused() {
        let refused = |name: &str, value: &str| {
            let headers = vec![(name.to_string(), value.to_string())];
            assert!(
                unsupported(&wire_headers(&headers, "")),
                "{name:?}: {value:?} must be refused"
            );
        };
        refused("Bad Name", "x");
        refused("", "x");
        refused("X-Inj\r\nInjected: 1", "x");
        refused("X-Name:", "x");
        refused("X-A", "a\r\nHost: evil");
        refused("X-A", "line\nbreak");
        refused("X-A", "carriage\rreturn");
        refused("X-A", "nul\0");
        refused("X-A", "other\u{1f}");
        refused("X-A", "delete\u{7f}");
        // the cookie header is checked the same way
        let headers = vec![("X-A".to_string(), "1".to_string())];
        assert!(unsupported(&wire_headers(&headers, "a=1\r\nHost: evil")));
        let err =
            wire_headers(&[("X-A".to_string(), "1".to_string())], "a=1\r\nHost: evil").unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot load: invalid cookie header: \"a=1\\r\\nHost: evil\""
        );
    }

    #[test]
    fn the_request_handed_to_reqwest() {
        // building a request touches no network
        let client = client();
        let url = url::Url::parse("https://example.com/submit?x=1#frag").unwrap();
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("X-A".to_string(), "1".to_string()),
            ("x-a".to_string(), "2".to_string()),
        ];
        let reqwest_request =
            build_request(client, Method::POST, &url, &headers, b"{}", "sid=abc").unwrap();
        assert_eq!(reqwest_request.method(), Method::POST);
        assert_eq!(reqwest_request.url(), &url);
        assert_eq!(reqwest_request.body().unwrap().as_bytes(), Some(&b"{}"[..]));
        let all: Vec<_> = reqwest_request
            .headers()
            .get_all("x-a")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(all, ["1", "2"]);
        assert_eq!(
            reqwest_request.headers()["content-type"],
            "application/json"
        );
        assert_eq!(reqwest_request.headers()["cookie"], "sid=abc");
        // the crate's defaults (User-Agent, Accept, Accept-Language) are
        // added by reqwest when the request is sent, not here
        assert!(!reqwest_request.headers().contains_key("user-agent"));
        assert!(!reqwest_request.headers().contains_key("accept"));

        let get = build_request(client, Method::GET, &url, &[], b"", "").unwrap();
        assert!(get.body().is_none());
        assert!(get.headers().is_empty());
    }

    #[test]
    fn file_and_data_urls_answer_get_and_head() {
        let path = scratch_dir().join("request-pixel.png");
        std::fs::write(&path, [0x89, 0x50, 0x4E, 0x47]).unwrap();
        let file_url = url::Url::from_file_path(&path).unwrap();
        let data_url = "data:text/plain;base64,SGk=";

        for (scheme, url, content_type, bytes) in [
            ("file", file_url.as_str(), "image/png", &b"\x89PNG"[..]),
            ("data", data_url, "text/plain", &b"Hi"[..]),
        ] {
            let get = http_request(&request("GET", url, &[], b""), "a=1", false).unwrap();
            assert_eq!((get.status, get.body.as_slice()), (200, bytes), "{url}");
            assert_eq!(
                get.headers,
                [("content-type".to_string(), content_type.to_string())]
            );
            assert_eq!(get.url, url);
            // the cookie header and the body mean nothing to a local URL, and
            // the certificate flag neither
            let odd = http_request(
                &request("GET", url, &[("X-A", "1")], b"ignored"),
                "a=1",
                true,
            )
            .unwrap();
            assert_eq!(
                (&odd.status, &odd.body, &odd.headers),
                (&get.status, &get.body, &get.headers)
            );
            // HEAD: the same, without the body
            let head = http_request(&request("head", url, &[], b""), "", false).unwrap();
            assert_eq!(
                (&head.status, head.body.as_slice(), &head.headers),
                (&get.status, b"".as_slice(), &get.headers)
            );
            for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE"] {
                let err = http_request(&request(method, url, &[], b"x"), "", false).unwrap_err();
                let expected =
                    format!("cannot load: method {method} is not supported for {scheme} urls");
                assert_eq!(err.to_string(), expected);
            }
        }
        // what cannot be read is still reported
        let missing = url::Url::from_file_path(scratch_dir().join("request-missing.png")).unwrap();
        assert!(unsupported(&http_request(
            &request("HEAD", missing.as_str(), &[], b""),
            "",
            false
        )));
        assert!(unsupported(&http_request(
            &request("GET", "data:;base64,!!!", &[], b""),
            "",
            false
        )));
    }

    #[test]
    fn http_get_is_the_same_get() {
        let url = "data:text/plain;base64,SGk=";
        let response = http_request(&request("GET", url, &[], b""), "a=1", false).unwrap();
        let resource = crate::loader::http_get(url, "a=1", false).unwrap();
        assert_eq!(
            (
                response.url.as_str(),
                response.status,
                &response.headers,
                &response.body
            ),
            (
                resource.url.as_str(),
                resource.status,
                &resource.headers,
                &resource.bytes
            )
        );
        assert_eq!(resource.header("content-type"), Some("text/plain"));
        // a HEAD is the GET without the body
        let head = http_request(&request("HEAD", url, &[], b""), "", false).unwrap();
        assert!(head.body.is_empty());
        assert_eq!(head.headers, response.headers);
    }

    #[test]
    fn responses_and_resources_convert() {
        let response = Response {
            url: "https://example.com/x".to_string(),
            status: 404,
            headers: vec![(
                "content-type".to_string(),
                "text/plain; charset=iso-8859-1".to_string(),
            )],
            body: b"caf\xE9".to_vec(),
        };
        let resource = Resource::from(response.clone());
        assert_eq!(resource.url, response.url);
        assert_eq!(resource.status, 404);
        assert_eq!(resource.text(), "café");
        let back = Response::from(resource);
        assert_eq!(back.headers, response.headers);
        assert_eq!(back.body, response.body);
    }
}
