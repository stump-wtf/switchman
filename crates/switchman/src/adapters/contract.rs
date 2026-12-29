// Adapter contract tests
//
// One set of checks, run against every registered adapter with recorded
// traffic. The samples come from the adapter's own tests, so each protocol
// supplies exchanges that are real for it; the rules are the same for all.
//
// @joestump 12/28/2026 - Added for issue #17.
// @joestump-agent 12/29/2026 - The rewrite rule now expects the model the
//   request names, not the backend's first, and checks that the message text
//   is still in the rewritten body: the view holds none, so it could not show
//   a rewrite that edited it.
// @joestump 12/29/2026 - The chat adapter's samples are its recorded SSE
//   stream, so the commit rule covers the streamed half too.

use super::{Effect, ProtocolAdapter, Route, SwitchmanError};
use crate::config::Backend;

/// One frame of a streamed response, as recorded.
#[derive(Clone, Debug)]
pub struct Frame {
    pub status: u16,
    pub bytes: Vec<u8>,
    /// Whether this frame carries content for the client, or an error the
    /// backend answers with.
    pub content: bool,
}

/// Recorded exchanges for one adapter.
pub struct Samples {
    /// A route the adapter declares.
    pub route: Route,
    /// Request bodies that the adapter accepts.
    pub requests: Vec<Vec<u8>>,
    /// Pieces of message text that appear in `requests`. None may reach a
    /// string field of the request view.
    pub content: Vec<String>,
    /// A streamed response, frame by frame.
    pub frames: Vec<Frame>,
    /// A backend to rewrite each request for.
    pub backend: Backend,
    /// Recognises the protocol's own error envelope. The error switchman
    /// writes must satisfy it.
    pub is_own_error: fn(&[u8]) -> bool,
}

/// A rule one adapter broke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub adapter: String,
    pub rule: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "adapter `{}` broke the contract rule \"{}\": {}",
            self.adapter, self.rule, self.detail
        )
    }
}

/// The rules, by name, as a violation spells them.
pub const NO_CONTENT: &str = "the request view holds no content";
pub const COMMIT_ON_CONTENT: &str = "a stream commits on its first content and only once";
pub const OWN_ERRORS: &str = "errors are in the protocol's own format";
pub const REWRITE_IS_FAITHFUL: &str = "a rewrite changes the model and nothing else";

/// The error every adapter is asked to write: a chat request for a model no
/// backend lists, with the status and code SPEC-0001 fixes for it.
pub fn sample_error() -> SwitchmanError {
    SwitchmanError::new(
        404,
        "model_not_found",
        "no backend serves the model `missing-model`",
    )
}

