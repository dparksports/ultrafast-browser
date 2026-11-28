//! Hand-written cookie jar (an RFC 6265 subset): Set-Cookie parsing, domain
//! and path matching, expiry, and the Cookie header for a request.

use std::time::{Duration, Instant, SystemTime};

use url::{Host, Url};

use crate::loader::{http_url, Resource};

/// Cookies kept at once; the oldest are dropped beyond this.
const MAX_COOKIES: usize = 1000;
/// Longest lifetime given to one cookie, in seconds, so that absurd `Max-Age`
/// values stay representable.
const MAX_LIFETIME_SECS: i64 = 10 * 366 * 24 * 60 * 60;

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

#[derive(Debug, Clone)]
struct Cookie {
    name: String,
    value: String,
    /// lowercase host the cookie belongs to, without a leading dot
    domain: String,
    /// no `Domain` attribute was sent: only that exact host gets the cookie
    host_only: bool,
    path: String,
    secure: bool,
    /// `None`: a session cookie
    expires: Option<Instant>,
}

/// In-memory cookie jar.
#[derive(Debug, Default)]
pub(crate) struct CookieStore {
    cookies: Vec<Cookie>,
}

impl CookieStore {
    /// Store the cookies of every `Set-Cookie` header in `response`.
    pub(crate) fn store(&mut self, response: &Resource, now: Instant, today: SystemTime) {
        let Some(url) = http_url(&response.url) else {
            return;
        };
        let set_cookies: Vec<&str> = response
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, value)| value.as_str())
            .collect();
        if set_cookies.is_empty() {
            return;
        }
        let (host, host_is_ip) = host_of(&url);
        let default_path = default_path(url.path());
        let today = unix_seconds(today);
        // expired cookies go first, so that none outlives the deletions below
        self.cookies.retain(|cookie| !cookie.is_expired(now));
        for header in set_cookies {
            if let Some(cookie) =
                parse_set_cookie(header, &host, host_is_ip, &default_path, now, today)
            {
                self.upsert(cookie, now);
            }
        }
    }

    /// `Cookie` header value for a request to `url`; empty when none applies.
    pub(crate) fn header_for(&self, url: &str, now: Instant) -> String {
        let Some(url) = http_url(url) else {
            return String::new();
        };
        let (host, host_is_ip) = host_of(&url);
        let secure = url.scheme() == "https";
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|cookie| cookie.applies_to(&host, host_is_ip, url.path(), secure, now))
            .collect();
        // longest path first; the stable sort keeps creation order within one length
        matching.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        matching
            .iter()
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Replace the cookie with the same name, domain and path, or remove it
    /// when the new one is already expired (a server-side deletion).
    fn upsert(&mut self, cookie: Cookie, now: Instant) {
        self.cookies.retain(|old| !old.identical_to(&cookie));
        if cookie.is_expired(now) {
            return;
        }
        if self.cookies.len() >= MAX_COOKIES {
            self.cookies.remove(0);
        }
        self.cookies.push(cookie);
    }
}

impl Cookie {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires.is_some_and(|expiry| expiry <= now)
    }

    /// Same name, domain, host-only flag and path: the cookie this one
    /// replaces.
    fn identical_to(&self, other: &Cookie) -> bool {
        self.name == other.name
            && self.domain == other.domain
            && self.host_only == other.host_only
            && self.path == other.path
    }

    fn applies_to(
        &self,
        host: &str,
        host_is_ip: bool,
        path: &str,
        secure: bool,
        now: Instant,
    ) -> bool {
        if self.is_expired(now) || (self.secure && !secure) {
            return false;
        }
        let domain_ok = if self.host_only {
            self.domain == host
        } else {
            domain_matches(host, host_is_ip, &self.domain)
        };
        domain_ok && path_matches(path, &self.path)
    }
}

