// Upstream HTTP client
//
// The only component that opens connections to a backend. One pooled
// reqwest client serves every adapter: it forwards headers by exclusion,
// replaces the client's credential with the backend's own, never follows
// a redirect and never decompresses. It knows nothing about chat; the
// proxy drives attempts and the attempt timeout elsewhere.
//
// @joestump 12/28/2026 - Added for issue #18: shared transport, header
//   rules in both directions, typed errors naming the backend, and tests
//   against a real local listener.
// @joestump-agent 12/28/2026 - The reqwest cause kept as `source()` drops
//   its URL too: the redacted Debug covered only the outer error, and the
//   cause still printed the request URL with any query credential.

use std::fmt;
use std::time::Duration;

use reqwest::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, COOKIE, HOST, HeaderMap, HeaderName, HeaderValue,
    ORIGIN, SET_COOKIE, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use reqwest::{Method, StatusCode};

use crate::config::{Backend, Routing};

/// Fields that describe one connection or one hop, never end to end
/// (RFC 9110 Section 7.6.1 and the list of RFC 7230 Section 6.1).
const HOP_BY_HOP: [HeaderName; 8] = [
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-authenticate"),
    HeaderName::from_static("proxy-authorization"),
    TE,
    TRAILER,
    TRANSFER_ENCODING,
    UPGRADE,
];

/// Why an upstream request failed. Every variant names the backend, so a
/// log line or span can say which upstream broke without a URL or key.
// Governing: ADR-0008, SPEC-0005 REQ "Shared HTTP Transport"
pub enum UpstreamError {
    /// The connection could not be made.
    ConnectFailed {
        backend: String,
        source: reqwest::Error,
    },
    /// The connection was not made within `routing.connect_timeout_seconds`.
    ConnectTimedOut {
        backend: String,
        source: reqwest::Error,
    },
    /// The connection broke after it was made.
    ConnectionBroke {
        backend: String,
        source: reqwest::Error,
    },
    /// Reading the response body failed.
    BodyReadFailed {
        backend: String,
        source: reqwest::Error,
    },
    /// The configured `api_key` cannot be sent as a header value. Startup
    /// validation refuses such a key; this variant keeps a hand-built
    /// configuration from panicking at request time.
    InvalidApiKey { backend: String },
}

impl UpstreamError {
    /// The configured name of the backend this error belongs to.
    pub fn backend(&self) -> &str {
        match self {
            Self::ConnectFailed { backend, .. }
            | Self::ConnectTimedOut { backend, .. }
            | Self::ConnectionBroke { backend, .. }
            | Self::BodyReadFailed { backend, .. }
            | Self::InvalidApiKey { backend } => backend,
        }
    }

    /// Classifies a failure of sending the request or waiting for its
    /// status. Only the connect phase is bounded here; the attempt timeout
    /// belongs to the proxy.
    fn on_send(backend: &str, source: reqwest::Error) -> Self {
        let backend = backend.to_string();
        // The cause is kept as `source()`, and a reporter that walks the
        // chain prints it: without its URL it cannot leak a query credential.
        let source = source.without_url();
        if source.is_timeout() {
            Self::ConnectTimedOut { backend, source }
        } else if source.is_connect() {
            Self::ConnectFailed { backend, source }
        } else {
            Self::ConnectionBroke { backend, source }
        }
    }

    /// Classifies a failure of reading a body chunk.
    fn on_chunk(backend: &str, source: reqwest::Error) -> Self {
        Self::BodyReadFailed {
            backend: backend.to_string(),
            source: source.without_url(),
        }
    }
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self {
            Self::ConnectFailed { backend, .. } => format!("backend {backend}: connect failed"),
            Self::ConnectTimedOut { backend, .. } => {
                format!("backend {backend}: connect timed out")
            }
            Self::ConnectionBroke { backend, .. } => format!("backend {backend}: connection broke"),
            Self::BodyReadFailed { backend, .. } => format!("backend {backend}: body read failed"),
            Self::InvalidApiKey { backend } => {
                format!("backend {backend}: api_key is not a valid header value")
            }
        };
        // The URL is not rendered: it could carry a query credential, and
        // the backend's name already says where the request went.
        write!(f, "{what}")
    }
}

