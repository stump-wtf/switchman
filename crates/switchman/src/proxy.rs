// The proxy handler
//
// What receives a request that passed the inbound controls and turns it
// into attempts on backends, driven by the core's failover machine. The
// machine decides; this file reports events to it and does what its state
// says. One loop: in `Attempting` it makes an attempt up to the moment of
// commit, reports what it saw, and then either fails over (the machine is
// still in `Attempting`), stops with one terminal error (the machine is
// `Done` with nothing committed) or answers the client (the machine is
// `Committed`, or `Done` because the backend's answer ended the response).
//
// The client receives neither status nor headers before commit, because a
// failover may still change them. Frames that are neutral before commit
// are held and are the first bytes the client gets, before the frame that
// committed. The whole attempt runs inside the response future, never in a
// detached task: when the client hangs up the listener drops the future,
// which drops the upstream request and the reservation, and no further
// candidate is tried. The attempt timeout bounds an attempt up to commit
// only; after commit the stream has no limit on duration.
//
// @joestump 12/29/2026 - Added for issue #23: the handler, the attempt up
//   to commit, the held frames, the pass-through tail after commit, the
//   terminal error, and the log and metric lines.
// @joestump-agent 12/30/2026 - Added for issue #26: request, routing and
//   attempt decision spans, structural GenAI attributes, response-body span
//   lifetime, and W3C trace-context propagation to every upstream attempt.

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use metrics::counter;
use opentelemetry::trace::TraceContextExt as _;
use sha2::{Digest as _, Sha256};
use switchman_core::failover::{Event, FailoverState, Outcome};
use switchman_core::routing::RejectionReason;
use switchman_core::session::PinOutcome;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::{
    adapters::{Effect, ProtocolAdapter, Reading, Request, SwitchmanError, TopFields},
    config::{Backend, Config},
    state::{AttemptResult, Machine, Reservation, Shared},
    transport::{Accepted, Dispatch},
    upstream::{UpstreamClient, UpstreamError, UpstreamResponse},
};

/// How much of a non-`2xx` body is read before the adapter is asked to
/// read it. One that is longer is an attempt failure.
pub const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Error codes, as the client reads them. SPEC-0001 fixes the status and
/// the code of the first three; the last is the error of a request that
/// was committed by being sent and then broke before the backend answered.
pub const MODEL_NOT_FOUND: &str = "model_not_found";
pub const NO_ELIGIBLE_BACKEND: &str = "no_eligible_backend";
pub const CANDIDATES_EXHAUSTED: &str = "candidates_exhausted";
pub const UPSTREAM_ERROR: &str = "upstream_error";

/// The proxy: the shared routing state, the one upstream client and the
/// attempt timeout. Cloning shares all three; a request gets its own copy
/// of the handle, since the future the transport polls owns it.
#[derive(Clone)]
pub struct Proxy {
    state: Arc<Shared>,
    upstream: UpstreamClient,
    attempt_timeout: Duration,
}

impl Proxy {
    /// The handler for a configuration. Fails only when the shared client
    /// cannot be built, which startup reports before listening.
    pub fn new(config: &Config) -> Result<Self, reqwest::Error> {
        Ok(Self {
            state: Arc::new(Shared::new(
                config.backends.clone(),
                &config.routing,
                &config.breaker,
                &config.session,
            )),
            upstream: UpstreamClient::new(&config.routing)?,
            attempt_timeout: Duration::from_secs(config.routing.attempt_timeout_seconds),
        })
    }

    /// The shared state, for a test that checks every reservation was
    /// released.
    #[cfg(test)]
    pub fn state(&self) -> &Arc<Shared> {
        &self.state
    }

    /// One request, from the adapter's view to the client's response.
    //
    // Governing: SPEC-0004 REQ "One Request Span Per Inbound Request"
    //
    // @joestump-agent 12/30/2026 - The request span is owned by the response
    //   body as well as by this handler. The body wrapper therefore keeps it
    //   alive until the client consumes or drops the whole response, including
    //   a stream that outlives the handler future.
    async fn handle(&self, accepted: Accepted) -> Response {
        let mut trace = RequestTrace::new(&accepted, &self.state.session_headers);
        let response = self.handle_inner(accepted, &mut trace).await;
        with_request_span(response, trace.span.clone())
    }

    async fn handle_inner(&self, accepted: Accepted, trace: &mut RequestTrace) -> Response {
        let Accepted {
            route,
            request,
            adapter,
            headers,
        } = accepted;
        let Request {
            view,
            content,
            safe_to_repeat,
        } = request;
        // Governing: SPEC-0001 REQ "In-Flight Accounting"
        //
        // Classification and policy are not built yet; when they are they
        // run before this step and never inside it.
        //
        // Governing: SPEC-0001 REQ "Session Pinning"
        //
        // @joestump-agent 12/30/2026 - The session key is read from the
        //   configured headers here. The pin table that maps a session to a
        //   backend lands with #25; until then the key only rides the view.
        let core_view = switchman_core::routing::RequestView {
            model: view.model.clone().unwrap_or_default(),
            stream: view.stream,
            message_count: view.message_count,
            tool_count: view.tool_count,
            session_key: session_key(&headers, &self.state.session_headers),
            estimated_prompt_tokens: view.estimated_prompt_tokens,
        };
        // Governing: SPEC-0004 REQ "Child Spans for Each Decision Stage"
        //
        // @joestump-agent 12/30/2026 - Routing is a direct child of the
        //   request span. The explicit parent keeps the tree intact across
        //   await points; no entered guard is held over an await.
        let routing_span = tracing::info_span!(parent: &trace.span, "routing");
        let routed =
            routing_span.in_scope(|| self.state.route(&core_view, crate::state::now_millis()));
        let candidates = routed.machine.candidate_names(&self.state.backends);
        routing_span.set_attribute(
            "switchman.candidates",
            string_array(candidates.iter().copied()),
        );
        routing_span.set_attribute(
            "switchman.candidate.rejections",
            rejection_list(&routed.rejections),
        );
        if core_view.session_key.is_some() {
            trace
                .span
                .set_attribute("switchman.session.pin", pin_name(routed.pin));
        }
        trace.record_skips(&routed.skipped);
        drop(routing_span);
        let rejections = routed.rejections;
        let mut skipped = routed.skipped;
        let pin = routed.pin;
        // Governing: SPEC-0001 REQ "Session Pinning"
        //
        // @joestump-agent 12/31/2026 - Every routed request counts its pin
        //   outcome, labelled by the outcome alone, never by the session.
        counter!(
            "switchman.session.pins_total",
            "outcome" => crate::session::outcome_label(pin)
        )
        .increment(1);
        let mut machine = routed.machine;
        let mut reservation = routed.reservation;
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut attempt_number = 0usize;
        tracing::debug!(
            candidates = ?machine.candidate_names(&self.state.backends),
            pin = ?pin,
            "routed"
        );
        while let FailoverState::Attempting { .. } = machine.state {
            let Some(index) = machine.backend_index() else {
                break;
            };
            let Some(backend) = self.state.backends.get(index) else {
                break;
            };
            if reservation.is_none() {
                break;
            }
            attempt_number += 1;
            let backend = backend.clone();
            let started = Instant::now();
            let attempt_span =
                start_attempt_span(&trace.span, attempt_number, &backend, view.model.as_deref());
            let Ok(body) = adapter.rewrite(&content, &backend) else {
                attempt_span.set_attribute("switchman.committed", false);
                attempt_span.set_attribute("error.type", "rewrite_failed");
                // The adapter read this body once already; a second refusal
                // is the client's error and reaches the client as written.
                return self.error_response(
                    SwitchmanError::new(400, "bad_request", "the body could not be rewritten"),
                    &adapter,
                    "rejected",
                );
            };
            let attempt = Attempt {
                backend: backend.clone(),
                method: route.method.as_str(),
                path: path_for(&backend.url, route.path),
                headers: headers.clone(),
                body,
                stream: view.stream,
                safe_to_repeat,
                adapter: Arc::clone(&adapter),
                span: attempt_span.clone(),
                started,
            };
            // Governing: SPEC-0001 REQ "Attempt-Scoped Guards"
            //
            // The timeout stops at commit: it wraps the attempt up to the
            // handover alone, and the tail after it is not bounded. A
            // request that commits on sending is already committed the
            // moment it goes out, so the attempt timeout does not apply to
            // it at all — only the connect timeout bounds the connect
            // phase. Wrapping one anyway would let the timeout fire after
            // the request was sent and fail the attempt over, sending it
            // twice.
            let ended = if safe_to_repeat {
                match tokio::time::timeout(
                    self.attempt_timeout,
                    self.until_commit(attempt, &mut *trace),
                )
                .await
                {
                    Err(_elapsed) => Err(AttemptFailure {
                        reason: Reason::TimedOut,
                        sent: false,
                    }),
                    Ok(ended) => ended,
                }
            } else {
                self.until_commit(attempt, &mut *trace).await
            };
            match ended {
                Err(failure) => {
                    attempt_span.set_attribute("switchman.committed", failure.sent);
                    attempt_span.set_attribute("error.type", failure.reason.error_type());
                    // @joestump-agent 12/30/2026 - `error.type` is the stable
                    //   class "http_status"; the code itself belongs in the
                    //   conventional attribute so it is not lost.
                    if let Reason::Status(code) = failure.reason {
                        attempt_span.set_attribute("http.response.status_code", i64::from(code));
                    }
                    if failure.sent {
                        attempt_span.set_attribute("switchman.commit.cause", "sending");
                        trace
                            .span
                            .set_attribute("switchman.winner", backend.name.clone());
                    }
                    let name = backend.name.clone();
                    tracing::debug!(
                        backend = %name,
                        attempt = attempt_number,
                        reason = failure.reason.text(),
                        "attempt failed"
                    );
                    counter!("switchman.proxy.attempts", "backend" => name.clone(), "result" => "failed")
                        .increment(1);
                    failures.push((name, failure.reason.describe()));
                    if failure.sent {
                        // Committed on sending; nothing fails over now.
                        machine.step(Event::Commit);
                        machine.step(Event::UpstreamError);
                        self.state.report(
                            reservation.as_mut().expect("checked above"),
                            AttemptResult::Failed,
                        );
                        // Governing: SPEC-0001 REQ "Session Pinning"
                        //
                        // @joestump-agent 12/31/2026 - The attempt committed
                        //   on sending, so the pin is written to the backend
                        //   that committed, as it is on the handed path: the
                        //   next request of the session stays where it landed.
                        if let Some(session_key) = core_view.session_key.as_ref()
                            && let Some(index) = machine.backend_index()
                        {
                            self.state.record_pin(
                                (core_view.model.clone(), session_key.clone()),
                                index,
                                crate::state::now_millis(),
                            );
                        }
                        break;
                    }
                    machine.step(Event::UpstreamError);
                    self.state.report(
                        reservation.as_mut().expect("checked above"),
                        AttemptResult::Failed,
                    );
                    // Governing: SPEC-0001 REQ "In-Flight Accounting", REQ "Failover Only in Attempting"
                    self.state.admit_current(
                        &mut machine,
                        &mut reservation,
                        &mut skipped,
                        crate::state::now_millis(),
                    );
                    trace.record_skips(&skipped);
                }
                Ok((handed, response_trace)) => {
                    attempt_span
                        .set_attribute("switchman.committed", committed_yet(&handed.events));
                    if committed_yet(&handed.events) {
                        trace
                            .span
                            .set_attribute("switchman.winner", backend.name.clone());
                    }
                    counter!("switchman.proxy.attempts", "backend" => backend.name.clone(), "result" => "committed")
                        .increment(1);
                    for event in &handed.events {
                        machine.step(*event);
                    }
                    self.state.report(
                        reservation.as_mut().expect("checked above"),
                        AttemptResult::Succeeded,
                    );
                    // Governing: SPEC-0001 REQ "Session Pinning"
                    //
                    // @joestump-agent 12/30/2026 - The pin is recorded on
                    //   commit: the backend that served the session is
                    //   remembered, so the next request of the session is
                    //   routed to it. A request that names no session records
                    //   no pin.
                    if let Some(session_key) = core_view.session_key.as_ref()
                        && let Some(index) = machine.backend_index()
                    {
                        self.state.record_pin(
                            (core_view.model.clone(), session_key.clone()),
                            index,
                            crate::state::now_millis(),
                        );
                    }
                    return self.answer(
                        handed,
                        response_trace,
                        reservation,
                        &machine,
                        attempt_number,
                        &adapter,
                        attempt_span,
                    );
                }
            }
        }
        let outcome = match machine.state {
            FailoverState::Done { outcome } => outcome,
            FailoverState::Committed { backend } => Outcome::Errored { backend },
            FailoverState::Routing | FailoverState::Attempting { .. } => Outcome::Exhausted,
        };
        self.terminal(outcome, &adapter, &core_view, failures, skipped, rejections)
    }

