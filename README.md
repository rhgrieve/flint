# Flint

A Raycast-style launcher for niri/Wayland that also runs throwaway agent tasks
(Claude Code, opencode, codex, or any CLI) in a small floating HUD.

## Use

- `Mod+Space`: open the launcher. Type to search apps, files and settings. Enter opens the selection.
- `Tab`: send the typed text to the agent. A `>` prefix forces agent mode. Long, sentence-like queries put "Ask …" first automatically.
- `/` or `~/` prefix: whole-disk path search via `plocate`.
- `Ctrl+Enter`: open the containing folder (files), or resume a recent task in a terminal.
- `Ctrl+Y`: copy the path or command. `Ctrl+H`: cycle harness. `Esc`: clear, then close.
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
one-shot CLI. Agent runs happen in `~/.local/share/flint/workspace` so they don't
clutter your normal session lists. History: `~/.local/state/flint/history.jsonl`.
Agent stderr logs: `~/.local/state/flint/logs/`.

## Noctalia colours

With `[ui] theme = "noctalia"` (the default) Flint follows the Noctalia shell's
palette and switches live when the theme changes; `theme = "default"` keeps the
built-in colours. Noctalia only writes colours for templates you enable, so add
Flint's as a user template, e.g. in `~/.config/noctalia/templates.toml`:

```toml
[theme.templates.user.flint]
input_path = "/path/to/flint/contrib/noctalia/flint.json"
output_path = "$XDG_STATE_HOME/flint/noctalia-colors.json"
```

Then switch theme once (or re-apply templates) to render it. Until that file
exists Flint uses its built-in colours. A Noctalia v4 `~/.config/noctalia/colors.json`
is picked up as well. Status dots keep their meaning: amber needs you, green done,
the theme's error colour failed. Add `"radius": 12` to the template to set the panel corner radius.

## Build

```
cargo build --release && install -Dm755 target/release/flint ~/.local/bin/flint
```
Needs gtk4 and gtk4-layer-shell.
