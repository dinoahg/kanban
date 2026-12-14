<p align="center">
  <picture>
    <source srcset="packages/public/vibe-kanban-logo-dark.svg" media="(prefers-color-scheme: dark)">
    <source srcset="packages/public/vibe-kanban-logo.svg" media="(prefers-color-scheme: light)">
    <img src="packages/public/vibe-kanban-logo.svg" alt="Vibe Kanban Logo">
  </picture>
</p>

<p align="center">A local-only fork of <a href="https://github.com/BloopAI/vibe-kanban">BloopAI/vibe-kanban</a>, kept alive past the upstream sunset.</p>

![](packages/public/vibe-kanban-screenshot-overview.png)

## What this fork is

Lineage: [BloopAI/vibe-kanban](https://github.com/BloopAI/vibe-kanban)
(upstream, forked at the pre-sunset cutover, ~v0.1.44) →
[klaviyo/vibe-kanban-local](https://github.com/klaviyo/vibe-kanban-local)
→ this repository, `dinoahg/kanban`.

`klaviyo/vibe-kanban-local` removed every cloud-dependent feature —
authentication, organizations, team collaboration, real-time sync,
relay tunnel, analytics, error reporting — leaving a self-contained
single-user kanban that runs against a local SQLite database, and
added the kanban UX features described below. This repo keeps that
and adds the following (Dec 2026):

- **Upstream security fixes**, cherry-picked with the relay/cloud
  parts dropped:
  - Host header check against DNS rebinding
    (GHSA-6x2m-grfc-8m6f); see the new `VK_ALLOWED_HOSTS` env var
  - Preview proxy no longer exposes Vibe Kanban's own API
    (GHSA-r5v8-r4wp-gwfc)
  - AppleScript injection in macOS notifications
    (GHSA-x6h4-4gmc-prwv)
  - Git option injection via remote URLs (GHSA-4w59-4jrc-cmf3)
  - Skipped as not applicable: the OAuth callback XSS and relay
    signature fixes (that code isn't in this fork)
- **Removed** the unused `/api/preview` route and relay-style
  preview hosts.
- **Upstream bug fixes**: large tool outputs no longer freeze the
  UI, UTF-16 tool output is treated as binary, stored sessions load
  in linear time, IME Enter no longer submits, git errors label
  stdout/stderr correctly, and Codex is bumped to 0.132.0.
- **Dev hygiene**: `pnpm run lint`, `format`, `check`,
  `cargo test --workspace`, `generate-types:check`,
  `prepare-db:check`, and Vitest all pass on the pinned toolchain
  (`rust-toolchain.toml`, nightly-2025-12-04, via rustup).

Deliberately not merged from upstream: the ACP agent registry /
Copilot ACP work, and relay/cloud work.

This repo has no releases of its own. Prebuilt binaries come from
the `klaviyo/vibe-kanban-local` releases and **don't include these
fixes** — build from source to get them.

If you want the original cloud-enabled product, use
[BloopAI/vibe-kanban](https://github.com/BloopAI/vibe-kanban). If
you want to keep using vibe-kanban locally now that the upstream
hosted service has shut down, you're in the right place.

## What's in here

- **Single-user local kanban** with synthetic identity auto-seeded
  on first launch (no signup, no login)
- **Workspaces, sessions, kanban board, settings** — fully functional
  against a local SQLite database
- **10+ coding agents** configurable from the UI: Claude Code, Codex,
  Gemini CLI, GitHub Copilot, Amp, Cursor, OpenCode, Droid, CCR,
  Qwen Code, Pi
- **Pull request creation** with AI-generated descriptions
- **MCP server** for programmatic access (`vibe-kanban-mcp --mode global`)

![](packages/public/vibe-kanban-screenshot-workspace.png)

## Install

### From a release (recommended)

Download the latest binaries from the
[releases page](https://github.com/kcarwileklaviyo/vibe-kanban-local/releases),
make them executable, and run:

```bash
chmod +x server vibe-kanban-mcp
./server                          # starts the UI
./vibe-kanban-mcp --mode global   # optional: stdio MCP for agent integrations
```

The server prints the URL it bound to (it auto-assigns a free port
unless `PORT` is set) and writes the chosen port to
`$TMPDIR/vibe-kanban/vibe-kanban.port` so other tools can find it.

Only `macos-arm64` is published today. For other platforms, build
from source.

### From source

```bash
git clone https://github.com/dinoahg/kanban.git
cd kanban
pnpm i                                   # install dependencies
pnpm --filter @vibe/local-web run build  # build the web UI (embedded into the server binary)
cargo build --release --bin server --bin vibe-kanban-mcp
./target/release/server                  # auto-assigns a free port
```

To pin the port, set `PORT` (optional):

```bash
PORT=8080 ./target/release/server
```

Build the web UI before the server: the server embeds
`packages/local-web/dist` at compile time. You only need to rebuild
(both steps) after code changes.

To stop it, run:

```bash
pkill -f target/release/server
```

## Tools

A **Tools** section appears in the sidebar when a tools config exists. Each
tool is a button that runs one of your scripts. Configs are read on every
refresh, from (later files override earlier ones per tool `id`):

1. `vibe-kanban-tools.json` next to the server binary
2. the file named by `$VK_TOOLS_CONFIG`
3. `~/.vibe-kanban-tools.json`

```json
{
  "tools": [{
    "id": "my-tool",
    "title": "My Tool",
    "icon": "robot",
    "color": "#7c5cff",
    "command": ["./my-tool.sh", "{option}", "{issue_key}"],
    "click": { "options": [] },
    "ticket": {
      "options": [
        { "id": "inspect", "title": "Inspect" },
        { "id": "fix", "title": "Fix", "command": ["./fix.sh", "{issue_id}"] }
      ]
    }
  }]
}
```

- **Click:** with no `click.options` the button runs `command`. With options it
  opens a menu first and runs the chosen one.
- **Ticket:** drag the button onto a ticket (board card or list row); if the
  tool has `ticket.options` a menu appears and the chosen option runs against
  that ticket.
- **Scripted menus:** set `options_command` on `click` or `ticket` (same argv
  and placeholders as `command`) and the menu is built by that script each
  time it opens, so it can reflect state (Start vs Stop, a ticket's status).
  The script prints a JSON array to stdout; each item is one of:
  - `{"id": "stop", "title": "Stop"}` — a clickable option (`"type": "option"`
    is the default; add `"disabled": true` to grey it out). Choosing it runs
    the tool's `command` with the id as `{option}`.
  - `{"type": "text", "text": "Daemon running", "tone": "ok"}` — a status line.
    May contain newlines. `tone` is optional: `ok`, `warn`, `error`, `info`.
  - `{"type": "header", "text": "Daemon"}` and `{"type": "separator"}`.

  `options_timeout_secs` (default 10, max 30) bounds the script. If it fails or
  times out the menu shows the error and falls back to the static `options`.
  For a ticket drop the script receives `{issue_key}`, `{issue_id}` and
  `{project_id}`.
- **Commands** are argv arrays, run without a shell, in the config file's
  directory. An option's own `command` overrides the tool's. Placeholders:
  `{option}`, `{issue_id}`, `{issue_key}`, `{project_id}` (also exported as
  `VK_TOOL_OPTION`, `VK_ISSUE_ID`, `VK_ISSUE_KEY`, `VK_PROJECT_ID`,
  `VK_TOOL_ID`, `VK_TOOL_TARGET`). Relative program paths resolve against the
  config file's directory and `~/` is expanded.
- **Icons:** a name from the built-in set (`robot`, `terminal`, `wrench`,
  `bug`, `rocket`, `sparkle`, `search`, ... see
  `packages/web-core/src/features/tools/toolIcons.tsx`) or any emoji.
- **Result:** the server waits up to 30s and shows the exit status and output
  tail in a toast; slower commands keep running and log to
  `$TMPDIR/vibe-kanban-tools/`. Scripts that start long-lived processes should
  background them.

The server only runs commands that appear in these files; requests carry a
tool id, an option id and an issue id, never a command line.

## Development

### Prerequisites

- [Rust](https://rustup.rs/) (latest stable)
- [Node.js](https://nodejs.org/) (>=20)
- [pnpm](https://pnpm.io/) (>=8)

Additional development tools:

```bash
cargo install cargo-watch
cargo install sqlx-cli
```

### Run the dev server

```bash
pnpm i
pnpm run dev
```

This starts the backend (with `cargo-watch`) and the web app. A blank
DB is copied from `dev_assets_seed/` on first launch.

### Build the web app standalone

```bash
cd packages/local-web
pnpm run build
```

### Environment variables

| Variable | Type | Default | Description |
|---|---|---|---|
| `PORT` | Runtime | Auto-assign | Server port (dev: frontend port; backend uses `PORT+1`) |
| `BACKEND_PORT` | Runtime | `0` (auto) | Backend port in dev mode (overrides `PORT+1`) |
| `FRONTEND_PORT` | Runtime | `3000` | Frontend dev server port (overrides `PORT`) |
| `HOST` | Runtime | `127.0.0.1` | Backend bind address |
| `MCP_HOST` | Runtime | `HOST` | MCP server connection host |
| `MCP_PORT` | Runtime | `BACKEND_PORT` | MCP server connection port |
| `VK_ALLOWED_ORIGINS` | Runtime | unset | Comma-separated list of origins permitted to call the backend (set when running behind a reverse proxy on a custom domain) |
| `VK_ALLOWED_HOSTS` | Runtime | unset | Comma-separated hostnames you open Vibe Kanban through, besides `localhost`, `*.localhost` and IP addresses (e.g. `mybox.lan,vk.example.com`). Requests with any other `Host` header get 403 |
| `VK_NO_BROWSER` | Runtime | unset | Skip auto-opening the browser on server start (handy for daemon-driven restarts) |
| `DISABLE_WORKTREE_CLEANUP` | Runtime | unset | Disable git worktree cleanup (debugging only) |

### Reverse proxy / custom domain

When running behind a reverse proxy (nginx, Caddy, Traefik, etc.)
or on a non-localhost domain, set `VK_ALLOWED_ORIGINS` to the public
origin(s):

```bash
VK_ALLOWED_ORIGINS=https://vk.example.com
# or comma-separated for multiple
VK_ALLOWED_ORIGINS=https://vk.example.com,https://vk-staging.example.com
```

Without this, the backend rejects requests with a 403 because the
browser's `Origin` header won't match the bound host.

### Opening Vibe Kanban by hostname

To protect against [DNS rebinding](https://en.wikipedia.org/wiki/DNS_rebinding),
the server only answers requests whose `Host` header is `localhost`, a
`*.localhost` name, an IP address, or a hostname you allowed. Hostnames in
`VK_ALLOWED_ORIGINS` and a hostname set as `HOST` are allowed automatically.

If you open Vibe Kanban through any other hostname (for example a LAN name
like `mybox.lan`, a Tailscale name, or a Cloudflare Tunnel or ngrok URL), add
it to `VK_ALLOWED_HOSTS`. Otherwise every request gets 403 with a message that
names this variable.

```bash
VK_ALLOWED_HOSTS=mybox.lan,vk.example.com
```

Ports are ignored. Opening Vibe Kanban by IP address (for example
`http://192.168.1.20:8080` with `HOST=0.0.0.0`) needs no configuration.

## Documentation

The original upstream documentation site at vibekanban.com no longer
exists. The `docs/` directory in this repo carries the parts that
still apply post-cutover; sections describing cloud-only features
(authentication, organizations, team collaboration, etc.) have been
removed.

## Diverging from upstream

This fork tracks `BloopAI/vibe-kanban` at a specific commit; it does
not pull future upstream changes. Cherry-picking from upstream is
possible but generally requires conflict resolution against the cloud
removals. PRs welcome that bring in upstream improvements compatible
with the local-only model.
