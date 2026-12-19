use crate::decode::MAX_TEX_DIM;
use std::collections::HashMap;

/// Bounded display-resolution VRAM cache with distance-based eviction.
/// At 1080p–1440p (~3.5–6 MiB per page), 32 pages use ~110–190 MiB VRAM;
/// the 256 MiB ceiling also caps memory on 4K monitors or zoomed-in pages.
pub const VRAM_CACHE_MAX_PAGES: usize = 32;
pub const VRAM_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const REDECODE_TOLERANCE_PX: u32 = 32;

pub struct CachedPage {
    pub texture: egui::TextureHandle,
    pub target_h: u32,
    pub src_height: u32,
    pub vram_bytes: usize,
}

pub struct PageCache {
    entries: HashMap<usize, CachedPage>,
    total_bytes: usize,
    max_pages: usize,
    max_bytes: usize,
}

impl PageCache {
    pub fn new(max_pages: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_pages,
            max_bytes,
        }
    }

    pub fn get(&self, index: usize) -> Option<&CachedPage> {
        self.entries.get(&index)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub fn insert(&mut self, index: usize, page: CachedPage, focus: usize, protected: &[usize]) {
        self.total_bytes = self.total_bytes.saturating_add(page.vram_bytes);
        if let Some(old) = self.entries.insert(index, page) {
            self.total_bytes = self.total_bytes.saturating_sub(old.vram_bytes);
        }
        self.evict(focus, protected);
    }

    /// Drops cached textures furthest from `focus` (evicting behind before ahead on ties)
    /// until both page-count and VRAM-byte ceilings are satisfied.
    pub fn evict(&mut self, focus: usize, protected: &[usize]) {
        while self.entries.len() > self.max_pages || self.total_bytes > self.max_bytes {
            let victim = self
                .entries
                .keys()
                .copied()
                .filter(|idx| !protected.contains(idx))
                .max_by_key(|&idx| (idx.abs_diff(focus), idx < focus));
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.vram_bytes);
            }
        }
    }
}

pub struct PendingUpload {
    pub target_h: u32,
    pub src_height: u32,
    pub image: egui::ColorImage,
}

pub fn needs_redecode_dims(cached_h: u32, src_height: u32, desired_h: u32) -> bool {
    let max_h = src_height.min(MAX_TEX_DIM);
    let effective_cached = cached_h.min(max_h);
    let effective_desired = desired_h.min(max_h);
    effective_cached.abs_diff(effective_desired) > REDECODE_TOLERANCE_PX
}