    /// Runs one attempt up to the moment it commits, ends or fails. The
    /// result is a failure before commit, or a handover to the client with
    /// the events the adapter's effects map to.
    // Governing: ADR-0002, SPEC-0005 REQ "State Machine Events", REQ "Response Effects"
    async fn until_commit(
        &self,
        attempt: Attempt,
        trace: &mut RequestTrace,
    ) -> Result<(Handed, ResponseTrace), AttemptFailure> {
        let Attempt {
            backend,
            method,
            path,
            mut headers,
            body,
            stream,
            safe_to_repeat,
            adapter,
            span: attempt_span,
            started,
        } = attempt;
        // Governing: SPEC-0004 REQ "Upstream Trace Context Propagation"
        //
        // @joestump-agent 12/30/2026 - Injection uses the attempt's own OTel
        //   context, not ambient task-local state. With no active span the
        //   propagator receives an empty context and simply adds no header.
        inject_traceparent(&attempt_span, &mut headers);
        let Ok(method) = reqwest::Method::from_bytes(method.as_bytes()) else {
            return Err(AttemptFailure {
                reason: Reason::ConnectFailed,
                sent: false,
            });
        };
        let response = match self
            .upstream
            .send(&backend, method, &path, &headers, body)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                // A request that is not safe to repeat commits when it is
                // sent. The shared client cannot say when the connection was
                // made, so a failure that is not a connect failure is read
                // as "the request went out and the connection broke": the
                // attempt commits on sending and then fails. A refused or
                // timed-out connect is an attempt failure as usual.
                let connect = matches!(
                    error,
                    UpstreamError::ConnectFailed { .. } | UpstreamError::ConnectTimedOut { .. }
                );
                return Err(AttemptFailure {
                    reason: Reason::from_upstream(&error),
                    sent: !safe_to_repeat && !connect,
                });
            }
        };
        if let Some(trace_id) = upstream_trace_id(response.headers()) {
            attempt_span.set_attribute("switchman.upstream.trace_id", trace_id);
        }
        let mut response_trace = ResponseTrace::default();
        let mut events = Vec::new();
        // Governing: SPEC-0001 REQ "Commit on Sending When Not Safe to Repeat"
        //
        // The request is out. Nothing is held back from here on, every
        // failure goes to the client, and the request is not sent again.
        if !safe_to_repeat {
            events.push(Event::Commit);
            attempt_span.set_attribute("switchman.commit.cause", "sending");
        }
        let status = response.status().as_u16();
        let result = if (200..300).contains(&status) {
            if stream {
                self.streamed(
                    response,
                    status,
                    adapter,
                    events,
                    &attempt_span,
                    started,
                    trace,
                    &mut response_trace,
                )
                .await
            } else {
                self.whole(
                    response,
                    status,
                    adapter,
                    events,
                    &attempt_span,
                    &mut response_trace,
                )
                .await
            }
        } else {
            self.error_answer(
                response,
                status,
                adapter,
                events,
                &attempt_span,
                &mut response_trace,
            )
            .await
        };
        result.map(|handed| (handed, response_trace))
    }

    /// A non-`2xx` answer. The body is read up to `ERROR_BODY_LIMIT` and
    /// the adapter is asked once: an answer commits and reaches the client
    /// unchanged, a failure fails the attempt over.
    // Governing: SPEC-0001 REQ "Commit on an Error Answer"; SPEC-0005 REQ "Chat Error Statuses", REQ "Response Effects"
    async fn error_answer(
        &self,
        mut response: UpstreamResponse,
        status: u16,
        adapter: Arc<dyn ProtocolAdapter>,
        mut events: Vec<Event>,
        attempt_span: &tracing::Span,
        response_trace: &mut ResponseTrace,
    ) -> Result<Handed, AttemptFailure> {
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len().saturating_add(chunk.len()) > ERROR_BODY_LIMIT {
                        return Err(AttemptFailure {
                            reason: Reason::ErrorBodyTooLarge,
                            sent: committed_yet(&events),
                        });
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(AttemptFailure {
                        reason: Reason::from_upstream(&error),
                        sent: committed_yet(&events),
                    });
                }
            }
        }
        response_trace.observe(&body, attempt_span);
        let reading = adapter.read_body(status, &body);
        response_trace.observe_reading(&reading, attempt_span);
        match reading.effect {
            // The backend's own answer: commit, completed, and the bytes as
            // they came.
            Effect::Answer => {
                if !committed_yet(&events) {
                    attempt_span.set_attribute("switchman.commit.cause", "answer");
                }
                events.push(Event::Commit);
                events.push(Event::Completed);
                Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: body,
                    rest: None,
                    after: Vec::new(),
                    splitter: None,
                    events,
                })
            }
            Effect::Fail => Err(AttemptFailure {
                reason: Reason::Status(status),
                sent: committed_yet(&events),
            }),
            // An adapter that reads a non-`2xx` status as content treats
            // the body like any other whole answer.
            _ => {
                if !committed_yet(&events) {
                    attempt_span.set_attribute("switchman.commit.cause", "content");
                }
                events.push(Event::Commit);
                Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: body,
                    rest: None,
                    after: Vec::new(),
                    splitter: None,
                    events,
                })
            }
        }
    }

    /// A streamed `2xx` answer: frames are read as they arrive, neutral
    /// ones are held, and the first commit ends the attempt.
    // Governing: SPEC-0001 REQ "Commit on First Content"; SPEC-0005 REQ "Response Effects"
    #[allow(clippy::too_many_arguments)]
    async fn streamed(
        &self,
        mut response: UpstreamResponse,
        status: u16,
        adapter: Arc<dyn ProtocolAdapter>,
        mut events: Vec<Event>,
        attempt_span: &tracing::Span,
        started: Instant,
        trace: &mut RequestTrace,
        response_trace: &mut ResponseTrace,
    ) -> Result<Handed, AttemptFailure> {
        let mut splitter = crate::adapters::sse::Splitter::with_default_limit();
        let mut held = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(|error| AttemptFailure {
                reason: Reason::from_upstream(&error),
                sent: committed_yet(&events),
            })?;
            let eof = chunk.is_none();
            let frames = match &chunk {
                Some(chunk) => splitter.push(chunk),
                None => splitter.finish().map(|last| last.into_iter().collect()),
            }
            .map_err(|_| AttemptFailure {
                reason: Reason::FrameTooLarge,
                sent: committed_yet(&events),
            })?;
            for index in 0..frames.len() {
                let frame = frames[index].clone();
                let reading = adapter.read_frame(status, &frame);
                response_trace.observe(&frame, attempt_span);
                response_trace.observe_reading(&reading, attempt_span);
                if reading.effect == Effect::Neutral {
                    held.extend_from_slice(&frame);
                    continue;
                }
                let after = frames[index + 1..].to_vec();
                return self.on_reading(
                    reading,
                    response,
                    status,
                    held,
                    frame,
                    after,
                    splitter,
                    &mut events,
                    attempt_span,
                    started,
                    trace,
                );
            }
            if eof {
                // The upstream finished the response without a frame that
                // commits or ends it: the request completes and the held
                // frames are the client's.
                events.push(Event::Completed);
                return Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: held,
                    rest: None,
                    events,
                    after: Vec::new(),
                    splitter: None,
                });
            }
        }
    }

    /// An answer that is not streamed: the first body byte commits, and
    /// the body is read whole so the usage at its end is not missed when a
    /// backend splits one JSON object across chunks. A body that breaks
    /// after the commit ends with the bytes received, like a committed
    /// stream, and never with a terminal error of switchman's own.
    // Governing: SPEC-0001 REQ "Commit on First Content"; SPEC-0005 REQ "State Machine Events"
    async fn whole(
        &self,
        mut response: UpstreamResponse,
        status: u16,
        adapter: Arc<dyn ProtocolAdapter>,
        mut events: Vec<Event>,
        attempt_span: &tracing::Span,
        response_trace: &mut ResponseTrace,
    ) -> Result<Handed, AttemptFailure> {
        let first = response.chunk().await.map_err(|error| AttemptFailure {
            reason: Reason::from_upstream(&error),
            sent: committed_yet(&events),
        })?;
        let Some(first) = first else {
            events.push(Event::Completed);
            return Ok(Handed {
                status,
                headers: response.headers().clone(),
                first: Vec::new(),
                rest: None,
                after: Vec::new(),
                splitter: None,
                events,
            });
        };
        // The first byte commits the attempt.
        if !committed_yet(&events) {
            attempt_span.set_attribute("switchman.commit.cause", "content");
        }
        events.push(Event::Commit);
        // A not-streamed body is one JSON object whose usage sits at the
        // end, so the whole of it is assembled here; a backend that splits
        // the object across chunks would otherwise hide the usage in a
        // later chunk that the first read never saw.
        let mut body = first;
        let mut broke = None;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(error) => {
                    // The commit already happened, so there is no failing
                    // over and no error of switchman's own to write. What
                    // the backend sent so far goes to the client and the
                    // body ends there, as a committed stream does.
                    broke = Some(error);
                    break;
                }
            }
        }
        response_trace.observe(&body, attempt_span);
        if let Some(error) = &broke {
            tracing::debug!(
                reason = Reason::from_upstream(error).text(),
                "not-streamed body broke after commit"
            );
        } else {
            // The adapter reads only the usage of a successful body.
            let reading = adapter.read_body(status, &body);
            response_trace.observe_reading(&reading, attempt_span);
        }
        Ok(Handed {
            status,
            headers: response.headers().clone(),
            first: body,
            rest: None,
            after: Vec::new(),
            splitter: None,
            events,
        })
    }

    /// Maps one frame's reading to the state machine events, as SPEC-0005
    /// "State Machine Events" fixes them: commit on effect, `answer` is
    /// commit then completed, `end` is completed, `fail` is an upstream
    /// error before commit. The frames that came after the reading frame
    /// and the splitter reading the stream travel with the handover so the
    /// tail can forward them and carry on splitting.
    // Governing: SPEC-0005 REQ "State Machine Events"
    #[allow(clippy::too_many_arguments)]
    fn on_reading(
        &self,
        reading: Reading,
        response: UpstreamResponse,
        status: u16,
        mut held: Vec<u8>,
        frame: Vec<u8>,
        after: Vec<Vec<u8>>,
        splitter: crate::adapters::sse::Splitter,
        events: &mut Vec<Event>,
        attempt_span: &tracing::Span,
        started: Instant,
        trace: &mut RequestTrace,
    ) -> Result<Handed, AttemptFailure> {
        held.extend_from_slice(&frame);
        match reading.effect {
            Effect::Commit => {
                attempt_span.set_attribute(
                    "switchman.attempt.time_to_first_chunk",
                    started.elapsed().as_secs_f64(),
                );
                trace.record_first_chunk();
                if !committed_yet(events) {
                    attempt_span.set_attribute("switchman.commit.cause", "content");
                }
                events.push(Event::Commit);
                Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: held,
                    rest: Some((response, true)),
                    after,
                    splitter: Some(splitter),
                    events: std::mem::take(events),
                })
            }
            Effect::Answer => {
                if !committed_yet(events) {
                    attempt_span.set_attribute("switchman.commit.cause", "answer");
                }
                events.push(Event::Commit);
                events.push(Event::Completed);
                Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: held,
                    rest: None,
                    after,
                    splitter: None,
                    events: std::mem::take(events),
                })
            }
            Effect::End => {
                events.push(Event::Completed);
                Ok(Handed {
                    status,
                    headers: response.headers().clone(),
                    first: held,
                    rest: None,
                    after,
                    splitter: None,
                    events: std::mem::take(events),
                })
            }
            Effect::Fail | Effect::Neutral => Err(AttemptFailure {
                reason: Reason::ErrorFrame,
                sent: committed_yet(events),
            }),
        }
    }

    /// The client's response once the machine has left `Attempting`: the
    /// backend's status and headers, the held bytes, then the rest of the
    /// upstream, passed through unchanged.
    // Governing: SPEC-0001 REQ "Committed Backend Never Changes", REQ "Errors After Commit Pass Through Unchanged"
    #[allow(clippy::too_many_arguments)]
    fn answer(
        &self,
        handed: Handed,
        mut response_trace: ResponseTrace,
        reservation: Option<Reservation>,
        machine: &Machine,
        attempt_number: usize,
        adapter: &Arc<dyn ProtocolAdapter>,
        attempt_span: tracing::Span,
    ) -> Response {
        let Handed {
            status,
            headers,
            first,
            rest,
            after,
            splitter,
            ..
        } = handed;
        // Frames after the committing one still belong to this attempt. Read
        // their structural metadata before the tail takes ownership of them.
        for frame in &after {
            let reading = adapter.read_frame(status, frame);
            response_trace.observe(frame, &attempt_span);
            response_trace.observe_reading(&reading, &attempt_span);
        }
        let winner = machine
            .backend_index()
            .map(|index| self.state.backends[index].name.as_str());
        counter!("switchman.proxy.requests", "outcome" => "committed").increment(1);
        tracing::info!(
            outcome = "committed",
            winner = winner.unwrap_or("none"),
            attempts = attempt_number,
            "proxied request"
        );
        let body = match rest {
            Some((response, streamed)) => {
                // The held bytes and the committing frame go first, then
                // the frames of the commit chunk after it, then the
                // upstream as it goes on. An end marker already among
                // those frames ends the response there; the upstream is
                // let go and there is nothing more to read.
                let ended = after
                    .iter()
                    .any(|frame| adapter.read_frame(status, frame).effect == Effect::End);
                let mut buffered = VecDeque::from([first]);
                buffered.extend(after);
                let tail = Tail {
                    response: (!ended).then_some(response),
                    splitter,
                    streamed,
                    status,
                    adapter: Arc::clone(adapter),
                    buffered,
                    reservation,
                    response_trace,
                    attempt_span,
                };
                Body::from_stream(TailStream {
                    tail: Some(tail),
                    reading: None,
                })
            }
            None => {
                // With no upstream to pass through, the frames after the
                // committing one are still owed to the client.
                let mut first = first;
                for frame in after {
                    first.extend_from_slice(&frame);
                }
                Body::from(first)
            }
        };
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        response.headers_mut().extend(headers);
        response
    }

    /// The one error the client gets when no backend committed: the
    /// adapter's own format, naming each backend and why it was not used.
    /// No message content and no URL is in it.
    // Governing: SPEC-0001 REQ "Exhausted Candidates Yields a Terminal Error", REQ "Chat Errors in the OpenAI Form"
    fn terminal(
        &self,
        outcome: Outcome,
        adapter: &Arc<dyn ProtocolAdapter>,
        view: &switchman_core::routing::RequestView,
        failures: Vec<(String, String)>,
        skipped: Vec<(String, &'static str)>,
        rejections: Vec<(String, RejectionReason)>,
    ) -> Response {
        let mut lines: Vec<String> = failures
            .iter()
            .map(|(name, reason)| format!("{name}: {reason}"))
            .collect();
        lines.extend(
            skipped
                .iter()
                .map(|(name, reason)| format!("{name}: {reason}"))
                .chain(
                    rejections
                        .iter()
                        .map(|(name, reason)| format!("{name}: {}", reason.as_str())),
                ),
        );
        let list = lines.join("; ");
        let error = match outcome {
            Outcome::Errored { backend } => SwitchmanError::new(
                502,
                UPSTREAM_ERROR,
                format!(
                    "backend `{}` was sent the request and closed the connection without an answer",
                    self.state.backends[backend.index].name
                ),
            ),
            Outcome::Completed { .. } => {
                SwitchmanError::new(500, "internal", "the request ended without a response")
            }
            // No attempt was made and nobody serves the model.
            Outcome::Exhausted
                if failures.is_empty()
                    && rejections
                        .iter()
                        .all(|(_, reason)| *reason == RejectionReason::NotServed) =>
            {
                SwitchmanError::new(
                    404,
                    MODEL_NOT_FOUND,
                    format!("no configured backend serves the model `{}`", view.model),
                )
            }
            // No attempt was made, and the backends that serve it are not eligible.
            Outcome::Exhausted if failures.is_empty() && !rejections.is_empty() => {
                SwitchmanError::new(
                    503,
                    NO_ELIGIBLE_BACKEND,
                    format!("no backend is eligible: {list}"),
                )
            }
            Outcome::Exhausted => SwitchmanError::new(
                502,
                CANDIDATES_EXHAUSTED,
                format!("every candidate failed before any content reached the client: {list}"),
            ),
        };
        self.error_response(error, adapter, "exhausted")
    }

    /// An error in the adapter's format, with the status the shell fixed.
    fn error_response(
        &self,
        error: SwitchmanError,
        adapter: &Arc<dyn ProtocolAdapter>,
        outcome: &'static str,
    ) -> Response {
        counter!("switchman.proxy.requests", "outcome" => outcome).increment(1);
        tracing::info!(outcome, code = %error.code, "proxied request ended without a backend");
        let body = adapter.write_error(&error);
        let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY);
        (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
    }
}

