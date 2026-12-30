//! Build tooling for the connector, run as `cargo xtask <command>` (alias in `.cargo/config.toml`).
//!
//! - `audit`: every Cargo.lock against the RustSec advisory database (xtask/src/audit.rs).
//! - `dist`: build the release binary for this host (Linux: against glibc `glibc::FLOOR`, with cargo-zigbuild)
//!   and package it, with its licence notices and the pinned core release's archive for this host (checked as
//!   `core` checks it), as the archive `target/dist/sidevoice-connector-<target>.tar.zst`; then `verify` it. The binary in the
//!   archive has no debug sections: they are split off into `target/dist/debug` (`debug_files.rs`).
//! - `verify ARCHIVE`: unpack it somewhere else, check its inventory (the core inside included), what the binary
//!   links and (Linux) that it needs no glibc newer than the floor the inventory records, and run it from there: it
//!   must report the version and build identity the inventory names, and stage the core it carries into a release,
//!   checked against its own inventory.
//! - `unpack ARCHIVE DIR`: unpack it into DIR, checked against its inventory as `verify` checks it; prints its root.
//! - `unpack-core ARCHIVE DIR`: as `unpack` (into `DIR/connector`), then the core archive it carries unpacked into
//!   `DIR/core`, which must hold the core's program; prints the core's root. The Windows signature gate reads both.
//! - `verify-floor ARCHIVE` (Linux, needs Docker): `verify`, running the binary in a container of the oldest
//!   distribution it supports, whose glibc is the floor (`glibc::FLOOR_IMAGE`). The core is not run there: the
//!   pinned core release has a floor of its own.
//! - `manifest DIR [--tag vX.Y.Z]`: check every target's archive in DIR, give each its published name and write
//!   `sidevoice-connector-manifest.json` and `SHA256SUMS`; with a tag, the crate version must be that release.
//! - `publish DIR TAG`: attach every file in DIR to the release TAG (for `nightly`, move the tag here first and drop
//!   older assets), download them back, check them against `SHA256SUMS` and the attestation, and publish.
//! - `core [DIR]`: download the sidevoice-core release pinned by the workspace `sidevoice-platform` tag in `Cargo.toml` for this host, check it against that
//!   release's `SHA256SUMS`, manifest and attestation, and unpack it into DIR (default `target/sidevoice-core`),
//!   with the checked archive beside it: where the connector's tests find the real core.
//! - `codex [DIR]`: install the pinned Codex CLI from npm into DIR (default `target/codex`), where the registration
//!   test finds it.
//! - `npm ARCHIVE...`: the npm packages of those archives (`@sidevoice/sidevoice-<os>-<cpu>` each) and the launcher
//!   `sidevoice`, packed into `target/npm` (xtask/src/npm.rs).
//! - `npm-smoke`: install the launcher and this machine's package from `target/npm` as a person does and run
//!   `npx sidevoice --version --json` from there.
//! - `npm-publish TAG`: the npm packages of the GitHub release TAG's checked assets, published by trusted publishing:
//!   the platform packages, then the launcher as a staged version a maintainer approves.
//! - `sentry-upload` (needs `sentry-cli` and `SENTRY_AUTH_TOKEN`): the release `sidevoice-connector@<version>` and the debug
//!   files `dist` left in `target/dist/debug` (`debug_files.rs`), to Sentry (connector/src/crash.rs); only the release and
//!   nightly workflows run it.
//! - `e2e ARCHIVE`: on a disposable machine (a CI runner), the archive packed into local npm tarballs and installed through offline npx:
//!   this user's real service manager and the real Claude Code and Codex CLIs; `install`, `pair-device`,
//!   `agents connect`, `uninstall`, and what each must leave (xtask/src/e2e.rs).
//! - `fixtures`: `core` and `codex`, into their default directories: what `cargo test` runs against.
//! - `testbench [ARGS...]` (or `bench`): the test bench (testbench/README.md): the pinned core (fetched when
//!   missing), this build, and `sidevoice-testbench ARGS` run on them.

// Build tooling: its output is for the person running it, not a log.
#![allow(clippy::disallowed_macros)]

mod archive;
mod audit;
mod codex;
mod core;
mod debug_files;
mod dist;
mod e2e;
mod glibc;
mod host;
mod manifest;
mod notices;
mod npm;
mod publish;
// One file for three repositories, each with its own rustfmt settings: not reformatted.
#[rustfmt::skip]
mod remap;
mod sentry;
mod testbench;
mod util;
mod verify;

