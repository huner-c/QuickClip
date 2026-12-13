use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_BACK,
    VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_PAUSE,
    VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SNAPSHOT, VK_SPACE, VK_TAB, VK_UP,
};

pub const MIN_REPLAY_DURATION_SEC: u32 = 10;
pub const MAX_REPLAY_DURATION_SEC: u32 = 600;
pub const REPLAY_PRESET_DURATIONS: &[u32] = &[30, 60, 120, 180, 300];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRegion {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub monitor_index: usize,
}

impl CaptureRegion {
    #[allow(dead_code)]
    pub fn validate(&self) -> Result<(), String> {
        if self.left < 0 || self.top < 0 {
            return Err("Bölge koordinatları negatif olamaz.".into());
        }
        if self.width < 16 || self.height < 16 {
            return Err("Seçilen bölge en az 16x16 piksel olmalıdır.".into());
        }
        Ok(())
    }

    /// Clamp region inside monitor bounds and align dimensions to even numbers (>= 16) for NV12/H.264.
    pub fn normalized(&self, monitor_width: u32, monitor_height: u32) -> Option<Self> {
        if monitor_width < 16 || monitor_height < 16 {
            return None;
        }
        let max_w = (monitor_width & !1).max(16);
        let max_h = (monitor_height & !1).max(16);

        let left = (self.left.max(0) as u32).min(max_w - 16) & !1;
        let top = (self.top.max(0) as u32).min(max_h - 16) & !1;

        let avail_w = (max_w - left) & !1;
        let avail_h = (max_h - top) & !1;
        let width = (self.width & !1).clamp(16, avail_w.max(16)).min(avail_w);
        let height = (self.height & !1).clamp(16, avail_h.max(16)).min(avail_h);

        if width < 16 || height < 16 {
            return None;
        }
        Some(Self {
            left: left as i32,
            top: top as i32,
            width,
            height,
            monitor_index: self.monitor_index,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub adapter_index: u32,
    pub output_index: u32,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        let primary_tag = if self.is_primary { " • Primary" } else { "" };
        let hz_tag = if self.refresh_hz > 0 {
            format!(" • {}Hz", self.refresh_hz)
        } else {
            String::new()
        };
        if self.name.is_empty() {
            format!(
                "Display {} ({}x{}{}{})",
                self.index, self.width, self.height, hz_tag, primary_tag
            )
        } else {
            format!(
                "Display {} • {} ({}x{}{}{})",
                self.index, self.name, self.width, self.height, hz_tag, primary_tag
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub modifiers: u32,
    pub vk: u32,
}

impl HotkeySpec {
    pub fn win32_modifiers(self) -> HOT_KEY_MODIFIERS {
        HOT_KEY_MODIFIERS(self.modifiers | MOD_NOREPEAT.0)
    }
}

pub fn parse_hotkey(spec: &str) -> Result<HotkeySpec, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("Hotkey cannot be empty.".into());
    }

    let parts: Vec<&str> = trimmed.split('+').map(|s| s.trim()).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!("Invalid hotkey syntax: {spec}"));
    }

    let mut mods: u32 = 0;
    let mut main_key: Option<&str> = None;

    for (idx, part) in parts.iter().enumerate() {
        let lower = part.to_ascii_lowercase();
        let is_last = idx == parts.len() - 1;
        match lower.as_str() {
            "ctrl" | "control" => {
                if is_last {
                    return Err("Ctrl alone cannot be used as a hotkey.".into());
                }
                mods |= MOD_CONTROL.0;
            }
            "alt" => {
                if is_last {
                    return Err("Alt alone cannot be used as a hotkey.".into());
                }
                mods |= MOD_ALT.0;
            }
            "shift" => {
                if is_last {
                    return Err("Shift alone cannot be used as a hotkey.".into());
                }
                mods |= MOD_SHIFT.0;
            }
            "win" | "super" | "meta" => {
                if is_last {
                    return Err("Win alone cannot be used as a hotkey.".into());
                }
                mods |= MOD_WIN.0;
            }
            _ => {
                if !is_last {
                    return Err(format!("Hotkey cannot contain multiple main keys: {spec}"));
                }
                main_key = Some(part);
            }
        }
    }

    let key_str = main_key.ok_or_else(|| format!("Missing main key in hotkey: {spec}"))?;
    let key_lower = key_str.to_ascii_lowercase();

    let (vk, bare_allowed) = if key_lower.starts_with('f') && key_lower.len() <= 3 {
        if let Ok(n) = key_lower[1..].parse::<u32>() {
            if (1..=24).contains(&n) {
                (VK_F1.0 as u32 + (n - 1), true)
            } else {
                return Err(format!("Unsupported function key: {key_str}"));
            }
        } else {
            return Err(format!("Unsupported key: {key_str}"));
        }
    } else if key_str.len() == 1 {
        let ch = key_str.chars().next().unwrap().to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            (ch as u32, false)
        } else {
            return Err(format!("Unsupported key: {key_str}"));
        }
    } else {
        match key_lower.as_str() {
            "space" => (VK_SPACE.0 as u32, false),
            "insert" | "ins" => (VK_INSERT.0 as u32, true),
            "delete" | "del" => (VK_DELETE.0 as u32, false),
            "home" => (VK_HOME.0 as u32, false),
            "end" => (VK_END.0 as u32, false),
            "pageup" | "pgup" => (VK_PRIOR.0 as u32, false),
            "pagedown" | "pgdn" => (VK_NEXT.0 as u32, false),
            "pause" | "break" => (VK_PAUSE.0 as u32, true),
            "printscreen" | "prtsc" | "print" => (VK_SNAPSHOT.0 as u32, true),
            "up" => (VK_UP.0 as u32, false),
            "down" => (VK_DOWN.0 as u32, false),
            "left" => (VK_LEFT.0 as u32, false),
            "right" => (VK_RIGHT.0 as u32, false),
            "tab" => (VK_TAB.0 as u32, false),
            "backspace" => (VK_BACK.0 as u32, false),
            "enter" | "return" => (VK_RETURN.0 as u32, false),
            _ => return Err(format!("Unsupported key: {key_str}")),
        }
    };

