use crate::state::EpubFont;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

fn epub_serif_name() -> Arc<str> {
    static NAME: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(NAME.get_or_init(|| Arc::from("epub_serif")))
}

pub(super) fn epub_font_family(font: EpubFont) -> egui::FontFamily {
    match font {
        EpubFont::Sans => egui::FontFamily::Proportional,
        EpubFont::Serif => egui::FontFamily::Name(epub_serif_name()),
    }
}

pub(super) fn install_base_fallback_fonts(ctx: &egui::Context) {
    if let Some(fonts) = build_font_definitions(false) {
        ctx.set_fonts(fonts);
    }
}

pub(super) fn ensure_cjk_fallback_font(ctx: &egui::Context, loaded: &mut bool) {
    if *loaded {
        return;
    }
    *loaded = true;
    if let Some(fonts) = build_font_definitions(true) {
        ctx.set_fonts(fonts);
    }
}

pub(super) fn has_cjk_chars(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3000..=0x30FF   // CJK punctuation, Hiragana, Katakana
                | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
                | 0x4E00..=0x9FFF // CJK Unified Ideographs
                | 0xAC00..=0xD7AF // Hangul Syllables
                | 0xF900..=0xFAFF // CJK Compatibility Ideographs
                | 0xFF00..=0xFFEF // Halfwidth & Fullwidth Forms
        )
    })
}

#[cfg(target_os = "windows")]
type FontGroup = (&'static str, Vec<PathBuf>);
#[cfg(target_os = "windows")]
type FontGroups = Vec<FontGroup>;
#[cfg(target_os = "windows")]
type FontPaths = Vec<PathBuf>;

fn build_font_definitions(include_cjk: bool) -> Option<egui::FontDefinitions> {
    let mut fonts = egui::FontDefinitions::default();

    #[cfg(target_os = "windows")]
    let (primary_groups, serif_paths, cjk_paths): (FontGroups, FontPaths, FontPaths) = {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = windir.join("Fonts");
        (
            vec![
                ("sys_segoe_ui", vec![dir.join("segoeui.ttf")]),
                ("sys_segoe_sym", vec![dir.join("seguisym.ttf")]),
            ],
            vec![
                dir.join("georgia.ttf"),
                dir.join("cambria.ttc"),
                dir.join("times.ttf"),
            ],
            vec![
                dir.join("YuGothR.ttc"),
                dir.join("meiryo.ttc"),
                dir.join("msyh.ttc"),
                dir.join("malgun.ttf"),
            ],
        )
    };

    #[cfg(target_os = "macos")]
    let (primary_groups, serif_paths, cjk_paths): (
        Vec<(&str, Vec<PathBuf>)>,
        Vec<PathBuf>,
        Vec<PathBuf>,
    ) = (
        vec![
            (
                "sys_sans",
                vec![
                    PathBuf::from("/System/Library/Fonts/SFNS.ttf"),
                    PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
                ],
            ),
            (
                "sys_sym",
                vec![PathBuf::from("/System/Library/Fonts/Apple Symbols.ttf")],
            ),
        ],
        vec![
            PathBuf::from("/System/Library/Fonts/Supplemental/Georgia.ttf"),
            PathBuf::from("/Library/Fonts/Georgia.ttf"),
            PathBuf::from("/System/Library/Fonts/Supplemental/Times New Roman.ttf"),
        ],
        vec![
            PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"),
            PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"),
            PathBuf::from("/System/Library/Fonts/PingFang.ttc"),
            PathBuf::from("/System/Library/Fonts/STHeiti Light.ttc"),
        ],
    );

    #[cfg(all(unix, not(target_os = "macos")))]
    let (primary_groups, serif_paths, cjk_paths): (
        Vec<(&str, Vec<PathBuf>)>,
        Vec<PathBuf>,
        Vec<PathBuf>,
    ) = (
        vec![
            (
                "sys_dejavu",
                vec![
                    PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
                    PathBuf::from("/usr/share/fonts/TTF/DejaVuSans.ttf"),
                    PathBuf::from("/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf"),
                ],
            ),
            (
                "sys_noto_sym",
                vec![
                    PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf"),
                    PathBuf::from("/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf"),
                    PathBuf::from("/usr/share/fonts/google-noto/NotoSansSymbols2-Regular.ttf"),
                ],
            ),
        ],
        vec![
            PathBuf::from("/usr/share/fonts/truetype/msttcorefonts/Georgia.ttf"),
            PathBuf::from("/usr/share/fonts/truetype/msttcorefonts/georgia.ttf"),
            PathBuf::from("/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf"),
            PathBuf::from("/usr/share/fonts/truetype/liberation2/LiberationSerif-Regular.ttf"),
            PathBuf::from("/usr/share/fonts/truetype/noto/NotoSerif-Regular.ttf"),
            PathBuf::from("/usr/share/fonts/noto/NotoSerif-Regular.ttf"),
            PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf"),
            PathBuf::from("/usr/share/fonts/TTF/DejaVuSerif.ttf"),
            PathBuf::from("/usr/share/fonts/dejavu-serif-fonts/DejaVuSerif.ttf"),
        ],
        vec![
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/google-noto-sans-cjk-ttc/NotoSansCJK-Regular.ttc"),
        ],
    );

    let mut register = |name: &str, bytes: Vec<u8>, include_monospace: bool| {
        fonts
            .font_data
            .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push(name.to_owned());
        if include_monospace {
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push(name.to_owned());
        }
    };

    for (name, candidates) in primary_groups {
        for path in candidates {
            if let Ok(bytes) = std::fs::read(&path) {
                register(name, bytes, true);
                break;
            }
        }
    }

    if include_cjk {
        let mut cjk_added = false;
        for path in cjk_paths {
            if let Ok(bytes) = std::fs::read(&path) {
                register("sys_cjk", bytes, false);
                cjk_added = true;
                break;
            }
        }
        if !cjk_added {
            return None;
        }
    }

    // Build dedicated EPUB serif family (Georgia -> OS serif -> full Proportional fallback chain).
    let mut serif_chain = Vec::new();
    for path in serif_paths {
        if let Ok(bytes) = std::fs::read(&path) {
            fonts.font_data.insert(
                "sys_serif".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );
            serif_chain.push("sys_serif".to_owned());
            break;
        }
    }
    if let Some(prop) = fonts.families.get(&egui::FontFamily::Proportional) {
        serif_chain.extend(prop.iter().cloned());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name(epub_serif_name()), serif_chain);

    Some(fonts)
}
