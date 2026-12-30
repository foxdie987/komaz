mod canvas;
mod dialogs;
mod epub_view;
mod fonts;
mod hud;

use crate::cache::{
    CachedPage, PageCache, PendingUpload, REDECODE_TOLERANCE_PX, VRAM_CACHE_MAX_BYTES,
    VRAM_CACHE_MAX_PAGES, needs_redecode_dims,
};
use crate::decode::MAX_TEX_DIM;
use crate::epub::{EpubBlock, EpubBook};
use crate::hotkeys::{self, Action};
use crate::loader::{EpubImageJob, PageJob, PageLoader, WorkerEvent};
use crate::state::{AppSettings, AppState, EpubColumns, ResumeMode};
use epub_view::EpubPageLayout;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Prefetch window around `current_page` (aligned with `archive.rs` stream lookahead).
const PREFETCH_BEHIND: usize = 4;
const PREFETCH_AHEAD_BASE: usize = 6;
const PREFETCH_AHEAD_MAX: usize = 12;
const RAPID_NAV_WINDOW: Duration = Duration::from_millis(800);
const MAX_UPLOADS_PER_FRAME: usize = 2;
const EPUB_CACHE_MAX_IMAGES: usize = 32;
const EPUB_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const EPUB_PREFETCH_NEXT_IMAGES: usize = 4;
const EPUB_PREFETCH_PREV_IMAGES: usize = 2;

const MIN_TARGET_H: u32 = 256;
const ZOOM_SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpreadMode {
    Single,
    Double,
}

pub(super) enum EpubImageState {
    Ready {
        texture: egui::TextureHandle,
        vram_bytes: usize,
        last_used: u64,
    },
    Failed {
        message: String,
        last_used: u64,
    },
}

impl EpubImageState {
    fn vram_bytes(&self) -> usize {
        match self {
            Self::Ready { vram_bytes, .. } => *vram_bytes,
            Self::Failed { .. } => 0,
        }
    }

    fn last_used(&self) -> u64 {
        match self {
            Self::Ready { last_used, .. } | Self::Failed { last_used, .. } => *last_used,
        }
    }

    fn touch(&mut self, tick: u64) {
        match self {
            Self::Ready { last_used, .. } | Self::Failed { last_used, .. } => *last_used = tick,
        }
    }
}

#[derive(Clone)]
pub(super) struct ResumeTarget {
    pub path: PathBuf,
    pub page: usize,
    pub epub_block: usize,
    pub epub_label: Option<String>,
}

pub struct CbzApp {
    loader: PageLoader,
    generation: u64,
    current_file: Option<PathBuf>,
    total_pages: usize,
    current_page: usize,
    spread_mode: SpreadMode,
    rtl_mode: bool,
    show_hud: bool,
    show_about: bool,
    settings: AppSettings,
    show_settings: bool,
    dragging_slider: bool,
    zoom: f32,
    pan: egui::Vec2,
    viewport_height_px: u32,
    zoom_dirty_since: Option<Instant>,
    nav_times: VecDeque<Instant>,
    fullscreen_fallback: bool,
    status_msg: Option<String>,
    textures: PageCache,
    pending_uploads: HashMap<usize, PendingUpload>,
    page_errors: HashMap<usize, String>,
    pending_resume_page: Option<usize>,
    pending_resume_block: Option<usize>,
    resume_target: Option<ResumeTarget>,
    epub_book: Option<Arc<EpubBook>>,
    epub_textures: HashMap<String, EpubImageState>,
    epub_textures_bytes: usize,
    epub_textures_rev: u64,
    epub_lru_tick: u64,
    pending_epub_uploads: HashMap<String, egui::ColorImage>,
    show_toc: bool,
    toc_scroll_to_current: bool,
    epub_scroll_to_top: bool,
    epub_spread: usize,
    epub_current_block: usize,
    pending_epub_block: Option<usize>,
    epub_pending_scroll_y: Option<f32>,
    epub_jump_to_last_spread: bool,
    epub_narrow_fallback: bool,
    epub_pending_spread_delta: isize,
    epub_layout_cache: Option<EpubPageLayout>,
    logo_texture: Option<egui::TextureHandle>,
    cjk_fonts_loaded: bool,
}

