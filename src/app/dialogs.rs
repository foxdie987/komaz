use super::CbzApp;
use crate::hotkeys::{self, Action};
use crate::state::{
    AppSettings, EpubColumns, EpubFont, PageNavMode, PanMode, ReaderTheme, ResumeMode,
};

const GITHUB_URL: &str = env!("CARGO_PKG_REPOSITORY");

impl CbzApp {
    pub(super) fn draw_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }

        let mut open = self.show_settings;
        let mut close_clicked = false;
        let max_scroll_h = (ctx.content_rect().height() - 150.0).max(180.0);

        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .max_height(max_scroll_h)
                    .show(ui, |ui| {
                        egui::Grid::new("settings_grid")
                            .num_columns(2)
                            .spacing([20.0, 10.0])
                            .show(ui, |ui| {
                                ui.label("Zoom sensitivity:");
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.settings.zoom_sensitivity,
                                        0.25..=3.0,
                                    )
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
                                    ui.radio_value(
                                        &mut self.settings.resume_mode,
                                        ResumeMode::Off,
                                        "Off",
                                    );
                                });
                                ui.end_row();

                                ui.label("Vertical width:");
                                if ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.settings.vertical_width_pct,
                                            40.0..=100.0,
                                        )
                                        .step_by(5.0)
                                        .suffix("%"),
                                    )
                                    .changed()
                                {
                                    self.on_vertical_width_changed();
                                }
                                ui.end_row();

                                ui.label("Vertical page gap:");
                                if ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.settings.vertical_page_gap,
                                            0.0..=24.0,
                                        )
                                        .step_by(2.0)
                                        .suffix(" px"),
                                    )
                                    .changed()
                                {
                                    self.anchor_vertical_view();
                                }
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

                                ui.label("EPUB font:");
                                ui.horizontal(|ui| {
                                    let prev = self.settings.epub_font;
                                    ui.radio_value(
                                        &mut self.settings.epub_font,
                                        EpubFont::Sans,
                                        "Sans",
                                    );
                                    ui.radio_value(
                                        &mut self.settings.epub_font,
                                        EpubFont::Serif,
                                        "Georgia (Serif)",
                                    );
                                    if self.settings.epub_font != prev {
                                        self.relayout_epub_anchored();
                                    }
                                });
                                ui.end_row();

                                ui.label("EPUB font size:");
                                if ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.settings.epub_font_size,
                                            12.0..=36.0,
                                        )
                                        .step_by(1.0)
                                        .suffix(" pt"),
                                    )
                                    .changed()
                                {
                                    self.relayout_epub_anchored();
                                }
                                ui.end_row();

                                ui.label("EPUB line spacing:");
                                if ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.settings.epub_line_height,
                                            1.2..=2.2,
                                        )
                                        .step_by(0.05)
                                        .suffix("x"),
                                    )
                                    .changed()
                                {
                                    self.relayout_epub_anchored();
                                }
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
                                        self.relayout_epub_anchored();
                                    }
                                });
                                ui.end_row();

                                ui.label("EPUB column width:");
                                if ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.settings.epub_max_width,
                                            800.0..=1500.0,
                                        )
                                        .step_by(20.0)
                                        .suffix(" px"),
                                    )
                                    .changed()
                                {
                                    self.relayout_epub_anchored();
                                }
                                ui.end_row();
                            });
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Reset Defaults").clicked() {
                        let prev_cols = self.settings.epub_columns;
                        let prev_font = self.settings.epub_font;
                        let prev_size = self.settings.epub_font_size;
                        let prev_lh = self.settings.epub_line_height;
                        let prev_width = self.settings.epub_max_width;
                        let prev_v_width = self.settings.vertical_width_pct;
                        let prev_v_gap = self.settings.vertical_page_gap;
                        self.settings = AppSettings::default();
                        if self.settings.epub_columns != prev_cols
                            || self.settings.epub_font != prev_font
                            || (self.settings.epub_font_size - prev_size).abs() > f32::EPSILON
                            || (self.settings.epub_line_height - prev_lh).abs() > f32::EPSILON
                            || (self.settings.epub_max_width - prev_width).abs() > f32::EPSILON
                        {
                            self.relayout_epub_anchored();
                        }
                        if (self.settings.vertical_width_pct - prev_v_width).abs() > f32::EPSILON {
                            self.on_vertical_width_changed();
                        } else if (self.settings.vertical_page_gap - prev_v_gap).abs()
                            > f32::EPSILON
                        {
                            self.anchor_vertical_view();
                        }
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
        if !self.show_settings {
            self.save_state();
        }
    }

    pub(super) fn draw_about_window(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }

        let mut open = self.show_about;
        let mut close_clicked = false;
        let max_table_h = (ctx.content_rect().height() - 240.0).max(160.0);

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

                egui::ScrollArea::vertical()
                    .id_salt("about_hotkeys_scroll")
                    .max_height(max_table_h)
                    .show(ui, |ui| {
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
}
