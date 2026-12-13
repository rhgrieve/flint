use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Written to ~/.config/flint/config.toml on first run. Kept in sync with the
/// `Default` impls below (those are the real fallbacks).
pub const SAMPLE: &str = r#"# Flint config. Every section is optional; missing ones fall back to defaults.

[agent]
default = "claude"                       # harness used by the Ask row
cwd = "~/.local/share/flint/workspace"   # where agent runs happen (keeps your session list tidy)
auto_promote = true                      # long sentence-like queries put Ask at the top
auto_dismiss_secs = 0                    # 0 = keep finished cards until you close them
notify = false                           # desktop notification when a task needs you, finishes or fails
display = "hud"                          # "hud" = cards top-right; "inline" = answer under the launcher input

[ui]
launcher_margin_top = 220
hud_margin_top = 52
hud_margin_right = 12
hud_width = 520                          # card width; ctrl+e toggles the expanded width
hud_expanded_width = 900
hud_max_height = 0                       # output area height in px; 0 = 45% of the screen (80% expanded)
hud_auto_expand = true                   # expand automatically when the agent prints a table
theme = "noctalia"                       # "noctalia" follows the shell's colours (see README); "default" = built-in

# The terminal used for "open in terminal". {cwd} is replaced.
terminal = ["ghostty", "--working-directory={cwd}", "-e"]

# Harnesses. `mode` (acp only) picks the agent's permission mode; Claude Code's own
# default is "auto". kind = "acp" speaks the Agent Client Protocol over stdio (streaming,
# approvals, follow-ups). kind = "raw" runs a one-shot command; {prompt} and {session}
# are substituted. If you define any [harness.*] table, the built-in set is replaced.
[harness.claude]
label = "Claude Code"
kind = "acp"
command = ["npx", "-y", "@agentclientprotocol/claude-agent-acp"]
terminal_resume = ["claude", "--resume", "{session}"]
# model = "sonnet"                       # acp only: pick a model from the agent's list (default: its own)

# Same agent, but it asks before every change (answer in the HUD with y/a/n).
[harness.claude-ask]
label = "Claude Code (ask first)"
kind = "acp"
command = ["npx", "-y", "@agentclientprotocol/claude-agent-acp"]
mode = "default"
terminal_resume = ["claude", "--resume", "{session}"]

[harness.opencode]
label = "opencode"
kind = "acp"
command = ["opencode", "acp"]
terminal_resume = ["opencode", "--session", "{session}"]

[harness.codex]
label = "Codex"
kind = "acp"
command = ["npx", "-y", "@agentclientprotocol/codex-acp"]
terminal_resume = ["codex", "resume", "{session}"]

[harness.claude-print]
label = "claude -p"
kind = "raw"
format = "claude-stream-json"
command = ["claude", "-p", "--output-format", "stream-json", "--verbose", "{prompt}"]
resume_command = ["claude", "-p", "--output-format", "stream-json", "--verbose", "--resume", "{session}", "{prompt}"]
terminal_resume = ["claude", "--resume", "{session}"]

[files]
roots = ["~"]
max_depth = 7
max_entries = 300000
exclude = ["node_modules", "target", ".git", ".cache", "__pycache__", ".venv", "venv"]

# Extra "settings" entries (named commands). Added to the built-in Noctalia/system ones.
# [[settings]]
# name = "Bluetooth"
# exec = "blueman-manager"
# icon = "bluetooth-symbolic"
# keywords = "bt headphones"
"#;

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
    pub ui: UiConfig,
    pub terminal: Vec<String>,
    pub harness: BTreeMap<String, Harness>,
    pub files: FilesConfig,
    pub settings: Vec<SettingEntry>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AgentConfig {
    pub default: String,
    pub cwd: String,
    pub auto_promote: bool,
    pub auto_dismiss_secs: u64,
    pub notify: bool,
    pub display: Display,
}

