use super::{ActiveDocument, CbzApp, EpubImageState, EpubViewState};
use crate::epub::{EpubBlock, TextSpan};
use crate::state::{EpubColumns, EpubFont, PageNavMode};
use std::collections::HashMap;

const BLOCKQUOTE_INDENT: f32 = 20.0;

#[derive(Clone, Copy)]
struct EpubTextStyle {
    font: EpubFont,
    font_size: f32,
    line_height: f32,
    body_color: egui::Color32,
    heading_color: egui::Color32,
}

impl EpubTextStyle {
    fn font_id(self, size: f32) -> egui::FontId {
        egui::FontId::new(size, super::fonts::epub_font_family(self.font))
    }
}

enum EpubSpread {
    TwoColumn { left: Vec<usize>, right: Vec<usize> },
    Illustration { block_idx: usize },
}

impl EpubSpread {
    fn first_block(&self) -> Option<usize> {
        match self {
            Self::TwoColumn { left, right } => left.first().or_else(|| right.first()).copied(),
            Self::Illustration { block_idx } => Some(*block_idx),
        }
    }

    fn last_block(&self) -> Option<usize> {
        match self {
            Self::TwoColumn { left, right } => right.last().or_else(|| left.last()).copied(),
            Self::Illustration { block_idx } => Some(*block_idx),
        }
    }

    fn contains_block(&self, target: usize) -> bool {
        match self {
            Self::TwoColumn { left, right } => left.contains(&target) || right.contains(&target),
            Self::Illustration { block_idx } => *block_idx == target,
        }
    }
}

pub(super) struct EpubPageLayout {
    generation: u64,
    chapter: usize,
    col_w_px: u32,
    col_h_px: u32,
    ppp_hundredths: u32,
    font: EpubFont,
    font_size_tenths: u32,
    line_height_hundredths: u32,
    textures_rev: u64,
    spreads: Vec<EpubSpread>,
    last_rendered_spread: Option<usize>,
}

impl EpubViewState {
    pub(super) fn total_spreads(&self) -> usize {
        self.layout_cache
            .as_ref()
            .map(|c| c.spreads.len().max(1))
            .unwrap_or(1)
    }

    pub(super) fn anchor_block(&self, generation: u64) -> usize {
        if let Some(pending) = self.pending_block {
            return pending;
        }
        if let Some(block) = self
            .layout_cache
            .as_ref()
            .filter(|c| c.generation == generation && c.chapter == self.current_chapter)
            .and_then(|c| c.spreads.get(self.spread))
            .and_then(EpubSpread::first_block)
        {
            return block;
        }
        self.current_block
    }

