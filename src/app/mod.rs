mod canvas;
mod dialogs;
mod epub_view;
mod fonts;
mod hud;
mod vertical_view;

use crate::cache::{
    CachedPage, PageCache, PendingUpload, REDECODE_TOLERANCE_PX, VRAM_CACHE_MAX_BYTES,
    VRAM_CACHE_MAX_PAGES, needs_redecode_dims, resolution_distance,
};
use crate::decode::{MAX_TEX_DIM, TargetSize};
use crate::epub::{EpubBlock, EpubBook};
use crate::hotkeys::{self, Action};
use crate::loader::{EpubImageJob, PageJob, PageLoader, WorkerEvent};
use crate::state::{AppSettings, AppState, EpubColumns, ResumeMode};
use epub_view::EpubPageLayout;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vertical_view::{VerticalAnchor, VerticalSnapshot};

/// Prefetch window around `current_page` (aligned with `archive/stream.rs` lookahead).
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
const STATE_SAVE_DEBOUNCE: Duration = Duration::from_secs(2);
const VERTICAL_SCROLL_STEP_FRAC: f32 = 0.85;
const VERTICAL_LINE_STEP_FRAC: f32 = 0.18;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpreadMode {
    Single,
    Double,
    Vertical,
}

enum EpubImageState {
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
struct ResumeTarget {
    path: PathBuf,
    page: usize,
    epub_block: usize,
    epub_label: Option<String>,
}

struct ComicViewState {
    path: PathBuf,
    total_pages: usize,
    current_page: usize,
    zoom: f32,
    pan: egui::Vec2,
    zoom_dirty_since: Option<Instant>,
    nav_times: VecDeque<Instant>,
    textures: PageCache,
    pending_uploads: HashMap<usize, PendingUpload>,
    page_errors: HashMap<usize, String>,
    page_dims: Vec<Option<[u32; 2]>>,
    page_dims_rev: u64,
    vertical_visible_range: (usize, usize),
    vertical_scroll_y: f32,
    vertical_last_col_w: f32,
    vertical_last_dims_rev: u64,
    vertical_last_viewport_h: f32,
    vertical_last_max_scroll: f32,
    vertical_last_anchor: Option<VerticalSnapshot>,
    vertical_pending_anchor: Option<VerticalAnchor>,
    vertical_pending_scroll_y: Option<f32>,
}

impl ComicViewState {
    fn new(
        path: PathBuf,
        total_pages: usize,
        start_page: usize,
        spread_mode: SpreadMode,
        known_dims: Option<Vec<[u32; 2]>>,
    ) -> Self {
        let mut page_dims = vec![None; total_pages];
        if let Some(dims) = known_dims {
            for (slot, d) in page_dims.iter_mut().zip(dims) {
                *slot = Some(d);
            }
        }
        let mut state = Self {
            path,
            total_pages,
            current_page: 0,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            zoom_dirty_since: None,
            nav_times: VecDeque::new(),
            textures: PageCache::new(VRAM_CACHE_MAX_PAGES, VRAM_CACHE_MAX_BYTES),
            pending_uploads: HashMap::new(),
            page_errors: HashMap::new(),
            page_dims,
            page_dims_rev: 0,
            vertical_visible_range: (0, 0),
            vertical_scroll_y: 0.0,
            vertical_last_col_w: 0.0,
            vertical_last_dims_rev: 0,
            vertical_last_viewport_h: 0.0,
            vertical_last_max_scroll: 0.0,
            vertical_last_anchor: None,
            vertical_pending_anchor: None,
            vertical_pending_scroll_y: None,
        };
        let normalized = state.normalize_page(start_page, spread_mode);
        state.current_page = normalized;
        state.vertical_visible_range = (normalized, normalized);
        if spread_mode == SpreadMode::Vertical && total_pages > 0 {
            state.vertical_pending_anchor = Some(VerticalAnchor::PageTop(normalized));
        }
        state
    }

    fn record_page_dims(&mut self, index: usize, dims: [u32; 2]) {
        if let Some(slot) = self.page_dims.get_mut(index)
            && *slot != Some(dims)
        {
            *slot = Some(dims);
            self.page_dims_rev = self.page_dims_rev.wrapping_add(1);
        }
    }

    fn visible_pages(&self, spread_mode: SpreadMode) -> Vec<usize> {
        if self.total_pages == 0 {
            return Vec::new();
        }
        match spread_mode {
            SpreadMode::Single => vec![self.current_page],
            SpreadMode::Double => {
                let mut pages = vec![self.current_page];
                if self.current_page + 1 < self.total_pages {
                    pages.push(self.current_page + 1);
                }
                pages
            }
            SpreadMode::Vertical => {
                let last = self.total_pages - 1;
                let start = self.vertical_visible_range.0.min(last);
                let end = self.vertical_visible_range.1.min(last).max(start);
                (start..=end).collect()
            }
        }
    }

    fn normalize_page(&self, page: usize, spread_mode: SpreadMode) -> usize {
        if self.total_pages == 0 {
            return 0;
        }
        let clamped = page.min(self.total_pages - 1);
        match spread_mode {
            SpreadMode::Single | SpreadMode::Vertical => clamped,
            SpreadMode::Double => (clamped / 2) * 2,
        }
    }

    fn step_size(spread_mode: SpreadMode) -> usize {
        match spread_mode {
            SpreadMode::Single | SpreadMode::Vertical => 1,
            SpreadMode::Double => 2,
        }
    }

