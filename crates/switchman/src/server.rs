use std::time::Instant;

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use metrics::{counter, histogram};
use metrics_exporter_prometheus::PrometheusHandle;

/// What the handlers need. `metrics` is `None` when the endpoint is off.
#[derive(Clone)]
pub struct AppState {
    metrics: Option<PrometheusHandle>,
}

/// Builds the listener's router: health, readiness and, when enabled, the
/// Prometheus scrape.
pub fn router(metrics_path: &str, metrics: Option<PrometheusHandle>) -> Router {
    let state = AppState { metrics };
    let router = Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(|| async { "ready\n" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found\n") });
    let router = match &state.metrics {
        Some(_) => router.route(metrics_path, get(render_metrics)),
        None => router,
    };
    router
        .layer(middleware::from_fn_with_state(state.clone(), record))
        .with_state(state)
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
/// pattern rather than the path, so an unmatched path cannot create a new
/// series per request.
async fn record(request: Request, next: Next) -> Response {
    let method = request.method().to_string();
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
        "method" => method.clone(),
        "path" => path.clone(),
        "status" => status
    )
    .increment(1);
    histogram!(
        "switchman.http_request_duration_seconds",
        "method" => method.clone(),
        "path" => path.clone()
    )
    .record(elapsed.as_secs_f64());
    response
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
        let router = router("/metrics", None);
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
        let router = router("/metrics", Some(handle()));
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
    async fn disabled_metrics_are_not_served() {
        let router = router("/metrics", None);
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