impl CbzApp {
    pub fn new(ctx: egui::Context, initial_file: Option<PathBuf>) -> Self {
        fonts::install_base_fallback_fonts(&ctx);
        let logo_texture = load_logo_texture(&ctx);
        let state = AppState::load();
        let resume_mode = state.settings.resume_mode;
        let resume_target = state.last_file.map(|path| ResumeTarget {
            path,
            page: state.last_page,
            epub_block: state.last_epub_block,
            epub_label: state.last_epub_label,
        });

        let mut cjk_fonts_loaded = false;
        let startup_needs_cjk = initial_file
            .as_ref()
            .is_some_and(|p| fonts::has_cjk_chars(&p.to_string_lossy()))
            || resume_target
                .as_ref()
                .is_some_and(|t| fonts::has_cjk_chars(&t.path.to_string_lossy()));
        if startup_needs_cjk {
            fonts::ensure_cjk_fallback_font(&ctx, &mut cjk_fonts_loaded);
        }

        let loader = PageLoader::spawn(ctx);
        let mut app = Self {
            loader,
            logo_texture,
            cjk_fonts_loaded,
            generation: 0,
            current_file: None,
            total_pages: 0,
            current_page: 0,
            pending_resume_page: None,
            pending_resume_block: None,
            resume_target: None,
            spread_mode: SpreadMode::Single,
            rtl_mode: false,
            show_hud: true,
            settings: state.settings,
            show_settings: false,
            dragging_slider: false,
            show_about: false,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            viewport_height_px: 0,
            zoom_dirty_since: None,
            nav_times: VecDeque::new(),
            fullscreen_fallback: false,
            status_msg: None,
            textures: PageCache::new(VRAM_CACHE_MAX_PAGES, VRAM_CACHE_MAX_BYTES),
            pending_uploads: HashMap::new(),
            page_errors: HashMap::new(),
            epub_book: None,
            epub_textures: HashMap::new(),
            epub_textures_bytes: 0,
            epub_textures_rev: 0,
            epub_lru_tick: 0,
            pending_epub_uploads: HashMap::new(),
            show_toc: false,
            toc_scroll_to_current: false,
            epub_scroll_to_top: false,
            epub_spread: 0,
            epub_current_block: 0,
            pending_epub_block: None,
            epub_pending_scroll_y: None,
            epub_jump_to_last_spread: false,
            epub_narrow_fallback: false,
            epub_pending_spread_delta: 0,
            epub_layout_cache: None,
        };

        if let Some(path) = initial_file {
            app.open_file(path);
        } else if let Some(target) = resume_target {
            match resume_mode {
                ResumeMode::Auto => {
                    app.open_file_at(target.path, target.page, target.epub_block);
                }
                ResumeMode::Prompt => app.resume_target = Some(target),
                ResumeMode::Off => {}
            }
        }
        app
    }

    fn open_file(&mut self, path: PathBuf) {
        self.open_file_at(path, 0, 0);
    }

    pub(super) fn open_file_at(&mut self, path: PathBuf, start_page: usize, start_block: usize) {
        self.generation = self.generation.wrapping_add(1);
        self.textures.clear();
        self.pending_uploads.clear();
        self.page_errors.clear();
        self.current_file = None;
        self.total_pages = 0;
        self.current_page = 0;
        self.clear_view_transform();
        self.pending_resume_page = Some(start_page);
        self.pending_resume_block = Some(start_block);
        self.status_msg = Some(format!("Loading {}...", path.display()));
        self.loader.open(self.generation, path);
        self.epub_book = None;
        self.clear_epub_image_cache();
        self.show_toc = false;
        self.toc_scroll_to_current = false;
        self.nav_times.clear();
        self.reset_epub_layout();
        self.epub_scroll_to_top = false;
    }

    fn clear_epub_image_cache(&mut self) {
        self.epub_textures.clear();
        self.epub_textures_bytes = 0;
        self.epub_textures_rev = self.epub_textures_rev.wrapping_add(1);
        self.epub_lru_tick = 0;
        self.pending_epub_uploads.clear();
    }