/// The path a request is sent to on a backend whose base URL may already
/// end in the version segment. A base such as `http://host:8000/v1` gets
/// `/chat/completions`; one without it gets the route's own path.
fn path_for(base_url: &str, route_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match base.rsplit_once('/') {
        Some((_, "v1")) if route_path.starts_with("/v1/") => {
            route_path.trim_start_matches("/v1").to_owned()
        }
        _ => route_path.to_owned(),
    }
}

/// Whether the events so far already committed the attempt.
fn committed_yet(events: &[Event]) -> bool {
    events.contains(&Event::Commit)
}

/// The session a request names, read from the headers that can name one.
/// The configured header names are tried in order; the first the request
/// carries with a usable value names its session. A value that is missing,
/// empty, or longer than 256 bytes leaves the request without a session.
/// The raw value is the pin key's session half; the pin table that turns a
/// session into a backend lands with #25, so this only feeds the view for
/// now.
// Governing: SPEC-0001 REQ "Session Pinning"
fn session_key(headers: &HeaderMap, names: &[String]) -> Option<String> {
    for name in names {
        let Some(value) = headers.get(name.as_str()) else {
            continue;
        };
        if value.is_empty() || value.len() > 256 {
            continue;
        }
        return Some(String::from_utf8_lossy(value.as_bytes()).into_owned());
    }
    None
}

/// The request's telemetry and the one time-to-first-chunk measurement shared
/// by all attempts. The raw request body is used only to read the scalar
/// `max_tokens` field; it is never copied into an attribute.
struct RequestTrace {
    span: tracing::Span,
    started: Instant,
    first_chunk: Option<Duration>,
}

impl RequestTrace {
    fn new(accepted: &Accepted, session_headers: &[String]) -> Self {
        let started = Instant::now();
        let view = &accepted.request.view;
        let operation = accepted.adapter.name();
        let span = tracing::info_span!(parent: None, "request");
        span.set_attribute("gen_ai.operation.name", operation);
        if let Some(model) = view.model.as_deref() {
            span.set_attribute("gen_ai.request.model", model.to_owned());
        }
        // @joestump-agent 12/30/2026 - GenAI defines this flag for streaming
        //   requests only; a non-streaming request omits it rather than
        //   carrying a constant `false`.
        if view.stream {
            span.set_attribute("gen_ai.request.stream", true);
        }
        if let Some(max_tokens) = request_max_tokens(&accepted.request.content) {
            span.set_attribute("gen_ai.request.max_tokens", max_tokens);
        }
        span.set_attribute(
            "switchman.message.count",
            usize_attribute(view.message_count),
        );
        span.set_attribute("switchman.message.roles", role_census(&view.role_census));
        span.set_attribute(
            "switchman.prompt.tokens",
            usize_attribute(view.estimated_prompt_tokens),
        );
        span.set_attribute(
            "switchman.tool.names",
            string_array(view.tool_names.iter().cloned()),
        );
        // @joestump-agent 12/30/2026 - No `switchman.auth.identity`: the
        //   transport establishes only bearer-token possession, and the spec
        //   reserves the attribute for an authenticated identity. None is
        //   established, so it is omitted. No credential is ever recorded.
        if let Some(session) = session_key(&accepted.headers, session_headers) {
            span.set_attribute("switchman.session.id", session_id(&session));
        }
        // Policy is not built yet; this is the explicit allow placeholder.
        span.set_attribute("switchman.policy.result", "allow");
        let name = match view.model.as_deref() {
            Some(model) if !model.is_empty() => format!("{operation} {model}"),
            _ => operation.to_owned(),
        };
        // tracing's macro name is a static metadata string. The OTel span
        // exposes synchronized mutation, so use it for the runtime name.
        span.context().span().update_name(name);
        Self {
            span,
            started,
            first_chunk: None,
        }
    }

    fn record_first_chunk(&mut self) {
        if self.first_chunk.is_some() {
            return;
        }
        let elapsed = self.started.elapsed();
        self.first_chunk = Some(elapsed);
        self.span
            .set_attribute("gen_ai.response.time_to_first_chunk", elapsed.as_secs_f64());
    }

    fn record_skips(&self, skipped: &[(String, &'static str)]) {
        if skipped.is_empty() {
            return;
        }
        let values = skipped
            .iter()
            .map(|(backend, reason)| serde_json::json!({"backend": backend, "reason": reason}))
            .collect::<Vec<_>>();
        self.span.set_attribute(
            "switchman.candidate.skips",
            serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_owned()),
        );
    }
}

fn request_max_tokens(content: &[u8]) -> Option<i64> {
    let fields = TopFields::parse(content, &["max_tokens"]).ok()?;
    let raw = fields.get("max_tokens")?;
    serde_json::from_str(raw.get()).ok()
}

/// The roles in the census, with every role outside the four the conventions
/// name folded into `other` so client-controlled text never reaches a span
/// attribute. Counts of folded roles are summed.
fn role_census(roles: &[crate::adapters::RoleCount]) -> String {
    const KNOWN: [&str; 4] = ["system", "user", "assistant", "tool"];
    let mut census: Vec<(&str, usize)> = Vec::new();
    for role in roles {
        let name = if KNOWN.contains(&role.role.as_str()) {
            role.role.as_str()
        } else {
            "other"
        };
        match census.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, count)) => *count += role.count,
            None => census.push((name, role.count)),
        }
    }
    census
        .iter()
        .map(|(role, count)| format!("{role}:{count}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn session_id(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn pin_name(pin: PinOutcome) -> &'static str {
    match pin {
        PinOutcome::New => "new",
        PinOutcome::Kept => "kept",
        PinOutcome::Spilled => "spilled",
        PinOutcome::Unavailable => "unavailable",
    }
}

fn usize_attribute(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn u64_attribute(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn string_array<I, S>(values: I) -> opentelemetry::Value
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    opentelemetry::Value::Array(opentelemetry::Array::String(
        values
            .into_iter()
            .map(Into::into)
            .map(opentelemetry::StringValue::from)
            .collect(),
    ))
}

fn rejection_list(rejections: &[(String, RejectionReason)]) -> String {
    let values = rejections
        .iter()
        .map(|(backend, reason)| serde_json::json!({"backend": backend, "reason": reason.as_str()}))
        .collect::<Vec<_>>();
    serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_owned())
}

fn start_attempt_span(
    parent: &tracing::Span,
    number: usize,
    backend: &Backend,
    requested_model: Option<&str>,
) -> tracing::Span {
    let span = tracing::info_span!(parent: parent, "attempt");
    span.set_attribute("switchman.attempt.number", usize_attribute(number));
    span.set_attribute("switchman.backend", backend.name.clone());
    span.set_attribute("gen_ai.provider.name", "openai");
    let model = backend
        .models
        .iter()
        .find(|model| Some(model.name.as_str()) == requested_model)
        .and_then(|model| model.upstream.as_deref())
        .or(requested_model);
    if let Some(model) = model {
        span.set_attribute("gen_ai.request.model", model.to_owned());
    }
    if let Ok(url) = reqwest::Url::parse(&backend.url) {
        if let Some(host) = url.host_str() {
            span.set_attribute("server.address", host.to_owned());
        }
        if let Some(port) = url.port_or_known_default() {
            span.set_attribute("server.port", i64::from(port));
        }
    }
    span
}

/// Structural fields of an upstream chat response. Message deltas are parsed
/// by the adapter for effects, but only these metadata fields are copied to
/// telemetry. Finish reasons are accumulated across frames.
#[derive(Default)]
struct ResponseTrace {
    finish_reasons: Vec<String>,
}

impl ResponseTrace {
    fn observe(&mut self, bytes: &[u8], span: &tracing::Span) {
        let Some(value) = response_json(bytes) else {
            return;
        };
        if let Some(model) = value.get("model").and_then(serde_json::Value::as_str) {
            span.set_attribute("gen_ai.response.model", model.to_owned());
        }
        if let Some(id) = value.get("id").and_then(serde_json::Value::as_str) {
            span.set_attribute("gen_ai.response.id", id.to_owned());
        }
        if let Some(choices) = value.get("choices").and_then(serde_json::Value::as_array) {
            for reason in choices
                .iter()
                .filter_map(|choice| choice.get("finish_reason"))
                .filter_map(serde_json::Value::as_str)
            {
                if !self.finish_reasons.iter().any(|seen| seen == reason) {
                    self.finish_reasons.push(reason.to_owned());
                }
            }
        }
        if !self.finish_reasons.is_empty() {
            span.set_attribute(
                "gen_ai.response.finish_reasons",
                string_array(self.finish_reasons.iter().cloned()),
            );
        }
    }

    fn observe_reading(&self, reading: &Reading, span: &tracing::Span) {
        if let Some(usage) = reading.usage {
            span.set_attribute(
                "gen_ai.usage.input_tokens",
                u64_attribute(usage.prompt_tokens),
            );
            span.set_attribute(
                "gen_ai.usage.output_tokens",
                u64_attribute(usage.completion_tokens),
            );
        }
    }
}

/// Reads one JSON object or one SSE `data:` payload. The payload is used only
/// for the structural fields above; no error includes its bytes.
fn response_json(bytes: &[u8]) -> Option<serde_json::Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.trim_start_matches('\u{FEFF}');
    let mut data = String::new();
    for line in text.split(['\n', '\r']) {
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    let payload = if data.is_empty() { text } else { &data };
    let payload = payload.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    serde_json::from_str(payload).ok()
}

fn upstream_trace_id(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("traceparent")?.to_str().ok()?;
    let mut parts = value.split('-');
    let _version = parts.next()?;
    let trace_id = parts.next()?;
    (trace_id.len() == 32 && trace_id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| trace_id.to_owned())
}

struct HeaderInjector<'a>(&'a mut HeaderMap);

