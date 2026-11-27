//! Persistent user settings (%LOCALAPPDATA%\FrameForge\settings.json).

use crate::util;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    Ask,
    Tray,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FanMode {
    /// Firmware (EC) automatic curve. FrameForge does not touch the fans.
    Auto,
    /// Both fans locked to one speed.
    Fixed,
    /// FrameForge drives both fans from a temperature curve.
    Curve,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FanSettings {
    pub mode: FanMode,
    pub fixed_rpm: u32,
    /// (GPU °C, RPM) points, sorted by temperature.
    pub curve: Vec<(u32, u32)>,
    /// Minimum RPM while CPU load is at or above `cpu_load_threshold`.
    pub cpu_load_floor_rpm: u32,
    pub cpu_load_threshold: u32,
    /// Above this GPU temperature both fans go to maximum, regardless of mode.
    pub safety_temp_c: u32,
    /// Re-apply the fan setting if Synapse or the firmware changes it.
    pub enforce: bool,
}

impl Default for FanSettings {
    fn default() -> Self {
        Self {
            mode: FanMode::Auto,
            fixed_rpm: 4500,
            curve: vec![(40, 2500), (55, 3200), (65, 3900), (72, 4500), (78, 5000), (84, 5300)],
            cpu_load_floor_rpm: 3800,
            cpu_load_threshold: 70,
            safety_temp_c: 87,
            enforce: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GameProfile {
    pub enabled: bool,
    /// Process names (case-insensitive, with or without .exe).
    pub games: Vec<String>,
    /// Power plan GUID to activate while a game runs ("" = leave alone).
    pub game_power_plan: String,
    /// Razer performance mode while a game runs (None = leave alone).
    pub razer_power_mode: Option<u8>,
    /// Switch the fans to the curve while a game runs.
    pub fan_curve_in_game: bool,
    pub purge_standby_on_launch: bool,
}

impl Default for GameProfile {
    fn default() -> Self {
        Self {
            enabled: false,
            games: vec!["cod.exe".into()],
            game_power_plan: String::new(),
            razer_power_mode: Some(1),
            fan_curve_in_game: true,
            purge_standby_on_launch: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemorySettings {
    /// Purge the standby list automatically when free memory drops below the threshold.
    pub auto_purge: bool,
    pub threshold_mb: u32,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self { auto_purge: false, threshold_mb: 1024 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub close_action: CloseAction,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub create_restore_point: bool,
    pub theme: String,
    pub fan: FanSettings,
    pub razer_power_mode: Option<u8>,
    pub cpu_boost: u8,
    pub gpu_boost: u8,
    pub game: GameProfile,
    pub memory: MemorySettings,
    pub first_run_done: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            close_action: CloseAction::Ask,
            start_with_windows: false,
            start_minimized: true,
            create_restore_point: true,
            theme: "system".into(),
            fan: FanSettings::default(),
            razer_power_mode: None,
            cpu_boost: 2,
            gpu_boost: 2,
            game: GameProfile::default(),
            memory: MemorySettings::default(),
            first_run_done: false,
        }
    }
}

impl Settings {
    fn path() -> std::path::PathBuf {
        util::data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let tmp = Self::path().with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, Self::path());
            }
        }
    }
}
