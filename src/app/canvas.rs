use super::{ActiveDocument, CbzApp, SpreadMode};
use crate::state::{PageNavMode, PanMode, ResumeMode};

impl CbzApp {
    pub(super) fn draw_canvas(&mut self, ui: &mut egui::Ui) {
        let has_pages = matches!(&self.doc, ActiveDocument::Comic(c) if c.total_pages > 0);
        if !has_pages {
            let rect = ui.max_rect();

            if let Some(tex) = &self.logo_texture {
                let max_side = (rect.width().min(rect.height()) * 0.42).clamp(180.0, 380.0);
                let logo_size = fit_size(tex.size_vec2(), egui::vec2(max_side, max_side));
                let logo_rect = egui::Rect::from_center_size(rect.center(), logo_size);
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter_at(rect).image(
                    tex.id(),
                    logo_rect,
                    uv,
                    egui::Color32::from_white_alpha(25),
                );
            }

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
                    && let Some(target) = self.resume_target.clone()
                {
                    let is_book = crate::epub::is_epub(&target.path);
                    let name = target
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(if is_book { "last book" } else { "last comic" });
                    let location = if is_book {
                        target
                            .epub_label
                            .clone()
                            .unwrap_or_else(|| format!("Ch. {}", target.page + 1))
                    } else {
                        format!("Page {}", target.page + 1)
                    };

                    ui.add_space(16.0);
                    let btn = egui::Button::new(
                        egui::RichText::new(format!("Continue reading: {name} ({location})"))
                            .size(15.0),
                    )
                    .min_size(egui::vec2(0.0, 34.0));

                    if ui
                        .add(btn)
                        .on_hover_text(target.path.display().to_string())
                        .clicked()
                    {
                        self.open_file_at(target.path, target.page, target.epub_block);
                    }
                }
            });
            return;
        }

        // If any visible page failed to decode, display the error with a Retry button.
        let failed: Vec<(usize, String)> = match &self.doc {
            ActiveDocument::Comic(comic) if !comic.page_errors.is_empty() => comic
                .visible_pages(self.spread_mode)
                .into_iter()
                .filter_map(|idx| comic.page_errors.get(&idx).map(|err| (idx, err.clone())))
                .collect(),
            _ => Vec::new(),
        };

        if !failed.is_empty() {
            let rect = ui.max_rect();
            let mut retry_clicked = false;
            ui.vertical_centered(|ui| {
                ui.add_space((rect.height() * 0.42).max(20.0));
                for (idx, err) in &failed {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        format!("Page {}: {err}", idx + 1),
                    );
                }
                ui.add_space(8.0);
                if ui.button("Retry").clicked() {
                    retry_clicked = true;
                }
            });
            if retry_clicked {
                if let ActiveDocument::Comic(comic) = &mut self.doc {
                    for (idx, _) in &failed {
                        comic.page_errors.remove(idx);
                    }
                }
                self.sync_cache();
            }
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
        if response.dragged()
            && can_pan
            && let ActiveDocument::Comic(comic) = &mut self.doc
        {
            comic.pan += response.drag_delta();
        }

        if self.settings.page_nav_mode == PageNavMode::ClickZones {
            self.handle_click_zones(ui, rect, &response, ctrl_held);
        }

        let painter = ui.painter_at(rect);

        if let ActiveDocument::Comic(comic) = &mut self.doc {
            match self.spread_mode {
                SpreadMode::Single => {
                    if let Some(cached) = comic.textures.get(comic.current_page) {
                        let img_size = fit_size(cached.size_vec2(), rect.size()) * comic.zoom;
                        comic.pan = clamp_pan(comic.pan, img_size, rect.size());
                        let img_rect =
                            egui::Rect::from_center_size(rect.center() + comic.pan, img_size);
                        cached.paint(&painter, img_rect);
                    } else {
                        draw_loading(&painter, rect);
                    }
                }
                SpreadMode::Double => {
                    let first = comic.textures.get(comic.current_page);
                    let second = comic.textures.get(comic.current_page + 1);

                    match (first, second) {
                        (Some(first_page), Some(second_page)) => {
                            let (l_page, r_page) = if self.rtl_mode {
                                (second_page, first_page)
                            } else {
                                (first_page, second_page)
                            };

                            let gap = 6.0;
                            let l_sz = l_page.size_vec2();
                            let r_sz = r_page.size_vec2();

                            let norm_l_w = l_sz.x / l_sz.y;
                            let norm_r_w = r_sz.x / r_sz.y;
                            let combined_aspect = norm_l_w + norm_r_w;

                            let avail = egui::vec2((rect.width() - gap).max(1.0), rect.height());
                            let base_h = (avail.y).min(avail.x / combined_aspect) * comic.zoom;
                            let l_draw = egui::vec2(norm_l_w * base_h, base_h);
                            let r_draw = egui::vec2(norm_r_w * base_h, base_h);
                            let total_w = l_draw.x + gap + r_draw.x;

                            comic.pan =
                                clamp_pan(comic.pan, egui::vec2(total_w, base_h), rect.size());
                            let center = rect.center() + comic.pan;
                            let left_x = center.x - total_w * 0.5;
                            let top_y = center.y - base_h * 0.5;

                            let l_rect =
                                egui::Rect::from_min_size(egui::pos2(left_x, top_y), l_draw);
                            let r_rect = egui::Rect::from_min_size(
                                egui::pos2(left_x + l_draw.x + gap, top_y),
                                r_draw,
                            );

                            l_page.paint(&painter, l_rect);
                            r_page.paint(&painter, r_rect);
                        }
                        (Some(first_page), None)
                            if comic.current_page + 1 >= comic.total_pages =>
                        {
                            let img_size =
                                fit_size(first_page.size_vec2(), rect.size()) * comic.zoom;
                            comic.pan = clamp_pan(comic.pan, img_size, rect.size());
                            let img_rect =
                                egui::Rect::from_center_size(rect.center() + comic.pan, img_size);
                            first_page.paint(&painter, img_rect);
                        }
                        _ => draw_loading(&painter, rect),
                    }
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
        if self.doc.total_items() <= 1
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
        if !allow_hover || self.dragging_slider || self.doc.total_items() <= 1 {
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
