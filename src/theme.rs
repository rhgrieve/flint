//! Noctalia colours. Noctalia renders contrib/noctalia/flint.json (a user
//! template) to `noctalia_colors_path()` whenever its theme changes; Flint turns
//! that into @define-color overrides for the defaults in style.css and reloads
//! them live. A Noctalia v4 `~/.config/noctalia/colors.json` (mPrimary, ...) also works.

use gtk::prelude::*;
use gtk::{gdk, gio};
use std::path::PathBuf;

/// (flint colour, Noctalia keys in order of preference, alpha). Status dots
/// (running, needs you, done) keep their built-in colours: a theme accent can
/// be amber, which would make "running" look like "needs you".
const MAP: &[(&str, &[&str], f64)] = &[
    ("flint_bg", &["surface"], 0.88),
    ("flint_card_bg", &["surface"], 0.82),
    ("flint_border", &["outline_variant", "outline"], 0.6),
    ("flint_fg", &["on_surface"], 1.0),
    ("flint_fg_strong", &["on_surface"], 1.0),
    ("flint_msg", &["on_surface"], 1.0),
    ("flint_overlay", &["on_surface"], 1.0),
    ("flint_accent", &["primary"], 1.0),
    ("flint_accent_fg", &["primary"], 1.0),
    ("flint_accent_bg", &["primary"], 0.16),
    ("flint_failed", &["error"], 1.0),
    ("flint_error_fg", &["error"], 1.0),
    ("flint_stopped", &["on_surface_variant", "outline"], 1.0),
];

pub fn noctalia_colors_path() -> PathBuf {
    crate::config::state_dir().join("noctalia-colors.json")
}

fn candidates() -> Vec<PathBuf> {
    vec![noctalia_colors_path(), dirs::config_dir().unwrap_or_default().join("noctalia/colors.json")]
}

/// "mOnSurface" (Noctalia v4) and "on_surface" (v5 tokens) both become "on_surface".
fn normalize(key: &str) -> String {
    let k = key.strip_prefix('m').filter(|r| r.starts_with(|c: char| c.is_ascii_uppercase())).unwrap_or(key);
    let mut out = String::new();
    for (i, c) in k.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_hex(s: &str) -> bool {
    s.strip_prefix('#')
        .is_some_and(|h| matches!(h.len(), 3 | 6 | 8) && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Colours JSON -> CSS override block. None if it isn't JSON or has no usable colours.
pub fn to_css(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let colors: std::collections::HashMap<String, &str> = v
        .as_object()?
        .iter()
        .filter_map(|(k, v)| Some((normalize(k), v.as_str().filter(|s| is_hex(s))?)))
        .collect();
    let mut css = String::new();
    for (name, keys, alpha) in MAP {
        if let Some(c) = keys.iter().find_map(|k| colors.get(*k)) {
            if *alpha < 1.0 {
                css.push_str(&format!("@define-color {name} alpha({c}, {alpha});\n"));
            } else {
                css.push_str(&format!("@define-color {name} {c};\n"));
            }
        }
    }
    if css.is_empty() {
        return None;
    }
    if let Some(r) = v.get("radius").and_then(|r| r.as_f64()).filter(|r| (0.0..=64.0).contains(r)) {
        css.push_str(&format!(".panel {{ border-radius: {r}px; }}\n"));
    }
    Some(css)
}

/// Reload the override from the first colours file that exists. No file means
/// built-in colours; an unreadable one (e.g. mid-write) keeps what's loaded.
fn reload(provider: &gtk::CssProvider) {
    match candidates().into_iter().find(|p| p.exists()) {
        None => provider.load_from_string(""),
        Some(p) => {
            if let Some(css) = std::fs::read_to_string(&p).ok().and_then(|t| to_css(&t)) {
                provider.load_from_string(&css);
            }
        }
    }
}

/// Load the Noctalia override above style.css and keep it in sync with the file.
pub fn install(display: &gdk::Display) {
    let provider = gtk::CssProvider::new();
    reload(&provider);
    gtk::style_context_add_provider_for_display(display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1);
    for path in candidates() {
        // Monitoring a path that doesn't exist yet still reports when it's created.
        match gio::File::for_path(&path).monitor_file(gio::FileMonitorFlags::NONE, None::<&gio::Cancellable>) {
            Ok(m) => {
                let provider = provider.clone();
                m.connect_changed(move |_, _, _, _| reload(&provider));
                std::mem::forget(m); // lives as long as the daemon
            }
            Err(e) => eprintln!("flint: can't watch {}: {e}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noctalia_json_to_css() {
        let v5 = r##"{"primary": "#a3b6eb", "on_primary": "#15162e", "surface": "#15162e",
            "on_surface": "#ece9f4", "on_surface_variant": "#c6c4d6", "outline_variant": "#42476c",
            "error": "#e78b9d", "mode": "dark"}"##;
        let css = to_css(v5).unwrap();
        assert!(css.contains("@define-color flint_bg alpha(#15162e, 0.88);\n"));
        assert!(css.contains("@define-color flint_fg #ece9f4;\n"));
        assert!(css.contains("@define-color flint_border alpha(#42476c, 0.6);\n"));
        assert!(css.contains("@define-color flint_failed #e78b9d;\n"));
        assert!(!css.contains("flint_waiting") && !css.contains("flint_done"));

        let v4 = r##"{"mPrimary": "#fff59b", "mSurface": "#070722", "mOnSurface": "#f3edf7",
            "mOutline": "#21215F", "mError": "#FD4663", "radius": 10}"##;
        let css = to_css(v4).unwrap();
        assert!(css.contains("@define-color flint_accent #fff59b;\n"));
        assert!(css.contains("@define-color flint_border alpha(#21215F, 0.6);\n"));
        assert!(css.contains(".panel { border-radius: 10px; }"));

        assert!(to_css(r#"{"surface": "red; } * { color: red"}"#).is_none());
        assert!(to_css("not json").is_none());
    }

    #[test]
    fn key_normalization() {
        assert_eq!(normalize("mOnSurfaceVariant"), "on_surface_variant");
        assert_eq!(normalize("surface_container"), "surface_container");
        assert_eq!(normalize("mode"), "mode");
    }
}
