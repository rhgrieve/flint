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
flint daemon            # runs in the foreground; started at login (see below)
flint toggle | show [query] | hide | focus-hud
flint ask "<prompt>"    # start a task from scripts
```

## Starting at login

Pick one of these, not both (a second daemon exits with "another flint daemon
is already running").

- **niri**: add `spawn-at-startup "flint" "daemon"` to `~/.config/niri/config.kdl`.
  Simplest; the daemon lives and dies with the session.
- **systemd user service**: `contrib/flint.service` restarts the daemon if it
  crashes and puts its output in the journal (`journalctl --user -u flint`).
  It needs niri started as a systemd session (`niri-session`, or niri's
  `graphical-session.target` integration) so `WAYLAND_DISPLAY` reaches the
  user manager.
  ```
  install -Dm644 contrib/flint.service ~/.config/systemd/user/flint.service
  systemctl --user daemon-reload && systemctl --user enable --now flint
  ```

Either way, any `flint` command starts a detached daemon itself if none is
listening on `$XDG_RUNTIME_DIR/flint.sock`. That daemon isn't managed by
systemd: if you use the unit and a command races it at login (or runs while
the service is restarting), `systemctl --user restart flint` after stopping
the stray one (`pkill -f 'flint daemon'`) puts systemd back in charge.

## Config

`~/.config/flint/config.toml` (written on first run). Harnesses use ACP
(Agent Client Protocol) for streaming, approvals and follow-ups, or `raw` for any
one-shot CLI. Agent runs happen in `~/.local/share/flint/workspace` (unless you give a folder prefix) so
they don't clutter your normal session lists. Cards show the elapsed time of the current
turn; set `agent.auto_dismiss_secs` to clear finished cards after a while (not
while you're hovering one, typing a reply, or the HUD has focus). History: `~/.local/state/flint/history.jsonl`.

Set `agent.display = "inline"` to get answers under the launcher input instead
of in the HUD: typing follows up, Esc closes, and an answer still running when
you close the launcher moves to the HUD. Desktop notifications are off by
default; `agent.notify = true` turns them on.
Agent stderr logs: `~/.local/state/flint/logs/`.
An ACP harness can pick its model with `model = "sonnet"` in its `[harness.*]`
table; ids come from the agent (Claude Code: `sonnet`, `opus`, `haiku`, ...;
Codex: `gpt-6.2-sol`, ...). If the agent rejects it, the card says so and the
agent's default is used.

## Search prefixes

Start a query with `app:`, `file:`, `setting:`, `task:` or `ask:` to search just
that category; the prefix turns into a pill. Backspace at the start of the query
turns it back into text. Tab completes a file or folder from a one-word search,
or the path you're typing. Recent tasks always list last.

## Noctalia colours

With `[ui] theme = "noctalia"` (the default) Flint follows the Noctalia shell's
palette and switches live when the theme changes; `theme = "default"` keeps the
built-in colours. Noctalia only writes colours for templates you enable, so add
Flint's as a user template in Noctalia's main config, `~/.config/noctalia/config.toml`
(use absolute paths; `$XDG_STATE_HOME` is often unset):

```toml
[theme.templates.user.flint]
input_path = "/path/to/flint/contrib/noctalia/flint.json"
output_path = "/home/you/.local/state/flint/noctalia-colors.json"
```

Noctalia renders it as soon as the config is saved. Until that file
exists Flint uses its built-in colours. A Noctalia v4 `~/.config/noctalia/colors.json`
is picked up as well. Status dots keep their meaning: amber needs you, green done,
the theme's error colour failed. Add `"radius": 12` to the template to set the panel corner radius.

## Build

```
cargo build --release && install -Dm755 target/release/flint ~/.local/bin/flint
```
Needs gtk4 and gtk4-layer-shell.
