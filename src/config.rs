//! User settings, stored as JSON in %APPDATA%\GamingLightsForHA\config.json.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::analyze::{ColorMethod, Region};
use crate::mapper::MapperParams;

pub const APP_DIR: &str = "GamingLightsForHA";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Sync whenever the app is enabled.
    Always,
    /// Sync while a full-screen window (or a listed program) is in the foreground.
    #[default]
    Fullscreen,
    /// Sync only while a listed program is in the foreground.
    Programs,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ha_url: String,
    /// Long-lived access token (plain text in memory only).
    #[serde(skip)]
    pub token: String,
    /// Token encrypted for the current Windows user (DPAPI), hex encoded.
    pub token_protected: String,
    pub entity_id: String,

    pub enabled: bool,
    pub trigger: Trigger,
    /// Lower-case executable names, e.g. "eldenring.exe".
    pub programs: Vec<String>,
    /// Monitor device name such as `\\.\DISPLAY1`; empty means "the monitor the game is on".
    pub monitor: String,
    pub pause_on_external_off: bool,
    pub restore_on_stop: bool,

    pub method: ColorMethod,
    pub region: Region,
    pub saturation_boost: u8,
    pub min_brightness: u8,
    pub max_brightness: u8,
    pub follow_brightness: bool,
    pub white_for_gray: bool,
    pub responsiveness: u8,

    pub max_rate_hz: u8,
    pub transition_ms: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ha_url: "http://homeassistant.local:8123".into(),
            token: String::new(),
            token_protected: String::new(),
            entity_id: "light.geosil_ceonjang_led_seuteurib".into(),
            enabled: true,
            trigger: Trigger::Fullscreen,
            programs: Vec::new(),
            monitor: String::new(),
            pause_on_external_off: true,
            restore_on_stop: true,
            method: ColorMethod::Vivid,
            region: Region::Full,
            saturation_boost: 30,
            min_brightness: 8,
            max_brightness: 100,
            follow_brightness: true,
            white_for_gray: true,
            responsiveness: 60,
            max_rate_hz: 4,
            transition_ms: 300,
        }
    }
}

pub const MAX_RATE_HZ: u8 = 10;
pub const MAX_TRANSITION_MS: u16 = 2000;

impl Config {
    pub fn mapper_params(&self) -> MapperParams {
        MapperParams {
            saturation_boost: self.saturation_boost,
            min_brightness: self.min_brightness,
            max_brightness: self.max_brightness,
            follow_brightness: self.follow_brightness,
            white_for_gray: self.white_for_gray,
            responsiveness: self.responsiveness,
        }
    }

    pub fn transition_secs(&self) -> f32 {
        self.transition_ms as f32 / 1000.0
    }

    pub fn programs_text(&self) -> String {
        self.programs.join(", ")
    }

    pub fn set_programs_text(&mut self, text: &str) {
        self.programs = parse_programs(text);
    }

    pub fn is_listed_program(&self, exe: &str) -> bool {
        self.programs.iter().any(|p| p.eq_ignore_ascii_case(exe))
    }

    /// Keeps values inside the ranges the UI and the device accept.
    fn sanitize(&mut self) {
        self.saturation_boost = self.saturation_boost.min(100);
        self.min_brightness = self.min_brightness.clamp(1, 100);
        self.max_brightness = self.max_brightness.clamp(self.min_brightness, 100);
        self.responsiveness = self.responsiveness.min(100);
        self.max_rate_hz = self.max_rate_hz.clamp(1, MAX_RATE_HZ);
        self.transition_ms = self.transition_ms.min(MAX_TRANSITION_MS);
        self.programs = parse_programs(&self.programs.join(","));
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut cfg: Config = serde_json::from_str(text).map_err(|e| e.to_string())?;
        cfg.sanitize();
        if !cfg.token_protected.is_empty() {
            cfg.token = unprotect(&cfg.token_protected).unwrap_or_default();
        }
        Ok(cfg)
    }

    pub fn to_json(&self) -> String {
        let mut out = self.clone();
        out.token_protected = if self.token.is_empty() { String::new() } else { protect(&self.token) };
        serde_json::to_string_pretty(&out).expect("config serializes")
    }

    pub fn load(path: &Path) -> Config {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => Config::from_json(&text).unwrap_or_else(|e| {
                crate::log!("config.json could not be read ({e}); using defaults");
                Config::default()
            }),
            Err(_) => Config::default(),
        };
        if cfg.token.is_empty() {
            if let Ok(t) = std::env::var("HA_TOKEN") {
                cfg.token = t.trim().to_string();
            }
        }
        cfg
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(&tmp, path)
    }
}

fn parse_programs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split([',', ';', '\n', '\r']) {
        let mut name = part.trim().trim_matches('"').to_ascii_lowercase();
        if let Some(i) = name.rfind(['\\', '/']) {
            name = name[i + 1..].to_string();
        }
        if name.is_empty() {
            continue;
        }
        if !name.ends_with(".exe") {
            name.push_str(".exe");
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

pub fn app_dir() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join(APP_DIR)
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

#[cfg(windows)]
fn protect(token: &str) -> String {
    crate::win::sys::dpapi_protect(token.as_bytes()).map(|b| to_hex(&b)).unwrap_or_default()
}

#[cfg(windows)]
fn unprotect(hex: &str) -> Option<String> {
    let bytes = crate::win::sys::dpapi_unprotect(&from_hex(hex)?)?;
    String::from_utf8(bytes).ok()
}

#[cfg(not(windows))]
fn protect(token: &str) -> String {
    to_hex(token.as_bytes())
}

#[cfg(not(windows))]
fn unprotect(hex: &str) -> Option<String> {
    String::from_utf8(from_hex(hex)?).ok()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_keeps_token_out_of_plain_json() {
        let cfg = Config { token: "secret-token".into(), ..Config::default() };
        let json = cfg.to_json();
        assert!(!json.contains("secret-token"));
        let back = Config::from_json(&json).unwrap();
        assert_eq!(back, Config { token_protected: back.token_protected.clone(), ..cfg });
    }

    #[test]
    fn missing_fields_use_defaults_and_ranges_are_clamped() {
        let cfg = Config::from_json(r#"{"min_brightness": 0, "max_rate_hz": 99, "programs": ["C:\\Games\\Foo.EXE", "bar"]}"#)
            .unwrap();
        assert_eq!(cfg.min_brightness, 1);
        assert_eq!(cfg.max_rate_hz, MAX_RATE_HZ);
        assert_eq!(cfg.programs, vec!["foo.exe", "bar.exe"]);
        assert_eq!(cfg.entity_id, Config::default().entity_id);
    }

    #[test]
    fn programs_text() {
        let mut cfg = Config::default();
        cfg.set_programs_text(" eldenring.exe; cs2 ,\n\"Game.exe\", cs2.exe");
        assert_eq!(cfg.programs, vec!["eldenring.exe", "cs2.exe", "game.exe"]);
        assert!(cfg.is_listed_program("CS2.exe"));
        assert_eq!(cfg.programs_text(), "eldenring.exe, cs2.exe, game.exe");
    }
}
