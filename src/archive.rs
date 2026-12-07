use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;

struct PageEntry {
    zip_index: usize,
    name: String,
}

pub struct CbzArchive {
    archive: ZipArchive<File>,
    pages: Vec<PageEntry>,
}

impl CbzArchive {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut archive =
            ZipArchive::new(file).map_err(|e| format!("Failed to read CBZ archive: {e}"))?;

        let mut pages = Vec::new();
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed to inspect archive entry {i}: {e}"))?;

            let name = entry.name().map_or_else(
                |_| String::from_utf8_lossy(entry.name_raw()).into_owned(),
                |n| n.into_owned(),
            );

            if !entry.is_dir()
                && !name.starts_with("__MACOSX/")
                && !name.starts_with("__MACOSX\\")
                && is_supported_image(&name)
            {
                pages.push(PageEntry { zip_index: i, name });
            }
        }

        if pages.is_empty() {
            return Err("No supported images found in this CBZ.".into());
        }

        pages.sort_by(|a, b| natord::compare(&a.name, &b.name));
        Ok(Self { archive, pages })
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn load_page(&mut self, index: usize) -> Result<egui::ColorImage, String> {
        let page = self
            .pages
            .get(index)
            .ok_or_else(|| format!("Page index {index} out of bounds"))?;

        let mut entry = self
            .archive
            .by_index(page.zip_index)
            .map_err(|e| format!("Failed to read '{}': {e}", page.name))?;

        let capacity = entry.size().min(MAX_PREALLOC_BYTES) as usize;
        let mut bytes = Vec::with_capacity(capacity);
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| format!("Failed to decompress '{}': {e}", page.name))?;

        let decoded = image::load_from_memory(&bytes)
            .map_err(|e| format!("Failed to decode '{}': {e}", page.name))?;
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