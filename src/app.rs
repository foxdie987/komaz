use crate::cache::{
    CachedPage, PageCache, PendingUpload, REDECODE_TOLERANCE_PX, VRAM_CACHE_MAX_BYTES,
    VRAM_CACHE_MAX_PAGES, needs_redecode_dims,
};
use crate::decode::{self, DecodedPixels, MAX_TEX_DIM};
use crate::epub::{EpubBlock, EpubBook};
use crate::hotkeys::{self, Action};
use crate::loader::{PageJob, PageLoader, WorkerEvent};
use crate::state::{
    AppSettings, AppState, EpubColumns, PageNavMode, PanMode, ReaderTheme, ResumeMode,
};
use fast_image_resize::Resizer;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Prefetch window around `current_page` (aligned with `archive.rs` stream lookahead).
const PREFETCH_BEHIND: usize = 4;
const PREFETCH_AHEAD_BASE: usize = 6;
const PREFETCH_AHEAD_MAX: usize = 12;
const RAPID_NAV_WINDOW: Duration = Duration::from_millis(800);
const MAX_UPLOADS_PER_FRAME: usize = 2;

const MIN_TARGET_H: u32 = 256;
const ZOOM_SETTLE: Duration = Duration::from_millis(150);

const GITHUB_URL: &str = env!("CARGO_PKG_REPOSITORY");

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpreadMode {
    Single,
    Double,
}
struct EpubPageLayout {
    generation: u64,
    chapter: usize,
    col_w_px: u32,
    col_h_px: u32,
    font_size_tenths: u32,
    line_height_hundredths: u32,
    loaded_images: usize,
    columns: Vec<Vec<usize>>,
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
    resume_target: Option<(PathBuf, usize)>,
    epub_book: Option<EpubBook>,
    epub_textures: HashMap<String, Option<egui::TextureHandle>>,
    show_toc: bool,
    epub_scroll_to_top: bool,
    epub_spread: usize,
    epub_jump_to_last_spread: bool,
    epub_layout_cache: Option<EpubPageLayout>,
}

impl CbzApp {
    pub fn new(ctx: egui::Context, initial_file: Option<PathBuf>) -> Self {
        install_system_fallback_fonts(&ctx);
        let state = AppState::load();
        let resume_mode = state.settings.resume_mode;
        let resume_target = state.last_file.map(|path| (path, state.last_page));

        let loader = PageLoader::spawn(ctx);
        let mut app = Self {
            loader,
            generation: 0,
            current_file: None,
            total_pages: 0,
            current_page: 0,
            pending_resume_page: None,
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
            show_toc: false,
            epub_scroll_to_top: false,
            epub_spread: 0,
            epub_jump_to_last_spread: false,
            epub_layout_cache: None,
        };

        if let Some(path) = initial_file {
            app.open_file(path);
        } else if let Some((path, page)) = resume_target {
            match resume_mode {
                ResumeMode::Auto => app.open_file_at(path, page),
                ResumeMode::Prompt => app.resume_target = Some((path, page)),
                ResumeMode::Off => {}
            }
        }
        app
    }

    fn open_file(&mut self, path: PathBuf) {
        self.open_file_at(path, 0);
    }

    fn open_file_at(&mut self, path: PathBuf, start_page: usize) {
        self.generation = self.generation.wrapping_add(1);
        self.textures.clear();
        self.pending_uploads.clear();
        self.page_errors.clear();
        self.current_file = None;
        self.total_pages = 0;
        self.current_page = 0;
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
        self.zoom_dirty_since = None;
        self.pending_resume_page = Some(start_page);
        self.status_msg = Some(format!("Loading {}...", path.display()));
        self.loader.open(self.generation, path);
        self.epub_book = None;
        self.epub_textures.clear();
        self.show_toc = false;
        self.epub_scroll_to_top = false;
        self.nav_times.clear();
        self.epub_spread = 0;
        self.epub_jump_to_last_spread = false;
        self.epub_layout_cache = None;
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
        self.reset_view();
        self.sync_cache();
    }

