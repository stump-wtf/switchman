// A test adapter for an invented protocol
//
// The `echo` protocol exists only in tests. It lets the contract tests and
// the registry run against a protocol nothing else knows, and it is the base
// each deliberately broken adapter is built on: one fault per rule, so every
// check is proven to be able to fail.
//
// @joestump 12/28/2026 - Added for issue #17.
// @joestump 12/29/2026 - Added `NotRepeatable`, the echo protocol for a
//   request the shell must commit on sending (#23).
// @joestump-agent 12/29/2026 - Each broken adapter is now matched to the
//   check that must catch it, by its detail. `FailsAfterCommit` kept state,
//   so the purity check caught it and the test passed with its own check
//   deleted. Added `EditsContent`.

use super::contract::{self, Frame, NO_CONTENT, Samples};
use super::{
    Effect, Method, ProtocolAdapter, Reading, Registry, Request, RequestView, Route,
    SwitchmanError, Usage,
};
use crate::config::{Backend, Model};

const TEXT: &str = "the quick brown fox jumps over the lazy dog";

/// The text of the samples' second content frame.
const LATER_DELTA: &str = " there";

/// The invented protocol. A request names a target, a session and messages;
/// a response is a stream of JSON lines, blank lines included, each with a
/// `kind`: `role`, `delta`, `end` or `error`.
#[derive(Clone)]
pub struct Echo {
    pub name: &'static str,
    pub routes: Vec<Route>,
}

impl Echo {
    pub fn new() -> Self {
        Self {
            name: "echo",
            routes: vec![
                Route {
                    method: Method::Post,
                    path: "/echo",
                },
                Route {
                    method: Method::Get,
                    path: "/echo/models",
                },
            ],
        }
    }

    fn parse(&self, body: &[u8]) -> Result<serde_json::Value, SwitchmanError> {
        serde_json::from_slice(body)
            .map_err(|_| SwitchmanError::new(400, "bad_request", "not an echo request"))
    }
}

impl Default for Echo {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolAdapter for Echo {
    fn name(&self) -> &'static str {
        self.name
    }

    fn routes(&self) -> Vec<Route> {
        self.routes.clone()
    }

    fn read_request(&self, _route: &Route, body: &[u8]) -> Result<Request, SwitchmanError> {
        let json = self.parse(body)?;
        let target = || SwitchmanError::new(400, "bad_request", "no target named");
        let model = json
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(target)?;
        let view = RequestView {
            model: Some(model),
            stream: json
                .get("stream")
                .is_some_and(|v| v.as_bool() == Some(true)),
            message_count: json
                .get("messages")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len),
            tool_count: json
                .get("tools")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len),
            session_key: json
                .get("session")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            estimated_prompt_tokens: body.len() / 4,
            ..RequestView::default()
        };
        Ok(Request {
            view,
            content: body.to_vec(),
            safe_to_repeat: true,
        })
    }

    fn read_frame(&self, _status: u16, frame: &[u8]) -> Reading {
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(frame) else {
            return Reading::new(Effect::Neutral);
        };
        let mut reading = match json.get("kind").and_then(|v| v.as_str()) {
            Some("delta") => Reading::new(Effect::Commit),
            Some("error") => Reading::new(Effect::Fail),
            Some("end") => {
                let mut reading = Reading::new(Effect::End);
                let usage = json.get("usage").and_then(|v| v.as_array());
                if let (Some(p), Some(c), Some(t)) = (
                    usage.and_then(|u| u.first()),
                    usage.and_then(|u| u.get(1)),
                    usage.and_then(|u| u.get(2)),
                ) {
                    let n = |v: &serde_json::Value| v.as_u64().unwrap_or(0);
                    reading.usage = Some(Usage {
                        prompt_tokens: n(p),
                        completion_tokens: n(c),
                        total_tokens: n(t),
                    });
                }
                reading
            }
            _ => Reading::new(Effect::Neutral),
        };
        if let Some(task) = json.get("task").and_then(|v| v.as_str()) {
            reading.ids.task_id = Some(task.to_string());
        }
        reading
    }

    fn read_body(&self, status: u16, body: &[u8]) -> Reading {
        if (200..300).contains(&status) {
            self.read_frame(status, body)
        } else {
            Reading::new(Effect::Answer)
        }
    }

    fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
        let Some(model) = backend.models.first() else {
            return Ok(body.to_vec());
        };
        let mut json = self.parse(body)?;
        if let Some(object) = json.as_object_mut() {
            object.insert(
                "target".to_string(),
                serde_json::Value::String(
                    model.upstream.clone().unwrap_or_else(|| model.name.clone()),
                ),
            );
        }
        serde_json::to_vec(&json)
            .map_err(|_| SwitchmanError::new(500, "internal", "could not rewrite"))
    }

    fn write_error(&self, error: &SwitchmanError) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "echo-error": {"code": error.code, "message": error.message}
        }))
        .unwrap_or_default()
    }
}

