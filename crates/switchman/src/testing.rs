// Scripted local backends and the proxy test harness
//
// A scripted backend is a real listener on port 0 that takes the next
// action from a queue for every connection it accepts: refuse the
// connection, read the request and hold it open without an answer, read it
// and reset, or answer with a chosen status, headers and chunks, each after
// its own delay, and then close, reset or hold the line. Every request it
// read is kept, headers and body, so a test can check what a backend was
// sent and that another was never contacted.
//
// The harness starts the real listener on port 0 with a registry, the
// transport's controls and the real proxy handler over a configuration the
// test fills in, and asserts after the test that every reservation was
// released.
//
// @joestump 12/29/2026 - Added for issue #23, where #27 can reuse it.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

use crate::{
    adapters::{ProtocolAdapter, Registry},
    config::{Backend, Config, Model},
    proxy::Proxy,
    state::Shared,
    transport,
};

/// How long a test waits for something it polls for.
pub const WAIT: Duration = Duration::from_secs(10);

/// A request a scripted backend read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub method: String,
    pub path: String,
    /// Header names lowercased, values as sent, in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Seen {
    /// Every value of one header, by lowercased name.
    pub fn header(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

/// How a reply ends once its chunks are out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The last chunk is written and the connection closes cleanly.
    Close,
    /// The connection is reset without the last chunk.
    Reset,
    /// The connection stays open, unspeaking, until the peer goes away.
    #[allow(dead_code)]
    HoldOpen,
}

/// One scripted answer, `Transfer-Encoding: chunked`.
#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Each chunk and the delay before it.
    pub chunks: Vec<(Duration, Vec<u8>)>,
    pub end: End,
    /// How long to wait after the last chunk before ending the reply.
    pub pause: Duration,
}

impl Reply {
    /// A reply of whole body sent at once, closed cleanly.
    pub fn new(status: u16, body: &[u8]) -> Self {
        Self {
            status,
            headers: Vec::new(),
            chunks: vec![(Duration::ZERO, body.to_vec())],
            end: End::Close,
            pause: Duration::ZERO,
        }
    }

    /// A reply of SSE frames sent one after another, closed cleanly.
    pub fn stream(frames: &[&[u8]]) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks: frames
                .iter()
                .map(|f| (Duration::ZERO, f.to_vec()))
                .collect(),
            end: End::Close,
            pause: Duration::ZERO,
        }
    }

    /// The frames delivered as one chunk, closed cleanly. Use when several
    /// frames must share a single read, so the splitter gives them back
    /// from one `push` and the ones after the commit ride along with it.
    pub fn stream_in_one_chunk(frames: &[&[u8]]) -> Self {
        let mut body = Vec::new();
        for frame in frames {
            body.extend_from_slice(frame);
        }
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks: vec![(Duration::ZERO, body)],
            end: End::Close,
            pause: Duration::ZERO,
        }
    }

    pub fn with(self, name: &str, value: &str) -> Self {
        Self {
            headers: self
                .headers
                .into_iter()
                .chain([(name.to_owned(), value.to_owned())])
                .collect(),
            ..self
        }
    }

    pub fn ending(self, end: End) -> Self {
        Self { end, ..self }
    }

    /// Waits `pause` after the last chunk before ending the reply, so the
    /// peer has read every chunk before a reset can discard what it has
    /// not read yet.
    pub fn then_after(self, pause: Duration) -> Self {
        Self { pause, ..self }
    }
}

/// What a scripted backend does with the next connection.
#[derive(Clone, Debug)]
pub enum Action {
    /// The connection is closed before the request is read.
    #[allow(dead_code)]
    Refuse,
    /// The request is read, recorded, and the connection held open until
    /// the peer goes away.
    HoldOpen,
    /// The request is read, recorded, and the connection reset.
    Reset,
    /// The request is read, recorded and answered.
    Reply(Reply),
}

