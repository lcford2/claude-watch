# claude-watch

A terminal UI for monitoring multiple [Claude Code](https://claude.com/claude-code)
sessions running across your tmux panes — one dashboard for "which session needs
me, what's it doing, and what is it costing."

claude-watch discovers every `claude` pane in your tmux server, shows each
session's live status, token/context usage, and cost, and lets you approve
permission prompts, reply, or jump straight into a session — without hunting
through windows.

```
┌─ ⚡1 ●2 · Sessions (4) · $1.27 · 312 tools ─┐┌─ Preview ───────────────────────────────┐
│ ● api-server          ⚡                    ││  ⏺ Running tests…                        │
│ ● web-frontend                              ││  $ cargo test                            │
│ ● claude-watch                              ││  running 47 tests                        │
│ ● infra-scripts                             ││  ......................                  │
└─────────────────────────────────────────────┘│  test result: ok. 47 passed             │
┌─ Stats ─────────────────┐                     │                                          │
│ api-server              │                     │                                          │
│ Model  opus-4-8[1m]     │                     │                                          │
│ Tokens 184k/1.0M        │                     └──────────────────────────────────────────┘
│ ████████░░░░░░  18%     │ [Y] approve  [N] respond  [a] next ⚡/●  [Tab] interact  [q] quit
└─────────────────────────┘
```

> Status colors: 🟢 `working` · 🟣 `needs input` · 🟡 `approval` (⚡) · 🔵 `idle` · 🩵 `compacting`

## Features

- **Live session list** across every tmux window/session, sorted so the rows
  needing you float to the top (pending approvals first, then finished turns).
- **Event-driven status** driven by Claude Code hooks — `working`,
  `needs input`, `approval`, `compacting`, `idle` — updated the instant a turn
  starts, ends, or hits a permission prompt, with transcript parsing as a
  fallback.
- **Central approval triage**: answer permission prompts (`Y` to allow, `N` to
  deny with an optional reason) from one place; the decision is routed back to
  the right session over a local HTTP hook.
- **Token / context / cost dashboard** per session, including detection of the
  1M-context model variant.
- **Live preview** of the selected pane (ANSI colors preserved), with an
  **interact mode** that forwards your keystrokes straight to the session.
- **Compose** a message to any session, **filter** the list by name, and
  **attach** (tmux `switch-client`) to jump in.

## Requirements

- **tmux** — claude-watch monitors `claude` processes running in tmux panes and
  refuses to start without it.
- **Rust** (stable, edition 2021) to build.
- **Claude Code** with hooks enabled (claude-watch installs them for you; see
  [Hook setup](#hook-setup)).

## Install

```sh
# from a clone of this repo
cargo install --path .
# or build a release binary in ./target/release/claude-watch
cargo build --release
```

## Hook setup

claude-watch gets its real-time status and permission prompts from Claude Code
hooks. Install them once:

```sh
claude-watch --install-hook
```

This adds claude-watch's entries to `~/.claude/settings.json` (after showing you
what will change and asking for confirmation). All hooks POST to a local HTTP
server claude-watch runs on `127.0.0.1:<port>`:

| Hook event(s) | Endpoint | Purpose |
|---|---|---|
| `PermissionRequest` | `/hooks/permission` | Blocking — routes the Y/N decision back to Claude |
| `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PreToolUse`, `Stop`, `Notification`, `PreCompact`, `PostCompact` | `/hooks/event` | Fire-and-forget status & lifecycle updates |

Re-running `--install-hook` is safe and idempotent: it replaces claude-watch's
own entries and leaves any unrelated hooks and settings untouched. If you change
`--port`, re-run it so the hook URLs match.

> Run claude-watch inside tmux if you want `Enter` (attach) to switch you to a
> session — it uses tmux `switch-client`, which needs an attached client.

## Usage

```sh
claude-watch [OPTIONS]
```

| Option | Default | Description |
|---|---|---|
| `--refresh <ms>` | `1000` | Session-list refresh interval (a backstop behind the hooks) |
| `--preview-refresh <ms>` | `500` | Preview-pane refresh interval |
| `--port <num>` | `19836` | Local HTTP port for the hook server |
| `--install-hook` | — | Install the Claude Code hooks, then continue |
| `--left-width <pct>` | `30` | Left column width as a % of the terminal (5–95) |
| `-h`, `--help` | — | Print help |

### Keybindings

**Navigate**
| Key | Action |
|---|---|
| `j` / `k` (or ↓ / ↑) | next / previous session |
| `g` / `G` | first / last session |
| `/` | filter sessions by name |
| `a` | jump to the next session needing you (approval or reply) |

**Act**
| Key | Action |
|---|---|
| `Enter` | attach to the session (tmux `switch-client`) |
| `Tab` | enter interact mode (keys go to the pane; `Tab`/`Ctrl-o` to exit) |
| `i` | compose a message to the selected session |
| `Y` / `N` | approve / respond to a pending permission request |

**Preview**
| Key | Action |
|---|---|
| `Ctrl-u` / `Ctrl-d` | scroll the preview history up / down |
| `r` | refresh now |

**General**
| Key | Action |
|---|---|
| `?` | toggle the help overlay |
| `q` / `Ctrl-C` | quit |

In **compose mode**: `Enter` sends, `Alt+Enter` inserts a newline, `Esc`
cancels.

## How it works

1. **Discovery** — `tmux list-panes -a` enumerates every pane; claude-watch
   keeps the ones whose current command is `claude`, keyed by working directory.
2. **Status** — Claude Code hooks POST lifecycle events to the local HTTP
   server, which the UI folds into per-session state authoritatively (turn
   start → `working`, `Stop` → `needs input`, permission prompts → `approval`,
   compaction → `compacting`). When no hook has been seen for a session yet,
   status falls back to parsing its JSONL transcript under
   `~/.claude/projects/<slug>/`.
3. **Approvals** — a `PermissionRequest` hook blocks Claude until you press `Y`
   (allow) or `N` (deny, with an optional reason); claude-watch sends the
   decision back over the same HTTP request, or falls through to Claude's own
   interactive prompt on timeout.
4. **Preview & interact** — the selected pane is mirrored via tmux
   `capture-pane`; interact mode forwards your keystrokes with `send-keys`.

## Project layout

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI parsing, terminal setup, the event loop |
| `src/app.rs` | All in-memory state and the status/approval state machine |
| `src/hooks.rs` | HTTP hook server, payload parsing, settings.json install |
| `src/stats.rs` | JSONL transcript parsing → tokens, cost, model, fallback status |
| `src/tmux.rs` | tmux discovery, pane capture, key/text forwarding |
| `src/ui.rs` | ratatui rendering (list, stats, preview, footer, help) |
| `src/input.rs` | Keybindings and per-mode key handling |
| `src/session.rs` | Core `Session` / `SessionStatus` / `SessionFacts` types |

## Development

```sh
cargo build
cargo test
cargo clippy --all-targets
cargo fmt
```

The codebase follows John Ousterhout's *A Philosophy of Software Design* —
deep modules with narrow interfaces, comments that capture intent and
non-obvious invariants.

## License

Not yet specified. Add a `LICENSE` file before distributing.
