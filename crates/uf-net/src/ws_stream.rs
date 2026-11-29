//! The WebSocket transport. [`connect`] starts a connection to a ws:// or
//! wss:// URL on a thread of its own: the handshake through
//! [`handshake_request`] and [`validate_handshake_response`], then frames
//! both ways through [`FrameDecoder`] and [`encode_frame`]. What happens on
//! the connection — that it is open, each message, how it ended — arrives on
//! the [`WsConnection`] as events, in order, until it ends; a [`WsSender`]
//! queues frames for the peer from any thread.
//!
//! The socket is this crate's own: TCP, and TLS for wss with Mozilla's root
//! certificates, the ones the HTTP client trusts. A proxy is not used.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{DigitallySignedStruct, SignatureScheme};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::websocket::{
    encode_close, encode_frame, handshake_request, validate_handshake_response, FrameDecoder,
    Opcode, WsError, MAX_MESSAGE_BYTES,
};

/// The most a handshake response's header block may take.
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
/// Connecting, the TLS handshake and the WebSocket handshake together.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// Writing one frame to the socket: a peer that stops reading cannot keep
/// the connection's thread for good.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// How long the peer's close frame is waited for once this side sent its own.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A data message from the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
}

/// What happens on a connection, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsEvent {
    /// The handshake was accepted: the connection is open.
    Open,
    /// A data message.
    Message(WsMessage),
    /// The connection closed with a close frame: its status code and reason
    /// when the peer gave any (none when only this side's close was
    /// answered, or timed out). Nothing follows.
    Closed(Option<(u16, String)>),
}

/// Why a connection is not (or no longer) carrying messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Not a ws:// or wss:// URL with a host.
    BadUrl(String),
    /// The server's answer to the handshake was not the switch this protocol
    /// needs, or no header block came within [`MAX_HANDSHAKE_BYTES`].
    Handshake(WsError),
    /// Connecting and the handshake did not finish in time.
    TimedOut,
    /// The TLS handshake failed: an untrusted certificate, a name that does
    /// not match, or a protocol failure. The detail says which.
    Tls(String),
    /// The socket failed, or the connection's thread could not start. The
    /// detail is the error's.
    Io(String),
    /// The peer broke the framing rules of RFC 6455.
    Protocol(WsError),
    /// The peer went away without a close frame.
    Abrupt,
    /// The connection is over, or closing: nothing more can be sent.
    Closed,
    /// A message this large cannot be sent.
    TooLarge(usize),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadUrl(detail) => write!(f, "not a WebSocket URL: {detail}"),
            Self::Handshake(error) => write!(f, "{error}"),
            Self::TimedOut => f.write_str("the connection did not open in time"),
            Self::Tls(detail) => write!(f, "TLS failed: {detail}"),
            Self::Io(detail) => write!(f, "the connection failed: {detail}"),
            Self::Protocol(error) => write!(f, "{error}"),
            Self::Abrupt => f.write_str("the peer went away without a close frame"),
            Self::Closed => f.write_str("the connection is closed"),
            Self::TooLarge(size) => {
                write!(
                    f,
                    "a message of {size} bytes is over the limit of {MAX_MESSAGE_BYTES}"
                )
            }
        }
    }
}

impl std::error::Error for TransportError {}

/// `N` bytes no one can predict, from the hash map's per-process random
/// keys: the handshake key, and a mask key per frame.
fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    let mut filled = 0;
    while filled < N {
        let word = RandomState::new().build_hasher().finish().to_le_bytes();
        let take = (N - filled).min(word.len());
        out[filled..filled + take].copy_from_slice(&word[..take]);
        filled += take;
    }
    out
}

/// A close frame carrying `code` and `reason`, or no payload for none,
/// masked like everything a client sends.
fn close_frame(code: Option<(u16, String)>) -> Vec<u8> {
    match code {
        Some((code, reason)) => encode_close(code, &reason, random_bytes()),
        None => encode_frame(Opcode::Close, &[], random_bytes()),
    }
}

