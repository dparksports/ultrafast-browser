//! WebSocket client (RFC 6455), client side, without any I/O: the handshake
//! request, the check of the server's answer, and the frame codec. The
//! caller owns the stream: it writes [`handshake_request`] out, reads the
//! response's header block and hands it to [`validate_handshake_response`],
//! then feeds everything that follows to [`FrameDecoder::push`].

use std::error::Error as StdError;
use std::fmt;
use std::fmt::Write as _;

use url::Url;

use crate::base64;
use crate::sha1::sha1;

/// Appended to the client's key before it is hashed; RFC 6455 section 1.3.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The most a control frame (close, ping, pong) may carry; section 5.5.
const MAX_CONTROL_PAYLOAD: usize = 125;

/// The most one data message may hold, in one frame or joined from
/// fragments: a peer that announces more fails the connection.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

impl Opcode {
    fn code(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    /// The opcode in a frame's first byte; `None` for one RFC 6455 reserves.
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0x0 => Self::Continuation,
            0x1 => Self::Text,
            0x2 => Self::Binary,
            0x8 => Self::Close,
            0x9 => Self::Ping,
            0xA => Self::Pong,
            _ => return None,
        })
    }

    fn is_control(self) -> bool {
        self.code() >= 0x8
    }
}

/// One message or control frame as [`FrameDecoder::push`] delivers it. Data
/// frames are whole messages: fragments were joined, so a text or binary
/// frame is complete and [`Opcode::Continuation`] never appears. A close
/// payload is empty, or a 2-byte big-endian status code followed by a UTF-8
/// reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub opcode: Opcode,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsError {
    /// The handshake response is not an HTTP/1.1 response header block; the
    /// detail says what is wrong with it.
    MalformedHandshake(String),
    /// The handshake response has this status code instead of 101.
    UnexpectedStatus(u16),
    /// A handshake header the protocol requires is missing or wrong —
    /// `Upgrade`, `Connection` or `Sec-WebSocket-Accept`. The detail says which.
    BadHandshake(String),
    /// The server masked a frame; only clients mask (section 5.1).
    MaskedFrame,
    /// A frame breaks the framing rules of section 5.2; the detail says how.
    InvalidFrame(String),
    /// A text message or a close reason is not valid UTF-8.
    InvalidUtf8,
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedHandshake(detail) => write!(f, "malformed handshake response: {detail}"),
            Self::UnexpectedStatus(status) => {
                write!(
                    f,
                    "the server answered {status}, not 101 Switching Protocols"
                )
            }
            Self::BadHandshake(detail) => {
                write!(f, "the WebSocket handshake was not accepted: {detail}")
            }
            Self::MaskedFrame => f.write_str("the server sent a masked frame; only clients mask"),
            Self::InvalidFrame(detail) => write!(f, "invalid WebSocket frame: {detail}"),
            Self::InvalidUtf8 => f.write_str("a text message or close reason is not valid UTF-8"),
        }
    }
}

impl StdError for WsError {}

/// The HTTP/1.1 upgrade request for `url` — ws:// or wss:// — carrying
/// `key` (16 random bytes: a fresh, unpredictable one per connection) and
/// the headers of `extra_headers`, `Origin` among them when wanted.
///
/// The mandatory headers come first and cannot be replaced: an extra header
/// named like one of them is left out, as is one whose name or value is not
/// legal header syntax. The request ends with an empty line.
///
/// An empty string comes back when `url` is not a ws:// or wss:// URL with a
/// host — nothing is sent then, and there is no error to return instead:
/// check for it.
pub fn handshake_request(url: &str, key: &[u8; 16], extra_headers: &[(&str, &str)]) -> String {
    let Some(url) = Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "ws" | "wss"))
    else {
        return String::new();
    };
    let Some(host) = url.host_str() else {
        return String::new();
    };
    let mut request = format!("GET {} HTTP/1.1\r\nHost: {host}", target(&url));
    if let Some(port) = url.port() {
        let _ = write!(request, ":{port}");
    }
    let _ = write!(
        request,
        "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\n",
        base64::encode(key)
    );
    for (name, value) in extra_headers {
        if !MANDATORY_HEADERS
            .iter()
            .any(|mandatory| mandatory.eq_ignore_ascii_case(name))
            && is_header_name(name)
            && is_header_value(value)
        {
            let _ = write!(request, "{name}: {value}\r\n");
        }
    }
    request.push_str("Sec-WebSocket-Version: 13\r\n\r\n");
    request
}

/// The headers the request sets itself; an extra header of the same name is
/// dropped, so that the request never carries two.
const MANDATORY_HEADERS: [&str; 5] = [
    "Host",
    "Upgrade",
    "Connection",
    "Sec-WebSocket-Key",
    "Sec-WebSocket-Version",
];

/// Path and query of the URL, with the path never empty.
fn target(url: &Url) -> String {
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    }
}

/// RFC 9110's `token`: what a header name may be made of.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// A header value: a tab, or any character but a control one — so no CR or
/// LF, and nothing can be smuggled in as another header line.
fn is_header_value(value: &str) -> bool {
    value.chars().all(|c| c == '\t' || !c.is_control())
}

/// Check the server's answer to [`handshake_request`] for the same `key`.
/// `response` is the text from the status line up to and including the
/// empty line.
///
/// It must be HTTP/1.1 or later with status 101; carry `Upgrade` with the
/// single value `websocket` and `Connection` with an `Upgrade` token (names,
/// values and tokens compare without regard to ASCII case); and carry
/// `Sec-WebSocket-Accept` equal to base64(SHA-1(key + GUID)) — the proof
/// that the server speaks this protocol, and to this handshake.
pub fn validate_handshake_response(response: &str, key: &[u8; 16]) -> Result<(), WsError> {
    let mut lines = Lines::new(response);
    // blank lines before the status line are overlooked
    let status_line = lines.find(|line| !line.is_empty()).unwrap_or_default();
    let status = parse_status_line(status_line)?;
    if status != 101 {
        return Err(WsError::UnexpectedStatus(status));
    }
    let mut headers: Vec<(&str, &str)> = Vec::new();
    let complete = loop {
        match lines.next() {
            None => break false,
            Some("") => break true,
            Some(line) => headers.push(parse_header_line(line)?),
        }
    };
    if !complete {
        return Err(WsError::MalformedHandshake(
            "the header block does not end with an empty line".to_string(),
        ));
    }
    let upgrades: Vec<&str> = tokens(&headers, "upgrade")
        .filter(|token| !token.is_empty())
        .collect();
    if upgrades.len() != 1 || !upgrades[0].eq_ignore_ascii_case("websocket") {
        return Err(WsError::BadHandshake(
            "no Upgrade header with the single value websocket".to_string(),
        ));
    }
    if !tokens(&headers, "connection").any(|token| token.eq_ignore_ascii_case("upgrade")) {
        return Err(WsError::BadHandshake(
            "no Connection header with an Upgrade token".to_string(),
        ));
    }
    let expected = expected_accept(key);
    let accepted = headers
        .iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case("sec-websocket-accept"))
        .map(|(_, value)| *value)
        .collect::<Vec<_>>();
    if accepted != [expected.as_str()] {
        return Err(WsError::BadHandshake(
            "Sec-WebSocket-Accept is missing or does not match the key".to_string(),
        ));
    }
    Ok(())
}