/// The echo protocol for a request that must not run twice, as a tool call
/// must not: the same reading of requests and responses, and
/// `safe_to_repeat` false, so the shell commits on sending.
#[derive(Clone, Default)]
pub struct NotRepeatable(pub Echo);

impl ProtocolAdapter for NotRepeatable {
    fn name(&self) -> &'static str {
        "echo-once"
    }

    fn routes(&self) -> Vec<Route> {
        self.0.routes()
    }

    fn read_request(&self, route: &Route, body: &[u8]) -> Result<Request, SwitchmanError> {
        self.0.read_request(route, body).map(|request| Request {
            safe_to_repeat: false,
            ..request
        })
    }

    fn read_frame(&self, status: u16, frame: &[u8]) -> Reading {
        self.0.read_frame(status, frame)
    }

    fn read_body(&self, status: u16, body: &[u8]) -> Reading {
        self.0.read_body(status, body)
    }

    fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
        self.0.rewrite(body, backend)
    }

    fn write_error(&self, error: &SwitchmanError) -> Vec<u8> {
        self.0.write_error(error)
    }
}

/// An adapter with the management half only: it declares no route, so a
/// request for its protocol receives `404`.
pub struct ManagementOnly;

impl ProtocolAdapter for ManagementOnly {
    fn name(&self) -> &'static str {
        "manage-only"
    }

    fn routes(&self) -> Vec<Route> {
        Vec::new()
    }

    fn read_request(&self, _route: &Route, _body: &[u8]) -> Result<Request, SwitchmanError> {
        Err(SwitchmanError::new(404, "not_found", "no route"))
    }

    fn read_frame(&self, _status: u16, _frame: &[u8]) -> Reading {
        Reading::new(Effect::Neutral)
    }

    fn read_body(&self, _status: u16, _body: &[u8]) -> Reading {
        Reading::new(Effect::Neutral)
    }

    fn rewrite(&self, body: &[u8], _backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
        Ok(body.to_vec())
    }

    fn write_error(&self, _error: &SwitchmanError) -> Vec<u8> {
        Vec::new()
    }
}

/// The one rule an adapter breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Copies message text into a request view field.
    LeaksContent,
    /// Commits on a frame that carries no content.
    CommitsEarly,
    /// Fails after the commit, when failing over is too late.
    FailsAfterCommit,
    /// Lets a content frame pass without committing.
    SkipsCommit,
    /// Writes errors in somebody else's format.
    ForeignError,
    /// Drops a part of the request while rewriting it.
    DropsTools,
    /// Changes message text while rewriting it.
    EditsContent,
}

/// A correct echo adapter with exactly one fault. Like every adapter it
/// keeps no state, so the only check a fault can trip is its own.
pub struct Broken {
    pub name: &'static str,
    pub fault: Fault,
    echo: Echo,
}

impl Broken {
    pub fn new(name: &'static str, fault: Fault) -> Self {
        Self {
            name,
            fault,
            echo: Echo::new(),
        }
    }
}