/// A close payload as the decoder delivers one: nothing, or a code then a reason.
fn close_payload(payload: &[u8]) -> Option<(u16, String)> {
    let (code, reason) = payload.split_first_chunk::<2>()?;
    Some((
        u16::from_be_bytes(*code),
        String::from_utf8_lossy(reason).into_owned(),
    ))
}

/// What goes to the writer: a frame as built, or this side's close.
enum Outgoing {
    Frame(Vec<u8>),
    Close(Option<(u16, String)>),
}

/// The sending end of a connection, clonable: every clone queues frames for
/// the same connection, from any thread.
#[derive(Debug, Clone)]
pub struct WsSender {
    to_wire: UnboundedSender<Outgoing>,
    /// set by [`WsSender::close`]: nothing may follow a close frame.
    closing: Arc<AtomicBool>,
}

impl WsSender {
    /// Queue a text message.
    pub fn text(&self, text: &str) -> Result<(), TransportError> {
        self.frame(Opcode::Text, text.as_bytes())
    }

    /// Queue a binary message.
    pub fn binary(&self, bytes: &[u8]) -> Result<(), TransportError> {
        self.frame(Opcode::Binary, bytes)
    }

    /// Close the connection: a close frame with `code` and `reason` goes out
    /// (a code no close frame may carry becomes 1000, without the reason),
    /// then the peer's close frame is awaited for a few seconds. Nothing can
    /// be sent after this.
    pub fn close(&self, code: Option<u16>, reason: &str) -> Result<(), TransportError> {
        self.closing.store(true, Ordering::Release);
        let close = match code {
            Some(code)
                if (1000..=4999).contains(&code) && !matches!(code, 1004 | 1005 | 1006 | 1015) =>
            {
                Some((code, reason.to_string()))
            }
            _ => Some((1000, String::new())),
        };
        self.to_wire
            .send(Outgoing::Close(close))
            .map_err(|_| TransportError::Closed)
    }

    fn frame(&self, opcode: Opcode, payload: &[u8]) -> Result<(), TransportError> {
        if self.closing.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if payload.len() > MAX_MESSAGE_BYTES {
            return Err(TransportError::TooLarge(payload.len()));
        }
        self.to_wire
            .send(Outgoing::Frame(encode_frame(
                opcode,
                payload,
                random_bytes(),
            )))
            .map_err(|_| TransportError::Closed)
    }
}

/// A connection: what the peer sends arrives on it, until the connection
/// ends. Dropping it ends the driver's interest in the connection: the next
/// event finds no listener, and the connection is torn down.
pub struct WsConnection {
    events: Receiver<Result<WsEvent, TransportError>>,
    sender: WsSender,
    /// the thread that drives the socket; dropped, never joined.
    _driver: JoinHandle<()>,
}

impl WsConnection {
    /// The next event, waiting for it; `None` once the connection has ended
    /// and its last event was read. Nothing follows [`WsEvent::Closed`] or
    /// an error.
    pub fn recv(&self) -> Option<Result<WsEvent, TransportError>> {
        self.events.recv().ok()
    }

    /// A handle that queues frames for the peer.
    pub fn sender(&self) -> WsSender {
        self.sender.clone()
    }
}

