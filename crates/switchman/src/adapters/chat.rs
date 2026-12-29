// The OpenAI-compatible chat adapter, request half
//
// `POST /v1/chat/completions`. The request is read twice and nothing is
// copied: the top level once as exact text per field (rewriting and the
// duplicate check) and the fields switchman needs once as borrowed, typed
// values (the request view). The response half is `adapters::sse`: the
// frame splitter and the seven frame kinds, and the status table of
// SPEC-0005 "Chat Error Statuses" that is read before either.
//
// @joestump 12/28/2026 - Added for issue #21.
// @joestump 12/29/2026 - Frames and bodies are read by `adapters::sse`
//   for issue #22; the status table moved there unchanged.
// @joestump-agent 12/29/2026 - A model written with an escape (`Qwen\/Qwen4`,
//   as PHP's `json_encode` writes it) was read for routing and then not
//   rewritten. An explicit `null` for `stream` or `tools` was refused.

use std::borrow::Cow;

use serde::Deserialize;

use super::sse;
use super::{
    Method, ProtocolAdapter, Reading, Request, RequestView, RoleCount, Route, SwitchmanError,
    TopError, TopFields,
};
use crate::config::Backend;

/// The route the adapter serves. `GET /v1/models` is #24 and is not
/// declared until then.
pub const CHAT: Route = Route {
    method: Method::Post,
    path: "/v1/chat/completions",
};

/// The top-level keys the adapter reads. One of them appearing twice is
/// refused, because policy could judge one value while the backend uses
/// the other.
// Governing: SPEC-0005 REQ "Shared HTTP Transport"
const READ_KEYS: [&str; 4] = ["model", "stream", "messages", "tools"];

/// The adapter. It needs no configuration: the model list belongs to the
/// backend a request is rewritten for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Chat;

/// Error codes, as the client reads them. SPEC-0001 fixes the status and
/// the code of the routing errors; these three are the adapter's own.
pub const MISSING_MODEL: &str = "missing_model";
pub const DUPLICATE_KEY: &str = "duplicate_key";
pub const MALFORMED_BODY: &str = "malformed_body";

/// Prompt token estimate. One token is about four bytes of English prose,
/// so the text is divided and not rounded up: underestimating leaves the
/// decision to the backend's own answer, overestimating leaves out a
/// backend that would have served the request. Only text counts. An image
/// part carries its bytes in `image_url`, which is never read, so a 1 MB
/// image adds nothing. On top of the text, each message costs four tokens
/// (role, delimiters) and each tool definition eight plus its name and
/// description.
///
/// ```text
/// estimate = text_bytes / 4 + 4 * messages + sum(name + description) / 4 + 8 * tools
/// ```
// Governing: SPEC-0005 REQ "Chat Completions Request Parsing"
fn estimate(messages: &[Message<'_>], tools: &[Tool<'_>]) -> usize {
    let text: usize = messages
        .iter()
        .map(|m| m.text_bytes() + m.role.as_deref().map_or(0, str::len))
        .sum();
    let tool_text: usize = tools
        .iter()
        .filter_map(|t| t.function.as_ref())
        .map(|f| {
            f.name.as_deref().map_or(0, str::len) + f.description.as_deref().map_or(0, str::len)
        })
        .sum();
    text / 4 + 4 * messages.len() + tool_text / 4 + 8 * tools.len()
}

/// One message. The role and the content are read to measure them and
/// dropped with the parse; nothing is kept.
#[derive(Deserialize)]
struct Message<'a> {
    #[serde(default)]
    #[serde(borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(default)]
    content: Option<Content<'a>>,
}

impl Message<'_> {
    /// The bytes of text the message holds, over a string or its text parts.
    fn text_bytes(&self) -> usize {
        match &self.content {
            Some(Content::Text(text)) => text.len(),
            Some(Content::Parts(parts)) => parts.iter().map(|p| p.text_bytes()).sum(),
            None => 0,
        }
    }
}

/// Message content: a string, or an array of parts. Any other shape is not
/// a chat request, so the body is refused. Text is borrowed from the body
/// while it has no escape; `\n` and `\u00e9` make serde copy it, since
/// `&str` alone refuses a string with an escape.
enum Content<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<Part<'a>>),
}