    fn is_epub_mode(&self) -> bool {
        self.epub_book.is_some()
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

    fn is_epub_two_col(&self) -> bool {
        self.is_epub_mode() && self.settings.epub_columns == EpubColumns::Double
    }

    fn toggle_epub_columns(&mut self) {
        self.settings.epub_columns = self.settings.epub_columns.toggle();
        self.epub_spread = 0;
        self.epub_jump_to_last_spread = false;
        self.epub_layout_cache = None;
        self.epub_scroll_to_top = true;
    }

    fn epub_total_spreads(&self) -> usize {
        self.epub_layout_cache
            .as_ref()
            .map(|c| c.columns.len().div_ceil(2).max(1))
            .unwrap_or(1)
    }

    fn go_to_epub_chapter(&mut self, chapter: usize, jump_to_end: bool) {
        if self.total_pages == 0 {
            return;
        }
        let target = chapter.min(self.total_pages - 1);
        if target != self.current_page {
            self.current_page = target;
            self.epub_textures.clear();
            self.epub_scroll_to_top = true;
            self.epub_spread = 0;
            self.epub_jump_to_last_spread = jump_to_end;
            self.epub_layout_cache = None;
        }
    }

    fn go_to_page(&mut self, page: usize) {
        if self.total_pages == 0 {
            return;
        }
        let target = self.normalize_page(page);
        if target != self.current_page {
            self.current_page = target;
            if self.is_epub_mode() {
                self.epub_textures.clear();
                self.epub_scroll_to_top = true;
            } else {
                self.nav_times.push_back(Instant::now());
                self.reset_view();
                self.sync_cache();
            }
        }
    }

    fn next_page(&mut self) {
        if self.is_epub_two_col() {
            let total_spreads = self.epub_total_spreads();
            if self.epub_spread + 1 < total_spreads {
                self.epub_spread += 1;
                return;
            }
        }
        self.go_to_page(self.current_page.saturating_add(self.step_size()));
    }

    fn prev_page(&mut self) {
        if self.is_epub_two_col() {
            if self.epub_spread > 0 {
                self.epub_spread -= 1;
                return;
            }
            if self.current_page > 0 {
                self.go_to_epub_chapter(self.current_page - 1, true);
            }
            return;
        }
        self.go_to_page(self.current_page.saturating_sub(self.step_size()));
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
        if self.total_pages > 0 {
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

    fn reset_view(&mut self) {
        let zoom_changed = (self.zoom - 1.0).abs() > f32::EPSILON;
        self.zoom = 1.0;
        self.pan = egui::Vec2::ZERO;
        if zoom_changed {
            self.mark_view_dirty();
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
        if self.total_pages == 0 {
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
                    self.current_page = self.normalize_page(start_page);
                    self.status_msg = None;
                    self.sync_cache();
                }
                WorkerEvent::PageReady {
                    index,
                    target_h,
                    src_size,
                    image,
                    ..
                } => {
                    self.page_errors.remove(&index);

                    if self.total_pages == 0 {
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
                    self.pending_resume_page = None;
                    self.status_msg = Some(message);
                }
                WorkerEvent::PageError { index, message, .. } => {
                    if self.total_pages > 0 {
                        let (min_accept, max_accept) = self.prefetch_bounds(PREFETCH_AHEAD_MAX);
                        if index >= min_accept && index <= max_accept {
                            self.page_errors.insert(index, message);
                        }
                    }
                }
                WorkerEvent::EpubOpened { path, book, .. } => {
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
                    self.epub_book = Some(*book);
                    self.epub_textures.clear();
                    let start_ch = self.pending_resume_page.take().unwrap_or(0);
                    self.current_page = self.normalize_page(start_ch);
                    self.epub_scroll_to_top = true;
                    self.status_msg = None;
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

    fn handle_input(&mut self, ctx: &egui::Context) {
        // Drag-and-drop a CBZ anywhere onto the window.
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(path) = dropped
            .into_iter()
            .map(|f| f.path().to_path_buf())
            .find(|p| is_supported_archive(p))
        {
            self.open_file(path);
        }

        // Inside `handle_input`, pass `false` for rtl_mode when reading reflowable EPUB:
        let actions = hotkeys::poll_actions(ctx, !self.is_epub_mode() && self.rtl_mode);

        // If Settings or About is open, let Esc close them and pause page hotkeys.
        if self.show_about || self.show_settings {
            if actions.contains(&Action::Escape) {
                self.show_about = false;
                self.show_settings = false;
            }
            if actions.contains(&Action::ToggleAbout) {
                self.show_about = !self.show_about;
                self.show_settings = false;
            }
            if actions.contains(&Action::ToggleSettings) {
                self.show_settings = !self.show_settings;
                self.show_about = false;
            }
            return;
        }

        for action in actions {
            match action {
                Action::Open => self.pick_file(),
                Action::NextPage => self.next_page(),
                Action::PrevPage => self.prev_page(),
                Action::FirstPage => self.go_to_page(0),
                Action::LastPage if self.total_pages > 0 => self.go_to_page(self.total_pages - 1),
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
                Action::ToggleSettings => {
                    self.show_settings = true;
                    self.show_about = false;
                }
                Action::ToggleAbout => self.show_about = true,
                Action::Escape => {
                    if self.is_fullscreen(ctx) {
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
                self.settings.epub_font_size =
                    (self.settings.epub_font_size + delta).clamp(12.0, 36.0);
            } else {
                self.apply_zoom(zoom_delta);
            }
        }
    }

    fn draw_canvas(&mut self, ui: &mut egui::Ui) {
        if self.total_pages == 0 {
            let rect = ui.max_rect();
            ui.vertical_centered(|ui| {
                ui.add_space((rect.height() * 0.42).max(20.0));
                let msg = self.status_msg.as_deref().unwrap_or(
                    "Drop a comic or book (.cbz, .cbr, .cb7, .pdf, .epub) here or press Ctrl+O to open",
                );
                ui.label(
                    egui::RichText::new(msg)
                        .size(18.0)
                        .color(egui::Color32::LIGHT_GRAY),
                );

                if self.status_msg.is_none()
                    && self.settings.resume_mode != ResumeMode::Off
                    && let Some((path, page)) = self.resume_target.clone()
                {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("last comic");

                    ui.add_space(16.0);
                    let btn = egui::Button::new(
                        egui::RichText::new(format!(
                            "Continue reading: {name} (Page {})",
                            page + 1
                        ))
                        .size(15.0),
                    )
                    .min_size(egui::vec2(0.0, 34.0));

                    if ui
                        .add(btn)
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        self.open_file_at(path, page);
                    }
                }
            });
            return;
        }

        // If any visible page failed to decode, display the error with a Retry button.
        let failed: Vec<usize> = self
            .visible_pages()
            .into_iter()
            .filter(|idx| self.page_errors.contains_key(idx))
            .collect();

        if !failed.is_empty() {
            let rect = ui.max_rect();
            ui.vertical_centered(|ui| {
                ui.add_space((rect.height() * 0.42).max(20.0));
                for &idx in &failed {
                    if let Some(err) = self.page_errors.get(&idx) {
                        ui.colored_label(
                            egui::Color32::LIGHT_RED,
                            format!("Page {}: {err}", idx + 1),
                        );
                    }
                }
                ui.add_space(8.0);
                if ui.button("Retry").clicked() {
                    for &idx in &failed {
                        self.page_errors.remove(&idx);
                    }
                    self.sync_cache();
                }
            });
            self.draw_nav_arrows(ui, rect, !self.show_about && !self.show_settings);
            return;
        }

        let sense = match self.settings.page_nav_mode {
            PageNavMode::ClickZones => egui::Sense::HOVER | egui::Sense::CLICK | egui::Sense::DRAG,
            PageNavMode::ArrowButtons => egui::Sense::HOVER | egui::Sense::DRAG,
        };
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), sense);

        if (response.clicked() || response.drag_started())
            && let Some(id) = ui.ctx().memory(|m| m.focused())
        {
            ui.ctx().memory_mut(|m| m.surrender_focus(id));
        }

        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        let can_pan = match self.settings.pan_mode {
            PanMode::CtrlDrag => ctrl_held,
            PanMode::Drag => true,
        };
        if response.dragged() && can_pan {
            self.pan += response.drag_delta();
        }

        if self.settings.page_nav_mode == PageNavMode::ClickZones {
            self.handle_click_zones(ui, rect, &response, ctrl_held);
        }

        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        let painter = ui.painter_at(rect);

        match self.spread_mode {
            SpreadMode::Single => {
                if let Some(cached) = self.textures.get(self.current_page) {
                    let tex = &cached.texture;
                    let img_size = fit_size(tex.size_vec2(), rect.size()) * self.zoom;
                    self.pan = clamp_pan(self.pan, img_size, rect.size());
                    let img_rect = egui::Rect::from_center_size(rect.center() + self.pan, img_size);
                    painter.image(tex.id(), img_rect, uv, egui::Color32::WHITE);
                } else {
                    draw_loading(&painter, rect);
                }
            }
            SpreadMode::Double => {
                let first = self.textures.get(self.current_page).map(|c| &c.texture);
                let second = self.textures.get(self.current_page + 1).map(|c| &c.texture);

                match (first, second) {
                    (Some(first_tex), Some(second_tex)) => {
                        let (l_tex, r_tex) = if self.rtl_mode {
                            (second_tex, first_tex)
                        } else {
                            (first_tex, second_tex)
                        };

                        let gap = 6.0;
                        let l_sz = l_tex.size_vec2();
                        let r_sz = r_tex.size_vec2();

                        let norm_l_w = l_sz.x / l_sz.y;
                        let norm_r_w = r_sz.x / r_sz.y;
                        let combined_aspect = norm_l_w + norm_r_w;

                        let avail = egui::vec2((rect.width() - gap).max(1.0), rect.height());
                        let base_h = (avail.y).min(avail.x / combined_aspect) * self.zoom;
                        let l_draw = egui::vec2(norm_l_w * base_h, base_h);
                        let r_draw = egui::vec2(norm_r_w * base_h, base_h);
                        let total_w = l_draw.x + gap + r_draw.x;

                        self.pan = clamp_pan(self.pan, egui::vec2(total_w, base_h), rect.size());
                        let center = rect.center() + self.pan;
                        let left_x = center.x - total_w * 0.5;
                        let top_y = center.y - base_h * 0.5;

                        let l_rect = egui::Rect::from_min_size(egui::pos2(left_x, top_y), l_draw);
                        let r_rect = egui::Rect::from_min_size(
                            egui::pos2(left_x + l_draw.x + gap, top_y),
                            r_draw,
                        );

                        painter.image(l_tex.id(), l_rect, uv, egui::Color32::WHITE);
                        painter.image(r_tex.id(), r_rect, uv, egui::Color32::WHITE);
                    }
                    (Some(first_tex), None) if self.current_page + 1 >= self.total_pages => {
                        let img_size = fit_size(first_tex.size_vec2(), rect.size()) * self.zoom;
                        self.pan = clamp_pan(self.pan, img_size, rect.size());
                        let img_rect =
                            egui::Rect::from_center_size(rect.center() + self.pan, img_size);
                        painter.image(first_tex.id(), img_rect, uv, egui::Color32::WHITE);
                    }
                    _ => draw_loading(&painter, rect),
                }
            }
        }

        // Draw hover-only left/right navigation arrows when Arrow Buttons mode is selected.
        if self.settings.page_nav_mode == PageNavMode::ArrowButtons {
            self.draw_nav_arrows(
                ui,
                rect,
                !response.dragged() && !self.show_about && !self.show_settings,
            );
        }
    }

    fn handle_click_zones(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        response: &egui::Response,
        ctrl_held: bool,
    ) {
        if self.total_pages <= 1
            || self.show_about
            || self.show_settings
            || self.dragging_slider
            || ctrl_held
            || response.dragged()
            || response.drag_stopped()
        {
            return;
        }

        // Left 35% and right 35% flip pages; middle 30% stays neutral.
        let zone_w = rect.width() * 0.35;
        let (can_left, can_right) = self.can_navigate_sides();

        if response.hovered()
            && let Some(pos) = response.hover_pos()
        {
            let in_left = can_left && pos.x <= rect.left() + zone_w;
            let in_right = can_right && pos.x >= rect.right() - zone_w;
            if in_left || in_right {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        if response.clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            if can_left && pos.x <= rect.left() + zone_w {
                self.navigate_left();
            } else if can_right && pos.x >= rect.right() - zone_w {
                self.navigate_right();
            }
        }
    }

    fn draw_nav_arrows(&mut self, ui: &mut egui::Ui, rect: egui::Rect, allow_hover: bool) {
        if !allow_hover || self.total_pages <= 1 {
            return;
        }
        let Some(pos) = ui.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()))
        else {
            return;
        };
        if !rect.contains(pos) {
            return;
        }

        let zone_w = 90.0_f32.min(rect.width() * 0.2);
        let (can_left, can_right) = self.can_navigate_sides();

        // Left edge hover zone
        if can_left && pos.x <= rect.left() + zone_w {
            let center = egui::pos2(rect.left() + 36.0, rect.center().y);
            if draw_arrow_button(ui.ctx(), center, true, "nav_left_overlay") {
                self.navigate_left();
            }
        }

        // Right edge hover zone
        if can_right && pos.x >= rect.right() - zone_w {
            let center = egui::pos2(rect.right() - 36.0, rect.center().y);
            if draw_arrow_button(ui.ctx(), center, false, "nav_right_overlay") {
                self.navigate_right();
            }
        }
    }

    fn draw_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }

        let mut open = self.show_settings;
        let mut close_clicked = false;

        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([20.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Zoom sensitivity:");
                        ui.add(
                            egui::Slider::new(&mut self.settings.zoom_sensitivity, 0.25..=3.0)
                                .step_by(0.05)
                                .suffix("x"),
                        );
                        ui.end_row();

                        ui.label("Pan control:");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.settings.pan_mode,
                                PanMode::CtrlDrag,
                                "Ctrl + Mouse Drag",
                            );
                            ui.radio_value(
                                &mut self.settings.pan_mode,
                                PanMode::Drag,
                                "Mouse Drag",
                            );
                        });
                        ui.end_row();

                        ui.label("Page navigation:");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.settings.page_nav_mode,
                                PageNavMode::ClickZones,
                                "Click Zones",
                            );
                            ui.radio_value(
                                &mut self.settings.page_nav_mode,
                                PageNavMode::ArrowButtons,
                                "Arrow Buttons",
                            );
                        });
                        ui.end_row();

