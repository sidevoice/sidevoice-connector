<!-- Header: .github/assets/readme-header*.svg, from the Sidevoice brand's banner. Badges: shieldcn
     (https://shieldcn.dev), each a light/dark pair so the row follows the reader's GitHub theme. -->
<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/readme-header-on-dark.svg" />
  <img alt="Sidevoice — Give your AI agent a voice. Keep the conversation." src=".github/assets/readme-header.svg" width="750" />
</picture>

<p>
  <a href="https://www.npmjs.com/package/sidevoice"><picture><source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/npm/v/sidevoice.svg?variant=secondary&size=sm&mode=dark" /><img alt="npm version" src="https://shieldcn.dev/npm/v/sidevoice.svg?variant=secondary&size=sm&mode=light" /></picture></a>
  <a href="https://github.com/sidevoice/sidevoice-connector/actions/workflows/release.yml"><picture><source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/github/ci/sidevoice/sidevoice-connector.svg?variant=secondary&size=sm&workflow=release.yml&branch=main&mode=dark" /><img alt="release build status" src="https://shieldcn.dev/github/ci/sidevoice/sidevoice-connector.svg?variant=secondary&size=sm&workflow=release.yml&branch=main&mode=light" /></picture></a>
  <a href="LICENSE"><picture><source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/github/license/sidevoice/sidevoice-connector.svg?variant=secondary&size=sm&mode=dark" /><img alt="licence" src="https://shieldcn.dev/github/license/sidevoice/sidevoice-connector.svg?variant=secondary&size=sm&mode=light" /></picture></a>
  <picture><source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/badge/node-18+.svg?variant=secondary&size=sm&logo=nodedotjs&mode=dark" /><img alt="requires Node.js 18 or newer" src="https://shieldcn.dev/badge/node-18+.svg?variant=secondary&size=sm&logo=nodedotjs&mode=light" /></picture>
  <picture><source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/badge/status-beta.svg?variant=secondary&size=sm&mode=dark" /><img alt="status: beta" src="https://shieldcn.dev/badge/status-beta.svg?variant=secondary&size=sm&mode=light" /></picture>
</p>

# sidevoice-connector

[Sidevoice](https://sidevoice.ai) is a free, open source app for talking with the AI agents you already use, such as
Claude Code or Codex. [Download it](https://sidevoice.ai/#install).

Reading your AI agent's plans, diffs and summaries all day is tiring. **Sidevoice** turns the conversation you
already have with your agent into a voice call. The agent keeps its context and keeps writing as usual; it also
speaks its replies, and you answer by voice and can interrupt it — from the sofa, not only at your desk.

**sidevoice-connector** is what you install on the machine where your agents run, published on npm as
[`sidevoice`](https://www.npmjs.com/package/sidevoice). It gives each agent conversation its voice
tools (an MCP server), delivers what you say into that same conversation, and installs and starts the
machine's [core](https://github.com/sidevoice/sidevoice-core).

## How it fits

Your **machine** is the computer where your agents run; a **device** is what you call from (the desktop
app, a browser).

| Piece | Role |
|---|---|
| **sidevoice-connector** (this repository) | Installed next to your agents: their voice tools, and what installs and runs the core at login. |
| [sidevoice-core](https://github.com/sidevoice/sidevoice-core) | The conversations, next to the agents, as text. The voice runs on the device you call from. |
| [sidevoice-desktop](https://github.com/sidevoice/sidevoice-desktop) | The app you call from. |
| [sidevoice-web](https://github.com/sidevoice/sidevoice-web) | The call interface the app bundles; it can also be served as a static site. |

If a reply to the connector's speech request is lost, the connector keeps the original request and asks the core for its disposition with `speech.recover` after reconnecting. The core returns the original saved or refused result; if it never received the request, it saves the text without playing delayed audio. The connector retains a bounded receipt for the recovered result so an agent retry with the same IDs sees it, even if background recovery finished first. Once that attempt is settled, a new reply in the current conversation can play normally. A queued reply is never retried as new audio when its first admission is uncertain.

What the person did not hear reaches the agent, pushed or pulled, as one short line: how many of its last replies were not heard, how the first of them began, and how far that one was heard. A reply counts as heard only when the app confirmed it played to its end; from the first reply not heard in full, every later one counts. No reply texts are repeated (the agent has them), and nothing is sent per reply. A message keeps its ID and content across retries.

## Get started

You need macOS on Apple silicon, Linux on x64 or arm64 with glibc, or Windows on x64 (see [Status](#status)), and Node.js 18 or
newer for `npx`. The npm package `sidevoice` is a small launcher: npm installs beside it the connector built for
your machine (`@sidevoice/sidevoice-<os>-<cpu>`, with the core inside); installing downloads nothing else.

1. **Install**, on the machine where your agents run:

   ```sh
   npx sidevoice install
   ```

   It installs and starts this machine's core and lists the agents it finds. It connects none of them by itself:
   run in a terminal, it offers to connect them (none unless you choose); otherwise connect each one you want from
   the desktop app, or with `npx sidevoice agents connect <claude|codex|grok|copilot|opencode|openclaw>`. It tells you what, if anything,
   needs a manual step (see [Supported agents](#supported-agents)). An agent you connected with an older Sidevoice
   stays connected.

   A release candidate, when there is one: `npx sidevoice@next install`.

2. **Pair your device.** Ask your agent to pair a device, or run `npx sidevoice pair-device`. You get a
   one-time code; enter it in the [desktop app](https://github.com/sidevoice/sidevoice-desktop). Pairing is always
   your act: nothing pairs on its own.

3. **Talk.** In any conversation, ask the agent to join the voice call. It shows up in the app; speak to it.

## Supported agents

| Agent | Setup | What you say reaches the conversation |
|---|---|---|
| Claude Code | Connected when you choose it. | Delivered into the running session (Claude Code 2.1.224 or later; 2.1.234 on Windows). A session that bypasses permissions holds it unless its `crossSessionInbound` setting is `accept`, which lets any local process post into that session. |
| Codex | Connected when you choose it, through the Codex CLI (without it, Sidevoice prints what to add to `~/.codex/config.toml`); then restart Codex. | Steered into the running turn through the Codex daemon (Codex 0.157 or later, session on the shared daemon); otherwise (on Windows, always) queued into the thread with `codex queue`. |
| Grok Build | Grok Build 2.0, CLI and Agents Window (on Windows, a conversation in the Agents Window may not be found). Connected when you choose it. | Delivered into the session through Grok Build's agent-host daemon. |
| GitHub Copilot | CLI, VS Code's Copilot agent and the Copilot app. Connected when you choose it, through an experimental Copilot extension: Copilot asks you to allow it, and VS Code needs `chat.canvases.enabled` on. Then start a new session. | Steered into the running turn by the extension. |
| OpenCode | OpenCode 2 only (CLI and desktop app). Connected when you choose it. | Steered into the session through OpenCode's background service. |
| OpenClaw | Connected when you choose it. | Steered into the session through OpenClaw's Gateway; `openclaw chat` and `--local`, which run without one, are not supported. The Gateway's token must be in `openclaw.json`. |

Any other agent can receive through an HTTP endpoint of its own (`SIDEVOICE_DELIVERY_URL`).

## Status

Beta. What works today: the install above on macOS, Linux and Windows, pairing devices with the machine, voice calls with
your agents' conversations from the desktop app, interrupting a reply, and replies spoken while the agent keeps
working. From outside your network, you need an HTTPS address of your own for the machine (a
[reverse proxy](https://github.com/sidevoice/sidevoice-core#behind-a-reverse-proxy), say); a relay that does this for
you is still being built.

The connector's own binaries, published on [GitHub Releases](https://github.com/sidevoice/sidevoice-connector/releases),
run on macOS on Apple silicon, on Windows x86_64 and on Linux x86_64 and arm64 with **glibc 2.28 or newer** (Debian 10, Ubuntu 20.04,
RHEL 8 and their later releases, and most other distributions since 2019; not musl-based ones such as Alpine).

## Commands

The package installs one command, `sidevoice` (the release archive's binary is `sidevoice-connector`; same
commands). With `--json`, a command prints one JSON object on stdout, and a failure as a stable key with an
English message.

| Command | What it does |
|---|---|
| `install` | Installs this package's connector and the core it carries (or updates to them), starts both, checks they answer (or goes back to the previous version), then lists the agents it finds and how to connect each one. It connects none by itself; in a terminal it offers to (`--no-prompt` does not ask). An agent connected by an older Sidevoice is kept working. `--no-agents` leaves the agents alone. |
| `uninstall` | The reverse of `install`: stops Sidevoice, removes its service jobs and the agent registrations it wrote, then what it installed and its data. Agent configuration it did not write is never edited. |
| `crash-reports <on\|off\|status>` | Whether this machine sends crash reports. It is the core's setting (one for the machine, the desktop app's switch too), so the core must be running; the connector sends its own reports and asks the core before it does. Off also deletes the connector's pending reports. |
| `pair-device` | Prints a one-time code (and its QR) that pairs a device with this machine. |
| `agents` | The agents on this machine and whether they use Sidevoice; `agents connect\|disconnect\|dismiss <claude\|codex\|grok\|copilot\|opencode\|openclaw>` changes one. |
| `service <install\|start\|stop\|restart\|status\|uninstall>` | Sidevoice at login: the core and the connector as two jobs of launchd, the systemd user manager or Windows Task Scheduler. Without a service manager, Sidevoice runs on demand. |
| `mcp` | The MCP server an agent starts, one per conversation. You do not run it yourself. |
| `connector` | The per-machine process the MCP servers share; started on demand, gone when the last conversation leaves. |
| `--version` | The version; with `--json`, also the target and the source commit. |

[`connector/README.md`](connector/README.md) describes each command, where things are kept and how the pieces talk
to each other.

The [reviewed voice-message MCP integration contract](docs/voice-message-contract.md) describes intended behavior for a future implementation; it is not a description of shipped support.

## When something doesn't arrive or isn't heard

Ask the agent to call the MCP tool `voice_diagnose` in the conversation concerned. It is read-only and answers
with the versions, whether the core runs and the connector is linked to it, this conversation's harness and whether
messages get into it (and why not: the agent's own settings, a bridge that is not running, a chat not known yet), its
last deliveries with how each ended and whether the agent has read it, and where the logs are
(`connector.log` and `core.log` in the data directory: `~/Library/Application Support/Sidevoice` on macOS, `$XDG_DATA_HOME/sidevoice` on Linux, `%LOCALAPPDATA%\Sidevoice\Data` on Windows; `SIDEVOICE_DATA_DIR` overrides it). It never includes message text, keys or tokens. A delivery that
ends `accepted` and is never read usually means the agent holds incoming messages (see its inbound check).

When you say Sidevoice is not working, the agent can also read this machine's logs at the locations `voice_diagnose` reports. If the problem seems to be in your app (desktop or mobile) rather than on this machine, it asks you to copy the app's logs from its logs viewer in Settings and paste them here; they stay in this conversation. It cannot fetch app logs or crash reports itself, and it changes no settings unasked.

## Develop

The connector is one Rust binary, the crate in [`connector/`](connector); the build tooling is `cargo xtask`
([`xtask/`](xtask)). You need the Rust toolchain pinned in [`.github/actions/setup`](.github/actions/setup/action.yml).

```sh
cargo xtask fixtures   # what the tests run against: the sidevoice-core release pinned by the `sidevoice-platform` workspace tag in Cargo.toml, the pinned Codex CLI
cargo test --locked    # unit tests, and the connector against the real core, Codex and the service managers
cargo xtask dist       # this machine's release archive, built and verified as a release builds it
                       # (Linux: needs zig and cargo-zigbuild, to link against glibc 2.28; RELEASING.md)
cargo xtask npm target/dist/sidevoice-connector-<target>.tar.zst && cargo xtask npm-smoke
                       # its npm packages, installed into a temporary prefix and run (needs Node.js)
cargo xtask testbench  # the test bench: talk to a real Claude Code or Codex session through this build, no app
                       # needed (testbench/README.md)
```

How a version is built, verified and published (GitHub Releases and npm): [`RELEASING.md`](RELEASING.md).

## Contributing

Issues and pull requests are welcome. Read [`AGENTS.md`](AGENTS.md) first: it holds the rules for code, texts and
tests, for people and coding agents alike. Pull request titles follow
[Conventional Commits](https://www.conventionalcommits.org) (CI checks them) and become the squashed commit, from
which release notes are written ([`RELEASING.md`](RELEASING.md)).

## Licence

[Apache-2.0](LICENSE). The Sidevoice name and logo are trademarks: forks are welcome under their own name — see
[`TRADEMARKS.md`](TRADEMARKS.md).

## Third-party components

The package redistributes its dependencies and the core under their own licences: [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).
