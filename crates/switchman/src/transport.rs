// The client side of the shared HTTP transport
//
// One place where a client's request is checked before any adapter sees it:
// the listener, which speaks HTTP/1.1 and HTTP/2 with prior knowledge on one
// port, and the controls on every route an adapter declares, in this order:
// the bearer token, the `Origin` rule, the global in-flight cap and the body
// size limit. A request that passes is handed to the adapter with its body
// bytes. Error bodies are written by the adapter that owns the route, in its
// own protocol's format, so no control has a format of its own.
//
// The in-flight slot is held by the response body, not by the handler: it is
// released when the body ends or when it is dropped, which is what a client
// disconnect does to a stream in progress.
//
// @joestump 12/29/2026 - Added for issue #20: the controls, the accept loop
//   from the house serving pattern (header timeout, drain deadline), the
//   and the security headers. Until #23 a request that passed them was
//   answered `501 proxy_not_built`.
// @joestump 12/29/2026 - `Accepted` carries the client's headers, which the
//   proxy handler (#23) forwards to the backend by exclusion, and the
//   `501 proxy_not_built` answer is gone with it.
// @review-agent 12/30/2026 - `bears_token` refuses an empty configured
//   token instead of comparing two empty strings and accepting `Bearer `.
//   `routes` mounts each path once, because two adapters sharing a path
//   between two methods panicked axum at startup.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::any,
};
use http_body::Frame;
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore};

use crate::adapters::{Method, ProtocolAdapter, Registry, Route, SwitchmanError};

/// How long a client may take to send its request headers. Also bounds an
/// idle keep-alive connection.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long open connections get to finish after the stop signal. Docker
/// kills a container 10 s after asking it to stop.
const DRAIN: Duration = Duration::from_secs(8);

/// What a request that passed the controls carries to the proxy.
pub struct Accepted {
    pub route: Route,
    /// What the adapter read from the body: the content-free view and the
    /// bytes for the classifiers and the backend.
    pub request: crate::adapters::Request,
    pub adapter: Arc<dyn ProtocolAdapter>,
    /// The client's headers, which the shared upstream client forwards by
    /// exclusion.
    pub headers: HeaderMap,
}

/// What receives a request once the controls have passed. The transport
/// owns HTTP; this owns everything from the first upstream attempt on.
pub trait Dispatch: Send + Sync + 'static {
    fn dispatch(&self, accepted: Accepted) -> Pin<Box<dyn Future<Output = Response> + Send>>;
}

/// The token and the two limits, as the controls read them.
#[derive(Clone)]
pub struct Settings {
    /// `auth.token`. Unset, no request is asked for one.
    pub token: Option<String>,
    /// `limits.request_body_bytes`.
    pub request_body_bytes: u64,
    /// `limits.in_flight`, as the slots themselves.
    pub in_flight: Arc<Semaphore>,
}

impl Settings {
    pub fn new(token: Option<String>, request_body_bytes: u64, in_flight: u32) -> Self {
        Self {
            token,
            request_body_bytes,
            in_flight: Arc::new(Semaphore::new(in_flight as usize)),
        }
    }
}

/// The route a request was matched to, left in the request's extensions by
/// the controls for the handler.
#[derive(Clone)]
struct Matched {
    route: Route,
    adapter: Arc<dyn ProtocolAdapter>,
}

#[derive(Clone)]
struct ControlState {
    settings: Settings,
    dispatch: Arc<dyn Dispatch>,
    /// Every declared route, by method and path, with its adapter.
    declared: HashMap<(Method, String), Matched>,
}

/// The routes the registered adapters declare, behind the controls. The
/// caller merges it with its public routes. A method or path no adapter
/// declares is not mounted here and falls to the caller's `404`.
// Governing: ADR-0008, SPEC-0005 REQ "Shared HTTP Transport"
pub fn routes(registry: &Registry, settings: Settings, dispatch: Arc<dyn Dispatch>) -> Router {
    let mut router = Router::new();
    // One mount per path. `any` covers every method, and `controls` is what
    // refuses a method no adapter declares on that path; a second
    // `route(path, any(..))` for the same path panics in axum ("Cannot merge
    // two `MethodRouter`s that both have a fallback"), which the registry
    // happily allows: two adapters sharing a path between a `POST` and a
    // `PUT` declare two different routes.
    let mut mounted: HashSet<&str> = HashSet::new();
    for adapter in registry.adapters() {
        for route in adapter.routes() {
            if mounted.insert(route.path) {
                router = router.route(route.path, any(deliver));
            }
        }
    }
    let state = ControlState::new(registry, settings, dispatch);
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            controls,
        ))
        .with_state(state)
}

