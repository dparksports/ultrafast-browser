//! Origin-scoped storage, what `localStorage` and `sessionStorage` need: an
//! origin's key/value pairs in insertion order, 5 MiB of them per origin, and
//! — for the persistent one — a JSON file that every change replaces whole,
//! by an atomic rename.

use std::error::Error as StdError;
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use url::Url;

/// What the keys and values of one origin may take altogether, in UTF-8.
const QUOTA_BYTES: usize = 5 * 1024 * 1024;

/// The origin a page's storage belongs to: `scheme://host[:port]` for http,
/// https, ws, wss and file URLs — the port only when it is not the scheme's
/// default. `None` for an opaque origin (data:, about:, blob:, anything
/// else): it has no storage of its own.
pub fn storage_origin(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss" | "file") {
        return None;
    }
    // a file URL without a host (`file:///C:/…`) has the origin `file://`
    let host = url.host_str().unwrap_or_default();
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some(format!("{}://{host}{port}", url.scheme()))
}

/// The key/value pairs of one origin, in insertion order.
type Entries = Vec<(String, String)>;

/// A store of origins' key/value pairs. [`Storage::open`] keeps it in a JSON
/// file — every change is written to the file at once, whole and by an
/// atomic replace — and [`Storage::in_memory`] keeps it in memory only,
/// which is what a store for the session wants.
#[derive(Debug, Default)]
pub struct Storage {
    /// `(origin, entries)` for each origin that has entries, in the order
    /// the origins were first written to
    origins: Vec<(String, Entries)>,
    /// the JSON file behind the store; `None` for the one in memory
    path: Option<PathBuf>,
    /// a change was made that the file does not have yet
    dirty: bool,
}

#[derive(Debug)]
pub enum StorageError {
    /// The keys and values of the origin would take more than 5 MiB of
    /// UTF-8. Nothing was stored.
    QuotaExceeded,
    /// The file behind the store could not be replaced. The change itself
    /// is kept in memory — the page goes on seeing it — and the next write
    /// that succeeds puts it in the file.
    Io(io::Error),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuotaExceeded => f.write_str("the storage quota of 5 MiB is exceeded"),
            Self::Io(error) => write!(f, "the storage file could not be written: {error}"),
        }
    }
}

impl StdError for StorageError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::QuotaExceeded => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl Storage {
    /// The store kept in the JSON file at `path`, `{ origin: { key: value } }`.
    /// A file that does not exist yet is an empty store. One that cannot be
    /// read, or is not such a file, is an error — and it is left as it is:
    /// nothing is written over data that could not be understood.
    pub fn open(path: &Path) -> io::Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let origins = read_store(&bytes, path)?;
        Ok(Self {
            origins,
            path: Some(path.to_path_buf()),
            dirty: false,
        })
    }

    /// A store that lives in memory only, for as long as the session does.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The value under `key`.
    pub fn get(&self, origin: &str, key: &str) -> Option<String> {
        let entries = self.entries_of(origin)?;
        let (_, value) = entries.iter().find(|(name, _)| name == key)?;
        Some(value.clone())
    }

    /// Store `value` under `key` (either may be empty). A key that exists
    /// keeps its position and takes the new value; a new one goes last.
    ///
    /// The origin's keys and values may take 5 MiB of UTF-8 altogether —
    /// counted as they are, without the JSON around them. Past that nothing
    /// is stored, and [`StorageError::QuotaExceeded`] comes back.
    pub fn set(&mut self, origin: &str, key: &str, value: &str) -> Result<(), StorageError> {
        let known = self.origins.iter().position(|(name, _)| name == origin);
        let entries = known.map_or(&[][..], |at| self.origins[at].1.as_slice());
        let size = |(name, stored): &(String, String)| name.len() + stored.len();
        let before: usize = entries.iter().map(size).sum();
        let replaced = entries.iter().find(|(name, _)| name == key).map_or(0, size);
        let after = before
            .saturating_sub(replaced)
            .saturating_add(key.len())
            .saturating_add(value.len());
        if after > QUOTA_BYTES {
            return Err(StorageError::QuotaExceeded);
        }
        let at = known.unwrap_or_else(|| {
            self.origins.push((origin.to_string(), Entries::new()));
            self.origins.len() - 1
        });
        upsert(&mut self.origins[at].1, key.to_string(), value.to_string());
        self.changed()
    }

    /// Take `key` away; `false` when there was no such key.
    pub fn remove(&mut self, origin: &str, key: &str) -> Result<bool, StorageError> {
        let Some(at) = self.origins.iter().position(|(name, _)| name == origin) else {
            return Ok(false);
        };
        let entries = &mut self.origins[at].1;
        let Some(key_at) = entries.iter().position(|(name, _)| name == key) else {
            return Ok(false);
        };
        entries.remove(key_at);
        // an origin without entries is not kept
        if entries.is_empty() {
            self.origins.remove(at);
        }
        self.changed()?;
        Ok(true)
    }

    /// Take every key of the origin away.
    pub fn clear(&mut self, origin: &str) -> Result<(), StorageError> {
        if let Some(at) = self.origins.iter().position(|(name, _)| name == origin) {
            self.origins.remove(at);
            return self.changed();
        }
        Ok(())
    }

    /// The origin's keys, in the order they were first set.
    pub fn keys(&self, origin: &str) -> Vec<String> {
        self.entries_of(origin)
            .unwrap_or(&[])
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// How many keys the origin has.
    pub fn len(&self, origin: &str) -> usize {
        self.entries_of(origin).map_or(0, |entries| entries.len())
    }

    /// Write the file now, with everything that is in the store. There is
    /// nothing to write for a store in memory, nor when no change is
    /// pending: a change goes to the file as it is made.
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(path) = self.path.as_deref().filter(|_| self.dirty) {
            write_atomically(path, &encode_json(&self.origins))?;
        }
        // a store in memory has nothing to catch up on either
        self.dirty = false;
        Ok(())
    }

    fn entries_of(&self, origin: &str) -> Option<&[(String, String)]> {
        self.origins
            .iter()
            .find(|(name, _)| name == origin)
            .map(|(_, entries)| entries.as_slice())
    }

    /// A change was made: to the file at once, when there is one.
    fn changed(&mut self) -> Result<(), StorageError> {
        self.dirty = true;
        self.flush().map_err(StorageError::Io)
    }
}

