use super::{ActiveDocument, CbzApp, ComicViewState};
use crate::state::{PageNavMode, PanMode};
use std::time::Instant;

const DEFAULT_ASPECT_RATIO: f32 = 1.4;
const FOCAL_LINE_FRAC: f32 = 0.30;
const SCROLL_STEP_FRAC: f32 = 0.85;
const SCROLLBAR_MARGIN_PX: f32 = 18.0;

#[derive(Clone, Copy)]
pub(super) struct VerticalSnapshot {
    /// Top-most visible page and its Y offset on the previous frame (for height-change compensation).
    pub top_page: usize,
    pub top_page_y: f32,
    /// Focal page, fraction inside it, and viewport-relative Y (for zoom / resize anchoring).
    pub focal_page: usize,
    pub focal_frac: f32,
    pub focal_viewport_y: f32,
}

#[derive(Clone, Copy)]
pub(super) enum VerticalAnchor {
    /// Align top of `page` with the top of the viewport (slider jump, Home, mode switch).
    PageTop(usize),
    /// Align the bottom of the document with the bottom of the viewport (End).
    Bottom,
    /// Keep `(page, frac)` fixed at `viewport_y` pixels below viewport top (zoom / resize).
    KeepPoint {
        page: usize,
        frac: f32,
        viewport_y: f32,
    },
}

struct VerticalLayout {
    tops: Vec<f32>,
    heights: Vec<f32>,
    total_h: f32,
}