/// The controls, in order: token, `Origin`, then the handler takes the
/// in-flight slot and reads the body. Each runs before the next and none
/// reads the body.
// Governing: SPEC-0005 REQ "Shared HTTP Transport"
async fn controls(State(state): State<ControlState>, mut request: Request, next: Next) -> Response {
    let Some(matched) = key_of(&request).and_then(|key| state.declared.get(&key).cloned()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Governing: SPEC-0001 REQ "Authentication"
    if let Some(token) = &state.settings.token
        && !bears_token(request.headers(), token)
    {
        return refused(
            &matched,
            SwitchmanError::new(401, "unauthorized", "missing or invalid bearer token"),
            &[(header::WWW_AUTHENTICATE, "Bearer")],
        );
    }
    // Governing: SPEC-0005 REQ "Shared HTTP Transport"; SPEC-0001 REQ "CSRF Protection"
    //
    // No origin is allowed by default: a web page can post to a loopback
    // proxy, and a tool call is what it could start. The exception for a
    // route whose backend forwards authorization is #31.
    if request.headers().contains_key(header::ORIGIN) {
        return refused(
            &matched,
            SwitchmanError::new(
                403,
                "origin_not_allowed",
                "requests from a web page are refused",
            ),
            &[],
        );
    }
    request.extensions_mut().insert(matched);
    next.run(request).await
}

impl ControlState {
    fn new(registry: &Registry, settings: Settings, dispatch: Arc<dyn Dispatch>) -> Self {
        let mut declared = HashMap::new();
        for adapter in registry.adapters() {
            for route in adapter.routes() {
                let matched = Matched {
                    route,
                    adapter: registry
                        .get(route.method, route.path)
                        .expect("a declared route has its adapter"),
                };
                declared.insert((route.method, route.path.to_string()), matched);
            }
        }
        Self {
            settings,
            dispatch,
            declared,
        }
    }
}

/// The request's method and path, as the registry spells them, or `None`
/// for a method no route declares.
fn key_of(request: &Request) -> Option<(Method, String)> {
    let method = match *request.method() {
        axum::http::Method::GET => Method::Get,
        axum::http::Method::POST => Method::Post,
        axum::http::Method::PUT => Method::Put,
        axum::http::Method::PATCH => Method::Patch,
        axum::http::Method::DELETE => Method::Delete,
        _ => return None,
    };
    Some((method, request.uri().path().to_string()))
}

/// Takes the in-flight slot, reads the body within the limit, hands both to
/// the adapter and then to the dispatch. The slot travels in the response
/// body, so it is held until the body ends or is dropped.
// Governing: SPEC-0001 REQ "Rate Limiting"; SPEC-0005 REQ "Request Body Size Limit"
async fn deliver(State(state): State<ControlState>, request: Request) -> Response {
    let Some(matched) = request.extensions().get::<Matched>().cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (parts, body) = request.into_parts();
    let Ok(permit) = Arc::clone(&state.settings.in_flight).try_acquire_owned() else {
        return refused(
            &matched,
            SwitchmanError::new(503, "overloaded", "too many requests in flight"),
            &[(header::RETRY_AFTER, "1")],
        );
    };
    // The limit and not a byte more: the reader stops there and says so.
    let max = usize::try_from(state.settings.request_body_bytes).unwrap_or(usize::MAX);
    let bytes = match to_bytes(body, max).await {
        Ok(bytes) => bytes,
        Err(err) if too_large(&err) => {
            drop(permit);
            return refused(
                &matched,
                SwitchmanError::new(413, "request_too_large", "request body exceeds the limit"),
                &[],
            );
        }
        Err(_) => {
            drop(permit);
            return refused(
                &matched,
                SwitchmanError::new(400, "bad_request", "request body could not be read"),
                &[],
            );
        }
    };
    let read = matched.adapter.read_request(&matched.route, &bytes);
    let request = match read {
        Ok(request) => request,
        Err(error) => {
            drop(permit);
            return refused(&matched, error, &[]);
        }
    };
    let response = state.dispatch.dispatch(Accepted {
        route: matched.route,
        request,
        adapter: Arc::clone(&matched.adapter),
        headers: parts.headers,
    });
    let response = response.await;
    let (parts, body) = response.into_parts();
    let held = HeldBody {
        inner: Body::new(body),
        permit: Some(permit),
    };
    Response::from_parts(parts, Body::new(held))
}

/// An error written by the route's adapter, with the status and the extra
/// headers the shell adds.
fn refused(
    matched: &Matched,
    error: SwitchmanError,
    extra: &[(header::HeaderName, &str)],
) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    let body = matched.adapter.write_error(&error);
    let mut response = (status, [(header::CONTENT_TYPE, "application/json")], body).into_response();
    for (name, value) in extra {
        if let Ok(value) = HeaderValue::from_str(value) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// Whether the request presents the token as `Authorization: Bearer <token>`.
/// The comparison runs in constant time, so the time taken says nothing
/// about how much of a wrong token was right. Nothing here is logged.
// Governing: SPEC-0001 REQ "Authentication"
fn bears_token(headers: &HeaderMap, token: &str) -> bool {
    // An empty configured token authenticates nobody: `Bearer ` presents no
    // credential, and comparing two empty strings would accept it. Config
    // reads an empty token as unset, so this is the second barrier.
    if token.is_empty() {
        return false;
    }
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some((scheme, presented)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("Bearer")
        && bool::from(presented.as_bytes().ct_eq(token.as_bytes()))
}

/// Whether a body read failed because the body was over the limit.
fn too_large(err: &axum::Error) -> bool {
    std::error::Error::source(err).is_some_and(|source| {
        let _ = source;
        source.is::<http_body_util::LengthLimitError>()
    })
}

/// A response body that holds the request's in-flight slot until it ends.
struct HeldBody {
    inner: Body,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl http_body::Body for HeldBody {
    type Data = <Body as http_body::Body>::Data;
    type Error = <Body as http_body::Body>::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match polled {
            Poll::Ready(None) | Poll::Ready(Some(Err(_))) => this.permit = None,
            _ => {}
        }
        polled
    }
}

/// Applies the four security headers, on every response the listener
/// writes, including errors and streams.
// Governing: SPEC-0001 REQ "Security Headers"
fn apply_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// The middleware form of the security headers.
pub async fn security_headers_middleware(request: Request, next: Next) -> Response {
    apply_security_headers(next.run(request).await)
}

/// Listens until `signal` resolves, then stops accepting and gives open
/// connections `DRAIN` to finish. Speaks HTTP/1.1 and HTTP/2 with prior
/// knowledge on the one port, with the same behaviour.
// Governing: SPEC-0005 REQ "Shared HTTP Transport"
pub async fn serve(
    listener: TcpListener,
    router: Router,
    signal: impl Future<Output = ()>,
) -> io::Result<()> {
    use hyper_util::{
        rt::{TokioExecutor, TokioIo, TokioTimer},
        server::{conn::auto, graceful::GracefulShutdown},
        service::TowerToHyperService,
    };

    let service = TowerToHyperService::new(router);
    let mut http = auto::Builder::new(TokioExecutor::new());
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    let open = GracefulShutdown::new();
    let mut signal = std::pin::pin!(signal);
    loop {
        let stream = tokio::select! {
            () = &mut signal => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // Usually out of file descriptors. Let some close.
                    tracing::warn!(%error, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let connection = http
            .serve_connection(TokioIo::new(stream), service.clone())
            .into_owned();
        let connection = open.watch(connection);
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(%error, "connection ended");
            }
        });
    }
    drop(listener);
    if tokio::time::timeout(DRAIN, open.shutdown()).await.is_err() {
        tracing::warn!("connections still open at the drain deadline");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use axum::{
        body::Body,
        http::{Version, header},
        response::Response,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, oneshot},
    };

    use super::*;
    use crate::adapters::testing::Echo;
    use crate::adapters::{Registry, RequestView};

    const TOKEN: &str = "a-token-of-32-characters-or-so";
    /// A request the echo adapter reads.
    const ECHO: &str = r#"{"target":"echo-small","messages":[{"role":"user","text":"hi"}]}"#;

    /// What the test dispatch has seen, and the frames its next streamed
    /// answer carries.
    #[derive(Default)]
    struct Seen {
        requests: Mutex<Vec<(Route, RequestView)>>,
        chunks: Mutex<Option<mpsc::Receiver<Result<axum::body::Bytes, io::Error>>>>,
    }

    impl Seen {
        fn requests(&self) -> Vec<(Route, RequestView)> {
            self.requests.lock().unwrap().clone()
        }

        fn stream_from(&self, frames: mpsc::Receiver<Result<axum::body::Bytes, io::Error>>) {
            *self.chunks.lock().unwrap() = Some(frames);
        }
    }

    /// Answers with the request's own bytes, or with the stream `seen` was
    /// given when the request asks for one. The handler returns as soon as
    /// the stream is open, like a proxy handler would.
    struct TestDispatch {
        seen: Arc<Seen>,
    }

    impl Dispatch for TestDispatch {
        fn dispatch(&self, accepted: Accepted) -> Pin<Box<dyn Future<Output = Response> + Send>> {
            let seen = Arc::clone(&self.seen);
            Box::pin(async move {
                seen.requests
                    .lock()
                    .unwrap()
                    .push((accepted.route, accepted.request.view.clone()));
                if accepted.request.view.stream {
                    let chunks = seen.chunks.lock().unwrap().take();
                    return match chunks {
                        Some(chunks) => Response::builder()
                            .status(200)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from_stream(
                                tokio_stream::wrappers::ReceiverStream::new(chunks),
                            ))
                            .unwrap(),
                        None => StatusCode::NO_CONTENT.into_response(),
                    };
                }
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    accepted.request.content,
                )
                    .into_response()
            })
        }
    }

    /// A running server: its address, what the dispatch has seen, and the
    /// stop handle.
    struct Running {
        address: SocketAddr,
        seen: Arc<Seen>,
        stop: Option<oneshot::Sender<()>>,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
        }
    }

    /// Starts the echo adapter on port 0 with `token` and the limits.
    async fn start(token: Option<&str>, request_body_bytes: u64, in_flight: u32) -> Running {
        let seen = Arc::new(Seen::default());
        let registry = Registry::new(vec![Box::new(Echo::new())]).unwrap();
        let settings = Settings::new(token.map(str::to_owned), request_body_bytes, in_flight);
        let adapter_routes = routes(
            &registry,
            settings,
            Arc::new(TestDispatch { seen: seen.clone() }),
        );
        let router = crate::server::router("/metrics", None, adapter_routes);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            serve(listener, router, async move {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
        Running {
            address,
            seen,
            stop: Some(stop),
        }
    }

    /// A client that speaks HTTP/1.1.
    fn http1() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    /// A client that starts with HTTP/2 ("prior knowledge").
    fn http2() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .http2_prior_knowledge()
            .build()
            .unwrap()
    }

    fn url(address: &SocketAddr, path: &str) -> String {
        format!("http://{address}{path}")
    }

    /// Posts `body` to `/echo`, with the token unless `None`.
    async fn post(address: &SocketAddr, token: Option<&str>, body: &str) -> reqwest::Response {
        post_with(http1(), address, token, body, &[]).await
    }

    async fn post_with(
        client: reqwest::Client,
        address: &SocketAddr,
        token: Option<&str>,
        body: &str,
        extra: &[(&str, &str)],
    ) -> reqwest::Response {
        let mut request = client.post(url(address, "/echo")).body(body.to_owned());
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }

    /// The status and the body as text.
    async fn status_and_text(response: reqwest::Response) -> (u16, String) {
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, text)
    }

    fn assert_security_headers(response: &reqwest::Response) {
        for (name, value) in [
            ("content-security-policy", "default-src 'none'"),
            ("x-frame-options", "DENY"),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
        ] {
            assert_eq!(
                response.headers().get(name).and_then(|v| v.to_str().ok()),
                Some(value),
                "{name}: {:?}",
                response.headers()
            );
        }
    }

    #[tokio::test]
    async fn a_request_without_the_token_is_refused_before_the_body() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        // Headers that promise 100 bytes, then only a few of them, and the
        // rest withheld: the 401 must arrive without them.
        stream
            .write_all(
                b"POST /echo HTTP/1.1\r\nHost: switchman\r\nContent-Type: application/json\r\n\
                  Content-Length: 100\r\n\r\n{\"target\"",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        let read = async {
            let mut buf = [0u8; 2048];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                response.extend_from_slice(&buf[..n]);
                if response.ends_with(b"}") {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("401 without the rest of the body");
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        assert!(response.contains("www-authenticate: Bearer"), "{response}");
        assert!(response.contains("unauthorized"), "{response}");
        assert!(!response.contains(TOKEN), "{response}");
        assert!(
            server.seen.requests().is_empty(),
            "the adapter was not reached"
        );
    }

    #[tokio::test]
    async fn a_request_with_a_wrong_token_is_refused() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let (status, text) =
            status_and_text(post(&server.address, Some("wrong-token"), ECHO).await).await;
        assert_eq!(status, 401, "{text}");
        assert!(
            text.contains("unauthorized") && text.contains("echo-error"),
            "{text}"
        );
        let (status, text) = status_and_text(post(&server.address, None, ECHO).await).await;
        assert_eq!(status, 401, "{text}");
        assert!(server.seen.requests().is_empty());
    }

    #[tokio::test]
    async fn a_valid_token_passes_to_the_adapter() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let (status, _) = status_and_text(post(&server.address, Some(TOKEN), ECHO).await).await;
        assert_eq!(status, 200);
        let seen = server.seen.requests();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.path, "/echo");
        assert_eq!(seen[0].1.model.as_deref(), Some("echo-small"));
    }

    #[tokio::test]
    async fn a_page_origin_is_refused_and_no_backend_is_contacted() {
        let server = start(None, 8_388_608, 256).await;
        let (status, text) = status_and_text(
            post_with(
                http1(),
                &server.address,
                None,
                ECHO,
                &[("origin", "https://example.com")],
            )
            .await,
        )
        .await;
        assert_eq!(status, 403, "{text}");
        assert!(
            text.contains("origin_not_allowed") && text.contains("echo-error"),
            "{text}"
        );
        assert!(server.seen.requests().is_empty());
        // A request without the header is not affected.
        let (status, _) = status_and_text(post(&server.address, None, ECHO).await).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_and_one_within_passes() {
        let server = start(None, 32, 256).await;
        let (status, text) = status_and_text(post(&server.address, None, ECHO).await).await;
        assert_eq!(status, 413, "{text}");
        assert!(text.contains("request_too_large"), "{text}");
        assert!(server.seen.requests().is_empty());
        let small = r#"{"target":"x"}"#;
        let (status, _) = status_and_text(post(&server.address, None, small).await).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn over_the_in_flight_cap_is_503_and_the_slot_lasts_the_stream() {
        let server = start(None, 8_388_608, 1).await;
        let (tx, rx) = mpsc::channel(1);
        server.seen.stream_from(rx);
        let streaming = r#"{"target":"echo-small","stream":true}"#;
        let first = post(&server.address, None, streaming).await;
        assert_eq!(first.status().as_u16(), 200);
        // The handler has returned and the headers are out; the slot is still
        // held while the stream is open.
        let (status, text) = status_and_text(post(&server.address, None, ECHO).await).await;
        assert_eq!(status, 503, "{text}");
        assert!(text.contains("overloaded"), "{text}");
        tx.send(Ok(axum::body::Bytes::from_static(b"data")))
            .await
            .unwrap();
        drop(tx);
        let _ = first.text().await.unwrap();
        // The stream ended: the slot is free again.
        let (status, _) = status_and_text(post(&server.address, None, ECHO).await).await;
        assert_eq!(status, 200);
        // Health does not take a slot: it is answered while the cap is full.
        let (tx, rx) = mpsc::channel(1);
        server.seen.stream_from(rx);
        let first = post(&server.address, None, streaming).await;
        assert_eq!(first.status().as_u16(), 200);
        let health = http1()
            .get(url(&server.address, "/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status().as_u16(), 200);
        drop(first);
        let _ = tx;
    }

    #[tokio::test]
    async fn a_slot_is_released_when_the_client_disconnects_mid_stream() {
        let server = start(None, 8_388_608, 1).await;
        let (tx, rx) = mpsc::channel(4);
        server.seen.stream_from(rx);
        // Keep `tx` open so the stream never ends by itself.
        let streaming = r#"{"target":"echo-small","stream":true}"#;
        let client = http1();
        let first = client
            .post(url(&server.address, "/echo"))
            .body(streaming)
            .send()
            .await
            .unwrap();
        let mut first = first;
        // Read one chunk, then hang up.
        tx.send(Ok(axum::body::Bytes::from_static(b"data")))
            .await
            .unwrap();
        let chunk = first.chunk().await.unwrap().unwrap();
        assert_eq!(&chunk[..], b"data");
        drop(first);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (status, _) = status_and_text(post(&server.address, None, ECHO).await).await;
            if status == 200 {
                break;
            }
            assert!(Instant::now() < deadline, "the slot was never released");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn the_security_headers_are_on_health_errors_and_streams() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let health = http1()
            .get(url(&server.address, "/healthz"))
            .send()
            .await
            .unwrap();
        assert_security_headers(&health);
        let ready = http1()
            .get(url(&server.address, "/readyz"))
            .send()
            .await
            .unwrap();
        assert_security_headers(&ready);
        let error = post(&server.address, None, ECHO).await;
        assert_security_headers(&error);
        let missing = http1()
            .get(url(&server.address, "/nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status().as_u16(), 404);
        assert_security_headers(&missing);
        let (tx, rx) = mpsc::channel(1);
        server.seen.stream_from(rx);
        let streaming = r#"{"target":"echo-small","stream":true}"#;
        let stream = post(&server.address, Some(TOKEN), streaming).await;
        assert_security_headers(&stream);
        tx.send(Ok(axum::body::Bytes::from_static(b"data")))
            .await
            .unwrap();
        drop(tx);
        let _ = stream.text().await.unwrap();
    }

    #[tokio::test]
    async fn both_http_versions_reach_the_same_adapter() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let over_1 = post(&server.address, Some(TOKEN), ECHO).await;
        assert_eq!(over_1.version(), Version::HTTP_11);
        let over_2 = post_with(http2(), &server.address, Some(TOKEN), ECHO, &[]).await;
        assert_eq!(over_2.version(), Version::HTTP_2);
        let (status, _) = status_and_text(over_1).await;
        assert_eq!(status, 200);
        let (status, _) = status_and_text(over_2).await;
        assert_eq!(status, 200);
        let seen = server.seen.requests();
        assert_eq!(seen.len(), 2, "both reached the adapter");
        assert_eq!(seen[0].0, seen[1].0);
        assert_eq!(seen[0].1, seen[1].1, "the same request view");
        // And the controls are the same on both.
        let over_2 = post_with(http2(), &server.address, None, ECHO, &[]).await;
        assert_eq!(over_2.status().as_u16(), 401);
        let over_1 = post(&server.address, None, ECHO).await;
        assert_eq!(over_1.status().as_u16(), 401);
    }

    #[tokio::test]
    async fn health_and_ready_stay_public() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        for path in ["/healthz", "/readyz"] {
            let response = http1()
                .get(url(&server.address, path))
                .header("origin", "https://example.com")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200, "{path}");
        }
    }

    #[tokio::test]
    async fn a_method_or_path_no_adapter_declares_is_not_found() {
        let server = start(Some(TOKEN), 8_388_608, 256).await;
        let response = http1()
            .put(url(&server.address, "/echo"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            404,
            "PUT /echo is declared by nobody"
        );
        let response = http1()
            .post(url(&server.address, "/echo/other"))
            .bearer_auth(TOKEN)
            .body(ECHO)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 404);
    }

    /// Two adapters may share a path as long as their methods differ, which
    /// the registry allows; mounting the path twice panics in axum, so the
    /// transport mounts each path once and lets the controls pick the method.
    #[tokio::test]
    async fn two_adapters_sharing_one_path_serve_their_own_methods() {
        let seen = Arc::new(Seen::default());
        let registry = Registry::new(vec![
            Box::new(Echo {
                name: "poster",
                routes: vec![Route {
                    method: Method::Post,
                    path: "/shared",
                }],
            }),
            Box::new(Echo {
                name: "putter",
                routes: vec![Route {
                    method: Method::Put,
                    path: "/shared",
                }],
            }),
        ])
        .unwrap();
        let settings = Settings::new(None, 8_388_608, 256);
        let router = crate::server::router(
            "/metrics",
            None,
            routes(
                &registry,
                settings,
                Arc::new(TestDispatch { seen: seen.clone() }),
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            serve(listener, router, async move {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
        let client = http1();
        let (status, _) = status_and_text(
            client
                .post(url(&address, "/shared"))
                .body(ECHO)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        let (status, text) = status_and_text(
            client
                .put(url(&address, "/shared"))
                .body(ECHO)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{text}");
        let seen = seen.requests();
        assert_eq!(seen.len(), 2, "both methods reached their adapter");
        assert_eq!(
            (seen[0].0.method, seen[0].0.path),
            (Method::Post, "/shared")
        );
        assert_eq!((seen[1].0.method, seen[1].0.path), (Method::Put, "/shared"));
        // A method nobody declares on the shared path is still a `404`.
        let (status, _) = status_and_text(
            client
                .patch(url(&address, "/shared"))
                .body(ECHO)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 404);
        let _ = stop;
    }

    /// A dispatch that answers every request with `501 proxy_not_built` in
    /// the adapter's own format, as the shell did before the proxy handler
    /// of #23 landed.
    struct NotBuilt;

    impl Dispatch for NotBuilt {
        fn dispatch(&self, accepted: Accepted) -> Pin<Box<dyn Future<Output = Response> + Send>> {
            let error = SwitchmanError::new(
                StatusCode::NOT_IMPLEMENTED.as_u16(),
                "proxy_not_built",
                "switchman does not proxy yet",
            );
            let body = accepted.adapter.write_error(&error);
            Box::pin(async move {
                (
                    StatusCode::NOT_IMPLEMENTED,
                    [(header::CONTENT_TYPE, "application/json")],
                    body,
                )
                    .into_response()
            })
        }
    }

    #[tokio::test]
    async fn the_501_is_written_in_the_adapters_own_format() {
        let registry = Registry::new(vec![Box::new(Echo::new())]).unwrap();
        let settings = Settings::new(None, 8_388_608, 256);
        let dispatch = Arc::new(NotBuilt);
        let router = crate::server::router("/metrics", None, routes(&registry, settings, dispatch));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            serve(listener, router, async move {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
        let (status, text) = status_and_text(post(&address, None, ECHO).await).await;
        assert_eq!(status, 501, "{text}");
        assert!(
            text.contains("proxy_not_built") && text.contains("echo-error"),
            "{text}"
        );
        let _ = stop;
    }

    #[test]
    fn the_token_is_compared_exactly_and_case_blind_in_the_scheme() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
        );
        assert!(bears_token(&headers, TOKEN));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("bearer {TOKEN}")).unwrap(),
        );
        assert!(bears_token(&headers, TOKEN));
        for wrong in ["", "Bearer", "Bearer ", "Basic abc", "Bearer wrong"] {
            headers.insert(header::AUTHORIZATION, HeaderValue::from_str(wrong).unwrap());
            assert!(!bears_token(&headers, TOKEN), "{wrong:?}");
        }
        assert!(!bears_token(&HeaderMap::new(), TOKEN));
    }

    #[test]
    fn an_empty_configured_token_authenticates_nobody() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert!(!bears_token(&headers, ""));
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer"));
        assert!(!bears_token(&headers, ""));
    }

    #[test]
    fn held_body_releases_the_permit_when_the_stream_ends() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().try_acquire_owned().unwrap();
        assert!(semaphore.try_acquire().is_err());
        let held = HeldBody {
            inner: Body::empty(),
            permit: Some(permit),
        };
        use http_body::Body as _;
        let mut held = Pin::new(Box::new(held));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(held.as_mut().poll_frame(&mut cx).is_ready());
        assert!(
            semaphore.try_acquire().is_ok(),
            "released at the end of the body"
        );
    }

    #[test]
    fn held_body_releases_the_permit_when_dropped() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().try_acquire_owned().unwrap();
        let held = HeldBody {
            inner: Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                mpsc::channel::<Result<axum::body::Bytes, io::Error>>(1).1,
            )),
            permit: Some(permit),
        };
        drop(held);
        assert!(semaphore.try_acquire().is_ok());
    }
}