/// Set `key` to `value`: an existing key keeps its position, a new one goes
/// last.
fn upsert(entries: &mut Entries, key: String, value: String) {
    match entries.iter_mut().find(|(name, _)| *name == key) {
        Some((_, old)) => *old = value,
        None => entries.push((key, value)),
    }
}

/// The store as JSON, one origin per line, non-ASCII as it is:
///
/// ```text
/// {
///   "https://example.com": {"theme": "dark", "visits": "3"},
///   "file://": {"x": "y"}
/// }
/// ```
fn encode_json(origins: &[(String, Entries)]) -> String {
    let mut json = String::from("{");
    for (i, (origin, entries)) in origins.iter().enumerate() {
        json.push_str(if i == 0 { "\n  " } else { ",\n  " });
        write_json_string(&mut json, origin);
        json.push_str(": {");
        for (i, (key, value)) in entries.iter().enumerate() {
            if i > 0 {
                json.push_str(", ");
            }
            write_json_string(&mut json, key);
            json.push_str(": ");
            write_json_string(&mut json, value);
        }
        json.push('}');
    }
    if !origins.is_empty() {
        json.push('\n');
    }
    json.push('}');
    json
}

/// A JSON string: quotes, backslashes and control characters escaped, and
/// nothing else — the rest round-trips as the UTF-8 it is.
fn write_json_string(json: &mut String, text: &str) {
    json.push('"');
    for c in text.chars() {
        match c {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{08}' => json.push_str("\\b"),
            '\u{0c}' => json.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(json, "\\u{:04x}", u32::from(c));
            }
            c => json.push(c),
        }
    }
    json.push('"');
}

/// Put `contents` at `path` so that the file is always either the old one or
/// the new one, never a mix: the new text goes to a temporary file next to
/// it, which then replaces it by a rename. When anything fails on the way
/// the temporary file is removed, and the error is returned.
fn write_atomically(path: &Path, contents: &str) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a path to a file", path.display()),
        )
    })?;
    // an empty directory is the working one
    let directory = path.parent().unwrap_or(Path::new(""));
    // a directory that is not there yet is made
    fs::create_dir_all(directory)?;
    // unique to this write, so that two writers never share a temporary file
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temporary = directory.join(format!(
        "{}.{}.{stamp}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let written = File::create(&temporary).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        // on disk before it takes the place of the old file
        file.sync_all()
    });
    match written.and_then(|()| fs::rename(&temporary, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// Read `{ origin: { key: value } }`.
///
/// A file edited by hand gets some slack: a byte-order mark, trailing
/// commas, a key set twice (the last value wins, at its first position) and
/// values that are a number, `true`, `false` or `null` (kept as their text)
/// all read. What does not read — a truncated file, an origin that is not an
/// object, a value that is an array or an object — is an error naming the
/// spot, so that a damaged file is reported instead of being written over.
fn read_store(bytes: &[u8], path: &Path) -> io::Result<Vec<(String, Entries)>> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    let mut parser = Parser { bytes, pos: 0 };
    parser.document().map_err(|detail| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {detail}", path.display()),
        )
    })
}

