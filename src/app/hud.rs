use super::{ActiveDocument, CbzApp, SpreadMode};
use crate::hotkeys::{self, Action};

impl CbzApp {
    pub(super) fn draw_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        dock_slider: bool,
    ) {
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Open")
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Open comic or book ({})",
                            hotkeys::primary_label(Action::Open)
                        ));
                    })
                    .clicked()
                {
                    self.pick_file();
                }

                ui.separator();

                if self.doc.is_epub() {
                    let show_toc = matches!(&self.doc, ActiveDocument::Epub(e) if e.show_toc);
                    if ui
                        .selectable_label(show_toc, "Chapters")
                        .on_hover_text("Toggle chapter list")
                        .clicked()
                        && let ActiveDocument::Epub(epub) = &mut self.doc
                    {
                        epub.show_toc = !epub.show_toc;
                        epub.toc_scroll_to_current = epub.show_toc;
                    }

                    if ui
                        .button(self.settings.epub_columns.label())
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Toggle 1-Column / 2-Column layout ({})",
                                hotkeys::primary_label(Action::ToggleSpread)
                            ));
                        })
                        .clicked()
                    {
                        self.toggle_epub_columns();
                    }

                    ui.separator();

                    if ui
                        .add_enabled(self.settings.epub_font_size > 12.0, egui::Button::new("A-"))
                        .on_hover_text("Decrease font size")
                        .clicked()
                    {
                        self.adjust_epub_font_size(-1.0);
                    }
                    ui.label(format!("{}pt", self.settings.epub_font_size.round() as u32));
                    if ui
                        .add_enabled(self.settings.epub_font_size < 36.0, egui::Button::new("A+"))
                        .on_hover_text("Increase font size")
                        .clicked()
                    {
                        self.adjust_epub_font_size(1.0);
                    }

                    ui.separator();

                    if ui
                        .button(format!("Theme: {}", self.settings.epub_theme.label()))
                        .on_hover_text("Cycle Dark / Sepia / Light theme")
                        .clicked()
                    {
                        self.settings.epub_theme = self.settings.epub_theme.next();
                        self.save_state();
                    }
                } else {
                    let is_vertical = self.spread_mode == SpreadMode::Vertical;
                    let spread_label = match self.last_paged_mode {
                        SpreadMode::Double => "2 Pages",
                        _ => "1 Page",
                    };
                    if ui
                        .selectable_label(!is_vertical, spread_label)
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Toggle 1-Page / 2-Page spread ({})",
                                hotkeys::primary_label(Action::ToggleSpread)
                            ));
                        })
                        .clicked()
                    {
                        self.toggle_spread_mode();
                    }

                    if ui
                        .selectable_label(is_vertical, "Vertical")
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Toggle Vertical / Webtoon mode ({})",
                                hotkeys::primary_label(Action::ToggleVertical)
                            ));
                        })
                        .clicked()
                    {
                        self.toggle_vertical_mode();
                    }

                    if !is_vertical {
                        let rtl_label = if self.rtl_mode { "RTL" } else { "LTR" };
                        if ui
                            .button(rtl_label)
                            .on_hover_ui(|ui| {
                                ui.label(format!(
                                    "Toggle Manga Right-to-Left ({})",
                                    hotkeys::primary_label(Action::ToggleRtl)
                                ));
                            })
                            .clicked()
                        {
                            self.rtl_mode = !self.rtl_mode;
                        }
                    }

                    ui.separator();

                    if ui
                        .button("-")
                        .on_hover_text("Zoom out (Ctrl + Scroll)")
                        .clicked()
                    {
                        self.apply_zoom(0.8);
                    }
                    let zoom_pct = format!("{}%", (self.current_zoom() * 100.0).round() as u32);
                    if ui
                        .button(zoom_pct)
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Reset zoom and pan ({})",
                                hotkeys::primary_label(Action::Escape)
                            ));
                        })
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
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Toggle Fullscreen ({})",
                            hotkeys::primary_label(Action::ToggleFullscreen)
                        ));
                    })
                    .clicked()
                {
                    self.toggle_fullscreen(ctx);
                }

                if ui
                    .button("Hide HUD")
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Hide toolbar ({})",
                            hotkeys::primary_label(Action::ToggleHud)
                        ));
                    })
                    .clicked()
                {
                    self.show_hud = false;
                }

                if ui
                    .button("Settings")
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Open settings ({})",
                            hotkeys::primary_label(Action::ToggleSettings)
                        ));
                    })
                    .clicked()
                {
                    self.toggle_settings(ctx);
                }

                if ui
                    .button("About")
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "About Komaz & hotkeys ({})",
                            hotkeys::primary_label(Action::ToggleAbout)
                        ));
                    })
                    .clicked()
                {
                    self.toggle_about(ctx);
                }
            });
        });

        if dock_slider {
            egui::Panel::bottom("bottom_bar").show(ui, |ui| {
                self.dragging_slider = self.draw_page_slider(ui);
            });
        }
    }

    pub(super) fn draw_show_hud_overlay(&mut self, ctx: &egui::Context) {
        if self.show_about || self.show_settings {
            return;
        }
        if ctx.input(|i| i.pointer.hover_pos().is_some_and(|pos| pos.y < 60.0)) {
            egui::Area::new(egui::Id::unique("show_hud_overlay"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 10.0))
                .show(ctx, |ui| {
                    if ui
                        .button("Show HUD")
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "Show toolbar ({})",
                                hotkeys::primary_label(Action::ToggleHud)
                            ));
                        })
                        .clicked()
                    {
                        self.show_hud = true;
                    }
                });
        }
    }

    pub(super) fn draw_bottom_slider_overlay(
        &mut self,
        ctx: &egui::Context,
        viewport_rect: egui::Rect,
    ) {
        let toc_open = matches!(&self.doc, ActiveDocument::Epub(e) if e.show_toc);
        let hover_bottom = !self.show_about
            && !self.show_settings
            && !toc_open
            && ctx.input(|i| {
                i.pointer
                    .hover_pos()
                    .is_some_and(|pos| pos.y >= viewport_rect.bottom() - 52.0)
            });

        if hover_bottom || self.dragging_slider {
            egui::Area::new(egui::Id::unique("bottom_slider_overlay"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -10.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width((viewport_rect.width() - 40.0).max(200.0));
                        self.dragging_slider = self.draw_page_slider(ui);
                    });
                });
        } else {
            self.dragging_slider = false;
        }
    }

    fn draw_page_slider(&mut self, ui: &mut egui::Ui) -> bool {
        let (current_idx, total_items, label_reserve, page_label) = match &self.doc {
            ActiveDocument::Empty => return false,
            ActiveDocument::Epub(epub) => {
                let total = epub.total_chapters();
                if total == 0 {
                    return false;
                }
                let label = epub.book.short_section_label(epub.current_chapter);
                (epub.current_chapter, total, 155.0, label)
            }
            ActiveDocument::Comic(comic) => {
                if comic.total_pages == 0 {
                    return false;
                }
                let label = match self.spread_mode {
                    SpreadMode::Double if comic.current_page + 1 < comic.total_pages => {
                        format!(
                            "{}-{} / {}",
                            comic.current_page + 1,
                            comic.current_page + 2,
                            comic.total_pages
                        )
                    }
                    _ => format!("{} / {}", comic.current_page + 1, comic.total_pages),
                };
                (comic.current_page, comic.total_pages, 130.0, label)
            }
        };

        ui.horizontal(|ui| {
            let mut page_display = current_idx + 1;
            let slider = egui::Slider::new(&mut page_display, 1..=total_items).show_value(false);

            ui.spacing_mut().slider_width = (ui.available_width() - label_reserve).max(80.0);
            let resp = ui.add(slider);
            if resp.changed() {
                self.go_to_page(page_display - 1);
            }
            // Surrender keyboard focus after pointer scrubbing so arrows (incl. RTL) and Space work immediately.
            if (resp.drag_stopped() || resp.clicked())
                && let Some(id) = ui.ctx().memory(|m| m.focused())
            {
                ui.ctx().memory_mut(|m| m.surrender_focus(id));
            }

            ui.label(page_label);
            resp.dragged()
        })
        .inner
    }
}