impl opentelemetry::propagation::Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        // W3C propagation emits valid ASCII names and values. A malformed
        // hand-built carrier value is ignored rather than failing the request.

        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            return;
        };
        let Ok(value) = HeaderValue::from_str(&value) else {
            return;
        };
        self.0.insert(name, value);
    }
}

fn inject_traceparent(span: &tracing::Span, headers: &mut HeaderMap) {
    // Never forward a client's stale value when there is no current OTel
    // context; an active attempt replaces it through the propagator below.
    // @joestump-agent 12/30/2026 - `tracestate` is dropped with it: it only
    //   has meaning beside the `traceparent` it came with, and inbound
    //   context is not extracted. `baggage` is left alone.
    headers.remove("traceparent");
    headers.remove("tracestate");
    let context = span.context();
    let mut carrier = HeaderInjector(headers);
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&context, &mut carrier);
    });
}

/// What one attempt takes with it.
struct Attempt {
    backend: Backend,
    method: &'static str,
    /// The path on the backend's base URL.
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
    stream: bool,
    safe_to_repeat: bool,
    adapter: Arc<dyn ProtocolAdapter>,
    span: tracing::Span,
    started: Instant,
}

/// Why an attempt failed before commit. The text is what the terminal
/// error and the log say; it never holds message content or a URL.
// Governing: SPEC-0001 REQ "Error Handling Standards"
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    ConnectFailed,
    ConnectTimedOut,
    ConnectionBroke,
    BodyReadFailed,
    InvalidApiKey,
    TimedOut,
    Status(u16),
    ErrorFrame,
    ErrorBodyTooLarge,
    FrameTooLarge,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Reason::ConnectFailed => "connect failed",
            Reason::ConnectTimedOut => "connect timed out",
            Reason::ConnectionBroke => "connection broke before commit",
            Reason::BodyReadFailed => "body read failed",
            Reason::InvalidApiKey => "api_key is not a valid header value",
            Reason::TimedOut => "no answer before the attempt timeout",
            Reason::Status(_) => "non-success status",
            Reason::ErrorFrame => "error frame before commit",
            Reason::ErrorBodyTooLarge => "error body over the limit",
            Reason::FrameTooLarge => "frame over the limit",
        }
    }

    /// The reason for the terminal error, with the status when there is one.
    fn describe(self) -> String {
        match self {
            Reason::Status(status) => format!("status {status}"),
            other => other.text().to_owned(),
        }
    }

    /// The stable class recorded as `error.type`; unlike `text`, this is a
    /// machine-readable value and never includes a backend or response body.
    fn error_type(self) -> &'static str {
        match self {
            Reason::ConnectFailed => "connect_failed",
            Reason::ConnectTimedOut => "connect_timeout",
            Reason::ConnectionBroke => "connection_broke",
            Reason::BodyReadFailed => "body_read_failed",
            Reason::InvalidApiKey => "invalid_api_key",
            Reason::TimedOut => "timeout",
            Reason::Status(_) => "http_status",
            Reason::ErrorFrame => "error_frame",
            Reason::ErrorBodyTooLarge => "error_body_too_large",
            Reason::FrameTooLarge => "frame_too_large",
        }
    }

    /// Reads the shared client's error.
    fn from_upstream(error: &UpstreamError) -> Reason {
        match error {
            UpstreamError::ConnectFailed { .. } => Reason::ConnectFailed,
            UpstreamError::ConnectTimedOut { .. } => Reason::ConnectTimedOut,
            UpstreamError::ConnectionBroke { .. } => Reason::ConnectionBroke,
            UpstreamError::BodyReadFailed { .. } => Reason::BodyReadFailed,
            UpstreamError::InvalidApiKey { .. } => Reason::InvalidApiKey,
        }
    }
}

/// An attempt that failed before it committed.
struct AttemptFailure {
    reason: Reason,
    /// The request went out and committed on sending, and then the
    /// connection broke before an answer.
    sent: bool,
}

/// The attempt's handover to the client.
struct Handed {
    /// The events the readings map to, in order.
    events: Vec<Event>,
    status: u16,
    /// The backend's headers, already filtered for the client.
    headers: HeaderMap,
    /// The bytes held before commit, then the frame or chunk that committed.
    first: Vec<u8>,
    /// The upstream to pass through after commit, and whether it is a
    /// stream of frames.
    rest: Option<(UpstreamResponse, bool)>,
    /// The frames of the committing chunk that came after the frame that
    /// committed. They are content the client is owed; dropping them cuts
    /// the stream short.
    after: Vec<Vec<u8>>,
    /// The splitter that was reading the committed stream, with whatever
    /// partial frame it holds. The tail carries on with it: a fresh one
    /// would split the chunk that completes that partial frame wrong.
    splitter: Option<crate::adapters::sse::Splitter>,
}

/// The rest of a committed response: whatever the backend sends goes to
/// the client unchanged, until the backend ends the response or the stream
/// breaks. The reservation travels in the stream, so a client that hangs
/// up mid-stream drops it and the backend's count drops with it.
struct Tail {
    response: Option<UpstreamResponse>,
    splitter: Option<crate::adapters::sse::Splitter>,
    streamed: bool,
    status: u16,
    adapter: Arc<dyn ProtocolAdapter>,
    /// Frames already split from a chunk, waiting to be forwarded.
    buffered: VecDeque<Vec<u8>>,
    /// Held for its `Drop` and never read.
    #[allow(dead_code)]
    reservation: Option<Reservation>,
    /// Structural response metadata continues to be read after commit, so
    /// usage and finish reasons in the final frames reach the attempt span.
    response_trace: ResponseTrace,
    /// The last owner of the attempt span while its upstream tail is live.
    attempt_span: tracing::Span,
}

impl Tail {
    /// The next bytes to forward. `None` ends the body cleanly; an error
    /// ends it the way the upstream did, without inventing a byte.
    async fn next(&mut self) -> Option<Result<axum::body::Bytes, std::io::Error>> {
        loop {
            if let Some(frame) = self.buffered.pop_front() {
                return Some(Ok(axum::body::Bytes::from(frame)));
            }
            // The upstream is taken out for the read and put back if it
            // goes on, so an end or an error drops it; with none left, the
            // response is over.
            let mut response = self.response.take()?;
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let frames = self.frames_of(&chunk);
                    match frames {
                        Frames::Raw => {
                            self.response = Some(response);
                            return Some(Ok(axum::body::Bytes::from(chunk)));
                        }
                        Frames::Split(frames) => {
                            let ended = self.ends_with_end(&frames);
                            self.buffered.extend(frames);
                            if !ended {
                                self.response = Some(response);
                            }
                        }
                    }
                }
                Ok(None) => {
                    let last = self
                        .splitter
                        .as_mut()
                        .and_then(|splitter| splitter.finish().ok().flatten());
                    if let Some(last) = last {
                        let reading = self.adapter.read_frame(self.status, &last);
                        self.response_trace.observe(&last, &self.attempt_span);
                        self.response_trace
                            .observe_reading(&reading, &self.attempt_span);
                        self.buffered.push_back(last);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        reason = Reason::from_upstream(&error).text(),
                        "stream broke after commit"
                    );
                    return Some(Err(std::io::Error::other("the backend's stream broke off")));
                }
            }
        }
    }

    /// The frames a chunk holds after commit. A frame over the limit
    /// after commit is no reason to end the response: from then on the
    /// bytes pass as they come.
    fn frames_of(&mut self, chunk: &[u8]) -> Frames {
        if !self.streamed {
            return Frames::Raw;
        }
        let Some(splitter) = self.splitter.as_mut() else {
            return Frames::Raw;
        };
        match splitter.push(chunk) {
            Ok(frames) => Frames::Split(frames),
            Err(_) => {
                self.splitter = None;
                Frames::Raw
            }
        }
    }

    /// Forwards every frame, and says whether one of them was the
    /// protocol's end marker, after which the response is over and the
    /// upstream is let go. An error frame is not an end: after commit it
    /// passes through unchanged.
    // Governing: SPEC-0001 REQ "Errors After Commit Pass Through Unchanged"
    fn ends_with_end(&mut self, frames: &[Vec<u8>]) -> bool {
        let mut ended = false;
        for frame in frames {
            let reading = self.adapter.read_frame(self.status, frame);
            self.response_trace.observe(frame, &self.attempt_span);
            self.response_trace
                .observe_reading(&reading, &self.attempt_span);
            if reading.effect == Effect::End {
                ended = true;
            }
        }
        ended
    }
}

/// The body after commit: a stream that reads the tail when polled and
/// nowhere else. It holds the tail, and so the reservation, between polls;
/// dropping the stream, which is what a client disconnect does, drops both.
struct TailStream {
    tail: Option<Tail>,
    /// The read under way. The tail lives inside it until the read ends.
    reading: Option<TailRead>,
}

/// One step of the tail: the next bytes, an error, or the end.
type TailStep = Option<Result<axum::body::Bytes, std::io::Error>>;

/// A read under way: one step, then the tail it came from.
type TailRead = Pin<Box<dyn Future<Output = (TailStep, Tail)> + Send>>;