/// Start a connection to `url` (ws:// or wss://). The handshake carries
/// `origin` as its `Origin` header when given, and `protocols` as its
/// `Sec-WebSocket-Protocol` offer; `accept_invalid_certs` turns the TLS
/// certificate check off, for a host whose risk the user accepted only. The
/// connection opens on a thread of its own, and everything about it arrives
/// on its events: [`WsEvent::Open`] once the handshake was accepted, or the
/// error that kept that from happening. Which protocol the server picked is
/// not reported: a page wanting one has to do without.
pub fn connect(
    url: &str,
    origin: Option<&str>,
    protocols: &[&str],
    accept_invalid_certs: bool,
) -> Result<WsConnection, TransportError> {
    let parsed = websocket_url(url)?;
    let key = random_bytes::<16>();
    let offered = protocols.join(", ");
    let mut extra: Vec<(&str, &str)> = origin
        .map(|origin| vec![("Origin", origin)])
        .unwrap_or_default();
    if !offered.is_empty() {
        extra.push(("Sec-WebSocket-Protocol", offered.as_str()));
    }
    let request = handshake_request(url, &key, &extra);
    let (events, receiver) = mpsc::channel();
    let (to_wire, outgoing) = unbounded_channel();
    let echoes = to_wire.clone();
    let driver = thread::Builder::new()
        .name("websocket".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let runtime = match runtime {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = events.send(Err(TransportError::Io(format!(
                        "cannot start the connection's I/O: {error}"
                    ))));
                    return;
                }
            };
            runtime.block_on(drive(
                parsed,
                key,
                request,
                accept_invalid_certs,
                events,
                outgoing,
                echoes,
            ));
        })
        .map_err(|error| TransportError::Io(format!("cannot start a thread: {error}")))?;
    Ok(WsConnection {
        events: receiver,
        sender: WsSender {
            to_wire,
            closing: Arc::new(AtomicBool::new(false)),
        },
        _driver: driver,
    })
}

/// `url` as a WebSocket URL: ws or wss, with a host.
fn websocket_url(url: &str) -> Result<Url, TransportError> {
    let parsed =
        Url::parse(url).map_err(|error| TransportError::BadUrl(format!("{url:?}: {error}")))?;
    match (parsed.scheme(), parsed.host_str()) {
        ("ws" | "wss", Some(_)) => Ok(parsed),
        (scheme, _) => Err(TransportError::BadUrl(format!(
            "{url:?} is not a ws:// or wss:// URL with a host (scheme {scheme})"
        ))),
    }
}

/// A connection's thread: open, tell, then exchange until the end.
async fn drive(
    url: Url,
    key: [u8; 16],
    request: String,
    accept_invalid_certs: bool,
    events: Sender<Result<WsEvent, TransportError>>,
    outgoing: UnboundedReceiver<Outgoing>,
    echoes: UnboundedSender<Outgoing>,
) {
    let opened = tokio::time::timeout(
        CONNECT_TIMEOUT,
        open(&url, &key, &request, accept_invalid_certs),
    )
    .await;
    let stream = match opened {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            let _ = events.send(Err(error));
            return;
        }
        Err(_) => {
            let _ = events.send(Err(TransportError::TimedOut));
            return;
        }
    };
    if events.send(Ok(WsEvent::Open)).is_err() {
        return;
    }
    exchange(stream, events, outgoing, echoes).await;
}

