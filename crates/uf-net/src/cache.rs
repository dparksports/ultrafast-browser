//! In-memory cache for GET responses: an entry lives under its URL for as
//! long as its `Cache-Control: max-age` says it is fresh.

use std::time::{Duration, Instant};

use crate::loader::{http_url, Resource};

/// Total body bytes kept; the oldest entries are dropped beyond this.
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct Entry {
    key: String,
    resource: Resource,
    fresh_until: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct ResourceCache {
    entries: Vec<Entry>,
    bytes: usize,
}

impl ResourceCache {
    /// Cache `resource` when its headers allow it, replacing any older entry
    /// for the same URL.
    pub(crate) fn store(&mut self, resource: &Resource, now: Instant) {
        let (Some(key), Some(ttl)) = (cache_key(&resource.url), freshness_lifetime(resource))
        else {
            return;
        };
        let bytes = resource.bytes.len();
        if bytes > MAX_BYTES {
            return;
        }
        // stale entries never come back: let them go
        self.entries
            .retain(|entry| entry.fresh_until > now && entry.key != key);
        self.entries.push(Entry {
            key,
            resource: resource.clone(),
            fresh_until: now + ttl,
        });
        self.bytes = self
            .entries
            .iter()
            .map(|entry| entry.resource.bytes.len())
            .sum();
        while self.bytes > MAX_BYTES {
            self.bytes -= self.entries[0].resource.bytes.len();
            self.entries.remove(0);
        }
    }

    /// A clone of the fresh entry for `url`, if any.
    pub(crate) fn get(&self, url: &str, now: Instant) -> Option<Resource> {
        let key = cache_key(url)?;
        self.entries
            .iter()
            .find(|entry| entry.key == key && entry.fresh_until > now)
            .map(|entry| entry.resource.clone())
    }
}

/// Cache identity of a URL: only http(s) is cacheable, and a fragment never
/// reaches the server.
fn cache_key(url: &str) -> Option<String> {
    let mut url = http_url(url)?;
    url.set_fragment(None);
    Some(url.to_string())
}

/// How long a response may be served from cache: `Cache-Control` has a
/// positive `max-age` and no `no-store` or `no-cache`; a response that sets
/// cookies is never cached.
fn freshness_lifetime(resource: &Resource) -> Option<Duration> {
    if resource
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
    {
        return None;
    }
    let mut max_age: Option<Option<u64>> = None;
    for (_, value) in resource
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
    {
        for directive in value.split(',') {
            let trimmed = directive.trim();
            let (name, argument) = trimmed.split_once('=').unwrap_or((trimmed, ""));
            match name.trim().to_ascii_lowercase().as_str() {
                "no-store" | "no-cache" => return None,
                // the first max-age decides; an ill-formed one prevents caching
                "max-age" if max_age.is_none() => max_age = Some(parse_max_age(argument)),
                _ => {}
            }
        }
    }
    max_age
        .flatten()
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
}

fn parse_max_age(argument: &str) -> Option<u64> {
    argument.trim().trim_matches('"').trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn lifetime(headers: &[(&str, &str)]) -> Option<Duration> {
        let resource = Resource {
            url: "https://example.com/".to_string(),
            status: 200,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            bytes: Vec::new(),
        };
        freshness_lifetime(&resource)
    }

    #[test]
    fn freshness_needs_a_positive_max_age() {
        assert_eq!(
            lifetime(&[("cache-control", "max-age=60")]),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            lifetime(&[("Cache-Control", "public, MAX-AGE=\"5\"")]),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            lifetime(&[
                ("cache-control", "max-age=60"),
                ("Cache-Control", "immutable")
            ]),
            Some(Duration::from_secs(60))
        );
        let stale = [
            vec![],
            vec![("cache-control", "max-age=0")],
            vec![("cache-control", "max-age=-1")],
            vec![("cache-control", "no-store")],
            vec![("cache-control", "max-age=60, no-cache")],
            vec![("cache-control", "max-age=60"), ("set-cookie", "a=1")],
            vec![("cache-control", "s-maxage=60")],
            vec![("cache-control", "max-age=x")],
        ];
        for headers in stale {
            assert_eq!(lifetime(&headers), None, "{headers:?}");
        }
    }

    #[test]
    fn entries_are_kept_under_their_url_while_fresh() {
        let now = Instant::now();
        let mut cache = ResourceCache::default();
        let entry = |url: &str, body: &[u8]| Resource {
            url: url.to_string(),
            status: 200,
            headers: vec![("cache-control".to_string(), "max-age=10".to_string())],
            bytes: body.to_vec(),
        };
        cache.store(&entry("https://example.com/a", b"first"), now);
        cache.store(&entry("https://example.com/a#frag", b"second"), now);
        cache.store(&entry("data:text/plain,inline", b"x"), now);
        // the last store for a URL wins, and only http(s) is cached
        assert_eq!(
            cache.get("https://example.com/a", now).unwrap().bytes,
            b"second"
        );
        assert!(cache.get("https://example.com/b", now).is_none());
        assert!(cache.get("data:text/plain,inline", now).is_none());
        // a stale entry is not served, and is dropped by the next store
        assert!(cache
            .get("https://example.com/a", now + Duration::from_secs(10))
            .is_none());
        cache.store(
            &entry("https://example.com/b", b"third"),
            now + Duration::from_secs(11),
        );
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, 5);
    }
}
