//! The harness round-trip suite (sidevoice-connector#286): for each harness, its CLI runs against a mock model
//! (`mock.rs`), with the connector's real MCP server registered by the connector itself, and a message delivered
//! through the connector's real path must come back as the agent's `voice_say` (`driver.rs`): idle and busy
//! injection, identify, busy/idle state and model. No account, no network beyond loopback.
//!
//! Needs the pinned core and the harness's CLI on the machine, so every test is `#[ignore]`d: it runs when asked for,
//! before a release or a change to an adapter (the `harness-suite` workflow, on demand and nightly), not per PR.
//!
//! ```text
//! cargo xtask core        # once: the pinned core (target/sidevoice-core)
//! cargo test -p sidevoice-connector --test roundtrip -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A new harness: its own file (its `join` function and its `#[test]`, see [`driver::run`]) and one `mod` line below. Its
//! CLI's model API is one the mock already speaks; what is particular to its agent goes in its file, through the mock's
//! hooks (`mock.rs`). Only a new model wire API is an edit to `mock.rs`.
#![allow(clippy::disallowed_macros)] // test output is not logging
#[path = "../support/mod.rs"]
mod support;

mod claude;
mod codex;
mod copilot;
mod driver;
mod grok;
mod mock;
mod openclaw;
mod opencode;