    fn ensure_layout(
        &mut self,
        ui: &egui::Ui,
        generation: u64,
        col_w: f32,
        col_h: f32,
        style: EpubTextStyle,
        line_height_mult: f32,
    ) {
        let ppp = ui.ctx().pixels_per_point();
        let col_w_px = col_w.round().max(0.0) as u32;
        let col_h_px = col_h.round().max(0.0) as u32;
        let ppp_hundredths = (ppp * 100.0).round().max(1.0) as u32;
        let font_size_tenths = (style.font_size * 10.0).round().max(1.0) as u32;
        let line_height_hundredths = (line_height_mult * 100.0).round().max(1.0) as u32;

        let textures_rev = self.textures_rev;

        let cache_valid = self.layout_cache.as_ref().is_some_and(|c| {
            c.generation == generation
                && c.chapter == self.current_chapter
                && c.col_w_px == col_w_px
                && c.col_h_px == col_h_px
                && c.ppp_hundredths == ppp_hundredths
                && c.font == style.font
                && c.font_size_tenths == font_size_tenths
                && c.line_height_hundredths == line_height_hundredths
                && c.textures_rev == textures_rev
        });

        if cache_valid {
            if let Some(target) = self.pending_block.take()
                && !self.jump_to_last_spread
                && let Some(cache) = self.layout_cache.as_ref()
            {
                self.spread = spread_index_for_block(&cache.spreads, target);
            }
            return;
        }

        // Preserve a resumed/switched block first, then the current spread's first block.
        let anchor_block = self
            .pending_block
            .take()
            .or_else(|| {
                self.layout_cache
                    .as_ref()
                    .filter(|c| c.generation == generation && c.chapter == self.current_chapter)
                    .and_then(|c| c.spreads.get(self.spread))
                    .and_then(EpubSpread::first_block)
            })
            .or_else(|| (self.current_block > 0).then_some(self.current_block));

        let mut spreads: Vec<EpubSpread> = Vec::new();
        if let Some(chapter) = self.book.chapters.get(self.current_chapter) {
            let max_img_h = (col_h * 0.92).max(200.0);
            let mut pending_cols: Vec<Vec<usize>> = Vec::new();
            let mut cur_col: Vec<usize> = Vec::new();
            let mut used_h: f32 = 0.0;

            let flush_pending_cols = |pending: &mut Vec<Vec<usize>>, out: &mut Vec<EpubSpread>| {
                let mut iter = pending.drain(..);
                while let Some(left) = iter.next() {
                    let right = iter.next().unwrap_or_default();
                    out.push(EpubSpread::TwoColumn { left, right });
                }
            };

            let all_images = chapter
                .blocks
                .iter()
                .all(|b| matches!(b, EpubBlock::Image { .. }));

            for (idx, block) in chapter.blocks.iter().enumerate() {
                if let EpubBlock::Image { path } = block {
                    let is_feature = match self.textures.get(path) {
                        Some(EpubImageState::Ready { texture, .. }) => {
                            all_images || is_feature_illustration(texture, col_w, col_h, ppp)
                        }
                        Some(EpubImageState::Failed { .. }) | None => all_images,
                    };
                    if is_feature {
                        if !cur_col.is_empty() {
                            pending_cols.push(std::mem::take(&mut cur_col));
                            used_h = 0.0;
                        }
                        flush_pending_cols(&mut pending_cols, &mut spreads);
                        spreads.push(EpubSpread::Illustration { block_idx: idx });
                        continue;
                    }
                }

                let h =
                    measure_epub_block_height(ui, block, &self.textures, col_w, max_img_h, style);
                if h <= 0.0 {
                    continue;
                }
                if !cur_col.is_empty() && used_h + h > col_h {
                    pending_cols.push(std::mem::take(&mut cur_col));
                    used_h = 0.0;
                }
                cur_col.push(idx);
                used_h += h;
            }

            if !cur_col.is_empty() {
                pending_cols.push(cur_col);
            }
            flush_pending_cols(&mut pending_cols, &mut spreads);
        }

        if spreads.is_empty() {
            spreads.push(EpubSpread::TwoColumn {
                left: Vec::new(),
                right: Vec::new(),
            });
        }

        if let Some(anchor) = anchor_block
            && !self.jump_to_last_spread
        {
            self.spread = spread_index_for_block(&spreads, anchor);
        }

        self.layout_cache = Some(EpubPageLayout {
            generation,
            chapter: self.current_chapter,
            col_w_px,
            col_h_px,
            ppp_hundredths,
            font: style.font,
            font_size_tenths,
            line_height_hundredths,
            textures_rev,
            spreads,
            last_rendered_spread: None,
        });
    }
}

