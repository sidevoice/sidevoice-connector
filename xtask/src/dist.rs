//! `cargo xtask dist`: build the release binary for this host and package it as the release archive.
//!
//! On Linux the binary is linked against glibc [`glibc::FLOOR`] (`cargo zigbuild`, zig's glibc stubs), not against
//! the build machine's, so it runs on every distribution from that release on; the inventory records the floor and
//! `verify` checks the binary needs nothing newer.
//!
//! It runs in two halves, so that something can happen to the shipped programs in between (Windows: Authenticode
//! signing, in `release.yml`): `cargo xtask dist build` builds them and leaves them as they will ship in
//! [`STAGE_DIR`]`/bin`; `cargo xtask dist package` packages what is there and verifies the archive. `cargo xtask dist`
//! is both, one after the other. Every digest (the inventory's, the archive's) is taken by `package`, of the programs
//! as they are then.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::json;
use sidevoice_platform::target::ReleaseTarget;

use crate::archive::write_archive;
use crate::debug_files;
use crate::glibc;
use crate::host::chmod;
use crate::notices::stage_notices;
use crate::remap;
use crate::util::*;
use crate::verify::verify;
use crate::{
    background, core, entrypoint, Result, BACKGROUND_BIN, CORE_DIR, INVENTORY, KIND, PACKAGE,
    ROOT_NAME,
};

/// Where `dist` leaves the archive.
pub(crate) const DIST_DIR: &str = "target/dist";
/// Where `dist build` leaves the programs that ship (below `bin/`, as in the archive) for `dist package`.
pub(crate) const STAGE_DIR: &str = "target/dist-stage";

/// `cargo xtask dist`: [`build`], then [`package`].
pub(crate) fn dist() -> Result<()> {
    build()?;
    package()
}

/// `cargo xtask dist build`: builds the release programs and leaves them in [`STAGE_DIR`]`/bin` exactly as they ship:
/// their debug files split off (into `target/dist/debug`), checked to name no directory of this machine.
pub(crate) fn build() -> Result<()> {
    let repo = repo();
    let target = host_target()?;
    let source_sha = git(&["rev-parse", "HEAD"])?;
    let version = connector_version()?;
    let release_target =
        sidevoice_platform::target::by_name(target).expect("validated build target");
    let triple = release_target.triple;
    let linux = release_target.os == "linux";
    // On Linux, cargo-zigbuild's `<triple>.<glibc>` target links against that glibc release; the binary lands in
    // target/<triple>/release.
    let (subcommand, build_target) = if linux {
        ("zigbuild", Some(format!("{triple}.{}", glibc::FLOOR)))
    } else {
        ("build", None)
    };
    let built = built_dir(release_target);
    let mut build = Command::new(cargo());
    // Only the connector (and on Windows its windowless launcher): the test bench (testbench/) is a package of its own
    // and is not released.
    build.args([
        subcommand,
        "--locked",
        "--release",
        "--package",
        PACKAGE,
        "--bin",
        PACKAGE,
    ]);
    if background(target).is_some() {
        build.args(["--bin", BACKGROUND_BIN]);
    }
    if let Some(build_target) = &build_target {
        build.args(["--target", build_target]);
    }
    // Paths of this machine out of the panic locations and the debug files (remap.rs).
    build.args(remap::cargo_args(&repo, &repo)?);
    // The build identity the binary reports (connector/build.rs).
    let status = build
        .env("SIDEVOICE_CONNECTOR_BUILD_SHA", &source_sha)
        .env("SIDEVOICE_CONNECTOR_TARGET", target)
        .env("SIDEVOICE_CONNECTOR_VERSION", &version)
        .current_dir(&repo)
        .status()
        .map_err(|error| format!("cargo {subcommand}: {error}"))?;
    if !status.success() {
        return Err(format!("cargo {subcommand} failed"));
    }

    // Never what an earlier build left.
    let stage = repo.join(STAGE_DIR);
    let _ = fs::remove_dir_all(&stage);
    mkdir(&stage.join("bin"))?;
    let binary = stage.join(entrypoint(target));
    write(
        &binary,
        &read(&built.join(release_target.exe_name(PACKAGE)))?,
    )?;
    chmod(&binary, 0o755)?;
    // The debug files go beside the archive (`target/dist/debug`, `cargo xtask sentry-upload`); the shipped binary carries none.
    debug_files::split(
        release_target,
        &built.join(release_target.exe_name(PACKAGE)),
        &binary,
    )?;
    // The shipped binary, debug sections gone, names no directory of this machine in its panic locations (remap.rs).
    remap::check(&binary, &repo)?;
    if let Some(launcher) = background(target) {
        let staged = stage.join(&launcher);
        write(
            &staged,
            &read(&built.join(release_target.exe_name(BACKGROUND_BIN)))?,
        )?;
        chmod(&staged, 0o755)?;
        // The launcher is built with the same flags: it names no directory of this machine either.
        remap::check(&staged, &repo)?;
    }
    println!(
        "{}",
        json!({"target": target, "version": version, "staged": stage.join("bin")})
    );
    Ok(())
}

