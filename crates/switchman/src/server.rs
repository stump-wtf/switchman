//! The listener's router: the public routes, the adapters' routes behind
//! the transport's controls, and what every response carries.
//!
//! @joestump 12/29/2026 - Takes the adapters' routes from `transport` and
//!   merges them behind the same request log, and sets the security headers
//!   on every response (#20).

use std::time::Instant;

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use metrics::{counter, histogram};
use metrics_exporter_prometheus::PrometheusHandle;

/// Liveness and readiness. `config` keeps `metrics.path` off them.
pub const HEALTH_PATHS: [&str; 2] = ["/healthz", "/readyz"];

/// What the handlers need. `metrics` is `None` when the endpoint is off.
#[derive(Clone)]
pub struct AppState {
    metrics: Option<PrometheusHandle>,
}

/// Builds the listener's router: health, readiness and, when enabled, the
/// Prometheus scrape, which stay public, merged with `adapters`, the routes
/// the adapters declare behind the transport's controls.
// Governing: SPEC-0001 REQ "HTTP Endpoint Surface", REQ "Security Headers"
pub fn router(metrics_path: &str, metrics: Option<PrometheusHandle>, adapters: Router) -> Router {
    let state = AppState { metrics };
    let router = Router::new()
        .route(HEALTH_PATHS[0], get(|| async { "ok\n" }))
        .route(HEALTH_PATHS[1], get(|| async { "ready\n" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found\n") });
    let router = match &state.metrics {
        Some(_) => router.route(metrics_path, get(render_metrics)),
        None => router,
    };
    router
        .with_state(state.clone())
        .merge(adapters)
        .layer(middleware::from_fn_with_state(state, record))
        // Outermost, so it also covers what the log middleware could answer.
        .layer(middleware::from_fn(
            crate::transport::security_headers_middleware,
        ))
}

async fn render_metrics(State(state): State<AppState>) -> Response {
    match state.metrics {
        Some(handle) => (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4",
            )],
            handle.render(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Logs every request as one JSON line and counts it, labelled by the route
/// pattern rather than the path and by a known method, so a caller cannot
/// create a new series per request.
async fn record(request: Request, next: Next) -> Response {
    let method = method_label(request.method());
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    let started = Instant::now();
    let response = next.run(request).await;
    let status = response.status().as_u16().to_string();
    let elapsed = started.elapsed();
    tracing::info!(
        method = %method,
        path = %path,
        status = %status,
        duration_ms = elapsed.as_secs_f64() * 1000.0,
        "request"
    );
    counter!(
        "switchman.http_requests_total",
        "method" => method,
        "path" => path.clone(),
        "status" => status
    )
    .increment(1);
    histogram!(
        "switchman.http_request_duration_seconds",
        "method" => method,
        "path" => path
    )
    .record(elapsed.as_secs_f64());
    response
}

/// The method, or `other` for one HTTP does not define: any token is a valid
/// method on the wire, so the raw one is as unbounded as a URL.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use axum::{
        body::{Body, to_bytes},
        extract::Request,
    };
    use tower::ServiceExt;

    use super::*;

    /// The recorder is global, so the tests share one.
    fn handle() -> PrometheusHandle {
        static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();
        HANDLE
            .get_or_init(|| {
                crate::observability::builder()
                    .install_recorder()
                    .expect("recorder")
            })
            .clone()
    }

    async fn text(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
    }

    #[tokio::test]
    async fn health_and_ready_respond() {
        let router = router("/metrics", None, Router::new());
        for path in ["/healthz", "/readyz"] {
            let response = router
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let (status, _) = text(
            router
                .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scrape_renders_the_request_just_made() {
        let router = router("/metrics", Some(handle()), Router::new());
        let (status, _) = text(
            router
                .clone()
                .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = text(
            router
                .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert!(
            body.contains(
                r#"switchman_http_requests_total{method="GET",path="/metrics",status="200"} "#
            ),
            "{body}"
        );
        assert!(
            body.contains(
                r#"switchman_http_request_duration_seconds_bucket{method="GET",path="/metrics",le="#
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn an_invented_method_gets_no_series_of_its_own() {
        let router = router("/metrics", Some(handle()), Router::new());
        let invented = Request::builder()
            .method("BREW")
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(invented).await.unwrap();
        let (_, body) = text(
            router
                .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert!(
            body.contains(
                r#"switchman_http_requests_total{method="other",path="/healthz",status="405"} "#
            ),
            "{body}"
        );
        assert!(!body.contains("BREW"), "{body}");
    }

    #[tokio::test]
    async fn disabled_metrics_are_not_served() {
        let router = router("/metrics", None, Router::new());
        let (status, _) = text(
            router
                .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
