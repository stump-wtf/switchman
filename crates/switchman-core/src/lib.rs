//! Switchman's decision core.
//!
//! Everything that decides where a request goes lives here: classification
//! results, policy evaluation, candidate ordering and the failover state
//! machine. The crate is pure and synchronous on purpose. It takes no
//! `tokio`, no network and no filesystem, so its functions can be proved
//! with Verus and shared with a model checker. The async binary in
//! `switchman` is a thin adapter that reads bytes, calls this crate and
//! writes bytes.