/// Read by the value's shape, like `#[serde(untagged)]` and without its
/// buffering: the text stays borrowed from the body.
impl<'de: 'a, 'a> Deserialize<'de> for Content<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ByShape;
        impl<'de> serde::de::Visitor<'de> for ByShape {
            type Value = Content<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string or an array of parts")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                text: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(Content::Text(Cow::Borrowed(text)))
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(Content::Text(Cow::Owned(text.to_string())))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut parts = Vec::new();
                while let Some(part) = seq.next_element::<Part<'de>>()? {
                    parts.push(part);
                }
                Ok(Content::Parts(parts))
            }
        }
        deserializer.deserialize_any(ByShape)
    }
}

/// One part of an array content. `text` exists on text parts alone; an
/// image part's `image_url` is skipped by serde and never measured.
#[derive(Deserialize)]
struct Part<'a> {
    #[serde(default, rename = "type")]
    #[serde(borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
}

impl Part<'_> {
    /// Text bytes of this part. A typed part that is not `text` (an image,
    /// a refusal) carries no prompt text.
    fn text_bytes(&self) -> usize {
        match self.kind.as_deref() {
            Some("text") | None => self.text.as_deref().map_or(0, str::len),
            Some(_) => 0,
        }
    }
}

/// One tool definition. `function` is the only type switchman reads.
#[derive(Deserialize)]
struct Tool<'a> {
    #[serde(default, borrow)]
    function: Option<Function<'a>>,
}

#[derive(Deserialize)]
struct Function<'a> {
    #[serde(default)]
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(default)]
    #[serde(borrow)]
    description: Option<Cow<'a, str>>,
}

/// The fields the request view is built from, read out of the exact text.
#[derive(Deserialize)]
struct Fields<'a> {
    #[serde(default)]
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "null_as_default")]
    stream: bool,
    #[serde(default)]
    messages: Vec<Message<'a>>,
    #[serde(default, borrow, deserialize_with = "null_as_default")]
    tools: Vec<Tool<'a>>,
}

/// Reads an explicit `null` as the field left out. OpenAI documents `stream`
/// as "boolean or null", and a client that writes every optional field sends
/// `"tools": null`; a backend accepts both, so switchman must not refuse them.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Reads the request out of its top level. The parse is additive: every
/// field switchman does not model is skipped and reaches the backend as
/// the text it kept.
// Governing: SPEC-0005 REQ "Chat Completions Request Parsing", REQ "Unknown Fields Forwarded Unchanged"
fn parse(body: &[u8]) -> Result<(Fields<'_>, Vec<String>, Vec<RoleCount>), SwitchmanError> {
    let malformed = || {
        SwitchmanError::new(
            400,
            MALFORMED_BODY,
            "the body is not a chat completion request",
        )
    };
    TopFields::parse(body, &READ_KEYS).map_err(|err| match err {
        TopError::Duplicate(key) => {
            SwitchmanError::new(400, DUPLICATE_KEY, err.to_string()).with_param(Some(key))
        }
        TopError::Malformed => malformed(),
    })?;
    let chat: Fields = serde_json::from_slice(body).map_err(|_| malformed())?;
    let mut roles: Vec<RoleCount> = Vec::new();
    for message in &chat.messages {
        let Some(role) = message.role.as_deref() else {
            continue;
        };
        match roles.iter_mut().find(|r| r.role == role) {
            Some(seen) => seen.count += 1,
            None => roles.push(RoleCount {
                role: role.to_string(),
                count: 1,
            }),
        }
    }
    let tool_names = chat
        .tools
        .iter()
        .filter_map(|t| t.function.as_ref().and_then(|f| f.name.as_deref()))
        .map(str::to_string)
        .collect();
    Ok((chat, tool_names, roles))
}