                        ui.label("Page slider:");
                        ui.checkbox(&mut self.settings.always_show_slider, "Always show");
                        ui.end_row();

                        ui.label("Resume reading:");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.settings.resume_mode,
                                ResumeMode::Prompt,
                                "Ask on startup",
                            );
                            ui.radio_value(
                                &mut self.settings.resume_mode,
                                ResumeMode::Auto,
                                "Auto-resume",
                            );
                            ui.radio_value(&mut self.settings.resume_mode, ResumeMode::Off, "Off");
                        });
                        ui.end_row();

                        ui.label("EPUB theme:");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.settings.epub_theme,
                                ReaderTheme::Dark,
                                "Dark",
                            );
                            ui.radio_value(
                                &mut self.settings.epub_theme,
                                ReaderTheme::Sepia,
                                "Sepia",
                            );
                            ui.radio_value(
                                &mut self.settings.epub_theme,
                                ReaderTheme::Light,
                                "Light",
                            );
                        });
                        ui.end_row();

                        ui.label("EPUB font size:");
                        ui.add(
                            egui::Slider::new(&mut self.settings.epub_font_size, 12.0..=36.0)
                                .step_by(1.0)
                                .suffix(" pt"),
                        );
                        ui.end_row();

                        ui.label("EPUB line spacing:");
                        ui.add(
                            egui::Slider::new(&mut self.settings.epub_line_height, 1.2..=2.2)
                                .step_by(0.05)
                                .suffix("x"),
                        );
                        ui.end_row();

                        ui.label("EPUB layout:");
                        ui.horizontal(|ui| {
                            let prev = self.settings.epub_columns;
                            ui.radio_value(
                                &mut self.settings.epub_columns,
                                EpubColumns::Single,
                                "1 Column",
                            );
                            ui.radio_value(
                                &mut self.settings.epub_columns,
                                EpubColumns::Double,
                                "2 Columns",
                            );
                            if self.settings.epub_columns != prev {
                                self.epub_spread = 0;
                                self.epub_layout_cache = None;
                            }
                        });
                        ui.end_row();

                        ui.label("EPUB column width:");
                        ui.add(
                            egui::Slider::new(&mut self.settings.epub_max_width, 800.0..=1500.0)
                                .step_by(20.0)
                                .suffix(" px"),
                        );
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Reset Defaults").clicked() {
                        self.settings = AppSettings::default();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button(format!(
                                "Close ({})",
                                hotkeys::primary_label(Action::Escape)
                            ))
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    });
                });
            });

        self.show_settings = open && !close_clicked;
    }

    fn draw_about_window(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }

        let mut open = self.show_about;
        let mut close_clicked = false;

        egui::Window::new("About Komaz")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.heading("Komaz");
                ui.horizontal(|ui| {
                    ui.strong(format!("Version {}", env!("CARGO_PKG_VERSION")));
                });
                ui.add_space(4.0);
                ui.label(
                    "A lightweight, native comic & light novel reader (CBZ / CBR / CB7 / PDF / EPUB) built with Rust and egui.",
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label("Find Komaz useful? Consider leaving a star on");
                    ui.hyperlink_to("GitHub", GITHUB_URL);
                    ui.label("!");
                });

                ui.separator();
                ui.strong("Hotkeys");
                ui.add_space(4.0);

                egui::Grid::new("about_hotkeys")
                    .num_columns(2)
                    .striped(true)
                    .spacing([20.0, 6.0])
                    .show(ui, |ui| {
                        let ctrl_pan = self.settings.pan_mode == PanMode::CtrlDrag;
                        let click_zones =
                            self.settings.page_nav_mode == PageNavMode::ClickZones;
                        for (key, desc) in hotkeys::about_rows(ctrl_pan, click_zones) {
                            ui.monospace(key);
                            ui.label(desc);
                            ui.end_row();
                        }
                    });

                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(format!(
                            "Close ({})",
                            hotkeys::primary_label(Action::Escape)
                        ))
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });

        self.show_about = open && !close_clicked;
    }

    fn draw_page_slider(&mut self, ui: &mut egui::Ui) -> bool {
        ui.horizontal(|ui| {
            let mut page_display = self.current_page + 1;
            let slider =
                egui::Slider::new(&mut page_display, 1..=self.total_pages).show_value(false);

            ui.spacing_mut().slider_width = (ui.available_width() - 130.0).max(80.0);
            let resp = ui.add(slider);
            if resp.changed() {
                self.go_to_page(page_display - 1);
            }

            let page_label = if self.is_epub_mode() {
                format!("Ch. {} / {}", self.current_page + 1, self.total_pages)
            } else {
                match self.spread_mode {
                    SpreadMode::Double if self.current_page + 1 < self.total_pages => {
                        format!(
                            "{}-{} / {}",
                            self.current_page + 1,
                            self.current_page + 2,
                            self.total_pages
                        )
                    }
                    _ => format!("{} / {}", self.current_page + 1, self.total_pages),
                }
            };
            ui.label(page_label);
            resp.dragged()
        })
        .inner
    }

    fn save_state(&self) {
        let (last_file, last_page) = if self.settings.resume_mode == ResumeMode::Off {
            (None, 0)
        } else if let Some(ref file) = self.current_file {
            (Some(file.clone()), self.current_page)
        } else if let Some((ref file, page)) = self.resume_target {
            (Some(file.clone()), page)
        } else {
            (None, 0)
        };

        let state = AppState {
            settings: self.settings.clone(),
            last_file,
            last_page,
        };
        state.save();
    }

    fn ensure_epub_chapter_images(&mut self, ctx: &egui::Context) {
        let Some(book) = self.epub_book.as_ref() else {
            return;
        };
        let Some(chapter) = book.chapters.get(self.current_page) else {
            return;
        };

        let missing: Vec<String> = chapter
            .blocks
            .iter()
            .filter_map(|b| match b {
                EpubBlock::Image { path } if !self.epub_textures.contains_key(path) => {
                    Some(path.clone())
                }
                _ => None,
            })
            .collect();

        if missing.is_empty() {
            return;
        }

        let mut resizer = Resizer::new();
        for img_path in missing {
            let tex = book
                .read_resource(&img_path)
                .ok()
                .and_then(|bytes| decode::decode_and_downscale(&bytes, 0, 1600, &mut resizer).ok())
                .map(|decoded| {
                    let size = [decoded.width as usize, decoded.height as usize];
                    let color_img = match decoded.pixels {
                        DecodedPixels::Luma8(buf) => egui::ColorImage::from_gray(size, &buf),
                        DecodedPixels::Rgb8(buf) => egui::ColorImage::from_rgb(size, &buf),
                        DecodedPixels::Rgba8(buf) => {
                            egui::ColorImage::from_rgba_unmultiplied(size, &buf)
                        }
                    };
                    ctx.load_texture(
                        format!("epub_{}_{img_path}", self.generation),
                        color_img,
                        egui::TextureOptions::LINEAR,
                    )
                });
            self.epub_textures.insert(img_path, tex);
        }
    }

    fn draw_epub_toc(&mut self, ui: &mut egui::Ui) {
        if !self.show_toc || !self.is_epub_mode() {
            return;
        }

        let mut selected: Option<usize> = None;
        let current = self.current_page;

        egui::Panel::left("epub_toc")
            .default_size(240.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.strong("Chapters");
                ui.separator();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(book) = self.epub_book.as_ref() {
                        for (idx, chapter) in book.chapters.iter().enumerate() {
                            if ui
                                .selectable_label(idx == current, &chapter.title)
                                .clicked()
                            {
                                selected = Some(idx);
                            }
                        }
                    }
                });
            });

        if let Some(idx) = selected {
            self.go_to_page(idx);
        }
    }

    fn ensure_epub_layout(
        &mut self,
        ui: &egui::Ui,
        col_w: f32,
        col_h: f32,
        font_size: f32,
        line_height: f32,
        body_color: egui::Color32,
        heading_color: egui::Color32,
    ) {
        let col_w_px = col_w.round() as u32;
        let col_h_px = col_h.round() as u32;
        let font_size_tenths = (font_size * 10.0).round() as u32;
        let line_height_hundredths = (self.settings.epub_line_height * 100.0).round() as u32;
        let loaded_images = self.epub_textures.len();

        let cache_valid = self.epub_layout_cache.as_ref().is_some_and(|c| {
            c.generation == self.generation
                && c.chapter == self.current_page
                && c.col_w_px == col_w_px
                && c.col_h_px == col_h_px
                && c.font_size_tenths == font_size_tenths
                && c.line_height_hundredths == line_height_hundredths
                && c.loaded_images == loaded_images
        });

        if cache_valid {
            return;
        }

        let mut columns: Vec<Vec<usize>> = Vec::new();
        if let Some(book) = self.epub_book.as_ref()
            && let Some(chapter) = book.chapters.get(self.current_page)
        {
            let max_img_h = (col_h * 0.92).max(200.0);
            let mut cur_col: Vec<usize> = Vec::new();
            let mut used_h: f32 = 0.0;

            for (idx, block) in chapter.blocks.iter().enumerate() {
                let h = measure_epub_block_height(
                    ui,
                    block,
                    &self.epub_textures,
                    col_w,
                    max_img_h,
                    font_size,
                    line_height,
                    body_color,
                    heading_color,
                );
                if !cur_col.is_empty() && used_h + h > col_h {
                    columns.push(std::mem::take(&mut cur_col));
                    used_h = 0.0;
                }
                cur_col.push(idx);
                used_h += h;
            }
            if !cur_col.is_empty() {
                columns.push(cur_col);
            }
        }
        if columns.is_empty() {
            columns.push(Vec::new());
        }

        self.epub_layout_cache = Some(EpubPageLayout {
            generation: self.generation,
            chapter: self.current_page,
            col_w_px,
            col_h_px,
            font_size_tenths,
            line_height_hundredths,
            loaded_images,
            columns,
        });
    }

    fn draw_epub_reader(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.ensure_epub_chapter_images(&ctx);

        let (_bg, body_color, heading_color) = self.settings.epub_theme.colors();
        let font_size = self.settings.epub_font_size;
        let line_height = font_size * self.settings.epub_line_height;
        let max_width = self.settings.epub_max_width.clamp(800.0, 1500.0);
        let current = self.current_page;
        let total = self.total_pages;
        let generation = self.generation;

        let avail_w = ui.available_width();
        let avail_h = ui.available_height();
        let use_two_col =
            self.settings.epub_columns == EpubColumns::Double && avail_w >= 640.0;

        if use_two_col {
            let total_w = max_width.min((avail_w - 48.0).max(320.0));
            let side_margin = ((avail_w - total_w) * 0.5).max(16.0);
            let col_gap = 48.0_f32;
            let col_w = ((total_w - col_gap) * 0.5).max(200.0);
            let col_h = (avail_h - 104.0).max(200.0);
            let max_img_h = (col_h * 0.92).max(200.0);

            self.ensure_epub_layout(
                ui,
                col_w,
                col_h,
                font_size,
                line_height,
                body_color,
                heading_color,
            );

            let total_spreads = self.epub_total_spreads();
            if self.epub_jump_to_last_spread {
                self.epub_spread = total_spreads.saturating_sub(1);
                self.epub_jump_to_last_spread = false;
            } else {
                self.epub_spread = self.epub_spread.min(total_spreads.saturating_sub(1));
            }
            let spread = self.epub_spread;

            enum NavCmd {
                PrevSpread,
                NextSpread,
                PrevChapter,
                NextChapter,
            }
            let mut nav_cmd: Option<NavCmd> = None;

            ui.add_space(28.0);
            ui.horizontal(|ui| {
                ui.add_space(side_margin);

                let left_indices = self
                    .epub_layout_cache
                    .as_ref()
                    .and_then(|c| c.columns.get(spread * 2));
                let right_indices = self
                    .epub_layout_cache
                    .as_ref()
                    .and_then(|c| c.columns.get(spread * 2 + 1));

                // Left column
                ui.allocate_ui_with_layout(
                    egui::vec2(col_w, col_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt(("epub_col_l", generation, current, spread))
                            .max_height(col_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(col_w);
                                if let Some(book) = self.epub_book.as_ref()
                                    && let Some(chapter) = book.chapters.get(current)
                                    && let Some(indices) = left_indices
                                {
                                    for &idx in indices {
                                        if let Some(block) = chapter.blocks.get(idx) {
                                            draw_epub_block(
                                                ui,
                                                block,
                                                &self.epub_textures,
                                                col_w,
                                                max_img_h,
                                                font_size,
                                                line_height,
                                                body_color,
                                                heading_color,
                                            );
                                        }
                                    }
                                }
                            });
                    },
                );

                // Subtle center book-gutter divider
                let (gutter_rect, _) =
                    ui.allocate_exact_size(egui::vec2(col_gap, col_h), egui::Sense::hover());
                let mid_x = gutter_rect.center().x;
                let divider_color = egui::Color32::from_rgba_unmultiplied(
                    body_color.r(),
                    body_color.g(),
                    body_color.b(),
                    35,
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(mid_x, gutter_rect.top()),
                        egui::pos2(mid_x, gutter_rect.bottom()),
                    ],
                    egui::Stroke::new(1.0, divider_color),
                );

                // Right column
                ui.allocate_ui_with_layout(
                    egui::vec2(col_w, col_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt(("epub_col_r", generation, current, spread))
                            .max_height(col_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(col_w);
                                if let Some(book) = self.epub_book.as_ref()
                                    && let Some(chapter) = book.chapters.get(current)
                                    && let Some(indices) = right_indices
                                {
                                    for &idx in indices {
                                        if let Some(block) = chapter.blocks.get(idx) {
                                            draw_epub_block(
                                                ui,
                                                block,
                                                &self.epub_textures,
                                                col_w,
                                                max_img_h,
                                                font_size,
                                                line_height,
                                                body_color,
                                                heading_color,
                                            );
                                        }
                                    }
                                }
                            });
                    },
                );
            });

            // Footer navigation bar
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(side_margin);
                ui.allocate_ui_with_layout(
                    egui::vec2(total_w, 32.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if spread > 0 {
                            if ui.button("← Previous Page").clicked() {
                                nav_cmd = Some(NavCmd::PrevSpread);
                            }
                        } else if current > 0 && ui.button("← Previous Chapter").clicked() {
                            nav_cmd = Some(NavCmd::PrevChapter);
                        }

                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if spread + 1 < total_spreads {
                                    if ui.button("Next Page →").clicked() {
                                        nav_cmd = Some(NavCmd::NextSpread);
                                    }
                                } else if current + 1 < total
                                    && ui.button("Next Chapter →").clicked()
                                {
                                    nav_cmd = Some(NavCmd::NextChapter);
                                }

                                ui.with_layout(
                                    egui::Layout::centered_and_justified(
                                        egui::Direction::LeftToRight,
                                    ),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "Ch. {} / {}  •  Spread {} / {}",
                                                current + 1,
                                                total,
                                                spread + 1,
                                                total_spreads
                                            ))
                                            .size(13.0)
                                            .color(body_color),
                                        );
                                    },
                                );
                            },
                        );
                    },
                );
            });

            match nav_cmd {
                Some(NavCmd::PrevSpread) => self.prev_page(),
                Some(NavCmd::NextSpread) => self.next_page(),
                Some(NavCmd::PrevChapter) => self.go_to_epub_chapter(current - 1, true),
                Some(NavCmd::NextChapter) => self.go_to_epub_chapter(current + 1, false),
                None => {}
            }
            return;
        }

        // 1-Column continuous scroll mode
        let mut nav_target: Option<usize> = None;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("epub_scroll", generation, current))
            .auto_shrink([false, false]);
        if self.epub_scroll_to_top {
            scroll = scroll.vertical_scroll_offset(0.0);
            self.epub_scroll_to_top = false;
        }

        scroll.show(ui, |ui| {
            let inner_avail_w = ui.available_width();
            let col_w = max_width.min((inner_avail_w - 48.0).max(240.0));
            let side_margin = ((inner_avail_w - col_w) * 0.5).max(16.0);
            let max_img_h = (ui.ctx().content_rect().height() * 0.85).max(300.0);

            ui.add_space(32.0);
            ui.horizontal(|ui| {
                ui.add_space(side_margin);
                ui.allocate_ui_with_layout(
                    egui::vec2(col_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(col_w);

                        let Some(book) = self.epub_book.as_ref() else {
                            return;
                        };
                        let Some(chapter) = book.chapters.get(current) else {
                            return;
                        };

                        for block in &chapter.blocks {
                            draw_epub_block(
                                ui,
                                block,
                                &self.epub_textures,
                                col_w,
                                max_img_h,
                                font_size,
                                line_height,
                                body_color,
                                heading_color,
                            );
                        }

                        ui.add_space(28.0);
                        ui.separator();
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if current > 0 && ui.button("← Previous Chapter").clicked() {
                                nav_target = Some(current - 1);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if current + 1 < total
                                        && ui.button("Next Chapter →").clicked()
                                    {
                                        nav_target = Some(current + 1);
                                    }
                                },
                            );
                        });
                    },
                );
            });
            ui.add_space(48.0);
        });

        if let Some(target) = nav_target {
            self.go_to_page(target);
        }
    }
}

