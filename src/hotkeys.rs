#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    NextPage,
    PrevPage,
    ScrollUp,
    ScrollDown,
    FirstPage,
    LastPage,
    ToggleSpread,
    ToggleVertical,
    ToggleRtl,
    ToggleHud,
    ToggleFullscreen,
    ToggleSettings,
    ToggleAbout,
    Escape,
}

pub struct Keybind {
    pub action: Action,
    pub keys: &'static [egui::Key],
    pub ctrl: bool,
    pub description: &'static str,
}

pub const KEYBINDS: &[Keybind] = &[
    Keybind {
        action: Action::NextPage,
        keys: &[egui::Key::Space, egui::Key::PageDown],
        ctrl: false,
        description: "Next page (or scroll down in Vertical)",
    },
    Keybind {
        action: Action::PrevPage,
        keys: &[egui::Key::Backspace, egui::Key::PageUp],
        ctrl: false,
        description: "Previous page (or scroll up in Vertical)",
    },
    Keybind {
        action: Action::FirstPage,
        keys: &[egui::Key::Home],
        ctrl: false,
        description: "First page",
    },
    Keybind {
        action: Action::LastPage,
        keys: &[egui::Key::End],
        ctrl: false,
        description: "Last page",
    },
    Keybind {
        action: Action::ToggleSpread,
        keys: &[egui::Key::D],
        ctrl: false,
        description: "Toggle 1-Page / 2-Page spread (or EPUB columns)",
    },
    Keybind {
        action: Action::ToggleVertical,
        keys: &[egui::Key::V],
        ctrl: false,
        description: "Toggle Vertical / Webtoon mode",
    },
    Keybind {
        action: Action::ToggleRtl,
        keys: &[egui::Key::M],
        ctrl: false,
        description: "Toggle Manga Right-to-Left (RTL)",
    },
    Keybind {
        action: Action::ToggleHud,
        keys: &[egui::Key::H],
        ctrl: false,
        description: "Show / Hide HUD",
    },
    Keybind {
        action: Action::ToggleFullscreen,
        keys: &[egui::Key::F, egui::Key::F11],
        ctrl: false,
        description: "Toggle Fullscreen",
    },
    Keybind {
        action: Action::Escape,
        keys: &[egui::Key::Escape],
        ctrl: false,
        description: "Close dialog / Chapters / Exit fullscreen / Reset view",
    },
    Keybind {
        action: Action::Open,
        keys: &[egui::Key::O],
        ctrl: true,
        description: "Open comic or book",
    },
    Keybind {
        action: Action::ToggleSettings,
        keys: &[egui::Key::Comma],
        ctrl: true,
        description: "Toggle Settings",
    },
    Keybind {
        action: Action::ToggleAbout,
        keys: &[egui::Key::F1],
        ctrl: false,
        description: "Toggle About",
    },
];

fn modifiers_match(modifiers: egui::Modifiers, ctrl: bool) -> bool {
    !modifiers.alt && !modifiers.shift && !modifiers.mac_cmd && modifiers.ctrl == ctrl
}

/// Polls all triggered actions for the current frame, including RTL-aware arrow keys.
pub fn poll_actions(ctx: &egui::Context, rtl_mode: bool) -> Vec<Action> {
    let has_widget_focus = ctx.memory(|m| m.focused().is_some());

    ctx.input(|i| {
        let mut actions = Vec::new();
        if i.modifiers.alt || i.modifiers.shift || i.modifiers.mac_cmd {
            return actions;
        }

        // Arrow keys flip direction in Manga RTL mode (yield to focused widgets like sliders).
        if modifiers_match(i.modifiers, false) && !has_widget_focus {
            if i.key_pressed(egui::Key::ArrowRight) {
                actions.push(if rtl_mode {
                    Action::PrevPage
                } else {
                    Action::NextPage
                });
            }
            if i.key_pressed(egui::Key::ArrowLeft) {
                actions.push(if rtl_mode {
                    Action::NextPage
                } else {
                    Action::PrevPage
                });
            }
            if i.key_pressed(egui::Key::ArrowUp) {
                actions.push(Action::ScrollUp);
            }
            if i.key_pressed(egui::Key::ArrowDown) {
                actions.push(Action::ScrollDown);
            }
        }

        for kb in KEYBINDS {
            let pressed = kb.keys.iter().any(|&k| {
                if has_widget_focus
                    && matches!(
                        k,
                        egui::Key::Space
                            | egui::Key::Backspace
                            | egui::Key::PageUp
                            | egui::Key::PageDown
                            | egui::Key::Home
                            | egui::Key::End
                    )
                {
                    return false;
                }
                i.key_pressed(k)
            });

            if modifiers_match(i.modifiers, kb.ctrl) && pressed && !actions.contains(&kb.action) {
                actions.push(kb.action);
            }
        }
        actions
    })
}

/// Returns the primary key label for a given action (e.g., "Ctrl+O", "F", "Esc") for toolbar buttons.
pub fn primary_label(action: Action) -> String {
    let Some(kb) = KEYBINDS.iter().find(|kb| kb.action == action) else {
        return String::new();
    };
    let Some(&first) = kb.keys.first() else {
        return String::new();
    };
    format_key(first, kb.ctrl)
}

/// Builds the complete hotkey reference list for the About dialog.
pub fn about_rows(ctrl_pan: bool, click_zones: bool) -> Vec<(String, &'static str)> {
    let mut rows = vec![
        (
            "Left / Right".to_string(),
            "Previous / Next page (flips in RTL)",
        ),
        ("Up / Down".to_string(), "Scroll up / down (Vertical mode)"),
    ];

    for kb in KEYBINDS {
        let keys = kb
            .keys
            .iter()
            .map(|&k| format_key(k, kb.ctrl))
            .collect::<Vec<_>>()
            .join(" / ");
        rows.push((keys, kb.description));
    }

    if click_zones {
        rows.push((
            "Click Left / Right".to_string(),
            "Previous / Next page (or scroll in Vertical)",
        ));
    }
    rows.push((
        "Ctrl + Scroll".to_string(),
        "Zoom in / out (or EPUB font size)",
    ));
    let pan_key = if ctrl_pan {
        "Ctrl + Mouse Drag"
    } else {
        "Mouse Drag"
    };
    rows.push((pan_key.to_string(), "Pan"));
    rows
}

fn format_key(key: egui::Key, ctrl: bool) -> String {
    let name = match key {
        egui::Key::Escape => "Esc",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowRight => "Right",
        egui::Key::Comma => ",",
        _ => key.name(),
    };
    if ctrl {
        format!("Ctrl+{name}")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_filter_shift_alt_and_mac_cmd() {
        let none = egui::Modifiers::default();
        assert!(modifiers_match(none, false));
        assert!(!modifiers_match(none, true));

        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert!(!modifiers_match(ctrl, false));
        assert!(modifiers_match(ctrl, true));

        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        assert!(!modifiers_match(shift, false));
        assert!(!modifiers_match(shift, true));

        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert!(!modifiers_match(ctrl_shift, false));
        assert!(!modifiers_match(ctrl_shift, true));

        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        assert!(!modifiers_match(alt, false));
        assert!(!modifiers_match(alt, true));

        let mac_cmd = egui::Modifiers {
            mac_cmd: true,
            ..Default::default()
        };
        assert!(!modifiers_match(mac_cmd, false));
        assert!(!modifiers_match(mac_cmd, true));
    }
}