impl ProtocolAdapter for Chat {
    fn name(&self) -> &'static str {
        "chat"
    }

    fn routes(&self) -> Vec<Route> {
        vec![CHAT]
    }

    fn read_request(&self, route: &Route, body: &[u8]) -> Result<Request, SwitchmanError> {
        if *route != CHAT {
            return Err(SwitchmanError::new(404, "not_found", "no such route"));
        }
        let (chat, tool_names, role_census) = parse(body)?;
        let model = chat.model.as_deref().ok_or_else(|| {
            SwitchmanError::new(400, MISSING_MODEL, "the request names no model")
                .with_param(Some("model"))
        })?;
        let view = RequestView {
            model: Some(model.to_string()),
            stream: chat.stream,
            message_count: chat.messages.len(),
            tool_count: chat.tools.len(),
            tool_names,
            role_census,
            estimated_prompt_tokens: estimate(&chat.messages, &chat.tools),
            ..RequestView::default()
        };
        Ok(Request {
            view,
            content: body.to_vec(),
            safe_to_repeat: true,
        })
    }

    /// One frame of a streamed answer, by the status table and then the
    /// frame's kind (`sse::kind`).
    // Governing: ADR-0002, SPEC-0005 REQ "SSE Response Parsing", REQ "Chat Error Statuses"
    fn read_frame(&self, status: u16, frame: &[u8]) -> Reading {
        sse::read_frame(status, frame)
    }

    /// The body of an answer that is not streamed.
    // Governing: ADR-0002, SPEC-0005 REQ "Response Effects", REQ "Chat Error Statuses", REQ "Usage Recorded Exactly When Present"
    fn read_body(&self, status: u16, body: &[u8]) -> Reading {
        sse::read_body(status, body)
    }

    /// Replaces `model` when the backend knows it by another name, and
    /// writes every other field back as the exact text the client sent.
    /// With nothing to replace, the bytes go out as they came in.
    // Governing: SPEC-0005 REQ "Unknown Fields Forwarded Unchanged"
    fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
        let top = TopFields::parse(body, &READ_KEYS).map_err(|err| match err {
            TopError::Duplicate(key) => {
                SwitchmanError::new(400, DUPLICATE_KEY, err.to_string()).with_param(Some(key))
            }
            TopError::Malformed => SwitchmanError::new(
                400,
                MALFORMED_BODY,
                "the body is not a chat completion request",
            ),
        })?;
        // Owned, not `&str`: a borrowed string refuses any escape, and
        // `read_request` reads `"Qwen\/Qwen4"` as the model `Qwen/Qwen4`.
        let model = top
            .get("model")
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
        let replacement = model.as_deref().and_then(|model| {
            backend
                .models
                .iter()
                .find(|m| m.name == model)
                .and_then(|m| m.upstream.as_deref())
                .filter(|upstream| *upstream != model)
        });
        let Some(upstream) = replacement else {
            return Ok(body.to_vec());
        };
        let mut out = Vec::with_capacity(body.len() + upstream.len());
        out.push(b'{');
        for (index, (key, raw)) in top.fields.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            if *key == "model" {
                out.extend(serde_json::to_vec(&key).unwrap_or_default());
                out.push(b':');
                out.extend(serde_json::to_vec(upstream).unwrap_or_default());
            } else {
                out.extend(serde_json::to_vec(key).unwrap_or_default());
                out.push(b':');
                out.extend_from_slice(raw.get().as_bytes());
            }
        }
        out.push(b'}');
        Ok(out)
    }

    /// OpenAI's error form. `type` follows the status, as OpenAI's guide
    /// names it; `param` is the field at fault or null.
    // Governing: SPEC-0001 REQ "Chat Errors in the OpenAI Form"
    fn write_error(&self, error: &SwitchmanError) -> Vec<u8> {
        let kind = match error.status {
            400 => "invalid_request_error",
            401 => "authentication_error",
            403 => "permission_error",
            404 => "not_found_error",
            409 => "conflict_error",
            413 => "request_too_large",
            422 => "unprocessable_entity",
            429 => "rate_limit_error",
            _ if error.status >= 500 => "server_error",
            _ => "invalid_request_error",
        };
        serde_json::to_vec(&serde_json::json!({
            "error": {
                "message": error.message,
                "type": kind,
                "param": error.param,
                "code": error.code,
            }
        }))
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::Effect;
    use crate::adapters::Registry;
    use crate::adapters::contract::{self, Frame, Samples};
    use crate::adapters::sse::{self, Kind};
    use crate::adapters::testing::Echo;
    use crate::config::Model;

    const SYSTEM: &str = "you are a terse assistant for a homelab";
    const ASK: &str = "the quick brown fox jumps over the lazy dog";

    /// The issue's full-parse body, byte for byte, with spacing a client
    /// might send and an unknown field.
    const FULL: &str = r#"{"model":"qwen", "stream": true,
      "reasoning_effort": "low",
      "messages":[{"role":"system","content":"you are a terse assistant for a homelab"},
                  {"role":"user","content":"the quick brown fox jumps over the lazy dog"},
                  {"role":"user","content":[{"type":"text","text":"the quick brown fox jumps over the lazy dog"}]}],
      "tools":[{"type":"function","function":{"name":"get_weather","description":"weather by city"}},
               {"type":"function","function":{"name":"lights_off","description":null}}]}"#;

    pub fn backend() -> Backend {
        Backend {
            name: "gpu-0".to_string(),
            url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            models: vec![
                Model {
                    name: "qwen".to_string(),
                    upstream: Some("qwen4-35b".to_string()),
                    context_length: None,
                },
                Model {
                    name: "same".to_string(),
                    upstream: None,
                    context_length: None,
                },
            ],
            agent: None,
            forward_authorization: false,
        }
    }

    fn read(body: &str) -> Result<Request, SwitchmanError> {
        Chat.read_request(&CHAT, body.as_bytes())
    }

    fn census(view: &RequestView) -> Vec<(&str, usize)> {
        view.role_census
            .iter()
            .map(|r| (r.role.as_str(), r.count))
            .collect()
    }

    #[test]
    fn a_full_request_reads_model_stream_census_count_tools_and_estimate() {
        let request = read(FULL).unwrap();
        let view = &request.view;
        assert_eq!(view.model.as_deref(), Some("qwen"));
        assert!(view.stream);
        assert_eq!(view.census(), "system:1,user:2");
        assert_eq!(census(view), [("system", 1), ("user", 2)]);
        assert_eq!(view.message_count, 3);
        assert_eq!(view.tool_count, 2);
        assert_eq!(view.tool_names, ["get_weather", "lights_off"]);
        assert_eq!(view.tool, None);
        assert!(view.estimated_prompt_tokens > 0);
        // (39 + 6 + 43 + 4 + 43 + 4) / 4 + 3 * 4 + (11 + 15 + 10) / 4 + 2 * 8
        assert_eq!(view.estimated_prompt_tokens, 71);
        assert!(request.safe_to_repeat);
        assert_eq!(request.content, FULL.as_bytes());
    }

    #[test]
    fn an_explicit_null_reads_as_the_field_left_out() {
        // body, who sends it
        let cases = [
            (
                r#"{"model":"qwen","stream":null,"messages":[]}"#,
                "OpenAI documents stream as boolean or null",
            ),
            (
                r#"{"model":"qwen","tools":null,"messages":[]}"#,
                "a client that writes every optional field",
            ),
        ];
        for (body, who) in cases {
            let view = read(body)
                .unwrap_or_else(|err| panic!("{who}: refused as {}", err.code))
                .view;
            assert!(!view.stream, "{who}");
            assert_eq!(view.tool_count, 0, "{who}");
        }
        // A null where the request needs a value is still not a chat request.
        let err = read(r#"{"model":"qwen","messages":null}"#).unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (400, MALFORMED_BODY));
    }

    /// A client may escape any character of a string, and PHP's `json_encode`
    /// writes `/` as `\/`. The model routing read is the model rewritten.
    #[test]
    fn a_model_written_with_an_escape_is_rewritten_like_any_other() {
        let slashed = Backend {
            models: vec![Model {
                name: "org/qwen".to_string(),
                upstream: Some("qwen4-35b".to_string()),
                context_length: None,
            }],
            ..backend()
        };
        // body, backend, the model routing reads
        let cases = [
            (r#"{"model":"qw\u0065n","seed":1e-2}"#, backend(), "qwen"),
            (r#"{"model":"org\/qwen","seed":1e-2}"#, slashed, "org/qwen"),
        ];
        for (body, backend, model) in cases {
            let view = read(body).unwrap().view;
            assert_eq!(view.model.as_deref(), Some(model), "{body}");
            let sent = Chat.rewrite(body.as_bytes(), &backend).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&sent),
                r#"{"model":"qwen4-35b","seed":1e-2}"#,
                "{body}"
            );
        }
    }

    #[test]
    fn a_request_without_stream_reads_it_as_false() {
        let view = read(r#"{"model":"qwen","messages":[]}"#).unwrap().view;
        assert!(!view.stream);
        assert_eq!(view.message_count, 0);
        assert_eq!(view.census(), "");
        assert!(view.tool_names.is_empty());
        assert_eq!(view.estimated_prompt_tokens, 0);
    }

    #[test]
    fn a_request_without_a_model_is_refused_before_any_backend() {
        let err =
            read(r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#).unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (400, MISSING_MODEL));
        assert_eq!(err.param.as_deref(), Some("model"));
    }

    #[test]
    fn a_model_that_is_not_a_string_is_malformed() {
        let err = read(r#"{"model":7,"messages":[]}"#).unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (400, MALFORMED_BODY));
    }

    #[test]
    fn a_key_switchman_reads_may_not_appear_twice() {
        // body, the key that repeats
        let bodies = [
            (r#"{"model":"a","model":"b","messages":[]}"#, "model"),
            (r#"{"model":"a","stream":true,"stream":false}"#, "stream"),
            (r#"{"model":"a","messages":[],"messages":[]}"#, "messages"),
            (r#"{"model":"a","tools":[],"tools":[]}"#, "tools"),
        ];
        for (body, key) in bodies {
            let err = read(body).unwrap_err();
            assert_eq!(err.status, 400, "{body}");
            assert_eq!(err.code, DUPLICATE_KEY, "{body}");
            assert_eq!(err.param.as_deref(), Some(key), "{body}");
            assert_eq!(
                Chat.rewrite(body.as_bytes(), &backend()).unwrap_err().code,
                DUPLICATE_KEY
            );
        }
        // A field switchman does not read is the backend's business.
        assert!(read(r#"{"model":"a","x_trace":1,"x_trace":2}"#).is_ok());
    }

    #[test]
    fn a_body_that_is_not_a_chat_request_is_malformed() {
        // Bodies whose top level is a well-formed object and whose
        // messages, stream or tools are not a chat request.
        let bodies = [
            r#"{"model":"a","messages":[{"role":"user","content":7}]}"#,
            r#"{"model":"a","messages":[{"content":["a","b"]}]}"#,
            r#"{"model":"a","messages":[{"content":[{"type":"text","text":5}]}]}"#,
            r#"{"model":"a","stream":"yes"}"#,
            r#"{"model":"a","tools":[{"function":{"name":"a","name":"b"}}]}"#,
            r#"{"model":"a","tools":"none"}"#,
            r#"{"model":"a","messages":"none"}"#,
        ];
        for body in bodies {
            let err = read(body).unwrap_err();
            assert_eq!(
                (err.status, err.code.as_str()),
                (400, MALFORMED_BODY),
                "{body}"
            );
            // A rewrite refuses what is wrong at the top level alone: the
            // shell rewrites only a request that was read, so a malformed
            // message never reaches it. Rewriting the bytes back is honest.
            let rewritten = Chat.rewrite(body.as_bytes(), &backend()).unwrap();
            assert_eq!(rewritten, body.as_bytes(), "{body}");
        }
        for body in ["", "nonsense", "[]", r#"{"model":"a"} {"model":"b"}"#] {
            let err = Chat.rewrite(body.as_bytes(), &backend()).unwrap_err();
            assert_eq!(err.code, MALFORMED_BODY, "{body}");
        }
    }

    #[test]
    fn nothing_to_replace_returns_the_exact_bytes_the_client_sent() {
        // name, backend, body
        let cases: [(&str, Backend, &str); 3] = [
            (
                "the model is unknown to the backend",
                Backend {
                    models: vec![],
                    ..backend()
                },
                FULL,
            ),
            (
                "the upstream is the name",
                backend(),
                r#"{ "model" : "same" , "seed":1e-2 }"#,
            ),
            (
                "the backend has no models",
                Backend {
                    models: vec![],
                    ..backend()
                },
                FULL,
            ),
        ];
        for (name, backend, body) in cases {
            let sent = Chat.rewrite(body.as_bytes(), &backend).unwrap();
            assert_eq!(sent, body.as_bytes(), "{name}");
        }
    }

    #[test]
    fn a_rewrite_replaces_the_model_and_keeps_every_other_field_digit_for_digit() {
        let body = br#"{"model":"qwen","seed":12345678901234567890123,"tiny":1e-2,"big":123456789012345678901234567890,"messages":[{"role":"user","content":"1e-2 \"quoted\" \u00e9"},{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAA="}}]}],"tools":[{"type":"function","function":{"name":"get_weather","parameters":{"type":"object"}}}]}"#;
        let sent = Chat.rewrite(body, &backend()).unwrap();
        let text = String::from_utf8(sent.clone()).unwrap();
        assert!(text.starts_with(r#"{"model":"qwen4-35b","#), "{text}");
        assert!(
            text.contains(r#""seed":12345678901234567890123,"#),
            "{text}"
        );
        assert!(text.contains(r#""tiny":1e-2,"#), "{text}");
        assert!(
            text.contains(r#""big":123456789012345678901234567890,"#),
            "{text}"
        );
        assert!(
            text.contains(r#""content":"1e-2 \"quoted\" \u00e9""#),
            "{text}"
        );
        assert!(text.contains(r#""parameters":{"type":"object"}"#), "{text}");
        // Every field but the model is the same text, and only once.
        let top = TopFields::parse(&sent, &READ_KEYS).unwrap();
        assert_eq!(top.fields.len(), 6);
        let original = TopFields::parse(body, &READ_KEYS).unwrap();
        for ((key, value), (want_key, want)) in top.fields.iter().zip(original.fields.iter()) {
            if *key == "model" {
                assert_eq!(value.get(), r#""qwen4-35b""#);
            } else {
                assert_eq!((key, value.get()), (want_key, want.get()));
            }
        }
        // The rewritten request still reads as the same request.
        let before = read(std::str::from_utf8(body).unwrap()).unwrap();
        let after = Chat.read_request(&CHAT, &sent).unwrap();
        assert_eq!(after.view.model.as_deref(), Some("qwen4-35b"));
        assert_eq!(
            after.view.estimated_prompt_tokens,
            before.view.estimated_prompt_tokens
        );
    }

    #[test]
    fn a_megabyte_image_part_leaves_the_estimate_small() {
        let image = "A".repeat(1024 * 1024);
        let body = format!(
            r#"{{"model":"qwen","messages":[{{"role":"user","content":[{{"type":"text","text":"{ASK}"}},{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{image}"}}}}]}}]}}"#
        );
        let view = read(&body).unwrap().view;
        assert_eq!(view.message_count, 1);
        // 43 bytes of text and 4 of role: (47 / 4) + 4.
        assert_eq!(view.estimated_prompt_tokens, 15);
        assert!(view.estimated_prompt_tokens < 64);
    }

    #[test]
    fn the_estimate_counts_text_only_and_never_rounds_up() {
        // body, want
        let cases = [
            (r#"{"model":"m","messages":[]}"#, 0),
            (
                r#"{"model":"m","messages":[{"role":"user","content":"1234"}]}"#,
                6,
            ),
            (
                r#"{"model":"m","messages":[{"role":"user","content":"123"}]}"#,
                5,
            ),
            (
                r#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"12345678"}]}]}"#,
                7,
            ),
            (
                r#"{"model":"m","messages":[{"role":"user","content":null}]}"#,
                5,
            ),
            (
                r#"{"model":"m","messages":[{"role":"assistant","content":null,"tool_calls":[{"id":"c1"}]}]}"#,
                6,
            ),
            (
                r#"{"model":"m","messages":[{"role":"user","content":[{"type":"refusal","refusal":"nope nope"}]}]}"#,
                5,
            ),
            (
                r#"{"model":"m","tools":[{"type":"function","function":{"name":"get_weather","description":"12345678"}}]}"#,
                12,
            ),
        ];
        for (body, want) in cases {
            let got = read(body).unwrap().view.estimated_prompt_tokens;
            assert_eq!(got, want, "{body}");
        }
    }

    #[test]
    fn the_role_census_counts_roles_in_order_of_first_appearance() {
        let body = r#"{"model":"m","messages":[
            {"role":"user","content":"a"},{"content":"no role"},{"role":"assistant"},{"role":"user","content":"b"},
            {"role":"tool","content":"c"},{"role":"system"},{"role":"system"}]}"#;
        let view = read(body).unwrap().view;
        assert_eq!(
            view.census(),
            "user:2,assistant:1,tool:1,system:2",
            "a message without a role is counted in message_count only"
        );
        assert_eq!(view.message_count, 7);
    }

    #[test]
    fn the_view_holds_no_message_text_and_names_every_string_field() {
        let view = read(FULL).unwrap().view;
        let strings: Vec<&str> = view.strings().collect();
        assert_eq!(
            strings,
            ["qwen", "get_weather", "lights_off", "system", "user"]
        );
        assert!(
            !strings
                .iter()
                .any(|s| s.contains(ASK) || s.contains(SYSTEM))
        );
    }

    #[test]
    fn errors_are_written_in_openais_form_with_the_type_of_the_status() {
        // status, code, type
        let cases = [
            (400, MISSING_MODEL, "invalid_request_error"),
            (400, DUPLICATE_KEY, "invalid_request_error"),
            (400, MALFORMED_BODY, "invalid_request_error"),
            (401, "unauthorized", "authentication_error"),
            (403, "origin_forbidden", "permission_error"),
            (404, "model_not_found", "not_found_error"),
            (413, "request_too_large", "request_too_large"),
            (422, "unprocessable", "unprocessable_entity"),
            (429, "overloaded", "rate_limit_error"),
            (503, "no_eligible_backend", "server_error"),
            (502, "candidates_exhausted", "server_error"),
        ];
        for (status, code, kind) in cases {
            let error = SwitchmanError::new(status, code, "a message for a person")
                .with_param(Some("model"));
            let body = Chat.write_error(&error);
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"error": {
                    "message": "a message for a person",
                    "type": kind,
                    "param": "model",
                    "code": code,
                }}),
                "{code}"
            );
        }
        // No field at fault is a null `param`, and the four fields are the only ones.
        let plain = Chat.write_error(&contract::sample_error());
        assert_eq!(
            plain,
            br#"{"error":{"code":"model_not_found","message":"no backend serves the model `missing-model`","param":null,"type":"not_found_error"}}"#
        );
        // A backend's answer is passed through: the adapter writes only switchman's errors.
        let err = read("{}").unwrap_err();
        let written: serde_json::Value = serde_json::from_slice(&Chat.write_error(&err)).unwrap();
        assert_eq!(written["error"]["param"], "model");
    }

    #[test]
    fn the_status_decides_between_answer_fail_and_commit() {
        let usage = br#"{"id":"c1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}"#;
        // A body that is not streamed: the status decides, and a success
        // commits and reads the usage.
        // status, effect
        let cases = [
            (200u16, Effect::Commit),
            (201, Effect::Commit),
            (204, Effect::Commit),
            (400, Effect::Answer),
            (413, Effect::Answer),
            (422, Effect::Answer),
            (302, Effect::Fail),
            (401, Effect::Fail),
            (404, Effect::Fail),
            (429, Effect::Fail),
            (500, Effect::Fail),
            (503, Effect::Fail),
        ];
        for (status, effect) in cases {
            assert_eq!(Chat.read_body(status, usage).effect, effect, "{status}");
        }
        let done = Chat.read_body(200, usage);
        assert_eq!(done.usage.map(|u| u.total_tokens), Some(15));
        assert_eq!(done.usage.map(|u| u.prompt_tokens), Some(12));
        // An answer carries no usage, and a body without usage carries none.
        assert!(Chat.read_body(400, usage).usage.is_none());
        assert!(Chat.read_body(200, br#"{"id":"c1"}"#).usage.is_none());
        assert!(Chat.read_body(200, b"not json").usage.is_none());
    }

    #[test]
    fn a_frame_is_read_by_its_status_and_then_its_kind() {
        let delta = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let done = b"data: [DONE]\n\n";
        // A non-`2xx` status is the table, whatever the frame says: the
        // request is wrong everywhere, or the backend is.
        // status, effect
        let cases = [
            (400u16, Effect::Answer),
            (413, Effect::Answer),
            (422, Effect::Answer),
            (302, Effect::Fail),
            (401, Effect::Fail),
            (404, Effect::Fail),
            (429, Effect::Fail),
            (500, Effect::Fail),
        ];
        for (status, effect) in cases {
            assert_eq!(Chat.read_frame(status, delta).effect, effect, "{status}");
            assert_eq!(Chat.read_frame(status, done).effect, effect, "{status}");
            assert_eq!(
                Chat.read_frame(status, b"nonsense").effect,
                effect,
                "{status}"
            );
        }
        // A success is the frame's kind.
        assert_eq!(Chat.read_frame(200, delta).effect, Effect::Commit);
        assert_eq!(Chat.read_frame(200, done).effect, Effect::End);
        assert_eq!(
            Chat.read_frame(200, b"data: nonsense\n\n").effect,
            Effect::Fail
        );
    }

    /// The recorded stream of issue #22, frame by frame, as the contract
    /// samples hold it: each frame in its original bytes, marked with
    /// whether it carries content for the client.
    fn recorded_stream() -> Vec<Frame> {
        let frames = sse::split(sse::tests::STREAM, sse::DEFAULT_MAX_FRAME_BYTES).unwrap();
        let content = [false, true, true, false, false, false];
        assert_eq!(frames.len(), content.len());
        frames
            .into_iter()
            .zip(content)
            .map(|(bytes, content)| Frame {
                status: 200,
                bytes,
                content,
            })
            .collect()
    }

    /// Recorded traffic for the chat protocol, such that a correct adapter
    /// passes every contract rule. The frames are the stream two local
    /// models sent, as issue #22 records it: a role-only frame, a reasoning
    /// delta, a tool-call delta, a finish reason, the usage chunk and
    /// `[DONE]`.
    pub fn samples() -> Samples {
        let request = |content: &str| {
            r#"{"model":"qwen","stream":false,"vendor_knob":[1,{"a":null}],"messages":[{"role":"user","content":@@},{"role":"user","content":[{"type":"text","text":"a second message"},{"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}]}],"tools":[{"type":"function","function":{"name":"count","description":"count things"}}]}"#
                .replace("@@", content)
                .into_bytes()
        };
        Samples {
            route: CHAT,
            requests: vec![
                request(r#""the quick brown fox jumps over the lazy dog""#),
                request(r#"[{"type":"text","text":"a second message"}]"#),
            ],
            content: vec![
                "the quick brown fox jumps over the lazy dog".to_string(),
                "a second message".to_string(),
                "second message".to_string(),
            ],
            frames: recorded_stream(),
            backend: backend(),
            is_own_error: |body| {
                serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| {
                    v.get("error")
                        .is_some_and(|e| e.get("message").is_some() && e.get("code").is_some())
                })
            },
        }
    }

    #[test]
    fn the_chat_adapter_passes_every_contract_rule() {
        let violations = contract::check(&Chat, &samples());
        assert_eq!(violations, vec![], "{violations:?}");
    }

    #[test]
    fn the_recorded_stream_reads_as_the_issue_expects() {
        let readings: Vec<Reading> = recorded_stream()
            .iter()
            .map(|f| Chat.read_frame(f.status, &f.bytes))
            .collect();
        assert_eq!(readings, sse::tests::expected(), "{readings:?}");
        // The kinds, for a log line that names a frame.
        let kinds: Vec<Kind> = recorded_stream()
            .iter()
            .map(|f| sse::kind(&f.bytes))
            .collect();
        assert_eq!(
            kinds.iter().map(Kind::to_string).collect::<Vec<_>>(),
            [
                "role_only",
                "content_delta",
                "tool_call_delta",
                "role_only",
                "usage_chunk",
                "end"
            ]
        );
    }

    #[test]
    fn the_contract_rules_catch_a_stream_that_commits_on_a_role_only_frame() {
        // An adapter that commits on the role-only frames of the recorded
        // stream breaks the commit rule and is named.
        struct CommitsEarly;
        impl ProtocolAdapter for CommitsEarly {
            fn name(&self) -> &'static str {
                "chat-early"
            }
            fn routes(&self) -> Vec<Route> {
                Chat.routes()
            }
            fn read_request(&self, route: &Route, body: &[u8]) -> Result<Request, SwitchmanError> {
                Chat.read_request(route, body)
            }
            fn read_frame(&self, status: u16, frame: &[u8]) -> Reading {
                match sse::kind(frame) {
                    Kind::RoleOnly => Reading::new(Effect::Commit),
                    _ => Chat.read_frame(status, frame),
                }
            }
            fn read_body(&self, status: u16, body: &[u8]) -> Reading {
                Chat.read_body(status, body)
            }
            fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError> {
                Chat.rewrite(body, backend)
            }
            fn write_error(&self, error: &SwitchmanError) -> Vec<u8> {
                Chat.write_error(error)
            }
        }
        let violations = contract::check(&CommitsEarly, &samples());
        assert!(!violations.is_empty(), "{violations:?}");
        assert!(
            violations.iter().all(|v| v.adapter == "chat-early"
                && v.rule == contract::COMMIT_ON_CONTENT
                && v.detail.contains("commits before any content")),
            "{violations:?}"
        );
        assert_eq!(contract::check(&Chat, &samples()), vec![]);
    }

    #[test]
    fn a_chat_request_travels_end_to_end_through_the_registry() {
        let registry = Registry::new(vec![Box::new(Chat), Box::new(Echo::new())]).unwrap();
        let violations = registry.check_contracts(|a| {
            if a.name() == "chat" {
                samples()
            } else {
                crate::adapters::testing::samples()
            }
        });
        assert!(violations.is_empty(), "{violations:?}");
        let samples = samples();
        let adapter = registry
            .get(samples.route.method, samples.route.path)
            .expect("the route is registered");
        assert_eq!(adapter.name(), "chat");
        assert!(registry.get(Method::Get, "/v1/models").is_none(), "#24");
        assert!(registry.get(Method::Post, "/v1/models").is_none());
        let request = adapter
            .read_request(&samples.route, &samples.requests[0])
            .unwrap();
        assert_eq!(request.view.census(), "user:2");
        assert_eq!(request.view.tool_names, ["count"]);
        let sent = adapter.rewrite(&request.content, &samples.backend).unwrap();
        let text = String::from_utf8(sent).unwrap();
        assert!(text.contains(r#""model":"qwen4-35b""#), "{text}");
        assert!(text.contains(r#""vendor_knob":[1,{"a":null}]"#), "{text}");
        assert_eq!(adapter.read_body(400, b"{}").effect, Effect::Answer);
        assert_eq!(adapter.read_body(429, b"{}").effect, Effect::Fail);
    }

    #[test]
    fn a_route_that_is_not_the_chat_route_is_not_read() {
        let err = Chat
            .read_request(
                &crate::adapters::Route {
                    method: Method::Post,
                    path: "/v1/models",
                },
                FULL.as_bytes(),
            )
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (404, "not_found"));
    }
}