/// TCP, TLS for wss, then the handshake.
async fn open(
    url: &Url,
    key: &[u8; 16],
    request: &str,
    accept_invalid_certs: bool,
) -> Result<Stream, TransportError> {
    let host = url
        .host_str()
        .ok_or_else(|| TransportError::BadUrl("no host".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| TransportError::BadUrl("no port".into()))?;
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
    let mut stream = match url.scheme() {
        "wss" => Stream::Tls(Box::new(tls(host, accept_invalid_certs, tcp).await?)),
        _ => Stream::Plain(tcp),
    };
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
    let response = read_header_block(&mut stream).await?;
    validate_handshake_response(&response, key).map_err(TransportError::Handshake)?;
    Ok(stream)
}

/// The TLS layer over `tcp`, for `host`: Mozilla's roots, or (only for a
/// host whose risk the user accepted) any certificate at all, while the
/// handshake's signatures are still verified.
async fn tls(
    host: &str,
    accept_invalid_certs: bool,
    tcp: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, TransportError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    // the verifier is chosen before the trust anchors, and is either the
    // standard one over Mozilla's roots, or one that accepts any certificate
    let config = if accept_invalid_certs {
        let verifier = AnyCertificate {
            algorithms: provider.signature_verification_algorithms,
        };
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth()
    } else {
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    let name = ServerName::try_from(host.to_owned()).map_err(|error| {
        TransportError::BadUrl(format!("{host:?} is not a server name: {error}"))
    })?;
    TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|error| TransportError::Tls(error.to_string()))
}

/// A certificate verifier that accepts any chain, for a host the user said
/// to trust despite its certificate. The handshake's own signatures are
/// still checked, with the provider's algorithms.
#[derive(Debug)]
struct AnyCertificate {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A connection's socket, before and after TLS (the TLS stream is boxed: it
/// is many times the size of the TCP one).
enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Stream::Tls(stream) => Pin::new(&mut **stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Stream::Tls(stream) => Pin::new(&mut **stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Stream::Tls(stream) => Pin::new(&mut **stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Stream::Tls(stream) => Pin::new(&mut **stream).poll_shutdown(cx),
        }
    }
}

/// The handshake response's header block: from the status line up to and
/// including the empty line, read a byte at a time so that a frame the
/// server sends right behind it stays in the socket. Over
/// [`MAX_HANDSHAKE_BYTES`] without the empty line, it is no handshake.
async fn read_header_block<S: AsyncRead + Unpin>(stream: &mut S) -> Result<String, TransportError> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|error| TransportError::Io(error.to_string()))?;
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&head).into_owned());
        }
        if head.len() > MAX_HANDSHAKE_BYTES {
            return Err(TransportError::Handshake(WsError::MalformedHandshake(
                format!("no empty line within {MAX_HANDSHAKE_BYTES} bytes"),
            )));
        }
    }
}

