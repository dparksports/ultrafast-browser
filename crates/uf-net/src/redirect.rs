//! Redirect policy of the client that skips TLS verification. A certificate
//! exception is granted for one host, so that client only follows the
//! redirects that stay on the scheme, host and port they came from.

use std::error::Error as StdError;
use std::fmt;

use url::Url;

/// Hops a chain may have, as with reqwest's default policy: a custom policy
/// has no limit of its own, and a loop would otherwise run until the request
/// timeout.
const MAX_REDIRECT_HOPS: usize = 10;

/// The statuses reqwest follows.
const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Follow,
    Stop,
    Fail,
}

/// The redirect policy of the certificate-exception client.
pub(crate) fn policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| match decide(attempt.previous(), attempt.url()) {
        Decision::Follow => attempt.follow(),
        Decision::Stop => attempt.stop(),
        Decision::Fail => attempt.error(TooManyRedirects),
    })
}

/// What to do with a redirect to `next`. `previous` lists the chain so far,
/// ending with the URL that issued the redirect.
pub(crate) fn decide(previous: &[Url], next: &Url) -> Decision {
    match previous {
        previous if previous.len() > MAX_REDIRECT_HOPS => Decision::Fail,
        [.., from] if same_origin(from, next) => Decision::Follow,
        _ => Decision::Stop,
    }
}

/// Where a redirect response leads when that is away from `from`: the
/// resolved `Location` of one of the redirect statuses.
pub(crate) fn redirect_target(status: u16, from: &Url, location: Option<&str>) -> Option<String> {
    if !REDIRECT_STATUSES.contains(&status) {
        return None;
    }
    let target = from.join(location?).ok()?;
    (target.origin() != from.origin()).then(|| target.to_string())
}

/// Same scheme, host and port; an omitted default port counts as written out.
fn same_origin(from: &Url, to: &Url) -> bool {
    from.origin() == to.origin()
}

/// Worded like the error of reqwest's default policy, so both clients report
/// an endless chain the same way.
#[derive(Debug)]
struct TooManyRedirects;

impl fmt::Display for TooManyRedirects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many redirects")
    }
}

impl StdError for TooManyRedirects {}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("a valid URL")
    }

    #[test]
    fn only_redirects_that_stay_on_the_origin_are_followed() {
        // a Location arrives resolved; a default port may be left out
        let chain = [url("https://example.com/a"), url("https://example.com/b")];
        assert_eq!(
            decide(&chain, &url("https://example.com:443/c")),
            Decision::Follow
        );
        assert_eq!(
            decide(
                &[url("https://self-signed.example:8443/")],
                &url("https://self-signed.example:8443/login")
            ),
            Decision::Follow
        );
        for target in [
            "https://www.example.com/",
            "https://example.org/",
            "https://example.com:8443/",
            "http://example.com/",
        ] {
            assert_eq!(
                decide(&[url("https://example.com/")], &url(target)),
                Decision::Stop,
                "{target}"
            );
        }
        // nothing is followed without a known origin to compare with
        assert_eq!(decide(&[], &url("https://example.com/")), Decision::Stop);
    }

    #[test]
    fn long_chains_fail_like_the_default_policy() {
        let chain = |hops: usize| {
            (0..hops)
                .map(|i| url(&format!("https://example.com/{i}")))
                .collect::<Vec<_>>()
        };
        let next = url("https://example.com/next");
        assert_eq!(decide(&chain(10), &next), Decision::Follow);
        assert_eq!(decide(&chain(11), &next), Decision::Fail);
    }

    #[test]
    fn only_a_redirect_away_from_the_origin_is_reported() {
        let from = url("https://example.com/dir/page");
        for (status, location, expected) in [
            (301, "https://other.example/x", "https://other.example/x"),
            (302, "//other.example/x", "https://other.example/x"),
            (303, "http://example.com/x", "http://example.com/x"),
            (
                307,
                "https://example.com:8443/x",
                "https://example.com:8443/x",
            ),
            (
                308,
                "https://www.example.com/x",
                "https://www.example.com/x",
            ),
        ] {
            assert_eq!(
                redirect_target(status, &from, Some(location)),
                Some(expected.to_string()),
                "{status} {location}"
            );
        }
        // one that stays: the policy follows it, so it never gets here
        assert_eq!(redirect_target(302, &from, Some("/elsewhere")), None);
        assert_eq!(redirect_target(302, &from, Some("../up")), None);
        // not a redirect, or none that could be followed
        assert_eq!(
            redirect_target(304, &from, Some("https://other.example/")),
            None
        );
        assert_eq!(
            redirect_target(300, &from, Some("https://other.example/")),
            None
        );
        assert_eq!(redirect_target(302, &from, None), None);
        assert_eq!(redirect_target(302, &from, Some("http://")), None);
    }
}
