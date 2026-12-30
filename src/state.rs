use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EpubColumns {
    Single,
    Double,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanMode {
    CtrlDrag,
    Drag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageNavMode {
    ClickZones,
    ArrowButtons,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    pub vertical_width_pct: f32,
    pub vertical_page_gap: f32,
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
            vertical_width_pct: 80.0,
            vertical_page_gap: 0.0,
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
        Self::load_from_path(&Self::path())
    }

    fn load_from_path(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut state = Self::from_json(&raw);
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
                state.save_to_path(path);
            }
        } else if let Some(ref file) = state.last_file
            && !file.is_file()
        {
            state.last_file = None;
            state.last_page = 0;
            state.last_epub_block = 0;
            state.last_epub_label = None;
            state.save_to_path(path);
        }
        state
    }

    fn from_json(raw: &str) -> Self {
        let mut state = serde_json::from_str::<Self>(raw).unwrap_or_else(|_| {
            serde_json::from_str::<Value>(raw)
                .map(|v| parse_state_from_value(&v))
                .unwrap_or_default()
        });
        state.sanitize();
        state
    }

    fn sanitize(&mut self) {
        let defaults = AppSettings::default();
        let sanitize = |val: f32, min: f32, max: f32, fallback: f32| {
            if val.is_finite() {
                val.clamp(min, max)
            } else {
                fallback
            }
        };
        self.settings.zoom_sensitivity = sanitize(
            self.settings.zoom_sensitivity,
            0.25,
            3.0,
            defaults.zoom_sensitivity,
        );
        self.settings.vertical_width_pct = sanitize(
            self.settings.vertical_width_pct,
            40.0,
            100.0,
            defaults.vertical_width_pct,
        );
        self.settings.vertical_page_gap = sanitize(
            self.settings.vertical_page_gap,
            0.0,
            24.0,
            defaults.vertical_page_gap,
        );
        self.settings.epub_font_size = sanitize(
            self.settings.epub_font_size,
            12.0,
            36.0,
            defaults.epub_font_size,
        );
        self.settings.epub_line_height = sanitize(
            self.settings.epub_line_height,
            1.2,
            2.2,
            defaults.epub_line_height,
        );
        self.settings.epub_max_width = sanitize(
            self.settings.epub_max_width,
            800.0,
            1500.0,
            defaults.epub_max_width,
        );
    }

    /// Atomically writes `komaz_state.json`, creating the `config/` directory if needed.
    pub fn save(&self) {
        self.save_to_path(&Self::path());
    }

    fn save_to_path(&self, path: &Path) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("komaz_state.json");
        let tmp = path.with_file_name(format!("{file_name}.{}.tmp", std::process::id()));

        let write_ok = fs::File::create(&tmp)
            .and_then(|mut file| {
                file.write_all(json.as_bytes())?;
                file.sync_all()
            })
            .is_ok();

        if !write_ok {
            let _ = fs::remove_file(&tmp);
            return;
        }

        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn parse_field<T: DeserializeOwned>(obj: &Map<String, Value>, key: &str, default: T) -> T {
    obj.get(key)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(default)
}

fn parse_settings_from_object(obj: &Map<String, Value>) -> AppSettings {
    let AppSettings {
        zoom_sensitivity,
        pan_mode,
        page_nav_mode,
        always_show_slider,
        resume_mode,
        vertical_width_pct,
        vertical_page_gap,
        epub_theme,
        epub_font,
        epub_columns,
        epub_font_size,
        epub_line_height,
        epub_max_width,
    } = AppSettings::default();

    AppSettings {
        zoom_sensitivity: parse_field(obj, "zoom_sensitivity", zoom_sensitivity),
        pan_mode: parse_field(obj, "pan_mode", pan_mode),
        page_nav_mode: parse_field(obj, "page_nav_mode", page_nav_mode),
        always_show_slider: parse_field(obj, "always_show_slider", always_show_slider),
        resume_mode: parse_field(obj, "resume_mode", resume_mode),
        vertical_width_pct: parse_field(obj, "vertical_width_pct", vertical_width_pct),
        vertical_page_gap: parse_field(obj, "vertical_page_gap", vertical_page_gap),
        epub_theme: parse_field(obj, "epub_theme", epub_theme),
        epub_font: parse_field(obj, "epub_font", epub_font),
        epub_columns: parse_field(obj, "epub_columns", epub_columns),
        epub_font_size: parse_field(obj, "epub_font_size", epub_font_size),
        epub_line_height: parse_field(obj, "epub_line_height", epub_line_height),
        epub_max_width: parse_field(obj, "epub_max_width", epub_max_width),
    }
}