impl CbzApp {
    pub(super) fn draw_epub_toc(&mut self, ui: &mut egui::Ui) {
        let mut selected: Option<usize> = None;

        if let ActiveDocument::Epub(epub) = &mut self.doc
            && epub.show_toc
        {
            let current = epub.current_chapter;
            let scroll_to_current = std::mem::take(&mut epub.toc_scroll_to_current);

            egui::Panel::left("epub_toc")
                .default_size(240.0)
                .resizable(true)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.strong("Chapters");
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for (idx, chapter) in epub.book.chapters.iter().enumerate() {
                            let resp = ui.selectable_label(idx == current, &chapter.title);
                            if idx == current && scroll_to_current {
                                resp.scroll_to_me(Some(egui::Align::Center));
                            }
                            if resp.clicked() {
                                selected = Some(idx);
                            }
                        }
                    });
                });
        }

        if let Some(idx) = selected {
            self.go_to_page(idx);
        }
    }

    fn handle_epub_click_zones(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        zone_w: f32,
        can_prev: bool,
        can_next: bool,
    ) {
        if (!can_prev && !can_next) || self.show_about || self.show_settings || self.dragging_slider
        {
            return;
        }

        let ctx = ui.ctx();
        let (ctrl_held, any_down, hover_pos, clicked_pos) = ctx.input(|i| {
            (
                i.modifiers.ctrl,
                i.pointer.any_down(),
                i.pointer.hover_pos(),
                if i.pointer.primary_clicked() {
                    i.pointer.interact_pos()
                } else {
                    None
                },
            )
        });
        if ctrl_held {
            return;
        }

        let zone_w = zone_w.min(rect.width() * 0.45);
        let on_reader_layer =
            |pos: egui::Pos2| rect.contains(pos) && ctx.layer_id_at(pos) == Some(ui.layer_id());

        if !any_down
            && let Some(pos) = hover_pos
            && on_reader_layer(pos)
        {
            let in_left = can_prev && pos.x <= rect.left() + zone_w;
            let in_right = can_next && pos.x >= rect.right() - zone_w;
            if in_left || in_right {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        if let Some(pos) = clicked_pos
            && on_reader_layer(pos)
        {
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            if can_prev && pos.x <= rect.left() + zone_w {
                self.prev_page();
            } else if can_next && pos.x >= rect.right() - zone_w {
                self.next_page();
            }
        }
    }

    pub(super) fn draw_epub_reader(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let generation = self.generation;

        let (current, total, show_toc) = match &self.doc {
            ActiveDocument::Epub(epub) => {
                (epub.current_chapter, epub.total_chapters(), epub.show_toc)
            }
            _ => return,
        };

        let (_bg, body_color, heading_color) = self.settings.epub_theme.colors();
        let font_size = self.settings.epub_font_size;
        let line_height_mult = self.settings.epub_line_height;
        let style = EpubTextStyle {
            font: self.settings.epub_font,
            font_size,
            line_height: font_size * line_height_mult,
            body_color,
            heading_color,
        };
        let max_width = self.settings.epub_max_width.clamp(800.0, 1500.0);

        let avail_w = ui.available_width();
        let avail_h = ui.available_height();
        let use_two_col = self.settings.epub_columns == EpubColumns::Double && avail_w >= 640.0;
        let show_nav_buttons = self.settings.page_nav_mode == PageNavMode::ArrowButtons;
        let floating_slider_possible =
            !show_toc && !(self.show_hud && self.settings.always_show_slider && total > 0);
        // Reserve extra clearance only when Arrow Buttons sit above a floating bottom slider.
        let bottom_clearance = if !show_nav_buttons {
            12.0
        } else if floating_slider_possible {
            84.0
        } else {
            20.0
        };

        if use_two_col {
            let two_col_max_width = max_width * 1.25;
            let total_w = two_col_max_width.min((avail_w - 64.0).max(320.0));
            let side_margin = ((avail_w - total_w) * 0.5).max(16.0);
            let col_gap = 48.0_f32;
            let top_pad = 24.0_f32;
            let footer_gap = if show_nav_buttons { 12.0 } else { 8.0 };
            let footer_h = if show_nav_buttons { 32.0 } else { 22.0 };
            let col_w = ((total_w - col_gap) * 0.5).max(200.0);
            let col_h = (avail_h - top_pad - footer_gap - footer_h - bottom_clearance).max(200.0);
            let max_img_h = (col_h * 0.92).max(200.0);

            enum PostLayoutAction {
                Continue,
                JumpChapter(usize, bool),
                SyncImages,
            }

            let post_layout = {
                let ActiveDocument::Epub(epub) = &mut self.doc else {
                    return;
                };
                epub.narrow_fallback = false;
                epub.pending_scroll_y = None;
                epub.ensure_layout(ui, generation, col_w, col_h, style, line_height_mult);

                let total_spreads = epub.total_spreads();
                if epub.jump_to_last_spread {
                    epub.spread = total_spreads.saturating_sub(1);
                    epub.jump_to_last_spread = false;
                } else {
                    epub.spread = epub.spread.min(total_spreads.saturating_sub(1));
                }

                // Apply any spread turn pressed on the frame before layout was built.
                let spread_delta = std::mem::take(&mut epub.pending_spread_delta);
                if spread_delta > 0 {
                    let step = spread_delta as usize;
                    if epub.spread.saturating_add(step) < total_spreads {
                        epub.spread += step;
                        if epub.has_missing_images() {
                            PostLayoutAction::SyncImages
                        } else {
                            PostLayoutAction::Continue
                        }
                    } else if current + 1 < total {
                        PostLayoutAction::JumpChapter(current + 1, false)
                    } else {
                        epub.spread = total_spreads.saturating_sub(1);
                        PostLayoutAction::Continue
                    }
                } else if spread_delta < 0 {
                    let step = spread_delta.unsigned_abs();
                    if epub.spread >= step {
                        epub.spread -= step;
                        if epub.has_missing_images() {
                            PostLayoutAction::SyncImages
                        } else {
                            PostLayoutAction::Continue
                        }
                    } else if current > 0 {
                        PostLayoutAction::JumpChapter(current - 1, true)
                    } else {
                        epub.spread = 0;
                        PostLayoutAction::Continue
                    }
                } else {
                    PostLayoutAction::Continue
                }
            };

            match post_layout {
                PostLayoutAction::JumpChapter(ch, jump_to_end) => {
                    self.go_to_epub_chapter(ch, jump_to_end);
                    ctx.request_repaint();
                    return;
                }
                PostLayoutAction::SyncImages => self.sync_epub_images(),
                PostLayoutAction::Continue => {}
            }

            enum NavCmd {
                PrevSpread,
                NextSpread,
                PrevChapter,
                NextChapter,
            }
            let mut nav_cmd: Option<NavCmd> = None;

            let content_rect = egui::Rect::from_min_size(
                egui::pos2(ui.max_rect().left(), ui.cursor().top()),
                egui::vec2(avail_w, top_pad + col_h),
            );

            let (spread, total_spreads, is_illustration) = {
                let ActiveDocument::Epub(epub) = &mut self.doc else {
                    return;
                };
                let total_spreads = epub.total_spreads();
                let spread = epub.spread;
                if let Some(block) = epub
                    .layout_cache
                    .as_ref()
                    .and_then(|c| c.spreads.get(spread))
                    .and_then(EpubSpread::first_block)
                {
                    epub.current_block = block;
                }
                let reset_col_scroll = epub
                    .layout_cache
                    .as_ref()
                    .is_none_or(|c| c.last_rendered_spread != Some(spread));

                ui.add_space(top_pad);

                let is_illustration = match epub
                    .layout_cache
                    .as_ref()
                    .and_then(|c| c.spreads.get(spread))
                {
                    Some(EpubSpread::Illustration { block_idx }) => {
                        let block_idx = *block_idx;
                        let (rect, _) = ui
                            .allocate_exact_size(egui::vec2(avail_w, col_h), egui::Sense::hover());
                        if let Some(chapter) = epub.book.chapters.get(current)
                            && let Some(EpubBlock::Image { path }) = chapter.blocks.get(block_idx)
                        {
                            let painter = ui.painter_at(rect);
                            match epub.textures.get(path) {
                                Some(EpubImageState::Ready { texture: tex, .. }) => {
                                    let sz = tex.size_vec2();
                                    if sz.x > 0.0 && sz.y > 0.0 {
                                        let max_w = (rect.width() - 48.0).max(1.0);
                                        let max_h = rect.height().max(1.0);
                                        let scale = (max_w / sz.x).min(max_h / sz.y);
                                        let draw_sz = sz * scale;
                                        let img_rect =
                                            egui::Rect::from_center_size(rect.center(), draw_sz);
                                        let uv = egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        );
                                        painter.image(tex.id(), img_rect, uv, egui::Color32::WHITE);
                                    }
                                }
                                Some(EpubImageState::Failed { message, .. }) => {
                                    draw_epub_image_status(
                                        &painter,
                                        rect,
                                        &format!("Failed to load illustration: {message}"),
                                        egui::Color32::LIGHT_RED,
                                    );
                                }
                                None => {
                                    draw_epub_image_status(
                                        &painter,
                                        rect,
                                        "Loading illustration...",
                                        style.body_color,
                                    );
                                }
                            }
                        }
                        true
                    }

                    Some(EpubSpread::TwoColumn { left, right }) => {
                        let blocks = epub
                            .book
                            .chapters
                            .get(current)
                            .map(|c| c.blocks.as_slice())
                            .unwrap_or(&[]);

                        ui.horizontal(|ui| {
                            ui.add_space(side_margin);

                            draw_epub_column(
                                ui,
                                "epub_col_l",
                                reset_col_scroll,
                                blocks,
                                left,
                                &epub.textures,
                                col_w,
                                col_h,
                                max_img_h,
                                style,
                            );

                            // Subtle center book-gutter divider
                            let (gutter_rect, _) = ui.allocate_exact_size(
                                egui::vec2(col_gap, col_h),
                                egui::Sense::hover(),
                            );
                            let mid_x = gutter_rect.center().x;
                            let divider_color = egui::Color32::from_rgba_unmultiplied(
                                style.body_color.r(),
                                style.body_color.g(),
                                style.body_color.b(),
                                35,
                            );
                            ui.painter().line_segment(
                                [
                                    egui::pos2(mid_x, gutter_rect.top()),
                                    egui::pos2(mid_x, gutter_rect.bottom()),
                                ],
                                egui::Stroke::new(1.0, divider_color),
                            );

                            draw_epub_column(
                                ui,
                                "epub_col_r",
                                reset_col_scroll,
                                blocks,
                                right,
                                &epub.textures,
                                col_w,
                                col_h,
                                max_img_h,
                                style,
                            );
                        });
                        false
                    }
                    None => {
                        ui.allocate_exact_size(egui::vec2(avail_w, col_h), egui::Sense::hover());
                        false
                    }
                };

                if let Some(cache) = epub.layout_cache.as_mut() {
                    cache.last_rendered_spread = Some(spread);
                }

                // Footer bar (shows Prev/Next buttons only in ArrowButtons mode; always shows progress)
                ui.add_space(footer_gap);
                ui.horizontal(|ui| {
                    ui.add_space(side_margin);
                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, footer_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let section_label = epub.book.section_label(current, 48);
                            let footer_label = if is_illustration {
                                format!(
                                    "{section_label}  •  Illustration ({} / {})",
                                    spread + 1,
                                    total_spreads
                                )
                            } else {
                                format!(
                                    "{section_label}  •  Spread {} / {}",
                                    spread + 1,
                                    total_spreads
                                )
                            };

                            if show_nav_buttons {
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
                                                    egui::RichText::new(footer_label)
                                                        .size(13.0)
                                                        .color(style.body_color),
                                                );
                                            },
                                        );
                                    },
                                );
                            } else {
                                ui.with_layout(
                                    egui::Layout::centered_and_justified(
                                        egui::Direction::LeftToRight,
                                    ),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(footer_label)
                                                .size(13.0)
                                                .color(style.body_color),
                                        );
                                    },
                                );
                            }
                        },
                    );
                });

                (spread, total_spreads, is_illustration)
            };

            if show_nav_buttons {
                match nav_cmd {
                    Some(NavCmd::PrevSpread) => self.prev_page(),
                    Some(NavCmd::NextSpread) => self.next_page(),
                    Some(NavCmd::PrevChapter) => self.go_to_epub_chapter(current - 1, true),
                    Some(NavCmd::NextChapter) => self.go_to_epub_chapter(current + 1, false),
                    None => {}
                }
            } else {
                let can_prev = spread > 0 || current > 0;
                let can_next = spread + 1 < total_spreads || current + 1 < total;
                let zone_w = if is_illustration {
                    content_rect.width() * 0.25
                } else {
                    side_margin.max(28.0)
                };
                self.handle_epub_click_zones(ui, content_rect, zone_w, can_prev, can_next);
            }
            return;
        }

        // 1-column continuous scroll mode
        let viewport_rect = ui.max_rect();
        let pending_delta = {
            let ActiveDocument::Epub(epub) = &mut self.doc else {
                return;
            };
            // 1-column scroll mode never uses 2-column spread jumps.
            epub.narrow_fallback = self.settings.epub_columns == EpubColumns::Double;
            epub.jump_to_last_spread = false;
            let pending_delta = std::mem::take(&mut epub.pending_spread_delta);

            // Preserve reading anchor when falling back from 2-column to 1-column scroll on narrow windows.
            if epub.layout_cache.is_some() || epub.spread != 0 {
                let anchor = epub.anchor_block(generation);
                epub.layout_cache = None;
                epub.spread = 0;
                epub.current_block = anchor;
                if epub.pending_block.is_none() && anchor > 0 {
                    epub.pending_block = Some(anchor);
                }
            }
            pending_delta
        };

        if pending_delta > 0 && current + 1 < total {
            self.go_to_epub_chapter(current + 1, false);
            ctx.request_repaint();
            return;
        } else if pending_delta < 0 && current > 0 {
            self.go_to_epub_chapter(current - 1, false);
            ctx.request_repaint();
            return;
        }

        let mut nav_target: Option<usize> = None;

        {
            let ActiveDocument::Epub(epub) = &mut self.doc else {
                return;
            };
            let restored_block = epub.pending_block.take();
            let settle_scroll_y = epub.pending_scroll_y.take();
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("epub_scroll")
                .auto_shrink([false, false]);

            if let Some(target_block) = restored_block {
                let est_y = if target_block == 0 {
                    0.0
                } else {
                    let est_col_w = max_width.min((avail_w - 64.0).max(240.0));
                    let max_img_h = (ui.ctx().content_rect().height() * 0.85).max(300.0);
                    epub.book
                        .chapters
                        .get(current)
                        .map(|chapter| {
                            let clamped = target_block.min(chapter.blocks.len().saturating_sub(1));
                            let mut y = 32.0_f32;
                            for block in &chapter.blocks[..clamped] {
                                y += measure_epub_block_height(
                                    ui,
                                    block,
                                    &epub.textures,
                                    est_col_w,
                                    max_img_h,
                                    style,
                                );
                            }
                            (y - 12.0).max(0.0)
                        })
                        .unwrap_or(0.0)
                };
                scroll = scroll.vertical_scroll_offset(est_y);
                epub.scroll_to_top = false;
            } else if let Some(y) = settle_scroll_y {
                scroll = scroll.vertical_scroll_offset(y);
                epub.scroll_to_top = false;
            } else if epub.scroll_to_top {
                scroll = scroll.vertical_scroll_offset(0.0);
                epub.scroll_to_top = false;
            }

            let mut measured_target_y: Option<f32> = None;
            let mut first_visible_block: Option<usize> = None;
            let mut chapter_block_count: usize = 0;

            let scroll_out = scroll.show(ui, |ui| {
                let scroll_origin_y = ui.cursor().top();
                let viewport_top = ui.clip_rect().top();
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
                            ui.spacing_mut().item_spacing.y = 0.0;

                            let Some(chapter) = epub.book.chapters.get(current) else {
                                return;
                            };
                            chapter_block_count = chapter.blocks.len();
                            let clamped_target = restored_block
                                .map(|t| t.min(chapter.blocks.len().saturating_sub(1)));

                            for (idx, block) in chapter.blocks.iter().enumerate() {
                                let top_y = ui.cursor().top();
                                if clamped_target == Some(idx) {
                                    measured_target_y = Some(if idx == 0 {
                                        0.0
                                    } else {
                                        (top_y - scroll_origin_y - 12.0).max(0.0)
                                    });
                                }
                                draw_epub_block(
                                    ui,
                                    block,
                                    &epub.textures,
                                    col_w,
                                    max_img_h,
                                    style,
                                );
                                let bot_y = ui.cursor().top();
                                if first_visible_block.is_none()
                                    && bot_y > top_y
                                    && (top_y >= viewport_top - 8.0 || bot_y >= viewport_top + 20.0)
                                {
                                    first_visible_block = Some(idx);
                                }
                            }

                            if show_nav_buttons {
                                ui.add_space(28.0);
                                draw_rule(ui, col_w, style.body_color);
                                ui.add_space(16.0);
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
                            }
                        },
                    );
                });
                ui.add_space(bottom_clearance + 16.0);
            });

            if let Some(target_block) = restored_block {
                let clamped = target_block.min(chapter_block_count.saturating_sub(1));
                epub.current_block = clamped;
                if let Some(exact_y) = measured_target_y
                    && (scroll_out.state.clamped_offset().y - exact_y).abs() > 4.0
                {
                    epub.pending_scroll_y = Some(exact_y);
                    ctx.request_repaint();
                }
            } else if settle_scroll_y.is_none() && chapter_block_count > 0 {
                epub.current_block =
                    first_visible_block.unwrap_or(chapter_block_count.saturating_sub(1));
            }
        }

        if let Some(target) = nav_target {
            self.go_to_page(target);
        } else if !show_nav_buttons {
            let click_rect = egui::Rect::from_min_max(
                viewport_rect.min,
                egui::pos2(
                    (viewport_rect.right() - 18.0).max(viewport_rect.left()),
                    viewport_rect.bottom(),
                ),
            );
            let col_w_est = max_width.min((viewport_rect.width() - 48.0).max(240.0));
            let side_margin = ((viewport_rect.width() - col_w_est) * 0.5).max(16.0);
            let zone_w = side_margin.max(28.0);
            self.handle_epub_click_zones(ui, click_rect, zone_w, current > 0, current + 1 < total);
        }
    }
}

