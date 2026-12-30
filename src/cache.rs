use crate::decode::{MAX_TEX_DIM, TargetSize, target_dims};
use std::collections::HashMap;

/// Bounded display-resolution VRAM cache with distance-based eviction.
/// At 1080p–1440p (~3.5–6 MiB per page), 32 pages use ~110–190 MiB VRAM;
/// the 256 MiB ceiling also caps memory on 4K monitors or zoomed-in pages.
pub const VRAM_CACHE_MAX_PAGES: usize = 32;
pub const VRAM_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const REDECODE_TOLERANCE_PX: u32 = 32;

pub struct CachedPage {
    pub textures: Vec<egui::TextureHandle>,
    pub size: [u32; 2],
    pub target: TargetSize,
    pub src_size: [u32; 2],
    pub vram_bytes: usize,
}

impl CachedPage {
    /// Total logical pixel dimensions of this page (across all vertical tiles).
    pub fn size_vec2(&self) -> egui::Vec2 {
        egui::vec2(self.size[0] as f32, self.size[1] as f32)
    }

    /// Paints the page (single texture or stacked vertical tiles) seamlessly into `rect`.
    pub fn paint(&self, painter: &egui::Painter, rect: egui::Rect) {
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        if self.textures.len() == 1 {
            painter.image(self.textures[0].id(), rect, uv, egui::Color32::WHITE);
            return;
        }
        let total_h = self.size[1].max(1) as f32;
        let mut y_px = 0.0_f32;
        for tex in &self.textures {
            let tile_h_px = tex.size_vec2().y;
            let top = rect.top() + (y_px / total_h) * rect.height();
            let bottom = rect.top() + ((y_px + tile_h_px) / total_h) * rect.height();
            let tile_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left(), top),
                egui::pos2(rect.right(), bottom),
            );
            painter.image(tex.id(), tile_rect, uv, egui::Color32::WHITE);
            y_px += tile_h_px;
        }
    }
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
    pub target: TargetSize,
    pub src_size: [u32; 2],
    pub images: Vec<egui::ColorImage>,
}

pub fn needs_redecode_dims(cached: TargetSize, src_size: [u32; 2], desired: TargetSize) -> bool {
    match (cached, desired) {
        (TargetSize::FitHeight(cached_h), TargetSize::FitHeight(desired_h)) => {
            let max_h = src_size[1].min(MAX_TEX_DIM);
            let effective_cached = cached_h.min(max_h);
            let effective_desired = desired_h.min(max_h);
            effective_cached.abs_diff(effective_desired) > REDECODE_TOLERANCE_PX
        }
        (TargetSize::FitWidth(cached_w), TargetSize::FitWidth(desired_w)) => {
            let max_w = src_size[0].min(MAX_TEX_DIM);
            let effective_cached = cached_w.min(max_w);
            let effective_desired = desired_w.min(max_w);
            effective_cached.abs_diff(effective_desired) > REDECODE_TOLERANCE_PX
        }
        _ => {
            let (cw, ch) = target_dims(src_size[0], src_size[1], cached);
            let (dw, dh) = target_dims(src_size[0], src_size[1], desired);
            cw.abs_diff(dw) > REDECODE_TOLERANCE_PX || ch.abs_diff(dh) > REDECODE_TOLERANCE_PX
        }
    }
}

/// Measures how far `have` is from `desired` for a page of `src_size` (smaller is closer).
pub fn resolution_distance(have: TargetSize, desired: TargetSize, src_size: [u32; 2]) -> u32 {
    match (have, desired) {
        (TargetSize::FitHeight(a), TargetSize::FitHeight(b)) => a.abs_diff(b),
        (TargetSize::FitWidth(a), TargetSize::FitWidth(b)) => a.abs_diff(b),
        _ => {
            let (hw, hh) = target_dims(src_size[0], src_size[1], have);
            let (dw, dh) = target_dims(src_size[0], src_size[1], desired);
            hw.abs_diff(dw).max(hh.abs_diff(dh))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_redecode_respects_tolerance_and_native_ceiling() {
        let src = [1000, 1500];
        // Within tolerance: no re-decode.
        assert!(!needs_redecode_dims(
            TargetSize::FitHeight(1000),
            src,
            TargetSize::FitHeight(1020),
        ));
        // Beyond tolerance: re-decode.
        assert!(needs_redecode_dims(
            TargetSize::FitHeight(1000),
            src,
            TargetSize::FitHeight(1200),
        ));
        // Both exceed native source height: no re-decode.
        assert!(!needs_redecode_dims(
            TargetSize::FitHeight(1600),
            src,
            TargetSize::FitHeight(2400),
        ));
        // Width-fit tolerance & native ceiling.
        assert!(!needs_redecode_dims(
            TargetSize::FitWidth(1200),
            src,
            TargetSize::FitWidth(1800),
        ));
        assert!(needs_redecode_dims(
            TargetSize::FitWidth(600),
            src,
            TargetSize::FitWidth(900),
        ));
    }

    #[test]
    fn cross_mode_redecode_and_distance_compare_decoded_dims() {
        // Tall webtoon strip: FitHeight(1080) produced a tiny 72x1080 image,
        // while FitWidth(800) wants 800x12000 -> must re-decode and prefer FitWidth.
        let strip = [800, 12_000];
        assert!(needs_redecode_dims(
            TargetSize::FitHeight(1080),
            strip,
            TargetSize::FitWidth(800),
        ));
        assert!(
            resolution_distance(
                TargetSize::FitWidth(800),
                TargetSize::FitWidth(800),
                strip,
            ) < resolution_distance(
                TargetSize::FitHeight(1080),
                TargetSize::FitWidth(800),
                strip,
            )
        );

        // Small page already at full native resolution in both modes: no re-decode needed.
        let small = [600, 900];
        assert!(!needs_redecode_dims(
            TargetSize::FitHeight(1080),
            small,
            TargetSize::FitWidth(800),
        ));
    }
}