/// Exchange frames until the connection ends, then say how, as the last
/// event on `events`.
///
/// A task sends what `outgoing` queues — page frames, and the pongs and the
/// close echo this reader puts there through `echoes` — while this reads the
/// peer's frames. The peer's close frame is answered with one of its code
/// and ends the exchange at once. This side's close (a sender's) ends it
/// once the peer answered with a close frame, or [`CLOSE_TIMEOUT`] passed:
/// a close with no code. Anything else that ends it — the socket failing,
/// the peer going away, a frame that breaks the rules — is an error.
async fn exchange<S>(
    stream: S,
    events: Sender<Result<WsEvent, TransportError>>,
    mut outgoing: UnboundedReceiver<Outgoing>,
    echoes: UnboundedSender<Outgoing>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (sent_close, mut our_close) = oneshot::channel::<()>();
    // said once, by whoever sends the close frame
    let mut sent_close = Some(sent_close);
    let (finished, mut over) = oneshot::channel::<()>();
    let writing = tokio::spawn(async move {
        let mut closed = false;
        loop {
            let next = tokio::select! {
                next = outgoing.recv() => match next {
                    Some(Outgoing::Frame(frame)) => frame,
                    Some(Outgoing::Close(close)) => {
                        closed = true;
                        if let Some(sent_close) = sent_close.take() {
                            let _ = sent_close.send(());
                        }
                        close_frame(close)
                    }
                    // every sender is gone
                    None => break,
                },
                // the connection is over
                _ = &mut over => break,
            };
            let written = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&next)).await;
            if !matches!(written, Ok(Ok(()))) {
                break;
            }
            // nothing follows a close frame
            if closed {
                break;
            }
        }
        if !closed {
            let _ = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&close_frame(None))).await;
        }
    });

    let mut decoder = FrameDecoder::new();
    let mut buffer = vec![0u8; 16 * 1024];
    let mut deadline: Option<tokio::time::Instant> = None;
    let mut awaiting_our_close = true;
    let end: Result<WsEvent, TransportError> = 'read: loop {
        let read = reader.read(&mut buffer);
        let read = tokio::select! {
            read = read => Some(read),
            // this side's close frame went out: give the peer a moment to answer
            _ = &mut our_close, if awaiting_our_close => {
                awaiting_our_close = false;
                deadline = Some(tokio::time::Instant::now() + CLOSE_TIMEOUT);
                None
            }
            // it did not answer: closed, without a code
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                break Ok(WsEvent::Closed(None));
            }
        };
        let Some(read) = read else {
            continue 'read;
        };
        let read = match read {
            Ok(0) => {
                break if deadline.is_some() {
                    Ok(WsEvent::Closed(None))
                } else {
                    Err(TransportError::Abrupt)
                }
            }
            Ok(read) => read,
            Err(error) => break Err(TransportError::Io(error.to_string())),
        };
        let frames = match decoder.push(&buffer[..read]) {
            Ok(frames) => frames,
            Err(error) => break Err(TransportError::Protocol(error)),
        };
        for frame in frames {
            match frame.opcode {
                Opcode::Text => {
                    let Ok(text) = String::from_utf8(frame.payload) else {
                        break 'read Err(TransportError::Protocol(WsError::InvalidUtf8));
                    };
                    if events
                        .send(Ok(WsEvent::Message(WsMessage::Text(text))))
                        .is_err()
                    {
                        return;
                    }
                }
                Opcode::Binary => {
                    if events
                        .send(Ok(WsEvent::Message(WsMessage::Binary(frame.payload))))
                        .is_err()
                    {
                        return;
                    }
                }
                Opcode::Ping => {
                    let _ = echoes.send(Outgoing::Frame(encode_frame(
                        Opcode::Pong,
                        &frame.payload,
                        random_bytes(),
                    )));
                }
                Opcode::Pong => {}
                Opcode::Close => {
                    let close = close_payload(&frame.payload);
                    let echo = close.as_ref().map(|(code, _)| (*code, String::new()));
                    let _ = echoes.send(Outgoing::Close(echo));
                    break 'read Ok(WsEvent::Closed(close));
                }
                // the decoder joins fragments: never delivered
                Opcode::Continuation => {}
            }
        }
    };
    drop(echoes);
    // the peer's close is still to be echoed: the writer sends it and ends by
    // itself. For any other end the writer is told that the connection is over.
    if !matches!(end, Ok(WsEvent::Closed(Some(_)))) {
        let _ = finished.send(());
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, writing).await;
    let _ = events.send(end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    /// The key of the handshake example (RFC 6455 section 1.3).
    const KEY: [u8; 16] = *b"the sample nonce";
    /// The server's answer to it: the RFC's example (section 4.2.2).
    const ACCEPTED: &str = "HTTP/1.1 101 Switching Protocols\r\n\
        Upgrade: websocket\r\n\
        Connection: Upgrade\r\n\
        Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
        \r\n";

    /// The opcodes a test reads off the client's stream, by code.
    const TEXT: u8 = 0x1;
    const BINARY: u8 = 0x2;
    const CLOSE: u8 = 0x8;
    const PONG: u8 = 0xA;

    /// One frame read off the client's stream — masked, as a client's must
    /// be — as its opcode code and its unmasked payload. Panics on anything
    /// that is not a frame.
    async fn read_client_frame(peer: &mut DuplexStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        peer.read_exact(&mut head).await.unwrap();
        assert_ne!(head[1] & 0x80, 0, "a client frame is masked");
        let length = match head[1] & 0x7F {
            126 => {
                let mut extended = [0u8; 2];
                peer.read_exact(&mut extended).await.unwrap();
                usize::from(u16::from_be_bytes(extended))
            }
            127 => {
                let mut extended = [0u8; 8];
                peer.read_exact(&mut extended).await.unwrap();
                usize::try_from(u64::from_be_bytes(extended)).unwrap()
            }
            short => usize::from(short),
        };
        let mut mask = [0u8; 4];
        peer.read_exact(&mut mask).await.unwrap();
        assert_ne!(mask, [0; 4], "the mask key is not all zeroes");
        let mut payload = vec![0u8; length];
        peer.read_exact(&mut payload).await.unwrap();
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        (head[0] & 0x0F, payload)
    }

    /// A server's frame, never masked, with the shortest length form.
    fn server_frame(fin: bool, opcode: Opcode, payload: &[u8]) -> Vec<u8> {
        let code = match opcode {
            Opcode::Continuation => 0x0,
            Opcode::Text => 0x1,
            Opcode::Binary => 0x2,
            Opcode::Close => 0x8,
            Opcode::Ping => 0x9,
            Opcode::Pong => 0xA,
        };
        let mut bytes = vec![if fin { 0x80 } else { 0 } | code];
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

    /// A close payload with `code` and `reason`.
    fn close_bytes(code: u16, reason: &str) -> Vec<u8> {
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(reason.as_bytes());
        payload
    }

    /// Everything that arrives on `events`, until the channel ends.
    fn drain(
        events: &Receiver<Result<WsEvent, TransportError>>,
    ) -> Vec<Result<WsEvent, TransportError>> {
        events.iter().collect()
    }

    /// The exchange against a scripted peer at the other end of an in-memory
    /// pipe: what arrived on the events once both sides are done.
    async fn run<S, T>(script: S) -> Vec<Result<WsEvent, TransportError>>
    where
        S: FnOnce(WsSender, DuplexStream) -> T,
        T: std::future::Future<Output = ()>,
    {
        let (ours, theirs) = tokio::io::duplex(256 * 1024);
        let (events, receiver) = mpsc::channel();
        let (to_wire, outgoing) = unbounded_channel();
        let sender = WsSender {
            to_wire: to_wire.clone(),
            closing: Arc::new(AtomicBool::new(false)),
        };
        let ((), ()) = tokio::join!(
            exchange(ours, events, outgoing, to_wire),
            script(sender, theirs)
        );
        drain(&receiver)
    }

    /// Wait until our side hung up: the peer reads everything to the end.
    async fn wait_for_hangup(peer: &mut DuplexStream) {
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).await.unwrap();
    }

    #[tokio::test]
    async fn messages_arrive_in_order_and_a_ping_is_answered() {
        let got = run(|_sender, mut peer| async move {
            // a text message in two fragments, a ping in between, then a binary one
            peer.write_all(&server_frame(false, Opcode::Text, b"Hel"))
                .await
                .unwrap();
            peer.write_all(&server_frame(true, Opcode::Ping, b"x"))
                .await
                .unwrap();
            peer.write_all(&server_frame(true, Opcode::Continuation, b"lo"))
                .await
                .unwrap();
            peer.write_all(&server_frame(true, Opcode::Binary, &[1, 2, 3]))
                .await
                .unwrap();
            assert_eq!(read_client_frame(&mut peer).await, (PONG, b"x".to_vec()));
            peer.write_all(&server_frame(
                true,
                Opcode::Close,
                &close_bytes(1000, "bye"),
            ))
            .await
            .unwrap();
            // the close is answered with a frame of the same code, and no reason
            assert_eq!(
                read_client_frame(&mut peer).await,
                (CLOSE, close_bytes(1000, ""))
            );
        })
        .await;
        assert_eq!(
            got,
            vec![
                Ok(WsEvent::Message(WsMessage::Text("Hello".into()))),
                Ok(WsEvent::Message(WsMessage::Binary(vec![1, 2, 3]))),
                Ok(WsEvent::Closed(Some((1000, "bye".into())))),
            ]
        );
    }

    #[tokio::test]
    async fn a_peer_that_goes_away_ends_the_connection_abruptly() {
        let got = run(|_sender, mut peer| async move {
            peer.write_all(&server_frame(true, Opcode::Text, b"one"))
                .await
                .unwrap();
            // no close frame: the connection just ends
        })
        .await;
        assert_eq!(
            got,
            vec![
                Ok(WsEvent::Message(WsMessage::Text("one".into()))),
                Err(TransportError::Abrupt),
            ]
        );
    }

    #[tokio::test]
    async fn a_frame_that_breaks_the_rules_ends_the_connection() {
        let got = run(|_sender, mut peer| async move {
            // only a client masks
            let mut masked = server_frame(true, Opcode::Text, b"no");
            masked[1] |= 0x80;
            peer.write_all(&masked).await.unwrap();
            wait_for_hangup(&mut peer).await;
        })
        .await;
        assert_eq!(
            got,
            vec![Err(TransportError::Protocol(WsError::MaskedFrame))]
        );
    }

    #[tokio::test]
    async fn queued_frames_reach_the_peer_and_close_sends_a_close_frame() {
        let got = run(|sender, mut peer| async move {
            sender.text("hi").unwrap();
            sender.binary(&[9, 9]).unwrap();
            // past 65535 bytes a frame takes the 8-byte length
            let big: Vec<u8> = (0..70_000u32).map(|i| i as u8).collect();
            sender.binary(&big).unwrap();
            assert_eq!(read_client_frame(&mut peer).await, (TEXT, b"hi".to_vec()));
            assert_eq!(read_client_frame(&mut peer).await, (BINARY, vec![9, 9]));
            assert_eq!(read_client_frame(&mut peer).await, (BINARY, big));
            sender.close(Some(1000), "done").unwrap();
            // nothing follows a close frame
            assert_eq!(sender.text("late").unwrap_err(), TransportError::Closed);
            assert_eq!(sender.binary(b"late").unwrap_err(), TransportError::Closed);
            assert_eq!(
                read_client_frame(&mut peer).await,
                (CLOSE, close_bytes(1000, "done"))
            );
            // the peer answers with a code of its own: that is how it ended
            peer.write_all(&server_frame(
                true,
                Opcode::Close,
                &close_bytes(1001, "going away"),
            ))
            .await
            .unwrap();
        })
        .await;
        assert_eq!(
            got,
            vec![Ok(WsEvent::Closed(Some((1001, "going away".into()))))]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_answers_our_close_ends_the_connection_anyway() {
        let got = run(|sender, mut peer| async move {
            // a code no close frame may carry becomes 1000
            sender.close(Some(1005), "reserved").unwrap();
            assert_eq!(
                read_client_frame(&mut peer).await,
                (CLOSE, close_bytes(1000, ""))
            );
            // the peer says nothing, and the wait passes
            tokio::time::advance(CLOSE_TIMEOUT + std::time::Duration::from_secs(1)).await;
            wait_for_hangup(&mut peer).await;
        })
        .await;
        assert_eq!(got, vec![Ok(WsEvent::Closed(None))]);
    }

    #[tokio::test]
    async fn after_the_connection_ended_nothing_can_be_sent() {
        let got = run(|sender, mut peer| async move {
            peer.write_all(&server_frame(true, Opcode::Close, &close_bytes(1000, "")))
                .await
                .unwrap();
            assert_eq!(
                read_client_frame(&mut peer).await,
                (CLOSE, close_bytes(1000, ""))
            );
            wait_for_hangup(&mut peer).await;
            assert_eq!(sender.text("late").unwrap_err(), TransportError::Closed);
            assert_eq!(sender.close(None, "").unwrap_err(), TransportError::Closed);
        })
        .await;
        assert_eq!(got, vec![Ok(WsEvent::Closed(Some((1000, String::new()))))]);
    }

    #[tokio::test]
    async fn a_message_over_the_limit_is_not_sent() {
        let got = run(|sender, mut peer| async move {
            let huge = vec![0u8; MAX_MESSAGE_BYTES + 1];
            assert_eq!(
                sender.binary(&huge).unwrap_err(),
                TransportError::TooLarge(MAX_MESSAGE_BYTES + 1)
            );
            sender.close(Some(1000), "").unwrap();
            assert_eq!(
                read_client_frame(&mut peer).await,
                (CLOSE, close_bytes(1000, ""))
            );
            // the peer closes too: that is how it ended
            peer.write_all(&server_frame(true, Opcode::Close, &close_bytes(1000, "")))
                .await
                .unwrap();
        })
        .await;
        assert_eq!(got, vec![Ok(WsEvent::Closed(Some((1000, String::new()))))]);
    }

    #[tokio::test]
    async fn the_handshake_header_block_ends_at_the_empty_line() {
        let (mut ours, mut theirs) = tokio::io::duplex(1024);
        let (head, ()) = tokio::join!(read_header_block(&mut ours), async move {
            // in two writes, with a frame right behind; then the peer is gone
            theirs.write_all(&ACCEPTED.as_bytes()[..30]).await.unwrap();
            theirs.write_all(&ACCEPTED.as_bytes()[30..]).await.unwrap();
            theirs
                .write_all(&server_frame(true, Opcode::Text, b"early"))
                .await
                .unwrap();
        });
        let head = head.unwrap();
        assert_eq!(head, ACCEPTED);
        assert_eq!(validate_handshake_response(&head, &KEY), Ok(()));
        // the frame behind the handshake is still in the socket
        let mut rest = Vec::new();
        ours.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, server_frame(true, Opcode::Text, b"early"));
    }

    #[tokio::test]
    async fn a_handshake_without_an_empty_line_is_refused() {
        let (mut ours, mut theirs) = tokio::io::duplex(1024);
        let (head, ()) = tokio::join!(read_header_block(&mut ours), async {
            let endless = vec![b'x'; MAX_HANDSHAKE_BYTES + 8];
            theirs.write_all(&endless).await.unwrap();
        });
        assert_eq!(
            head,
            Err(TransportError::Handshake(WsError::MalformedHandshake(
                format!("no empty line within {MAX_HANDSHAKE_BYTES} bytes")
            )))
        );
    }

    #[test]
    fn a_websocket_url_needs_ws_or_wss_and_a_host() {
        assert!(websocket_url("wss://example.com/socket").is_ok());
        assert!(websocket_url("ws://example.com:8080/").is_ok());
        assert_eq!(
            websocket_url("https://example.com/"),
            Err(TransportError::BadUrl(
                "\"https://example.com/\" is not a ws:// or wss:// URL with a host (scheme https)"
                    .to_string()
            ))
        );
        // ws and wss are special schemes: an empty authority is skipped, and
        // the first path segment read as the host
        assert!(websocket_url("wss:///path").is_ok());
        assert_eq!(
            websocket_url("wss://"),
            Err(TransportError::BadUrl("\"wss://\": empty host".to_string()))
        );
        assert!(matches!(
            websocket_url("not a url"),
            Err(TransportError::BadUrl(_))
        ));
    }

    #[test]
    fn random_bytes_differ_and_close_codes_are_normalised() {
        assert_ne!(random_bytes::<16>(), random_bytes::<16>());
        // the receiver is kept, or nothing could be queued
        let (to_wire, _queue) = unbounded_channel();
        let sender = WsSender {
            to_wire,
            closing: Arc::new(AtomicBool::new(false)),
        };
        // 1005 is "no status code": never on the wire
        sender.close(Some(1005), "x").unwrap();
        assert!(sender.text("x").is_err());
        let errors = [
            TransportError::BadUrl("u".into()),
            TransportError::Handshake(WsError::MaskedFrame),
            TransportError::TimedOut,
            TransportError::Tls("t".into()),
            TransportError::Io("i".into()),
            TransportError::Protocol(WsError::InvalidUtf8),
            TransportError::Abrupt,
            TransportError::Closed,
            TransportError::TooLarge(3),
        ];
        for error in errors {
            assert!(!error.to_string().is_empty(), "{error:?}");
        }
        fn is_error(_: &dyn std::error::Error) {}
        is_error(&TransportError::Closed);
    }
}
