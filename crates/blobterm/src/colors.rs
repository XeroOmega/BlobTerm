//! User colours ("Midnight violet/amber" by default), stored in
//! `~/.config/blobterm/colors.json` – the same file and format as BlobTerm 1.x.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use blobterm_core::ansi::DEFAULT_PALETTE_16;
use serde_json::{Map, Value};

pub type Rgb = (u8, u8, u8);

/// `(key, default, label)` in the order the Colors panel shows them.
pub const COLORS: [(&str, &str, &str); 16] = [
    ("input", "#f5a524", "Your commands (border / title)"),
    ("input_bg", "#2a2010", "Your commands (background)"),
    ("output", "#67e8f9", "Output (border / title)"),
    ("output_bg", "#0d2430", "Output (background)"),
    ("ai", "#a78bfa", "AI commands (border / title)"),
    ("ai_bg", "#1d1736", "AI commands (background)"),
    ("text", "#e6e6f5", "Text"),
    ("muted", "#8a90b4", "Dim text (paths, times, hints)"),
    ("bg", "#0e0f1f", "Window background"),
    ("panel", "#171933", "Input box / panels"),
    ("button", "#23264a", "Buttons"),
    ("button_hover", "#30345f", "Buttons (hover)"),
    ("selection", "#3b3f75", "Selection"),
    ("ok", "#86efac", "Success badge (✓ 0)"),
    ("error", "#fb7185", "Failure badge (✗) / warnings"),
    ("warn", "#fde68a", "Running / notices"),
];

pub const ANSI_NAMES: [&str; 16] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    "bright black", "bright red", "bright green", "bright yellow",
    "bright blue", "bright magenta", "bright cyan", "bright white",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Colors {
    ui: BTreeMap<&'static str, Rgb>,
    pub ansi: [Rgb; 16],
}

pub fn parse_hex(s: &str) -> Option<Rgb> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

pub fn hex((r, g, b): Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

impl Default for Colors {
    fn default() -> Self {
        let ui = COLORS.iter().map(|(k, d, _)| (*k, parse_hex(d).unwrap())).collect();
        Colors { ui, ansi: DEFAULT_PALETTE_16 }
    }
}

impl Colors {
    pub fn get(&self, key: &str) -> Rgb {
        self.ui.get(key).copied().unwrap_or((255, 0, 255))
    }

    pub fn set(&mut self, key: &str, v: Rgb) {
        if let Some((k, _, _)) = COLORS.iter().find(|(k, _, _)| *k == key) {
            self.ui.insert(k, v);
        }
    }

    /// Validate a colors.json object → (colours, problems). Unknown keys and bad
    /// values are reported and ignored, never fatal.
    pub fn parse(data: &Value) -> (Colors, Vec<String>) {
        let mut c = Colors::default();
        let mut problems = Vec::new();
        let Value::Object(map) = data else {
            return (c, vec!["colors.json must contain a JSON object".into()]);
        };
        for (key, value) in map {
            if key == "ansi" {
                match value {
                    Value::Array(a) if a.len() <= 16 => {
                        for (i, v) in a.iter().enumerate() {
                            match v.as_str().and_then(parse_hex) {
                                Some(rgb) => c.ansi[i] = rgb,
                                None if v.is_null() => {}
                                None => problems.push(format!("ansi[{i}]: {v} is not a #rrggbb color")),
                            }
                        }
                    }
                    _ => problems.push("'ansi' must be a list of up to 16 colors".into()),
                }
            } else if key.starts_with('_') || key == "$comment" {
                continue;
            } else if !COLORS.iter().any(|(k, _, _)| k == key) {
                problems.push(format!("unknown color '{key}'"));
            } else {
                match value.as_str().and_then(parse_hex) {
                    Some(rgb) => c.set(key, rgb),
                    None => problems.push(format!("{key}: {value} is not a #rrggbb color")),
                }
            }
        }
        (c, problems)
    }

    /// Only the colours that differ from the defaults (`{}` = all defaults).
    pub fn to_json(&self) -> Value {
        let d = Colors::default();
        let mut m = Map::new();
        for (k, _, _) in COLORS {
            if self.get(k) != d.get(k) {
                m.insert(k.into(), hex(self.get(k)).into());
            }
        }
        if self.ansi != d.ansi {
            m.insert("ansi".into(), self.ansi.iter().map(|c| Value::from(hex(*c))).collect());
        }
        Value::Object(m)
    }

    pub fn load(path: &Path) -> (Colors, Vec<String>) {
        match std::fs::read_to_string(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Colors::default(), vec![]),
            Err(e) => (Colors::default(), vec![format!("{}: {e}", path.display())]),
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(v) => Colors::parse(&v),
                Err(e) => (Colors::default(), vec![format!("{}: {e}", path.display())]),
            },
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut text = serde_json::to_string_pretty(&self.to_json()).unwrap_or_else(|_| "{}".into());
        text.push('\n');
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

pub fn colors_path() -> PathBuf {
    if let Some(p) = std::env::var_os("BLOBTERM_COLORS").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return match p.strip_prefix("~") {
            Ok(rest) => blobterm_core::history::home_dir().join(rest),
            Err(_) => p,
        };
    }
    blobterm_bridge::auth::config_dir().join("blobterm/colors.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_and_roundtrip() {
        let (c, p) = Colors::parse(&json!({"input": "#112233", "ansi": ["#000000", null, "red"], "bogus": "#000000",
                                            "ai": "nope", "_note": 1}));
        assert_eq!(c.get("input"), (0x11, 0x22, 0x33));
        assert_eq!(c.ansi[0], (0, 0, 0));
        assert_eq!(c.ansi[1], DEFAULT_PALETTE_16[1]);
        assert_eq!(p.len(), 3, "{p:?}");
        assert_eq!(c.to_json(), json!({"input": "#112233", "ansi": c.ansi.iter().map(|x| hex(*x)).collect::<Vec<_>>()}));
        assert_eq!(Colors::default().to_json(), json!({}));
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("sub/colors.json");
        c.save(&path).unwrap();
        assert_eq!(Colors::load(&path), (c, vec![]));
        assert_eq!(Colors::parse(&json!([1])).1.len(), 1);
    }
}