use std::env;
use std::path::Path;

pub(crate) type Result<T> = std::result::Result<T, String>;

use sidevoice_platform::target::{self, TARGETS};

/// The crate whose binary is released.
pub(crate) const PACKAGE: &str = "sidevoice-connector";
/// The archive's single root directory.
pub(crate) const ROOT_NAME: &str = "sidevoice-connector";
/// The connector's program inside the archive, without the suffix a target gives programs (`entrypoint`).
pub(crate) const ENTRYPOINT_STEM: &str = "bin/sidevoice-connector";

/// The connector's program inside the archive of `target`: the `entrypoint` its inventory names.
pub(crate) fn entrypoint(target: &str) -> String {
    target::by_name(target)
        .expect("validated release target")
        .exe_name(ENTRYPOINT_STEM)
}
/// The windowless launcher of the Windows service tasks (connector/src/background.rs), beside the connector in the
/// Windows archive only; the connector's `Service::BACKGROUND`. Its stem, with no suffix.
pub(crate) const BACKGROUND_STEM: &str = "bin/sidevoice-background";
/// The crate binary that is it.
pub(crate) const BACKGROUND_BIN: &str = "sidevoice-background";

/// The launcher inside the archive of `target`, when that target has one.
pub(crate) fn background(target: &str) -> Option<String> {
    target::by_name(target)
        .filter(|target| target.os == "windows")
        .map(|target| target.exe_name(BACKGROUND_STEM))
}
/// Where the archive carries the pinned core release archive, as the core published it.
pub(crate) const CORE_DIR: &str = "core";
/// The inventory every archive carries at its root.
pub(crate) const INVENTORY: &str = "connector.json";
pub(crate) const MANIFEST: &str = "sidevoice-connector-manifest.json";
pub(crate) const KIND: &str = "sidevoice-connector-v1";

const USAGE: &str =
    "usage: cargo xtask audit | dist [build | package] | unpack ARCHIVE DIR | unpack-core ARCHIVE DIR | verify ARCHIVE | verify-floor ARCHIVE | manifest DIR [--tag vX.Y.Z] | publish DIR TAG | npm ARCHIVE... | npm-smoke | npm-publish TAG | sentry-upload | e2e ARCHIVE | fixtures | core [DIR] | codex [DIR] | testbench [ARGS...]";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["audit"] => audit::check(),
        ["dist"] => dist::dist(),
        ["dist", "build"] => dist::build(),
        ["dist", "package"] => dist::package(),
        // An archive unpacked and checked against its inventory, as `verify` does; prints its root.
        ["unpack", archive, dir] => archive::unpack_checked(Path::new(archive), Path::new(dir))
            .map(|(root, _)| println!("{}", root.display())),
        // The core that archive carries, unpacked beside it; prints the core's root.
        ["unpack-core", archive, dir] => core::unpack_carried(Path::new(archive), Path::new(dir))
            .map(|root| println!("{}", root.display())),
        ["verify", archive] => verify::verify(Path::new(archive), None),
        ["verify-floor", archive] => verify::verify(Path::new(archive), Some(glibc::FLOOR_IMAGE)),
        ["manifest", dir] => manifest::manifest(Path::new(dir), None),
        ["manifest", dir, "--tag", tag] => manifest::manifest(Path::new(dir), Some(tag)),
        ["publish", dir, tag] => publish::publish(Path::new(dir), tag),
        ["core"] => core::core(&util::repo().join(core::DEFAULT_DIR)),
        ["core", dir] => core::core(Path::new(dir)),
        ["codex"] => codex::codex(&util::repo().join(codex::DEFAULT_DIR)),
        ["codex", dir] => codex::codex(Path::new(dir)),
        ["fixtures"] => core::core(&util::repo().join(core::DEFAULT_DIR))
            .and_then(|()| codex::codex(&util::repo().join(codex::DEFAULT_DIR))),
        ["npm", archives @ ..] if !archives.is_empty() => {
            let archives: Vec<&Path> = archives.iter().map(Path::new).collect();
            npm::npm_packages(&archives)
        }
        ["npm-smoke"] => npm::smoke(),
        ["sentry-upload"] => sentry::upload(),
        ["e2e", archive] => e2e::e2e(Path::new(archive)),
        ["npm-publish", tag] => npm::publish(tag),
        ["testbench" | "bench", args @ ..] => testbench::testbench(args),
        _ => Err(USAGE.into()),
    };
    if let Err(error) = result {
        eprintln!("xtask: {error}");
        std::process::exit(1);
    }
}
