use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

use crate::mem_policy::RamPolicy;
use crate::paths::{atomic_write, config_file};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyBinding {
    pub keycode: Option<u8>,
    #[serde(default)]
    pub modifiers: u16,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keysym: Option<String>,
}

impl KeyBinding {
    pub fn default_talk() -> Self {
        Self {
            keycode: None,
            modifiers: 0,
            label: "F1".into(),
            keysym: Some("F1".into()),
        }
    }

    pub fn default_cancel() -> Self {
        Self {
            keycode: None,
            modifiers: 0,
            label: "F2".into(),
            keysym: Some("F2".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionMode {
    Off,
    Strict,
    Smart,
}

impl Default for CorrectionMode {
    fn default() -> Self {
        Self::Smart
    }
}

impl CorrectionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Desactivada",
            Self::Strict => "Básica",
            Self::Smart => "Automática",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpeedProfile {
    Accurate,
    Fast,
}

impl Default for SpeedProfile {
    fn default() -> Self {
        Self::Accurate
    }
}

/// Configuración persistente compatible 100 % con `~/.config/dictado-local/config.json` de Python.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub mode: String, // "toggle" | "hold"
    pub microphone: Option<String>,
    pub talk: KeyBinding,
    pub cancel: KeyBinding,
    pub retention_days: u32,
    pub close_hint_shown: bool,
    pub model: Option<String>,
    pub backend: String, // "local" | "api"
    pub correction: bool,
    pub auto_paste: bool,
    // Campos nuevos v2 (compatibles con default al leer config.json v1)
    pub correction_mode: CorrectionMode,
    pub ram_policy: RamPolicy,
    pub speed_profile: SpeedProfile,
    pub language: String,
    pub onboarding_dismissed: bool,
    pub theme: String, // "light" | "dark" | "system"
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mode: "toggle".into(),
            microphone: None,
            talk: KeyBinding::default_talk(),
            cancel: KeyBinding::default_cancel(),
            retention_days: 30,
            close_hint_shown: false,
            model: Some("parakeet-int8".into()),
            backend: "local".into(),
            correction: false,
            auto_paste: true,
            correction_mode: CorrectionMode::Smart,
            ram_policy: RamPolicy::Auto,
            speed_profile: SpeedProfile::Accurate,
            language: "es".into(),
            onboarding_dismissed: false,
            theme: "light".into(),
        }
    }
}

impl AppConfig {
    pub fn load() -> Self {
        Self::load_from(&config_file())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        // Si viene de Python donde solo existía `correction: bool` y no `correction_mode`
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            if val.get("correction_mode").is_none() {
                cfg.correction_mode = if cfg.correction {
                    CorrectionMode::Strict
                } else {
                    CorrectionMode::Off
                };
            }
        }
        cfg
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&config_file())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let mut copy = self.clone();
        copy.correction = copy.correction_mode != CorrectionMode::Off;
        let json = serde_json::to_string_pretty(&copy)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        atomic_write(path, json.as_bytes(), 0o600)
    }

    pub fn is_api(&self) -> bool {
        self.backend == "api"
    }
}