impl std::error::Error for UpstreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConnectFailed { source, .. }
            | Self::ConnectTimedOut { source, .. }
            | Self::ConnectionBroke { source, .. }
            | Self::BodyReadFailed { source, .. } => Some(source),
            Self::InvalidApiKey { .. } => None,
        }
    }
}

impl fmt::Debug for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // reqwest's own Debug renders the request URL, which may carry a
        // query credential, and its Display can include it too. Only the
        // variant, the backend name and a static cause are printed.
        let (variant, cause) = match self {
            Self::ConnectFailed { .. } => ("ConnectFailed", Some("connect")),
            Self::ConnectTimedOut { .. } => ("ConnectTimedOut", Some("timeout")),
            Self::ConnectionBroke { .. } => ("ConnectionBroke", Some("connection")),
            Self::BodyReadFailed { .. } => ("BodyReadFailed", Some("body")),
            Self::InvalidApiKey { .. } => ("InvalidApiKey", None),
        };
        let mut debug = f.debug_struct(variant);
        debug.field("backend", &self.backend());
        if let Some(cause) = cause {
            debug.field("cause", &cause);
        }
        debug.finish()
    }
}

/// A backend's answer: its status, its headers filtered for the client,
/// and the body as a stream of chunks. Dropping it closes the upstream
/// request; local servers keep generating until the connection closes.
// Governing: ADR-0008, SPEC-0005 REQ "Shared HTTP Transport"
pub struct UpstreamResponse {
    status: StatusCode,
    headers: HeaderMap,
    backend: String,
    response: reqwest::Response,
}

impl fmt::Debug for UpstreamResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // reqwest's Debug renders the raw response with unfiltered headers
        // and the request URL. Only the status and the backend name print.
        f.debug_struct("UpstreamResponse")
            .field("status", &self.status)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl UpstreamResponse {
    /// The status exactly as the backend sent it, a `3xx` included.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The backend's headers minus the hop-by-hop fields, `Set-Cookie`
    /// and every `Access-Control-*` field.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The next body chunk, as received and never decompressed. `None`
    /// ends the body.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, UpstreamError> {
        match self.response.chunk().await {
            Ok(Some(bytes)) => Ok(Some(bytes.to_vec())),
            Ok(None) => Ok(None),
            Err(source) => Err(UpstreamError::on_chunk(&self.backend, source)),
        }
    }
}

/// The pooled client every adapter shares. Adapters receive it and never
/// build one of their own.
///
/// Two pools exist because reqwest only speaks HTTP/2 over cleartext with
/// `http2_prior_knowledge`, and there is no config key for that yet: every
/// `http://` backend gets an HTTP/1.1 pool while `https://` backends get one
/// that negotiates HTTP/2 by ALPN. One pool is the goal once that key exists.
// Governing: ADR-0008, SPEC-0005 REQ "Shared HTTP Transport"
#[derive(Clone)]
pub struct UpstreamClient {
    http1: reqwest::Client,
    https: reqwest::Client,
}

impl UpstreamClient {
    /// Builds the one client for all backends. `routing.connect_timeout_seconds`
    /// bounds the connect phase only; no total timeout is set, because a
    /// generation may run for minutes and the attempt timeout belongs to
    /// the proxy.
    pub fn new(routing: &Routing) -> Result<Self, reqwest::Error> {
        // Without TLS there is no version negotiation, so an http:// backend
        // gets HTTP/1.1 unless it is configured for HTTP/2. No config key
        // exists yet, so every http:// backend uses the HTTP/1.1 pool today;
        // https:// negotiates by ALPN, HTTP/2 where the backend offers it.
        Ok(Self {
            http1: builder(routing)?.http1_only().build()?,
            https: builder(routing)?.build()?,
        })
    }