    if mods == 0 && !bare_allowed {
        return Err(format!(
            "'{key_str}' cannot be assigned alone; combine it with Ctrl, Alt, or Shift."
        ));
    }

    Ok(HotkeySpec { modifiers: mods, vk })
}

pub fn canonicalize_hotkey(spec: &str) -> Result<String, String> {
    let parsed = parse_hotkey(spec)?;
    let mut parts: Vec<String> = Vec::new();
    if parsed.modifiers & MOD_CONTROL.0 != 0 {
        parts.push("Ctrl".into());
    }
    if parsed.modifiers & MOD_ALT.0 != 0 {
        parts.push("Alt".into());
    }
    if parsed.modifiers & MOD_SHIFT.0 != 0 {
        parts.push("Shift".into());
    }
    if parsed.modifiers & MOD_WIN.0 != 0 {
        parts.push("Win".into());
    }

    let vk = parsed.vk;
    let f1 = VK_F1.0 as u32;
    let key_name = if vk >= f1 && vk <= f1 + 23 {
        format!("F{}", vk - f1 + 1)
    } else if (b'A' as u32..=b'Z' as u32).contains(&vk) || (b'0' as u32..=b'9' as u32).contains(&vk) {
        ((vk as u8) as char).to_string()
    } else if vk == VK_SPACE.0 as u32 {
        "Space".into()
    } else if vk == VK_INSERT.0 as u32 {
        "Insert".into()
    } else if vk == VK_DELETE.0 as u32 {
        "Delete".into()
    } else if vk == VK_HOME.0 as u32 {
        "Home".into()
    } else if vk == VK_END.0 as u32 {
        "End".into()
    } else if vk == VK_PRIOR.0 as u32 {
        "PageUp".into()
    } else if vk == VK_NEXT.0 as u32 {
        "PageDown".into()
    } else if vk == VK_PAUSE.0 as u32 {
        "Pause".into()
    } else if vk == VK_SNAPSHOT.0 as u32 {
        "PrintScreen".into()
    } else if vk == VK_UP.0 as u32 {
        "Up".into()
    } else if vk == VK_DOWN.0 as u32 {
        "Down".into()
    } else if vk == VK_LEFT.0 as u32 {
        "Left".into()
    } else if vk == VK_RIGHT.0 as u32 {
        "Right".into()
    } else if vk == VK_TAB.0 as u32 {
        "Tab".into()
    } else if vk == VK_BACK.0 as u32 {
        "Backspace".into()
    } else if vk == VK_RETURN.0 as u32 {
        "Enter".into()
    } else {
        return Err(format!("Bilinmeyen tuş kodu: {vk}"));
    };

    parts.push(key_name);
    Ok(parts.join("+"))
}

pub fn default_output_dir() -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile).join("Videos").join("QuickClip");
    }
    PathBuf::from("QuickClip")
}

pub fn default_settings_path() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("QuickClip").join("settings.json");
    }
    PathBuf::from("settings.json")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSettings {
    #[serde(alias = "hotkey")]
    pub record_hotkey: String,
    pub replay_hotkey: String,
    pub screenshot_hotkey: String,
    pub output_dir: String,
    pub monitor_index: usize,
    pub region_mode: bool,
    pub capture_audio: bool,
    pub capture_cursor: bool,
    pub replay_enabled: bool,
    pub replay_duration_sec: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            record_hotkey: "F9".into(),
            replay_hotkey: "F10".into(),
            screenshot_hotkey: "F8".into(),
            output_dir: default_output_dir().to_string_lossy().into_owned(),
            monitor_index: 1,
            region_mode: false,
            capture_audio: true,
            capture_cursor: true,
            replay_enabled: false,
            replay_duration_sec: 60,
            fps: 60,
            bitrate_mbps: 12,
        }
    }
}