/// One scripted backend.
pub struct BackendServer {
    pub name: String,
    pub address: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    open: Arc<AtomicUsize>,
    stop: Option<oneshot::Sender<()>>,
}

impl BackendServer {
    /// Starts a backend that takes `actions` in order and repeats the last
    /// one for every connection after them.
    pub async fn start(name: &str, actions: Vec<Action>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(actions)));
        let open = Arc::new(AtomicUsize::new(0));
        let (stop, mut stopped) = oneshot::channel::<()>();
        let task_seen = Arc::clone(&seen);
        let task_queue = Arc::clone(&queue);
        let task_open = Arc::clone(&open);
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(error) => {
                            tracing::debug!(%error, "scripted backend accept failed");
                            continue;
                        }
                    },
                };
                // The last action is kept for every connection after the
                // script, so a test can send more requests than it wrote.
                let action = {
                    let mut queue = task_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let action = queue.pop_front().unwrap_or(Action::Reset);
                    if queue.is_empty() {
                        queue.push_back(action.clone());
                    }
                    action
                };
                let seen = Arc::clone(&task_seen);
                let open = Arc::clone(&task_open);
                tokio::spawn(async move {
                    open.fetch_add(1, Ordering::SeqCst);
                    serve_connection(stream, action, seen).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self {
            name: name.to_owned(),
            address,
            seen,
            open,
            stop: Some(stop),
        }
    }

    /// A backend that is not listening: every connection is refused.
    pub async fn refused(name: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let mut server = Self::start(name, Vec::new()).await;
        server.address = address;
        server
    }

    /// The requests read so far.
    pub fn requests(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Connections accepted and not yet closed.
    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Waits until the backend has read `count` requests, or panics.
    pub async fn wait_for_requests(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.requests().len() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} read {} requests, wanted {count}",
                self.name,
                self.requests().len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The backend's `[[backends]]` entry, serving `models` under their own
    /// names, with an optional `api_key`.
    pub fn config(&self, models: &[&str], api_key: Option<&str>) -> Backend {
        Backend {
            name: self.name.clone(),
            url: format!("http://{}", self.address),
            // `Secret` has no constructor on purpose: it is read from configuration,
            // so a test builds one the way figment does.
            api_key: api_key.and_then(|key| {
                serde_json::from_str(&serde_json::to_string(key).unwrap_or_default()).ok()
            }),
            models: models
                .iter()
                .map(|name| Model {
                    name: (*name).to_owned(),
                    upstream: None,
                    context_length: None,
                })
                .collect(),
        }
    }
}

impl Drop for BackendServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// Reads the request head and body, records it, then does what the action
/// says.
async fn serve_connection(mut stream: TcpStream, action: Action, seen: Arc<Mutex<Vec<Seen>>>) {
    if matches!(action, Action::Refuse) {
        return;
    }
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    seen.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(request);
    match action {
        Action::Refuse | Action::Reset => reset(stream),
        Action::HoldOpen => {
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte).await;
        }
        Action::Reply(reply) => write_reply(stream, reply).await,
    }
}

/// Reads one request: the head and as many body bytes as `Content-Length`
/// names. `None` when the head was not complete.
async fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = tokio::time::timeout(WAIT, stream.read(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8(bytes[..head_end].to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let path = first.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = bytes[head_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    Some(Seen {
        method,
        path,
        headers,
        body,
    })
}

/// Closes the connection so the peer sees a reset, not an end of stream.
fn reset(stream: TcpStream) {
    use std::os::fd::AsRawFd;
    // A linger of zero makes the close send RST. Safe: it passes a pointer
    // to a `linger` struct that outlives the call, to a socket we own.
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&linger as *const libc::linger).cast(),
            u32::try_from(std::mem::size_of::<libc::linger>()).unwrap_or(0),
        );
    }
    drop(stream);
}