    fn clear_view_transform(&mut self) -> bool {
        let zoom_changed = (self.zoom - 1.0).abs() > f32::EPSILON;
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
        self.zoom_dirty_since = None;
        zoom_changed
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

    fn prefetch_bounds(&self, spread_mode: SpreadMode, ahead: usize) -> (usize, usize) {
        let last = self.total_pages - 1;
        match spread_mode {
            SpreadMode::Vertical => {
                let start = self.vertical_visible_range.0.min(last);
                let end = self.vertical_visible_range.1.min(last).max(start);
                (
                    start.saturating_sub(PREFETCH_BEHIND),
                    (end + ahead).min(last),
                )
            }
            SpreadMode::Single | SpreadMode::Double => (
                self.current_page.saturating_sub(PREFETCH_BEHIND),
                (self.current_page + ahead).min(last),
            ),
        }
    }

    fn desired_target(
        &self,
        index: usize,
        spread_mode: SpreadMode,
        viewport_width_px: u32,
        viewport_height_px: u32,
        vertical_width_pct: f32,
    ) -> TargetSize {
        if spread_mode == SpreadMode::Vertical {
            return TargetSize::FitWidth(target_width_for_zoom(
                viewport_width_px,
                vertical_width_pct,
                self.zoom,
            ));
        }
        if self.visible_pages(spread_mode).contains(&index) {
            TargetSize::FitHeight(target_height_for_zoom(viewport_height_px, self.zoom))
        } else {
            TargetSize::FitHeight(target_height_for_zoom(viewport_height_px, 1.0))
        }
    }
}

struct EpubViewState {
    path: PathBuf,
    book: Arc<EpubBook>,
    current_chapter: usize,
    textures: HashMap<String, EpubImageState>,
    textures_bytes: usize,
    textures_rev: u64,
    lru_tick: u64,
    pending_uploads: HashMap<String, egui::ColorImage>,
    show_toc: bool,
    toc_scroll_to_current: bool,
    scroll_to_top: bool,
    spread: usize,
    current_block: usize,
    pending_block: Option<usize>,
    pending_scroll_y: Option<f32>,
    jump_to_last_spread: bool,
    narrow_fallback: bool,
    pending_spread_delta: isize,
    layout_cache: Option<EpubPageLayout>,
}

impl EpubViewState {
    fn new(path: PathBuf, book: Arc<EpubBook>, start_chapter: usize, start_block: usize) -> Self {
        let total = book.chapters.len();
        let target_ch = if total == 0 {
            0
        } else {
            start_chapter.min(total - 1)
        };
        let clamped_block = if target_ch == start_chapter {
            book.chapters
                .get(target_ch)
                .map(|ch| start_block.min(ch.blocks.len().saturating_sub(1)))
                .unwrap_or(0)
        } else {
            0
        };

        Self {
            path,
            book,
            current_chapter: target_ch,
            textures: HashMap::new(),
            textures_bytes: 0,
            textures_rev: 0,
            lru_tick: 0,
            pending_uploads: HashMap::new(),
            show_toc: false,
            toc_scroll_to_current: false,
            scroll_to_top: clamped_block == 0,
            spread: 0,
            current_block: clamped_block,
            pending_block: (clamped_block > 0).then_some(clamped_block),
            pending_scroll_y: None,
            jump_to_last_spread: false,
            narrow_fallback: false,
            pending_spread_delta: 0,
            layout_cache: None,
        }
    }

    pub(super) fn total_chapters(&self) -> usize {
        self.book.chapters.len()
    }

    pub(super) fn is_two_col(&self, columns: EpubColumns) -> bool {
        columns == EpubColumns::Double && !self.narrow_fallback
    }

    pub(super) fn relayout_anchored(&mut self, generation: u64) {
        let anchor = self.anchor_block(generation);
        self.spread = 0;
        self.jump_to_last_spread = false;
        self.pending_spread_delta = 0;
        self.layout_cache = None;
        self.pending_scroll_y = None;
        self.current_block = anchor;
        if anchor > 0 {
            self.pending_block = Some(anchor);
            self.scroll_to_top = false;
        } else {
            self.pending_block = None;
            self.scroll_to_top = true;
        }
    }

    fn next_lru_tick(&mut self) -> u64 {
        self.lru_tick = self.lru_tick.wrapping_add(1);
        self.lru_tick
    }

    fn chapter_uses_image(&self, chapter_idx: usize, path: &str) -> bool {
        self.book.chapters.get(chapter_idx).is_some_and(|ch| {
            ch.blocks
                .iter()
                .any(|b| matches!(b, EpubBlock::Image { path: p } if p == path))
        })
    }

    pub(super) fn has_missing_images(&self) -> bool {
        let Some(chapter) = self.book.chapters.get(self.current_chapter) else {
            return false;
        };
        chapter.blocks.iter().any(|b| {
            matches!(
                b,
                EpubBlock::Image { path }
                    if !self.textures.contains_key(path)
                        && !self.pending_uploads.contains_key(path)
            )
        })
    }