fn spread_index_for_block(spreads: &[EpubSpread], target: usize) -> usize {
    spreads
        .iter()
        .position(|s| s.contains_block(target))
        .or_else(|| {
            spreads
                .iter()
                .position(|s| s.last_block().is_some_and(|b| b >= target))
        })
        .unwrap_or_else(|| spreads.len().saturating_sub(1))
}

fn is_feature_illustration(tex: &egui::TextureHandle, col_w: f32, col_h: f32, ppp: f32) -> bool {
    let sz = tex.size_vec2();
    if sz.x <= 0.0 || sz.y <= 0.0 {
        return false;
    }
    // Keep small inline ornaments / horizontal-rule flourishes inline with prose.
    let large_enough = sz.x >= 220.0 && sz.y >= 220.0;
    let prominent = sz.y >= 320.0 || sz.y >= col_h * ppp * 0.35 || sz.x >= col_w * ppp * 0.75;
    large_enough && prominent
}

#[allow(clippy::too_many_arguments)]
fn draw_epub_column(
    ui: &mut egui::Ui,
    scroll_id: &str,
    reset_scroll: bool,
    blocks: &[EpubBlock],
    indices: &[usize],
    textures: &HashMap<String, EpubImageState>,
    col_w: f32,
    col_h: f32,
    max_img_h: f32,
    style: EpubTextStyle,
) {
    ui.allocate_ui_with_layout(
        egui::vec2(col_w, col_h),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt(scroll_id)
                .max_height(col_h)
                .auto_shrink([false, false]);
            if reset_scroll {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            scroll.show(ui, |ui| {
                ui.set_width(col_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                for &idx in indices {
                    if let Some(block) = blocks.get(idx) {
                        draw_epub_block(ui, block, textures, col_w, max_img_h, style);
                    }
                }
            });
        },
    );
}

fn make_heading_job(
    level: u8,
    text: &str,
    col_w: f32,
    style: EpubTextStyle,
) -> egui::text::LayoutJob {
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
            font_id: style.font_id(style.font_size * scale),
            color: style.heading_color,
            ..Default::default()
        },
    );
    job
}