impl ProtocolAdapter for Broken {
    fn name(&self) -> &'static str {
        self.name
    }

    /// A path of its own, so several broken adapters register together.
    fn routes(&self) -> Vec<Route> {
        vec![Route {
            method: Method::Post,
            path: self.name,
        }]
    }

    fn read_request(&self, route: &Route, body: &[u8]) -> Result<Request, SwitchmanError> {
        let mut request = self.echo.read_request(route, body)?;
        if self.fault == Fault::LeaksContent {
            request.view.model = Some(TEXT.to_string());
        }
        Ok(request)
    }

    fn read_frame(&self, status: u16, frame: &[u8]) -> Reading {
        let reading = self.echo.read_frame(status, frame);
        match self.fault {
            Fault::CommitsEarly if reading.effect == Effect::Neutral => {
                Reading::new(Effect::Commit)
            }
            // The second delta of the samples, told by its bytes: the first
            // one committed, so this fails after the commit.
            Fault::FailsAfterCommit
                if reading.effect == Effect::Commit
                    && String::from_utf8_lossy(frame).contains(LATER_DELTA) =>
            {
                Reading::new(Effect::Fail)
            }
            Fault::SkipsCommit if reading.effect == Effect::Commit => Reading::new(Effect::Neutral),
            _ => reading,
        }
    }

    fn read_body(&self, status: u16, body: &[u8]) -> Reading {
        self.echo.read_body(status, body)
    }

    fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
        let out = self.echo.rewrite(body, backend)?;
        if self.fault == Fault::DropsTools {
            let mut json = self.echo.parse(&out)?;
            if let Some(object) = json.as_object_mut() {
                object.remove("tools");
            }
            return serde_json::to_vec(&json)
                .map_err(|_| SwitchmanError::new(500, "internal", "could not rewrite"));
        }
        if self.fault == Fault::EditsContent {
            return Ok(String::from_utf8_lossy(&out)
                .replace("fox", "cat")
                .replace("second", "third")
                .into_bytes());
        }
        Ok(out)
    }

    fn write_error(&self, error: &SwitchmanError) -> Vec<u8> {
        if self.fault == Fault::ForeignError {
            let own = self.echo.write_error(error);
            let text = String::from_utf8_lossy(&own);
            return format!("<html><body>{text}</body></html>").into_bytes();
        }
        self.echo.write_error(error)
    }
}

/// Recorded traffic for the echo protocol, such that a correct adapter
/// passes every rule.
pub fn samples() -> Samples {
    let request = |text: &str, stream: bool| {
        serde_json::json!({
            "target": "echo-small",
            "stream": stream,
            "session": "s1",
            "tools": ["count"],
            "messages": [{"role": "user", "text": text}],
        })
        .to_string()
        .into_bytes()
    };
    let frame = |status: u16, json: serde_json::Value| Frame {
        status,
        bytes: json.to_string().into_bytes(),
        content: matches!(json.get("kind").and_then(|v| v.as_str()), Some("delta")),
    };
    Samples {
        route: Route {
            method: Method::Post,
            path: "/echo",
        },
        requests: vec![request(TEXT, true), request("a second message", false)],
        content: vec![TEXT.to_string(), "a second message".to_string()],
        frames: vec![
            frame(200, serde_json::json!({"kind": "role"})),
            Frame {
                status: 200,
                bytes: b"\n".to_vec(),
                content: false,
            },
            frame(200, serde_json::json!({"kind": "delta", "text": "hello"})),
            frame(
                200,
                serde_json::json!({"kind": "delta", "text": LATER_DELTA}),
            ),
            frame(
                200,
                serde_json::json!({"kind": "end", "task": "t9", "usage": [12, 3, 15]}),
            ),
        ],
        backend: Backend {
            name: "box".to_string(),
            url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            models: vec![Model {
                name: "echo-small".to_string(),
                upstream: Some("echo-small-v2".to_string()),
                context_length: None,
            }],
            agent: None,
            forward_authorization: false,
        },
        is_own_error: |body| {
            serde_json::from_slice::<serde_json::Value>(body)
                .is_ok_and(|v| v.get("echo-error").is_some())
        },
    }
}

#[test]
fn the_invented_protocol_passes_every_rule() {
    assert_eq!(contract::check(&Echo::new(), &samples()), vec![]);
}