    fn prioritized_current_images(&self, generation: u64) -> Vec<String> {
        let Some(chapter) = self.book.chapters.get(self.current_chapter) else {
            return Vec::new();
        };

        let mut seen: HashSet<&str> = HashSet::new();
        let mut out = Vec::new();

        if self.jump_to_last_spread {
            for b in chapter.blocks.iter().rev() {
                if let EpubBlock::Image { path } = b
                    && seen.insert(path.as_str())
                {
                    out.push(path.clone());
                }
            }
        } else {
            let anchor = self.anchor_block(generation).min(chapter.blocks.len());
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

    fn insert_texture_state(&mut self, path: String, state: EpubImageState) {
        let new_bytes = state.vram_bytes();
        self.textures_bytes = self.textures_bytes.saturating_add(new_bytes);
        if let Some(old) = self.textures.insert(path.clone(), state) {
            self.textures_bytes = self.textures_bytes.saturating_sub(old.vram_bytes());
        }
        if self.chapter_uses_image(self.current_chapter, &path) {
            self.textures_rev = self.textures_rev.wrapping_add(1);
        }
        self.evict_textures();
    }

    fn evict_textures(&mut self) {
        if self.textures.len() <= EPUB_CACHE_MAX_IMAGES
            && self.textures_bytes <= EPUB_CACHE_MAX_BYTES
        {
            return;
        }

        let protected: HashSet<String> = self
            .book
            .chapters
            .get(self.current_chapter)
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

        while self.textures.len() > EPUB_CACHE_MAX_IMAGES
            || self.textures_bytes > EPUB_CACHE_MAX_BYTES
        {
            let victim = self
                .textures
                .iter()
                .filter(|(k, _)| !protected.contains(*k))
                .min_by_key(|(_, v)| v.last_used())
                .map(|(k, _)| k.clone());

            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.textures.remove(&victim) {
                self.textures_bytes = self.textures_bytes.saturating_sub(removed.vram_bytes());
            }
        }
    }
}

enum ActiveDocument {
    Empty,
    Comic(Box<ComicViewState>),
    Epub(Box<EpubViewState>),
}

impl ActiveDocument {
    fn is_epub(&self) -> bool {
        matches!(self, Self::Epub(_))
    }

    fn total_items(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Comic(c) => c.total_pages,
            Self::Epub(e) => e.total_chapters(),
        }
    }
}

pub struct CbzApp {
    loader: PageLoader,
    generation: u64,
    doc: ActiveDocument,
    spread_mode: SpreadMode,
    last_paged_mode: SpreadMode,
    rtl_mode: bool,
    show_hud: bool,
    show_about: bool,
    settings: AppSettings,
    show_settings: bool,
    dragging_slider: bool,
    viewport_width_px: u32,
    viewport_height_px: u32,
    state_dirty_since: Option<Instant>,
    fullscreen_fallback: bool,
    status_msg: Option<String>,
    pending_resume_page: Option<usize>,
    pending_resume_block: Option<usize>,
    resume_target: Option<ResumeTarget>,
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
            doc: ActiveDocument::Empty,
            pending_resume_page: None,
            pending_resume_block: None,
            resume_target: None,
            spread_mode: SpreadMode::Single,
            last_paged_mode: SpreadMode::Single,
            rtl_mode: false,
            show_hud: true,
            settings: state.settings,
            show_settings: false,
            dragging_slider: false,
            show_about: false,
            viewport_width_px: 0,
            viewport_height_px: 0,
            state_dirty_since: None,
            fullscreen_fallback: false,
            status_msg: None,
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
        self.doc = ActiveDocument::Empty;
        self.state_dirty_since = None;
        self.pending_resume_page = Some(start_page);
        self.pending_resume_block = Some(start_block);
        self.status_msg = Some(format!("Loading {}...", path.display()));
        self.loader.open(self.generation, path);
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

    pub(super) fn vertical_width_pct(&self) -> f32 {
        self.settings.vertical_width_pct
    }

    pub(super) fn vertical_page_gap(&self) -> f32 {
        self.settings.vertical_page_gap
    }

    pub(super) fn anchor_vertical_view(&mut self) {
        if self.spread_mode == SpreadMode::Vertical
            && let ActiveDocument::Comic(comic) = &mut self.doc
            && let Some(snap) = comic.vertical_last_anchor
        {
            comic.vertical_pending_anchor = Some(VerticalAnchor::KeepPoint {
                page: snap.focal_page,
                frac: snap.focal_frac,
                viewport_y: snap.focal_viewport_y,
            });
        }
    }

    pub(super) fn on_vertical_width_changed(&mut self) {
        self.anchor_vertical_view();
        if self.spread_mode == SpreadMode::Vertical {
            self.mark_view_dirty();
        }
    }

    pub(super) fn mark_state_dirty(&mut self) {
        if self.settings.resume_mode != ResumeMode::Off {
            self.state_dirty_since = Some(Instant::now());
        }
    }

    fn toggle_spread_mode(&mut self) {
        let next = if self.spread_mode == SpreadMode::Vertical {
            self.last_paged_mode
        } else {
            match self.spread_mode {
                SpreadMode::Single => SpreadMode::Double,
                SpreadMode::Double | SpreadMode::Vertical => SpreadMode::Single,
            }
        };
        self.spread_mode = next;
        self.last_paged_mode = next;
        if let ActiveDocument::Comic(comic) = &mut self.doc {
            comic.current_page = comic.normalize_page(comic.current_page, self.spread_mode);
            comic.clear_view_transform();
            comic.vertical_pending_anchor = None;
            comic.vertical_pending_scroll_y = None;
        }
        self.sync_cache();
    }

    pub(super) fn toggle_vertical_mode(&mut self) {
        if self.spread_mode == SpreadMode::Vertical {
            self.spread_mode = self.last_paged_mode;
            if let ActiveDocument::Comic(comic) = &mut self.doc {
                comic.current_page = comic.normalize_page(comic.current_page, self.spread_mode);
                comic.clear_view_transform();
                comic.vertical_pending_anchor = None;
                comic.vertical_pending_scroll_y = None;
            }
        } else {
            self.last_paged_mode = self.spread_mode;
            self.spread_mode = SpreadMode::Vertical;
            if let ActiveDocument::Comic(comic) = &mut self.doc {
                comic.clear_view_transform();
                let cur = comic.current_page;
                comic.vertical_visible_range = (cur, cur);
                comic.vertical_last_anchor = None;
                comic.vertical_last_col_w = 0.0;
                comic.vertical_pending_scroll_y = None;
                comic.vertical_pending_anchor = Some(VerticalAnchor::PageTop(cur));
            }
        }
        self.sync_cache();
    }

    fn scroll_vertical_by(&mut self, delta_frac: f32) {
        if let ActiveDocument::Comic(comic) = &mut self.doc {
            let step = comic.vertical_last_viewport_h.max(200.0) * delta_frac;
            let target =
                (comic.vertical_scroll_y + step).clamp(0.0, comic.vertical_last_max_scroll);
            comic.vertical_pending_scroll_y = Some(target);
        }
    }