fn make_paragraph_job(
    spans: &[TextSpan],
    blockquote: bool,
    col_w: f32,
    style: EpubTextStyle,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = if blockquote {
        (col_w - BLOCKQUOTE_INDENT).max(120.0)
    } else {
        col_w
    };
    for span in spans {
        let fmt = egui::TextFormat {
            font_id: style.font_id(style.font_size),
            line_height: Some(style.line_height),
            color: if span.bold {
                style.heading_color
            } else {
                style.body_color
            },
            italics: span.italic || blockquote,
            ..Default::default()
        };
        job.append(&span.text, 0.0, fmt);
    }
    job
}

fn measure_epub_block_height(
    ui: &egui::Ui,
    block: &EpubBlock,
    textures: &HashMap<String, EpubImageState>,
    col_w: f32,
    max_img_h: f32,
    style: EpubTextStyle,
) -> f32 {
    match block {
        EpubBlock::Heading { level, text } => {
            let job = make_heading_job(*level, text, col_w, style);
            ui.painter().layout_job(job).size().y + style.font_size * 1.1
        }
        EpubBlock::Paragraph { spans, blockquote } => {
            let job = make_paragraph_job(spans, *blockquote, col_w, style);
            ui.painter().layout_job(job).size().y + style.font_size * 0.65
        }
        EpubBlock::Image { path } => match textures.get(path) {
            Some(EpubImageState::Ready { texture: tex, .. }) => {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (col_w / sz.x).min(max_img_h / sz.y).min(1.0);
                    return sz.y * scale + style.font_size * 0.75;
                }
                0.0
            }
            Some(EpubImageState::Failed { .. }) => 0.0,
            None => style.font_size * 2.5,
        },
        EpubBlock::Rule => style.font_size * 0.8 + 1.0,
    }
}