/// Runs the contract tests on one adapter. Each rule is checked on its own,
/// so one broken adapter can report several violations; every violation
/// names the adapter.
// Governing: ADR-0008, SPEC-0005 REQ "Adapter Contract Tests"
pub fn check(adapter: &dyn ProtocolAdapter, samples: &Samples) -> Vec<Violation> {
    let mut out = Vec::new();
    let name = adapter.name();
    let mut fail = |rule: &'static str, detail: String| {
        out.push(Violation {
            adapter: name.to_string(),
            rule,
            detail,
        })
    };

    // The request view holds no content, and reading is pure.
    let mut views = Vec::new();
    for (index, body) in samples.requests.iter().enumerate() {
        match adapter.read_request(&samples.route, body) {
            Ok(request) => {
                let leaked = request.view.strings().any(|field| {
                    let leak = samples.content.iter().any(|c| field.contains(c.as_str()));
                    if leak {
                        fail(
                            NO_CONTENT,
                            format!("request {index}: the view field `{field}` holds message text"),
                        );
                    }
                    leak
                });
                let again = adapter.read_request(&samples.route, body);
                if again.as_ref() != Ok(&request) {
                    fail(
                        NO_CONTENT,
                        format!("request {index}: reading it twice gave two results"),
                    );
                }
                // A view that already leaked is not compared again below.
                if !leaked {
                    views.push((request.view.clone(), body));
                }
            }
            Err(error) => fail(
                NO_CONTENT,
                format!("request {index} was refused: {}", error.code),
            ),
        }
    }

    // A stream commits on its first content frame, once, and ends once.
    let mut committed = false;
    let mut ended = false;
    for (index, frame) in samples.frames.iter().enumerate() {
        let reading = adapter.read_frame(frame.status, &frame.bytes);
        if adapter.read_frame(frame.status, &frame.bytes) != reading {
            fail(
                COMMIT_ON_CONTENT,
                format!("frame {index}: reading it twice gave two readings"),
            );
        }
        let detail = |what: &str| format!("frame {index} {what}");
        match reading.effect {
            Effect::Commit => {
                if !frame.content {
                    fail(
                        COMMIT_ON_CONTENT,
                        detail("commits before any content or error answer"),
                    );
                }
                // Later commits change nothing (SPEC-0005), so they pass.
                committed = true;
            }
            Effect::Answer => {
                if !frame.content || (200..300).contains(&frame.status) {
                    fail(
                        COMMIT_ON_CONTENT,
                        detail("answers with an error on a successful status"),
                    );
                }
                if committed {
                    fail(COMMIT_ON_CONTENT, detail("answers after the commit"));
                }
                committed = true;
            }
            Effect::Fail if committed => fail(
                COMMIT_ON_CONTENT,
                detail("fails after the commit, when failing over is too late"),
            ),
            Effect::Neutral if frame.content && !committed => {
                fail(
                    COMMIT_ON_CONTENT,
                    detail("carries content but did not commit the attempt"),
                );
                committed = true;
            }
            _ => {}
        }
        if ended && reading.effect != Effect::Neutral {
            fail(COMMIT_ON_CONTENT, detail("follows the end of the response"));
        }
        if reading.effect == Effect::End {
            ended = true;
        }
    }

    // A rewrite changes the model for the backend and nothing else. The
    // token estimate is left out: it is taken from the bytes, and the
    // model's name is one of them.
    //
    // The model expected after the rewrite is the backend's name for the
    // model the request names. A request for a model the backend does not
    // list, or a protocol without one, keeps what it had.
    let upstream = |model: Option<&str>| {
        let listed = samples
            .backend
            .models
            .iter()
            .find(|m| Some(m.name.as_str()) == model)?;
        Some(
            listed
                .upstream
                .as_deref()
                .unwrap_or(&listed.name)
                .to_string(),
        )
    };
    let holds = |body: &[u8], text: &str| {
        !text.is_empty() && body.windows(text.len()).any(|w| w == text.as_bytes())
    };
    for (index, (view, body)) in views.iter().enumerate() {
        match adapter.rewrite(body, &samples.backend) {
            Ok(rewritten) => {
                // The view holds no content, so it cannot show a rewrite
                // that edited the messages. The recorded text can.
                let lost = samples
                    .content
                    .iter()
                    .filter(|text| holds(body, text) && !holds(&rewritten, text))
                    .count();
                if lost > 0 {
                    fail(
                        REWRITE_IS_FAITHFUL,
                        format!("the rewritten request {index} lost message text"),
                    );
                }
                let reread = adapter.read_request(&samples.route, &rewritten);
                match reread {
                    Err(error) => fail(
                        REWRITE_IS_FAITHFUL,
                        format!(
                            "the rewritten request {index} no longer parses: {}",
                            error.code
                        ),
                    ),
                    Ok(request) => {
                        let mut expected = view.clone();
                        expected.model = upstream(view.model.as_deref()).or(view.model.clone());
                        let same = request.view.model == expected.model
                            && request.view.stream == expected.stream
                            && request.view.message_count == expected.message_count
                            && request.view.tool_count == expected.tool_count
                            && request.view.tool_names == expected.tool_names
                            && request.view.role_census == expected.role_census
                            && request.view.method == expected.method
                            && request.view.tool == expected.tool
                            && request.view.task_id == expected.task_id
                            && request.view.context_id == expected.context_id
                            && request.view.session_key == expected.session_key;
                        if !same {
                            fail(
                                REWRITE_IS_FAITHFUL,
                                format!(
                                    "the rewritten request {index} reads differently: {:?} became {:?}",
                                    view, request.view
                                ),
                            );
                        }
                    }
                }
            }
            Err(error) => fail(
                REWRITE_IS_FAITHFUL,
                format!("request {index} could not be rewritten: {}", error.code),
            ),
        }
    }

    // Errors are in the protocol's own format, with the shell's status
    // reason, code and message.
    let error = sample_error();
    let body = adapter.write_error(&error);
    let text = String::from_utf8_lossy(&body);
    if !(samples.is_own_error)(&body) {
        fail(
            OWN_ERRORS,
            "the error body is not one of the protocol".to_string(),
        );
    }
    if !text.contains(&error.code) || !text.contains(&error.message) {
        fail(
            OWN_ERRORS,
            format!("the error body `{text}` lacks the code or the message"),
        );
    }

    out
}