/// Writes a chunked reply, chunk by chunk, and ends it as told.
async fn write_reply(mut stream: TcpStream, reply: Reply) {
    let mut head = format!("HTTP/1.1 {} x\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("connection: close\r\ntransfer-encoding: chunked\r\n\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for (delay, chunk) in &reply.chunks {
        if !delay.is_zero() {
            tokio::time::sleep(*delay).await;
        }
        if chunk.is_empty() {
            continue;
        }
        let framed = format!("{:x}\r\n", chunk.len());
        let mut out = framed.into_bytes();
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
        if tokio::time::timeout(WAIT, stream.write_all(&out))
            .await
            .is_err()
            || stream.flush().await.is_err()
        {
            return;
        }
    }
    if !reply.pause.is_zero() {
        tokio::time::sleep(reply.pause).await;
    }
    match reply.end {
        End::Close => {
            let _ = stream.write_all(b"0\r\n\r\n").await;
            let _ = stream.shutdown().await;
        }
        End::Reset => reset(stream),
        End::HoldOpen => {
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte).await;
        }
    }
}

/// The switchman under test: the real listener on port 0, the controls and
/// the real proxy over the test's configuration.
pub struct Harness {
    pub address: SocketAddr,
    pub state: Arc<Shared>,
    stop: Option<oneshot::Sender<()>>,
    // @joestump-agent 12/30/2026 - Held for the harness's whole life so no
    //   test can install a tracing dispatcher while a request runs here.
    //   Installing or dropping one rebuilds tracing-core's process-wide
    //   callsite interest cache against that thread's dispatcher, which made
    //   the routing and attempt spans vanish from the traced test at random.
    //   A test must drop a harness before starting another.
    _tracing_lock: MutexGuard<'static, ()>,
}

impl Harness {
    /// Starts switchman with `adapters`, `config` and the scripted
    /// `backends` (whose `[[backends]]` entries the test puts in the
    /// config itself).
    pub async fn start(adapters: Vec<Box<dyn ProtocolAdapter>>, config: Config) -> Self {
        let proxy = Proxy::new(&config).expect("proxy builds");
        let state = Arc::clone(proxy.state());
        let registry = Registry::new(adapters).expect("adapters register");
        let settings = transport::Settings::new(
            config
                .auth
                .token
                .as_ref()
                .map(|token| token.expose().to_owned()),
            config.limits.request_body_bytes,
            config.limits.in_flight,
        );
        let router = crate::server::router(
            &config.metrics.path,
            None,
            transport::routes(&registry, settings, Arc::new(proxy)),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = transport::serve(listener, router, async move {
                let _ = stopped.await;
            })
            .await;
        });
        // Taken last, after the awaits above, so no guard is held across one;
        // the harness serves nothing until the test's first request.
        let tracing_lock = crate::spans::tests::GLOBAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            address,
            state,
            stop: Some(stop),
            _tracing_lock: tracing_lock,
        }
    }

    /// The URL of `path` on the switchman under test.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Posts `body` with `headers`, over HTTP/1.1.
    pub async fn post(
        &self,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> reqwest::Response {
        let mut request = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client")
            .post(self.url(path))
            .body(body.to_owned());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.expect("sent")
    }

    /// Asserts every backend's in-flight count is back to zero.
    pub fn assert_all_released(&self) {
        let counts = self.state.in_flight();
        assert!(
            counts.iter().all(|count| *count == 0),
            "reservations still held: {counts:?}"
        );
    }

    /// Waits until every backend's in-flight count is zero, then asserts it.
    pub async fn released(&self) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.state.in_flight().iter().any(|count| *count != 0) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "reservations still held: {:?}",
                self.state.in_flight()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.assert_all_released();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// A configuration with the given backends and router, nothing else.
pub fn config(backends: Vec<Backend>, router: &str) -> Config {
    let mut config = Config::with_defaults();
    config.backends = backends;
    config.routing.router = router.to_owned();
    config
}