/// A small JSON reader for the store's one shape. `pos` is the byte it is at;
/// errors say where the text went wrong.
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.pos += 1;
        }
    }

    /// Whether, whitespace skipped, the next byte is `byte`.
    fn next_is(&mut self, byte: u8) -> bool {
        self.skip_whitespace();
        self.bytes.get(self.pos) == Some(&byte)
    }

    /// Take the next byte, which has to be `byte`.
    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.next_is(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!(
                "expected {} at byte {}",
                char::from(byte),
                self.pos
            ))
        }
    }

    /// Whether another entry follows: a comma that is not a trailing one —
    /// a comma right before `closing` ends the list.
    fn more(&mut self, closing: u8) -> Result<bool, String> {
        if !self.next_is(b',') {
            return Ok(false);
        }
        self.pos += 1;
        Ok(!self.next_is(closing))
    }

    /// The whole file: `{ "origin": { "key": value, … }, … }`.
    fn document(&mut self) -> Result<Vec<(String, Entries)>, String> {
        self.expect(b'{')?;
        let mut origins: Vec<(String, Entries)> = Vec::new();
        if !self.next_is(b'}') {
            loop {
                let origin = self.string()?;
                self.expect(b':')?;
                let entries = self.object()?;
                // an origin written twice is read as one, its later values
                // winning over the earlier ones
                match origins.iter_mut().find(|(name, _)| *name == origin) {
                    Some((_, known)) => {
                        for (key, value) in entries {
                            upsert(known, key, value);
                        }
                    }
                    None if !entries.is_empty() => origins.push((origin, entries)),
                    None => {}
                }
                if !self.more(b'}')? {
                    break;
                }
            }
        }
        self.expect(b'}')?;
        self.skip_whitespace();
        if self.pos != self.bytes.len() {
            return Err(format!(
                "unexpected data at byte {}, after the closing brace",
                self.pos
            ));
        }
        Ok(origins)
    }

    /// An origin's `{ "key": value, … }`.
    fn object(&mut self) -> Result<Entries, String> {
        self.expect(b'{')?;
        let mut entries = Entries::new();
        if !self.next_is(b'}') {
            loop {
                let key = self.string()?;
                self.expect(b':')?;
                let value = self.scalar()?;
                upsert(&mut entries, key, value);
                if !self.more(b'}')? {
                    break;
                }
            }
        }
        self.expect(b'}')?;
        Ok(entries)
    }

    /// A value: a string, or the text of a number, `true`, `false` or `null`.
    fn scalar(&mut self) -> Result<String, String> {
        self.skip_whitespace();
        match self.bytes.get(self.pos) {
            Some(b'"') => self.string(),
            Some(b'-' | b'0'..=b'9') => {
                let start = self.pos;
                while self
                    .bytes
                    .get(self.pos)
                    .is_some_and(|byte| byte.is_ascii_digit() || b"-.+eE".contains(byte))
                {
                    self.pos += 1;
                }
                Ok(self.bytes[start..self.pos]
                    .iter()
                    .map(|&byte| char::from(byte))
                    .collect())
            }
            Some(_) => {
                let rest = &self.bytes[self.pos..];
                for literal in ["true", "false", "null"] {
                    if rest.starts_with(literal.as_bytes()) {
                        self.pos += literal.len();
                        return Ok(literal.to_string());
                    }
                }
                match rest[0] {
                    b'{' | b'[' => Err(format!(
                        "the value at byte {} is an object or an array; values are strings",
                        self.pos
                    )),
                    _ => Err(format!("expected a value at byte {}", self.pos)),
                }
            }
            None => Err(format!("expected a value at byte {}", self.pos)),
        }
    }

    /// A JSON string with its escapes resolved; it has to be UTF-8.
    fn string(&mut self) -> Result<String, String> {
        self.skip_whitespace();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("expected a string at byte {}", self.pos));
        }
        self.pos += 1;
        let start = self.pos;
        // where the run of bytes without escapes began
        let mut raw_from = start;
        // the string's bytes, once an escape made plain slicing impossible
        let mut decoded: Option<Vec<u8>> = None;
        loop {
            match self.bytes.get(self.pos) {
                Some(b'"') => break,
                Some(b'\\') => {
                    let at = self.pos;
                    self.pos += 1;
                    let escape = self.escape(at)?;
                    let buffer = decoded.get_or_insert_with(Vec::new);
                    buffer.extend_from_slice(&self.bytes[raw_from..at]);
                    buffer.extend_from_slice(&escape);
                    raw_from = self.pos;
                }
                Some(_) => self.pos += 1,
                None => {
                    return Err(format!(
                        "no closing quote for the string starting at byte {start}"
                    ));
                }
            }
        }
        let end = self.pos;
        self.pos += 1;
        let text = match decoded {
            // the common case: no escape, so the slice is the string
            None => String::from_utf8(self.bytes[start..end].to_vec()),
            Some(mut buffer) => {
                buffer.extend_from_slice(&self.bytes[raw_from..end]);
                String::from_utf8(buffer)
            }
        };
        text.map_err(|_| format!("invalid UTF-8 in the string ending at byte {end}"))
    }

    /// The escape after a backslash, as UTF-8; `self.pos` is at its first
    /// byte and `at` at the backslash.
    fn escape(&mut self, at: usize) -> Result<Vec<u8>, String> {
        let Some(&byte) = self.bytes.get(self.pos) else {
            return Err(format!("an escape cut off at byte {at}"));
        };
        self.pos += 1;
        Ok(match byte {
            b'"' => vec![b'"'],
            b'\\' => vec![b'\\'],
            b'/' => vec![b'/'],
            b'b' => vec![0x08],
            b'f' => vec![0x0C],
            b'n' => vec![b'\n'],
            b'r' => vec![b'\r'],
            b't' => vec![b'\t'],
            b'u' => self.unicode_escape(at)?,
            _ => return Err(format!("an unknown escape at byte {at}")),
        })
    }

    /// `\uXXXX`; a code point above U+FFFF comes as a surrogate pair.
    fn unicode_escape(&mut self, at: usize) -> Result<Vec<u8>, String> {
        let code = self.hex4(at)?;
        let lone = || format!("a lone surrogate escape at byte {at}");
        let code = if (0xD800..=0xDBFF).contains(&code) {
            if !self
                .bytes
                .get(self.pos..self.pos + 2)
                .is_some_and(|next| next == b"\\u")
            {
                return Err(lone());
            }
            self.pos += 2;
            let low = self.hex4(at)?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(lone());
            }
            0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
        } else {
            code
        };
        let character = char::from_u32(code).ok_or_else(lone)?;
        Ok(character.to_string().into_bytes())
    }

    /// Four hexadecimal digits.
    fn hex4(&mut self, at: usize) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| format!("a \\u escape cut off at byte {at}"))?;
        let mut code = 0;
        for &digit in digits {
            let value = char::from(digit)
                .to_digit(16)
                .ok_or_else(|| format!("a \\u escape that is not hexadecimal at byte {at}"))?;
            code = code * 16 + value;
        }
        self.pos += 4;
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use super::*;
    use crate::XorShift;

    const PAGE: &str = "https://example.com";
    const OTHER: &str = "https://other.example";

    /// A directory of the test's own, emptied first: tests run in parallel.
    fn scratch_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("uf-net-tests")
            .join(format!("storage-{test}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// The names in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// Whether a call was refused for the quota.
    fn over_quota<T>(result: &Result<T, StorageError>) -> bool {
        matches!(result, Err(StorageError::QuotaExceeded))
    }

    #[test]
    fn storage_origin_is_scheme_host_and_port() {
        // scheme, host, and the port unless it is the scheme's default
        for (url, origin) in [
            ("http://example.com/a/b?q=1#frag", "http://example.com"),
            ("http://example.com:80/", "http://example.com"),
            ("http://example.com:8080/", "http://example.com:8080"),
            ("https://example.com:443/", "https://example.com"),
            ("https://example.com:8443/x", "https://example.com:8443"),
            ("http://Example.COM:80/", "http://example.com"),
            ("http://user:password@example.com/", "http://example.com"),
            ("http://[::1]/", "http://[::1]"),
            ("http://[::1]:8080/", "http://[::1]:8080"),
            ("https://bücher.example/", "https://xn--bcher-kva.example"),
            ("ws://example.com/socket", "ws://example.com"),
            ("ws://example.com:80/socket", "ws://example.com"),
            ("ws://example.com:8080", "ws://example.com:8080"),
            ("wss://example.com:443", "wss://example.com"),
            ("file:///C:/Users/me/page.html", "file://"),
            ("file://server/share/page.html", "file://server"),
        ] {
            assert_eq!(storage_origin(url).as_deref(), Some(origin), "{url}");
        }
        // scheme and port are part of the origin, the path and query are not
        assert_ne!(
            storage_origin("http://example.com"),
            storage_origin("https://example.com")
        );
        assert_ne!(
            storage_origin("http://example.com"),
            storage_origin("http://example.com:8080")
        );
        assert_eq!(
            storage_origin("https://example.com/a"),
            storage_origin("https://example.com/b?x=1")
        );
    }

    #[test]
    fn opaque_origins_have_no_storage() {
        for url in [
            "data:text/html,hi",
            "about:blank",
            "blob:https://example.com/3c0b5a1e",
            "ftp://example.com/x",
            "chrome://settings",
            "javascript:void(0)",
            "mailto:a@example.com",
            "not a url",
            "",
        ] {
            assert_eq!(storage_origin(url), None, "{url}");
        }
    }

    #[test]
    fn values_round_trip_through_the_file() {
        let dir = scratch_dir("round-trip");
        let path = dir.join("local-storage.json");
        let mut store = Storage::open(&path).expect("a missing file is an empty store");
        assert_eq!(store.get(PAGE, "theme"), None);
        assert_eq!(store.keys(PAGE), Vec::<String>::new());
        assert_eq!(store.len(PAGE), 0);
        // nothing to write, so nothing is written
        store.flush().unwrap();
        assert!(!path.exists());

        store.set(PAGE, "theme", "dark").unwrap();
        store.set(PAGE, "visits", "3").unwrap();
        store.set(OTHER, "theme", "light").unwrap();
        assert_eq!(store.get(PAGE, "theme").as_deref(), Some("dark"));
        assert_eq!(store.get(PAGE, "visits").as_deref(), Some("3"));
        assert_eq!(store.get(OTHER, "theme").as_deref(), Some("light"));
        assert_eq!(store.get(PAGE, "missing"), None);
        assert_eq!(store.get("https://nowhere.example", "theme"), None);
        assert_eq!(listing(&dir), ["local-storage.json"]);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"https://example.com\": {\"theme\": \"dark\", \"visits\": \"3\"},\n  \
             \"https://other.example\": {\"theme\": \"light\"}\n}"
        );

        // a set changes the value where the key is; a remove takes the key out
        store.set(PAGE, "theme", "light").unwrap();
        assert!(store.remove(PAGE, "visits").unwrap());
        assert!(!store.remove(PAGE, "visits").unwrap());
        assert!(!store.remove(OTHER, "nothing").unwrap());
        drop(store);

        let mut store = Storage::open(&path).unwrap();
        assert_eq!(store.keys(PAGE), ["theme"]);
        assert_eq!(store.get(PAGE, "theme").as_deref(), Some("light"));
        assert_eq!(store.len(PAGE), 1);
        // clearing one origin leaves the others
        store.clear(PAGE).unwrap();
        assert_eq!(store.len(PAGE), 0);
        assert_eq!(store.keys(PAGE), Vec::<String>::new());
        assert_eq!(store.get(OTHER, "theme").as_deref(), Some("light"));
        store.clear("https://nowhere.example").unwrap();
        drop(store);

        let store = Storage::open(&path).unwrap();
        assert_eq!(store.len(PAGE), 0);
        assert_eq!(store.keys(OTHER), ["theme"]);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"https://other.example\": {\"theme\": \"light\"}\n}"
        );
    }

    #[test]
    fn quota_is_five_mib_of_utf8_per_origin() {
        let mut store = Storage::in_memory();
        // exactly the quota fits, key and value counted
        let full = "x".repeat(QUOTA_BYTES - 1);
        store.set(PAGE, "a", &full).unwrap();
        assert_eq!(
            store.get(PAGE, "a").as_ref().map(String::len),
            Some(QUOTA_BYTES - 1)
        );
        // one byte more is refused, and nothing changes
        assert!(over_quota(&store.set(PAGE, "b", "x")));
        assert_eq!(store.keys(PAGE), ["a"]);
        // bytes are counted, not characters: é is two
        let wide = "é".repeat(QUOTA_BYTES / 2);
        assert!(over_quota(&store.set(PAGE, "a", &wide)));
        assert_eq!(
            store.get(PAGE, "a").as_ref().map(String::len),
            Some(QUOTA_BYTES - 1)
        );
        // the key counts too: one byte of room is left, and "c" takes it
        store.set(PAGE, "a", &"x".repeat(QUOTA_BYTES - 2)).unwrap();
        assert!(over_quota(&store.set(PAGE, "cc", "")));
        store.set(PAGE, "c", "").unwrap();
        assert_eq!(store.get(PAGE, "c").as_deref(), Some(""));
        assert!(over_quota(&store.set(PAGE, "c", "x")));
        assert_eq!(store.get(PAGE, "c").as_deref(), Some(""));
        // every origin has the quota of its own
        store.set(OTHER, "b", &full).unwrap();
        assert_eq!(store.len(OTHER), 1);
        // and a remove gives the room back
        assert!(store.remove(PAGE, "a").unwrap());
        store.set(PAGE, "c", &"y".repeat(1000)).unwrap();
        assert_eq!(store.keys(PAGE), ["c"]);
        assert_eq!(store.get(PAGE, "c").as_ref().map(String::len), Some(1000));
    }

    #[test]
    fn origins_do_not_share_keys() {
        let mut store = Storage::in_memory();
        let origins = [
            storage_origin("http://example.com/a").unwrap(),
            storage_origin("https://example.com/").unwrap(),
            storage_origin("https://example.com:8443/").unwrap(),
            storage_origin("wss://example.com/socket").unwrap(),
            storage_origin("file:///C:/page.html").unwrap(),
        ];
        assert_eq!(
            origins,
            [
                "http://example.com",
                "https://example.com",
                "https://example.com:8443",
                "wss://example.com",
                "file://",
            ]
        );
        for (i, origin) in origins.iter().enumerate() {
            store.set(origin, "shared", &format!("value {i}")).unwrap();
            store.set(origin, &format!("only {i}"), "mine").unwrap();
        }
        for (i, origin) in origins.iter().enumerate() {
            let expected = format!("value {i}");
            assert_eq!(
                store.get(origin, "shared").as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                store.get(origin, &format!("only {i}")).as_deref(),
                Some("mine")
            );
            assert_eq!(
                store.keys(origin),
                vec!["shared".to_string(), format!("only {i}")]
            );
            assert_eq!(store.len(origin), 2);
        }
        // a change to one origin touches no other
        store.clear(&origins[1]).unwrap();
        assert!(store.remove(&origins[0], "shared").unwrap());
        for (i, origin) in origins.iter().enumerate() {
            let kept = match i {
                0 => 1,
                1 => 0,
                _ => 2,
            };
            assert_eq!(store.len(origin), kept, "{origin}");
        }
    }

    #[test]
    fn keys_keep_insertion_order() {
        let dir = scratch_dir("order");
        let path = dir.join("local-storage.json");
        let mut store = Storage::open(&path).unwrap();
        for key in ["last", "first", "middle", "again"] {
            store.set(PAGE, key, "1").unwrap();
        }
        store.set(OTHER, "x", "1").unwrap();
        // a new value keeps the key where it was
        store.set(PAGE, "first", "2").unwrap();
        assert_eq!(store.keys(PAGE), ["last", "first", "middle", "again"]);
        // a removed key that comes back goes last
        assert!(store.remove(PAGE, "middle").unwrap());
        store.set(PAGE, "middle", "3").unwrap();
        assert_eq!(store.keys(PAGE), ["last", "first", "again", "middle"]);
        drop(store);

        // and all of that is what the file keeps
        let store = Storage::open(&path).unwrap();
        assert_eq!(store.keys(PAGE), ["last", "first", "again", "middle"]);
        assert_eq!(store.get(PAGE, "first").as_deref(), Some("2"));
        assert_eq!(store.get(PAGE, "middle").as_deref(), Some("3"));
        assert_eq!(store.keys(OTHER), ["x"]);
        assert_eq!(store.keys("https://nowhere.example"), Vec::<String>::new());
    }

    #[test]
    fn changes_are_written_at_once_and_flush_leaves_no_temp_file() {
        let dir = scratch_dir("flush");
        let path = dir.join("local-storage.json");
        let mut store = Storage::open(&path).unwrap();
        for i in 0..20 {
            let expected = format!("value{i}");
            store.set(PAGE, &format!("key{i}"), &expected).unwrap();
            // every change is on disk by the time set returns
            let on_disk = Storage::open(&path).unwrap();
            assert_eq!(on_disk.keys(PAGE).len(), i + 1);
            assert_eq!(
                on_disk.get(PAGE, &format!("key{i}")).as_deref(),
                Some(expected.as_str())
            );
            // and nothing but the file is in the directory
            assert_eq!(listing(&dir), ["local-storage.json"]);
        }
        store.flush().unwrap();
        assert!(store.remove(PAGE, "key7").unwrap());
        store.clear(OTHER).unwrap();
        store.flush().unwrap();
        store.clear(PAGE).unwrap();
        store.flush().unwrap();
        assert_eq!(listing(&dir), ["local-storage.json"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");

        // a directory that is not there yet is made by the first write, and
        // only then
        let nested = dir.join("a").join("b").join("local-storage.json");
        let mut store = Storage::open(&nested).unwrap();
        store.flush().unwrap();
        assert_eq!(listing(&dir), ["local-storage.json"]);
        store.set(PAGE, "k", "v").unwrap();
        assert_eq!(listing(&dir), ["a", "local-storage.json"]);
        assert_eq!(listing(nested.parent().unwrap()), ["local-storage.json"]);
        assert_eq!(
            Storage::open(&nested).unwrap().get(PAGE, "k").as_deref(),
            Some("v")
        );
    }

    #[test]
    fn a_failed_write_is_reported_and_retried() {
        let dir = scratch_dir("failed-write");
        // the directory is not there yet...
        let path = dir.join("sub").join("local-storage.json");
        let mut store = Storage::open(&path).unwrap();
        // ...and now a file stands where it would have to be made
        std::fs::write(dir.join("sub"), "not a directory").unwrap();
        let error = store.set(PAGE, "k", "v").unwrap_err();
        assert!(
            matches!(&error, StorageError::Io(error) if error.kind() == io::ErrorKind::AlreadyExists),
            "{error}"
        );
        // the change is still there for this session, and no file is left behind
        assert_eq!(store.get(PAGE, "k").as_deref(), Some("v"));
        assert_eq!(listing(&dir), ["sub"]);

        // once the way is free, the next write puts everything in the file
        std::fs::remove_file(dir.join("sub")).unwrap();
        store.flush().unwrap();
        assert_eq!(listing(&dir), ["sub"]);
        assert_eq!(listing(&dir.join("sub")), ["local-storage.json"]);
        assert_eq!(
            Storage::open(&path).unwrap().get(PAGE, "k").as_deref(),
            Some("v")
        );

        // a rename that cannot work — the destination is a directory — is
        // reported the same way, and the temporary file is cleaned up
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let error = store.set(PAGE, "k", "v2").unwrap_err();
        assert!(matches!(error, StorageError::Io(_)), "{error}");
        assert_eq!(listing(&dir.join("sub")), ["local-storage.json"]);
        assert_eq!(store.get(PAGE, "k").as_deref(), Some("v2"));
        std::fs::remove_dir(&path).unwrap();
        store.flush().unwrap();
        assert_eq!(
            Storage::open(&path).unwrap().get(PAGE, "k").as_deref(),
            Some("v2")
        );
    }

    #[test]
    fn a_damaged_file_is_reported_and_left_alone() {
        let dir = scratch_dir("damaged");
        let path = dir.join("local-storage.json");
        let damaged: &[&[u8]] = &[
            // cut off
            b"{",
            b"{\"https://example.com\": {\"k\": ",
            b"{\"https://example.com\": {\"k\": \"v\"",
            b"{\"a\": {\"k\": \"unterminated}",
            // not this shape
            b"[]",
            b"null",
            b"{\"a\": 5}",
            b"{\"a\": \"v\"}",
            b"{\"a\": {\"k\": [1, 2]}}",
            b"{\"a\": {\"k\": {\"nested\": \"v\"}}}",
            b"{\"a\": {\"k\": tru}}",
            // escapes that are not
            b"{\"a\": {\"k\": \"\\ud800\"}}",
            b"{\"a\": {\"k\": \"\\ud83d\"}}",
            b"{\"a\": {\"k\": \"\\uZZZZ\"}}",
            b"{\"a\": {\"k\": \"\\u00\"}}",
            b"{\"a\": {\"k\": \"\\q\"}}",
            b"{\"a\": {\"k\": \"x\\",
            // not UTF-8
            b"{\"a\": {\"k\": \"\xff\"}}",
            // more than the one object
            b"{\"a\": {\"k\": \"v\"}} trailing",
            b"{} {}",
        ];
        for bytes in damaged {
            std::fs::write(&path, bytes).unwrap();
            let error = Storage::open(&path).expect_err("a damaged file is an error");
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{:?}: {error}",
                String::from_utf8_lossy(bytes)
            );
            assert!(error.to_string().contains("local-storage.json"), "{error}");
            // and it was not written over
            assert_eq!(std::fs::read(&path).unwrap(), *bytes);
        }
        // a directory where the file should be is not read as a store either
        let directory = dir.join("directory.json");
        std::fs::create_dir(&directory).unwrap();
        assert!(Storage::open(&directory).is_err());
    }

    #[test]
    fn the_reader_gives_a_hand_edited_file_some_slack() {
        let dir = scratch_dir("slack");
        let path = dir.join("local-storage.json");
        let text = concat!(
            "\u{feff}{\n",
            "  \"https://example.com\": { \"a\": \"one\", \"b\": 2, \"c\": true, \"d\": false, \"e\": null, \"a\": \"again\", },\n",
            "  \"https://example.com\": { \"f\": \"5\", },\n",
            "  \"https://empty.example\": {},\n",
            "  \"file://\": {\"x\": \"-1.5e3\"}\n",
            "}\n"
        );
        std::fs::write(&path, text).unwrap();
        let mut store = Storage::open(&path).unwrap();
        assert_eq!(store.keys(PAGE), ["a", "b", "c", "d", "e", "f"]);
        for (key, value) in [
            ("a", "again"),
            ("b", "2"),
            ("c", "true"),
            ("d", "false"),
            ("e", "null"),
            ("f", "5"),
        ] {
            assert_eq!(store.get(PAGE, key).as_deref(), Some(value), "{key}");
        }
        assert_eq!(store.len("https://empty.example"), 0);
        assert_eq!(store.get("file://", "x").as_deref(), Some("-1.5e3"));
        // the next write puts the slack right
        store.set("file://", "y", "1").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            concat!(
                "{\n",
                "  \"https://example.com\": {\"a\": \"again\", \"b\": \"2\", \"c\": \"true\", \"d\": \"false\", \"e\": \"null\", \"f\": \"5\"},\n",
                "  \"file://\": {\"x\": \"-1.5e3\", \"y\": \"1\"}\n",
                "}"
            )
        );
    }

    #[test]
    fn an_empty_file_is_an_empty_store() {
        let dir = scratch_dir("empty");
        let path = dir.join("local-storage.json");
        for blank in ["", " \r\n\t", "\u{feff}"] {
            std::fs::write(&path, blank).unwrap();
            let mut store = Storage::open(&path).unwrap();
            assert_eq!(store.len(PAGE), 0, "{blank:?}");
            assert!(!store.dirty);
            store.set(PAGE, "k", "v").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "{\n  \"https://example.com\": {\"k\": \"v\"}\n}"
            );
        }
    }

    #[test]
    fn strings_round_trip_exactly() {
        let dir = scratch_dir("strings");
        let path = dir.join("local-storage.json");
        let samples = [
            "plain",
            "quote\" backslash\\ slash/",
            "line\nbreak\r tab\t backspace\u{8} form\u{c}",
            "nul\0 and \u{1f} and \u{1} controls, then \u{7f}",
            "café 中文 😀 \u{2028}\u{2029}\u{feff}",
            "ends with a backslash\\",
            "}}\"{}:,[]",
            "\u{10ffff}",
        ];
        {
            let mut store = Storage::open(&path).unwrap();
            for (i, sample) in samples.iter().enumerate() {
                store.set(PAGE, sample, sample).unwrap();
                store.set(PAGE, &format!("key {i}"), sample).unwrap();
                store
                    .set(&format!("https://{}.example", i), "key", sample)
                    .unwrap();
            }
            // the empty key and the empty value are both allowed
            store.set(PAGE, "", "").unwrap();
            assert_eq!(store.get(PAGE, "").as_deref(), Some(""));
            store.set(PAGE, "", "the value of the empty key").unwrap();
        }
        let store = Storage::open(&path).unwrap();
        for (i, &sample) in samples.iter().enumerate() {
            assert_eq!(
                store.get(PAGE, sample).as_deref(),
                Some(sample),
                "sample {i}"
            );
            assert_eq!(
                store.get(PAGE, &format!("key {i}")).as_deref(),
                Some(sample)
            );
            assert_eq!(
                store
                    .get(&format!("https://{}.example", i), "key")
                    .as_deref(),
                Some(sample),
                "origin {i}"
            );
        }
        assert_eq!(
            store.get(PAGE, "").as_deref(),
            Some("the value of the empty key")
        );
        assert_eq!(store.keys(PAGE).first().map(String::as_str), Some("plain"));
        assert_eq!(store.keys(PAGE).last().map(String::as_str), Some(""));
        assert_eq!(store.len(PAGE), 2 * samples.len() + 1);

        // the file escapes what JSON must, and writes everything else as it is
        let text = std::fs::read_to_string(&path).unwrap();
        for expected in [
            "\"quote\\\" backslash\\\\ slash/\": \"quote\\\" backslash\\\\ slash/\"",
            "\"line\\nbreak\\r tab\\t backspace\\b form\\f\": ",
            "\"nul\\u0000 and \\u001f and \\u0001 controls, then \u{7f}\": ",
            "\"café 中文 😀 \u{2028}\u{2029}\u{feff}\"",
            // the last code point, written as it is
            "\"\u{10ffff}\"",
        ] {
            assert!(
                text.contains(expected),
                "the file lacks {expected:?}:\n{text}"
            );
        }
    }

    #[test]
    fn the_in_memory_store_writes_nothing() {
        let mut store = Storage::in_memory();
        assert_eq!(store.flush().unwrap(), ());
        store.set(PAGE, "k", "v").unwrap();
        store.flush().unwrap();
        assert!(store.path.is_none());
        assert!(!store.dirty);
        assert_eq!(store.get(PAGE, "k").as_deref(), Some("v"));
        // the same rules as any other store
        assert!(!store.remove(PAGE, "x").unwrap());
        assert_eq!(store.clear(PAGE).unwrap(), ());
        assert_eq!(store.len(PAGE), 0);
    }

    #[test]
    fn errors_display() {
        let quota = StorageError::QuotaExceeded;
        assert_eq!(quota.to_string(), "the storage quota of 5 MiB is exceeded");
        assert!(quota.source().is_none());
        let io_error = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let error = StorageError::Io(io_error);
        assert_eq!(
            error.to_string(),
            "the storage file could not be written: denied"
        );
        assert_eq!(error.source().unwrap().to_string(), "denied");
        fn is_error(_: &dyn StdError) {}
        is_error(&error);
    }

    #[test]
    fn the_reader_stands_any_bytes() {
        let mut rng = XorShift(0x5EED_5EED_5EED_5EED);
        let path = Path::new("storage.json");
        for _ in 0..20_000 {
            let mut bytes: Vec<u8> = (0..rng.below(60))
                .map(|_| (rng.next() >> 33) as u8)
                .collect();
            // with store-shaped text mixed in
            if rng.below(2) == 0 {
                bytes.extend_from_slice(b"{\"origin\": {\"key\": \"value\"}}");
            }
            if rng.below(3) == 0 {
                bytes.extend_from_slice(b"{}\"\\ud83d\\ude00:, \xEF\xBB\xBF\n\t");
            }
            match read_store(&bytes, path) {
                // whatever reads goes back into JSON that reads the same
                Ok(origins) => {
                    let json = encode_json(&origins);
                    assert_eq!(read_store(json.as_bytes(), path).unwrap(), origins);
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}"),
            }
        }

        // a good file, every way it could be cut or changed
        let good = concat!(
            "{\n",
            "  \"https://example.com\": {\"a\": \"1\", \"b\": \"x\\n\\\"y\\\\z\\u00e9\\ud83d\\ude00\"},\n",
            "  \"https://other.example\": {\"c\": \"3\"}\n",
            "}"
        )
        .as_bytes();
        let origins = read_store(good, path).unwrap();
        let expected = "x\n\"y\\zé😀";
        assert_eq!(origins.len(), 2);
        assert_eq!(
            origins[0],
            (
                PAGE.to_string(),
                vec![
                    ("a".to_string(), "1".to_string()),
                    ("b".to_string(), expected.to_string())
                ]
            )
        );
        assert_eq!(origins[1].1, [("c".to_string(), "3".to_string())]);
        // cut anywhere after the first byte: an error, never a partial store
        // (zero bytes are an empty file, which is an empty store)
        for cut in 1..good.len() {
            let result = read_store(&good[..cut], path);
            assert!(result.is_err(), "{cut} bytes read as a store: {result:?}");
        }
        // a byte changed anywhere: read or refused, but never a panic
        for at in 0..good.len() {
            for delta in [1u8, 0x20, 0x80, 0xFF] {
                let mut changed = good.to_vec();
                changed[at] ^= delta;
                let _ = read_store(&changed, path);
            }
        }
        // whitespace wherever a token may go. Inside a string it is data,
        // like the tab in the value here.
        let spaced = "{ \n\r\t\"https://example.com\" \t:  { \"a\" \n: \"x\ty\" }\n, \
                      \"https://other.example\" : { } } \n";
        assert_eq!(
            read_store(spaced.as_bytes(), path).unwrap(),
            [(
                PAGE.to_string(),
                vec![("a".to_string(), "x\ty".to_string())]
            )]
        );
    }
}