/// Where agent answers show up.
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Display {
    /// Cards in the top-right HUD.
    #[default]
    Hud,
    /// Under the launcher input.
    Inline,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            default: "claude".into(),
            cwd: "~/.local/share/flint/workspace".into(),
            auto_promote: true,
            auto_dismiss_secs: 0,
            notify: false,
            display: Display::Hud,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct UiConfig {
    pub launcher_margin_top: i32,
    pub hud_margin_top: i32,
    pub hud_margin_right: i32,
    pub hud_width: i32,
    pub hud_expanded_width: i32,
    pub hud_max_height: i32,
    pub hud_auto_expand: bool,
    pub theme: Theme,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the Noctalia shell's palette (see README).
    #[default]
    Noctalia,
    /// Built-in colours only.
    Default,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            launcher_margin_top: 220,
            hud_margin_top: 52,
            hud_margin_right: 12,
            hud_width: 520,
            hud_expanded_width: 900,
            hud_max_height: 0,
            hud_auto_expand: true,
            theme: Theme::Noctalia,
        }
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    Acp,
    Raw,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Harness {
    #[serde(skip)]
    pub name: String,
    pub label: Option<String>,
    pub kind: HarnessKind,
    pub command: Vec<String>,
    #[serde(default)]
    pub resume_command: Option<Vec<String>>,
    /// raw only: "text" (default) or "claude-stream-json"
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub terminal_resume: Option<Vec<String>>,
    /// acp only: session mode to switch to after creating the session, from the
    /// agent's own list (Claude Code: default, acceptEdits, plan, auto, bypassPermissions).
    #[serde(default)]
    pub mode: Option<String>,
    /// acp only: model to select after creating the session, from the agent's
    /// own list (Claude Code: "sonnet", "opus", ...; codex: "gpt-6.2-sol", ...).
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl Harness {
    pub fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct FilesConfig {
    pub roots: Vec<String>,
    pub max_depth: usize,
    pub max_entries: usize,
    pub exclude: Vec<String>,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            roots: vec!["~".into()],
            max_depth: 7,
            max_entries: 300_000,
            exclude: ["node_modules", "target", ".git", ".cache", "__pycache__", ".venv", "venv"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct SettingEntry {
    pub name: String,
    pub exec: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub keywords: Option<String>,
}

pub fn expand(p: &str) -> PathBuf {
    if p == "~" {
        return dirs::home_dir().unwrap_or_default();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return dirs::home_dir().unwrap_or_default().join(rest);
    }
    PathBuf::from(p)
}

pub fn config_path() -> PathBuf {
    dirs::config_dir().unwrap_or_default().join("flint/config.toml")
}

pub fn state_dir() -> PathBuf {
    let d = dirs::state_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"))
        .join("flint");
    let _ = std::fs::create_dir_all(&d);
    d
}

impl Config {
    /// The config, plus a description of what was wrong with the file if it
    /// didn't parse (the defaults are used then).
    pub fn load() -> (Config, Option<String>) {
        let path = config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&path, SAMPLE);
                SAMPLE.to_string()
            }
        };
        let mut error = None;
        let mut cfg: Config = match toml::from_str(&text) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("config error in {}: {e}; using defaults", path.display());
                eprintln!("flint: {msg}");
                error = Some(msg);
                toml::from_str(SAMPLE).expect("sample config parses")
            }
        };
        if cfg.harness.is_empty() {
            let sample: Config = toml::from_str(SAMPLE).expect("sample config parses");
            cfg.harness = sample.harness;
        }
        if cfg.terminal.is_empty() {
            cfg.terminal = vec!["ghostty".into(), "--working-directory={cwd}".into(), "-e".into()];
        }
        for (name, h) in cfg.harness.iter_mut() {
            h.name = name.clone();
        }
        if !cfg.harness.contains_key(&cfg.agent.default)
            && let Some(first) = cfg.harness.keys().next()
        {
            cfg.agent.default = first.clone();
        }
        (cfg, error)
    }

    pub fn agent_cwd(&self) -> PathBuf {
        let p = expand(&self.agent.cwd);
        let _ = std::fs::create_dir_all(&p);
        p
    }

    /// Harness names in a stable order with the default first.
    pub fn harness_order(&self) -> Vec<String> {
        let mut v: Vec<String> = self.harness.keys().cloned().collect();
        v.sort_by_key(|n| (n != &self.agent.default, n.clone()));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_parses_with_enum_defaults() {
        let c: Config = toml::from_str(SAMPLE).unwrap();
        assert_eq!(c.agent.display, Display::Hud);
        assert_eq!(c.ui.theme, Theme::Noctalia);
        assert_eq!(c.harness["claude-ask"].mode.as_deref(), Some("default"));
        assert_eq!(c.harness["claude"].model, None);
        let d = Config::default();
        assert_eq!((d.agent.display, d.ui.theme), (Display::Hud, Theme::Noctalia));
    }

    #[test]
    fn enums_and_model_parse() {
        let c: Config = toml::from_str(
            "[agent]\ndisplay = \"inline\"\n[ui]\ntheme = \"default\"\n\
             [harness.x]\nkind = \"acp\"\ncommand = [\"a\"]\nmodel = \"sonnet\"\n",
        )
        .unwrap();
        assert_eq!(c.agent.display, Display::Inline);
        assert_eq!(c.ui.theme, Theme::Default);
        assert_eq!(c.harness["x"].model.as_deref(), Some("sonnet"));
        assert!(toml::from_str::<Config>("[ui]\ntheme = \"neon\"").is_err());
    }
}