impl tokio_stream::Stream for TailStream {
    type Item = Result<axum::body::Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.reading.is_none() {
            let Some(tail) = this.tail.take() else {
                return Poll::Ready(None);
            };
            this.reading = Some(Box::pin(async move {
                let mut tail = tail;
                let step = tail.next().await;
                (step, tail)
            }));
        }
        let Some(reading) = this.reading.as_mut() else {
            return Poll::Ready(None);
        };
        match reading.as_mut().poll(cx) {
            Poll::Ready((step, tail)) => {
                this.reading = None;
                let ended = match &step {
                    None => true,
                    Some(Err(_)) => true,
                    Some(Ok(_)) => false,
                };
                if !ended {
                    this.tail = Some(tail);
                }
                Poll::Ready(step)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Keeps the request span alive for the entire response body lifetime. The
/// span is never entered, so tracing-opentelemetry ends it when this last
/// owner drops, rather than when `handle` returns.
struct SpanBody {
    inner: Body,
    _span: tracing::Span,
}

impl http_body::Body for SpanBody {
    type Data = <Body as http_body::Body>::Data;
    type Error = <Body as http_body::Body>::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.get_mut().inner).poll_frame(cx)
    }
}

fn with_request_span(response: Response, span: tracing::Span) -> Response {
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(SpanBody {
            inner: body,
            _span: span,
        }),
    )
}

/// What a chunk held after commit.
enum Frames {
    /// Bytes to forward as they came.
    Raw,
    /// Whole frames, each read once.
    Split(Vec<Vec<u8>>),
}

// Governing: SPEC-0001 REQ "Concurrency Safety"
impl Dispatch for Proxy {
    /// The attempt runs inside this future. The listener drops it when the
    /// client goes away, which drops the upstream request and the
    /// reservation; nothing is spawned, so no task outlives the request.
    fn dispatch(&self, accepted: Accepted) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let proxy = self.clone();
        Box::pin(async move { proxy.handle(accepted).await })
    }
}

#[cfg(test)]
mod tests {
    use super::{Proxy, path_for, session_key};
    use crate::adapters::ProtocolAdapter as _;
    use crate::adapters::chat::Chat;
    use crate::adapters::testing::NotRepeatable;
    use crate::testing::{Action, BackendServer, End, Harness, Reply, WAIT, config as test_config};
    use crate::transport::Accepted;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{
        InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor, SpanData,
    };
    use tracing_subscriber::layer::SubscriberExt as _;

    const ROLE: &[u8] =
        b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n";
    const CONTENT: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n";
    const KEEPALIVE: &[u8] = b": keep-alive\n\n";
    const ERROR_FRAME: &[u8] =
        b"data: {\"error\":{\"message\":\"decoder failed\",\"type\":\"server_error\"}}\n\n";
    const DONE: &[u8] = b"data: [DONE]\n\n";
    const OVERLOADED: &[u8] = b"{\"error\":{\"message\":\"overloaded\",\"type\":\"server_error\"}}";

    /// A chat request with a vendor field and a big number, so a test can
    /// check what the backend received digit for digit.
    const CHAT: &str = concat!(
        r#"{"model":"qwen", "stream":STREAM, "reasoning_effort":"low","#,
        "\n",
        r#" "seed": 12345678901234567890123, "x_vendor": {"a": [1, 2.0e2, null], "s":"x\"y"}, "#,
        r#""messages":[{"role":"user","content":"hello"}]}"#
    );

    fn body(stream: bool) -> String {
        CHAT.replace("STREAM", if stream { "true" } else { "false" })
    }

    /// The frames a backend sent, joined.
    fn joined(frames: &[&[u8]]) -> Vec<u8> {
        frames.iter().flat_map(|f| f.iter().copied()).collect()
    }

