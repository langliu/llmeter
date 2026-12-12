# LLMeter

Local-first AI coding usage tracker for macOS.

LLMeter reads the session logs produced by local coding agents, converts token
metadata into a unified UsageEvent, and stores only local usage aggregates in
SQLite. It does not proxy model traffic, require an API key, or upload data.

## Installation

### Homebrew (Recommended)

Install via official tap (Apple Silicon macOS):

~~~sh
brew install langliu/tap/llmeter
~~~

Update to the latest version:

~~~sh
brew upgrade llmeter
~~~

### Manual Download

Download `LLMeter-macos-arm64.dmg` or `LLMeter-macos-arm64.zip` from [Releases](https://github.com/langliu/llmeter/releases).

> [!NOTE]
> If you download manually from GitHub and macOS prompts that the application cannot be verified, run:
>
> ~~~sh
> xattr -cr /Applications/LLMeter.app
> ~~~
>
> Installing via Homebrew bypasses this warning automatically.

## Architecture

~~~text
Agent Session Logs
        ↓
Incremental Provider Adapters
        ↓
UsageEvent
        ↓
SQLite
        ↓
GPUI
~~~

The core, storage, collector, and app crates are intentionally separated.
Provider parsers never update UI state directly. The collector uses an initial
scan, filesystem events, a debounced single-flight sync, and a five-minute
safety rescan.

## Supported providers

- Codex CLI: ~/.codex/sessions/**/*.jsonl
- Claude Code: ~/.claude/projects/**/*.jsonl
- OpenCode: JSONL plus the validated SQLite session/session_v2 token schema;
  unknown SQLite schemas are explicitly marked unsupported
- pi: ~/.pi/agent/sessions
- Oh My Pi: ~/.omp/agent/sessions
- Zed: the validated threads SQLite database on macOS and Linux; both JSON and
  zstd-compressed thread payloads are supported
- Grok: ~/.grok/sessions/**/updates.jsonl (or $GROK_HOME/sessions), including
  cache-token breakdowns and the exact cost reported by Grok Build
- Hermes Agent: $HERMES_HOME/state.db (default ~/.hermes/state.db) plus local
  profile databases, using per-model usage with aggregate-session reconciliation
- Cursor: the official account usage CSV export, using the existing local Cursor
  sign-in session; rows in each valid export replace that account's returned
  time window while older history is retained
- Qoder and Qoder CN: the validated `SharedClientCache/cache/db/local.db`
  assistant-token schema, with cached input separated from ordinary input
- TRAE SOLO CN: the official per-session usage API for a rolling 30-day window;
  this remote read is disabled until explicitly enabled under Settings → Data & Sync
- ZCode: the validated `model_usage` schema of `~/.zcode/cli/db/db.sqlite` (or
  `$ZCODE_HOME`), reporting every finished model request with cache-token
  breakdowns; requests still running are picked up once they complete
- Copilot CLI: `~/.copilot/session-state/*/events.jsonl` (or `$COPILOT_HOME`),
  diffing the cumulative per-model counters of each `session.shutdown` so
  resumed sessions only count their increments
- Cline: the per-task totals in `~/.cline/data/state/taskHistory.json` (or
  `$CLINE_DATA_DIR`/`$CLINE_DIR/data`), plus the same file from pre-SDK
  installs still living in the VS Code extension's globalStorage; cache
  buckets separated and the reported USD cost included
- Roo Code: every editor's `globalStorage/rooveterinaryinc.roo-cline` task
  history (VS Code, VSCodium, Cursor, Windsurf), one usage per task
- Kilo Code: the `step-finish` parts of `~/.local/share/kilo/kilo.db`
  (or `$XDG_DATA_HOME/kilo`), one event per billed request with model and
  project attribution

The Limits page also reads account quota from the existing local login state for
Claude Code, Codex, Cursor, Qoder/Qoder CN, and Grok. ZCode 4 can seal its local
sign-in with a key in the macOS Keychain. LLMeter checks for access without
prompting on refresh. If permission is needed, click **Connect ZCode** on the
Limits page to allow the macOS prompt. The key then stays in memory while the
app runs, unless ZCode rotates it. Choosing **Always Allow** can also cover
later launches. TRAE SOLO contributes its
local entitlement and Fast Request allowance; its local state does not expose
current usage, so LLMeter does not invent a percentage. Cursor's official export
provides account-level token events but does not identify ordinary local chat
sessions. TRAE SOLO international still exposes no readable per-request token
log; TRAE SOLO CN installation and sign-in are detected locally, and its JWT is
sent only to TRAE's pinned official API after the user enables token collection.
Remote Cursor and TRAE snapshots are account-scoped, so switching accounts does
not overwrite another account's recorded usage.

Codex last_token_usage snapshots are treated as direct deltas when present.
Other cumulative snapshots go through a per-session cumulative tracker, so
repeated scans do not add the same counter again.

## Menu bar and limit alerts

LLMeter lives in the macOS menu bar, where its item shows the app icon with
today's tokens and cost as bold numbers over small captions, adapting to the
light or dark menu bar. Clicking it opens a panel with the day's headline,
the 7-day, 30-day and all-time totals, every connected account's limit
windows and reset cards, the activity heatmap and a token trend by day, week,
month or cumulative. **Open dashboard** brings the window back after it has
been closed; the app keeps running in the background and quits from **Quit**
(or ⌘Q). Only one LLMeter process collects into the database: launching the
app again (Finder, Dock or `llmeter open`) only brings the window of the
running instance back, and `llmeter rescan` refuses to run while the app is
open. While no window is open, today's totals are refreshed every minute
and limits every 10 minutes so that a macOS notification can fire when a
window reaches 80% used, is exhausted, or resets; the same event also appears
as a toast inside the app. Both behaviours are switched on under
Settings → General and can be turned off there. Turning alerts on is also when
macOS asks for notification permission.

## Privacy

LLMeter never stores prompts, responses, reasoning content, chat messages, file
contents, or source code. Parsers inspect JSON objects only to find usage and
metadata; malformed-line warnings include the provider, path, and byte
position, never the raw session line.

By default the database and local state live under:

~/Library/Application Support/LLMeter/

For development and tests, use LLMETER_DATA_DIR:

~~~sh
LLMETER_DATA_DIR=/tmp/llmeter
~~~

## Development

~~~sh
cargo run -p llmeter-app
cargo run -p llmeter-app -- notify --provider codex
cargo run -p llmeter-app -- rescan
cargo run -p llmeter-app -- hook status --provider codex
cargo run -p llmeter-app -- hook install --provider codex
~~~

Build the macOS application bundle (requires
[`cargo-bundle`](https://github.com/burtonageo/cargo-bundle)):

~~~sh
cargo install cargo-bundle
cargo bundle --release -p llmeter-app
open target/release/bundle/osx/LLMeter.app
~~~

### Dependencies

`Cargo.lock` is committed and releases build with `--locked`, so a build uses
exactly the locked versions. Update a single dependency with
`cargo update -p <crate>` (or `cargo upgrade` from `cargo-edit`) rather than a
blanket `cargo update`. GPUI is consumed through the `gpui-pre-*` crates on
crates.io; gpui-component pins the exact snapshot it was built against, so the
workspace uses the same exact `=0.x.y` requirements for `gpui` and
`gpui_platform` and upgrades them together with `gpui-component`.

The notify subcommand is intentionally lightweight: it writes a local signal
and exits. The running app performs the actual incremental parse.
The rescan subcommand clears usage and cursors only for providers that can be
fully rebuilt from local sources. Remote snapshot history is retained and then
refreshed, so data outside a provider's API window is not discarded. Deleted
local agent history cannot be recovered by a rescan.
Hook installation is opt-in; existing Codex notify configuration is treated as
a conflict, and Claude hooks carry an LLMeter marker so uninstall only removes
the managed entry.

The development profile optimizes GPUI and its Taffy layout engine while
keeping application code unoptimized with debug information. Without these
per-package overrides, repeated layout during scrolling is noticeably slow.
The first development build after changing them recompiles the UI runtime.

The opt-in scrolling tests exercise 60 scroll steps at 980×640, including
event dispatch and layout/paint. The second test covers 1,000 projects, 1,000
models, and 10,000 sessions, then runs eight session search edits. Run them
on an idle machine; they measure CPU work, not native GPU presentation or
trackpad frame pacing:

~~~sh
cargo test -p llmeter-app overview_scroll_frame_budget -- --ignored --nocapture
cargo test -p llmeter-app page_scroll_frame_budget -- --ignored --nocapture
~~~

To measure storage refreshes, run the opt-in release benchmark on an idle
machine. It imports 100,000 synthetic Codex turns into a temporary SQLite
database, then appends one turn and advances the clock by one minute for each
of nine samples. It reports the initial import and cold dashboard separately
from the median post-sync dashboard, sync plus dashboard, warm menu bar panel,
30-day range, and session queries (all sessions and a provider + seven-day
filter, both including provider choices). A second test replays 10,000
unchanged records with one new event per sample, then measures a 40,000-session
history that exceeds the aggregate cache budget. It includes a provider with
just one matching session, a 30-day range, all sessions, repricing and clearing.
Timings exclude UI rendering and network calls.

~~~sh
TZ=UTC cargo test --locked --release -p llmeter-collector --test dashboard_refresh -- --ignored --test-threads=1 --nocapture
~~~

Run the verification suite:

~~~sh
cargo fmt --all -- --check
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
~~~

## Current implementation decisions

- GPUI comes from the published `gpui-pre` / `gpui-pre-platform` crates on
  crates.io, pinned to the exact snapshot gpui-component was built against,
  with `runtime_shaders` so building does not require the legacy xcrun Metal
  shader toolchain at compile time.
- The first version is a single process. The collector/event boundary leaves
  room for a future daemon and IPC split.
- Hook installation is opt-in, backs up existing configuration, and refuses
  to overwrite an existing Codex notify entry.
- OpenCode SQLite support is limited to the validated session/session_v2 token
  columns; other schemas are reported as unsupported instead of guessed.
- The MVP focuses on the main window, local collection, aggregation, and
  privacy, plus the menu bar item and limit alerts. A full settings action
  surface remains follow-up work.