/// One `Set-Cookie` value, resolved against the request it answered. `None`
/// when the cookie must be ignored; an already expired cookie is a deletion.
fn parse_set_cookie(
    header: &str,
    request_host: &str,
    request_host_is_ip: bool,
    default_path: &str,
    now: Instant,
    today: i64,
) -> Option<Cookie> {
    let (pair, attributes) = header.split_once(';').unwrap_or((header, ""));
    let (name, value) = pair.split_once('=')?;
    let name = name.trim();
    if !is_valid_name(name) {
        return None;
    }

    let (mut domain, mut path, mut max_age, mut expires) = (None, None, None, None);
    let mut secure = false;
    for attribute in attributes.split(';') {
        let (key, value) = match attribute.trim().split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (attribute.trim(), ""),
        };
        // the last well-formed occurrence of an attribute wins; an ill-formed
        // one is ignored
        match key.to_ascii_lowercase().as_str() {
            "domain" if !value.is_empty() => {
                let dotted = value.trim_start_matches('.');
                domain =
                    Some(canonical_host(dotted).unwrap_or_else(|| dotted.to_ascii_lowercase()));
            }
            "path" => path = Some(value.to_string()),
            "secure" => secure = true,
            "max-age" => max_age = parse_max_age(value).or(max_age),
            "expires" => expires = cookie_date(value).or(expires),
            _ => {}
        }
    }

    let (domain, host_only) = match domain {
        Some(domain) => {
            // the request host has to be inside the cookie's domain
            if !domain_matches(request_host, request_host_is_ip, &domain) {
                return None;
            }
            (domain, false)
        }
        None => (request_host.to_string(), true),
    };
    let path = path
        .filter(|path| path.starts_with('/'))
        .unwrap_or_else(|| default_path.to_string());
    // Max-Age wins over Expires
    let expires = match max_age {
        Some(lifetime) => Some(expiry(now, lifetime)),
        None => expires.map(|date| expiry(now, date - today)),
    };
    Some(Cookie {
        name: name.to_string(),
        value: sanitize(value.trim()),
        domain,
        host_only,
        path,
        secure,
        expires,
    })
}

/// Host of an http(s) URL the way the URL parser spells it (lowercase, IDNA,
/// IPv6 in brackets), and whether it is an IP literal (IP hosts are never
/// matched as subdomains).
fn host_of(url: &Url) -> (String, bool) {
    (
        url.host_str().unwrap_or("").to_string(),
        !matches!(url.host(), Some(Host::Domain(_))),
    )
}

/// A cookie's `Domain` attribute spelled like a URL host, so that it compares
/// with [`host_of`]; `None` when it is not a host at all.
fn canonical_host(host: &str) -> Option<String> {
    Some(url::Host::parse(host).ok()?.to_string())
}

/// RFC 6265 section 5.1.3: equal, or a dot-separated subdomain (never for an
/// IP host).
fn domain_matches(host: &str, host_is_ip: bool, domain: &str) -> bool {
    host == domain
        || (!host_is_ip
            && host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

/// RFC 6265 section 5.1.4.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    match request_path.strip_prefix(cookie_path) {
        Some(rest) => rest.is_empty() || cookie_path.ends_with('/') || rest.starts_with('/'),
        None => false,
    }
}

/// Directory of a URL path: what a cookie without `Path` applies to.
fn default_path(url_path: &str) -> String {
    match url_path.rfind('/') {
        Some(slash) if slash > 0 => url_path[..slash].to_string(),
        _ => "/".to_string(),
    }
}

/// `now` moved ahead by `lifetime` seconds; non-positive means the earliest
/// representable instant, i.e. already expired.
fn expiry(now: Instant, lifetime: i64) -> Instant {
    now.checked_add(Duration::from_secs(
        lifetime.clamp(0, MAX_LIFETIME_SECS) as u64
    ))
    .unwrap_or(now)
}

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Cookie names and values are restricted to what a Cookie header can carry
/// and what cookie parsing cannot misread: visible ASCII without `;`, `,`
/// or `\`.
fn is_safe(byte: u8) -> bool {
    (0x20..=0x7E).contains(&byte) && !b";,\\".contains(&byte)
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| is_safe(byte) && byte != b' ')
}

/// Control characters and separators cannot travel in a header value: drop them.
fn sanitize(value: &str) -> String {
    value
        .bytes()
        .filter(|byte| is_safe(*byte))
        .map(char::from)
        .collect()
}

/// RFC 6265 section 5.2.2: an optional `-`, then digits only; saturating.
fn parse_max_age(value: &str) -> Option<i64> {
    let negative = value.starts_with('-');
    let digits = value.strip_prefix('-').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.bytes().fold(0u64, |acc, b| {
        acc.saturating_mul(10).saturating_add(u64::from(b - b'0'))
    });
    let magnitude = seconds.min(i64::MAX as u64) as i64;
    Some(if negative { -magnitude } else { magnitude })
}