/// `cargo xtask dist package`: packages the programs `dist build` left in [`STAGE_DIR`]`/bin`, as they are now, with
/// the licence, the notices and the pinned core into the release archive in [`DIST_DIR`], then verifies it.
pub(crate) fn package() -> Result<()> {
    let repo = repo();
    let target = host_target()?;
    let source_sha = git(&["rev-parse", "HEAD"])?;
    let epoch: u64 = git(&["show", "-s", "--format=%ct", "HEAD"])?
        .parse()
        .map_err(|_| "commit time")?;
    let version = connector_version()?;
    let release_target =
        sidevoice_platform::target::by_name(target).expect("validated build target");
    let triple = release_target.triple;
    let linux = release_target.os == "linux";

    let work = TempDir::new("sidevoice-connector-dist")?;
    let stage = work.0.join(ROOT_NAME);
    mkdir(&stage.join("bin"))?;
    mkdir(&stage.join("notices"))?;
    let entrypoint = entrypoint(target);
    let mut executables = vec![entrypoint.clone()];
    executables.extend(background(target));
    let staged = repo.join(STAGE_DIR);
    for program in &executables {
        let bytes = read(&staged.join(program))
            .map_err(|error| format!("{error} (`cargo xtask dist build` stages it)"))?;
        let copy = stage.join(program);
        write(&copy, &bytes)?;
        chmod(&copy, 0o755)?;
    }
    write(&stage.join("LICENSE"), &read(&repo.join("LICENSE"))?)?;
    stage_notices(&stage.join("notices"), triple)?;
    // The core travels inside: the pinned release's archive for this target, checked against its attestation.
    let pinned = core::fetch(target)?;
    let core_archive = format!("{CORE_DIR}/{}", pinned.name);
    mkdir(&stage.join(CORE_DIR))?;
    write(&stage.join(&core_archive), &read(&pinned.archive())?)?;

    let mut files = Vec::new();
    for (name, is_dir) in walk(&stage)? {
        if !is_dir {
            files.push(file_record(&stage.join(&name), &name)?);
        }
    }
    let count = files.len();
    let mut inventory = json!({"schema": 1, "kind": KIND, "version": version, "target": target,
                               "source_sha": source_sha, "entrypoint": entrypoint, "files": files,
                               "core": {"version": pinned.version, "archive": core_archive,
                                        "sha256": pinned.sha256, "size": pinned.size,
                                        "source_sha": pinned.source_sha}});
    if linux {
        inventory["glibc"] = glibc::FLOOR.into();
    }
    write(&stage.join(INVENTORY), &canonical(&inventory))?;

    let archive = repo
        .join(DIST_DIR)
        .join(release_target.archive_name(ROOT_NAME, None));
    let executables: Vec<&str> = executables.iter().map(String::as_str).collect();
    write_archive(&work.0, ROOT_NAME, &executables, epoch, &archive)?;
    let bytes = read(&archive)?;
    println!(
        "{}",
        json!({"target": target, "version": version, "name": archive.file_name().map(|name| name.to_string_lossy()),
               "size": bytes.len(), "sha256": sha256(&bytes), "files": count})
    );
    verify(&archive, None)
}

/// Where `dist` finds the release binary it built: on Linux below the target's triple, where `cargo zigbuild` puts what it
/// builds for a glibc floor.
fn built_dir(target: &ReleaseTarget) -> PathBuf {
    let release = repo().join("target");
    if target.os == "linux" {
        release.join(target.triple).join("release")
    } else {
        release.join("release")
    }
}
