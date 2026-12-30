mod comic_info;
mod rar;
mod sevenz;
mod stream;
mod zip;

pub use comic_info::ComicInfo;

use crate::decode::{self, DecodedPage, TargetSize};
use crate::pdf::PdfDocument;
use fast_image_resize::Resizer;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

pub(super) const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const RAW_CACHE_BUDGET: usize = 256 * 1024 * 1024;
pub(super) const MAX_READER_POOL: usize = 8;

enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Pdf,
}

/// Bounded compressed-byte cache that evicts pages furthest from `focus`.
pub(super) struct RawByteCache {
    entries: HashMap<usize, Arc<Vec<u8>>>,
    total_bytes: usize,
    budget: usize,
}

impl RawByteCache {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            budget,
        }
    }

    pub(super) fn get(&self, index: usize) -> Option<Arc<Vec<u8>>> {
        self.entries.get(&index).cloned()
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        self.entries.contains_key(&index)
    }

    pub(super) fn insert(
        &mut self,
        index: usize,
        bytes: Arc<Vec<u8>>,
        focus: usize,
        is_pinned: impl Fn(usize) -> bool,
    ) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if let Some(old) = self.entries.insert(index, bytes) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.evict_over_budget(index, focus, is_pinned);
    }

    fn evict_over_budget(
        &mut self,
        just_inserted: usize,
        focus: usize,
        is_pinned: impl Fn(usize) -> bool,
    ) {
        while self.total_bytes > self.budget && self.entries.len() > 1 {
            let victim = self
                .entries
                .keys()
                .copied()
                .filter(|&k| k != just_inserted && k != focus && !is_pinned(k))
                .max_by_key(|&k| k.abs_diff(focus));
            let Some(victim) = victim else {
                break;
            };
            if let Some(old) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
    }
}

pub(super) enum ArchiveBackend {
    ZipParallel(Box<zip::ZipParallel>),
    SevenZParallel(Box<sevenz::SevenZParallel>),
    SevenZCached { pages: Vec<Arc<Vec<u8>>> },
    Streamed(stream::StreamHandle),
    Pdf(Box<PdfDocument>),
}

pub struct ComicArchive {
    pub(super) backend: ArchiveBackend,
    pub(super) comic_info: Option<ComicInfo>,
}

impl ComicArchive {
    pub fn open(path: &Path) -> Result<Self, String> {
        match detect_format(path)? {
            ArchiveFormat::Zip => zip::open_zip(path),
            ArchiveFormat::SevenZ => sevenz::open_7z(path),
            ArchiveFormat::Rar => rar::open_rar(path),
            ArchiveFormat::Pdf => Ok(Self {
                backend: ArchiveBackend::Pdf(Box::new(PdfDocument::open(path)?)),
                comic_info: None,
            }),
        }
    }

    pub fn page_count(&self) -> usize {
        match &self.backend {
            ArchiveBackend::ZipParallel(z) => z.zip_indices.len(),
            ArchiveBackend::SevenZParallel(s) => s.names.len(),
            ArchiveBackend::SevenZCached { pages } => pages.len(),
            ArchiveBackend::Streamed(h) => h.shared.page_count,
            ArchiveBackend::Pdf(pdf) => pdf.page_count(),
        }
    }

    pub fn comic_info(&self) -> Option<&ComicInfo> {
        self.comic_info.as_ref()
    }

    /// Returns pre-known page dimensions when available without decoding (e.g. PDFs).
    pub fn page_dimensions(&self) -> Option<Vec<[u32; 2]>> {
        match &self.backend {
            ArchiveBackend::Pdf(pdf) => Some(pdf.page_dimensions()),
            _ => None,
        }
    }

    /// Updates the reader's current focus page for cache eviction and solid-stream lookahead.
    pub fn set_focus(&self, page: usize) {
        match &self.backend {
            ArchiveBackend::ZipParallel(z) => {
                *z.focus.lock().unwrap_or_else(|e| e.into_inner()) = page;
            }
            ArchiveBackend::SevenZParallel(s) => {
                *s.focus.lock().unwrap_or_else(|e| e.into_inner()) = page;
            }
            ArchiveBackend::SevenZCached { .. } | ArchiveBackend::Pdf(_) => {}
            ArchiveBackend::Streamed(h) => h.shared.set_focus(page),
        }
    }