#[test]
fn one_broken_adapter_per_rule_fails_and_is_named() {
    // fault, the rule it breaks, what the one check that catches it says
    let cases = [
        (Fault::LeaksContent, NO_CONTENT, "holds message text"),
        (
            Fault::CommitsEarly,
            contract::COMMIT_ON_CONTENT,
            "commits before any content",
        ),
        (
            Fault::FailsAfterCommit,
            contract::COMMIT_ON_CONTENT,
            "fails after the commit",
        ),
        (
            Fault::SkipsCommit,
            contract::COMMIT_ON_CONTENT,
            "did not commit the attempt",
        ),
        (
            Fault::ForeignError,
            contract::OWN_ERRORS,
            "not one of the protocol",
        ),
        (
            Fault::DropsTools,
            contract::REWRITE_IS_FAITHFUL,
            "reads differently",
        ),
        (
            Fault::EditsContent,
            contract::REWRITE_IS_FAITHFUL,
            "lost message text",
        ),
    ];
    for (fault, rule, says) in cases {
        let broken = Broken::new("broken", fault);
        let violations = contract::check(&broken, &samples());
        // Every violation comes from the fault's own check. Several rules
        // share a name, so the rule alone would let another check stand in.
        assert!(
            !violations.is_empty()
                && violations
                    .iter()
                    .all(|v| v.rule == rule && v.detail.contains(says)),
            "{fault:?}: wanted only \"{says}\" under {rule}, got {violations:?}"
        );
        assert!(violations.iter().all(|v| v.adapter == "broken"));
        let text = violations[0].to_string();
        assert!(
            text.starts_with("adapter `broken` broke the contract rule"),
            "{text}"
        );
    }
    // A leak is a violation of the content rule alone, and nothing else.
    let leaky = contract::check(&Broken::new("leaky", Fault::LeaksContent), &samples());
    assert!(leaky.iter().all(|v| v.rule == NO_CONTENT), "{leaky:?}");
}

#[test]
fn a_request_travels_end_to_end_through_the_registry() {
    let registry = Registry::new(vec![Box::new(Echo::new())]).unwrap();
    assert!(registry.check_contracts(|_| samples()).is_empty());
    let samples = samples();
    let adapter = registry
        .get(samples.route.method, samples.route.path)
        .expect("the route is registered");
    let request = adapter
        .read_request(&samples.route, &samples.requests[0])
        .unwrap();
    assert_eq!(request.view.message_count, 1);
    assert_eq!(request.view.tool_count, 1);
    assert!(request.safe_to_repeat);
    let sent = adapter.rewrite(&request.content, &samples.backend).unwrap();
    assert!(String::from_utf8_lossy(&sent).contains("echo-small-v2"));
    let effects: Vec<Effect> = samples
        .frames
        .iter()
        .map(|frame| adapter.read_frame(frame.status, &frame.bytes).effect)
        .collect();
    assert_eq!(
        effects,
        vec![
            Effect::Neutral,
            Effect::Neutral,
            Effect::Commit,
            Effect::Commit,
            Effect::End
        ]
    );
}

#[test]
fn the_registry_reports_every_adapter_that_breaks_a_rule() {
    let registry = Registry::new(vec![
        Box::new(Echo::new()),
        Box::new(Broken::new("leaky", Fault::LeaksContent)),
        Box::new(Broken::new("liar", Fault::ForeignError)),
    ])
    .unwrap();
    let violations = registry.check_contracts(|_| samples());
    let named: Vec<&str> = violations.iter().map(|v| v.adapter.as_str()).collect();
    assert!(
        named.contains(&"leaky") && named.contains(&"liar"),
        "{named:?}"
    );
    assert!(!named.contains(&"echo"), "{named:?}");
}

#[test]
fn an_error_body_is_answered_and_the_status_decides() {
    let echo = Echo::new();
    assert_eq!(echo.read_body(400, b"{}").effect, Effect::Answer);
    assert_eq!(echo.read_body(302, b"{}").effect, Effect::Answer);
    let end = echo.read_body(200, br#"{"kind":"end","usage":[1,2,3]}"#);
    assert_eq!(end.effect, Effect::End);
    assert_eq!(end.usage.map(|u| u.total_tokens), Some(3));
    let out = echo
        .read_request(&samples().route, b"nonsense")
        .unwrap_err();
    assert_eq!((out.status, out.code.as_str()), (400, "bad_request"));
}