impl CbzApp {
    pub(super) fn draw_vertical_reader(&mut self, ui: &mut egui::Ui) {
        let has_pages = matches!(&self.doc, ActiveDocument::Comic(c) if c.total_pages > 0);
        if !has_pages {
            self.draw_canvas(ui);
            return;
        }

        let avail_w = ui.available_width().max(1.0);
        let avail_h = ui.available_height().max(1.0);
        let width_pct = self.vertical_width_pct();
        let page_gap = self.vertical_page_gap();
        let pan_mode = self.settings.pan_mode;
        let page_nav_mode = self.settings.page_nav_mode;
        let dialogs_open = self.show_about || self.show_settings;
        let dragging_slider = self.dragging_slider;

        let mut retry_page: Option<usize> = None;
        let mut click_scroll_delta: f32 = 0.0;
        let mut needs_sync_cache = false;
        let mut mark_state_dirty = false;

        {
            let ActiveDocument::Comic(comic) = &mut self.doc else {
                return;
            };
            let total_pages = comic.total_pages;
            let base_col_w = (avail_w * (width_pct / 100.0)).max(200.0);
            let col_w = (base_col_w * comic.zoom).max(160.0);

            let fallback_aspect = estimate_fallback_aspect(&comic.page_dims);
            let layout =
                compute_vertical_layout(&comic.page_dims, col_w, page_gap, fallback_aspect);
            let max_scroll = (layout.total_h - avail_h).max(0.0);

            let desired_scroll_y = resolve_pending_scroll(comic, &layout, col_w, max_scroll);

            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("vertical_comic_scroll")
                .auto_shrink([false, false]);

            if let Some(y) = desired_scroll_y {
                scroll = scroll.vertical_scroll_offset(y);
            }

            let mut vis_start = comic.vertical_visible_range.0.min(total_pages - 1);
            let mut vis_end = comic.vertical_visible_range.1.min(total_pages - 1);
            let mut active_page = comic.current_page.min(total_pages - 1);
            let mut focal_frac = 0.0_f32;
            let mut drag_scroll_y: f32 = 0.0;

            let sense = match page_nav_mode {
                PageNavMode::ClickZones => {
                    egui::Sense::HOVER | egui::Sense::CLICK | egui::Sense::DRAG
                }
                PageNavMode::ArrowButtons => egui::Sense::HOVER | egui::Sense::DRAG,
            };

            let scroll_out = scroll.show_viewport(ui, |ui, viewport| {
                let inner_w = ui.available_width().max(1.0);
                let alloc_h = layout.total_h.max(avail_h);
                let (canvas_rect, response) =
                    ui.allocate_exact_size(egui::vec2(inner_w, alloc_h), sense);

                if (response.clicked() || response.drag_started())
                    && let Some(id) = ui.ctx().memory(|m| m.focused())
                {
                    ui.ctx().memory_mut(|m| m.surrender_focus(id));
                }

                let ctrl_held = ui.input(|i| i.modifiers.ctrl);
                let can_pan = match pan_mode {
                    PanMode::CtrlDrag => ctrl_held,
                    PanMode::Drag => true,
                };
                if response.dragged() && can_pan {
                    let delta = response.drag_delta();
                    comic.pan.x += delta.x;
                    drag_scroll_y = -delta.y;
                }

                let max_pan_x = ((col_w - inner_w) * 0.5).max(0.0);
                comic.pan.x = comic.pan.x.clamp(-max_pan_x, max_pan_x);
                let col_left = canvas_rect.center().x - col_w * 0.5 + comic.pan.x;

                let (vs, ve) = visible_page_range(&layout, viewport.min.y, viewport.max.y);
                vis_start = vs;
                vis_end = ve;

                let focal_y = (viewport.min.y + viewport.height() * FOCAL_LINE_FRAC)
                    .clamp(0.0, layout.total_h);
                let (ap, ff) = focal_page_and_frac(&layout, vs, ve, focal_y);
                active_page = ap;
                focal_frac = ff;

                let clip = ui.clip_rect();
                let painter = ui.painter_at(clip);

                for idx in vs..=ve {
                    let page_rect = egui::Rect::from_min_size(
                        egui::pos2(col_left, canvas_rect.top() + layout.tops[idx]),
                        egui::vec2(col_w, layout.heights[idx]),
                    );
                    let vis_rect = page_rect.intersect(clip);

                    if let Some(err) = comic.page_errors.get(&idx) {
                        painter.rect_filled(page_rect, 0.0, egui::Color32::from_gray(28));
                        if vis_rect.height() >= 64.0 {
                            let c = vis_rect.center();
                            painter.text(
                                egui::pos2(c.x, c.y - 16.0),
                                egui::Align2::CENTER_CENTER,
                                format!("Page {}: {err}", idx + 1),
                                egui::FontId::proportional(14.0),
                                egui::Color32::LIGHT_RED,
                            );
                            let btn_rect = egui::Rect::from_center_size(
                                egui::pos2(c.x, c.y + 14.0),
                                egui::vec2(76.0, 26.0),
                            );
                            if ui.put(btn_rect, egui::Button::new("Retry")).clicked() {
                                retry_page = Some(idx);
                            }
                        }
                    } else if let Some(cached) = comic.textures.get(idx) {
                        cached.paint(&painter, page_rect);
                    } else {
                        painter.rect_filled(page_rect, 0.0, egui::Color32::from_gray(26));
                        if vis_rect.height() >= 24.0 {
                            painter.text(
                                vis_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                format!("Loading page {}...", idx + 1),
                                egui::FontId::proportional(15.0),
                                egui::Color32::GRAY,
                            );
                        }
                    }
                }

                // Repurposed Click Zones: left 35% scrolls up ~85% screen, right 35% scrolls down ~85% screen.
                if page_nav_mode == PageNavMode::ClickZones
                    && !dialogs_open
                    && !dragging_slider
                    && !ctrl_held
                    && !response.dragged()
                    && !response.drag_stopped()
                    && retry_page.is_none()
                {
                    let click_rect = egui::Rect::from_min_max(
                        clip.min,
                        egui::pos2(
                            (clip.right() - SCROLLBAR_MARGIN_PX).max(clip.left()),
                            clip.bottom(),
                        ),
                    );
                    let zone_w = click_rect.width() * 0.35;
                    let can_up = viewport.min.y > 1.0;
                    let can_down = viewport.min.y + 1.0 < max_scroll;

                    if response.hovered()
                        && let Some(pos) = response.hover_pos()
                        && click_rect.contains(pos)
                    {
                        let in_left = can_up && pos.x <= click_rect.left() + zone_w;
                        let in_right = can_down && pos.x >= click_rect.right() - zone_w;
                        if in_left || in_right {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                    }

                    if response.clicked()
                        && let Some(pos) = response.interact_pointer_pos()
                        && click_rect.contains(pos)
                    {
                        let step = avail_h * SCROLL_STEP_FRAC;
                        if can_up && pos.x <= click_rect.left() + zone_w {
                            click_scroll_delta = -step;
                        } else if can_down && pos.x >= click_rect.right() - zone_w {
                            click_scroll_delta = step;
                        }
                    }
                }
            });

            let actual_scroll_y = scroll_out.state.clamped_offset().y;
            comic.vertical_scroll_y = actual_scroll_y;
            comic.vertical_last_col_w = col_w;
            comic.vertical_last_dims_rev = comic.page_dims_rev;
            comic.vertical_last_viewport_h = avail_h;
            comic.vertical_last_max_scroll = max_scroll;
            comic.vertical_last_anchor = Some(VerticalSnapshot {
                top_page: vis_start,
                top_page_y: layout.tops[vis_start],
                focal_page: active_page,
                focal_frac,
                focal_viewport_y: avail_h * FOCAL_LINE_FRAC,
            });

            if drag_scroll_y.abs() > 0.0 {
                comic.vertical_pending_scroll_y =
                    Some((actual_scroll_y + drag_scroll_y).clamp(0.0, max_scroll));
                ui.ctx().request_repaint();
            } else if click_scroll_delta.abs() > 0.0 {
                comic.vertical_pending_scroll_y =
                    Some((actual_scroll_y + click_scroll_delta).clamp(0.0, max_scroll));
                ui.ctx().request_repaint();
            }

            if comic.vertical_visible_range != (vis_start, vis_end)
                || comic.current_page != active_page
            {
                comic.vertical_visible_range = (vis_start, vis_end);
                if comic.current_page != active_page {
                    comic.current_page = active_page;
                    comic.nav_times.push_back(Instant::now());
                    mark_state_dirty = true;
                }
                needs_sync_cache = true;
            }
        }

        if let Some(idx) = retry_page {
            if let ActiveDocument::Comic(comic) = &mut self.doc {
                comic.page_errors.remove(&idx);
            }
            needs_sync_cache = true;
        }
        if mark_state_dirty {
            self.mark_state_dirty();
        }
        if needs_sync_cache {
            self.sync_cache();
        }
    }
}

fn estimate_fallback_aspect(page_dims: &[Option<[u32; 2]>]) -> f32 {
    let mut ratios: Vec<f32> = page_dims
        .iter()
        .filter_map(|d| *d)
        .filter(|&[w, h]| w > 0 && h > 0)
        .take(16)
        .map(|[w, h]| (h as f32) / (w as f32))
        .collect();
    if ratios.is_empty() {
        return DEFAULT_ASPECT_RATIO;
    }
    ratios.sort_by(f32::total_cmp);
    ratios[ratios.len() / 2].clamp(0.3, 12.0)
}

fn compute_vertical_layout(
    page_dims: &[Option<[u32; 2]>],
    col_w: f32,
    page_gap: f32,
    fallback_aspect: f32,
) -> VerticalLayout {
    let n = page_dims.len();
    let mut tops = Vec::with_capacity(n);
    let mut heights = Vec::with_capacity(n);
    let mut y = 0.0_f32;

    for (i, dims) in page_dims.iter().enumerate() {
        let aspect = match dims {
            Some([w, h]) if *w > 0 && *h > 0 => (*h as f32) / (*w as f32),
            _ => fallback_aspect,
        };
        let h = (col_w * aspect).max(64.0);
        tops.push(y);
        heights.push(h);
        y += h;
        if i + 1 < n {
            y += page_gap;
        }
    }

    VerticalLayout {
        tops,
        heights,
        total_h: y,
    }
}

fn resolve_pending_scroll(
    comic: &mut ComicViewState,
    layout: &VerticalLayout,
    col_w: f32,
    max_scroll: f32,
) -> Option<f32> {
    if let Some(anchor) = comic.vertical_pending_anchor.take() {
        comic.vertical_pending_scroll_y = None;
        let target = match anchor {
            VerticalAnchor::PageTop(page) => {
                let p = page.min(layout.tops.len().saturating_sub(1));
                layout.tops.get(p).copied().unwrap_or(0.0)
            }
            VerticalAnchor::Bottom => max_scroll,
            VerticalAnchor::KeepPoint {
                page,
                frac,
                viewport_y,
            } => {
                let p = page.min(layout.tops.len().saturating_sub(1));
                let top = layout.tops.get(p).copied().unwrap_or(0.0);
                let h = layout.heights.get(p).copied().unwrap_or(0.0);
                top + frac.clamp(0.0, 1.0) * h - viewport_y
            }
        };
        return Some(target.clamp(0.0, max_scroll));
    }

    if let Some(y) = comic.vertical_pending_scroll_y.take() {
        return Some(y.clamp(0.0, max_scroll));
    }

    let snap = comic.vertical_last_anchor?;

    // Column width changed (e.g. horizontal window resize): keep focal point steady.
    if comic.vertical_last_col_w > 0.0 && (col_w - comic.vertical_last_col_w).abs() > 1.0 {
        let p = snap.focal_page.min(layout.tops.len().saturating_sub(1));
        let top = layout.tops.get(p).copied().unwrap_or(0.0);
        let h = layout.heights.get(p).copied().unwrap_or(0.0);
        let target = top + snap.focal_frac.clamp(0.0, 1.0) * h - snap.focal_viewport_y;
        return Some(target.clamp(0.0, max_scroll));
    }

    // One or more undecoded pages above the viewport resolved real dimensions: compensate scroll_y.
    if comic.page_dims_rev != comic.vertical_last_dims_rev {
        let p = snap.top_page.min(layout.tops.len().saturating_sub(1));
        if let Some(&new_top_y) = layout.tops.get(p) {
            let delta = new_top_y - snap.top_page_y;
            if delta.abs() > 0.5 {
                return Some((comic.vertical_scroll_y + delta).clamp(0.0, max_scroll));
            }
        }
    }

    None
}

fn visible_page_range(layout: &VerticalLayout, view_top: f32, view_bottom: f32) -> (usize, usize) {
    let n = layout.tops.len();
    if n == 0 {
        return (0, 0);
    }
    let vis_start = (0..n)
        .position(|i| layout.tops[i] + layout.heights[i] > view_top)
        .unwrap_or(n - 1);
    let mut vis_end = vis_start;
    while vis_end + 1 < n && layout.tops[vis_end + 1] < view_bottom {
        vis_end += 1;
    }
    (vis_start, vis_end)
}

fn focal_page_and_frac(
    layout: &VerticalLayout,
    vis_start: usize,
    vis_end: usize,
    focal_y: f32,
) -> (usize, f32) {
    let active = (vis_start..=vis_end)
        .find(|&i| layout.tops[i] + layout.heights[i] >= focal_y)
        .unwrap_or(vis_end);
    let h = layout.heights[active].max(1.0);
    let frac = ((focal_y - layout.tops[active]) / h).clamp(0.0, 1.0);
    (active, frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_layout_and_visible_range_handle_gaps_and_tall_strips() {
        let dims = vec![Some([800, 1600]), None, Some([800, 8000])];
        let fallback = estimate_fallback_aspect(&dims);
        // Median of [2.0, 10.0] at index 1 is 10.0 (clamped <= 12.0).
        let layout = compute_vertical_layout(&dims, 800.0, 10.0, fallback);
        assert_eq!(layout.heights[0], 1600.0);
        assert_eq!(layout.tops[1], 1610.0);
        assert_eq!(layout.heights[2], 8000.0);

        // Viewport spanning page 0 and start of page 1.
        assert_eq!(visible_page_range(&layout, 1000.0, 1800.0), (0, 1));
        // Viewport well inside tall strip page 2.
        let p2_top = layout.tops[2];
        assert_eq!(
            visible_page_range(&layout, p2_top + 500.0, p2_top + 1400.0),
            (2, 2)
        );
    }

    #[test]
    fn focal_page_tracks_thirty_percent_line() {
        let dims = vec![Some([1000, 1000]), Some([1000, 1000]), Some([1000, 1000])];
        let layout = compute_vertical_layout(&dims, 1000.0, 0.0, 1.4);
        let (page, frac) = focal_page_and_frac(&layout, 0, 2, 1250.0);
        assert_eq!(page, 1);
        assert!((frac - 0.25).abs() < 1e-4);
    }

    #[test]
    fn scroll_compensation_offsets_when_page_above_resolves() {
        let mut comic = ComicViewState::new(
            std::path::PathBuf::from("test.cbz"),
            3,
            1,
            super::super::SpreadMode::Vertical,
            None,
        );
        // Initial layout with estimated aspect 1.4 at col_w = 1000 -> page 0 = 1400, page 1 top = 1400.
        comic.vertical_pending_anchor = None;
        comic.vertical_scroll_y = 1600.0; // 200px into page 1
        comic.vertical_last_col_w = 1000.0;
        comic.vertical_last_dims_rev = 0;
        comic.vertical_last_anchor = Some(VerticalSnapshot {
            top_page: 1,
            top_page_y: 1400.0,
            focal_page: 1,
            focal_frac: 0.3,
            focal_viewport_y: 300.0,
        });

        // Page 0 resolves as a taller 1000x2000 image (+600px shift above page 1).
        comic.record_page_dims(0, [1000, 2000]);
        let layout = compute_vertical_layout(&comic.page_dims, 1000.0, 0.0, 1.4);
        let compensated = resolve_pending_scroll(&mut comic, &layout, 1000.0, 5000.0);
        assert_eq!(compensated, Some(2200.0));
    }
}
