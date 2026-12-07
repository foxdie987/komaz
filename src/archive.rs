use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

pub struct CbzArchive {
    archive: ZipArchive<File>,
    page_names: Vec<String>,
}

impl CbzArchive {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut archive =
            ZipArchive::new(file).map_err(|e| format!("Failed to read CBZ archive: {e}"))?;

        let mut page_names = Vec::new();
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed to inspect archive entry {i}: {e}"))?;

            let name = entry
                .name()
                .map_err(|e| format!("Invalid filename in archive entry {i}: {e}"))?
                .into_owned();
            if !entry.is_dir() && !name.starts_with("__MACOSX/") && is_supported_image(&name) {
                page_names.push(name);
            }
        }

        if page_names.is_empty() {
            return Err("No supported images found in this CBZ.".into());
        }

        page_names.sort_by(|a, b| natord::compare(a, b));
        Ok(Self { archive, page_names })
    }

    pub fn page_count(&self) -> usize {
        self.page_names.len()
    }

    pub fn load_page(&mut self, index: usize) -> Result<egui::ColorImage, String> {
        let name = self
            .page_names
            .get(index)
            .ok_or_else(|| format!("Page index {index} out of bounds"))?;

        let mut entry = self
            .archive
            .by_name(name)
            .map_err(|e| format!("Failed to read '{name}': {e}"))?;

        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| format!("Failed to decompress '{name}': {e}"))?;

        let decoded = image::load_from_memory(&bytes)
            .map_err(|e| format!("Failed to decode '{name}': {e}"))?;
        let rgba = decoded.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];

        Ok(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
    }
}

fn is_supported_image(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp"
    )
}