impl UserSettings {
    pub fn sanitize(&mut self) {
        if let Ok(hk) = canonicalize_hotkey(&self.record_hotkey) {
            self.record_hotkey = hk;
        } else {
            self.record_hotkey = "F9".into();
        }
        if let Ok(hk) = canonicalize_hotkey(&self.replay_hotkey) {
            self.replay_hotkey = hk;
        } else {
            self.replay_hotkey = "F10".into();
        }
        if let Ok(hk) = canonicalize_hotkey(&self.screenshot_hotkey) {
            self.screenshot_hotkey = hk;
        } else {
            self.screenshot_hotkey = "F8".into();
        }
        if self.output_dir.trim().is_empty() {
            self.output_dir = default_output_dir().to_string_lossy().into_owned();
        }
        if self.monitor_index == 0 {
            self.monitor_index = 1;
        }
        self.replay_duration_sec = self
            .replay_duration_sec
            .clamp(MIN_REPLAY_DURATION_SEC, MAX_REPLAY_DURATION_SEC);
        self.fps = if self.fps <= 30 { 30 } else { 60 };
        self.bitrate_mbps = match self.bitrate_mbps {
            1..=9 => 8,
            10..=15 => 12,
            16..=60 => 20,
            _ => 12,
        };
    }

    pub fn output_path(&self) -> PathBuf {
        PathBuf::from(&self.output_dir)
    }
}

pub fn load_settings(path: &Path) -> UserSettings {
    let mut cfg = match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<UserSettings>(&raw).unwrap_or_default(),
        Err(_) => UserSettings::default(),
    };
    cfg.sanitize();
    cfg
}

pub fn save_settings(settings: &UserSettings, path: &Path) -> Result<(), String> {
    let mut cleaned = settings.clone();
    cleaned.sanitize();

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Ayar klasörü oluşturulamadı: {e}"))?;
    }
    let json = serde_json::to_string_pretty(&cleaned)
        .map_err(|e| format!("Ayarlar JSON serileştirilemedi: {e}"))?;

    let tmp_path = path.with_extension("tmp");
    fs::write(&tmp_path, json).map_err(|e| format!("Geçici ayar dosyası yazılamadı: {e}"))?;
    fs::rename(&tmp_path, path).or_else(|_| {
        let _ = fs::remove_file(path);
        fs::rename(&tmp_path, path)
    }).map_err(|e| format!("Ayar dosyası kaydedilemedi: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_parse_and_canonicalize() {
        let f9 = parse_hotkey("f9").unwrap();
        assert_eq!(f9.modifiers, 0);
        assert_eq!(canonicalize_hotkey("f9").unwrap(), "F9");
        assert_eq!(canonicalize_hotkey("CTRL + shift + r").unwrap(), "Ctrl+Shift+R");
        assert!(parse_hotkey("a").is_err());
        assert!(parse_hotkey("ctrl").is_err());
        assert!(parse_hotkey("").is_err());
    }

    #[test]
    fn capture_region_normalizes_even_within_bounds() {
        let r = CaptureRegion {
            left: 101,
            top: 51,
            width: 645,
            height: 363,
            monitor_index: 1,
        };
        let norm = r.normalized(1920, 1080).unwrap();
        assert_eq!(norm.left, 100);
        assert_eq!(norm.top, 50);
        assert_eq!(norm.width, 644);
        assert_eq!(norm.height, 362);
    }

    #[test]
    fn settings_roundtrip_and_python_compat() {
        let dir = std::env::temp_dir().join(format!("qc_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("settings.json");

        // Backward compatible with old Python settings.json ("hotkey" key)
        fs::write(&file, r#"{"hotkey":"F7","capture_audio":false,"region_mode":true}"#).unwrap();
        let loaded = load_settings(&file);
        assert_eq!(loaded.record_hotkey, "F7");
        assert_eq!(loaded.capture_audio, false);
        assert_eq!(loaded.capture_cursor, true);
        assert_eq!(loaded.region_mode, true);
        assert_eq!(loaded.replay_enabled, false);
        assert_eq!(loaded.replay_duration_sec, 60);

        let mut custom = loaded.clone();
        custom.replay_enabled = true;
        custom.replay_duration_sec = 180;
        custom.replay_hotkey = "Ctrl+Shift+M".into();
        custom.capture_cursor = false;
        save_settings(&custom, &file).unwrap();

        let reloaded = load_settings(&file);
        assert_eq!(reloaded, custom);
        let _ = fs::remove_dir_all(&dir);
    }
}