/// What the server must answer for `key`: base64(SHA-1(key + GUID)), the
/// key written in base64 (section 4.2.2).
fn expected_accept(key: &[u8; 16]) -> String {
    let mut input = base64::encode(key);
    input.push_str(GUID);
    base64::encode(&sha1(input.as_bytes()))
}

/// The comma-separated tokens, trimmed, of every header named `name`
/// (names compare without regard to ASCII case).
fn tokens<'a, 'h>(
    headers: &'h [(&'a str, &'a str)],
    name: &'h str,
) -> impl Iterator<Item = &'a str> + 'h {
    headers
        .iter()
        .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
}

/// The status code of a status line of HTTP/1.1 or later.
fn parse_status_line(line: &str) -> Result<u16, WsError> {
    let malformed =
        || WsError::MalformedHandshake(format!("{line:?} is not an HTTP/1.1 status line"));
    let mut fields = line.split_whitespace();
    let version = fields.next().unwrap_or_default();
    let code = fields.next().unwrap_or_default();
    let version = version.strip_prefix("HTTP/").and_then(|version| {
        // `HTTP/2` is `HTTP/2.0`
        let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    });
    if version.is_none_or(|version| version < (1, 1)) || code.len() != 3 {
        return Err(malformed());
    }
    code.parse().map_err(|_| malformed())
}

/// `Name: value`, the value without the whitespace around it.
fn parse_header_line(line: &str) -> Result<(&str, &str), WsError> {
    let malformed = || WsError::MalformedHandshake(format!("malformed header line {line:?}"));
    let (name, value) = line.split_once(':').ok_or_else(malformed)?;
    if !is_header_name(name) {
        return Err(malformed());
    }
    Ok((name, value.trim_matches([' ', '\t'])))
}

/// The lines of a header block, split on CRLF — a bare LF is taken too —
/// without their line endings; the empty last line included.
struct Lines<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Lines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let end = self.rest.find('\n')?;
        let line = self.rest[..end]
            .strip_suffix('\r')
            .unwrap_or(&self.rest[..end]);
        self.rest = &self.rest[end + 1..];
        Some(line)
    }
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: text }
    }
}

/// A client's frame for a whole message: FIN set, no reserved bits, and
/// masked with `mask_key`, as every client frame must be (section 5.3). A
/// payload of 126 bytes and up takes the 2-byte length, 65536 and up the
/// 8-byte one.
///
/// `mask_key` should be random and different for each frame: a key the peer
/// could predict would let a proxy be poisoned through it.
///
/// # Panics
///
/// For [`Opcode::Continuation`] — a fragment is never sent on its own — and
/// for a control opcode with more than 125 payload bytes, which no control
/// frame may be. The payload of a text or close frame is not checked;
/// [`encode_close`] builds close payloads that are valid.
pub fn encode_frame(opcode: Opcode, payload: &[u8], mask_key: [u8; 4]) -> Vec<u8> {
    assert!(
        opcode != Opcode::Continuation,
        "a Continuation frame is never sent on its own"
    );
    assert!(
        !opcode.is_control() || payload.len() <= MAX_CONTROL_PAYLOAD,
        "a {opcode:?} frame carries at most {MAX_CONTROL_PAYLOAD} bytes, not {}",
        payload.len()
    );
    let mut frame = vec![0x80 | opcode.code()];
    let length = payload.len();
    if length < 126 {
        frame.push(0x80 | length as u8);
    } else if let Ok(short) = u16::try_from(length) {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&short.to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask_key);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask_key[i % 4]),
    );
    frame
}

/// A masked close frame with `code` and `reason`, for `code` to be one a
/// close frame may carry (1000 to 4999, and not 1004, 1005, 1006 or 1015).
/// A reason too long for a control frame is cut at a character boundary.
pub fn encode_close(code: u16, reason: &str, mask_key: [u8; 4]) -> Vec<u8> {
    let mut end = reason.len().min(MAX_CONTROL_PAYLOAD - 2);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let mut payload = Vec::with_capacity(MAX_CONTROL_PAYLOAD);
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(&reason.as_bytes()[..end]);
    encode_frame(Opcode::Close, &payload, mask_key)
}

/// Parses what the server sends: whole messages and control frames, as they
/// arrive, however the bytes are cut up by the stream.
///
/// Fragmented data messages are joined — a `Frame` with a data opcode is
/// always a complete message — while control frames come through at once,
/// in between the fragments. Everything RFC 6455 says fails the connection
/// is an error: a masked frame, a reserved bit or opcode, a control frame
/// that is fragmented or too long, a continuation out of turn, text that is
/// not UTF-8, a close payload that is not a valid code and reason, and a
/// message over [`MAX_MESSAGE_BYTES`].
///
/// After an error the connection is finished as far as the protocol is
/// concerned: the decoder drops what it holds and returns that same error
/// for every later push, so nothing after it is taken for a frame.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    /// bytes received and not yet part of a complete frame
    pending: Vec<u8>,
    /// the message being assembled from fragments: its opcode and its bytes so far
    fragments: Option<(Opcode, Vec<u8>)>,
    /// the error that failed the connection
    failure: Option<WsError>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes as they arrived off the stream. The frames completed by
    /// them come back in the order they were sent; a frame split over
    /// several calls arrives with its last byte.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, WsError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        self.pending.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut offset = 0;
        loop {
            match next_frame(&self.pending, offset) {
                Ok(None) => break,
                Ok(Some((size, frame))) => {
                    offset += size;
                    if let Err(error) = self.accept(frame, &mut frames) {
                        return Err(self.fail(error));
                    }
                }
                Err(error) => return Err(self.fail(error)),
            }
        }
        self.pending.drain(..offset);
        Ok(frames)
    }

    /// Record the error that fails the connection, and drop what is held.
    fn fail(&mut self, error: WsError) -> WsError {
        self.pending.clear();
        self.fragments = None;
        self.failure = Some(error.clone());
        error
    }

    /// Place a parsed frame: control frames go out at once, a data frame
    /// waits until its message is complete.
    fn accept(&mut self, frame: WireFrame, frames: &mut Vec<Frame>) -> Result<(), WsError> {
        if frame.opcode.is_control() {
            if frame.opcode == Opcode::Close {
                check_close(&frame.payload)?;
            }
            frames.push(Frame {
                opcode: frame.opcode,
                payload: frame.payload,
            });
            return Ok(());
        }
        match (frame.opcode, self.fragments.take()) {
            (Opcode::Continuation, None) => Err(WsError::InvalidFrame(
                "a continuation frame outside a fragmented message".to_string(),
            )),
            // the first fragment of a message
            (opcode, None) if !frame.fin => {
                self.fragments = Some((opcode, frame.payload));
                Ok(())
            }
            // a message in one frame
            (opcode, None) => message(opcode, frame.payload, frames),
            (Opcode::Continuation, Some((first, mut payload))) => {
                if payload.len() + frame.payload.len() > MAX_MESSAGE_BYTES {
                    return Err(WsError::InvalidFrame(format!(
                        "a fragmented {first:?} message over {MAX_MESSAGE_BYTES} bytes"
                    )));
                }
                payload.extend_from_slice(&frame.payload);
                if frame.fin {
                    message(first, payload, frames)
                } else {
                    self.fragments = Some((first, payload));
                    Ok(())
                }
            }
            // a data frame while a message is still being assembled
            (opcode, Some((first, payload))) => {
                self.fragments = Some((first, payload));
                Err(WsError::InvalidFrame(format!(
                    "a {opcode:?} frame interrupts a fragmented {first:?} message"
                )))
            }
        }
    }
}