    fn pick_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter(
                "Comics, PDF & EPUB",
                &["cbz", "zip", "cb7", "7z", "cbr", "rar", "pdf", "epub"],
            )
            .pick_file()
        {
            self.open_file(path);
        }
    }

    fn visible_pages(&self) -> Vec<usize> {
        if self.total_pages == 0 {
            return Vec::new();
        }
        let mut pages = vec![self.current_page];
        if self.spread_mode == SpreadMode::Double && self.current_page + 1 < self.total_pages {
            pages.push(self.current_page + 1);
        }
        pages
    }

    fn toggle_spread_mode(&mut self) {
        self.spread_mode = match self.spread_mode {
            SpreadMode::Single => SpreadMode::Double,
            SpreadMode::Double => SpreadMode::Single,
        };
        self.current_page = self.normalize_page(self.current_page);
        self.clear_view_transform();
        self.sync_cache();
    }

    fn is_epub_mode(&self) -> bool {
        self.epub_book.is_some()
    }

    fn is_epub_two_col(&self) -> bool {
        self.is_epub_mode()
            && self.settings.epub_columns == EpubColumns::Double
            && !self.epub_narrow_fallback
    }

    fn reset_epub_layout(&mut self) {
        self.epub_spread = 0;
        self.epub_current_block = 0;
        self.pending_epub_block = None;
        self.epub_pending_scroll_y = None;
        self.epub_jump_to_last_spread = false;
        self.epub_pending_spread_delta = 0;
        self.epub_layout_cache = None;
        self.epub_scroll_to_top = true;
    }

    pub(super) fn relayout_epub_anchored(&mut self) {
        if !self.is_epub_mode() {
            return;
        }
        let anchor = self.epub_anchor_block();
        self.epub_spread = 0;
        self.epub_jump_to_last_spread = false;
        self.epub_pending_spread_delta = 0;
        self.epub_layout_cache = None;
        self.epub_pending_scroll_y = None;
        self.epub_current_block = anchor;
        if anchor > 0 {
            self.pending_epub_block = Some(anchor);
            self.epub_scroll_to_top = false;
        } else {
            self.pending_epub_block = None;
            self.epub_scroll_to_top = true;
        }
    }

    pub(super) fn adjust_epub_font_size(&mut self, delta: f32) {
        let next = (self.settings.epub_font_size + delta).clamp(12.0, 36.0);
        if (next - self.settings.epub_font_size).abs() > f32::EPSILON {
            self.settings.epub_font_size = next;
            self.relayout_epub_anchored();
            self.save_state();
        }
    }

    fn toggle_epub_columns(&mut self) {
        self.settings.epub_columns = self.settings.epub_columns.toggle();
        self.relayout_epub_anchored();
        self.save_state();
    }

    fn close_dialogs(&mut self) {
        let was_settings = self.show_settings;
        self.show_about = false;
        self.show_settings = false;
        if was_settings {
            self.save_state();
        }
    }

    pub(super) fn toggle_settings(&mut self, ctx: &egui::Context) {
        let was_settings = self.show_settings;
        self.show_settings = !self.show_settings;
        if self.show_settings {
            self.show_about = false;
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        } else if was_settings {
            self.save_state();
        }
    }

    pub(super) fn toggle_about(&mut self, ctx: &egui::Context) {
        let was_settings = self.show_settings;
        self.show_about = !self.show_about;
        if self.show_about {
            self.show_settings = false;
            if was_settings {
                self.save_state();
            }
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        }
    }

    fn step_size(&self) -> usize {
        if self.is_epub_mode() {
            return 1;
        }
        match self.spread_mode {
            SpreadMode::Single => 1,
            SpreadMode::Double => 2,
        }
    }

    fn normalize_page(&self, page: usize) -> usize {
        if self.total_pages == 0 {
            return 0;
        }
        let clamped = page.min(self.total_pages - 1);
        if self.is_epub_mode() {
            return clamped;
        }
        match self.spread_mode {
            SpreadMode::Single => clamped,
            SpreadMode::Double => (clamped / 2) * 2,
        }
    }

    fn go_to_epub_chapter(&mut self, chapter: usize, jump_to_end: bool) {
        if self.total_pages == 0 {
            return;
        }
        let target = chapter.min(self.total_pages - 1);
        let jump_to_end = jump_to_end && self.is_epub_two_col();
        self.pending_epub_block = None;
        self.epub_pending_scroll_y = None;
        self.epub_pending_spread_delta = 0;
        if target != self.current_page {
            self.current_page = target;
            self.epub_scroll_to_top = true;
            self.epub_spread = 0;
            self.epub_current_block = 0;
            self.epub_jump_to_last_spread = jump_to_end;
            self.epub_layout_cache = None;
            self.sync_epub_images();
            self.save_state();
        } else if jump_to_end {
            self.epub_spread = self.epub_total_spreads().saturating_sub(1);
            self.epub_jump_to_last_spread = self.epub_layout_cache.is_none();
            if self.current_epub_chapter_has_missing_images() {
                self.sync_epub_images();
            }
        } else {
            self.epub_spread = 0;
            self.epub_current_block = 0;
            self.epub_jump_to_last_spread = false;
            self.epub_scroll_to_top = true;
        }
    }

    fn go_to_page(&mut self, page: usize) {
        if self.total_pages == 0 {
            return;
        }
        if self.is_epub_mode() {
            self.go_to_epub_chapter(page, false);
            return;
        }
        let target = self.normalize_page(page);
        if target != self.current_page {
            self.current_page = target;
            self.nav_times.push_back(Instant::now());
            self.clear_view_transform();
            self.sync_cache();
        }
    }

    fn next_page(&mut self) {
        if self.is_epub_two_col() {
            if self.epub_layout_cache.is_none() {
                self.epub_pending_spread_delta = self.epub_pending_spread_delta.saturating_add(1);
                return;
            }
            let total_spreads = self.epub_total_spreads();
            if self.epub_spread + 1 < total_spreads {
                self.epub_spread += 1;
                if self.current_epub_chapter_has_missing_images() {
                    self.sync_epub_images();
                }
                return;
            }
        }
        self.go_to_page(self.current_page.saturating_add(self.step_size()));
    }

    fn prev_page(&mut self) {
        if self.is_epub_two_col() {
            if self.epub_layout_cache.is_none() {
                self.epub_pending_spread_delta = self.epub_pending_spread_delta.saturating_sub(1);
                return;
            }
            if self.epub_spread > 0 {
                self.epub_spread -= 1;
                if self.current_epub_chapter_has_missing_images() {
                    self.sync_epub_images();
                }
                return;
            }
            if self.current_page > 0 {
                self.go_to_epub_chapter(self.current_page - 1, true);
            }
            return;
        }
        self.go_to_page(self.current_page.saturating_sub(self.step_size()));
    }

    fn next_epub_lru_tick(&mut self) -> u64 {
        self.epub_lru_tick = self.epub_lru_tick.wrapping_add(1);
        self.epub_lru_tick
    }

    fn chapter_uses_image(&self, chapter_idx: usize, path: &str) -> bool {
        self.epub_book
            .as_ref()
            .and_then(|b| b.chapters.get(chapter_idx))
            .is_some_and(|ch| {
                ch.blocks
                    .iter()
                    .any(|b| matches!(b, EpubBlock::Image { path: p } if p == path))
            })
    }

    fn current_epub_chapter_has_missing_images(&self) -> bool {
        let Some(book) = self.epub_book.as_ref() else {
            return false;
        };
        let Some(chapter) = book.chapters.get(self.current_page) else {
            return false;
        };
        chapter.blocks.iter().any(|b| {
            matches!(
                b,
                EpubBlock::Image { path }
                    if !self.epub_textures.contains_key(path)
                        && !self.pending_epub_uploads.contains_key(path)
            )
        })
    }

    fn prioritized_current_epub_images(&self) -> Vec<String> {
        let Some(book) = self.epub_book.as_ref() else {
            return Vec::new();
        };
        let Some(chapter) = book.chapters.get(self.current_page) else {
            return Vec::new();
        };

        let mut seen: HashSet<&str> = HashSet::new();
        let mut out = Vec::new();

        if self.epub_jump_to_last_spread {
            for b in chapter.blocks.iter().rev() {
                if let EpubBlock::Image { path } = b
                    && seen.insert(path.as_str())
                {
                    out.push(path.clone());
                }
            }
        } else {
            let anchor = self.epub_anchor_block().min(chapter.blocks.len());
            for b in chapter.blocks[anchor..]
                .iter()
                .chain(&chapter.blocks[..anchor])
            {
                if let EpubBlock::Image { path } = b
                    && seen.insert(path.as_str())
                {
                    out.push(path.clone());
                }
            }
        }
        out
    }

    fn sync_epub_images(&mut self) {
        let Some(book) = self.epub_book.clone() else {
            return;
        };

        let target_h = self.viewport_height_px.clamp(1600, MAX_TEX_DIM);
        let current_imgs = self.prioritized_current_epub_images();

        // Touch already-cached images in the active chapter so LRU eviction keeps them.
        for path in &current_imgs {
            let tick = self.next_epub_lru_tick();
            if let Some(entry) = self.epub_textures.get_mut(path) {
                entry.touch(tick);
            }
        }

        let mut window_paths: HashSet<String> = HashSet::new();
        let mut ordered: Vec<String> = Vec::new();

        for path in current_imgs {
            if window_paths.insert(path.clone()) {
                ordered.push(path);
            }
        }

        // Lightly prefetch the next and previous chapters' images in the background.
        if let Some(next_ch) = book.chapters.get(self.current_page + 1) {
            let mut added = 0;
            for b in &next_ch.blocks {
                if let EpubBlock::Image { path } = b
                    && window_paths.insert(path.clone())
                {
                    ordered.push(path.clone());
                    added += 1;
                    if added >= EPUB_PREFETCH_NEXT_IMAGES {
                        break;
                    }
                }
            }
        }
        if let Some(prev_idx) = self.current_page.checked_sub(1)
            && let Some(prev_ch) = book.chapters.get(prev_idx)
        {
            let mut added = 0;
            for b in prev_ch.blocks.iter().rev() {
                if let EpubBlock::Image { path } = b
                    && window_paths.insert(path.clone())
                {
                    ordered.push(path.clone());
                    added += 1;
                    if added >= EPUB_PREFETCH_PREV_IMAGES {
                        break;
                    }
                }
            }
        }

        // Drop decoded-but-not-yet-uploaded images outside the active/adjacent window.
        self.pending_epub_uploads
            .retain(|path, _| window_paths.contains(path));

        let jobs: Vec<EpubImageJob> = ordered
            .into_iter()
            .filter(|path| {
                !self.epub_textures.contains_key(path)
                    && !self.pending_epub_uploads.contains_key(path)
            })
            .map(|path| EpubImageJob { path, target_h })
            .collect();

        self.loader.set_epub_jobs(self.generation, jobs);
    }

    fn insert_epub_texture_state(&mut self, path: String, state: EpubImageState) {
        let new_bytes = state.vram_bytes();
        self.epub_textures_bytes = self.epub_textures_bytes.saturating_add(new_bytes);
        if let Some(old) = self.epub_textures.insert(path.clone(), state) {
            self.epub_textures_bytes = self.epub_textures_bytes.saturating_sub(old.vram_bytes());
        }
        if self.chapter_uses_image(self.current_page, &path) {
            self.epub_textures_rev = self.epub_textures_rev.wrapping_add(1);
        }
        self.evict_epub_textures();
    }

    fn evict_epub_textures(&mut self) {
        if self.epub_textures.len() <= EPUB_CACHE_MAX_IMAGES
            && self.epub_textures_bytes <= EPUB_CACHE_MAX_BYTES
        {
            return;
        }

        let protected: HashSet<String> = self
            .epub_book
            .as_ref()
            .and_then(|b| b.chapters.get(self.current_page))
            .map(|ch| {
                ch.blocks
                    .iter()
                    .filter_map(|b| match b {
                        EpubBlock::Image { path } => Some(path.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        while self.epub_textures.len() > EPUB_CACHE_MAX_IMAGES
            || self.epub_textures_bytes > EPUB_CACHE_MAX_BYTES
        {
            let victim = self
                .epub_textures
                .iter()
                .filter(|(k, _)| !protected.contains(*k))
                .min_by_key(|(_, v)| v.last_used())
                .map(|(k, _)| k.clone());

            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.epub_textures.remove(&victim) {
                self.epub_textures_bytes = self
                    .epub_textures_bytes
                    .saturating_sub(removed.vram_bytes());
            }
        }
    }

    /// Uploads up to `MAX_UPLOADS_PER_FRAME` decoded EPUB images, current chapter first.
    fn upload_pending_epub_textures(&mut self, ctx: &egui::Context) {
        if self.pending_epub_uploads.is_empty() || !self.is_epub_mode() {
            return;
        }

        let mut uploaded = 0;
        let current_paths = self.prioritized_current_epub_images();

        for path in current_paths {
            if uploaded >= MAX_UPLOADS_PER_FRAME {
                break;
            }
            if let Some(color_img) = self.pending_epub_uploads.remove(&path) {
                self.upload_one_epub_texture(ctx, path, color_img);
                uploaded += 1;
            }
        }

        while uploaded < MAX_UPLOADS_PER_FRAME && !self.pending_epub_uploads.is_empty() {
            let Some(path) = self.pending_epub_uploads.keys().next().cloned() else {
                break;
            };
            if let Some(color_img) = self.pending_epub_uploads.remove(&path) {
                self.upload_one_epub_texture(ctx, path, color_img);
                uploaded += 1;
            }
        }

        if !self.pending_epub_uploads.is_empty() {
            ctx.request_repaint();
        }
    }

    fn upload_one_epub_texture(
        &mut self,
        ctx: &egui::Context,
        path: String,
        color_img: egui::ColorImage,
    ) {
        let [w, h] = color_img.size;
        let vram_bytes = w.saturating_mul(h).saturating_mul(4);
        let texture = ctx.load_texture(
            format!("epub_{}_{path}", self.generation),
            color_img,
            egui::TextureOptions::LINEAR,
        );
        let last_used = self.next_epub_lru_tick();
        self.insert_epub_texture_state(
            path,
            EpubImageState::Ready {
                texture,
                vram_bytes,
                last_used,
            },
        );
    }

    fn can_navigate_sides(&self) -> (bool, bool) {
        let can_prev = self.current_page > 0;
        let can_next = self.current_page + self.step_size() < self.total_pages;
        if self.rtl_mode {
            (can_next, can_prev)
        } else {
            (can_prev, can_next)
        }
    }

    fn navigate_left(&mut self) {
        if self.rtl_mode {
            self.next_page();
        } else {
            self.prev_page();
        }
    }

    fn navigate_right(&mut self) {
        if self.rtl_mode {
            self.prev_page();
        } else {
            self.next_page();
        }
    }

    fn mark_view_dirty(&mut self) {
        if self.total_pages > 0 && !self.is_epub_mode() {
            self.zoom_dirty_since = Some(Instant::now());
        }
    }

    fn target_height_for_zoom(&self, zoom: f32) -> u32 {
        let base_h = if self.viewport_height_px == 0 {
            1080
        } else {
            self.viewport_height_px
        };
        let h = (base_h as f32 * zoom).round() as u32;
        h.clamp(MIN_TARGET_H, MAX_TEX_DIM)
    }

    fn update_viewport_and_settle(&mut self, ctx: &egui::Context, viewport_rect: egui::Rect) {
        let px_h = (viewport_rect.height() * ctx.pixels_per_point()).round() as u32;
        if px_h >= MIN_TARGET_H && px_h.abs_diff(self.viewport_height_px) > REDECODE_TOLERANCE_PX {
            self.viewport_height_px = px_h;
            self.mark_view_dirty();
        }

        if let Some(since) = self.zoom_dirty_since {
            let elapsed = since.elapsed();
            if elapsed >= ZOOM_SETTLE {
                self.zoom_dirty_since = None;
                self.sync_cache();
            } else {
                ctx.request_repaint_after(ZOOM_SETTLE - elapsed);
            }
        }
    }

    fn clear_view_transform(&mut self) -> bool {
        let zoom_changed = (self.zoom - 1.0).abs() > f32::EPSILON;
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
        self.zoom_dirty_since = None;
        zoom_changed
    }

    fn reset_view(&mut self) {
        if self.clear_view_transform() {
            self.sync_cache();
        }
    }

    fn apply_zoom(&mut self, zoom_delta: f32) {
        let scaled = zoom_delta.powf(self.settings.zoom_sensitivity);
        let next = (self.zoom * scaled).clamp(0.25, 5.0);
        if (next - self.zoom).abs() > f32::EPSILON {
            self.zoom = next;
            self.mark_view_dirty();
        }
    }

    fn is_fullscreen(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().fullscreen)
            .unwrap_or(self.fullscreen_fallback)
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, fullscreen: bool) {
        self.fullscreen_fallback = fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        let next = !self.is_fullscreen(ctx);
        self.set_fullscreen(ctx, next);
    }

    fn dynamic_prefetch_ahead(&mut self) -> usize {
        let now = Instant::now();
        while let Some(&t) = self.nav_times.front() {
            if now.duration_since(t) > RAPID_NAV_WINDOW {
                self.nav_times.pop_front();
            } else {
                break;
            }
        }
        (PREFETCH_AHEAD_BASE + self.nav_times.len() * 2).min(PREFETCH_AHEAD_MAX)
    }

    fn prefetch_bounds(&self, ahead: usize) -> (usize, usize) {
        let min_idx = self.current_page.saturating_sub(PREFETCH_BEHIND);
        let max_idx = (self.current_page + ahead).min(self.total_pages - 1);
        (min_idx, max_idx)
    }

    fn desired_target_h(&self, index: usize) -> u32 {
        if self.visible_pages().contains(&index) {
            self.target_height_for_zoom(self.zoom)
        } else {
            self.target_height_for_zoom(1.0)
        }
    }

    /// Updates the prefetch queue around `current_page` while keeping distant textures
    /// resident in VRAM until displaced by capacity/budget.
    fn sync_cache(&mut self) {
        if self.total_pages == 0 || self.is_epub_mode() {
            return;
        }
        let ahead = self.dynamic_prefetch_ahead();
        let (min_prefetch, max_prefetch) = self.prefetch_bounds(ahead);
        let (min_accept, max_accept) = self.prefetch_bounds(PREFETCH_AHEAD_MAX);

        self.pending_uploads
            .retain(|&idx, _| idx >= min_accept && idx <= max_accept);
        self.page_errors
            .retain(|&idx, _| idx >= min_accept && idx <= max_accept);

        let visible = self.visible_pages();
        self.textures.evict(self.current_page, &visible);

        let visible_target_h = self.target_height_for_zoom(self.zoom);
        let prefetch_target_h = self.target_height_for_zoom(1.0);
        let view_settled = self.zoom_dirty_since.is_none();

        // Priority order: visible page(s) first, then forward-biased interleaved window.
        let mut priority: Vec<usize> = (min_prefetch..=max_prefetch).collect();
        let cur = self.current_page;
        priority.sort_by_key(|&idx| {
            if visible.contains(&idx) {
                (0usize, idx.abs_diff(cur), 0u8)
            } else if idx >= cur {
                (1usize, (idx - cur) * 2, 0u8)
            } else {
                (1usize, (cur - idx) * 3 + 1, 1u8)
            }
        });

        let mut jobs = Vec::with_capacity(priority.len());
        for idx in priority {
            if self.page_errors.contains_key(&idx) {
                continue;
            }
            let is_visible = visible.contains(&idx);
            let target_h = if is_visible {
                visible_target_h
            } else {
                prefetch_target_h
            };

            let existing = self
                .pending_uploads
                .get(&idx)
                .map(|p| (p.target_h, p.src_height))
                .or_else(|| self.textures.get(idx).map(|c| (c.target_h, c.src_height)));

            let should_request = match existing {
                // Uncached pages decode immediately (never held back by zoom settle).
                None => true,
                // Already-decoded visible pages re-decode after zoom/resize settles.
                Some((have_h, src_h)) => {
                    is_visible && view_settled && needs_redecode_dims(have_h, src_h, target_h)
                }
            };

            if should_request {
                jobs.push(PageJob {
                    index: idx,
                    target_h,
                });
            }
        }

        self.loader
            .set_jobs(self.generation, self.current_page, jobs);
    }

    fn handle_worker_events(&mut self, ctx: &egui::Context) {
        for event in self.loader.poll_events() {
            // Drop any late events from a previously opened archive.
            if event.generation() != self.generation {
                continue;
            }

            match event {
                WorkerEvent::Opened {
                    path,
                    total_pages,
                    comic_info,
                    ..
                } => {
                    let header = comic_info
                        .as_ref()
                        .and_then(|info| info.header_label())
                        .or_else(|| {
                            path.file_name()
                                .and_then(|n| n.to_str())
                                .map(str::to_string)
                        });
                    if let Some(title) = header {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                            "{title} — Komaz"
                        )));
                    }
                    self.current_file = Some(path);
                    self.resume_target = None;
                    self.total_pages = total_pages;
                    let start_page = self.pending_resume_page.take().unwrap_or(0);
                    self.pending_resume_block = None;
                    self.current_page = self.normalize_page(start_page);
                    self.status_msg = None;
                    self.sync_cache();
                    self.save_state();
                }
                WorkerEvent::PageReady {
                    index,
                    target_h,
                    src_size,
                    image,
                    ..
                } => {
                    self.page_errors.remove(&index);

                    if self.total_pages == 0 || self.is_epub_mode() {
                        continue;
                    }
                    let (min_accept, max_accept) = self.prefetch_bounds(PREFETCH_AHEAD_MAX);
                    if index < min_accept || index > max_accept {
                        continue;
                    }

                    // Ignore stale arrivals if we already have an equal or closer resolution.
                    let desired_h = self.desired_target_h(index);
                    if let Some(existing) = self.textures.get(index)
                        && existing.target_h.abs_diff(desired_h) <= target_h.abs_diff(desired_h)
                    {
                        continue;
                    }
                    if let Some(pending) = self.pending_uploads.get(&index)
                        && pending.target_h.abs_diff(desired_h) <= target_h.abs_diff(desired_h)
                    {
                        continue;
                    }

                    self.pending_uploads.insert(
                        index,
                        PendingUpload {
                            target_h,
                            src_height: src_size[1],
                            image,
                        },
                    );
                }
                WorkerEvent::OpenError { message, .. } => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title("Komaz".to_string()));
                    self.pending_resume_page = None;
                    self.pending_resume_block = None;
                    self.status_msg = Some(message);
                }
                WorkerEvent::PageError { index, message, .. } => {
                    if self.total_pages > 0 && !self.is_epub_mode() {
                        let (min_accept, max_accept) = self.prefetch_bounds(PREFETCH_AHEAD_MAX);
                        if index >= min_accept && index <= max_accept {
                            self.page_errors.insert(index, message);
                        }
                    }
                }
                WorkerEvent::EpubOpened { path, book, .. } => {
                    fonts::ensure_cjk_fallback_font(ctx, &mut self.cjk_fonts_loaded);
                    let header = book.header_label().or_else(|| {
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                    });
                    if let Some(title) = header {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                            "{title} — Komaz"
                        )));
                    }
                    self.current_file = Some(path);
                    self.resume_target = None;
                    self.total_pages = book.chapters.len();
                    self.epub_book = Some(book);
                    self.clear_epub_image_cache();

                    let start_ch = self.pending_resume_page.take().unwrap_or(0);
                    let start_block = self.pending_resume_block.take().unwrap_or(0);
                    let target_ch = self.normalize_page(start_ch);
                    let clamped_block = if target_ch == start_ch {
                        self.epub_book
                            .as_ref()
                            .and_then(|b| b.chapters.get(target_ch))
                            .map(|ch| start_block.min(ch.blocks.len().saturating_sub(1)))
                            .unwrap_or(0)
                    } else {
                        0
                    };

                    self.current_page = target_ch;
                    self.reset_epub_layout();
                    self.epub_current_block = clamped_block;
                    if clamped_block > 0 {
                        self.pending_epub_block = Some(clamped_block);
                        self.epub_scroll_to_top = false;
                    }
                    self.status_msg = None;
                    self.sync_epub_images();
                    self.save_state();
                }
                WorkerEvent::EpubImageReady { path, image, .. } => {
                    if !self.is_epub_mode() || self.epub_textures.contains_key(&path) {
                        continue;
                    }
                    self.pending_epub_uploads.insert(path, image);
                }
                WorkerEvent::EpubImageError { path, message, .. } => {
                    if !self.is_epub_mode() {
                        continue;
                    }
                    self.pending_epub_uploads.remove(&path);
                    let last_used = self.next_epub_lru_tick();
                    self.insert_epub_texture_state(
                        path,
                        EpubImageState::Failed { message, last_used },
                    );
                }
            }
        }
    }

    /// Uploads up to `MAX_UPLOADS_PER_FRAME` decoded pages to the GPU, visible pages first.
    fn upload_pending_textures(&mut self, ctx: &egui::Context) {
        if self.pending_uploads.is_empty() || self.total_pages == 0 {
            return;
        }

        let visible = self.visible_pages();
        let mut uploaded = 0;

        for idx in visible {
            if uploaded >= MAX_UPLOADS_PER_FRAME {
                break;
            }
            if let Some(pending) = self.pending_uploads.remove(&idx) {
                self.upload_one_texture(ctx, idx, pending);
                uploaded += 1;
            }
        }

        while uploaded < MAX_UPLOADS_PER_FRAME && !self.pending_uploads.is_empty() {
            let next_idx = self.pending_uploads.keys().copied().min_by_key(|&idx| {
                if idx >= self.current_page {
                    (idx - self.current_page) * 2
                } else {
                    (self.current_page - idx) * 2 + 1
                }
            });

            let Some(idx) = next_idx else {
                break;
            };
            if let Some(pending) = self.pending_uploads.remove(&idx) {
                self.upload_one_texture(ctx, idx, pending);
                uploaded += 1;
            }
        }

        if !self.pending_uploads.is_empty() {
            ctx.request_repaint();
        }
    }

    fn upload_one_texture(&mut self, ctx: &egui::Context, index: usize, pending: PendingUpload) {
        let [w, h] = pending.image.size;
        let vram_bytes = w.saturating_mul(h).saturating_mul(4);
        let texture = ctx.load_texture(
            format!("page_{}_{index}", self.generation),
            pending.image,
            egui::TextureOptions::LINEAR,
        );
        let visible = self.visible_pages();
        self.textures.insert(
            index,
            CachedPage {
                texture,
                target_h: pending.target_h,
                src_height: pending.src_height,
                vram_bytes,
            },
            self.current_page,
            &visible,
        );
    }

    fn handle_input(&mut self, ctx: &egui::Context) -> bool {
        // Drag-and-drop a supported comic or book anywhere onto the window.
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(path) = dropped
            .into_iter()
            .map(|f| f.path().to_path_buf())
            .find(|p| is_supported_archive(p))
        {
            self.open_file(path);
        }

        let actions = hotkeys::poll_actions(ctx, !self.is_epub_mode() && self.rtl_mode);

        // If Settings or About is open, let Esc unfocus active widgets (e.g. slider text
        // edits) before closing the dialog, and pause page hotkeys.
        if self.show_about || self.show_settings {
            let mut defer_escape_unfocus = false;
            if actions.contains(&Action::Escape) {
                if ctx.memory(|m| m.focused().is_some()) {
                    defer_escape_unfocus = true;
                } else {
                    self.close_dialogs();
                }
            }
            if actions.contains(&Action::ToggleAbout) {
                self.toggle_about(ctx);
            }
            if actions.contains(&Action::ToggleSettings) {
                self.toggle_settings(ctx);
            }
            return defer_escape_unfocus;
        }

        for action in actions {
            match action {
                Action::Open => self.pick_file(),
                Action::NextPage => self.next_page(),
                Action::PrevPage => self.prev_page(),
                Action::FirstPage => self.go_to_page(0),
                Action::LastPage if self.total_pages > 0 => {
                    if self.is_epub_mode() {
                        self.go_to_epub_chapter(self.total_pages - 1, true);
                    } else {
                        self.go_to_page(self.total_pages - 1);
                    }
                }
                Action::LastPage => {}
                Action::ToggleSpread => {
                    if self.is_epub_mode() {
                        self.toggle_epub_columns();
                    } else {
                        self.toggle_spread_mode();
                    }
                }
                Action::ToggleRtl if !self.is_epub_mode() => self.rtl_mode = !self.rtl_mode,
                Action::ToggleRtl => {}
                Action::ToggleHud => self.show_hud = !self.show_hud,
                Action::ToggleFullscreen => self.toggle_fullscreen(ctx),
                Action::ToggleSettings => self.toggle_settings(ctx),
                Action::ToggleAbout => self.toggle_about(ctx),
                Action::Escape => {
                    if self.show_toc {
                        self.show_toc = false;
                    } else if self.is_fullscreen(ctx) {
                        self.set_fullscreen(ctx, false);
                    } else if let Some(id) = ctx.memory(|m| m.focused()) {
                        ctx.memory_mut(|m| m.surrender_focus(id));
                    } else {
                        self.reset_view();
                    }
                }
            }
        }

        let zoom_delta = ctx.input(|i| i.zoom_delta());
        if (zoom_delta - 1.0).abs() > f32::EPSILON {
            if self.is_epub_mode() {
                let delta = if zoom_delta > 1.0 { 1.0 } else { -1.0 };
                self.adjust_epub_font_size(delta);
            } else {
                self.apply_zoom(zoom_delta);
            }
        }

        false
    }

    pub(super) fn save_state(&self) {
        let (last_file, last_page, last_epub_block, last_epub_label) =
            if self.settings.resume_mode == ResumeMode::Off {
                (None, 0, 0, None)
            } else if let Some(ref file) = self.current_file {
                let (block, label) = if let Some(ref book) = self.epub_book {
                    (
                        self.epub_anchor_block(),
                        Some(book.resume_section_label(self.current_page)),
                    )
                } else {
                    (0, None)
                };
                (Some(file.clone()), self.current_page, block, label)
            } else if let Some(ref target) = self.resume_target {
                (
                    Some(target.path.clone()),
                    target.page,
                    target.epub_block,
                    target.epub_label.clone(),
                )
            } else {
                (None, 0, 0, None)
            };

        let state = AppState {
            settings: self.settings.clone(),
            last_file,
            last_page,
            last_epub_block,
            last_epub_label,
        };
        state.save();
    }
}

