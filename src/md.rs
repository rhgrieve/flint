//! Minimal markdown -> Pango markup for agent output: headings, bullets,
//! **bold**, `code`, fenced code blocks and aligned tables.

use gtk::glib;

fn esc(s: &str) -> String {
    glib::markup_escape_text(s).to_string()
}

const MONO_OPEN: &str = "<span font_family=\"monospace\" size=\"small\">";
const MONO_CLOSE: &str = "</span>";

fn inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let (mut out, mut buf) = (String::new(), String::new());
    let (mut bold, mut code) = (false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            out.push_str(&esc(&buf));
            buf.clear();
            out.push_str(if code { "</tt>" } else { "<tt>" });
            code = !code;
            i += 1;
            continue;
        }
        if !code && c == '*' && chars.get(i + 1) == Some(&'*') {
            out.push_str(&esc(&buf));
            buf.clear();
            out.push_str(if bold { "</b>" } else { "<b>" });
            bold = !bold;
            i += 2;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    out.push_str(&esc(&buf));
    if code {
        out.push_str("</tt>");
    }
    if bold {
        out.push_str("</b>");
    }
    out
}

fn plain(cell: &str) -> String {
    cell.replace("**", "").replace('`', "")
}

fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| plain(c.trim())).collect()
}

fn is_sep(row: &[String]) -> bool {
    !row.is_empty() && row.iter().all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

fn table(rows: &[&str]) -> Vec<String> {
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| cells(r)).collect();
    let has_header = parsed.get(1).map(|r| is_sep(r)).unwrap_or(false);
    let body: Vec<&Vec<String>> = parsed.iter().filter(|r| !is_sep(r)).collect();
    let ncols = body.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; ncols];
    for r in &body {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = vec![];
    for (ri, r) in body.iter().enumerate() {
        let line: Vec<String> = (0..ncols)
            .map(|i| {
                let c = r.get(i).map(String::as_str).unwrap_or("");
                format!("{c:<w$}", w = widths[i])
            })
            .collect();
        let text = esc(line.join("  ").trim_end());
        if ri == 0 && has_header {
            out.push(format!("{MONO_OPEN}<b>{text}</b>{MONO_CLOSE}"));
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            out.push(format!("{MONO_OPEN}{}{MONO_CLOSE}", rule.join("  ")));
        } else {
            out.push(format!("{MONO_OPEN}{text}{MONO_CLOSE}"));
        }
    }
    out
}

pub fn has_table(src: &str) -> bool {
    src.lines().filter(|l| l.trim_start().starts_with('|')).count() >= 2
}

pub fn to_pango(src: &str) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let mut out: Vec<String> = vec![];
    let mut in_code = false;
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        let t = l.trim_start();
        if t.starts_with("```") {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if in_code {
            out.push(format!("{MONO_OPEN}{}{MONO_CLOSE}", esc(l)));
            i += 1;
            continue;
        }
        if t.starts_with('|') {
            let start = i;
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                i += 1;
            }
            out.extend(table(&lines[start..i]));
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if hashes > 0 && t[hashes..].starts_with(' ') {
            out.push(format!("<b>{}</b>", inline(t[hashes..].trim())));
        } else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            let indent = " ".repeat(l.len() - t.len());
            out.push(format!("{indent}• {}", inline(rest)));
        } else {
            out.push(inline(l));
        }
        i += 1;
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_aligns_and_is_valid_markup() {
        let src = "Updates:\n\n| Package | Current | New |\n|---|---|---|\n| opencode | 2.5.0-1.1 | 2.5.1-1.1 |\n| librist | 0.2.21-1 | 0.2.21-1.1 (rebuild) |\n";
        let m = to_pango(src);
        assert!(gtk::pango::parse_markup(&m, '\0').is_ok(), "{m}");
        assert!(m.contains("opencode  2.5.0-1.1"));
        assert!(m.contains("<b>Package "));
    }

    #[test]
    fn inline_and_escaping() {
        let m = to_pango("You're on **CachyOS** with `uname -r` & <stuff>\n- item **a `b`**");
        assert!(gtk::pango::parse_markup(&m, '\0').is_ok(), "{m}");
        assert!(m.contains("&amp;") && m.contains("&lt;stuff&gt;"));
        assert!(m.contains("• item"));
    }

    #[test]
    fn unclosed_markers_still_valid() {
        for s in ["**half", "`half", "**a `b", "```\ncode <x>"] {
            let m = to_pango(s);
            assert!(gtk::pango::parse_markup(&m, '\0').is_ok(), "{s} -> {m}");
        }
    }
}
