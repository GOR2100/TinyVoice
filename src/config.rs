use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub general: GeneralConfig,
    pub hotkey: HotkeyConfig,
    pub audio: AudioConfig,
    pub sound: SoundConfig,
    pub typing: TypingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    pub language: String,
    pub model_path: String,
    pub vad_path: String,
    pub threads: usize,
    pub beam_size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyConfig {
    /// Физический скан-код клавиши (41 = 0x29 = клавиша Ё / `)
    pub scan_code: u32,
    pub key_name: String,
    /// Пропускать клавишу в систему, если зажат Shift / Ctrl / Alt
    pub allow_with_modifiers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    /// "default" или точное название микрофона из Windows
    pub device: String,
    /// Чувствительность микрофона (множитель громкости: 1.0 = без усиления)
    pub mic_gain: f32,
    /// Порог шума в дБ (-80.0 .. -20.0)
    pub noise_gate_db: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundConfig {
    pub enabled: bool,
    pub volume: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypingConfig {
    /// "unicode" (прямой ввод SendInput) или "clipboard" (Ctrl+V)
    pub method: String,
    pub keystroke_delay_ms: u64,
    pub trailing_space: bool,
    pub strip_trailing_period: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig {
                language: "ru".to_string(),
                model_path: "en-ru-uk.tzf".to_string(),
                vad_path: "silero_vad.onnx".to_string(),
                threads: 2,
                beam_size: 4,
            },
            hotkey: HotkeyConfig {
                scan_code: 0x29, // Физическая клавиша Ё / `
                key_name: "Ё / `".to_string(),
                allow_with_modifiers: true,
            },
            audio: AudioConfig {
                device: "default".to_string(),
                mic_gain: 1.0,
                noise_gate_db: -65.0,
            },
            sound: SoundConfig {
                enabled: true,
                volume: 0.45,
            },
            typing: TypingConfig {
                method: "unicode".to_string(),
                keystroke_delay_ms: 4,
                trailing_space: true,
                strip_trailing_period: false,
            },
        }
    }
}

impl Config {
    pub fn file_path() -> PathBuf {
        std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("."))
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("config.toml")
    }

    pub fn load_or_create() -> Self {
        let path = Self::file_path();
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<Config>(&content) {
                return cfg;
            }
        }
        let default_cfg = Self::default();
        default_cfg.save();
        default_cfg
    }

    pub fn save(&self) {
        if let Ok(toml_str) = toml::to_string_pretty(self) {
            let _ = fs::write(Self::file_path(), toml_str);
        }
    }
}
