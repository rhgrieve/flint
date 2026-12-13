# Flint

A Raycast-style launcher for niri/Wayland that also runs throwaway agent tasks
(Claude Code, opencode, codex, or any CLI) in a small floating HUD.

## Use

- `Mod+Space`: open the launcher. Type to search apps, files and settings. Enter opens the selection.
- `Tab`: send the typed text to the agent. A `>` prefix forces agent mode. Long, sentence-like queries put "Ask …" first automatically.
- `/` or `~/` prefix: whole-disk path search via `plocate`.
- `Ctrl+Enter`: open the containing folder (files), or resume a recent task in a terminal.
- `Ctrl+Y`: copy the path or command. `Ctrl+H`: cycle harness. `Esc`: clear, then close.
- `Ctrl+K`: actions for the selected result (open with, open in terminal, ask the agent about a
  file, run the agent in a folder, resume/re-run a task, copy...). `Esc` goes back.
- `~/proj: fix the tests` (or `/abs/path: ...`) runs the task in that folder instead of the workspace.
- HUD (top right): streams the agent's output. Reply in the box to follow up. `y`/`a`/`n` answer approval prompts.
  `Mod+Shift+Space` focuses the HUD. `Ctrl+T` opens the session in your terminal. `Esc` dismisses finished cards.

## CLI

```
flint daemon            # started by niri at login
flint toggle | show [query] | hide | focus-hud
flint ask "<prompt>"    # start a task from scripts
```

## Config

`~/.config/flint/config.toml` (written on first run). Harnesses use ACP
(Agent Client Protocol) for streaming, approvals and follow-ups, or `raw` for any
one-shot CLI. Agent runs happen in `~/.local/share/flint/workspace` (unless you give a folder prefix) so
they don't clutter your normal session lists. History: `~/.local/state/flint/history.jsonl`.
Agent stderr logs: `~/.local/state/flint/logs/`.

## Build

```
cargo build --release && install -Dm755 target/release/flint ~/.local/bin/flint
```
Needs gtk4 and gtk4-layer-shell.
