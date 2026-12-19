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
//! A new harness: one module with a `join` function (see [`driver::run`]), and one test below. Its CLI's
//! model API is one the mock already speaks (`mock.rs`), or one more `parse_*`/`render_*` there.
#![allow(clippy::disallowed_macros)] // test output is not logging
#[path = "../support/mod.rs"]
mod support;

mod claude;
mod codex;
mod driver;
mod mock;
mod opencode;

#[test]
#[ignore = "needs the pinned core and a Claude Code CLI: see the header"]
fn claude_code() {
    driver::run("claude", claude::join);
}

#[cfg(unix)]
#[test]
#[ignore = "needs the pinned core and a Codex CLI: see the header"]
fn codex() {
    driver::run("codex", codex::join);
}

#[test]
#[ignore = "needs the pinned core and an OpenCode 2 CLI (`@opencode/cli`): see the header"]
fn opencode() {
    driver::run("opencode", opencode::join);
}

#[test]
#[ignore = "needs the pinned core and an OpenCode 2 CLI (`@opencode/cli`): see the header"]
fn opencode_busy_steer() {
    opencode::busy_steer();
}