/// An `Expires` date as Unix seconds; `None` when unparseable. Accepts the
/// IMF-fixdate shape (`Sun, 06 Nov 1994 08:49:37 GMT`) and the older RFC 850
/// and asctime shapes, the way RFC 6265 section 5.1.1 does.
fn cookie_date(input: &str) -> Option<i64> {
    let (mut time, mut day, mut month, mut year) = (None, None, None, None);
    for token in input
        .split(|c: char| is_delimiter(c))
        .filter(|t| !t.is_empty())
    {
        let token = token.to_ascii_lowercase();
        if time.is_none() {
            if let Some(parsed) = parse_time(&token) {
                time = Some(parsed);
                continue;
            }
        }
        if day.is_none() {
            if let Some(parsed) = parse_day(&token) {
                day = Some(parsed);
                continue;
            }
        }
        if month.is_none() {
            if let Some(parsed) = parse_month(&token) {
                month = Some(parsed);
                continue;
            }
        }
        if year.is_none() {
            if let Some(parsed) = parse_year(&token) {
                year = Some(parsed);
            }
        }
    }
    let (day, month, year) = (day?, month?, year?);
    let (hour, minute, second) = time?;
    if !(1601..).contains(&year)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The delimiter set of RFC 6265 section 5.1.1: %x09 / %x20-2F / %x3B-40 /
/// %x5B-60 / %x7B-7E.
fn is_delimiter(c: char) -> bool {
    matches!(c, '\t' | ' '..='/' | ';'..'@' | '['..'`' | '{'..'~')
}

/// Leading digits of a token, and how many there are.
fn leading_digits(token: &str) -> Option<(i64, usize)> {
    let end = token
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(token.len());
    Some((token.get(..end)?.parse().ok()?, end))
}

/// time-field ":" time-field ":" time-field
fn parse_time(token: &str) -> Option<(i64, i64, i64)> {
    let field = |field: &str| {
        leading_digits(field)
            .filter(|(_, digits)| (1..=2).contains(digits))
            .map(|(number, _)| number)
    };
    let mut fields = token.splitn(3, ':');
    Some((
        field(fields.next()?)?,
        field(fields.next()?)?,
        field(fields.next()?)?,
    ))
}

/// day-of-month: one or two digits, then a non-digit or the end
fn parse_day(token: &str) -> Option<i64> {
    let (number, digits) = leading_digits(token)?;
    (1..=2).contains(&digits).then_some(number)
}

/// year: two to four digits, then a non-digit or the end; 70-99 mean
/// 1970-1999 and 0-69 mean 2000-2069
fn parse_year(token: &str) -> Option<i64> {
    let (number, digits) = leading_digits(token)?;
    if !(2..=4).contains(&digits) {
        return None;
    }
    Some(match number {
        70..=99 => number + 1900,
        0..=69 => number + 2000,
        _ => number,
    })
}

fn parse_month(token: &str) -> Option<i64> {
    let index = MONTHS.iter().position(|month| token.starts_with(*month))?;
    Some(index as i64 + 1)
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar (Howard
/// Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_dates_parse() {
        assert_eq!(
            cookie_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(cookie_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            cookie_date("Fri, 01 Jan 2100 00:00:00 GMT"),
            Some(4_102_444_800)
        );
        // the older shapes, and a weekday that does not match the date
        assert_eq!(
            cookie_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(cookie_date("Sun Nov  6 08:49:37 1994"), Some(784_111_777));
        assert_eq!(
            cookie_date("Mon, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
    }

    #[test]
    fn cookie_dates_reject_nonsense() {
        for text in [
            "",
            "never",
            "Sun, 06 Nov 1994",
            "08:49:37 GMT",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Sun, 00 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1599 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
            "Sun, 06 Nov 1994 08:60:00 GMT",
        ] {
            assert_eq!(cookie_date(text), None, "{text:?}");
        }
    }

    #[test]
    fn domain_and_path_matching() {
        assert!(domain_matches("www.example.com", false, "example.com"));
        assert!(domain_matches("example.com", false, "example.com"));
        assert!(!domain_matches("ample.com", false, "example.com"));
        assert!(!domain_matches("notexample.com", false, "example.com"));
        assert!(!domain_matches("a.1.2.3.4", true, "1.2.3.4"));

        assert!(path_matches("/app/dir/x", "/app/dir/"));
        assert!(path_matches("/app/dir/x", "/app/dir"));
        assert!(path_matches("/app/dir", "/app/dir"));
        assert!(!path_matches("/app/directory", "/app/dir"));
        assert!(!path_matches("/ap", "/app"));
        assert!(path_matches("/", "/"));
    }

    #[test]
    fn default_path_is_the_directory() {
        assert_eq!(default_path("/app/dir/page.html"), "/app/dir");
        assert_eq!(default_path("/page.html"), "/");
        assert_eq!(default_path("/"), "/");
        assert_eq!(default_path(""), "/");
    }

    #[test]
    fn max_age_parsing() {
        assert_eq!(parse_max_age("60"), Some(60));
        assert_eq!(parse_max_age("-5"), Some(-5));
        assert_eq!(parse_max_age("99999999999999999999"), Some(i64::MAX));
        for text in ["", "soon", "1e3", "60s", "+60"] {
            assert_eq!(parse_max_age(text), None, "{text:?}");
        }
    }
}