impl eframe::App for CbzApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let viewport_rect = ui.max_rect();
        self.update_viewport_and_settle(&ctx, viewport_rect);
        self.handle_worker_events(&ctx);
        self.handle_input(&ctx);
        self.upload_pending_textures(&ctx);

        let dock_slider = self.show_hud && self.settings.always_show_slider && self.total_pages > 0;

        if self.show_hud {
            egui::Panel::top("top_bar").show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .button("Open")
                        .on_hover_text(format!(
                            "Open comic archive ({})",
                            hotkeys::primary_label(Action::Open)
                        ))
                        .clicked()
                    {
                        self.pick_file();
                    }

                    ui.separator();

                    if self.is_epub_mode() {
                        if ui
                            .selectable_label(self.show_toc, "Chapters")
                            .on_hover_text("Toggle chapter list")
                            .clicked()
                        {
                            self.show_toc = !self.show_toc;
                        }

                        if ui
                            .button(self.settings.epub_columns.label())
                            .on_hover_text(format!(
                                "Toggle 1-Column / 2-Column layout ({})",
                                hotkeys::primary_label(Action::ToggleSpread)
                            ))
                            .clicked()
                        {
                            self.toggle_epub_columns();
                        }

                        ui.separator();

                        if ui
                            .button("A-")
                            .on_hover_text("Decrease font size")
                            .clicked()
                        {
                            self.settings.epub_font_size =
                                (self.settings.epub_font_size - 1.0).clamp(12.0, 36.0);
                        }
                        ui.label(format!("{}pt", self.settings.epub_font_size.round() as u32));
                        if ui
                            .button("A+")
                            .on_hover_text("Increase font size")
                            .clicked()
                        {
                            self.settings.epub_font_size =
                                (self.settings.epub_font_size + 1.0).clamp(12.0, 36.0);
                        }

                        ui.separator();

                        if ui
                            .button(format!("Theme: {}", self.settings.epub_theme.label()))
                            .on_hover_text("Cycle Dark / Sepia / Light theme")
                            .clicked()
                        {
                            self.settings.epub_theme = self.settings.epub_theme.next();
                        }
                    } else {
                        let spread_label = match self.spread_mode {
                            SpreadMode::Single => "1 Page",
                            SpreadMode::Double => "2 Pages",
                        };
                        if ui
                            .button(spread_label)
                            .on_hover_text(format!(
                                "Toggle 1-Page / 2-Page spread ({})",
                                hotkeys::primary_label(Action::ToggleSpread)
                            ))
                            .clicked()
                        {
                            self.toggle_spread_mode();
                        }

                        let rtl_label = if self.rtl_mode { "RTL" } else { "LTR" };
                        if ui
                            .button(rtl_label)
                            .on_hover_text(format!(
                                "Toggle Manga Right-to-Left ({})",
                                hotkeys::primary_label(Action::ToggleRtl)
                            ))
                            .clicked()
                        {
                            self.rtl_mode = !self.rtl_mode;
                        }

                        ui.separator();

                        if ui
                            .button("-")
                            .on_hover_text("Zoom out (Ctrl + Scroll)")
                            .clicked()
                        {
                            self.apply_zoom(0.8);
                        }
                        let zoom_pct = format!("{}%", (self.zoom * 100.0).round() as u32);
                        if ui
                            .button(zoom_pct)
                            .on_hover_text(format!(
                                "Reset zoom and pan ({})",
                                hotkeys::primary_label(Action::Escape)
                            ))
                            .clicked()
                        {
                            self.reset_view();
                        }

                        if ui
                            .button("+")
                            .on_hover_text("Zoom in (Ctrl + Scroll)")
                            .clicked()
                        {
                            self.apply_zoom(1.25);
                        }
                    }

                    ui.separator();

                    if ui
                        .button("Fullscreen")
                        .on_hover_text(format!(
                            "Toggle Fullscreen ({})",
                            hotkeys::primary_label(Action::ToggleFullscreen)
                        ))
                        .clicked()
                    {
                        self.toggle_fullscreen(&ctx);
                    }

                    if ui
                        .button("Hide HUD")
                        .on_hover_text(format!(
                            "Hide toolbar ({})",
                            hotkeys::primary_label(Action::ToggleHud)
                        ))
                        .clicked()
                    {
                        self.show_hud = false;
                    }

                    if ui
                        .button("Settings")
                        .on_hover_text(format!(
                            "Open settings ({})",
                            hotkeys::primary_label(Action::ToggleSettings)
                        ))
                        .clicked()
                    {
                        self.show_settings = !self.show_settings;
                        if self.show_settings {
                            self.show_about = false;
                        }
                    }

                    if ui
                        .button("About")
                        .on_hover_text(format!(
                            "About Komaz & hotkeys ({})",
                            hotkeys::primary_label(Action::ToggleAbout)
                        ))
                        .clicked()
                    {
                        self.show_about = !self.show_about;
                        if self.show_about {
                            self.show_settings = false;
                        }
                    }
                });
            });

            if dock_slider {
                egui::Panel::bottom("bottom_bar").show(ui, |ui| {
                    self.dragging_slider = self.draw_page_slider(ui);
                });
            }
        } else if ctx.input(|i| i.pointer.hover_pos().is_some_and(|pos| pos.y < 60.0)) {
            egui::Area::new(egui::Id::unique("show_hud_overlay"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 10.0))
                .show(&ctx, |ui| {
                    if ui
                        .button("Show HUD")
                        .on_hover_text(format!(
                            "Show toolbar ({})",
                            hotkeys::primary_label(Action::ToggleHud)
                        ))
                        .clicked()
                    {
                        self.show_hud = true;
                    }
                });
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

        if self.total_pages > 0 && !dock_slider {
            let hover_bottom = !self.show_about
                && !self.show_settings
                && ctx.input(|i| {
                    i.pointer
                        .hover_pos()
                        .is_some_and(|pos| pos.y >= viewport_rect.bottom() - 60.0)
                });

            if hover_bottom || self.dragging_slider {
                egui::Area::new(egui::Id::unique("bottom_slider_overlay"))
                    .order(egui::Order::Foreground)
                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -10.0))
                    .show(&ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.set_width((viewport_rect.width() - 40.0).max(200.0));
                            self.dragging_slider = self.draw_page_slider(ui);
                        });
                    });
            } else {
                self.dragging_slider = false;
            }
        }

        self.draw_settings_window(&ctx);
        self.draw_about_window(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_state();
    }
}

