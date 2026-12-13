<div align="center">

# ⚡ Flint

**A keystroke launcher for niri that also runs throwaway AI agent tasks.**

Search apps, files and settings, or just type a question.<br>
The answer streams into a small glass card in the corner while you keep working.

![Flint launcher](docs/launcher.jpg)

<sub>Rust · GTK4 · layer-shell · Agent Client Protocol</sub>

</div>

---

## Why

Small computer chores now go through coding agents: *"what's using port 8080?"*,
*"install the codex CLI and point it at Foundry"*, *"why is my wifi slow?"*. Each one
becomes a full session in your agent's history, buried among real work.

Flint makes them disposable. Press `Mod+Space`, type, hit `Tab`. The agent runs in
its own scratch folder, streams into a card, asks for approval if it needs to, and
disappears when you dismiss it. If a quick task turns into real work, `Ctrl+T` hands
the session to your terminal.

<div align="center">

![Agent cards](docs/hud.jpg)

</div>

## Features

**Launcher**
- 🔎 Fuzzy search over apps, files (your home folder plus `plocate` for the whole disk), settings and recent tasks, ranked by how often you pick them
- 💊 Category pills: type `app:`, `file:`, `setting:`, `task:` or `ask:` to search just that
- 🌐 `site:github.com` opens a website in your default browser
- ⌨️ `Ctrl+K` action menu on any result: open with…, open in terminal, copy path, ask an agent about it. Type to filter.
- ↹ `Tab` completes paths, or sends your text to the agent
- 🎨 Follows your [Noctalia](https://github.com/noctalia-dev/noctalia-shell) theme live

**Agents**
- 🤖 Claude Code, Codex, opencode, or any CLI, through the [Agent Client Protocol](https://agentclientprotocol.com) or a raw command
- 💬 Streaming markdown answers, tool calls one line each, tables that auto-expand
- ✅ Approve or deny from the card with `y` / `a` / `n`
- ↩️ Follow up in the reply box, even while it's still working
- 🖥️ `Ctrl+T` resumes the session in your terminal
- 🧹 Every task runs in `~/.local/share/flint/workspace`, so your agent's session list stays clean. Prefix a folder (`~/proj: fix the tests`) to run somewhere else.
- 🧠 Pick a model per harness: `model = "sonnet"` for quick questions
- 🪟 Cards in the corner or answers inline under the input, your choice

## Keys

| Key | Launcher | Agent card |
|---|---|---|
| `Enter` | Open the result | Send the reply |
| `Tab` | Ask the agent / complete a path | |
| `Ctrl+Enter` | Open the containing folder · resume a task in the terminal | |
| `Ctrl+K` | Actions for the result | |
| `Ctrl+Y` | Copy the path or command | |
| `Ctrl+H` | Switch harness for this prompt | |
| `y` `a` `n` | | Allow · always · deny |
| `Ctrl+C` | | Stop the agent |
| `Ctrl+E` | | Expand the card |
| `Ctrl+T` | | Continue in the terminal |
| `Esc` | Clear, then close | Dismiss |

`Mod+Space` opens the launcher and `Mod+Shift+Space` focuses the cards (you bind both in niri, see below).
A query starting with `>` always goes to the agent; one starting with `/` or `~/` searches paths.

## Install

Needs Rust, `gtk4` and `gtk4-layer-shell`. `plocate` is optional, for whole-disk search.

```bash
git clone https://github.com/rhgrieve/flint && cd flint
cargo build --release
install -Dm755 target/release/flint ~/.local/bin/flint
```

Then, in your niri config:

```kdl
spawn-at-startup "flint" "daemon"

binds {
    Mod+Space       { spawn "flint" "toggle"; }
    Mod+Shift+Space { spawn "flint" "focus-hud"; }
}

// Optional: frosted glass behind Flint's panels.
layer-rule {
    match namespace="^flint-"
    background-effect {
        blur true
        xray false
    }
}
```

Prefer systemd? Use `contrib/flint.service` instead of `spawn-at-startup` (it needs
niri started as a systemd session so `WAYLAND_DISPLAY` reaches the user manager):

```bash
install -Dm644 contrib/flint.service ~/.config/systemd/user/flint.service
systemctl --user daemon-reload && systemctl --user enable --now flint
```

Only one daemon runs at a time, and any `flint` command starts one if none is running.

### Agents

Install the ACP adapter for each agent you want:

```bash
npm i -g @agentclientprotocol/claude-agent-acp   # Claude Code
npm i -g @agentclientprotocol/codex-acp          # Codex
# opencode speaks ACP natively: `opencode acp`
```

The default config runs them through `npx`, so a global install is only needed for
faster starts (then point `command` at `claude-agent-acp` / `codex-acp`).

## Configure

`~/.config/flint/config.toml` is written on first run, with comments. The highlights:

```toml
[agent]
default = "claude"          # harness for the Ask row
display = "hud"             # or "inline": answers under the launcher input
auto_dismiss_secs = 0       # clear finished cards after N seconds
notify = false              # desktop notifications when a task finishes or needs you

[harness.claude]
label = "Claude Code"
kind = "acp"
command = ["claude-agent-acp"]
model = "sonnet"            # any id the agent offers
terminal_resume = ["claude", "--resume", "{session}"]

[harness.claude-ask]        # same agent, asks before every change
label = "Claude Code (ask first)"
kind = "acp"
command = ["claude-agent-acp"]
mode = "default"
```

Any one-shot CLI works as a `raw` harness, with `{prompt}` and `{session}` filled in.
Extra entries for the settings search go in `[[settings]]` tables.

### Noctalia colours

With `theme = "noctalia"` (the default), Flint follows the shell's palette and
recolours live. Add Flint's template to `~/.config/noctalia/config.toml`, with absolute paths:

```toml
[theme.templates.user.flint]
input_path = "/path/to/flint/contrib/noctalia/flint.json"
output_path = "/home/you/.local/state/flint/noctalia-colors.json"
```

Until that file exists, Flint uses its built-in dark theme.

## CLI

```text
flint daemon                         run the UI (normally started at login)
flint toggle | show [query] | hide   control the launcher
flint focus-hud                      focus the agent cards
flint ask [--harness NAME] "prompt"  start a task from a script or keybind
```

## How it works

One binary. `flint daemon` owns the GTK4 layer-shell surfaces and listens on
`$XDG_RUNTIME_DIR/flint.sock`; every other command just sends it a message.
Agents are child processes speaking JSON-RPC over stdio, each in its own
process group, so stopping a card or quitting Flint stops everything they started.

| Where | What |
|---|---|
| `~/.config/flint/config.toml` | Config |
| `~/.local/share/flint/workspace` | Default folder for agent tasks |
| `~/.local/state/flint/history.jsonl` | Task history (recent tasks) |
| `~/.local/state/flint/logs/` | Agent stderr logs |

## Compatibility

Flint is built and tested on niri. It uses the `wlr-layer-shell` protocol, so it
should also work on Hyprland, Sway, river, KDE Plasma and COSMIC. GNOME doesn't
support layer-shell, so Flint won't work properly there. The niri-specific bits (keybinds, the blur rule, a couple of
settings entries) are optional.

## License

[MIT](LICENSE)
