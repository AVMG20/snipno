use crate::annotate::Tool;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// ⌘⇧2 — next to the built-in ⌘⇧3/4/5 screenshot shortcuts, which macOS keeps for itself.
pub const DEFAULT_HOTKEY: &str = "cmd+shift+2";
/// ⌘⇧1 — right next to the capture shortcut.
pub const DEFAULT_TEXT_HOTKEY: &str = "cmd+shift+1";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Hotkey in `global-hotkey` string form, e.g. `cmd+shift+2`.
    pub hotkey: String,
    /// Hotkey that selects an area and copies the text in it. Empty means none.
    pub text_hotkey: String,
    /// Keys that pick a tool inside the capture overlay.
    pub tool_keys: ToolKeys,
    /// Keeping a copy of every capture in a folder.
    pub save: Save,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_HOTKEY.to_string(),
            text_hotkey: DEFAULT_TEXT_HOTKEY.to_string(),
            tool_keys: ToolKeys::default(),
            save: Save::default(),
        }
    }
}

/// Every capture is also written to a folder as a PNG, and listed under "Recent screenshots" in
/// the menu bar menu. Only files snipno saved itself are ever cleaned up.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Save {
    pub enabled: bool,
    /// Folder to save in; `~` is your home folder. Empty means [`default_folder`].
    pub folder: String,
    /// File name template: `{date}`, `{time}` and `{timestamp}` are filled in, `.png` added.
    pub name: String,
    /// How many saved screenshots to keep; older ones are deleted. 0 keeps them all.
    pub keep: u32,
}

pub const DEFAULT_SAVE_NAME: &str = "Screenshot {date} at {time}";
pub const DEFAULT_KEEP: u32 = 200;

impl Default for Save {
    fn default() -> Self {
        Self { enabled: true, folder: String::new(), name: DEFAULT_SAVE_NAME.into(), keep: DEFAULT_KEEP }
    }
}

impl Save {
    /// The folder screenshots go to, with `~` expanded.
    pub fn folder_path(&self) -> PathBuf {
        let folder = self.folder.trim();
        if folder.is_empty() {
            return default_folder();
        }
        let home = dirs::home_dir().unwrap_or_default();
        match folder.strip_prefix('~') {
            Some("") => home,
            Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
            _ if PathBuf::from(folder).is_absolute() => PathBuf::from(folder),
            _ => home.join(folder),
        }
    }
}

/// `~/Pictures/snipno`.
pub fn default_folder() -> PathBuf {
    dirs::picture_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("snipno")
}

/// `path` with the home folder shown as `~`.
pub fn tilde(path: &std::path::Path) -> String {
    let s = path.display().to_string();
    match dirs::home_dir() {
        Some(home) if path.starts_with(&home) => {
            format!("~{}", s.strip_prefix(&home.display().to_string()).unwrap_or(&s))
        }
        _ => s,
    }
}

/// Overlay tool shortcuts, same string form as the hotkey (`P`, `cmd+2`, …). Plain letters by
/// default: they need no modifier, so they work on every keyboard and with any modifier remap.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ToolKeys {
    pub select: String,
    pub pen: String,
    pub arrow: String,
    pub rect: String,
    pub ellipse: String,
    pub pixelate: String,
    pub number: String,
    pub text: String,
}

impl Default for ToolKeys {
    fn default() -> Self {
        Self {
            select: "S".into(),
            pen: "P".into(),
            arrow: "A".into(),
            rect: "R".into(),
            ellipse: "E".into(),
            pixelate: "B".into(),
            number: "N".into(),
            text: "T".into(),
        }
    }
}

impl ToolKeys {
    pub fn get(&self, tool: Tool) -> &str {
        match tool {
            Tool::Select => &self.select,
            Tool::Pen => &self.pen,
            Tool::Arrow => &self.arrow,
            Tool::Rect => &self.rect,
            Tool::Ellipse => &self.ellipse,
            Tool::Pixelate => &self.pixelate,
            Tool::Number => &self.number,
            Tool::Text => &self.text,
        }
    }

    pub fn set(&mut self, tool: Tool, key: String) {
        match tool {
            Tool::Select => self.select = key,
            Tool::Pen => self.pen = key,
            Tool::Arrow => self.arrow = key,
            Tool::Rect => self.rect = key,
            Tool::Ellipse => self.ellipse = key,
            Tool::Pixelate => self.pixelate = key,
            Tool::Number => self.number = key,
            Tool::Text => self.text = key,
        }
    }
}

pub fn path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("snipno")
        .join("config.json")
}

/// Missing or unreadable config falls back to defaults.
pub fn load() -> Config {
    fs::read_to_string(path()).ok().and_then(|s| parse(&s)).unwrap_or_default()
}

fn parse(text: &str) -> Option<Config> {
    let mut config: Config = serde_json::from_str(text).ok()?;
    // The text tool came later: a config from before it may already use `T` for another tool,
    // and that choice wins.
    let keys = &mut config.tool_keys;
    let taken = |key: &str| {
        [&keys.select, &keys.pen, &keys.arrow, &keys.rect, &keys.ellipse, &keys.pixelate, &keys.number]
            .into_iter()
            .any(|k| k.eq_ignore_ascii_case(key))
    };
    if taken(&keys.text) {
        keys.text = String::new();
    }
    Some(config)
}

/// Older versions stored upload settings, including an API token in plain text. Rewrite the
/// config without them; called once when the daemon starts.
pub fn drop_old_settings() {
    let Ok(text) = fs::read_to_string(path()) else { return };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&text) else { return };
    if map.contains_key("upload")
        && let Some(config) = parse(&text)
    {
        let _ = save(&config);
    }
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(config).map_err(io::Error::other)?;
    write_atomic(&path, &json)
}

/// Write to a temporary file and rename it, so another snipno process never reads half a file.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    // Through a symlink (a config kept in a dotfiles folder), replace the file it points to.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_configs_get_the_text_tool_unless_its_key_is_taken() {
        let old = parse(r#"{"tool_keys": {"pen": "D"}}"#).unwrap();
        assert_eq!((old.tool_keys.pen.as_str(), old.tool_keys.text.as_str()), ("D", "T"));
        let taken = parse(r#"{"tool_keys": {"number": "t"}}"#).unwrap();
        assert_eq!((taken.tool_keys.number.as_str(), taken.tool_keys.text.as_str()), ("t", ""));
    }
}
