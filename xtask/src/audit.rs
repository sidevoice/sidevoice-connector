//! `cargo xtask audit`: every lock file of the repository against the RustSec advisory database, with `cargo audit`
//! (cargo-audit, on the `PATH`). Vulnerabilities and `unsound` advisories fail it; unmaintained and yanked crates are
//! warnings. The advisories accepted for now, and why, are in `.cargo/audit.toml`.

use std::process::Command;

pub(crate) fn check() -> Result<(), String> {
    let root = crate::util::repo();
    let listed = Command::new("git")
        .args(["ls-files", "--", "*Cargo.lock"])
        .current_dir(&root)
        .output()
        .map_err(|error| format!("git ls-files: {error}"))?;
    let locks = String::from_utf8_lossy(&listed.stdout);
    if !listed.status.success() || locks.is_empty() {
        return Err("git ls-files found no Cargo.lock".into());
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut failed = Vec::new();
    for lock in locks.lines() {
        println!("== {lock}");
        let status = Command::new(&cargo)
            .args(["audit", "--deny", "unsound", "--file", lock])
            .current_dir(&root)
            .status()
            .map_err(|error| format!("cargo audit: {error}"))?;
        if !status.success() {
            failed.push(lock);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("cargo audit failed for {}", failed.join(", ")))
    }
}