fn fit_size(image_size: egui::Vec2, viewport: egui::Vec2) -> egui::Vec2 {
    if image_size.x <= 0.0 || image_size.y <= 0.0 {
        return egui::Vec2::ZERO;
    }
    let scale = (viewport.x / image_size.x).min(viewport.y / image_size.y);
    image_size * scale
}

fn clamp_pan(pan: egui::Vec2, content_size: egui::Vec2, viewport: egui::Vec2) -> egui::Vec2 {
    let max_x = ((content_size.x + viewport.x) * 0.5 - 60.0).max(0.0);
    let max_y = ((content_size.y + viewport.y) * 0.5 - 60.0).max(0.0);
    egui::vec2(pan.x.clamp(-max_x, max_x), pan.y.clamp(-max_y, max_y))
}

fn draw_loading(painter: &egui::Painter, rect: egui::Rect) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "Loading page...",
        egui::FontId::proportional(16.0),
        egui::Color32::GRAY,
    );
}

fn draw_arrow_button(ctx: &egui::Context, center: egui::Pos2, point_left: bool, id: &str) -> bool {
    let radius = 24.0;
    let top_left = egui::pos2(center.x - radius, center.y - radius);

    egui::Area::new(egui::Id::unique(id))
        .order(egui::Order::Foreground)
        .fixed_pos(top_left)
        .show(ctx, |ui| {
            let (btn_rect, resp) = ui
                .allocate_exact_size(egui::vec2(radius * 2.0, radius * 2.0), egui::Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let c = btn_rect.center();

            let bg = if resp.hovered() {
                egui::Color32::from_black_alpha(200)
            } else {
                egui::Color32::from_black_alpha(130)
            };
            let fg = egui::Color32::from_gray(235);

            let painter = ui.painter();
            painter.circle_filled(c, radius, bg);

            // Draw a crisp vector chevron (< or >)
            let dir = if point_left { -1.0 } else { 1.0 };
            let tip = egui::pos2(c.x + dir * 5.0, c.y);
            let top = egui::pos2(c.x - dir * 4.0, c.y - 9.0);
            let bot = egui::pos2(c.x - dir * 4.0, c.y + 9.0);
            let stroke = egui::Stroke::new(2.5, fg);

            painter.line_segment([top, tip], stroke);
            painter.line_segment([tip, bot], stroke);

            resp.clicked()
        })
        .inner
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

fn install_system_fallback_fonts(ctx: &egui::Context) {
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
        vec![PathBuf::from(
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        )],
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

fn make_paragraph_job(
    spans: &[crate::epub::TextSpan],
    blockquote: bool,
    col_w: f32,
    font_size: f32,
    line_height: f32,
    body_color: egui::Color32,
    heading_color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = if blockquote {
        (col_w - 24.0).max(120.0)
    } else {
        col_w
    };
    for span in spans {
        let fmt = egui::TextFormat {
            font_id: egui::FontId::proportional(font_size),
            line_height: Some(line_height),
            color: if span.bold { heading_color } else { body_color },
            italics: span.italic || blockquote,
            ..Default::default()
        };
        job.append(&span.text, 0.0, fmt);
    }
    job
}

#[allow(clippy::too_many_arguments)]
fn measure_epub_block_height(
    ui: &egui::Ui,
    block: &EpubBlock,
    textures: &HashMap<String, Option<egui::TextureHandle>>,
    col_w: f32,
    max_img_h: f32,
    font_size: f32,
    line_height: f32,
    body_color: egui::Color32,
    heading_color: egui::Color32,
) -> f32 {
    match block {
        EpubBlock::Heading { level, text } => {
            let scale = match level {
                1 => 1.55,
                2 => 1.35,
                3 => 1.2,
                _ => 1.1,
            };
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = col_w;
            job.append(
                text,
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(font_size * scale),
                    color: heading_color,
                    ..Default::default()
                },
            );
            ui.painter().layout_job(job).size().y + font_size * 1.1 + 8.0
        }
        EpubBlock::Paragraph { spans, blockquote } => {
            let job = make_paragraph_job(
                spans,
                *blockquote,
                col_w,
                font_size,
                line_height,
                body_color,
                heading_color,
            );
            ui.painter().layout_job(job).size().y + font_size * 0.65 + 4.0
        }
        EpubBlock::Image { path } => {
            if let Some(Some(tex)) = textures.get(path) {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (col_w / sz.x).min(max_img_h / sz.y).min(1.0);
                    return sz.y * scale + font_size * 0.75 + 6.0;
                }
            }
            0.0
        }
        EpubBlock::Rule => font_size * 0.8 + 12.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_epub_block(
    ui: &mut egui::Ui,
    block: &EpubBlock,
    textures: &HashMap<String, Option<egui::TextureHandle>>,
    col_w: f32,
    max_img_h: f32,
    font_size: f32,
    line_height: f32,
    body_color: egui::Color32,
    heading_color: egui::Color32,
) {
    match block {
        EpubBlock::Heading { level, text } => {
            let scale = match level {
                1 => 1.55,
                2 => 1.35,
                3 => 1.2,
                _ => 1.1,
            };
            ui.add_space(font_size * 0.6);
            ui.label(
                egui::RichText::new(text)
                    .size(font_size * scale)
                    .strong()
                    .color(heading_color),
            );
            ui.add_space(font_size * 0.5);
        }
        EpubBlock::Paragraph { spans, blockquote } => {
            let job = make_paragraph_job(
                spans,
                *blockquote,
                col_w,
                font_size,
                line_height,
                body_color,
                heading_color,
            );
            if *blockquote {
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    ui.label(job);
                });
            } else {
                ui.label(job);
            }
            ui.add_space(font_size * 0.65);
        }
        EpubBlock::Image { path } => {
            if let Some(Some(tex)) = textures.get(path) {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (col_w / sz.x).min(max_img_h / sz.y).min(1.0);
                    let draw_sz = sz * scale;
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Image::new((tex.id(), draw_sz)));
                    });
                    ui.add_space(font_size * 0.75);
                }
            }
        }
        EpubBlock::Rule => {
            ui.add_space(font_size * 0.4);
            ui.separator();
            ui.add_space(font_size * 0.4);
        }
    }
}