    /// Sends one request to a backend. `path` is appended to the backend's
    /// base URL. Headers are forwarded by exclusion; the client's bearer
    /// token never reaches the backend. The backend's `api_key` replaces
    /// it.
    // Governing: ADR-0008, SPEC-0005 REQ "Shared HTTP Transport"
    pub async fn send(
        &self,
        backend: &Backend,
        method: Method,
        path: &str,
        headers: &HeaderMap,
        body: Vec<u8>,
    ) -> Result<UpstreamResponse, UpstreamError> {
        let url = join_url(&backend.url, path);
        let http = if url.starts_with("https://") {
            &self.https
        } else {
            &self.http1
        };
        let forwarded =
            request_headers(backend, headers).map_err(|_| UpstreamError::InvalidApiKey {
                backend: backend.name.clone(),
            })?;
        let response = http
            .request(method, url)
            .headers(forwarded)
            .body(body)
            .send()
            .await
            .map_err(|source| UpstreamError::on_send(&backend.name, source))?;
        Ok(UpstreamResponse {
            status: response.status(),
            headers: response_headers(response.headers()),
            backend: backend.name.clone(),
            response,
        })
    }
}

/// The settings both pools share: connect-only timeout, no redirects, no
/// decompression, no environment proxies. Backends are operator-configured
/// addresses reached directly.
// Governing: SPEC-0001 REQ "Redirect Validation"; SPEC-0005 REQ "Shared HTTP Transport"
fn builder(routing: &Routing) -> Result<reqwest::ClientBuilder, reqwest::Error> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(routing.connect_timeout_seconds))
        // SPEC-0001 "Redirect Validation": a redirect is never followed.
        .redirect(reqwest::redirect::Policy::none())
        // Chunks pass through as received, even if another dependency
        // enables a decompression feature.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        // No automatic Referer: only what the client sent is forwarded.
        .referer(false)
        // Backends are operator-configured addresses; the environment's
        // proxy settings must not reroute them.
        .no_proxy())
}

/// Appends `path` to the backend's base URL, keeping any base path such
/// as `/v1`. Exactly one slash joins the two.
fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.is_empty() {
        return base.to_string();
    }
    let path = path.trim_start_matches('/');
    format!("{base}/{path}")
}

/// The client's headers as the backend receives them: everything except
/// the hop-by-hop fields, `Host`, `Content-Length`, `Authorization`,
/// `Cookie` and `Origin`, plus the backend's own credential.
// Governing: SPEC-0005 REQ "Shared HTTP Transport"
fn request_headers(backend: &Backend, headers: &HeaderMap) -> Result<HeaderMap, ()> {
    let named_by_connection = connection_options(headers);
    let mut forwarded = HeaderMap::new();
    for (name, value) in headers {
        if name == CONNECTION
            || name == CONTENT_LENGTH
            || name == HOST
            || name == COOKIE
            || name == ORIGIN
            || HOP_BY_HOP.contains(name)
            || named_by_connection.iter().any(|named| named == name)
        {
            continue;
        }
        if name == AUTHORIZATION {
            continue;
        }
        forwarded.append(name.clone(), value.clone());
    }
    if let Some(key) = &backend.api_key {
        // The one place a Secret's value is read: into the header sent to
        // its own backend. Marked sensitive so it is never rendered.
        let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
            // Startup validation refuses such a key; a hand-built config
            // must still fail typed instead of panicking here.
            .map_err(|_| ())?;
        value.set_sensitive(true);
        forwarded.insert(AUTHORIZATION, value);
    }
    Ok(forwarded)
}