    fn current_zoom(&self) -> f32 {
        match &self.doc {
            ActiveDocument::Comic(comic) => comic.zoom,
            _ => 1.0,
        }
    }

    pub(super) fn relayout_epub_anchored(&mut self) {
        let generation = self.generation;
        if let ActiveDocument::Epub(epub) = &mut self.doc {
            epub.relayout_anchored(generation);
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

    pub(super) fn go_to_epub_chapter(&mut self, chapter: usize, jump_to_end: bool) {
        let columns = self.settings.epub_columns;
        let (needs_sync, needs_save) = {
            let ActiveDocument::Epub(epub) = &mut self.doc else {
                return;
            };
            let total = epub.total_chapters();
            if total == 0 {
                return;
            }
            let target = chapter.min(total - 1);
            let jump_to_end = jump_to_end && epub.is_two_col(columns);
            epub.pending_block = None;
            epub.pending_scroll_y = None;
            epub.pending_spread_delta = 0;

            if target != epub.current_chapter {
                epub.current_chapter = target;
                epub.scroll_to_top = true;
                epub.spread = 0;
                epub.current_block = 0;
                epub.jump_to_last_spread = jump_to_end;
                epub.layout_cache = None;
                (true, true)
            } else if jump_to_end {
                epub.spread = epub.total_spreads().saturating_sub(1);
                epub.jump_to_last_spread = epub.layout_cache.is_none();
                (epub.has_missing_images(), false)
            } else {
                epub.spread = 0;
                epub.current_block = 0;
                epub.jump_to_last_spread = false;
                epub.scroll_to_top = true;
                (false, false)
            }
        };

        if needs_sync {
            self.sync_epub_images();
        }
        if needs_save {
            self.save_state();
        }
    }

    pub(super) fn go_to_page(&mut self, page: usize) {
        if self.doc.is_epub() {
            self.go_to_epub_chapter(page, false);
            return;
        }
        let spread_mode = self.spread_mode;
        let changed = if let ActiveDocument::Comic(comic) = &mut self.doc {
            if comic.total_pages == 0 {
                false
            } else if spread_mode == SpreadMode::Vertical {
                let target = page.min(comic.total_pages - 1);
                comic.current_page = target;
                comic.vertical_visible_range = (target, target);
                comic.vertical_pending_scroll_y = None;
                comic.vertical_pending_anchor = Some(VerticalAnchor::PageTop(target));
                comic.nav_times.push_back(Instant::now());
                true
            } else {
                let target = comic.normalize_page(page, spread_mode);
                if target != comic.current_page {
                    comic.current_page = target;
                    comic.nav_times.push_back(Instant::now());
                    comic.clear_view_transform();
                    true
                } else {
                    false
                }
            }
        } else {
            false
        };
        if changed {
            self.mark_state_dirty();
            self.sync_cache();
        }
    }

    pub(super) fn next_page(&mut self) {
        enum NextAction {
            None,
            SyncEpubImages,
            ScrollVertical,
            GoToPage(usize),
        }

        let columns = self.settings.epub_columns;
        let spread_mode = self.spread_mode;
        let action = match &mut self.doc {
            ActiveDocument::Empty => NextAction::None,
            ActiveDocument::Epub(epub) => {
                if epub.is_two_col(columns) {
                    if epub.layout_cache.is_none() {
                        epub.pending_spread_delta = epub.pending_spread_delta.saturating_add(1);
                        NextAction::None
                    } else {
                        let total_spreads = epub.total_spreads();
                        if epub.spread + 1 < total_spreads {
                            epub.spread += 1;
                            if epub.has_missing_images() {
                                NextAction::SyncEpubImages
                            } else {
                                NextAction::None
                            }
                        } else {
                            NextAction::GoToPage(epub.current_chapter.saturating_add(1))
                        }
                    }
                } else {
                    NextAction::GoToPage(epub.current_chapter.saturating_add(1))
                }
            }
            ActiveDocument::Comic(_) if spread_mode == SpreadMode::Vertical => {
                NextAction::ScrollVertical
            }
            ActiveDocument::Comic(comic) => NextAction::GoToPage(
                comic
                    .current_page
                    .saturating_add(ComicViewState::step_size(spread_mode)),
            ),
        };

        match action {
            NextAction::None => {}
            NextAction::SyncEpubImages => self.sync_epub_images(),
            NextAction::ScrollVertical => self.scroll_vertical_by(VERTICAL_SCROLL_STEP_FRAC),
            NextAction::GoToPage(target) => self.go_to_page(target),
        }
    }

    pub(super) fn prev_page(&mut self) {
        enum PrevAction {
            None,
            SyncEpubImages,
            ScrollVertical,
            EpubChapterEnd(usize),
            GoToPage(usize),
        }

        let columns = self.settings.epub_columns;
        let spread_mode = self.spread_mode;
        let action = match &mut self.doc {
            ActiveDocument::Empty => PrevAction::None,
            ActiveDocument::Epub(epub) => {
                if epub.is_two_col(columns) {
                    if epub.layout_cache.is_none() {
                        epub.pending_spread_delta = epub.pending_spread_delta.saturating_sub(1);
                        PrevAction::None
                    } else if epub.spread > 0 {
                        epub.spread -= 1;
                        if epub.has_missing_images() {
                            PrevAction::SyncEpubImages
                        } else {
                            PrevAction::None
                        }
                    } else if epub.current_chapter > 0 {
                        PrevAction::EpubChapterEnd(epub.current_chapter - 1)
                    } else {
                        PrevAction::None
                    }
                } else {
                    PrevAction::GoToPage(epub.current_chapter.saturating_sub(1))
                }
            }
            ActiveDocument::Comic(_) if spread_mode == SpreadMode::Vertical => {
                PrevAction::ScrollVertical
            }
            ActiveDocument::Comic(comic) => PrevAction::GoToPage(
                comic
                    .current_page
                    .saturating_sub(ComicViewState::step_size(spread_mode)),
            ),
        };

        match action {
            PrevAction::None => {}
            PrevAction::SyncEpubImages => self.sync_epub_images(),
            PrevAction::ScrollVertical => self.scroll_vertical_by(-VERTICAL_SCROLL_STEP_FRAC),
            PrevAction::EpubChapterEnd(ch) => self.go_to_epub_chapter(ch, true),
            PrevAction::GoToPage(target) => self.go_to_page(target),
        }
    }

    pub(super) fn sync_epub_images(&mut self) {
        let generation = self.generation;
        let target_h = self.viewport_height_px.clamp(1600, MAX_TEX_DIM);
        let ActiveDocument::Epub(epub) = &mut self.doc else {
            return;
        };

        let current_imgs = epub.prioritized_current_images(generation);

        // Touch already-cached images in the active chapter so LRU eviction keeps them.
        for path in &current_imgs {
            let tick = epub.next_lru_tick();
            if let Some(entry) = epub.textures.get_mut(path) {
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
        if let Some(next_ch) = epub.book.chapters.get(epub.current_chapter + 1) {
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
        if let Some(prev_idx) = epub.current_chapter.checked_sub(1)
            && let Some(prev_ch) = epub.book.chapters.get(prev_idx)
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
        epub.pending_uploads
            .retain(|path, _| window_paths.contains(path));

        let jobs: Vec<EpubImageJob> = ordered
            .into_iter()
            .filter(|path| {
                !epub.textures.contains_key(path) && !epub.pending_uploads.contains_key(path)
            })
            .map(|path| EpubImageJob { path, target_h })
            .collect();

        self.loader.set_epub_jobs(generation, jobs);
    }

    /// Uploads up to `MAX_UPLOADS_PER_FRAME` decoded EPUB images, current chapter first.
    fn upload_pending_epub_textures(&mut self, ctx: &egui::Context) {
        let generation = self.generation;
        let ActiveDocument::Epub(epub) = &mut self.doc else {
            return;
        };
        if epub.pending_uploads.is_empty() {
            return;
        }

        let mut uploaded = 0;
        let current_paths = epub.prioritized_current_images(generation);

        for path in current_paths {
            if uploaded >= MAX_UPLOADS_PER_FRAME {
                break;
            }
            if let Some(color_img) = epub.pending_uploads.remove(&path) {
                upload_one_epub_texture(ctx, generation, epub, path, color_img);
                uploaded += 1;
            }
        }

        while uploaded < MAX_UPLOADS_PER_FRAME && !epub.pending_uploads.is_empty() {
            let Some(path) = epub.pending_uploads.keys().next().cloned() else {
                break;
            };
            if let Some(color_img) = epub.pending_uploads.remove(&path) {
                upload_one_epub_texture(ctx, generation, epub, path, color_img);
                uploaded += 1;
            }
        }

        if !epub.pending_uploads.is_empty() {
            ctx.request_repaint();
        }
    }

    fn can_navigate_sides(&self) -> (bool, bool) {
        let ActiveDocument::Comic(comic) = &self.doc else {
            return (false, false);
        };
        let step = ComicViewState::step_size(self.spread_mode);
        let can_prev = comic.current_page > 0;
        let can_next = comic.current_page + step < comic.total_pages;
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
        if let ActiveDocument::Comic(comic) = &mut self.doc
            && comic.total_pages > 0
        {
            comic.zoom_dirty_since = Some(Instant::now());
        }
    }

    fn update_viewport_and_settle(&mut self, ctx: &egui::Context, viewport_rect: egui::Rect) {
        let ppp = ctx.pixels_per_point();
        let px_w = (viewport_rect.width() * ppp).round() as u32;
        let px_h = (viewport_rect.height() * ppp).round() as u32;

        let width_changed =
            px_w >= MIN_TARGET_H && px_w.abs_diff(self.viewport_width_px) > REDECODE_TOLERANCE_PX;
        let height_changed =
            px_h >= MIN_TARGET_H && px_h.abs_diff(self.viewport_height_px) > REDECODE_TOLERANCE_PX;

        if width_changed {
            self.viewport_width_px = px_w;
        }
        if height_changed {
            self.viewport_height_px = px_h;
        }
        if (self.spread_mode == SpreadMode::Vertical && width_changed)
            || (self.spread_mode != SpreadMode::Vertical && height_changed)
        {
            self.mark_view_dirty();
        }

        let mut should_sync = false;
        if let ActiveDocument::Comic(comic) = &mut self.doc
            && let Some(since) = comic.zoom_dirty_since
        {
            let elapsed = since.elapsed();
            if elapsed >= ZOOM_SETTLE {
                comic.zoom_dirty_since = None;
                should_sync = true;
            } else {
                ctx.request_repaint_after(ZOOM_SETTLE - elapsed);
            }
        }
        if should_sync {
            self.sync_cache();
        }

        if let Some(since) = self.state_dirty_since {
            let elapsed = since.elapsed();
            if elapsed >= STATE_SAVE_DEBOUNCE {
                self.state_dirty_since = None;
                self.save_state();
            } else {
                ctx.request_repaint_after(STATE_SAVE_DEBOUNCE - elapsed);
            }
        }
    }

    fn reset_view(&mut self) {
        let is_vertical = self.spread_mode == SpreadMode::Vertical;
        let changed = match &mut self.doc {
            ActiveDocument::Comic(comic) => {
                if is_vertical && let Some(snap) = comic.vertical_last_anchor {
                    comic.vertical_pending_anchor = Some(VerticalAnchor::KeepPoint {
                        page: snap.focal_page,
                        frac: snap.focal_frac,
                        viewport_y: snap.focal_viewport_y,
                    });
                }
                comic.clear_view_transform()
            }
            _ => false,
        };
        if changed {
            self.sync_cache();
        }
    }

    fn apply_zoom(&mut self, zoom_delta: f32) {
        let sensitivity = self.settings.zoom_sensitivity;
        let is_vertical = self.spread_mode == SpreadMode::Vertical;
        let changed = if let ActiveDocument::Comic(comic) = &mut self.doc {
            let scaled = zoom_delta.powf(sensitivity);
            let next = (comic.zoom * scaled).clamp(0.25, 5.0);
            if (next - comic.zoom).abs() > f32::EPSILON {
                if is_vertical && let Some(snap) = comic.vertical_last_anchor {
                    comic.vertical_pending_anchor = Some(VerticalAnchor::KeepPoint {
                        page: snap.focal_page,
                        frac: snap.focal_frac,
                        viewport_y: snap.focal_viewport_y,
                    });
                }
                comic.zoom = next;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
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

    /// Updates the prefetch queue around `current_page` while keeping distant textures
    /// resident in VRAM until displaced by capacity/budget.
    pub(super) fn sync_cache(&mut self) {
        let generation = self.generation;
        let spread_mode = self.spread_mode;
        let viewport_w = self.viewport_width_px;
        let viewport_h = self.viewport_height_px;
        let vertical_width_pct = self.vertical_width_pct();
        let ActiveDocument::Comic(comic) = &mut self.doc else {
            return;
        };
        if comic.total_pages == 0 {
            return;
        }
        let ahead = comic.dynamic_prefetch_ahead();
        let (min_prefetch, max_prefetch) = comic.prefetch_bounds(spread_mode, ahead);
        let (min_accept, max_accept) = comic.prefetch_bounds(spread_mode, PREFETCH_AHEAD_MAX);

        comic
            .pending_uploads
            .retain(|&idx, _| idx >= min_accept && idx <= max_accept);
        comic
            .page_errors
            .retain(|&idx, _| idx >= min_accept && idx <= max_accept);

        let visible = comic.visible_pages(spread_mode);
        let focus = if spread_mode == SpreadMode::Vertical {
            visible.first().copied().unwrap_or(comic.current_page)
        } else {
            comic.current_page
        };
        comic.textures.evict(focus, &visible);

        let (visible_target, prefetch_target) = if spread_mode == SpreadMode::Vertical {
            let t = TargetSize::FitWidth(target_width_for_zoom(
                viewport_w,
                vertical_width_pct,
                comic.zoom,
            ));
            (t, t)
        } else {
            (
                TargetSize::FitHeight(target_height_for_zoom(viewport_h, comic.zoom)),
                TargetSize::FitHeight(target_height_for_zoom(viewport_h, 1.0)),
            )
        };
        let view_settled = comic.zoom_dirty_since.is_none();

        // Priority order: visible page(s) first, then forward-biased interleaved window.
        let mut priority: Vec<usize> = (min_prefetch..=max_prefetch).collect();
        priority.sort_by_key(|&idx| {
            if visible.contains(&idx) {
                (0usize, idx.abs_diff(focus), 0u8)
            } else if idx >= focus {
                (1usize, (idx - focus) * 2, 0u8)
            } else {
                (1usize, (focus - idx) * 3 + 1, 1u8)
            }
        });

        let mut jobs = Vec::with_capacity(priority.len());
        for idx in priority {
            if comic.page_errors.contains_key(&idx) {
                continue;
            }
            let is_visible = visible.contains(&idx);
            let target = if is_visible {
                visible_target
            } else {
                prefetch_target
            };

            let existing = comic
                .pending_uploads
                .get(&idx)
                .map(|p| (p.target, p.src_size))
                .or_else(|| comic.textures.get(idx).map(|c| (c.target, c.src_size)));

            let should_request = match existing {
                // Uncached pages decode immediately (never held back by zoom settle).
                None => true,
                // Already-decoded visible pages re-decode after zoom/resize settles.
                Some((have_target, src_size)) => {
                    is_visible && view_settled && needs_redecode_dims(have_target, src_size, target)
                }
            };

            if should_request {
                jobs.push(PageJob { index: idx, target });
            }
        }

        self.loader.set_jobs(generation, focus, jobs);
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
                    page_dims,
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
                        if !self.cjk_fonts_loaded && fonts::has_cjk_chars(&title) {
                            fonts::ensure_cjk_fallback_font(ctx, &mut self.cjk_fonts_loaded);
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                            "{title} — Komaz"
                        )));
                    }
                    let start_page = self.pending_resume_page.take().unwrap_or(0);
                    self.pending_resume_block = None;
                    self.resume_target = None;
                    self.status_msg = None;
                    self.doc = ActiveDocument::Comic(Box::new(ComicViewState::new(
                        path,
                        total_pages,
                        start_page,
                        self.spread_mode,
                        page_dims,
                    )));
                    self.sync_cache();
                    self.save_state();
                }
                WorkerEvent::PageReady {
                    index,
                    target,
                    src_size,
                    images,
                    ..
                } => {
                    let spread_mode = self.spread_mode;
                    let viewport_w = self.viewport_width_px;
                    let viewport_h = self.viewport_height_px;
                    let vertical_width_pct = self.vertical_width_pct();
                    let ActiveDocument::Comic(comic) = &mut self.doc else {
                        continue;
                    };
                    comic.page_errors.remove(&index);
                    comic.record_page_dims(index, src_size);

                    if comic.total_pages == 0 {
                        continue;
                    }
                    let (min_accept, max_accept) =
                        comic.prefetch_bounds(spread_mode, PREFETCH_AHEAD_MAX);
                    if index < min_accept || index > max_accept {
                        continue;
                    }

                    // Ignore stale arrivals if we already have an equal or closer resolution.
                    let desired = comic.desired_target(
                        index,
                        spread_mode,
                        viewport_w,
                        viewport_h,
                        vertical_width_pct,
                    );
                    let incoming_dist = resolution_distance(target, desired, src_size);
                    if let Some(existing) = comic.textures.get(index)
                        && resolution_distance(existing.target, desired, src_size) <= incoming_dist
                    {
                        continue;
                    }
                    if let Some(pending) = comic.pending_uploads.get(&index)
                        && resolution_distance(pending.target, desired, src_size) <= incoming_dist
                    {
                        continue;
                    }

                    comic.pending_uploads.insert(
                        index,
                        PendingUpload {
                            target,
                            src_size,
                            images,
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
                    let spread_mode = self.spread_mode;
                    if let ActiveDocument::Comic(comic) = &mut self.doc
                        && comic.total_pages > 0
                    {
                        let (min_accept, max_accept) =
                            comic.prefetch_bounds(spread_mode, PREFETCH_AHEAD_MAX);
                        if index >= min_accept && index <= max_accept {
                            comic.page_errors.insert(index, message);
                        }
                    }
                }
                WorkerEvent::EpubOpened { path, book, .. } => {
                    if !self.cjk_fonts_loaded
                        && (book.has_cjk || fonts::has_cjk_chars(&path.to_string_lossy()))
                    {
                        fonts::ensure_cjk_fallback_font(ctx, &mut self.cjk_fonts_loaded);
                    }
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
                    let start_ch = self.pending_resume_page.take().unwrap_or(0);
                    let start_block = self.pending_resume_block.take().unwrap_or(0);
                    self.resume_target = None;
                    self.status_msg = None;
                    self.doc = ActiveDocument::Epub(Box::new(EpubViewState::new(
                        path,
                        book,
                        start_ch,
                        start_block,
                    )));
                    self.sync_epub_images();
                    self.save_state();
                }
                WorkerEvent::EpubImageReady { path, image, .. } => {
                    if let ActiveDocument::Epub(epub) = &mut self.doc
                        && !epub.textures.contains_key(&path)
                    {
                        epub.pending_uploads.insert(path, image);
                    }
                }
                WorkerEvent::EpubImageError { path, message, .. } => {
                    if let ActiveDocument::Epub(epub) = &mut self.doc {
                        epub.pending_uploads.remove(&path);
                        let last_used = epub.next_lru_tick();
                        epub.insert_texture_state(
                            path,
                            EpubImageState::Failed { message, last_used },
                        );
                    }
                }
            }
        }
    }

    /// Uploads up to `MAX_UPLOADS_PER_FRAME` decoded pages to the GPU, visible pages first.
    fn upload_pending_textures(&mut self, ctx: &egui::Context) {
        let generation = self.generation;
        let spread_mode = self.spread_mode;
        let ActiveDocument::Comic(comic) = &mut self.doc else {
            return;
        };
        if comic.pending_uploads.is_empty() || comic.total_pages == 0 {
            return;
        }

        let visible = comic.visible_pages(spread_mode);
        let mut uploaded = 0;

        for idx in visible {
            if uploaded >= MAX_UPLOADS_PER_FRAME {
                break;
            }
            if let Some(pending) = comic.pending_uploads.remove(&idx) {
                upload_one_comic_texture(ctx, generation, spread_mode, comic, idx, pending);
                uploaded += 1;
            }
        }

        while uploaded < MAX_UPLOADS_PER_FRAME && !comic.pending_uploads.is_empty() {
            let cur = comic.current_page;
            let next_idx = comic.pending_uploads.keys().copied().min_by_key(|&idx| {
                if idx >= cur {
                    (idx - cur) * 2
                } else {
                    (cur - idx) * 2 + 1
                }
            });

            let Some(idx) = next_idx else {
                break;
            };
            if let Some(pending) = comic.pending_uploads.remove(&idx) {
                upload_one_comic_texture(ctx, generation, spread_mode, comic, idx, pending);
                uploaded += 1;
            }
        }

        if !comic.pending_uploads.is_empty() {
            ctx.request_repaint();
        }
    }

    fn go_to_last_page(&mut self) {
        enum LastAction {
            None,
            EpubEnd(usize),
            ComicPage(usize),
            VerticalBottom,
        }

        let spread_mode = self.spread_mode;
        let action = match &mut self.doc {
            ActiveDocument::Epub(epub) if epub.total_chapters() > 0 => {
                LastAction::EpubEnd(epub.total_chapters() - 1)
            }
            ActiveDocument::Comic(comic) if comic.total_pages > 0 => {
                let last = comic.total_pages - 1;
                if spread_mode == SpreadMode::Vertical {
                    comic.current_page = last;
                    comic.vertical_visible_range = (last, last);
                    comic.vertical_pending_scroll_y = None;
                    comic.vertical_pending_anchor = Some(VerticalAnchor::Bottom);
                    LastAction::VerticalBottom
                } else {
                    LastAction::ComicPage(last)
                }
            }
            _ => LastAction::None,
        };

        match action {
            LastAction::None => {}
            LastAction::EpubEnd(last) => self.go_to_epub_chapter(last, true),
            LastAction::ComicPage(last) => self.go_to_page(last),
            LastAction::VerticalBottom => {
                self.mark_state_dirty();
                self.sync_cache();
            }
        }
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

        let rtl_active =
            !self.doc.is_epub() && self.spread_mode != SpreadMode::Vertical && self.rtl_mode;
        let actions = hotkeys::poll_actions(ctx, rtl_active);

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
                Action::ScrollUp
                    if !self.doc.is_epub() && self.spread_mode == SpreadMode::Vertical =>
                {
                    self.scroll_vertical_by(-VERTICAL_LINE_STEP_FRAC);
                }
                Action::ScrollDown
                    if !self.doc.is_epub() && self.spread_mode == SpreadMode::Vertical =>
                {
                    self.scroll_vertical_by(VERTICAL_LINE_STEP_FRAC);
                }
                Action::ScrollUp | Action::ScrollDown => {}
                Action::FirstPage => self.go_to_page(0),
                Action::LastPage => self.go_to_last_page(),
                Action::ToggleSpread => {
                    if self.doc.is_epub() {
                        self.toggle_epub_columns();
                    } else {
                        self.toggle_spread_mode();
                    }
                }
                Action::ToggleVertical if !self.doc.is_epub() => self.toggle_vertical_mode(),
                Action::ToggleVertical => {}
                Action::ToggleRtl
                    if !self.doc.is_epub() && self.spread_mode != SpreadMode::Vertical =>
                {
                    self.rtl_mode = !self.rtl_mode;
                }
                Action::ToggleRtl => {}
                Action::ToggleHud => self.show_hud = !self.show_hud,
                Action::ToggleFullscreen => self.toggle_fullscreen(ctx),
                Action::ToggleSettings => self.toggle_settings(ctx),
                Action::ToggleAbout => self.toggle_about(ctx),
                Action::Escape => {
                    if let ActiveDocument::Epub(epub) = &mut self.doc
                        && epub.show_toc
                    {
                        epub.show_toc = false;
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
            if self.doc.is_epub() {
                let delta = if zoom_delta > 1.0 { 1.0 } else { -1.0 };
                self.adjust_epub_font_size(delta);
            } else {
                self.apply_zoom(zoom_delta);
            }
        }

        false
    }

    pub(super) fn save_state(&mut self) {
        self.state_dirty_since = None;
        let (last_file, last_page, last_epub_block, last_epub_label) =
            if self.settings.resume_mode == ResumeMode::Off {
                (None, 0, 0, None)
            } else {
                match &self.doc {
                    ActiveDocument::Comic(comic) => {
                        (Some(comic.path.clone()), comic.current_page, 0, None)
                    }
                    ActiveDocument::Epub(epub) => (
                        Some(epub.path.clone()),
                        epub.current_chapter,
                        epub.anchor_block(self.generation),
                        Some(epub.book.resume_section_label(epub.current_chapter)),
                    ),
                    ActiveDocument::Empty => {
                        if let Some(ref target) = self.resume_target {
                            (
                                Some(target.path.clone()),
                                target.page,
                                target.epub_block,
                                target.epub_label.clone(),
                            )
                        } else {
                            (None, 0, 0, None)
                        }
                    }
                }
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

        let toc_open = matches!(&self.doc, ActiveDocument::Epub(e) if e.show_toc);
        let has_items = self.doc.total_items() > 0;
        let dock_slider =
            self.show_hud && self.settings.always_show_slider && has_items && !toc_open;

        if self.show_hud {
            self.draw_top_bar(ui, &ctx, dock_slider);
        } else {
            self.draw_show_hud_overlay(&ctx);
        }

        self.draw_epub_toc(ui);

        let bg_fill = if self.doc.is_epub() {
            self.settings.epub_theme.colors().0
        } else {
            egui::Color32::from_gray(20)
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(bg_fill))
            .show(ui, |ui| {
                if self.doc.is_epub() {
                    self.draw_epub_reader(ui);
                } else if self.spread_mode == SpreadMode::Vertical {
                    self.draw_vertical_reader(ui);
                } else {
                    self.draw_canvas(ui);
                }
            });

        if has_items && !dock_slider && !toc_open {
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

fn target_height_for_zoom(viewport_height_px: u32, zoom: f32) -> u32 {
    let base_h = if viewport_height_px == 0 {
        1080
    } else {
        viewport_height_px
    };
    let h = (base_h as f32 * zoom).round() as u32;
    h.clamp(MIN_TARGET_H, MAX_TEX_DIM)
}

fn target_width_for_zoom(viewport_width_px: u32, width_pct: f32, zoom: f32) -> u32 {
    let base_w = if viewport_width_px == 0 {
        1200
    } else {
        viewport_width_px
    };
    let w = (base_w as f32 * (width_pct / 100.0) * zoom).round() as u32;
    w.clamp(MIN_TARGET_H, MAX_TEX_DIM)
}

fn upload_one_comic_texture(
    ctx: &egui::Context,
    generation: u64,
    spread_mode: SpreadMode,
    comic: &mut ComicViewState,
    index: usize,
    pending: PendingUpload,
) {
    let mut total_w: u32 = 0;
    let mut total_h: u32 = 0;
    let mut vram_bytes: usize = 0;
    let mut textures = Vec::with_capacity(pending.images.len());

    for (tile_idx, image) in pending.images.into_iter().enumerate() {
        let [w, h] = image.size;
        total_w = total_w.max(w as u32);
        total_h = total_h.saturating_add(h as u32);
        vram_bytes = vram_bytes.saturating_add(w.saturating_mul(h).saturating_mul(4));
        let name = if tile_idx == 0 {
            format!("page_{generation}_{index}")
        } else {
            format!("page_{generation}_{index}_t{tile_idx}")
        };
        textures.push(ctx.load_texture(name, image, egui::TextureOptions::LINEAR));
    }

    let visible = comic.visible_pages(spread_mode);
    comic.textures.insert(
        index,
        CachedPage {
            textures,
            size: [total_w, total_h],
            target: pending.target,
            src_size: pending.src_size,
            vram_bytes,
        },
        comic.current_page,
        &visible,
    );
}

fn upload_one_epub_texture(
    ctx: &egui::Context,
    generation: u64,
    epub: &mut EpubViewState,
    path: String,
    color_img: egui::ColorImage,
) {
    let [w, h] = color_img.size;
    let vram_bytes = w.saturating_mul(h).saturating_mul(4);
    let texture = ctx.load_texture(
        format!("epub_{generation}_{path}"),
        color_img,
        egui::TextureOptions::LINEAR,
    );
    let last_used = epub.next_lru_tick();
    epub.insert_texture_state(
        path,
        EpubImageState::Ready {
            texture,
            vram_bytes,
            last_used,
        },
    );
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