fn parse_state_from_value(value: &Value) -> AppState {
    let Some(obj) = value.as_object() else {
        return AppState::default();
    };

    let AppState {
        settings: default_settings,
        last_file,
        last_page,
        last_epub_block,
        last_epub_label,
    } = AppState::default();

    let settings = obj
        .get("settings")
        .and_then(Value::as_object)
        .map(parse_settings_from_object)
        .unwrap_or(default_settings);

    AppState {
        settings,
        last_file: parse_field(obj, "last_file", last_file),
        last_page: parse_field(obj, "last_page", last_page),
        last_epub_block: parse_field(obj, "last_epub_block", last_epub_block),
        last_epub_label: parse_field(obj, "last_epub_label", last_epub_label),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_enum_and_field_types_preserve_other_settings() {
        let raw = r#"{
            "settings": {
                "zoom_sensitivity": "not_a_number",
                "pan_mode": "Drag",
                "always_show_slider": true,
                "vertical_width_pct": 15.0,
                "vertical_page_gap": 12.0,
                "epub_theme": "Solarized",
                "epub_font": "Serif",
                "epub_font_size": 99.0
            },
            "last_page": 42,
            "last_epub_block": -1,
            "last_epub_label": "Ch. 3"
        }"#;

        let state = AppState::from_json(raw);
        let defaults = AppSettings::default();
        assert_eq!(state.settings.zoom_sensitivity, defaults.zoom_sensitivity);
        assert_eq!(state.settings.pan_mode, PanMode::Drag);
        assert!(state.settings.always_show_slider);
        assert_eq!(state.settings.vertical_width_pct, 40.0);
        assert_eq!(state.settings.vertical_page_gap, 12.0);
        assert_eq!(state.settings.epub_theme, defaults.epub_theme);
        assert_eq!(state.settings.epub_font, EpubFont::Serif);
        assert_eq!(state.settings.epub_font_size, 36.0);
        assert_eq!(state.last_page, 42);
        assert_eq!(state.last_epub_block, 0);
        assert_eq!(state.last_epub_label.as_deref(), Some("Ch. 3"));
    }

    #[test]
    fn invalid_json_falls_back_to_default() {
        let state = AppState::from_json("{ truncated");
        assert_eq!(state.settings.epub_theme, AppSettings::default().epub_theme);
        assert_eq!(state.last_page, 0);
    }

    #[test]
    fn atomic_save_overwrites_cleanly_without_leaving_tmp() {
        let dir = std::env::temp_dir().join(format!("komaz_state_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("komaz_state.json");

        let mut first = AppState::default();
        first.settings.epub_theme = ReaderTheme::Sepia;
        first.save_to_path(&path);

        let mut second = AppState::default();
        second.settings.epub_theme = ReaderTheme::Light;
        second.settings.epub_font = EpubFont::Serif;
        second.save_to_path(&path);

        let loaded = AppState::load_from_path(&path);
        assert_eq!(loaded.settings.epub_theme, ReaderTheme::Light);
        assert_eq!(loaded.settings.epub_font, EpubFont::Serif);

        let entries: Vec<String> = fs::read_dir(&dir)
            .expect("test dir should exist")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(entries, vec!["komaz_state.json"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
