use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanMode {
    CtrlDrag,
    Drag,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageNavMode {
    ClickZones,
    ArrowButtons,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumeMode {
    Prompt,
    Auto,
    Off,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub zoom_sensitivity: f32,
    pub pan_mode: PanMode,
    pub page_nav_mode: PageNavMode,
    pub always_show_slider: bool,
    pub resume_mode: ResumeMode,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            zoom_sensitivity: 1.0,
            pan_mode: PanMode::CtrlDrag,
            page_nav_mode: PageNavMode::ClickZones,
            always_show_slider: false,
            resume_mode: ResumeMode::Prompt,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub settings: AppSettings,
    pub last_file: Option<PathBuf>,
    pub last_page: usize,
}

impl AppState {
    /// Resolves `<exe_dir>/config/komaz_state.json` for portable storage.
    pub fn path() -> PathBuf {
        let base_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        base_dir.join("config").join("komaz_state.json")
    }

    /// Loads state from disk, cleaning up `last_file` if resume is disabled or the file is missing.
    pub fn load() -> Self {
        let path = Self::path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut state: Self = serde_json::from_str(&raw).unwrap_or_default();
        if state.settings.resume_mode == ResumeMode::Off {
            if state.last_file.is_some() || state.last_page != 0 {
                state.last_file = None;
                state.last_page = 0;
                state.save();
            }
        } else if let Some(ref file) = state.last_file
            && !file.is_file()
        {
            state.last_file = None;
            state.last_page = 0;
            state.save();
        }
        state
    }

    /// Writes `komaz_state.json`, creating the `config/` directory if needed.
    pub fn save(&self) {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(&path, json);
        }
    }
}
