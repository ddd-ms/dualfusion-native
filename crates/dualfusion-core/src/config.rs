//! Compact zero-serde configuration storage in `%APPDATA%\DualFusionNative\config.ini`.
//! Strictly isolated from existing `%LOCALAPPDATA%\Programs\DualFusion` installations.

use std::fs;
use std::path::{Path, PathBuf};

use crate::protocol::{BtAudioRoute, OutputMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub output_mode: OutputMode,
    pub bt_full_features: bool,
    pub hidhide_enabled: bool,
    pub auto_engage_bt_full: bool,
    pub bt_audio_route: BtAudioRoute,
    pub rumble_pct: u8,
    pub speaker_vol_pct: u8,
    pub allow_bt_mic: bool,
    pub mic_muted: bool,
    pub use_report_39: bool,
    pub start_minimized: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            output_mode: OutputMode::Ds5,
            bt_full_features: true,
            hidhide_enabled: false,
            auto_engage_bt_full: true,
            bt_audio_route: BtAudioRoute::Speaker,
            rumble_pct: 85,
            speaker_vol_pct: 80,
            allow_bt_mic: false,
            mic_muted: false,
            use_report_39: true,
            start_minimized: false,
        }
    }
}

impl AppConfig {
    pub fn serialize(&self) -> String {
        format!(
            "output_mode={}\nbt_full_features={}\nhidhide_enabled={}\nauto_engage_bt_full={}\nbt_audio_route={}\nrumble_pct={}\nspeaker_vol_pct={}\nallow_bt_mic={}\nmic_muted={}\nuse_report_39={}\nstart_minimized={}\n",
            self.output_mode as u8,
            self.bt_full_features as u8,
            self.hidhide_enabled as u8,
            self.auto_engage_bt_full as u8,
            self.bt_audio_route as u8,
            self.rumble_pct.min(100),
            self.speaker_vol_pct.min(100),
            self.allow_bt_mic as u8,
            self.mic_muted as u8,
            self.use_report_39 as u8,
            self.start_minimized as u8,
        )
    }

    pub fn deserialize(text: &str) -> Self {
        let mut cfg = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "output_mode" => {
                    if let Ok(n) = v.parse::<u8>() {
                        if let Some(m) = OutputMode::from_u8(n) {
                            cfg.output_mode = m;
                        }
                    }
                }
                "bt_full_features" => cfg.bt_full_features = parse_bool(v),
                "hidhide_enabled" => cfg.hidhide_enabled = parse_bool(v),
                "auto_engage_bt_full" => cfg.auto_engage_bt_full = parse_bool(v),
                "bt_audio_route" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cfg.bt_audio_route = BtAudioRoute::from_u8(n);
                    }
                }
                "rumble_pct" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cfg.rumble_pct = n.min(100);
                    }
                }
                "speaker_vol_pct" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cfg.speaker_vol_pct = n.min(100);
                    }
                }
                "allow_bt_mic" => cfg.allow_bt_mic = parse_bool(v),
                "mic_muted" => cfg.mic_muted = parse_bool(v),
                "use_report_39" => cfg.use_report_39 = parse_bool(v),
                "start_minimized" => cfg.start_minimized = parse_bool(v),
                _ => {}
            }
        }
        cfg
    }

    pub fn load_from(path: &Path) -> Self {
        fs::read_to_string(path)
            .map(|s| Self::deserialize(&s))
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
        }
        fs::write(path, self.serialize()).map_err(|e| format!("config write failed: {e}"))
    }

    pub fn load_default() -> Self {
        Self::load_from(&default_config_path())
    }

    pub fn save_default(&self) -> Result<(), String> {
        self.save_to(&default_config_path())
    }
}

fn parse_bool(v: &str) -> bool {
    v == "1" || v.eq_ignore_ascii_case("true")
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("DualFusionNative")
    } else {
        std::env::temp_dir().join("DualFusionNative")
    }
}

pub fn default_config_path() -> PathBuf {
    app_data_dir().join("config.ini")
}