impl eframe::App for CbzApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let viewport_rect = ui.max_rect();
        self.update_viewport_and_settle(&ctx, viewport_rect);
        self.handle_worker_events(&ctx);
        if !self.cjk_fonts_loaded && self.status_msg.as_deref().is_some_and(fonts::has_cjk_chars) {
            fonts::ensure_cjk_fallback_font(&ctx, &mut self.cjk_fonts_loaded);
        }
        let defer_escape_unfocus = self.handle_input(&ctx);
        self.upload_pending_textures(&ctx);
        self.upload_pending_epub_textures(&ctx);

        let toc_open = self.is_epub_mode() && self.show_toc;
        let dock_slider =
            self.show_hud && self.settings.always_show_slider && self.total_pages > 0 && !toc_open;

        if self.show_hud {
            self.draw_top_bar(ui, &ctx, dock_slider);
        } else {
            self.draw_show_hud_overlay(&ctx);
        }

        self.draw_epub_toc(ui);

        let bg_fill = if self.is_epub_mode() {
            self.settings.epub_theme.colors().0
        } else {
            egui::Color32::from_gray(20)
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(bg_fill))
            .show(ui, |ui| {
                if self.is_epub_mode() {
                    self.draw_epub_reader(ui);
                } else {
                    self.draw_canvas(ui);
                }
            });

        if self.total_pages > 0 && !dock_slider && !toc_open {
            self.draw_bottom_slider_overlay(&ctx, viewport_rect);
        } else if !dock_slider {
            self.dragging_slider = false;
        }

        self.draw_settings_window(&ctx);
        self.draw_about_window(&ctx);

        if defer_escape_unfocus
            && (self.show_about || self.show_settings)
            && let Some(id) = ctx.memory(|m| m.focused())
        {
            ctx.memory_mut(|m| m.surrender_focus(id));
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_state();
    }
}

fn is_supported_archive(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "cbz" | "zip" | "cb7" | "7z" | "cbr" | "rar" | "pdf" | "epub"
            )
        })
}

fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(crate::APP_ICON_PNG)
        .ok()?
        .into_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture(
        "komaz_welcome_logo",
        color_image,
        egui::TextureOptions::LINEAR,
    ))
}