    /// Reads a response's body chunk by chunk; a body that breaks off
    /// returns what arrived before the error.
    async fn bytes_of(mut response: reqwest::Response) -> Vec<u8> {
        let mut out = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            out.extend_from_slice(&chunk);
        }
        out
    }

    /// Waits until `condition` holds, or panics.
    async fn until(what: &str, condition: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !condition() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// A chat configuration with `a` then `b`, both serving `qwen`.
    fn chat_config(a: &BackendServer, b: &BackendServer) -> crate::config::Config {
        test_config(
            vec![a.config(&["qwen"], None), b.config(&["qwen"], None)],
            "static-priority",
        )
    }

    /// Two scripted backends, `a` and `b`.
    async fn pair(a: Vec<Action>, b: Vec<Action>) -> (BackendServer, BackendServer) {
        let first = BackendServer::start("a", a).await;
        let second = BackendServer::start("b", b).await;
        (first, second)
    }

    /// A stream that answers content and ends.
    fn good_stream() -> Action {
        Action::Reply(Reply::stream(&[ROLE, CONTENT, DONE]))
    }

    fn recording_provider() -> (SdkTracerProvider, InMemorySpanExporter) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
            .build();
        (provider, exporter)
    }

    fn traced_subscriber(provider: &SdkTracerProvider) -> impl tracing::Subscriber + Send + Sync {
        let tracer = provider.tracer("switchman-proxy-test");
        tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer))
    }

    fn finished(exporter: &InMemorySpanExporter) -> Vec<SpanData> {
        exporter.get_finished_spans().expect("finished spans")
    }

    fn attribute<'a>(span: &'a SpanData, key: &str) -> Option<&'a opentelemetry::Value> {
        span.attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == key)
            .map(|attribute| &attribute.value)
    }

    // Governing: SPEC-0004 REQ "No Message Content in Span Attributes"
    //
    // @joestump-agent 12/30/2026 - Roles outside system|user|assistant|tool
    //   are client-controlled text and are folded into `other`.
    #[test]
    fn the_role_census_folds_unknown_roles_into_other() {
        use super::role_census;
        use crate::adapters::RoleCount;
        let role = |role: &str, count: usize| RoleCount {
            role: role.to_owned(),
            count,
        };
        assert_eq!(
            role_census(&[role("system", 1), role("user", 2)]),
            "system:1,user:2"
        );
        assert_eq!(
            role_census(&[
                role("developer", 1),
                role("user", 1),
                role("whatever-i-like", 3),
                role("tool", 1)
            ]),
            "other:4,user:1,tool:1"
        );
    }

    fn string_attribute(span: &SpanData, key: &str) -> Option<String> {
        attribute(span, key).map(|value| value.as_str().into_owned())
    }

    fn named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
        spans
            .iter()
            .find(|span| span.name == name)
            .unwrap_or_else(|| panic!("missing span {name}: {spans:?}"))
    }

    #[tokio::test]
    async fn a_reset_after_a_role_only_frame_fails_over_and_the_client_gets_b_frames_alone() {
        let (a, b) = pair(
            vec![Action::Reply(Reply::stream(&[ROLE]).ending(End::Reset))],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(
            got,
            joined(&[ROLE, CONTENT, DONE]),
            "one role frame, from b"
        );
        assert_eq!(a.requests().len(), 1);
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_reset_before_any_body_byte_fails_over_for_a_response_that_is_not_streamed() {
        let (a, b) = pair(
            vec![Action::Reply(Reply::new(200, b"").ending(End::Reset))],
            vec![Action::Reply(Reply::new(200, b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}],\"usage\":{\"prompt_tokens\":3}}"))],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post("/v1/chat/completions", &body(false), &[])
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert!(got.starts_with(
            b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]"
        ));
        assert_eq!(a.requests().len(), 1);
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_stream_that_ends_with_no_content_completes_and_the_held_frames_are_forwarded() {
        let (a, b) = pair(
            vec![Action::Reply(Reply::stream(&[ROLE, KEEPALIVE, DONE]))],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[ROLE, KEEPALIVE, DONE]));
        assert!(b.requests().is_empty(), "no failover on a clean end");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_keepalive_then_a_broken_connection_fails_over_without_a_commit() {
        // A keepalive is a neutral frame: it is held, never commits. The
        // reset that follows it ends the attempt before commit, so the
        // machine fails over and the client gets `b`'s frames alone.
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::stream(&[KEEPALIVE])
                    .ending(End::Reset)
                    .then_after(std::time::Duration::from_millis(300)),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[ROLE, CONTENT, DONE]), "the frames of b");
        assert_eq!(a.requests().len(), 1);
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_400_answer_reaches_the_client_unchanged_and_no_other_backend_is_contacted() {
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::new(
                    400,
                    b"{\"error\":{\"message\":\"bad request\",\"type\":\"invalid_request_error\"}}",
                )
                .with("x-request-id", "req-1"),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        for stream in [true, false] {
            let response = harness
                .post("/v1/chat/completions", &body(stream), &[])
                .await;
            assert_eq!(response.status().as_u16(), 400);
            assert_eq!(response.headers().get("x-request-id").unwrap(), "req-1");
            let got = bytes_of(response).await;
            assert_eq!(
                got,
                b"{\"error\":{\"message\":\"bad request\",\"type\":\"invalid_request_error\"}}"
                    as &[u8]
            );
        }
        assert_eq!(a.requests().len(), 2);
        assert!(b.requests().is_empty(), "the answer committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_not_streamed_body_split_across_chunks_reaches_the_client_whole() {
        // One JSON object delivered as three HTTP chunks: the first byte
        // commits, and the rest of the object rides to the client digit
        // for digit, so the usage at its end is not lost behind a chunk
        // boundary.
        let whole = b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}";
        let split = whole.len() / 3;
        let (a, b) = pair(
            vec![Action::Reply(Reply {
                status: 200,
                headers: Vec::new(),
                chunks: vec![
                    (std::time::Duration::ZERO, whole[..split].to_vec()),
                    (std::time::Duration::ZERO, whole[split..2 * split].to_vec()),
                    (std::time::Duration::ZERO, whole[2 * split..].to_vec()),
                ],
                end: End::Close,
                pause: std::time::Duration::ZERO,
            })],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post("/v1/chat/completions", &body(false), &[])
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, whole.as_slice());
        assert!(b.requests().is_empty(), "committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_not_streamed_body_that_breaks_after_it_committed_reaches_the_client_as_it_began() {
        // The first byte commits, and then the backend resets. What the
        // client is owed is the committed backend's answer: its status, its
        // headers, and the bytes it sent — not an error document switchman
        // writes after the commit.
        let part = b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]";
        let (a, b) = pair(
            vec![Action::Reply(Reply {
                status: 200,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                chunks: vec![(std::time::Duration::ZERO, part.to_vec())],
                end: End::Reset,
                pause: std::time::Duration::from_millis(300),
            })],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post("/v1/chat/completions", &body(false), &[])
            .await;
        assert_eq!(response.status().as_u16(), 200, "committed to a");
        let got = bytes_of(response).await;
        assert_eq!(got, part.as_slice());
        assert!(
            !got.starts_with(b"{\"error\""),
            "no fabricated error: {got:?}"
        );
        assert!(b.requests().is_empty(), "committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_503_answer_fails_over_to_the_next_candidate() {
        let (a, b) = pair(
            vec![Action::Reply(Reply::new(503, OVERLOADED))],
            vec![
                good_stream(),
                Action::Reply(Reply::new(
                    200,
                    b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}],\"usage\":{\"prompt_tokens\":3}}",
                )),
            ],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        // Streamed first: the whole script of `b` serves the first request.
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[ROLE, CONTENT, DONE]));
        // Then not streamed: `b`'s last action repeats, a whole body.
        let response = harness
            .post("/v1/chat/completions", &body(false), &[])
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert!(got.starts_with(
            b"{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]"
        ));
        assert_eq!(a.requests().len(), 2);
        assert_eq!(b.requests().len(), 2);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_302_answer_is_not_followed_and_fails_over() {
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::new(302, b"").with("location", "/elsewhere"),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn eight_simultaneous_requests_over_four_idle_backends_reach_each_twice() {
        let mut backends = Vec::new();
        for name in ["w", "x", "y", "z"] {
            backends.push(BackendServer::start(name, vec![Action::HoldOpen]).await);
        }
        let entries = backends
            .iter()
            .map(|backend| backend.config(&["qwen"], None))
            .collect();
        let harness = Harness::start(
            vec![Box::new(Chat)],
            test_config(entries, "least-in-flight"),
        )
        .await;
        let mut held = Vec::new();
        for _ in 0..8 {
            let url = harness.url("/v1/chat/completions");
            let body = body(true);
            held.push(tokio::spawn(async move {
                reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap()
                    .post(url)
                    .body(body)
                    .send()
                    .await
                    .unwrap()
            }));
        }
        let total = || backends.iter().map(|b| b.requests().len()).sum::<usize>();
        until("eight requests arrive", || total() == 8).await;
        // Let any misrouted ninth connection show up before counting.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        for backend in &backends {
            assert_eq!(backend.requests().len(), 2, "{}", backend.name);
        }
        assert_eq!(harness.state.in_flight(), vec![2, 2, 2, 2]);
        // Aborting each task drops its response, as a client hanging up
        // does; every backend then sees the peer go away.
        for task in held {
            task.abort();
        }
        harness.released().await;
    }

    #[tokio::test]
    async fn every_candidate_failing_before_commit_yields_one_error_naming_each() {
        let a = BackendServer::refused("a").await;
        let b = BackendServer::start("b", vec![Action::Reply(Reply::new(503, OVERLOADED))]).await;
        let mut config = chat_config(&a, &b);
        config.routing.retries_per_candidate = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        for stream in [true, false] {
            let response = harness
                .post("/v1/chat/completions", &body(stream), &[])
                .await;
            assert_eq!(response.status().as_u16(), 502);
            let got = String::from_utf8(bytes_of(response).await).unwrap();
            let json: serde_json::Value = serde_json::from_str(&got).unwrap();
            assert_eq!(json["error"]["code"], "candidates_exhausted", "{got}");
            let message = json["error"]["message"].as_str().unwrap();
            assert!(
                message.contains("a: ") && message.contains("b: status 503"),
                "{message}"
            );
            assert!(!got.contains("127.0.0.1"), "no address in the error: {got}");
        }
        // One retry per candidate: two attempts on each for the first
        // request. The third failure on b opens its breaker, so the retry
        // of the second request is skipped, and a's breaker, opened by its
        // own three failures, keeps a out of the candidates altogether.
        assert_eq!(b.requests().len(), 3);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_client_that_closes_before_commit_cancels_the_attempt_and_no_other_candidate_is_tried()
     {
        let (a, b) = pair(vec![Action::HoldOpen], vec![good_stream()]).await;
        let mut config = chat_config(&a, &b);
        config.routing.attempt_timeout_seconds = 60;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let url = harness.url("/v1/chat/completions");
        let body = body(true);
        let client = tokio::spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .body(body)
                .send()
                .await
                .unwrap()
        });
        a.wait_for_requests(1).await;
        assert_eq!(a.open_connections(), 1);
        assert_eq!(harness.state.in_flight(), vec![1, 0]);
        // The client hangs up before any byte came back.
        client.abort();
        until("the upstream request is cancelled", || {
            a.open_connections() == 0
        })
        .await;
        assert!(b.requests().is_empty(), "no further candidate is tried");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_client_that_closes_after_commit_releases_the_reservation() {
        // `a` sends a role-only frame and a content frame, which commits,
        // and then holds the stream open: the reservation travels in the
        // body, and the client hanging up mid-stream must drop it.
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::stream(&[ROLE, CONTENT]).ending(End::HoldOpen),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let mut response = response;
        // The held frame and the one that committed arrive together.
        let first = response.chunk().await.unwrap().unwrap();
        assert_eq!(&first[..], joined(&[ROLE, CONTENT]).as_slice());
        assert_eq!(harness.state.in_flight(), vec![1, 0], "committed to a");
        // The client hangs up mid-stream: the reservation drops with it.
        drop(response);
        until("the reservation is released", || {
            harness.state.in_flight() == vec![0, 0]
        })
        .await;
        assert!(b.requests().is_empty(), "committed to a, never failed over");
        harness.released().await;
    }

    #[tokio::test]
    async fn an_attempt_that_exceeds_the_attempt_timeout_fails_over() {
        let (a, b) = pair(vec![Action::HoldOpen], vec![good_stream()]).await;
        let mut config = chat_config(&a, &b);
        config.routing.attempt_timeout_seconds = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let started = std::time::Instant::now();
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn an_error_frame_after_commit_passes_through_unchanged() {
        let (a, b) = pair(
            vec![Action::Reply(Reply::stream(&[CONTENT, ERROR_FRAME, DONE]))],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[CONTENT, ERROR_FRAME, DONE]));
        assert!(b.requests().is_empty());
        harness.released().await;
    }

    #[tokio::test]
    async fn a_stream_that_breaks_after_commit_ends_without_a_fabricated_body() {
        // The reset waits for the frames to have been read: a reset that
        // overtakes them hides the content, nothing commits, and failing
        // over to `b` is then the right answer.
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::stream(&[ROLE, CONTENT])
                    .ending(End::Reset)
                    .then_after(std::time::Duration::from_millis(300)),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        // The body ends the way the upstream did: with what it sent and
        // nothing else, and no error document in its place.
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[ROLE, CONTENT]));
        assert!(!got.starts_with(b"{\"error\""));
        assert!(b.requests().is_empty(), "committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn the_backend_receives_the_rewritten_model_and_the_unknown_fields_digit_for_digit() {
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let mut entry = a.config(&["qwen"], Some("key-a"));
        entry.models[0].upstream = Some("qwen-upstream".to_owned());
        let harness = Harness::start(
            vec![Box::new(Chat)],
            test_config(vec![entry, b.config(&["qwen"], None)], "static-priority"),
        )
        .await;
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[
                    ("authorization", "Bearer the-clients-token"),
                    ("cookie", "session=s3cr3t"),
                    ("x-session-id", "abc"),
                    ("accept", "text/event-stream"),
                    ("connection", "keep-alive"),
                    ("keep-alive", "timeout=5"),
                ],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        let seen = a.requests();
        assert_eq!(seen.len(), 1);
        let seen = &seen[0];
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.path, "/v1/chat/completions");
        let sent = String::from_utf8(seen.body.clone()).unwrap();
        assert!(sent.contains(r#""model":"qwen-upstream""#), "{sent}");
        // The number is not round-tripped through a float, and the unknown
        // field keeps its text as sent. Whitespace between top-level fields
        // may change; inside a value nothing does.
        assert!(sent.contains(r#""seed":12345678901234567890123"#), "{sent}");
        assert!(
            sent.contains(r#""x_vendor":{"a": [1, 2.0e2, null], "s":"x\"y"}"#),
            "{sent}"
        );
        assert!(sent.contains(r#""content":"hello""#), "{sent}");
        assert!(sent.contains(r#""reasoning_effort":"low""#), "{sent}");
        // The backend's own credential replaces the client's; the client's
        // cookie, its connection fields and its token never leave switchman.
        assert_eq!(seen.header("authorization"), ["Bearer key-a"]);
        assert!(seen.header("cookie").is_empty(), "{seen:?}");
        assert!(seen.header("connection").is_empty(), "{seen:?}");
        assert!(seen.header("keep-alive").is_empty(), "{seen:?}");
        assert!(!format!("{seen:?}").contains("the-clients-token"));
        assert_eq!(seen.header("x-session-id"), ["abc"]);
        assert_eq!(seen.header("accept"), ["text/event-stream"]);
        harness.released().await;
    }

    #[tokio::test]
    async fn the_client_receives_neither_set_cookie_nor_access_control_fields() {
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::stream(&[CONTENT, DONE])
                    .with("set-cookie", "backend=1; Path=/")
                    .with("access-control-allow-origin", "*")
                    .with("access-control-allow-headers", "authorization")
                    .with("x-request-id", "req-9"),
            )],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert!(response.headers().get("set-cookie").is_none());
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
        assert!(
            response
                .headers()
                .get("access-control-allow-headers")
                .is_none()
        );
        assert_eq!(response.headers().get("x-request-id").unwrap(), "req-9");
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        let _ = bytes_of(response).await;
        harness.released().await;
    }

    #[tokio::test]
    async fn a_base_url_that_ends_in_the_version_segment_is_not_doubled() {
        let (a, _b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let mut entry = a.config(&["qwen"], None);
        entry.url = format!("http://{}/v1", a.address);
        let harness = Harness::start(
            vec![Box::new(Chat)],
            test_config(vec![entry], "static-priority"),
        )
        .await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert_eq!(a.requests()[0].path, "/v1/chat/completions");
        assert_eq!(
            path_for("http://h:1", "/v1/chat/completions"),
            "/v1/chat/completions"
        );
        assert_eq!(path_for("http://h:1/v1", "/echo"), "/echo");
        assert_eq!(path_for("http://h:1/api/v1/", "/v1/models"), "/models");
        harness.released().await;
    }

    #[tokio::test]
    async fn an_origin_header_is_refused_before_any_backend_is_contacted() {
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("origin", "https://example.com")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 403);
        assert!(a.requests().is_empty() && b.requests().is_empty());
        harness.released().await;
    }

    fn echo_harness(a: &BackendServer, b: &BackendServer) -> crate::config::Config {
        test_config(
            vec![a.config(&["echo"], None), b.config(&["echo"], None)],
            "static-priority",
        )
    }

    const ECHO: &str = r#"{"target":"echo","messages":["hi"]}"#;
    const ECHO_DELTA: &[u8] = b"{\"kind\":\"delta\",\"text\":\"hi\"}\n\n";
    const ECHO_END: &[u8] = b"{\"kind\":\"end\"}\n\n";

    #[tokio::test]
    async fn a_request_that_is_not_safe_to_repeat_commits_on_sending() {
        // The backend took the request and closed without an answer: the
        // client gets an error, and b is not contacted.
        let (a, b) = pair(
            vec![Action::Reset],
            vec![Action::Reply(Reply::stream(&[ECHO_DELTA, ECHO_END]))],
        )
        .await;
        let harness = Harness::start(
            vec![Box::new(NotRepeatable::default())],
            echo_harness(&a, &b),
        )
        .await;
        let response = harness.post("/echo", ECHO, &[]).await;
        assert_eq!(response.status().as_u16(), 502);
        let got = String::from_utf8(bytes_of(response).await).unwrap();
        assert!(got.contains("upstream_error"), "{got}");
        assert_eq!(a.requests().len(), 1, "started once");
        assert!(b.requests().is_empty(), "not sent again");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_request_that_is_not_safe_to_repeat_still_fails_over_from_a_refused_connect() {
        let a = BackendServer::refused("a").await;
        let b = BackendServer::start(
            "b",
            vec![Action::Reply(Reply::stream(&[ECHO_DELTA, ECHO_END]))],
        )
        .await;
        let harness = Harness::start(
            vec![Box::new(NotRepeatable::default())],
            echo_harness(&a, &b),
        )
        .await;
        let response = harness.post("/echo", ECHO, &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ECHO_DELTA, ECHO_END]));
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn no_backend_serving_the_model_is_404_and_no_backend_is_contacted() {
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let harness = Harness::start(
            vec![Box::new(Chat)],
            test_config(
                vec![a.config(&["llama"], None), b.config(&["other"], None)],
                "static-priority",
            ),
        )
        .await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 404);
        let got = String::from_utf8(bytes_of(response).await).unwrap();
        assert!(got.contains("model_not_found"), "{got}");
        assert!(a.requests().is_empty() && b.requests().is_empty());
        harness.released().await;
    }

    #[tokio::test]
    async fn an_open_breaker_leaves_a_backend_out_of_the_candidates_and_names_it() {
        let (a, b) = pair(vec![Action::Reset], vec![good_stream()]).await;
        let mut config = chat_config(&a, &b);
        config.breaker.failures = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        // One failure opens a's breaker; the request fails over to b.
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert_eq!((a.requests().len(), b.requests().len()), (1, 1));
        // a's breaker is open: the next request's candidates are [b] alone.
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert_eq!((a.requests().len(), b.requests().len()), (1, 2));
        harness.released().await;
        // The harness holds the tracing lock until dropped; let it go before
        // the next one starts.
        drop(harness);
        // With a alone configured, an open breaker leaves nothing eligible:
        // no attempt is made and the error names a and why.
        let (a, _b) = pair(vec![Action::Reset], vec![good_stream()]).await;
        let mut config = test_config(vec![a.config(&["qwen"], None)], "static-priority");
        config.breaker.failures = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 502);
        let _ = bytes_of(response).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 503);
        let got = String::from_utf8(bytes_of(response).await).unwrap();
        assert!(
            got.contains("no_eligible_backend") && got.contains("a: breaker_open"),
            "{got}"
        );
        assert_eq!(
            a.requests().len(),
            1,
            "the second request attempted nothing"
        );
        harness.released().await;
    }

    #[tokio::test]
    async fn the_reservation_moves_to_the_next_candidate_before_it_is_contacted() {
        let (a, b) = pair(vec![Action::Reset], vec![Action::HoldOpen]).await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let url = harness.url("/v1/chat/completions");
        let body = body(true);
        let client = tokio::spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .body(body)
                .send()
                .await
                .unwrap()
        });
        b.wait_for_requests(1).await;
        assert_eq!(harness.state.in_flight(), vec![0, 1]);
        client.abort();
        harness.released().await;
    }

    #[tokio::test]
    async fn a_model_on_one_backend_routers_there_and_records_nothing_else() {
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let harness = Harness::start(
            vec![Box::new(Chat)],
            test_config(
                vec![a.config(&["llama"], None), b.config(&["qwen"], None)],
                "static-priority",
            ),
        )
        .await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert!(a.requests().is_empty());
        assert_eq!(b.requests().len(), 1);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_held_line_after_commit_is_not_cut_by_the_attempt_timeout() {
        let (a, b) = pair(
            vec![Action::Reply(Reply {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
                chunks: vec![
                    (std::time::Duration::ZERO, ROLE.to_vec()),
                    (std::time::Duration::ZERO, CONTENT.to_vec()),
                    (std::time::Duration::from_millis(1500), DONE.to_vec()),
                ],
                end: End::Close,
                pause: std::time::Duration::ZERO,
            })],
            vec![good_stream()],
        )
        .await;
        let mut config = chat_config(&a, &b);
        config.routing.attempt_timeout_seconds = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert!(b.requests().is_empty());
        harness.released().await;
    }

    #[tokio::test]
    async fn frames_in_the_committing_chunk_go_to_the_client_in_order() {
        // One HTTP chunk carries the role frame (which is held), the
        // content frame that commits, and the end marker: every frame of
        // the chunk reaches the client, in order, none dropped at commit.
        let all = joined(&[ROLE, CONTENT, DONE]);
        let (a, b) = pair(
            vec![Action::Reply(Reply::stream_in_one_chunk(&[
                ROLE, CONTENT, DONE,
            ]))],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, all, "the end marker after the commit is not lost");
        assert!(b.requests().is_empty(), "committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn a_frame_split_across_chunks_after_the_commit_is_reassembled() {
        // The first chunk commits on the content frame and ends partway
        // through the end marker; the rest of the marker arrives in the
        // next chunk. The tail carries on with the splitter that was
        // reading the stream: a fresh one would forward the second chunk
        // as a frame missing its beginning.
        let mut first = joined(&[ROLE, CONTENT]);
        first.extend_from_slice(&DONE[..8]);
        let second = DONE[8..].to_vec();
        let (a, b) = pair(
            vec![Action::Reply(Reply {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
                chunks: vec![
                    (std::time::Duration::ZERO, first),
                    (std::time::Duration::ZERO, second),
                ],
                end: End::Close,
                pause: std::time::Duration::ZERO,
            })],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let got = bytes_of(response).await;
        assert_eq!(got, joined(&[ROLE, CONTENT, DONE]));
        assert!(b.requests().is_empty(), "committed to a");
        harness.released().await;
    }

    #[tokio::test]
    async fn the_attempt_timeout_does_not_fail_over_a_request_committed_on_sending() {
        // A request that is not safe to repeat commits when it is sent:
        // the attempt timeout must not fire after the send and fail the
        // attempt over, because a retry would send the request twice. The
        // first chunk here is slower than the attempt timeout.
        let delayed = Reply {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks: vec![
                (std::time::Duration::from_millis(1500), ECHO_DELTA.to_vec()),
                (std::time::Duration::ZERO, ECHO_END.to_vec()),
            ],
            end: End::Close,
            pause: std::time::Duration::ZERO,
        };
        let (a, b) = pair(
            vec![Action::Reply(delayed)],
            vec![Action::Reply(Reply::stream(&[ECHO_DELTA, ECHO_END]))],
        )
        .await;
        let mut config = echo_harness(&a, &b);
        config.routing.attempt_timeout_seconds = 1;
        let harness = Harness::start(vec![Box::new(NotRepeatable::default())], config).await;
        let response = harness.post("/echo", ECHO, &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ECHO_DELTA, ECHO_END]));
        assert_eq!(a.requests().len(), 1, "sent once");
        assert!(
            b.requests().is_empty(),
            "committed on sending: never sent to another backend"
        );
        harness.released().await;
    }

    #[test]
    fn the_session_key_is_the_first_configured_header_with_a_usable_value() {
        use axum::http::HeaderMap;
        let mut headers = HeaderMap::new();
        headers.insert("x-conversation", "".parse().unwrap());
        headers.insert("x-session-id", "s1".parse().unwrap());
        headers.insert("x-user", "u1".parse().unwrap());
        let names = vec![
            "x-conversation".to_string(),
            "x-session-id".to_string(),
            "x-user".to_string(),
        ];
        // The empty value is skipped; the next header with a value names
        // the session, and later headers never get a look.
        assert_eq!(session_key(&headers, &names).as_deref(), Some("s1"));
        // A missing header is skipped too.
        let names = vec!["x-missing".to_string(), "x-user".to_string()];
        assert_eq!(session_key(&headers, &names).as_deref(), Some("u1"));
        // A value longer than 256 bytes leaves the request without a
        // session.
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "x".repeat(257).parse().unwrap());
        let names = vec!["x-session-id".to_string()];
        assert_eq!(session_key(&headers, &names), None);
        // No configured header carried means no session.
        let headers = HeaderMap::new();
        assert_eq!(session_key(&headers, &names), None);
    }

    // Governing: SPEC-0001 REQ "Session Pinning"
    //
    // @joestump-agent 12/30/2026 - Added for issue #25: the pin table fed by
    //   `record_pin` on commit and read by `route`, exercised end to end over
    //   the real proxy so the lookup, the reorder and the recording are all
    //   in one path.

    #[tokio::test]
    async fn a_session_is_pinned_to_the_backend_that_served_it() {
        // `a` answers a role-only frame and then resets, so the first request
        // fails over to `b`, which commits and serves the session. The pin is
        // recorded on `b`, so the next request of the session is routed to `b`
        // first even though `a` is the first candidate in config order.
        let (a, b) = pair(
            vec![Action::Reply(Reply::stream(&[ROLE]).ending(End::Reset))],
            vec![good_stream()],
        )
        .await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        harness.released().await;
        assert_eq!(a.requests().len(), 1);
        assert_eq!(b.requests().len(), 1);
        // The second request carries the same session. The pin holds `b`, so
        // `b` is tried first and `a` is never contacted again.
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        harness.released().await;
        assert_eq!(
            a.requests().len(),
            1,
            "the pin holds b, so a is not retried"
        );
        assert_eq!(
            b.requests().len(),
            2,
            "b served both requests of the session"
        );
    }

    #[tokio::test]
    async fn a_busy_pinned_backend_spills_the_session_to_another() {
        // `spill_in_flight` is 1, so a pinned backend one request ahead of the
        // least busy one spills the session. `a` commits and holds its stream
        // open, leaving it busy; the next request of the session spills to `b`.
        let (a, b) = pair(
            vec![Action::Reply(
                Reply::stream(&[ROLE, CONTENT]).ending(End::HoldOpen),
            )],
            vec![good_stream()],
        )
        .await;
        let mut config = chat_config(&a, &b);
        config.session.spill_in_flight = 1;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let held = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(held.status().as_u16(), 200);
        let mut held = held;
        // The held frame and the one that committed arrive together, and the
        // commit records the pin on `a`, which keeps its request in flight.
        let first = held.chunk().await.unwrap().unwrap();
        assert_eq!(&first[..], joined(&[ROLE, CONTENT]).as_slice());
        until("a holds the session's one request in flight", || {
            harness.state.in_flight() == vec![1, 0]
        })
        .await;
        // The pin is on `a`, but `a` is busy, so the session spills to `b`.
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert_eq!(b.requests().len(), 1, "the session spilled to b");
        assert_eq!(a.requests().len(), 1, "a served the first request");
        // Hanging up ends `a`'s stream and releases its reservation.
        drop(held);
        harness.released().await;
    }

    /// A handle for the captured log lines: every write lands in the same
    /// buffer, which the test reads once the request is done.
    #[derive(Clone)]
    struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log capture lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_session_keeps_its_pin_when_its_backend_is_a_little_busier() {
        // `spill_in_flight` is 2, so a backend one request ahead of the least
        // busy one still keeps the session: the wait is shorter than the
        // re-prefill. `a` commits the first request and holds its stream open,
        // leaving it one ahead, and the next request of the session still goes
        // to `a` rather than spilling to `b`.
        let (a, b) = pair(
            vec![
                Action::Reply(Reply::stream(&[ROLE, CONTENT]).ending(End::HoldOpen)),
                good_stream(),
            ],
            vec![good_stream()],
        )
        .await;
        let mut config = chat_config(&a, &b);
        config.session.spill_in_flight = 2;
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let mut held = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(held.status().as_u16(), 200);
        let _first = held.chunk().await.unwrap().unwrap();
        until("a holds the session's request in flight", || {
            harness.state.in_flight() == vec![1, 0]
        })
        .await;
        // The pin is on `a`, and `a` is only one ahead of `b`, below the
        // threshold of 2, so the session is kept on `a`.
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert_eq!(a.requests().len(), 2, "a kept the session");
        assert_eq!(b.requests().len(), 0, "b was never contacted");
        // Hanging up ends `a`'s held stream.
        drop(held);
        harness.released().await;
    }

    #[tokio::test]
    async fn a_pin_is_unavailable_when_its_backend_is_left_out() {
        // `a` commits the first request of the session, so the pin is on `a`.
        // The next request carries no session: `a` is tried first, fails
        // before commit, and the one failure opens `a`'s breaker. The request
        // fails over to `b`, which commits. The request after that carries the
        // session again: `a` is left out because its breaker is open, so the
        // pin is unavailable, the list stands with `b` alone, and `b` serves.
        let (a, b) = pair(vec![good_stream(), Action::Reset], vec![good_stream()]).await;
        let mut config = chat_config(&a, &b);
        config.breaker.failures = 1;
        let handle = crate::observability::shared_handle();
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert_eq!((a.requests().len(), b.requests().len()), (1, 0));
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        assert_eq!((a.requests().len(), b.requests().len()), (2, 1));
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        assert_eq!(
            (a.requests().len(), b.requests().len()),
            (2, 2),
            "b served the third request while a's breaker was open"
        );
        harness.released().await;
        // The outcome of the third request is counted as unavailable.
        let scrape = handle.render();
        assert!(
            scrape.contains("switchman_session_pins_total")
                && scrape.contains("outcome=\"unavailable\""),
            "{scrape}"
        );
    }

    #[tokio::test]
    async fn each_model_of_a_session_has_its_own_pin() {
        // Both backends serve both models. The session's first request, for
        // `qwen`, fails over to `b`, which commits, so `qwen` is pinned to `b`.
        // The next request, for `llama`, has no pin of its own yet and commits
        // on `a`, so `llama` is pinned to `a`. The requests after that follow
        // their own model's pin: `qwen` to `b` and `llama` to `a`.
        let (a, b) = pair(
            vec![
                Action::Reply(Reply::stream(&[ROLE]).ending(End::Reset)),
                good_stream(),
            ],
            vec![good_stream()],
        )
        .await;
        let config = test_config(
            vec![
                a.config(&["qwen", "llama"], None),
                b.config(&["qwen", "llama"], None),
            ],
            "static-priority",
        );
        let harness = Harness::start(vec![Box::new(Chat)], config).await;
        let llama_body = body(true).replace("\"model\":\"qwen\"", "\"model\":\"llama\"");
        // `qwen`, no pin yet: `a` is tried first and resets before commit, so
        // the request fails over to `b`, which commits.
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        // `llama`, no pin for this model yet: the list stands with `a` first,
        // which commits.
        let response = harness
            .post(
                "/v1/chat/completions",
                &llama_body,
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        // `qwen` again: its pin holds `b`, so `b` is tried first.
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        // `llama` again: its pin holds `a`, so `a` is tried first.
        let response = harness
            .post(
                "/v1/chat/completions",
                &llama_body,
                &[("x-session-id", "s1")],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        // Each model followed its own pin: `a` served the two `llama`
        // requests and the first `qwen` one, `b` the failover and the last
        // `qwen` one.
        assert_eq!((a.requests().len(), b.requests().len()), (3, 2));
        harness.released().await;
    }

    #[tokio::test]
    async fn the_raw_session_value_stays_out_of_the_logs() {
        // A distinctive value, so a substring of it cannot collide with other
        // text in the captured logs.
        const RAW: &str = "sess-raw-7d2e9k-4e73";
        // A buffer every log line lands in, readable after the request.
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let writer_buffer = std::sync::Arc::clone(&buffer);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || LogCapture(std::sync::Arc::clone(&writer_buffer)))
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("the log subscriber is set once per process");
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness
            .post(
                "/v1/chat/completions",
                &body(true),
                &[("x-session-id", RAW)],
            )
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = bytes_of(response).await;
        harness.released().await;
        let logs = String::from_utf8_lossy(&buffer.lock().expect("log buffer")).into_owned();
        assert!(logs.contains("routed"), "the request path logged: {logs}");
        assert!(
            !logs.contains(RAW),
            "the raw session value is in no log line: {logs}"
        );
    }

    // Governing: SPEC-0004 REQ "Decision Attributes", REQ "No Message Content in Span Attributes"
    //
    // @joestump-agent 12/30/2026 - The in-memory exporter checks the actual
    //   span tree and attributes, including the lifetime of the request span
    //   across the response body and the W3C header seen by the backend.
    // The guard intentionally serializes dispatcher registration for the
    // whole async request; this is test-only, not a production lock.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn decision_spans_have_request_parentage_metadata_and_propagation() {
        let _subscriber_lock = crate::spans::tests::GLOBAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (provider, exporter) = recording_provider();
        let subscriber = traced_subscriber(&provider);
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);
        // @joestump-agent 12/30/2026 - Any test that drives `Proxy::handle`
        //   on a thread with no subscriber makes tracing-core cache
        //   `Interest::never` for the routing and attempt callsites
        //   process-wide, and the spans are then never created (~1 run of 4).
        //   Rebuild the cache against the subscriber just installed here. That
        //   alone is not enough: every other thread that installs or drops a
        //   dispatcher rebuilds it again, which is why a `Harness` now holds
        //   the same lock as this test for its whole life.
        tracing_core::callsite::rebuild_interest_cache();
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let content: &[u8] = b"data: {\"id\":\"resp-1\",\"model\":\"qwen-upstream\",\"choices\":[{\"delta\":{\"content\":\"backend text\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n";
        let reply = Reply {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks: vec![
                (std::time::Duration::ZERO, content.to_vec()),
                (std::time::Duration::from_millis(100), DONE.to_vec()),
            ],
            end: End::Close,
            pause: std::time::Duration::ZERO,
        }
        .with(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        );
        let (a, b) = pair(vec![Action::Reply(reply)], vec![good_stream()]).await;
        let proxy = Proxy::new(&chat_config(&a, &b)).expect("proxy builds");
        let adapter = std::sync::Arc::new(Chat);
        let request = concat!(
            r#"{"model":"qwen","stream":true,"max_tokens":42,"messages":["#,
            r#"{"role":"system","content":"message-secret"},"#,
            r#"{"role":"user","content":"message-secret"}],"#,
            r#" "tools":[{"type":"function","function":{"name":"lookup"}}]}"#
        );
        let route = adapter.routes()[0];
        let parsed = adapter
            .read_request(&route, request.as_bytes())
            .expect("chat request");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-session-id",
            axum::http::HeaderValue::from_static("session-1"),
        );
        // Inbound context is not extracted; neither header may reach the backend
        // as the client sent it.
        headers.insert(
            "traceparent",
            axum::http::HeaderValue::from_static(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            ),
        );
        headers.insert(
            "tracestate",
            axum::http::HeaderValue::from_static("vendor=abc"),
        );
        let response = proxy
            .handle(Accepted {
                route,
                request: parsed,
                adapter,
                headers,
            })
            .await;
        assert_eq!(response.status().as_u16(), 200);
        // The handler has returned, but the response body still owns the
        // request span. Only the already-closed routing span may be visible.
        let before_body = finished(&exporter);
        assert!(
            !before_body.iter().any(|span| span.name == "chat qwen"),
            "the request span ended before the body was consumed: {before_body:?}"
        );
        let got = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body")
            .to_vec();
        assert!(got.windows(content.len()).any(|window| window == content));
        assert!(proxy.state().in_flight().iter().all(|count| *count == 0));

        let spans = finished(&exporter);
        assert_eq!(
            spans.len(),
            3,
            "request, routing, and one attempt: {spans:?}"
        );
        let request_span = named(&spans, "chat qwen");
        let routing = named(&spans, "routing");
        let attempt = named(&spans, "attempt");
        let request_id = request_span.span_context.span_id();
        assert_eq!(routing.parent_span_id, request_id);
        assert_eq!(attempt.parent_span_id, request_id);
        assert_eq!(
            request_span.span_context.trace_id(),
            attempt.span_context.trace_id()
        );
        assert_eq!(
            string_attribute(request_span, "gen_ai.operation.name").as_deref(),
            Some("chat")
        );
        assert_eq!(
            string_attribute(request_span, "gen_ai.request.model").as_deref(),
            Some("qwen")
        );
        assert_eq!(
            string_attribute(request_span, "gen_ai.request.stream").as_deref(),
            Some("true")
        );
        assert_eq!(
            string_attribute(request_span, "gen_ai.request.max_tokens").as_deref(),
            Some("42")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.message.count").as_deref(),
            Some("2")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.message.roles").as_deref(),
            Some("system:1,user:1")
        );
        assert!(attribute(request_span, "switchman.prompt.tokens").is_some());
        assert!(
            format!("{:?}", attribute(request_span, "switchman.tool.names")).contains("lookup")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.session.id").as_deref(),
            Some("84097828fc31a8c8")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.session.pin").as_deref(),
            Some("new")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.winner").as_deref(),
            Some("a")
        );
        assert_eq!(
            string_attribute(request_span, "switchman.policy.result").as_deref(),
            Some("allow")
        );
        assert!(attribute(request_span, "gen_ai.response.time_to_first_chunk").is_some());
        assert!(attribute(routing, "switchman.candidates").is_some());
        assert!(attribute(routing, "switchman.candidate.rejections").is_some());
        assert_eq!(
            string_attribute(attempt, "switchman.backend").as_deref(),
            Some("a")
        );
        assert_eq!(
            string_attribute(attempt, "switchman.attempt.number").as_deref(),
            Some("1")
        );
        assert_eq!(
            string_attribute(attempt, "gen_ai.provider.name").as_deref(),
            Some("openai")
        );
        assert_eq!(
            string_attribute(attempt, "gen_ai.response.model").as_deref(),
            Some("qwen-upstream")
        );
        assert_eq!(
            string_attribute(attempt, "gen_ai.response.id").as_deref(),
            Some("resp-1")
        );
        assert!(
            format!("{:?}", attribute(attempt, "gen_ai.response.finish_reasons")).contains("stop")
        );
        assert_eq!(
            string_attribute(attempt, "gen_ai.usage.input_tokens").as_deref(),
            Some("7")
        );
        assert_eq!(
            string_attribute(attempt, "gen_ai.usage.output_tokens").as_deref(),
            Some("2")
        );
        assert!(attribute(attempt, "switchman.attempt.time_to_first_chunk").is_some());
        assert_eq!(
            string_attribute(attempt, "switchman.committed").as_deref(),
            Some("true")
        );
        assert_eq!(
            string_attribute(attempt, "switchman.commit.cause").as_deref(),
            Some("content")
        );
        assert_eq!(
            string_attribute(attempt, "switchman.upstream.trace_id").as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        let seen = a.requests();
        let traceparent = seen[0].header("traceparent");
        assert_eq!(traceparent.len(), 1, "one injected traceparent");
        let parts = traceparent[0].split('-').collect::<Vec<_>>();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[1], request_span.span_context.trace_id().to_string());
        // The propagator writes its own (empty) tracestate beside the new
        // traceparent; the client's must not survive.
        assert!(
            !seen[0].header("tracestate").contains(&"vendor=abc"),
            "the client's tracestate was forwarded"
        );
        let rendered = format!("{spans:?}");
        assert!(!rendered.contains("message-secret"), "{rendered}");
        assert!(!rendered.contains("session-1"), "{rendered}");
        provider.shutdown().expect("shutdown");
    }

    // Governing: SPEC-0004 REQ "Tracing Can Be Disabled Without Affecting Routing"
    // See the traced test above: the guard lasts for the whole request.
    //
    // @joestump-agent 12/30/2026 - The harness holds the tracing lock, so the
    //   test must not take it as well: the lock is not reentrant.
    #[tokio::test(flavor = "current_thread")]
    async fn the_proxy_works_without_an_otel_layer_and_exports_nothing() {
        let (provider, exporter) = recording_provider();
        let _subscriber_guard = tracing::subscriber::set_default(tracing_subscriber::registry());
        let (a, b) = pair(vec![good_stream()], vec![good_stream()]).await;
        let harness = Harness::start(vec![Box::new(Chat)], chat_config(&a, &b)).await;
        let response = harness.post("/v1/chat/completions", &body(true), &[]).await;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(bytes_of(response).await, joined(&[ROLE, CONTENT, DONE]));
        harness.released().await;
        assert_eq!(a.requests().len(), 1);
        assert!(finished(&exporter).is_empty());
        provider.shutdown().expect("shutdown");
    }

    // Governing: SPEC-0004 REQ "Child Spans for Each Decision Stage", REQ "Decision Attributes"
    //
    // @joestump-agent 12/31/2026 - Covers the failover shape the PR's other
    //   traced test does not: two attempt spans under one request span, the
    //   failed attempt's error and commit state, the winner, and the session
    //   attributes left off a request that carries no session.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_failover_records_one_attempt_span_per_attempt_and_the_winner() {
        let _subscriber_lock = crate::spans::tests::GLOBAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (provider, exporter) = recording_provider();
        let subscriber = traced_subscriber(&provider);
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);
        tracing_core::callsite::rebuild_interest_cache();
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let (a, b) = pair(vec![Action::Reset], vec![good_stream()]).await;
        let proxy = Proxy::new(&chat_config(&a, &b)).expect("proxy builds");
        let adapter = std::sync::Arc::new(Chat);
        let request =
            r#"{"model":"qwen","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let route = adapter.routes()[0];
        let parsed = adapter
            .read_request(&route, request.as_bytes())
            .expect("chat request");
        let response = proxy
            .handle(Accepted {
                route,
                request: parsed,
                adapter,
                headers: axum::http::HeaderMap::new(),
            })
            .await;
        assert_eq!(response.status().as_u16(), 200);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let spans = finished(&exporter);
        let request_span = named(&spans, "chat qwen");
        let attempts: Vec<&SpanData> = spans.iter().filter(|span| span.name == "attempt").collect();
        assert_eq!(attempts.len(), 2, "one attempt span per attempt: {spans:?}");
        for attempt in &attempts {
            assert_eq!(attempt.parent_span_id, request_span.span_context.span_id());
            assert_eq!(
                attempt.span_context.trace_id(),
                request_span.span_context.trace_id()
            );
        }
        let first = attempts[0];
        assert_eq!(
            string_attribute(first, "switchman.attempt.number").as_deref(),
            Some("1")
        );
        assert_eq!(
            string_attribute(first, "switchman.backend").as_deref(),
            Some("a")
        );
        assert_eq!(
            string_attribute(first, "switchman.committed").as_deref(),
            Some("false")
        );
        assert!(attribute(first, "switchman.commit.cause").is_none());
        assert!(attribute(first, "error.type").is_some(), "{first:?}");
        let second = attempts[1];
        assert_eq!(
            string_attribute(second, "switchman.attempt.number").as_deref(),
            Some("2")
        );
        assert_eq!(
            string_attribute(second, "switchman.backend").as_deref(),
            Some("b")
        );
        assert_eq!(
            string_attribute(second, "switchman.committed").as_deref(),
            Some("true")
        );
        assert_eq!(
            string_attribute(second, "switchman.commit.cause").as_deref(),
            Some("content")
        );
        assert!(attribute(second, "error.type").is_none());
        assert_eq!(
            string_attribute(request_span, "switchman.winner").as_deref(),
            Some("b")
        );
        assert!(attribute(request_span, "switchman.session.pin").is_none());
        assert!(attribute(request_span, "switchman.session.id").is_none());
        provider.shutdown().expect("shutdown");
    }
}