/// A data message is complete. Text must be UTF-8 (section 8.1); this is
/// checked here, once, so that a code point may be split between fragments.
fn message(opcode: Opcode, payload: Vec<u8>, frames: &mut Vec<Frame>) -> Result<(), WsError> {
    if opcode == Opcode::Text && std::str::from_utf8(&payload).is_err() {
        return Err(WsError::InvalidUtf8);
    }
    frames.push(Frame { opcode, payload });
    Ok(())
}

/// Section 5.5.1 and section 7.4: a close payload is empty, or a status code
/// followed by a UTF-8 reason. Codes below 1000 or above 4999 are not for
/// the wire, and neither are the four that only describe how a connection
/// ended on this side.
fn check_close(payload: &[u8]) -> Result<(), WsError> {
    if payload.is_empty() {
        return Ok(());
    }
    let Some((code, reason)) = payload.split_first_chunk() else {
        return Err(WsError::InvalidFrame(
            "a close frame with a one-byte payload".to_string(),
        ));
    };
    let code = u16::from_be_bytes(*code);
    if !(1000..=4999).contains(&code) || matches!(code, 1004 | 1005 | 1006 | 1015) {
        return Err(WsError::InvalidFrame(format!(
            "close status code {code} may not be sent"
        )));
    }
    if std::str::from_utf8(reason).is_err() {
        return Err(WsError::InvalidUtf8);
    }
    Ok(())
}

/// One frame as read off the stream, before it is placed in a message.
struct WireFrame {
    fin: bool,
    opcode: Opcode,
    payload: Vec<u8>,
}

