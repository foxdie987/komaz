use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReaderTheme {
    Dark,
    Sepia,
    Light,
}

impl ReaderTheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Sepia => "Sepia",
            Self::Light => "Light",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Dark => Self::Sepia,
            Self::Sepia => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn colors(self) -> (egui::Color32, egui::Color32, egui::Color32) {
        // (background, body text, strong/heading text)
        match self {
            Self::Dark => (
                egui::Color32::from_rgb(24, 24, 28),
                egui::Color32::from_rgb(218, 218, 224),
                egui::Color32::from_rgb(245, 245, 250),
            ),
            Self::Sepia => (
                egui::Color32::from_rgb(244, 236, 216),
                egui::Color32::from_rgb(59, 47, 47),
                egui::Color32::from_rgb(35, 24, 20),
            ),
            Self::Light => (
                egui::Color32::from_rgb(244, 243, 242), // #f4f3f2
                egui::Color32::from_rgb(36, 41, 47),
                egui::Color32::from_rgb(15, 18, 22),
            ),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EpubColumns {
    Single,
    Double,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EpubFont {
    Sans,
    Serif,
}

impl EpubColumns {
    pub fn label(self) -> &'static str {
        match self {
            Self::Single => "1 Col",
            Self::Double => "2 Col",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Single => Self::Double,
            Self::Double => Self::Single,
        }
    }
}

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
    pub epub_theme: ReaderTheme,
    pub epub_font: EpubFont,
    pub epub_columns: EpubColumns,
    pub epub_font_size: f32,
    pub epub_line_height: f32,
    pub epub_max_width: f32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            zoom_sensitivity: 1.0,
            pan_mode: PanMode::CtrlDrag,
            page_nav_mode: PageNavMode::ClickZones,
            always_show_slider: false,
            resume_mode: ResumeMode::Prompt,
            epub_theme: ReaderTheme::Dark,
            epub_font: EpubFont::Sans,
            epub_columns: EpubColumns::Double,
            epub_font_size: 19.0,
            epub_line_height: 1.55,
            epub_max_width: 1100.0,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub settings: AppSettings,
    pub last_file: Option<PathBuf>,
    pub last_page: usize,
    pub last_epub_block: usize,
    pub last_epub_label: Option<String>,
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
        let defaults = AppSettings::default();
        let sanitize = |val: f32, min: f32, max: f32, fallback: f32| {
            if val.is_finite() {
                val.clamp(min, max)
            } else {
                fallback
            }
        };
        state.settings.zoom_sensitivity = sanitize(
            state.settings.zoom_sensitivity,
            0.25,
            3.0,
            defaults.zoom_sensitivity,
        );
        state.settings.epub_font_size = sanitize(
            state.settings.epub_font_size,
            12.0,
            36.0,
            defaults.epub_font_size,
        );
        state.settings.epub_line_height = sanitize(
            state.settings.epub_line_height,
            1.2,
            2.2,
            defaults.epub_line_height,
        );
        state.settings.epub_max_width = sanitize(
            state.settings.epub_max_width,
            800.0,
            1500.0,
            defaults.epub_max_width,
        );
        if state.settings.resume_mode == ResumeMode::Off {
            if state.last_file.is_some()
                || state.last_page != 0
                || state.last_epub_block != 0
                || state.last_epub_label.is_some()
            {
                state.last_file = None;
                state.last_page = 0;
                state.last_epub_block = 0;
                state.last_epub_label = None;
                state.save();
            }
        } else if let Some(ref file) = state.last_file
            && !file.is_file()
        {
            state.last_file = None;
            state.last_page = 0;
            state.last_epub_block = 0;
            state.last_epub_label = None;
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
