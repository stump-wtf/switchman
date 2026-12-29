// Protocol adapters
//
// The line between HTTP and a protocol. Every protocol switchman carries is
// one adapter behind one trait: it declares its routes, reads a request into
// a content-free view, reads a response into effects, edits a body for a
// backend and writes errors in its own format. An adapter does no I/O,
// exposes no type of its protocol or of an HTTP client, and never chooses a
// backend, retries, evaluates policy or fails over. The shell owns all of
// that, and turns the effects into state machine events (ADR-0002).
//
// @joestump 12/28/2026 - Added for issue #17: the traffic half of the trait,
//   the registry with its route conflict check, and the contract tests every
//   adapter runs (#21 passes its chat adapter through them).
// @joestump 12/29/2026 - Adapters are held in an `Arc` and `get` hands one
//   out, so the transport can name the adapter that serves a request across
//   the await points of the proxy handler (#20).

pub mod contract;
#[cfg(test)]
pub mod testing;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use crate::config::Backend;

/// The HTTP method of a route, spelled by switchman and not by a client
/// library, so that no adapter has to name one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    /// The method as a request line and an error message spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One route an adapter serves, method and path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub method: Method,
    pub path: &'static str,
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method, self.path)
    }
}

/// What routing and policy may know about a request, from any protocol. It
/// never holds message text. A field the protocol does not have is absent,
/// never an invented value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestView {
    /// The model the client named, for a chat request.
    pub model: Option<String>,
    /// Whether the client asked for a stream.
    pub stream: bool,
    /// How many messages the request holds.
    pub message_count: usize,
    /// How many tool definitions the request holds.
    pub tool_count: usize,
    /// The operation the request invokes, for a remote procedure protocol.
    pub method: Option<String>,
    /// The name of the tool the request calls.
    pub tool: Option<String>,
    /// The task the request belongs to.
    pub task_id: Option<String>,
    /// The context the request belongs to.
    pub context_id: Option<String>,
    /// The key of the session the request names, when it names one.
    pub session_key: Option<String>,
    /// The shell's estimate of the prompt size, in tokens.
    pub estimated_prompt_tokens: usize,
}

impl RequestView {
    /// Every string field, for the contract tests: none may hold content
    /// from the request.
    pub fn strings(&self) -> impl Iterator<Item = &str> {
        [
            self.model.as_deref(),
            self.method.as_deref(),
            self.tool.as_deref(),
            self.task_id.as_deref(),
            self.context_id.as_deref(),
            self.session_key.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

/// A request as the adapter read it: the view, the content for the
/// classifiers only, and whether a second attempt could repeat it safely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub view: RequestView,
    /// The message text and anything else policy must not see. It goes to
    /// the classifiers and to the backend, and nowhere else.
    pub content: Vec<u8>,
    /// False when a repeated request could act twice, as a tool call can.
    /// The shell commits the attempt when it starts to send such a request.
    pub safe_to_repeat: bool,
}

/// An error switchman reports in a protocol. The adapter turns it into the
/// protocol's own format; the status and the code are the shell's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchmanError {
    /// The HTTP status the client receives.
    pub status: u16,
    /// The stable code, such as `model_not_found`.
    pub code: String,
    /// The message, written for a person.
    pub message: String,
    /// The part of the request at fault, when one is.
    pub param: Option<String>,
}

impl SwitchmanError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: message.into(),
            param: None,
        }
    }
}

/// Token usage exactly as the backend reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

/// The identifiers a response carries, such as the task an agent created.
/// The shell keeps the table that binds them to a backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ids {
    pub task_id: Option<String>,
    pub context_id: Option<String>,
}

/// What one frame or one body means for the attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The first content for the client. Later commits change nothing.
    Commit,
    /// The backend ended the response with an error of its own.
    Answer,
    /// The backend failed.
    Fail,
    /// The response is complete.
    End,
    /// None of these.
    Neutral,
}

/// The adapter's reading of one frame of a stream, or of the body of a
/// response that is not streamed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub effect: Effect,
    pub usage: Option<Usage>,
    pub ids: Ids,
}

impl Reading {
    pub fn new(effect: Effect) -> Self {
        Self {
            effect,
            usage: None,
            ids: Ids::default(),
        }
    }
}

/// One protocol. Compiled in and registered by name. Every method is a pure
/// function of its bytes and the configuration: no I/O, no clock, no state,
/// and no access to a connection. An adapter that needs an HTTP client for
/// management receives the shared one, never one of its own.
// Governing: ADR-0008, SPEC-0005 REQ "Protocol Adapter Framework", REQ "Response Effects"
pub trait ProtocolAdapter: Send + Sync {
    /// Its name, as configuration and error messages spell it.
    fn name(&self) -> &'static str;

    /// The routes it serves. Empty for an adapter with the management half
    /// only; such a request receives `404`.
    fn routes(&self) -> Vec<Route>;

    /// Reads a request on `route`. `Err` is an error for the client, in the
    /// switchman status and code; `write_error` renders it.
    // Governing: SPEC-0005 REQ "Protocol Adapter Framework"
    fn read_request(&self, route: &Route, body: &[u8]) -> Result<Request, SwitchmanError>;

    /// Reads one frame of a streamed response from its bytes and the HTTP
    /// status alone.
    // Governing: ADR-0002, SPEC-0005 REQ "Response Effects"
    fn read_frame(&self, status: u16, frame: &[u8]) -> Reading;