/// The next whole frame in `pending[offset..]`: its length and its content,
/// `None` while it is incomplete. Whatever is wrong with a frame is reported
/// as soon as the bytes that show it are in, without waiting for its payload.
fn next_frame(pending: &[u8], offset: usize) -> Result<Option<(usize, WireFrame)>, WsError> {
    let bytes = &pending[offset..];
    let Some(first) = bytes.first().copied() else {
        return Ok(None);
    };
    let fin = first & 0x80 != 0;
    let Some(opcode) = Opcode::from_code(first & 0x0F) else {
        return Err(WsError::InvalidFrame(format!(
            "reserved opcode 0x{:02x}",
            first & 0x0F
        )));
    };
    // the reserved bits belong to extensions, and this client negotiates none
    if first & 0x70 != 0 {
        return Err(WsError::InvalidFrame(
            "a reserved bit is set, but no extension was negotiated".to_string(),
        ));
    }
    let Some(second) = bytes.get(1).copied() else {
        return Ok(None);
    };
    // server to client frames are never masked; only a client masks
    if second & 0x80 != 0 {
        return Err(WsError::MaskedFrame);
    }
    // The shortest length form is what a sender must use; a receiver is not
    // made to insist, and this one reads all three of them.
    let (header, length) = match second & 0x7F {
        126 => {
            let Some(extended) = bytes.get(2..4).and_then(|b| <[u8; 2]>::try_from(b).ok()) else {
                return Ok(None);
            };
            (4, usize::from(u16::from_be_bytes(extended)))
        }
        127 => {
            let Some(extended) = bytes.get(2..10).and_then(|b| <[u8; 8]>::try_from(b).ok()) else {
                return Ok(None);
            };
            let length = u64::from_be_bytes(extended);
            if length >> 63 != 0 {
                return Err(WsError::InvalidFrame(
                    "a 64-bit payload length with its first bit set".to_string(),
                ));
            }
            // a length is only ever compared with what arrived, never reserved
            let length = usize::try_from(length).map_err(|_| {
                WsError::InvalidFrame(format!("a payload length of {length} bytes"))
            })?;
            (10, length)
        }
        short => (2, usize::from(short)),
    };
    if opcode.is_control() {
        if !fin {
            return Err(WsError::InvalidFrame(format!(
                "a fragmented {opcode:?} frame; a control frame is never fragmented"
            )));
        }
        if length > MAX_CONTROL_PAYLOAD {
            return Err(WsError::InvalidFrame(format!(
                "a {opcode:?} frame with {length} payload bytes; a control frame carries at most {MAX_CONTROL_PAYLOAD}"
            )));
        }
    } else if length > MAX_MESSAGE_BYTES {
        // known from the header alone: a peer cannot make this side wait on,
        // or hold, more than a message may be
        return Err(WsError::InvalidFrame(format!(
            "a {opcode:?} frame announcing {length} payload bytes; a message carries at most {MAX_MESSAGE_BYTES}"
        )));
    }
    if length > bytes.len() - header {
        return Ok(None);
    }
    let payload = bytes[header..header + length].to_vec();
    Ok(Some((
        header + length,
        WireFrame {
            fin,
            opcode,
            payload,
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::XorShift;

    /// The key of the handshake example (section 1.3, 4.1), and the accept
    /// header derived from it (section 4.2.2).
    const KEY: [u8; 16] = *b"the sample nonce";
    const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
    const SWITCHING_PROTOCOLS: &str = "HTTP/1.1 101 Switching Protocols\r\n\
        Upgrade: websocket\r\n\
        Connection: Upgrade\r\n\
        Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
        \r\n";

    /// Bytes from a hex string; spaces and `|` are for the eye only.
    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u32> = text.chars().filter_map(|c| c.to_digit(16)).collect();
        assert_eq!(digits.len() % 2, 0, "{text}");
        digits
            .chunks(2)
            .map(|pair| ((pair[0] << 4) | pair[1]) as u8)
            .collect()
    }

    fn decode(bytes: &[u8]) -> Result<Vec<Frame>, WsError> {
        FrameDecoder::new().push(bytes)
    }

    fn frame(opcode: Opcode, payload: &str) -> Frame {
        Frame {
            opcode,
            payload: payload.as_bytes().to_vec(),
        }
    }

    fn binary(payload: &[u8]) -> Frame {
        Frame {
            opcode: Opcode::Binary,
            payload: payload.to_vec(),
        }
    }

    /// A control frame with bytes for a payload, read from hex.
    fn raw(opcode: Opcode, bytes: &str) -> Frame {
        Frame {
            opcode,
            payload: hex(bytes),
        }
    }

    /// A server's frame, never masked, with the shortest length form.
    fn server_frame(fin: bool, opcode: Opcode, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![if fin { 0x80 } else { 0 } | opcode.code()];
        match payload.len() {
            length if length < 126 => bytes.push(length as u8),
            length if length <= u16::MAX as usize => {
                bytes.push(126);
                bytes.extend_from_slice(&(length as u16).to_be_bytes());
            }
            length => {
                bytes.push(127);
                bytes.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    /// Undo the mask of a client frame the slow way.
    fn unmask(masked: &[u8], mask: [u8; 4]) -> Vec<u8> {
        masked
            .iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask[i % 4])
            .collect()
    }

    /// The payload of a client frame: the masked bytes, unmasked.
    fn client_payload(frame: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let header = match frame[1] & 0x7F {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        unmask(&frame[header + 4..], mask)
    }

    #[test]
    fn rfc_6455_unmasked_text_hello() {
        // section 5.7: a single-frame unmasked text message
        assert_eq!(
            decode(&hex("81 05 48 65 6c 6c 6f")).unwrap(),
            [frame(Opcode::Text, "Hello")]
        );
    }

    #[test]
    fn rfc_6455_masked_text_hello() {
        // section 5.7: a single-frame masked text message, a client's
        let encoded = encode_frame(Opcode::Text, b"Hello", [0x37, 0xfa, 0x21, 0x3d]);
        assert_eq!(encoded, hex("81 85 37 fa 21 3d 7f 9f 4d 51 58"));
        // the same bytes from a server are a protocol error: servers do not mask
        assert_eq!(decode(&encoded), Err(WsError::MaskedFrame));
    }

    #[test]
    fn c1_85_is_the_masked_hello_with_a_reserved_bit() {
        // `c1 85` is that masked "Hello" frame with RSV1 set. The bit belongs
        // to a negotiated extension and none is, so from a server the frame is
        // refused; the reserved bit is reported first, ahead of the mask.
        let reserved = |bytes: &str| {
            matches!(
                decode(&hex(bytes)),
                Err(WsError::InvalidFrame(ref detail)) if detail.contains("reserved bit")
            )
        };
        assert!(reserved("c1 85 37 fa 21 3d 7f 9f 4d 51 58"));
        assert!(reserved("c1 05 48 65 6c 6c 6f"));
    }

    #[test]
    fn rfc_6455_binary_256_bytes() {
        // section 5.7: a 256-byte binary message, 0x00 through 0xFF
        let all: Vec<u8> = (0..=255).collect();
        let mut bytes = hex("82 7e 01 00");
        bytes.extend_from_slice(&all);
        assert_eq!(decode(&bytes).unwrap(), [binary(&all)]);
    }

    #[test]
    fn rfc_6455_fragmented_text() {
        // section 5.7: "Hello!" as the fragments "Hel", "lo", "!"
        assert_eq!(
            decode(&hex("01 03 48 65 6c | 00 02 6c 6f | 80 01 21")).unwrap(),
            [frame(Opcode::Text, "Hello!")]
        );
    }

    #[test]
    fn rfc_6455_ping_and_pong() {
        // section 5.7: an unmasked ping, and the masked pong sent back
        assert_eq!(
            decode(&hex("89 05 48 65 6c 6c 6f")).unwrap(),
            [frame(Opcode::Ping, "Hello")]
        );
        assert_eq!(
            decode(&hex("8a 05 48 65 6c 6c 6f")).unwrap(),
            [frame(Opcode::Pong, "Hello")]
        );
        assert_eq!(
            encode_frame(Opcode::Pong, b"Hello", [0x37, 0xfa, 0x21, 0x3d]),
            hex("8a 85 37 fa 21 3d 7f 9f 4d 51 58")
        );
        // "Hello there!" is another common one; it fits a control frame
        assert_eq!(
            decode(&hex("89 0c 48 65 6c 6c 6f 20 74 68 65 72 65 21")).unwrap(),
            [frame(Opcode::Ping, "Hello there!")]
        );
        let pong = encode_frame(Opcode::Pong, b"Hello there!", [0x01, 0x02, 0x03, 0x04]);
        assert_eq!(
            client_payload(&pong, [0x01, 0x02, 0x03, 0x04]),
            b"Hello there!"
        );
        assert_eq!(pong.len(), 6 + 12);
    }

    #[test]
    fn close_frames() {
        // no payload; the code 1000; the code 1008 with the reason "ção"
        assert_eq!(decode(&hex("88 00")).unwrap(), [frame(Opcode::Close, "")]);
        assert_eq!(
            decode(&hex("88 02 03 e8")).unwrap(),
            [raw(Opcode::Close, "03 e8")]
        );
        assert_eq!(
            decode(&hex("88 06 03 f0 c3 a7 61 6f")).unwrap(),
            [raw(Opcode::Close, "03 f0 c3 a7 61 6f")]
        );
        // a client's: a zero mask keeps the payload readable in the bytes
        assert_eq!(
            encode_close(1000, "", [0; 4]),
            hex("88 82 00 00 00 00 03 e8")
        );
        // the code 1001 and the 10-byte reason make a 12-byte payload
        assert_eq!(
            encode_close(1001, "going away", [0; 4]),
            hex("88 8c 00 00 00 00 03 e9 67 6f 69 6e 67 20 61 77 61 79")
        );
        let gone = encode_close(1000, "gone fishing", [0x37, 0xfa, 0x21, 0x3d]);
        assert_eq!(&gone[..2], &[0x88, 0x80 | 14][..]);
        assert_eq!(
            client_payload(&gone, [0x37, 0xfa, 0x21, 0x3d]),
            b"\x03\xe8gone fishing"
        );
    }

    #[test]
    fn the_close_bytes_88_03_ea_30_e7_b9_are_refused() {
        // 88 03 says three payload bytes: a status code of 0xea30 (59952),
        // far outside 1000-4999. Read as four bytes (88 04) the reason
        // "e7 b9" would be a UTF-8 sequence that never completes.
        for bytes in ["88 03 ea 30 e7 b9", "88 04 ea 30 e7 b9"] {
            let error = decode(&hex(bytes)).unwrap_err();
            assert!(
                matches!(&error, WsError::InvalidFrame(detail) if detail.contains("59952")),
                "{bytes}: {error}"
            );
        }
    }

    #[test]
    fn length_forms() {
        // the encoder takes the shortest form...
        let header = |payload: &[u8]| encode_frame(Opcode::Binary, payload, [0; 4]);
        assert_eq!(header(&[])[..2], [0x82, 0x80]);
        assert_eq!(header(&[0; 125])[..2], [0x82, 0x80 | 125]);
        assert_eq!(header(&[0; 126])[..4], [0x82, 0x80 | 126, 0x00, 0x7e]);
        assert_eq!(header(&[0; 65535])[..4], [0x82, 0x80 | 126, 0xff, 0xff]);
        assert_eq!(
            header(&[0; 65536])[..10],
            [0x82, 0x80 | 127, 0, 0, 0, 0, 0, 1, 0, 0]
        );
        // ...and the decoder reads all three, at their boundaries
        for size in [0, 1, 125, 126, 127, 65535, 65536] {
            let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut decoder = FrameDecoder::new();
            let wire = server_frame(true, Opcode::Binary, &payload);
            let half = wire.len() / 2;
            assert!(decoder.push(&wire[..half]).unwrap().is_empty());
            let got = decoder.push(&wire[half..]).unwrap();
            assert_eq!(got, [binary(&payload)], "{size} bytes");
            assert!(decoder.pending.is_empty());
        }
        // a form longer than the shortest is still read
        assert_eq!(
            decode(&hex("81 7e 00 05 48 65 6c 6c 6f")).unwrap(),
            [frame(Opcode::Text, "Hello")]
        );
        assert_eq!(
            decode(&hex("82 7f 00 00 00 00 00 00 00 05 48 65 6c 6c 6f")).unwrap(),
            [binary(b"Hello")]
        );
    }

    #[test]
    fn a_huge_declared_length_is_refused_from_its_header() {
        // what a message may hold at most is waited for, and not allocated for
        let mut decoder = FrameDecoder::new();
        let declared = hex("82 7f 00 00 00 00 04 00 00 00");
        assert_eq!(declared.len(), 10);
        assert!(decoder.push(&declared).unwrap().is_empty());
        assert!(decoder.push(b"12345678").unwrap().is_empty());
        assert_eq!(decoder.pending.len(), declared.len() + 8);
        assert!(decoder.pending.capacity() < 4096);
        // one byte more is known to be too much before any of it arrives
        assert_eq!(
            decode(&hex("82 7f 00 00 00 00 04 00 00 01")),
            Err(WsError::InvalidFrame(
                "a Binary frame announcing 67108865 payload bytes; a message carries at most 67108864".to_string()
            ))
        );
        assert_eq!(
            decode(&hex("82 7f 7f ff ff ff ff ff ff ff")),
            Err(WsError::InvalidFrame(
                "a Binary frame announcing 9223372036854775807 payload bytes; a message carries at most 67108864".to_string()
            ))
        );
        // the first bit of the 64-bit length makes it no length at all
        assert_eq!(
            decode(&hex("82 7f 80 00 00 00 00 00 00 00")),
            Err(WsError::InvalidFrame(
                "a 64-bit payload length with its first bit set".to_string()
            ))
        );
    }

    #[test]
    fn protocol_errors() {
        let invalid = |detail: &str, bytes: &[u8]| {
            let error = FrameDecoder::new().push(bytes);
            assert!(
                matches!(&error, Err(WsError::InvalidFrame(found)) if found.contains(detail)),
                "{bytes:02x?}: {error:?}"
            )
        };
        // opcodes 3-7 and 11-15 are reserved
        for code in ["03", "07", "83", "87", "8b", "8f", "0b", "0f"] {
            invalid("reserved opcode", &hex(&format!("{code} 00")));
        }
        invalid("reserved bit", &hex("a1 00"));
        invalid("reserved bit", &hex("91 00"));
        invalid("reserved bit", &hex("f1 00"));
        // control frames: at most 125 bytes, and never fragmented. Both are
        // plain from the first bytes, and reported before any payload comes.
        invalid("at most 125", &hex("89 7e 00 7e"));
        invalid("at most 125", &hex("8a 7f 00 00 00 00 00 00 00 80"));
        invalid("never fragmented", &hex("09 00"));
        invalid("never fragmented", &hex("08 00"));
        invalid("never fragmented", &hex("0a 7d"));
        // the whole payload arriving does not make them right
        let mut long_ping = hex("89 7e 00 7e");
        long_ping.extend([0; 126]);
        invalid("at most 125", &long_ping);
    }

    #[test]
    fn bad_utf8_fails_the_connection() {
        // 0xc3 before a non-continuation byte, a stray byte, a UTF-8-encoded
        // surrogate, an overlong form
        for bytes in [
            "81 02 c3 28",
            "81 01 ff",
            "81 03 ed a0 80",
            "81 02 c0 af",
            "81 05 68 69 20 f0 9f",
        ] {
            assert_eq!(decode(&hex(bytes)), Err(WsError::InvalidUtf8), "{bytes}");
        }
        // binary is never text
        assert_eq!(
            decode(&hex("82 02 c3 28")).unwrap(),
            [binary(&hex("c3 28"))]
        );
        // a fragmented message is checked once it is whole...
        assert_eq!(
            decode(&hex("01 01 ce | 80 01 28")),
            Err(WsError::InvalidUtf8)
        );
        // ...so a code point may be split between fragments: F0 | 9F | 98 80
        assert_eq!(
            decode(&hex("01 01 f0 | 00 01 9f | 80 02 98 80")).unwrap(),
            [frame(Opcode::Text, "😀")]
        );
        // the same message, cut after the first fragment: still waiting
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(&hex("01 01 f0")).unwrap().is_empty());
        // and the empty text is fine, too
        assert_eq!(decode(&hex("81 00")).unwrap(), [frame(Opcode::Text, "")]);
    }

    #[test]
    fn close_payload_rules() {
        let invalid = |detail: &str, bytes: &str| {
            let error = decode(&hex(bytes));
            assert!(
                matches!(&error, Err(WsError::InvalidFrame(found)) if found.contains(detail)),
                "{bytes}: {error:?}"
            )
        };
        invalid("one-byte payload", "88 01 03");
        // 0, 999, 1004, 1005, 1006, 1015 and 5000 may not be sent
        for code in [
            "00 00", "03 e7", "03 ec", "03 ed", "03 ee", "03 f7", "13 88",
        ] {
            invalid("may not be sent", &format!("88 02 {code}"));
        }
        // a reason that is not UTF-8
        assert_eq!(decode(&hex("88 04 03 e8 61 ff")), Err(WsError::InvalidUtf8));
        // and the codes around them are fine
        assert_eq!(decode(&hex("88 02 03 e8")).unwrap().len(), 1);
        assert_eq!(decode(&hex("88 02 13 87")).unwrap().len(), 1);
    }

    #[test]
    fn fragmented_messages_follow_the_rules() {
        // a ping and a close in the middle of a fragmented message
        assert_eq!(
            decode(&hex(
                "01 03 48 65 6c | 89 03 70 69 6e | 00 02 6c 6f | 88 02 03 e8 | 80 01 21"
            ))
            .unwrap(),
            [
                frame(Opcode::Ping, "pin"),
                raw(Opcode::Close, "03 e8"),
                frame(Opcode::Text, "Hello!"),
            ]
        );
        // a binary message keeps its opcode through its fragments
        assert_eq!(
            decode(&hex("02 01 61 | 00 01 62 | 80 01 63")).unwrap(),
            [binary(b"abc")]
        );
        // fragments that are nothing on their own
        assert_eq!(
            decode(&hex("01 02 6f 6b | 00 00 | 80 00")).unwrap(),
            [frame(Opcode::Text, "ok")]
        );

        let invalid = |detail: &str, bytes: &str| {
            let error = decode(&hex(bytes));
            assert!(
                matches!(&error, Err(WsError::InvalidFrame(found)) if found.contains(detail)),
                "{bytes}: {error:?}"
            )
        };
        invalid("continuation frame outside", "80 01 21");
        invalid("continuation frame outside", "00 01 21 | 80 01 21");
        invalid("interrupts", "01 01 61 | 81 01 62");
        invalid("interrupts", "01 01 61 | 82 01 62");
        invalid("interrupts", "02 01 61 | 01 01 62");
    }

    #[test]
    fn one_byte_at_a_time() {
        // "Hel" | ping "pin" | "lo" | "!" | 300 x's: 5 + 5 + 4 + 3 + 304 bytes
        let mut stream = hex("01 03 48 65 6c | 89 03 70 69 6e | 00 02 6c 6f | 80 01 21");
        stream.extend(server_frame(true, Opcode::Text, &vec![b'x'; 300]));
        assert_eq!(stream.len(), 321);
        let mut decoder = FrameDecoder::new();
        let mut frames = Vec::new();
        // (index of the byte that completed a frame, how many frames then)
        let mut arrivals = Vec::new();
        for (i, byte) in stream.iter().enumerate() {
            let got = decoder.push(&[*byte]).unwrap();
            if !got.is_empty() {
                arrivals.push((i, got.len()));
            }
            frames.extend(got);
        }
        // the ping ends at byte 9, the message at byte 16, the long frame at 320
        assert_eq!(arrivals, [(9, 1), (16, 1), (320, 1)]);
        assert_eq!(
            frames,
            [
                frame(Opcode::Ping, "pin"),
                frame(Opcode::Text, "Hello!"),
                frame(Opcode::Text, &"x".repeat(300)),
            ]
        );
        assert!(decoder.pending.is_empty());
    }

    #[test]
    fn several_frames_in_one_push_and_split_across_pushes() {
        let stream = hex("81 01 61 | 82 02 62 63 | 89 00 | 81 03 64 65 66");
        assert_eq!(stream.len(), 14);
        assert_eq!(
            decode(&stream).unwrap(),
            [
                frame(Opcode::Text, "a"),
                binary(b"bc"),
                frame(Opcode::Ping, ""),
                frame(Opcode::Text, "def"),
            ]
        );
        let mut decoder = FrameDecoder::new();
        // inside the first frame
        assert!(decoder.push(&stream[..2]).unwrap().is_empty());
        assert!(decoder.push(b"").unwrap().is_empty());
        assert_eq!(
            decoder.push(&stream[2..6]).unwrap(),
            [frame(Opcode::Text, "a")]
        );
        // the rest of the binary frame and the ping together
        assert_eq!(
            decoder.push(&stream[6..9]).unwrap(),
            [binary(b"bc"), frame(Opcode::Ping, "")]
        );
        assert_eq!(
            decoder.push(&stream[9..]).unwrap(),
            [frame(Opcode::Text, "def")]
        );
        assert!(decoder.pending.is_empty());
    }

    #[test]
    fn an_error_ends_the_decoding() {
        let mut decoder = FrameDecoder::new();
        // the good frame before the bad one is not delivered either
        let error = decoder.push(&hex("81 01 61 | 81 02 c3 28")).unwrap_err();
        assert_eq!(error, WsError::InvalidUtf8);
        assert_eq!(decoder.push(&hex("81 01 62")).unwrap_err(), error);
        assert!(decoder.push(b"").is_err());
        assert!(decoder.pending.is_empty());
        assert!(decoder.fragments.is_none());
    }

    #[test]
    #[should_panic(expected = "a Ping frame carries at most 125 bytes, not 126")]
    fn an_oversized_control_frame_is_not_encoded() {
        encode_frame(Opcode::Ping, &[0; 126], [0; 4]);
    }

    #[test]
    #[should_panic(expected = "a Continuation frame is never sent on its own")]
    fn a_continuation_frame_is_never_sent_alone() {
        encode_frame(Opcode::Continuation, b"", [0; 4]);
    }

    #[test]
    fn a_long_close_reason_is_cut_to_fit() {
        // 123 bytes are left for the reason: 61 two-byte characters
        let reason = "é".repeat(200);
        let encoded = encode_close(1000, &reason, [0; 4]);
        assert_eq!(&encoded[..2], &[0x88, 0x80 | 124][..]);
        assert_eq!(encoded.len(), 6 + 124);
        assert_eq!(&encoded[6..8], &[0x03, 0xe8][..]);
        assert_eq!(&encoded[8..], &reason.as_bytes()[..122]);
        // a cut never splits a character: 30 four-byte characters, not 31
        let encoded = encode_close(4400, &"😀".repeat(100), [0; 4]);
        assert_eq!(encoded.len(), 6 + 2 + 120);
        // short reasons are left alone
        assert_eq!(encode_close(1000, "bye", [0; 4]).len(), 6 + 2 + 3);
        assert_eq!(encode_close(1000, "", [0; 4]).len(), 6 + 2);
    }

    #[test]
    fn handshake_request_is_the_rfc_example() {
        assert_eq!(
            handshake_request(
                "ws://server.example.com/chat",
                &KEY,
                &[("Origin", "http://example.com")]
            ),
            "GET /chat HTTP/1.1\r\n\
             Host: server.example.com\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Origin: http://example.com\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n"
        );
        // every line ends in CRLF — there is no bare LF — and the request
        // with an empty line
        let request = handshake_request(
            "wss://example.com:8443",
            &KEY,
            &[("X-A", "1"), ("X-B", "2")],
        );
        assert!(request.ends_with("\r\n\r\n"));
        assert_eq!(
            request.matches('\n').count(),
            request.matches("\r\n").count()
        );
        assert_eq!(
            request
                .trim_end_matches("\r\n")
                .split("\r\n")
                .collect::<Vec<_>>(),
            [
                "GET / HTTP/1.1",
                "Host: example.com:8443",
                "Upgrade: websocket",
                "Connection: Upgrade",
                "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
                "X-A: 1",
                "X-B: 2",
                "Sec-WebSocket-Version: 13",
            ]
        );
    }

    #[test]
    fn handshake_host_path_and_port() {
        let first_lines = |url: &str| -> Vec<String> {
            handshake_request(url, &KEY, &[])
                .split("\r\n")
                .take(2)
                .map(str::to_string)
                .collect()
        };
        // an empty path is "/", a default port is left out
        assert_eq!(
            first_lines("wss://example.com"),
            ["GET / HTTP/1.1", "Host: example.com"]
        );
        assert_eq!(
            first_lines("ws://example.com:80"),
            ["GET / HTTP/1.1", "Host: example.com"]
        );
        assert_eq!(
            first_lines("wss://example.com:443"),
            ["GET / HTTP/1.1", "Host: example.com"]
        );
        // any other port is written out, in an IPv6 host too
        assert_eq!(
            first_lines("wss://example.com:8443/socket?room=7#frag"),
            ["GET /socket?room=7 HTTP/1.1", "Host: example.com:8443"]
        );
        assert_eq!(
            first_lines("ws://[::1]:9000/x"),
            ["GET /x HTTP/1.1", "Host: [::1]:9000"]
        );
        assert_eq!(
            first_lines("ws://[2001:db8::1]/x")[1],
            "Host: [2001:db8::1]"
        );
        // the target is the URL's own (percent-encoded) spelling; the host is lowercased
        assert_eq!(
            first_lines("ws://EXAMPLE.com/a b/ü?q=ä")[0],
            "GET /a%20b/%C3%BC?q=%C3%A4 HTTP/1.1"
        );
        assert_eq!(first_lines("ws://EXAMPLE.com/Chat")[1], "Host: example.com");
        assert_eq!(
            first_lines("ws://EXAMPLE.com/Chat")[0],
            "GET /Chat HTTP/1.1"
        );
        // a longer path is left as it is
        assert_eq!(
            first_lines("wss://example.com/dir/page.html")[0],
            "GET /dir/page.html HTTP/1.1"
        );
    }

    #[test]
    fn handshake_extra_headers() {
        let request = handshake_request(
            "wss://example.com",
            &KEY,
            &[
                ("Origin", "https://example.org"),
                ("Sec-WebSocket-Protocol", "chat, superchat"),
                ("Cookie", "sid=abc"),
                ("X-Empty", ""),
                // the mandatory headers cannot be replaced...
                ("Host", "evil.example"),
                ("upgrade", "h2c"),
                ("connection", "close"),
                ("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
                ("Sec-WebSocket-Version", "8"),
                // ...and what is not header syntax is left out
                ("X-Inj", "a\r\nHost: evil"),
                ("Bad Name", "x"),
                ("X-Nul", "a\0"),
            ],
        );
        assert_eq!(
            request,
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Origin: https://example.org\r\n\
             Sec-WebSocket-Protocol: chat, superchat\r\n\
             Cookie: sid=abc\r\n\
             X-Empty: \r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n"
        );
    }

    #[test]
    fn handshake_needs_a_websocket_url() {
        // an empty string means there is no request to send. (A ws: URL that
        // leaves out the slashes, `wss:socket`, is one with the host
        // "socket", the way browsers read it.)
        for url in [
            "",
            "not a url",
            "/relative",
            "http://example.com",
            "https://example.com/socket",
            "ftp://example.com",
            "ws://",
        ] {
            assert_eq!(
                handshake_request(url, &KEY, &[("Origin", "https://x")]),
                "",
                "{url:?}"
            );
        }
    }

    #[test]
    fn the_rfc_handshake_response_is_accepted() {
        assert_eq!(
            validate_handshake_response(SWITCHING_PROTOCOLS, &KEY),
            Ok(())
        );
        // the accept header is bound to the key
        let other = validate_handshake_response(SWITCHING_PROTOCOLS, b"other sample key");
        assert!(
            matches!(other, Err(WsError::BadHandshake(ref detail)) if detail.contains("Accept")),
            "{other:?}"
        );
    }

    #[test]
    fn handshake_response_reading_takes_what_servers_write() {
        // header names and tokens in any case, a Connection list, whitespace
        // around values, other headers, a value with colons, a body after
        // the empty line
        let response = format!(
            "\nHTTP/1.1 101\r\nServer: x\r\nupgrade: WebSocket\r\nCONNECTION: keep-alive, upgrade\r\n\
             X-Split: a:b:c\r\nSec-WebSocket-Accept:\t{ACCEPT} \r\nSec-WebSocket-Protocol: chat\r\n\r\n\
             whatever follows is not headers"
        );
        assert_eq!(validate_handshake_response(&response, &KEY), Ok(()));
        // bare LF line endings
        let response = SWITCHING_PROTOCOLS.replace("\r\n", "\n");
        assert_eq!(validate_handshake_response(&response, &KEY), Ok(()));
        // HTTP/1.1 or later
        for version in ["HTTP/1.1", "HTTP/1.2", "HTTP/2", "HTTP/9.9"] {
            let response = SWITCHING_PROTOCOLS.replacen("HTTP/1.1", version, 1);
            assert_eq!(
                validate_handshake_response(&response, &KEY),
                Ok(()),
                "{version}"
            );
        }
    }

    #[test]
    fn handshake_responses_that_do_not_switch_report_their_status() {
        for (response, status) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", 200),
            (
                "HTTP/1.1 301 Moved Permanently\r\nLocation: /elsewhere\r\n\r\n",
                301,
            ),
            (
                "HTTP/1.1 400 Bad Request\r\nSec-WebSocket-Version: 8, 13\r\n\r\n",
                400,
            ),
            ("HTTP/1.1 403 Forbidden\r\n\r\n<html>", 403),
            ("HTTP/1.1 404 Not Found\r\n\r\n", 404),
            ("HTTP/1.1 426 Upgrade Required\r\n\r\n", 426),
            ("HTTP/1.1 503 \r\n\r\n", 503),
        ] {
            assert_eq!(
                validate_handshake_response(response, &KEY),
                Err(WsError::UnexpectedStatus(status)),
                "{response}"
            );
        }
        assert_eq!(
            WsError::UnexpectedStatus(404).to_string(),
            "the server answered 404, not 101 Switching Protocols"
        );
    }

    /// `HTTP/1.1 101 Switching Protocols`, `headers`, and the empty line.
    fn handshake_response(headers: &str) -> String {
        format!("HTTP/1.1 101 Switching Protocols\r\n{headers}\r\n")
    }

    #[test]
    fn handshake_headers_that_are_missing_or_wrong() {
        let bad = |detail: &str, response: &str| {
            let result = validate_handshake_response(response, &KEY);
            assert!(
                matches!(&result, Err(WsError::BadHandshake(found)) if found.contains(detail)),
                "{response:?}: {result:?}"
            );
        };
        let accept = format!("Sec-WebSocket-Accept: {ACCEPT}\r\n");
        let upgrade = "Upgrade: websocket\r\n";
        let connection = "Connection: Upgrade\r\n";
        const NO_UPGRADE: &str = "no Upgrade header";
        const NO_CONNECTION: &str = "no Connection header";
        const NO_ACCEPT: &str = "Sec-WebSocket-Accept";
        bad(
            NO_UPGRADE,
            &handshake_response(&format!("{connection}{accept}")),
        );
        bad(
            NO_UPGRADE,
            &handshake_response(&format!("Upgrade: h2c\r\n{connection}{accept}")),
        );
        bad(
            NO_UPGRADE,
            &handshake_response(&format!("Upgrade:\r\n{connection}{accept}")),
        );
        // two Upgrade values is not the single value "websocket"
        bad(
            NO_UPGRADE,
            &handshake_response(&format!("Upgrade: websocket, h2c\r\n{connection}{accept}")),
        );
        bad(
            NO_UPGRADE,
            &handshake_response(&format!(
                "Upgrade: websocket\r\nUpgrade: websocket\r\n{connection}{accept}"
            )),
        );
        bad(
            NO_CONNECTION,
            &handshake_response(&format!("{upgrade}{accept}")),
        );
        bad(
            NO_CONNECTION,
            &handshake_response(&format!("{upgrade}Connection: keep-alive\r\n{accept}")),
        );
        bad(
            NO_CONNECTION,
            &handshake_response(&format!("{upgrade}Connection: Upgraded\r\n{accept}")),
        );
        bad(
            NO_ACCEPT,
            &handshake_response(&format!("{upgrade}{connection}")),
        );
        bad(
            NO_ACCEPT,
            &handshake_response(&format!(
                "{upgrade}{connection}Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xo=\r\n"
            )),
        );
        bad(
            NO_ACCEPT,
            &handshake_response(&format!("{upgrade}{connection}Sec-WebSocket-Accept:\r\n")),
        );
        // two accept headers is not one
        bad(
            NO_ACCEPT,
            &handshake_response(&format!(
                "{upgrade}{connection}Sec-WebSocket-Accept: {ACCEPT}\r\nSec-WebSocket-Accept: {ACCEPT}\r\n"
            )),
        );
    }

    #[test]
    fn malformed_handshake_responses() {
        // the header block without its last empty line is not finished
        let incomplete = SWITCHING_PROTOCOLS.trim_end();
        for response in [
            "",
            "\r\n",
            "garbage",
            "HTTP/1.1\r\n\r\n",
            "HTTP/1.1 websocket\r\n\r\n",
            "HTTP/1.1 1010\r\n\r\n",
            "HTTP/1.1 10\r\n\r\n",
            "HTTP/1.1 abc\r\n\r\n",
            "HTTP/1.1 \r\n\r\n",
            // HTTP/1.0 does not have the Upgrade mechanism
            "HTTP/1.0 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            "HTTP/2.0\r\n\r\n",
            "HTTP/x 101\r\n\r\n",
            "HTTP/1.1 101\r\nno colon here\r\n\r\n",
            "HTTP/1.1 101\r\n : leading space\r\n\r\n",
            "HTTP/1.1 101\r\nbad name: x\r\n\r\n",
            incomplete,
        ] {
            let result = validate_handshake_response(response, &KEY);
            assert!(
                matches!(&result, Err(WsError::MalformedHandshake(_))),
                "{response:?}: {result:?}"
            );
        }
    }

    #[test]
    fn errors_display() {
        let all = [
            WsError::MalformedHandshake("odd".into()),
            WsError::UnexpectedStatus(404),
            WsError::BadHandshake("no Upgrade".into()),
            WsError::MaskedFrame,
            WsError::InvalidFrame("odd".into()),
            WsError::InvalidUtf8,
        ];
        let shown: Vec<String> = all.iter().map(|e| e.to_string()).collect();
        assert_eq!(
            shown,
            [
                "malformed handshake response: odd",
                "the server answered 404, not 101 Switching Protocols",
                "the WebSocket handshake was not accepted: no Upgrade",
                "the server sent a masked frame; only clients mask",
                "invalid WebSocket frame: odd",
                "a text message or close reason is not valid UTF-8",
            ]
        );
        fn is_error(_: &dyn StdError) {}
        is_error(&all[0]);
    }

    /// Valid UTF-8, made of pieces that are one to four bytes long.
    fn random_text(rng: &mut XorShift, max_len: usize) -> String {
        const PIECES: [&str; 7] = ["a", "é", "中", "😀", " ", "\n", "\u{7f}"];
        (0..rng.below(max_len + 1))
            .map(|_| PIECES[rng.below(PIECES.len())])
            .collect()
    }

    #[test]
    fn frames_arrive_whole_however_they_are_cut() {
        let mut rng = XorShift(0x2545_F491_4F6C_DD1D);
        for _ in 0..3_000 {
            // one data message, in one piece or up to four, with a ping
            // after one of the pieces
            let text = rng.below(2) == 0;
            let opcode = if text { Opcode::Text } else { Opcode::Binary };
            let payload: Vec<u8> = if text {
                random_text(&mut rng, 80).into_bytes()
            } else {
                (0..rng.below(300)).map(|_| rng.next() as u8).collect()
            };
            let fragments = 1 + rng.below(4);
            let ping_after = rng.below(fragments);
            let ping: Vec<u8> = (0..rng.below(126)).map(|_| rng.next() as u8).collect();
            // where the payload is cut; sorted, so that each end follows
            // the last (equal cuts make empty fragments, which are allowed)
            let mut cuts: Vec<usize> = (0..fragments - 1)
                .map(|_| rng.below(payload.len() + 1))
                .collect();
            cuts.sort_unstable();
            cuts.push(payload.len());

            let message = Frame {
                opcode,
                payload: payload.clone(),
            };
            let pong = Frame {
                opcode: Opcode::Ping,
                payload: ping.clone(),
            };
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            let mut start = 0;
            for (i, &end) in cuts.iter().enumerate() {
                let (first, last) = (i == 0, i == fragments - 1);
                wire.extend(server_frame(
                    last,
                    if first { opcode } else { Opcode::Continuation },
                    &payload[start..end],
                ));
                start = end;
                if i == ping_after {
                    wire.extend(server_frame(true, Opcode::Ping, &ping));
                    // after the last fragment the message is complete first
                    if last {
                        expected.push(message.clone());
                    }
                    expected.push(pong.clone());
                }
            }
            if ping_after < fragments - 1 {
                expected.push(message);
            }

            let mut decoder = FrameDecoder::new();
            let mut got = Vec::new();
            let mut at = 0;
            while at < wire.len() {
                let end = (at + 1 + rng.below(7)).min(wire.len());
                got.extend(decoder.push(&wire[at..end]).unwrap());
                at = end;
            }
            assert_eq!(got, expected);
            assert!(decoder.pending.is_empty());
            assert!(decoder.fragments.is_none());
        }
    }

    #[test]
    fn client_frames_mask_with_any_key() {
        let mut rng = XorShift(0x68E3_1D4A_2B7F_05C1);
        for _ in 0..2_000 {
            let byte = |rng: &mut XorShift| (rng.next() >> 33) as u8;
            let mask = [
                byte(&mut rng),
                byte(&mut rng),
                byte(&mut rng),
                byte(&mut rng),
            ];
            let opcode = [Opcode::Text, Opcode::Binary, Opcode::Ping, Opcode::Pong][rng.below(4)];
            let limit = if opcode.is_control() { 126 } else { 700 };
            let payload: Vec<u8> = (0..rng.below(limit)).map(|_| byte(&mut rng)).collect();
            let frame = encode_frame(opcode, &payload, mask);
            // FIN, no reserved bit, the opcode; then the mask bit
            assert_eq!(frame[0], 0x80 | opcode.code());
            assert_eq!(frame[1] & 0x80, 0x80);
            // the shortest length form there is
            let (header, form) = match payload.len() {
                0..=125 => (2, payload.len() as u8),
                126..=65535 => (4, 126),
                _ => (10, 127),
            };
            assert_eq!(frame[1] & 0x7F, form);
            assert_eq!(frame.len(), header + 4 + payload.len());
            assert_eq!(&frame[header..header + 4], &mask);
            assert_eq!(client_payload(&frame, mask), payload);
        }
    }

    #[test]
    fn close_frames_mask_with_any_key() {
        let mut rng = XorShift(0x1F1E_1D1C_1B1A_1918);
        for _ in 0..2_000 {
            let byte = |rng: &mut XorShift| (rng.next() >> 33) as u8;
            let mask = [
                byte(&mut rng),
                byte(&mut rng),
                byte(&mut rng),
                byte(&mut rng),
            ];
            let reason = random_text(&mut rng, 200);
            let code = 1000 + rng.below(4000) as u16;
            let frame = encode_close(code, &reason, mask);
            let payload = client_payload(&frame, mask);
            // a control frame always fits the short length form
            assert_eq!(frame[0], 0x88);
            assert_eq!(frame[1], 0x80 | payload.len() as u8);
            assert_eq!(frame.len(), 2 + 4 + payload.len());
            // the code, then the reason from its start
            assert_eq!(&payload[..2], &code.to_be_bytes()[..]);
            assert_eq!(&payload[2..], &reason.as_bytes()[..payload.len() - 2]);
            if reason.len() > 123 {
                // cut to fit, never inside a character: 123 bytes at most,
                // and at least 120 (a character is at most 4 bytes long)
                assert!((122..=125).contains(&payload.len()), "{}", reason.len());
            } else {
                assert_eq!(payload.len(), 2 + reason.len());
            }
        }
    }

    #[test]
    fn garbage_never_panics_the_decoder() {
        let mut rng = XorShift(0x0B0B_0B0B_5EED_1234);
        for _ in 0..20_000 {
            let mut bytes: Vec<u8> = (0..rng.below(40))
                .map(|_| (rng.next() >> 33) as u8)
                .collect();
            // with frame-shaped bytes mixed in
            if rng.below(3) == 0 {
                bytes.extend_from_slice(&hex("81 05 48 65 6c 6c 6f"));
            }
            if rng.below(4) == 0 {
                bytes.extend_from_slice(&hex("01 03 48 65 6c | 00 02 6c 6f | 80 01 21"));
            }
            if rng.below(5) == 0 {
                bytes.extend_from_slice(&hex("88 03 ea 30 e7 b9"));
            }
            if rng.below(6) == 0 {
                bytes.extend_from_slice(&server_frame(true, Opcode::Ping, &[b'x'; 10]));
            }
            let mut decoder = FrameDecoder::new();
            let mut at = 0;
            while at < bytes.len() {
                let take = 1 + rng.below(6);
                let end = (at + take).min(bytes.len());
                match decoder.push(&bytes[at..end]) {
                    Ok(frames) => {
                        for frame in frames {
                            assert_ne!(frame.opcode, Opcode::Continuation);
                            if frame.opcode == Opcode::Text {
                                std::str::from_utf8(&frame.payload).expect("text is UTF-8");
                            }
                            if frame.opcode.is_control() {
                                assert!(frame.payload.len() <= 125);
                            }
                        }
                    }
                    Err(error) => {
                        // the error stays, and the decoder holds nothing
                        assert_eq!(decoder.push(b"").unwrap_err(), error);
                        assert!(decoder.pending.is_empty());
                        break;
                    }
                }
                at = end;
            }
        }
    }
}