fn draw_epub_block(
    ui: &mut egui::Ui,
    block: &EpubBlock,
    textures: &HashMap<String, EpubImageState>,
    col_w: f32,
    max_img_h: f32,
    style: EpubTextStyle,
) {
    match block {
        EpubBlock::Heading { level, text } => {
            ui.add_space(style.font_size * 0.6);
            ui.label(make_heading_job(*level, text, col_w, style));
            ui.add_space(style.font_size * 0.5);
        }
        EpubBlock::Paragraph { spans, blockquote } => {
            let job = make_paragraph_job(spans, *blockquote, col_w, style);
            if *blockquote {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(BLOCKQUOTE_INDENT);
                    ui.label(job);
                });
            } else {
                ui.label(job);
            }
            ui.add_space(style.font_size * 0.65);
        }
        EpubBlock::Image { path } => match textures.get(path) {
            Some(EpubImageState::Ready { texture: tex, .. }) => {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (col_w / sz.x).min(max_img_h / sz.y).min(1.0);
                    let draw_sz = sz * scale;
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(col_w, draw_sz.y), egui::Sense::hover());
                    let img_rect = egui::Rect::from_center_size(rect.center(), draw_sz);
                    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                    ui.painter_at(rect)
                        .image(tex.id(), img_rect, uv, egui::Color32::WHITE);
                    ui.add_space(style.font_size * 0.75);
                }
            }
            Some(EpubImageState::Failed { .. }) => {}
            None => {
                let placeholder_h = style.font_size * 2.5;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(col_w, placeholder_h), egui::Sense::hover());
                draw_epub_image_status(
                    &ui.painter_at(rect),
                    rect,
                    "Loading image...",
                    style.body_color,
                );
            }
        },
        EpubBlock::Rule => {
            ui.add_space(style.font_size * 0.4);
            draw_rule(ui, col_w, style.body_color);
            ui.add_space(style.font_size * 0.4);
        }
    }
}

fn draw_rule(ui: &mut egui::Ui, width: f32, body_color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    let color =
        egui::Color32::from_rgba_unmultiplied(body_color.r(), body_color.g(), body_color.b(), 70);
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        egui::Stroke::new(1.0, color),
    );
}

fn draw_epub_image_status(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    color: egui::Color32,
) {
    let muted = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 150);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(15.0),
        muted,
    );
}