    /// Wakes workers waiting on a streamed archive so stale jobs can cancel promptly.
    pub fn wake_waiters(&self) {
        if let ArchiveBackend::Streamed(h) = &self.backend {
            h.shared.wake_waiters();
        }
    }

    /// Immediately stops any background streamer thread and unblocks waiting workers.
    pub fn cancel(&self) {
        if let ArchiveBackend::Streamed(h) = &self.backend {
            h.shared.close();
        }
    }

    /// Renders or decodes page `index` directly at `target`.
    /// Returns `Ok(None)` if cancelled mid-work.
    pub fn render_page(
        &self,
        index: usize,
        target: TargetSize,
        resizer: &mut Resizer,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<DecodedPage>, String> {
        if is_cancelled() {
            return Ok(None);
        }

        if let ArchiveBackend::Pdf(pdf) = &self.backend {
            return pdf.render_page(index, target).map(Some);
        }

        let Some(bytes) = self.read_page_bytes(index, is_cancelled)? else {
            return Ok(None);
        };
        if is_cancelled() {
            return Ok(None);
        }
        decode::decode_and_downscale(&bytes, target, resizer).map(Some)
    }

    fn read_page_bytes(
        &self,
        index: usize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        if is_cancelled() {
            return Ok(None);
        }

        match &self.backend {
            ArchiveBackend::SevenZCached { pages } => pages
                .get(index)
                .cloned()
                .map(Some)
                .ok_or_else(|| format!("Page index {index} out of bounds")),
            ArchiveBackend::ZipParallel(z) => zip::read_zip_parallel(z, index, is_cancelled),
            ArchiveBackend::SevenZParallel(s) => sevenz::read_7z_parallel(s, index, is_cancelled),
            ArchiveBackend::Streamed(h) => h.shared.read_page(index, is_cancelled),
            ArchiveBackend::Pdf(_) => Err("PDF pages must be rendered via render_page".into()),
        }
    }
}

pub(super) fn build_ordinal_map(
    total_entries: usize,
    sorted_entries: &[(usize, String)],
) -> Vec<Option<usize>> {
    let mut map = vec![None; total_entries];
    for (page_idx, (ord, _)) in sorted_entries.iter().enumerate() {
        if let Some(slot) = map.get_mut(*ord) {
            *slot = Some(page_idx);
        }
    }
    map
}

fn detect_format(path: &Path) -> Result<ArchiveFormat, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
    let mut magic = [0u8; 8];
    let n = file.read(&mut magic).unwrap_or(0);
    let head = &magic[..n];

    if head.starts_with(b"PK\x03\x04") {
        return Ok(ArchiveFormat::Zip);
    }
    if head.starts_with(b"%PDF-") {
        return Ok(ArchiveFormat::Pdf);
    }
    if head.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Ok(ArchiveFormat::SevenZ);
    }
    if head.starts_with(b"Rar!\x1A\x07\x00") || head.starts_with(b"Rar!\x1A\x07\x01\x00") {
        return Ok(ArchiveFormat::Rar);
    }

    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("cbz" | "zip") => Ok(ArchiveFormat::Zip),
        Some("cb7" | "7z") => Ok(ArchiveFormat::SevenZ),
        Some("cbr" | "rar") => Ok(ArchiveFormat::Rar),
        Some("pdf") => Ok(ArchiveFormat::Pdf),
        _ => Err("Unsupported archive format.".into()),
    }
}

pub(super) fn is_ignored_path(name: &str) -> bool {
    name.starts_with("__MACOSX/") || name.starts_with("__MACOSX\\")
}

pub(super) fn is_supported_image(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinal_map_preserves_duplicate_filenames() {
        let mut entries = vec![
            (0usize, "01.jpg".to_string()),
            (2usize, "01.jpg".to_string()),
            (3usize, "02.jpg".to_string()),
        ];
        entries.sort_by(|a, b| natord::compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));

        let map = build_ordinal_map(4, &entries);
        assert_eq!(map, vec![Some(0), None, Some(1), Some(2)]);
    }
}