/// The backend's headers as the client receives them: everything except
/// the hop-by-hop fields, `Set-Cookie` and every `Access-Control-*` field.
/// A local server's `Access-Control-Allow-Origin: *` would otherwise undo
/// the `Origin` rule.
// Governing: SPEC-0005 REQ "Shared HTTP Transport"
fn response_headers(headers: &HeaderMap) -> HeaderMap {
    let named_by_connection = connection_options(headers);
    let mut forwarded = HeaderMap::new();
    for (name, value) in headers {
        if name == CONNECTION
            || name == SET_COOKIE
            || name.as_str().starts_with("access-control-")
            || HOP_BY_HOP.contains(name)
            || named_by_connection.iter().any(|named| named == name)
        {
            continue;
        }
        forwarded.append(name.clone(), value.clone());
    }
    forwarded
}

/// The fields a `Connection` header names as connection options, which
/// are hop-by-hop too.
fn connection_options(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|token| HeaderName::from_bytes(token.trim().as_bytes()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Model, Secret};
    use serde::Deserialize;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::Instant;

    /// How long a test waits for the listener or a connection event.
    /// Generous, since CI shares its cores.
    const TIMEOUT: Duration = Duration::from_secs(30);

    fn backend(url: String) -> Backend {
        Backend {
            name: "test-backend".to_string(),
            url,
            api_key: None,
            models: vec![Model {
                name: "m".to_string(),
                upstream: None,
                context_length: None,
            }],
        }
    }

    fn client() -> UpstreamClient {
        UpstreamClient::new(&Routing::default()).expect("client builds")
    }

    /// Reads one request head from the socket: the request line and the
    /// headers, lowercased names kept as sent.
    fn read_head(stream: &mut TcpStream) -> Vec<String> {
        stream
            .set_read_timeout(Some(TIMEOUT))
            .expect("read timeout sets");
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let read = stream.read(&mut byte).expect("head reads");
            assert_eq!(read, 1, "connection closed before the head ended");
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8(buf)
            .expect("head is UTF-8")
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn header_value<'a>(head: &'a [String], name: &str) -> Option<&'a str> {
        head.iter()
            .find(|line| line.to_ascii_lowercase().starts_with(&format!("{name}:")))
            .map(|line| line.split_once(':').expect("header has a colon").1.trim())
    }

    /// A listener that answers one request with `response` after reading
    /// its head and `content_length` body bytes, then reports the head.
    fn serve_once(response: &'static str) -> (String, Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let head = read_head(&mut stream);
            let length: usize = header_value(&head, "content-length")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).expect("body reads");
            stream
                .write_all(response.as_bytes())
                .expect("response writes");
            stream.flush().expect("flush");
            tx.send(head).expect("head reported");
            // Hold the socket open briefly so the client can read the body.
            thread::sleep(Duration::from_millis(100));
        });
        (url, rx)
    }

    fn post(client: &UpstreamClient, backend: &Backend, headers: HeaderMap) -> UpstreamResponse {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(client.send(
                backend,
                Method::POST,
                "/chat/completions",
                &headers,
                b"{}".to_vec(),
            ))
            .expect("request succeeds")
    }

    #[test]
    fn client_credentials_stay_and_unknown_headers_pass() {
        let (url, rx) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer client-token".parse().unwrap());
        headers.insert("cookie", "session=abc".parse().unwrap());
        headers.insert("origin", "https://example.com".parse().unwrap());
        headers.insert("x-session-id", "s1".parse().unwrap());
        headers.insert("x-vendor-knob", "kept".parse().unwrap());
        let response = post(&client(), &backend(url), headers);
        assert_eq!(response.status(), StatusCode::OK);
        let head = rx.recv_timeout(TIMEOUT).expect("head arrives");
        assert!(header_value(&head, "authorization").is_none(), "{head:?}");
        assert!(header_value(&head, "cookie").is_none(), "{head:?}");
        assert!(header_value(&head, "origin").is_none(), "{head:?}");
        assert_eq!(header_value(&head, "x-session-id"), Some("s1"));
        assert_eq!(header_value(&head, "x-vendor-knob"), Some("kept"));
    }

    #[test]
    fn api_key_replaces_the_client_token() {
        let (url, rx) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let mut target = backend(url);
        target.api_key = Some(
            Secret::deserialize(
                serde::de::value::StrDeserializer::<serde::de::value::Error>::new("backend-key"),
            )
            .expect("secret"),
        );
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer client-token".parse().unwrap());
        post(&client(), &target, headers);
        let head = rx.recv_timeout(TIMEOUT).expect("head arrives");
        assert_eq!(
            header_value(&head, "authorization"),
            Some("Bearer backend-key")
        );
    }

    #[test]
    fn connection_fields_are_not_forwarded() {
        let (url, rx) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let mut headers = HeaderMap::new();
        headers.insert("connection", "keep-alive, x-hop".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert("x-hop", "drop-me".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        post(&client(), &backend(url), headers);
        let head = rx.recv_timeout(TIMEOUT).expect("head arrives");
        assert!(header_value(&head, "keep-alive").is_none(), "{head:?}");
        assert!(header_value(&head, "x-hop").is_none(), "{head:?}");
        assert!(
            header_value(&head, "transfer-encoding").is_none(),
            "{head:?}"
        );
        assert!(
            head.iter()
                .all(|line| !line.to_ascii_lowercase().starts_with("connection:")),
            "{head:?}"
        );
    }

    #[test]
    fn backend_cors_and_cookies_are_dropped() {
        let (url, _rx) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nAccess-Control-Allow-Origin: *\r\n\
             Set-Cookie: a=b\r\nX-Backend: kept\r\nConnection: close\r\n\r\nok",
        );
        let response = post(&client(), &backend(url), HeaderMap::new());
        let headers = response.headers();
        assert!(!headers.contains_key("access-control-allow-origin"));
        assert!(!headers.contains_key("set-cookie"));
        assert!(!headers.contains_key("connection"));
        assert_eq!(headers.get("x-backend").unwrap(), "kept");
    }

    #[test]
    fn redirect_comes_back_unfollowed() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                read_head(&mut stream);
                stream
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\n\r\n",
                    )
                    .expect("response writes");
                thread::sleep(Duration::from_millis(200));
            }
        });
        let response = post(&client(), &backend(url), HeaderMap::new());
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers().get("location").unwrap(), "/elsewhere");
        thread::sleep(Duration::from_millis(300));
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_the_stream_closes_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            read_head(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .expect("head writes");
            // Keep generating until the connection closes, like a local
            // model server mid-generation.
            let closed = loop {
                if stream.write_all(b"4\r\ndata\r\n").is_err() {
                    break true;
                }
                thread::sleep(Duration::from_millis(20));
            };
            tx.send(closed).expect("close reported");
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        // The client must stay alive: dropping it would close the pool's
        // idle sockets and mask what is being tested, that dropping the
        // response alone ends this request. It is built inside the runtime
        // so its connection tasks belong to it.
        let client = runtime.block_on(async { client() });
        let mut response = runtime
            .block_on(client.send(
                &backend(url),
                Method::POST,
                "/chat/completions",
                &HeaderMap::new(),
                b"{}".to_vec(),
            ))
            .expect("request succeeds");
        let first = runtime
            .block_on(response.chunk())
            .expect("chunk reads")
            .expect("body has a chunk");
        assert_eq!(first, b"data");
        drop(response);
        // The connection driver is a runtime task; on a current-thread
        // runtime it only runs while the runtime is polled. Yield so it
        // can act on the dropped body and close the socket.
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(100)).await });
        assert!(rx.recv_timeout(TIMEOUT).expect("close observed"));
        drop(client);
    }

    #[test]
    fn http1_is_used_to_an_http_backend() {
        let (url, rx) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let response = post(&client(), &backend(url), HeaderMap::new());
        assert_eq!(response.status(), StatusCode::OK);
        let head = rx.recv_timeout(TIMEOUT).expect("head arrives");
        assert!(head[0].ends_with("HTTP/1.1"), "{head:?}");
    }

    #[test]
    fn chunks_pass_through_without_decompression() {
        // A body claimed to be gzip but holding plain bytes: a client that
        // decompressed would fail or change it.
        let (url, _rx) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Encoding: gzip\r\n\r\nplain",
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut response = runtime
            .block_on(client().send(
                &backend(url),
                Method::GET,
                "/v1/models",
                &HeaderMap::new(),
                Vec::new(),
            ))
            .expect("request succeeds");
        let mut body = Vec::new();
        while let Some(chunk) = runtime.block_on(response.chunk()).expect("chunk reads") {
            body.extend_from_slice(&chunk);
        }
        assert_eq!(body, b"plain");
        assert_eq!(response.headers().get("content-encoding").unwrap(), "gzip");
    }

    #[test]
    fn connect_failure_names_the_backend() {
        // Bind then drop: the port is almost certainly closed.
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        drop(listener);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(client().send(
                &backend(url),
                Method::GET,
                "/",
                &HeaderMap::new(),
                Vec::new(),
            ))
            .expect_err("closed port fails");
        assert!(matches!(err, UpstreamError::ConnectFailed { .. }), "{err}");
        assert_eq!(err.backend(), "test-backend");
        assert!(err.to_string().contains("test-backend"), "{err}");
    }

    #[test]
    fn connect_timeout_bounds_only_the_connection() {
        // A listener that accepts but never reads: the TCP connect
        // succeeds, so the request must wait past the connect bound for
        // its status. Nothing here may fail at one second; the attempt
        // timeout that would end it belongs to the proxy (#23).
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = accepted.clone();
        thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            // Hold the connection open without answering.
            thread::sleep(Duration::from_secs(3));
        });
        let routing = Routing {
            connect_timeout_seconds: 1,
            ..Routing::default()
        };
        let client = UpstreamClient::new(&routing).expect("client builds");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let start = Instant::now();
        let target = backend(url);
        let headers = HeaderMap::new();
        let send = client.send(&target, Method::GET, "/", &headers, Vec::new());
        let timed_out = runtime.block_on(async {
            tokio::select! {
                result = send => panic!("the connect timeout must not end a connected request: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(2500)) => true,
            }
        });
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst));
        assert!(start.elapsed() >= Duration::from_millis(2400));
        assert!(timed_out);
    }

    #[test]
    fn body_read_failure_names_the_backend() {
        // Promise 100 bytes, send 4, then close: the body read breaks.
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            read_head(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabcd")
                .expect("partial body writes");
            stream.flush().expect("flush");
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut response = runtime
            .block_on(client().send(
                &backend(url),
                Method::GET,
                "/v1/models",
                &HeaderMap::new(),
                Vec::new(),
            ))
            .expect("head arrives");
        let mut failure = None;
        loop {
            match runtime.block_on(response.chunk()) {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
        let err = failure.expect("a truncated body fails the read");
        assert!(matches!(err, UpstreamError::BodyReadFailed { .. }), "{err}");
        assert_eq!(err.backend(), "test-backend");
    }

    #[test]
    fn debug_never_renders_the_url_or_its_query_credential() {
        // The URL carries a query credential; the listener closes without
        // answering so the send fails and the error holds the reqwest cause.
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            drop(stream);
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(client().send(
                &backend(url),
                Method::GET,
                "/v1/models?key=sekret",
                &HeaderMap::new(),
                Vec::new(),
            ))
            .expect_err("a closed connection fails");
        let debug = format!("{err:?}");
        assert!(!debug.contains("sekret"), "{debug}");
        assert!(!debug.contains("http://"), "{debug}");
        assert!(debug.contains("test-backend"), "{debug}");
        // A reporter that walks the cause chain prints each source, so the
        // reqwest cause must not carry the URL either.
        let mut cause = std::error::Error::source(&err);
        let mut causes = 0;
        while let Some(source) = cause {
            let rendered = format!("{source} {source:?}");
            assert!(!rendered.contains("sekret"), "{rendered}");
            assert!(!rendered.contains("http://"), "{rendered}");
            cause = source.source();
            causes += 1;
        }
        assert!(causes >= 1, "the reqwest cause is kept as the source");
    }

    #[test]
    fn response_debug_prints_status_and_backend_only() {
        let (url, _rx) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Secret-Header: sekrit\r\n\r\nok");
        let response = post(&client(), &backend(url), HeaderMap::new());
        let debug = format!("{response:?}");
        assert!(debug.contains("200"), "{debug}");
        assert!(debug.contains("test-backend"), "{debug}");
        assert!(!debug.contains("sekrit"), "{debug}");
        assert!(!debug.contains("x-secret-header"), "{debug}");
        assert!(!debug.contains("http://"), "{debug}");
    }

    #[test]
    fn an_unsendable_api_key_fails_typed_instead_of_panicking() {
        let mut target = backend("http://127.0.0.1:1".to_string());
        target.api_key = Some(
            Secret::deserialize(
                serde::de::value::StrDeserializer::<serde::de::value::Error>::new("bad\nkey"),
            )
            .expect("secret"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(client().send(&target, Method::GET, "/", &HeaderMap::new(), Vec::new()))
            .expect_err("an invalid header value fails");
        assert!(matches!(err, UpstreamError::InvalidApiKey { .. }), "{err}");
        assert_eq!(err.backend(), "test-backend");
    }

    #[test]
    fn connect_timeout_to_a_non_routable_address_is_connect_timed_out() {
        // A non-routable address: the SYN goes unanswered, so the connect
        // bound must end the attempt. Sandboxes with no route to it fail
        // fast instead; there only a connect variant can be asserted. A
        // sandbox whose egress is a transparent proxy that answers every
        // connection has no route failure at all: the connect succeeds and
        // the proxy's answer arrives, so there only the attempt not timing
        // out holds.
        let routing = Routing {
            connect_timeout_seconds: 1,
            ..Routing::default()
        };
        let client = UpstreamClient::new(&routing).expect("client builds");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let start = Instant::now();
        let outcome = runtime.block_on(client.send(
            &backend("http://10.255.255.1:81".to_string()),
            Method::GET,
            "/",
            &HeaderMap::new(),
            Vec::new(),
        ));
        match outcome {
            Err(err) => {
                if start.elapsed() >= Duration::from_millis(900) {
                    assert!(
                        matches!(err, UpstreamError::ConnectTimedOut { .. }),
                        "{err}"
                    );
                } else {
                    // No route to the address in this sandbox: it failed before the
                    // timeout could fire, so only the connect classification holds.
                    eprintln!("no route to 10.255.255.1 here; asserting a connect variant only");
                    assert!(
                        matches!(
                            err,
                            UpstreamError::ConnectFailed { .. }
                                | UpstreamError::ConnectTimedOut { .. }
                        ),
                        "{err}"
                    );
                }
                assert_eq!(err.backend(), "test-backend");
            }
            Ok(response) => {
                // The egress proxy in front of this sandbox answered the
                // connect, so the attempt completed inside the connect
                // bound and no timeout fired.
                eprintln!("egress proxy answered here; the connect did not time out");
                assert!(
                    start.elapsed() < Duration::from_secs(routing.connect_timeout_seconds),
                    "the attempt finished outside the connect bound: {:?}",
                    start.elapsed()
                );
                let debug = format!("{response:?}");
                assert!(debug.contains("test-backend"), "{debug}");
            }
        }
    }

    #[test]
    fn base_path_is_kept_when_joining() {
        assert_eq!(
            join_url("http://h:8001/v1", "/chat/completions"),
            "http://h:8001/v1/chat/completions"
        );
        assert_eq!(
            join_url("http://h:8001/v1/", "chat"),
            "http://h:8001/v1/chat"
        );
        assert_eq!(join_url("http://h:8001", ""), "http://h:8001");
    }
}