    /// Reads the body of a response that is not streamed. An error body is
    /// read up to the shell's size limit before this is asked. From a
    /// successful body only the usage and the IDs are read, because the
    /// first byte already committed the attempt.
    // Governing: ADR-0002, SPEC-0005 REQ "Response Effects"
    fn read_body(&self, status: u16, body: &[u8]) -> Reading;

    /// Changes a field of a request for one backend, such as the model the
    /// backend knows. Everything else passes through as the client sent it.
    // Governing: SPEC-0005 REQ "Protocol Adapter Framework"
    fn rewrite(&self, body: &[u8], backend: &Backend) -> Result<Vec<u8>, SwitchmanError>;

    /// Writes an error in the protocol's own format.
    // Governing: SPEC-0005 REQ "Protocol Adapter Framework"
    fn write_error(&self, error: &SwitchmanError) -> Vec<u8>;
}

/// Two adapters declared the same method and path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteConflict {
    pub route: Route,
    pub first: &'static str,
    pub second: &'static str,
}

impl fmt::Display for RouteConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "adapters `{}` and `{}` both declare {}",
            self.first, self.second, self.route
        )
    }
}

/// Why the adapters could not be registered. Either one names two adapters,
/// so the operator knows which tables to fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// Two adapters declared the same method and path. Startup fails with
    /// it; the order of registration settles nothing.
    Route(RouteConflict),
    /// Two adapters registered the same name.
    Name { name: &'static str },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::Route(conflict) => conflict.fmt(f),
            RegistryError::Name { name } => {
                write!(f, "two adapters registered the name `{name}`")
            }
        }
    }
}

impl std::error::Error for RegistryError {}

/// The registered adapters, by route. Built once at startup; a route claimed
/// twice is refused and not resolved by order. Its Debug names the adapters
/// and no more: a sample body could be anything.
// Governing: ADR-0008, SPEC-0005 REQ "Protocol Adapter Framework"
pub struct Registry {
    adapters: Vec<Arc<dyn ProtocolAdapter>>,
    routes: HashMap<Route, usize>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.adapters().map(|a| a.name()).collect();
        f.debug_struct("Registry")
            .field("adapters", &names)
            .finish()
    }
}

impl Registry {
    /// Registers the adapters.
    pub fn new(adapters: Vec<Box<dyn ProtocolAdapter>>) -> Result<Self, RegistryError> {
        let adapters: Vec<Arc<dyn ProtocolAdapter>> = adapters.into_iter().map(Arc::from).collect();
        let mut routes: HashMap<Route, usize> = HashMap::new();
        let mut names: HashMap<&'static str, usize> = HashMap::new();
        for (index, adapter) in adapters.iter().enumerate() {
            if names.insert(adapter.name(), index).is_some() {
                return Err(RegistryError::Name {
                    name: adapter.name(),
                });
            }
            for route in adapter.routes() {
                if let Some(first) = routes.insert(route, index) {
                    return Err(RegistryError::Route(RouteConflict {
                        route,
                        first: adapters[first].name(),
                        second: adapter.name(),
                    }));
                }
            }
        }
        Ok(Self { adapters, routes })
    }

    /// The adapter that serves a method and path, `None` for a `404`.
    pub fn get(&self, method: Method, path: &str) -> Option<Arc<dyn ProtocolAdapter>> {
        self.routes
            .iter()
            .find(|(route, _)| route.method == method && route.path == path)
            .map(|(_, index)| self.adapters[*index].clone())
    }

    /// Runs the contract tests on every registered adapter, with the
    /// samples given for each. The result names every adapter that broke a
    /// rule and the rule it broke; an empty list means every adapter passed.
    pub fn check_contracts(
        &self,
        samples: impl Fn(&dyn ProtocolAdapter) -> contract::Samples,
    ) -> Vec<contract::Violation> {
        self.adapters()
            .flat_map(|adapter| contract::check(adapter, &samples(adapter)))
            .collect()
    }

    /// The registered adapters, in registration order.
    pub fn adapters(&self) -> impl Iterator<Item = &dyn ProtocolAdapter> {
        self.adapters.iter().map(|a| a.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::testing::{Echo, ManagementOnly};

    #[test]
    fn two_adapters_that_claim_one_route_fail_startup_naming_both() {
        let mut clash = Echo::new();
        clash.routes = vec![Route {
            method: Method::Post,
            path: "/v1/chat/completions",
        }];
        let mut other = clash.clone();
        other.name = "openai";
        let err = Registry::new(vec![Box::new(clash), Box::new(other)]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "adapters `echo` and `openai` both declare POST /v1/chat/completions"
        );
    }

    #[test]
    fn an_adapter_without_the_traffic_half_declares_no_route() {
        let registry = Registry::new(vec![Box::new(ManagementOnly)]).unwrap();
        assert!(registry.get(Method::Post, "/mcp/x").is_none());
        assert_eq!(registry.adapters().count(), 1);
    }

    #[test]
    fn a_route_is_found_by_method_and_path() {
        let registry =
            Registry::new(vec![Box::new(Echo::new()), Box::new(ManagementOnly)]).unwrap();
        let echo = registry.get(Method::Post, "/echo").unwrap();
        assert_eq!(echo.name(), "echo");
        assert!(registry.get(Method::Get, "/echo").is_none());
        assert!(registry.get(Method::Post, "/echo/other").is_none());
    }

    #[test]
    fn the_same_name_is_refused() {
        let err = Registry::new(vec![Box::new(Echo::new()), Box::new(Echo::new())]).unwrap_err();
        assert_eq!(err.to_string(), "two adapters registered the name `echo`");
    }
}
