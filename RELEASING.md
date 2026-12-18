# Releasing

This file is self-sufficient: it holds what anyone needs to build, release and download this repository. The maintainers also follow an internal release guideline shared by all Sidevoice repositories ([releasing guideline](https://github.com/sidevoice/.github-private/blob/main/docs/releasing.md), maintainers only; nothing here depends on it).

One version for the connector, tagged `vX.Y.Z`. It lives in `connector/Cargo.toml` (the build tooling at
the workspace root and `testbench/` carry the same one, and `Cargo.lock` both); release-please moves them together
(`release-please-config.json`). Never edit it by hand. The connector is distributed as GitHub Releases of this
repository, one archive per target, and on npm as the package `sidevoice` with one package per platform built from
those very archives ([npm](#npm-what-is-published-and-how-to-add-a-platform)).

The earlier Node package, `@sidevoice/uplink` on npm, is deprecated and no longer in this repository.

## What each act means

| Act | Who | What happens |
|---|---|---|
| Open / update a PR | anyone | `ci`: format and Clippy (Linux and macOS), then on every target the tests, the release packaging (`cargo xtask dist`) and its npm packages, installed and run (`cargo xtask npm`, `npm-smoke`); then each archive installed [end to end](#end-to-end) on a fresh runner of its OS; publishing nothing. **PR title is a conventional commit**. |
| Squash-merge into `main` | reviewer | The PR title becomes the commit. `release` runs: per target it runs the tests, builds and packages the connector, and installs that archive [end to end](#end-to-end); only then it attests the assets, attaches them to the `nightly` pre-release, reads them back, verifies them and publishes. release-please opens or updates the **release PR** ("chore(main): release X.Y.Z"). |
| Merge the release PR | a maintainer | **This is the release.** release-please tags `vX.Y.Z` and creates a draft GitHub Release whose notes are that version's changelog; `release` runs from the tag, attaches and verifies the assets, and publishes the Release; then it publishes the platform packages to npm and **stages** the launcher `sidevoice`. |
| Approve the staged `sidevoice` on npmjs.com | a maintainer (2FA), other than the one who cut the release | The version reaches people: `npx sidevoice` installs it (dist-tag `latest`, or `next` for a candidate). |

The tests are part of the build: an asset is only produced on a target where the whole suite passed. Everything
besides the GitHub steps is code in `xtask/` (`cargo xtask fixtures | dist | unpack | unpack-core | verify | verify-floor | manifest |
publish | npm | npm-smoke | npm-publish`):

- `cargo xtask fixtures` fetches what the tests run against: the sidevoice-core release whose version is the
  workspace `sidevoice-platform` tag in `Cargo.toml` (`vX.Y.Z`), its archive for this machine checked against that release's `SHA256SUMS`,
  `native-core-manifest.json` and `attestation.sigstore.json` (signed by the core's `release.yml` on `main`), into
  `target/sidevoice-core` (unpacked, with the checked archive beside it); and the pinned Codex CLI into
  `target/codex`. Without them the tests that need them are skipped locally and fail in CI.
- `cargo test --locked` runs the unit tests and the integration tests in `connector/tests/`: the
  connector against the real core, registration with the real Codex CLI, and (macOS) the login service under the
  real launchd. The real-Claude round trip (`claude_roundtrip.rs`) is `#[ignore]`d: it uses a real account, so it never
  runs here; run it by name before a release or a change to the harness adapters (credentials and setup are in its
  header):
  `cargo test -p sidevoice-connector --test claude_roundtrip -- --ignored --nocapture`.
  The harness round-trip suite (`connector/tests/roundtrip/`) does the same for every harness against a mock model, with
  no account: also `#[ignore]`d, run by the `harness-suite.yml` workflow (by hand, and nightly) on Linux, macOS and
  Windows, never per pull request: `cargo test -p sidevoice-connector --test roundtrip -- --ignored --nocapture`.
- `cargo xtask dist` builds this machine's release binary and packages it exactly as the release does (it is `cargo xtask dist build`
  then `cargo xtask dist package`, which the release runs as two steps to sign the Windows programs in between), with the
  pinned core release's archive for this machine (fetched and checked as `fixtures` checks it), then verifies the
  archive by unpacking it elsewhere and running the connector from there: its version and build identity, and
  `stage-core`, which stages the core it carries into a release, checked against the core's own inventory. A pull
  request already runs it on every target. On Linux it needs [zig](https://ziglang.org) and
  [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) on the `PATH` (CI installs the versions pinned in
  `.github/actions/setup`): see [Linux: the glibc floor](#linux-the-glibc-floor).
- `cargo xtask verify-floor <archive>` (Linux, needs Docker) verifies a Linux archive again, running the connector
  in a container of the oldest distribution it supports. CI runs it after `dist` on both Linux targets.
- `cargo xtask npm <archive>...` makes the npm packages of those archives and the launcher, in `target/npm`;
  `cargo xtask npm-smoke` installs the launcher and this machine's package from there into a temporary prefix, as a
  person installs them, and runs `npx sidevoice --version --json`: it must be that package's build. It also checks
  the exit status passes through and that another platform gets a clear refusal. CI runs both after `dist` on every
  target. See [npm](#npm-what-is-published-and-how-to-add-a-platform).
- `cargo xtask e2e <archive>` installs that archive end to end, as a person installs it: see
  [End to end](#end-to-end).

## End to end

Every archive a run builds is installed for real before that run can publish it (`e2e.yml`, called by `ci.yml` on
every pull request and by `release.yml` between `dist` and `publish`): on a fresh runner of each target, from the
`dist-<target>` artifact of the same run, never a published release. `cargo xtask e2e` (`xtask/src/e2e.rs`) installs
the real Claude Code and Codex CLIs with npm (pinned: `CLAUDE_CODE_VERSION` there, `codex::VERSION`), with no login,
then packs that archive with the release npm builder and supplies both local tarballs to
`npx --offline --package <platform.tgz> --package <launcher.tgz> -- sidevoice install`, with an isolated cache
and prefix and an invalid registry. No registry Sidevoice package can take part. The same npx invocation runs
`uninstall`; intermediate commands use the installed stable binary, as agent registrations do. This replaces
the duplicate archive installation pass; packing and npx install durations are logged.

This differs from a normal `npx sidevoice install`: the platform package is supplied as an explicit root package,
rather than resolved through the launcher's `optionalDependencies` and npm's `os`/`cpu` filtering. The test uses
npm 11.21.0 on Node 24; it does not verify the README's Node 18+ promise.

The test compares the launcher's version, target and source SHA with the archive inventory, then checks
`install` (both jobs defined and running in this user's service manager, `core.json`, the core's health and port,
both agents found and left unconnected), `pair-device` (a code), `agents` and `agents connect` for both
(the registration in each agent's own configuration, naming the installation's command, and working), and
`uninstall` (no job, definition, process, release or registration left; in the data directory only the locks and the
stop it keeps on purpose). It changes the machine for real, so it runs only where `CI` is set or `SIDEVOICE_E2E=1`.

What the runners need, and why:

- **Windows** (Task Scheduler): the tasks run as the user with their interactive token, so only while that user is
  logged on. The hosted runner's user, `runneradmin`, is: it is logged on at the console (`query user`: session
  `console`, Active; the job prints it first), so both tasks run (`Running`, `LastTaskResult` 267009, "still
  running"). A runner without such a session (a self-hosted runner run as a service) would not start them, and the
  test fails at "both jobs running" rather than pass on something weaker.
- **Linux** (the systemd user manager): a runner's user has no login session, so no user manager. The job enables
  lingering for it and sets the `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` a login session gives; without them
  the connector falls back to running on demand, which the test refuses (it requires `service: systemd`).
- **macOS** (launchd): the runner's user is logged in to the GUI, so its `gui/<uid>` domain exists; nothing to do.

## Linux: the glibc floor

A Linux binary only starts where the system's C library is at least as new as the newest glibc symbol it was linked
against. Built plainly on the `ubuntu-24.04` runners, the connector would need glibc 2.39 and refuse to start on
most systems still in use. So the floor is fixed in `xtask/src/glibc.rs` (`FLOOR`, today **glibc 2.28**: Debian 10,
Ubuntu 20.04, RHEL/AlmaLinux 8, Amazon Linux 2023 and every later release) and enforced:

- `dist` links the Linux binary with `cargo zigbuild --target <arch>-unknown-linux-gnu.2.28` (zig's glibc 2.28
  stubs instead of the runner's library) and records the floor in the archive's inventory (`"glibc": "2.28"`).
- `verify` reads the binary's GLIBC symbol versions (`readelf --version-info`) and fails if any is newer than the
  floor the inventory records; its report gives the floor and the newest version the binary really needs.
- `verify-floor` runs the connector in `almalinux:8` (pinned by digest in `glibc.rs`), checking first that the
  container's glibc is exactly the floor.

Raising or lowering the floor is a change of `FLOOR` and `FLOOR_IMAGE` together, and of the requirements in the
README. Only the connector binary is covered: the tests still run on the `ubuntu-24.04` runners because the
sidevoice-core release they run against (the `sidevoice-platform` tag) has its own floor. For the same reason `verify-floor` does not
stage or run the core the archive carries; `verify` does, on the build machine. Until a core release with the same
floor is pinned, the package as a whole needs the core's floor.

## Crash reports

The connector sends its own crash reports to Sentry (`connector/README.md`, "Crash reports"; `connector/src/crash.rs`). Only the
release and nightly builds can: `release.yml` gives `cargo xtask dist` the organisation's variable `SENTRY_DSN` as
`SIDEVOICE_SENTRY_DSN`, which the build bakes in (`option_env!`); a pull request, a local build and `cargo test` have none,
and a build without a DSN asks and sends nothing. `vars` need no passing to a called workflow, but a secret does:
`release-please.yml` hands `SENTRY_AUTH_TOKEN` to `release.yml` by name (declared under `workflow_call.secrets`, never
`secrets: inherit`). The token needs only `project:releases` and `project:write`.

The release profile keeps line tables and does not strip (`debug = "line-tables-only"`, `strip = "none"`, as on MSVC a
build that strips has no PDB), and `.cargo/config.toml` links Linux with `--build-id=sha1`. `cargo xtask dist` then splits the
debug files off (`xtask/src/debug_files.rs`) and leaves them in `target/dist/debug`, never in the archive: the unstripped Linux
binary (checked: line tables and a build id; the shipped one is `objcopy --strip-debug`, which needs binutils, and has the
same build id), a `.dSYM` on macOS (`dsymutil`, then the shipped binary is `strip -S` and signed again ad hoc), the PDB on
Windows. The binary it ships has no debug sections and keeps its symbol table, so frames have function names whatever Sentry
does. After each target's package, the workflow installs `sentry-cli` on its own (`npm install --global --ignore-scripts`, no
secret in that step) and runs `cargo xtask sentry-upload` with `secrets.SENTRY_AUTH_TOKEN` in that step's environment alone: it
creates the release `sidevoice-connector@<version>` in the organisation `twentynine-tech-sl`, project `sidevoice`, uploads
`target/dist/debug` and finalises it. The workflows check out without persisting credentials. Whether a machine sends is the
core's setting, not the connector's.

## Assets

- `sidevoice-connector-<version>-<target>.tar.zst` for `macos-aarch64`, `linux-x86_64` and `linux-aarch64` (on the
  nightly, `sidevoice-connector-nightly-<target>.tar.zst`, fixed names whose download URLs never change): the root
  `sidevoice-connector/` holds `bin/sidevoice-connector` (`bin/sidevoice-connector.exe` on Windows, where `bin/sidevoice-background.exe` sits beside it: the windowless program the service tasks run; the inventory's
  `entrypoint` names it), `LICENSE`, the licence notices of every crate linked into
  the binary (`notices/`), `core/sidevoice-core-<core version>-<target>.tar.zst`, the pinned core release's archive
  for the same target exactly as the core published it (its own licence notices are inside it), and
  `connector.json`, the inventory: version, target, source commit, on Linux the glibc floor, every file with its
  size and digest, and `core`: the core's version, archive, digest, size and source commit.
- `sidevoice-connector-manifest.json`: every archive with its digest and size, bound to the version and the source
  commit.
- `SHA256SUMS`.
- `attestation.sigstore.json`: one SLSA provenance attestation whose subjects are every archive and the manifest.

The signer is the workflow `release.yml` on `main`, for nightlies and releases alike. Verify an asset with:

```sh
gh attestation verify sidevoice-connector-0.7.0-linux-x86_64.tar.zst \
  --repo sidevoice/sidevoice-connector \
  --bundle attestation.sigstore.json \
  --cert-identity 'https://github.com/sidevoice/sidevoice-connector/.github/workflows/release.yml@refs/heads/main' \
  --deny-self-hosted-runners
```

The core is inside (sidevoice/sidevoice-connector#66, decision 2): nothing is downloaded at install. Installing
stages it from the package into the release, checked against its inventory (`connector/src/core_package.rs`).

The changelog is written from the squashed PR titles. To change it, edit `CHANGELOG.md` in the release PR right
before merging it: any later merge into `main` regenerates the PR. After the release, fix the notes on the
Release itself.

## npm: what is published and how to add a platform

### What is published

Every `vX.Y.Z` release (never the nightly) is also published to npm, as four packages of the same version
(`xtask/src/npm.rs`, the pattern esbuild and Biome use):

| Package | What it carries | dist-tag | How it is published |
|---|---|---|---|
| `@sidevoice/sidevoice-darwin-arm64`, `@sidevoice/sidevoice-linux-x64`, `@sidevoice/sidevoice-linux-arm64` | That target's release archive unpacked as it is (`bin/sidevoice-connector`, `connector.json`, the core archive under `core/`, `LICENSE`, `notices/`), a `package.json` with `os`, `cpu` and on Linux `libc: ["glibc"]`, and a README. **No `bin`**: the binary just lives in the package. | `platform` | directly, with provenance |
| `sidevoice` | `optionalDependencies` on the three at **exactly** its own version (no ranges), and one script, `bin/sidevoice.js` (`xtask/npm/sidevoice.js`, plain JavaScript, no dependencies): it runs the installed platform package's binary with the same arguments, standard streams and exit status, and says clearly when the platform is unsupported or its package is missing. The only package with a `bin`: `sidevoice`. | `latest` for `X.Y.Z`, `next` for `X.Y.Z-rc.N` | **staged**, with provenance; a maintainer (2FA), other than the one who cut the release, approves it |

npm installs, of the launcher's optional dependencies, only the one matching the machine. The connector finds its
package by its own path (the directory above its `bin/`), so it runs from `node_modules` exactly as from the archive.

### Who publishes, and how

Only the release workflow publishes, by npm's **trusted publishing** (OIDC): no npm token exists, and the packages
are set to require 2FA and disallow tokens. The job `npm` in `release.yml` runs after the GitHub Release is
published, for versioned releases only, as one step, `cargo xtask npm-publish vX.Y.Z`:

1. It downloads the Release's archives, `SHA256SUMS` and attestation and checks every archive against both: npm gets
   the bytes GitHub Releases has, nothing rebuilt.
2. It packs the packages with the npm CLI pinned in `xtask/src/npm.rs` (`NPM_VERSION`; trusted publishing needs
   11.5.1 or later), run with a configuration of its own: no `.npmrc`, no token from the environment.
3. It checks that trusted publishing accepts this run for **every** package (the same OIDC exchange `npm publish`
   makes) before publishing any. If one is not configured the job fails, naming the packages and what to set, and
   nothing is published. There is no token to fall back to.
4. It publishes the three platform packages directly, under the dist-tag `platform`, with `--provenance`; then
   **stages** `sidevoice` (`npm stage publish`, `--provenance`, dist-tag `latest` or `next`). A version already
   published with the same bytes is skipped, so a re-run carries on; with other bytes it fails.

Success means **"platform packages published, launcher staged awaiting approval"**; the job's last line says so,
with the stage id. A maintainer (2FA), other than the one who cut the release, approves it on npmjs.com (`sidevoice` → staged versions) or with
`npm stage approve <id>`, both with 2FA. Until then `npx sidevoice` keeps installing the previous version.

Why this shape:

- **One approval per release.** Only the launcher is staged. It pins the platform packages' exact version, so
  approving it approves every byte it will run; a range would let it pick up a platform version nobody approved.
- **A new platform version reaches nobody until the launcher that pins it is approved.** The platform packages are
  published directly but under `platform`, never `latest` or `next`, and declare no `bin`: `npm i
  @sidevoice/sidevoice-<os>-<cpu>` resolves nothing new by default. Only the launcher brings them.
- **npm versions are immutable.** A published version can never be replaced (only deprecated), so every check runs
  before the first publish, and a bad release is fixed by the next version. A staged launcher can still be rejected.

The trusted publisher of each package (npmjs.com → the package → Settings → Trusted publisher → GitHub Actions):
organisation `sidevoice`, repository `sidevoice-connector`, no environment, and the workflow filename npm checks.
**npm checks the workflow that starts the run, not one it calls**: a version is released by `release-please.yml`,
which calls `release.yml` (`workflow_call`), so the filename npm sees is `release-please.yml`. The job prints it
before publishing, and its error names it when it does not match. Platform packages: "Allow npm publish";
`sidevoice`: staged publishing. Every workflow on the way grants `id-token: write`, and the job sets up Node.js 24
(trusted publishing needs 22.14 or later).

### Adding a platform

Say Windows x64 or macOS x86_64:

1. **Reserve the name.** Publish `@sidevoice/sidevoice-<os>-<cpu>` (npm's `process.platform` and `process.arch`:
   `win32-x64`, `darwin-x64`) once by hand as a public `0.0.1` placeholder, so the name is ours.
2. **Configure its trusted publisher** as above: `sidevoice` / `sidevoice-connector` / the workflow filename npm
   checks (see above), no environment, "Allow npm publish" checked; in its access settings, require 2FA and
   disallow tokens.
3. **Add the target to `sidevoice-platform::target::TARGETS` in core and pin its release**, the one list the tooling reads: its name (as in archive
   names, `<os>-<arch>`), the Rust `std::env::consts` OS and ARCH of the machine that builds it, and npm's `os` and
   `cpu`. The manifest, the npm packages and the launcher's `optionalDependencies` follow from it.
4. **Add its runner** to the matrices of `ci.yml` (`test`) and `release.yml` (`dist`), and to `lint` in `ci.yml` if
   it compiles code no other runner does.
5. **What is specific to the platform**, each a change of its own:
   - the connector's own target name (`connector/src/identity.rs`) and its service manager
     (`src/service/`: launchd and systemd today; Windows needs its own);
   - a pinned sidevoice-core release built for that target (the `sidevoice-platform` tag, `xtask/src/core.rs`);
   - linking: on Linux the glibc floor (`xtask/src/glibc.rs`, cargo-zigbuild in `.github/actions/setup`); on
     musl, a separate target with `libc: ["musl"]`; the libraries a binary may load (`xtask/src/verify.rs`);
   - the archive: `bin/sidevoice-connector` gets `.exe` on Windows, which the inventory's `entrypoint`, `verify`
     and the launcher (it reads `entrypoint` from `connector.json`) must follow;
   - the README's supported platforms and the launcher package's README (`xtask/src/npm.rs`).

#### Windows x64

`windows-x86_64` is a released target (shared `TARGETS`; runner `windows-2025`, built natively with MSVC and
the C runtime linked statically, `.cargo/config.toml`): the manifest, the `@sidevoice/sidevoice-win32-x64` npm package,
the launcher's `optionalDependencies` and the `release.yml` matrix list it, and the connector's `.exe` names and the
archive checks follow from `TARGETS`. The pinned core publishes `sidevoice-core-<version>-windows-x86_64.tar.zst`
(program `bin/sidevoice-core.exe`); `cargo xtask fixtures` and `dist` say so when a pinned core does not.
`@sidevoice/sidevoice-win32-x64` is reserved and its trusted publisher configured (steps 1 and 2 of
[npm](#npm-what-is-published-and-how-to-add-a-platform)).

Not decided, so not done: the installer format (the archive and the npm package are the only Windows distribution
here).

#### Windows code signing

The connector's own Windows programs (`bin/sidevoice-connector.exe`, `bin/sidevoice-background.exe`, and any other
`.exe` or `.dll` this repository builds into `bin/`) are Authenticode-signed with Azure Artifact Signing: account
`Sidevoice` (`https://neu.codesigning.azure.net/`), certificate profile `sidevoice-public-trust`, SHA-256 digest,
timestamped by `http://timestamp.acs.microsoft.com` (the certificates last three days; the timestamp keeps the
signature valid after). The signer is Twentynine Tech Sociedad Limitada (`CN` and `O` of the
certificate). Azure is declared in sidevoice/infrastructure (`signing/`).

The bundled core is not among them: the archive carries the pinned core release's own `.tar.zst` unchanged, and its
`bin/sidevoice-core.exe` is signed by the core's own release pipeline (sidevoice-core#276; core v0.21.1 is the first
signed release). This workflow does not re-sign it, but its signature gate opens that nested archive and checks it
like the connector's own programs, so a connector release can no longer bundle an unsigned core: pinning a core
release from before v0.21.1 fails every nightly and release.

- **Where.** `release.yml`, job `dist`, Windows only: `cargo xtask dist build` stages the programs in
  `target/dist-stage/bin`; `azure/login` and `azure/artifact-signing-action` sign them there; `cargo xtask dist
  package` packages them. So the inventory's digests, the archive, `SHA256SUMS`, the manifest, the attestation and the
  npm package `@sidevoice/sidevoice-win32-x64` (made from the published archive) are all of the signed programs. Then
  the archive is unpacked (`cargo xtask unpack`), and so is the core archive it carries (`cargo xtask unpack-core`,
  which must hold `bin/sidevoice-core.exe`). Every `.exe` and `.dll` lying in either must pass `signtool verify /pa`,
  have status `Valid`, be timestamped, and be signed by a certificate whose `CN` or `O` is exactly `Twentynine Tech
  Sociedad Limitada` (the whole value, never a part of the subject), or the run fails and nothing is published.
- **Who.** The user-assigned identity `sidevoice-release-signing`, by OIDC (`id-token: write`); no secret exists. Its
  federated credential trusts only `refs/heads/main` of this repository; its client id, the tenant and the
  subscription are written in `release.yml` (identifiers, not secrets).
- **When.** Only when `github.ref` is `refs/heads/main`, never on anything else. The nightly (push to `main`) and a
  version (`release-please.yml` calls `release.yml` from `main`, and a called workflow sees its caller's ref) run the
  very same steps with the same permissions, so every nightly proves a release signs. Pull requests (`ci.yml`) never
  log in to Azure and check that their archive's own programs are unsigned; they unpack the nested core the same way
  and list its programs' signatures without enforcing them.
- **What is built.** The signing ref alone is not enough: release-please.yml passes a bare `vX.Y.Z`, and a checkout of
  an unqualified name takes a branch of that name before the tag. So the workflow's first job (`ref`, inline shell over
  the GitHub API, no checkout) resolves the commit every other job checks out: on a push, the commit pushed to main;
  with a `tag`, the commit of `refs/tags/vX.Y.Z`, which main must already contain. Any other tag, branch or commit
  fails the run. So a signed binary is always built from a commit on `main`; anyone who can push or merge to `main`, or
  create a `vX.Y.Z` tag on one of its commits, can still get it signed. `id-token: write` is granted to the whole
  `dist` job (every target, every step), not only to the signing steps: only main's code runs there.
- **Check a download** on Windows: `Get-AuthenticodeSignature bin\sidevoice-connector.exe` (status `Valid`, signer
  Twentynine Tech Sociedad Limitada); the same for `bin\sidevoice-background.exe` and, once the core archive under `core\`
  is unpacked, its `bin\sidevoice-core.exe`.

## Which version comes next

`fix:` → patch, `feat:` → minor. While the version is 0.x a breaking change (`feat!:` or a `BREAKING CHANGE:`
footer) bumps the minor, not the major. `docs:`, `chore:`, `ci:`, `test:`, `refactor:` alone make no release. The core is bundled: a PR that moves the `sidevoice-platform` tag (the core repository's library) is a change of the connector and is titled `fix(deps): ...` (guideline, section 1), not `chore`.

The manifest starts at 0.6.0, the version the npm package carried. release-please finds the tag `v0.6.0` and reads
the history from it; without that tag it reads from the commit where this repository became the client alone
(`bootstrap-sha`).

## A release candidate, or any explicit version

Put the footer as the **last line of a PR's description** (the squash commit takes the description as its body):

```
Release-As: 0.7.0-rc.1
```

The release PR then proposes exactly that version. A version with a `-` suffix is published as a **pre-release and
never as latest**. The next candidate is `Release-As: 0.7.0-rc.2`; the final one is `Release-As: 0.7.0` (say it:
after a candidate, do not leave the next version to the computation). With nothing else to merge, a PR with one
empty commit (`git commit --allow-empty`) carries the footer.

## Nightly

Every green `release` run on `main` moves the tag `nightly` to that commit and replaces every asset of the one
`nightly` pre-release. Its notes give the commit. It is a snapshot, not a version: never latest, and release-please
ignores the tag. Pin a `vX.Y.Z` release, never `nightly`.

Build artifacts on Actions runs are kept 7 days, for debugging only. Download from Releases.

## When something fails

- A release build or its verification fails: the Release stays a draft, its tag in place. Fix forward if needed,
  then re-run the failed jobs of that `release-please` run. Nothing is published until every check passed.
- A `nightly` run fails: the previous snapshot stays. The next green push replaces it.
- The npm job fails: the GitHub Release is already published and stays. Fix the cause (usually the trusted
  publisher settings: the error names them) and re-run that job; packages already published with the same bytes are
  skipped. If the launcher is already staged, approve or reject it on npmjs.com instead.
- A release run is never cancelled half-way; nightlies queue behind each other.
- Moving to a new core release is a PR that changes the workspace `sidevoice-platform` tag in `Cargo.toml` (the one place the core version lives: it is the shared library's version and the release `cargo xtask` bundles); its CI is the
  connector's tests against that core.

## What this needs from the repository settings

Set by the maintainers in the repository and on npmjs.com; nothing for anyone else to do.

- Settings → Actions → General → **Allow GitHub Actions to create and approve pull requests**: without it
  release-please cannot open its PR.
- Squash merging, with the PR title as the commit message.
- `ci` and **PR title is a conventional commit** run on every PR; release-please's own PR gets both through a
  dispatched run (its pushes start no workflow by themselves). Make both required in a ruleset to enforce them.
- The `npm` environment is not used: publishing to npm runs in no environment, and its approval is the staged
  launcher's (see [npm](#npm-what-is-published-and-how-to-add-a-platform)). Delete it.
- On npmjs.com, a trusted publisher for each npm package ([Trusted publishing](#who-publishes-and-how)).

## Daily latest-agent compatibility

`e2e-latest.yml` runs once daily at 07:23 UTC and supports **Actions → Latest agent compatibility → Run workflow**
(or `gh workflow run e2e-latest.yml`). It is informational, never a required check, and does not run on PRs or gate
releases. Do not add its checks to branch protection. It resolves both npm `latest` versions once and calls the same
`e2e.yml` and `cargo xtask e2e`, against the published nightly connector archives, avoiding daily release builds.
Windows x64 and both existing Linux architectures run; macOS is omitted to reduce private Actions costs.
Failures open one issue, or comment on the existing open issue, with the concrete CLI versions and run link. A version
lookup failure is reported as unresolved. Deduplication depends on the exact title
`Latest agent compatibility e2e failed`; do not rename an open compatibility issue. The next successful run
comments "passing again" and closes it. Reports include the nightly commit, archive update timestamps, and pinned
versions from that commit alongside the latest versions. The e2e checkout uses that same nightly commit.

PR and release e2e retain their pinned defaults. For a disposable local runner, concrete overrides are
`SIDEVOICE_E2E_CLAUDE_VERSION` and `SIDEVOICE_E2E_CODEX_VERSION`; both installation and version assertions use them.
