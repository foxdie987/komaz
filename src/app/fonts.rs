use std::path::PathBuf;

pub(super) fn install_system_fallback_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    #[cfg(target_os = "windows")]
    let (primary_paths, cjk_paths): (Vec<(&str, PathBuf)>, Vec<PathBuf>) = {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = windir.join("Fonts");
        (
            vec![
                ("sys_segoe_ui", dir.join("segoeui.ttf")),
                ("sys_segoe_sym", dir.join("seguisym.ttf")),
            ],
            vec![
                dir.join("YuGothR.ttc"),
                dir.join("meiryo.ttc"),
                dir.join("msyh.ttc"),
            ],
        )
    };

    #[cfg(target_os = "macos")]
    let (primary_paths, cjk_paths): (Vec<(&str, PathBuf)>, Vec<PathBuf>) = (
        vec![
            (
                "sys_sans",
                PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
            ),
            (
                "sys_sym",
                PathBuf::from("/System/Library/Fonts/Apple Symbols.ttf"),
            ),
        ],
        vec![PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc")],
    );

    #[cfg(all(unix, not(target_os = "macos")))]
    let (primary_paths, cjk_paths): (Vec<(&str, PathBuf)>, Vec<PathBuf>) = (
        vec![
            (
                "sys_dejavu",
                PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
            ),
            (
                "sys_noto_sym",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf"),
            ),
            (
                "sys_noto_sym2",
                PathBuf::from("/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf"),
            ),
        ],
        vec![PathBuf::from(
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        )],
    );

    let mut added = false;
    let mut register = |name: &str, bytes: Vec<u8>| {
        fonts
            .font_data
            .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push(name.to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push(name.to_owned());
        added = true;
    };

    for (name, path) in primary_paths {
        if let Ok(bytes) = std::fs::read(&path) {
            register(name, bytes);
        }
    }

    for path in cjk_paths {
        if let Ok(bytes) = std::fs::read(&path) {
            register("sys_cjk", bytes);
            break;
        }
    }

    if added {
        ctx.set_fonts(fonts);
    }
}
