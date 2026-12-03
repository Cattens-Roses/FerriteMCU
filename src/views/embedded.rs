//! Native Espressif workflow integration.
//!
//! Device operations use the upstream Rust libraries directly. Cargo remains a
//! background child process because Cargo explicitly does not provide a stable
//! embeddable build API. Tool output is routed into FerriteMCU's terminal panel.

use crate::*;
use espflash::{connection::Connection, flasher::Flasher, target::Chip};
use gpui::prelude::*;
use std::{
    io::Read,
    path::Path,
    process::Command,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub(super) const ESP_CHIPS: &[&str] = &[
    "esp32", "esp32c2", "esp32c3", "esp32c5", "esp32c6", "esp32c61", "esp32h2", "esp32s2",
    "esp32s3", "esp32s31", "esp32p4",
];

/// Only user choices belong on disk; scans, device connections and running jobs do not.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct BoardSettings {
    chip: String,
    selected_port: Option<String>,
    advanced_open: bool,
    release_build: bool,
    flash_baud_rate: u32,
    monitor_baud_rate: u32,
    monitor_after_flash: bool,
    bootloader_path: Option<PathBuf>,
}

impl Default for BoardSettings {
    fn default() -> Self {
        Self::from_state(&EmbeddedState::default(), Path::new(""))
    }
}

impl BoardSettings {
    fn from_state(state: &EmbeddedState, root: &Path) -> Self {
        Self {
            chip: state.chip.into(),
            selected_port: state.selected_port.clone(),
            advanced_open: state.advanced_open,
            release_build: state.release_build,
            flash_baud_rate: state.flash_baud_rate,
            monitor_baud_rate: state.monitor_baud_rate,
            monitor_after_flash: state.monitor_after_flash,
            bootloader_path: state
                .bootloader_path
                .as_ref()
                .map(|path| path.strip_prefix(root).unwrap_or(path).to_path_buf()),
        }
    }

    fn apply(self, state: &mut EmbeddedState, root: &Path) {
        let defaults = EmbeddedState::default();
        state.chip = ESP_CHIPS
            .iter()
            .copied()
            .find(|&chip| chip == self.chip)
            .unwrap_or(defaults.chip);
        state.selected_port = self.selected_port;
        state.advanced_open = self.advanced_open;
        state.release_build = self.release_build;
        state.flash_baud_rate = if self.flash_baud_rate == 0 {
            defaults.flash_baud_rate
        } else {
            self.flash_baud_rate
        };
        state.monitor_baud_rate = if self.monitor_baud_rate == 0 {
            defaults.monitor_baud_rate
        } else {
            self.monitor_baud_rate
        };
        state.monitor_after_flash = self.monitor_after_flash;
        state.bootloader_path = self.bootloader_path.map(|path| root.join(path));
        state.ports.clear();
        state.board_info = None;
    }

    fn load(root: &Path) -> Result<Self, String> {
        let path = root.join(".ferrite/board.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let settings = Self::default();
                settings.save(root)?;
                Ok(settings)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn save(&self, root: &Path) -> Result<(), String> {
        use std::io::Write;
        static NEXT_WRITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = root.join(".ferrite");
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let temp = dir.join(format!(
            "board-{}-{}.tmp",
            std::process::id(),
            NEXT_WRITE.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, dir.join("board.json"))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result.map_err(|error| error.to_string())
    }
}

impl FerriteMCU {
    pub(crate) fn load_embedded_settings(&mut self) {
        let Some(root) = self.repo_root.as_ref() else {
            return;
        };
        match BoardSettings::load(root) {
            Ok(settings) => settings.apply(&mut self.embedded, root),
            Err(error) => {
                BoardSettings::default().apply(&mut self.embedded, root);
                self.embedded.message = format!("Could not load .ferrite/board.json: {error}");
                self.op_error = Some(self.embedded.message.clone());
            }
        }
    }

    fn save_embedded_settings(&mut self) {
        let Some(root) = self.repo_root.as_ref() else {
            return;
        };
        if let Err(error) = BoardSettings::from_state(&self.embedded, root).save(root) {
            self.embedded.message = format!("Could not save .ferrite/board.json: {error}");
            self.op_error = Some(self.embedded.message.clone());
        }
    }

    /// Snapshot menu choices at open time, using the same entries as the app/project menus.
    pub(crate) fn embedded_picker_entries(&self, picker: EmbeddedPicker) -> Vec<MenuEntry> {
        let label = |text: String, selected: bool| {
            if selected {
                format!("✓ {text}")
            } else {
                text
            }
        };
        match picker {
            EmbeddedPicker::Board => ESP_CHIPS
                .iter()
                .map(|&chip| {
                    MenuEntry::item(
                        label(
                            chip.to_uppercase().replace("ESP", "ESP "),
                            self.embedded.chip == chip,
                        ),
                        move |this, _, cx| {
                            this.embedded.chip = chip;
                            this.embedded.message = format!("Selected {chip}");
                            this.save_embedded_settings();
                            cx.notify();
                        },
                    )
                })
                .collect(),
            EmbeddedPicker::SerialPort => {
                if self.embedded.ports.is_empty() {
                    return vec![MenuEntry::Note(
                        if self.embedded.message.contains("Scanning") {
                            "Scanning serial ports…".into()
                        } else {
                            "No serial ports found".into()
                        },
                    )];
                }
                self.embedded
                    .ports
                    .iter()
                    .map(|port| {
                        let name = port.clone();
                        MenuEntry::item(
                            label(
                                name.clone(),
                                self.embedded.selected_port.as_ref() == Some(port),
                            ),
                            move |this, _, cx| {
                                if this.embedded.selected_port.as_deref() != Some(name.as_str()) {
                                    this.embedded.board_info = None;
                                }
                                this.embedded.selected_port = Some(name.clone());
                                this.embedded.message = format!("Selected {name}");
                                this.save_embedded_settings();
                                cx.notify();
                            },
                        )
                    })
                    .collect()
            }
            EmbeddedPicker::BuildProfile => [("Debug", false), ("Release", true)]
                .into_iter()
                .map(|(name, release)| {
                    MenuEntry::item(
                        label(name.into(), self.embedded.release_build == release),
                        move |this, _, cx| {
                            this.embedded.release_build = release;
                            this.embedded.message = format!("Build profile: {name}");
                            this.save_embedded_settings();
                            cx.notify();
                        },
                    )
                })
                .collect(),
            EmbeddedPicker::FlashBaud | EmbeddedPicker::MonitorBaud => {
                let flash = picker == EmbeddedPicker::FlashBaud;
                let choices: &[u32] = if flash {
                    &[115_200, 230_400, 460_800, 921_600]
                } else {
                    &[
                        9_600, 19_200, 38_400, 57_600, 74_880, 115_200, 230_400, 460_800,
                    ]
                };
                let selected = if flash {
                    self.embedded.flash_baud_rate
                } else {
                    self.embedded.monitor_baud_rate
                };
                choices
                    .iter()
                    .map(|&baud| {
                        MenuEntry::item(
                            label(format!("{baud} baud"), selected == baud),
                            move |this, _, cx| {
                                if flash {
                                    this.embedded.flash_baud_rate = baud;
                                } else {
                                    this.embedded.monitor_baud_rate = baud;
                                }
                                this.embedded.message = format!(
                                    "{} speed: {baud} baud",
                                    if flash { "Flash" } else { "Monitor" }
                                );
                                this.save_embedded_settings();
                                cx.notify();
                            },
                        )
                    })
                    .collect()
            }
        }
    }

    pub(crate) fn render_embedded_board_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let root = self.repo_root.as_ref()?;
        if !root.join("Cargo.toml").is_file() {
            return None;
        }
        let button = ui::icon_btn("esp-board-settings", 30.0)
            .tooltip(ui::tip("Board and serial settings"))
            .child(
                svg()
                    .path("icons/esp-board.svg")
                    .size(px(17.0))
                    .text_color(theme::get().secondary_text),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.open_embedded_settings(cx);
                }),
            );
        Some(button.into_any_element())
    }

    fn open_embedded_settings(&mut self, cx: &mut Context<Self>) {
        self.close_menu(cx);
        self.refresh_embedded_ports(cx);
        self.open_modal_window(ModalKind::EspBoard, "ESP Board Settings", 580.0, 600.0, cx);
    }

    pub(crate) fn render_embedded_toolbar(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let root = self.repo_root.as_ref()?;
        if !root.join("Cargo.toml").is_file() {
            return None;
        }
        let t = theme::get();
        let busy = self.embedded.busy.is_some();
        let monitor_is_open = self.embedded.monitor_stop.is_some();
        let flash = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_0p5()
            .child(
                div()
                    .id("esp-flash")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded_lg()
                    .when(!busy, |d| {
                        d.bg(gpui::rgb(0x16A34A))
                            .hover(|d| d.bg(gpui::rgb(0x15803D)))
                            .cursor_pointer()
                    })
                    .when(busy, |d| d.opacity(0.55))
                    .tooltip(ui::tip(if busy {
                        "ESP operation running"
                    } else {
                        "Flash firmware"
                    }))
                    .child(
                        svg()
                            .path("icons/play-circle.svg")
                            .size(px(18.0))
                            .text_color(gpui::rgb(0xFFFFFF)),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.start_embedded_operation(EmbeddedOperation::Flash, cx);
                        }),
                    ),
            )
            .child(
                ui::icon_btn("esp-actions-dropdown", 24.0)
                    .tooltip(ui::tip("Build and debug actions"))
                    .child(
                        svg()
                            .path("icons/chevron-down.svg")
                            .size(px(14.0))
                            .text_color(t.secondary_text),
                    )
                    .when(busy, |d| d.opacity(0.55))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &gpui::MouseDownEvent, _, cx| {
                            if this.embedded.busy.is_none() {
                                this.open_menu(e.position, MenuTarget::EmbeddedActions, cx);
                            }
                        }),
                    ),
            );
        let monitor =
            ui::icon_btn("esp-serial-monitor", 30.0)
                .tooltip(ui::tip(if monitor_is_open {
                    "Stop serial monitor"
                } else {
                    "Open serial monitor"
                }))
                .child(svg().path("icons/monitor.svg").size(px(17.0)).text_color(
                    if monitor_is_open {
                        gpui::rgb(0x22C55E)
                    } else {
                        t.secondary_text.into()
                    },
                ))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_embedded_monitor(cx);
                    }),
                );
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .pr_1()
                .child(flash)
                .child(monitor)
                .into_any_element(),
        )
    }

    pub(crate) fn render_esp_board_body(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = theme::get();
        let chip = self.embedded.chip.to_uppercase().replace("ESP", "ESP ");
        let port = self
            .embedded
            .selected_port
            .as_deref()
            .unwrap_or("Not selected")
            .to_string();
        let row = |title: &'static str, subtitle: SharedString, button: gpui::AnyElement| {
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap_4()
                .px_4()
                .py_3()
                .rounded_lg()
                .bg(t.main_bg)
                .border_1()
                .border_color(t.divider)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_color(t.text).child(title))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(t.line_number)
                                .child(subtitle),
                        ),
                )
                .child(button)
        };
        let picker_button =
            |id: &'static str, label: String, picker: EmbeddedPicker, cx: &mut Context<Self>| {
                div()
                    .id(id)
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(t.bg_mid)
                    .hover(|d| d.bg(t.bg_light))
                    .cursor_pointer()
                    .text_color(t.text)
                    .child(label)
                    .child(
                        svg()
                            .path("icons/chevron-down.svg")
                            .size(px(14.0))
                            .text_color(t.secondary_text),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            this.open_menu(event.position, MenuTarget::BoardSetting(picker), cx);
                        }),
                    )
                    .into_any_element()
            };
        let profile_picker = picker_button(
            "esp-profile-picker",
            if self.embedded.release_build {
                "Release"
            } else {
                "Debug"
            }
            .into(),
            EmbeddedPicker::BuildProfile,
            cx,
        );
        let flash_baud_picker = picker_button(
            "esp-flash-baud-picker",
            format!("{} baud", self.embedded.flash_baud_rate),
            EmbeddedPicker::FlashBaud,
            cx,
        );
        let monitor_baud_picker = picker_button(
            "esp-monitor-baud-picker",
            format!("{} baud", self.embedded.monitor_baud_rate),
            EmbeddedPicker::MonitorBaud,
            cx,
        );
        let auto_monitor = div()
            .id("esp-auto-monitor")
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|d| d.bg(t.bg_mid))
            .text_color(t.secondary_text)
            .child(checkbox_box(self.embedded.monitor_after_flash))
            .child("Open serial monitor after flashing")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.embedded.monitor_after_flash = !this.embedded.monitor_after_flash;
                    this.save_embedded_settings();
                    cx.notify();
                }),
            );
        let advanced_panel = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .child(row(
                "Build profile",
                "Debug builds faster; Release builds are optimized for firmware.".into(),
                profile_picker,
            ))
            .child(row(
                "Flash speed",
                "Higher speeds are faster but may not work with every USB adapter.".into(),
                flash_baud_picker,
            ))
            .child(row(
                "Serial monitor speed",
                "Must match the baud rate configured by your firmware.".into(),
                monitor_baud_picker,
            ))
            .child(auto_monitor);
        let advanced_header = div()
            .id("esp-advanced-options-toggle")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|d| d.bg(t.bg_mid))
            .text_color(t.text)
            .child("Build and serial options")
            .child(
                svg()
                    .path(if self.embedded.advanced_open {
                        "icons/chevron-down.svg"
                    } else {
                        "icons/chevron-right.svg"
                    })
                    .size(px(15.0))
                    .text_color(t.secondary_text),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.embedded.advanced_open = !this.embedded.advanced_open;
                    this.save_embedded_settings();
                    cx.notify();
                }),
            );
        let board_picker =
            picker_button("esp-window-board-picker", chip, EmbeddedPicker::Board, cx);
        let port_picker = picker_button(
            "esp-window-port-picker",
            port,
            EmbeddedPicker::SerialPort,
            cx,
        );
        let refresh = btn_secondary("esp-window-refresh", "Refresh ports").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.refresh_embedded_ports(cx);
            }),
        );
        let busy = self.embedded.busy.is_some();
        let can_fetch = !busy && self.embedded.selected_port.is_some();
        let fetch_info =
            btn_secondary_state("esp-fetch-board-info", "Fetch board info", !can_fetch).when(
                can_fetch,
                |button| {
                    button.on_click(cx.listener(|this, _, _, cx| {
                        this.start_embedded_operation(EmbeddedOperation::FetchBoardInfo, cx);
                    }))
                },
            );
        let board_info = self.embedded.board_info.as_ref().map(|info| {
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .px_4()
                .py_3()
                .rounded_lg()
                .border_1()
                .border_color(t.divider)
                .bg(t.main_bg)
                .child(
                    div()
                        .text_color(t.text)
                        .child(format!("Device on {}", info.port)),
                )
                .children(info.fields().into_iter().map(|(label, value)| {
                    div()
                        .flex()
                        .gap_3()
                        .text_size(px(12.0))
                        .child(
                            div()
                                .w(px(100.0))
                                .flex_none()
                                .text_color(t.secondary_text)
                                .child(label),
                        )
                        .child(div().text_color(t.text).child(value))
                }))
        });
        let bootloader_path = self.embedded.bootloader_path.clone();
        let bootloader_description = bootloader_path
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(
                || "Select a standalone ESP-IDF bootloader image (.bin).".into(),
                |name| SharedString::from(name.to_string_lossy().into_owned()),
            );
        let choose_bootloader = btn_secondary_state(
            "esp-choose-bootloader",
            "Choose file",
            busy || self.folder_picker_open,
        )
        .on_click(cx.listener(|this, _, _, cx| this.choose_bootloader(cx)));
        let can_burn = !busy
            && !self.folder_picker_open
            && bootloader_path.is_some()
            && self.embedded.selected_port.is_some();
        let burn_bootloader = btn_secondary_state(
            "esp-burn-bootloader",
            "Burn bootloader",
            !can_burn,
        )
        .when(can_burn, |button| {
            button.on_click(cx.listener(|this, _, _, cx| {
                if let Some(path) = this.embedded.bootloader_path.clone() {
                    this.start_embedded_operation(EmbeddedOperation::BurnBootloader(path), cx);
                }
            }))
        });
        let new_project = btn_secondary("esp-window-new-project", "New ESP project").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.open_esp_generator(window, cx);
            }),
        );
        let setup = btn_primary("esp-window-setup", "Setup toolchain").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.start_embedded_operation(EmbeddedOperation::Setup, cx);
            }),
        );
        let status = self
            .embedded
            .busy
            .as_deref()
            .unwrap_or(&self.embedded.message)
            .to_string();

        let content = div()
            .id("esp-settings-body")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .bg(t.panel_bg)
            .text_size(px(13.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .pb_2()
                    .child(
                        svg()
                            .path("icons/esp-board.svg")
                            .size(px(24.0))
                            .text_color(t.primary),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(17.0))
                                    .text_color(t.text)
                                    .child("ESP hardware"),
                            )
                            .child(
                                div()
                                    .text_color(t.secondary_text)
                                    .child("Board, serial port, and toolchain"),
                            ),
                    ),
            )
            .child(row(
                "Board",
                "Select the target MCU used for build and flash.".into(),
                board_picker,
            ))
            .child(row(
                "Serial port",
                "Choose the USB serial connection for flashing and monitor.".into(),
                port_picker,
            ))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(refresh)
                    .child(fetch_info),
            )
            .children(board_info)
            .child(advanced_header)
            .when(self.embedded.advanced_open, |d| d.child(advanced_panel))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .rounded_lg()
                    .bg(t.main_bg)
                    .border_1()
                    .border_color(t.divider)
                    .child(div().text_color(t.text).child("Bootloader"))
                    .child(
                        div()
                            .id("esp-bootloader-description")
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .text_color(t.line_number)
                            .tooltip(ui::tip(bootloader_description.clone()))
                            .child(bootloader_description),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .child(choose_bootloader.flex_shrink_0())
                            .child(burn_bootloader.flex_shrink_0()),
                    ),
            )
            .child(div().h(px(1.0)).flex_shrink_0().bg(t.divider))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(new_project)
                    .child(setup),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(t.secondary_text)
                    .child(status),
            );
        div()
            .size_full()
            .relative()
            .child(content)
            .when(
                self.context_menu
                    .as_ref()
                    .is_some_and(|menu| menu.target.host() == Some(ModalKind::EspBoard)),
                |d| d.child(self.render_context_menu(cx)),
            )
            .into_any_element()
    }

    fn choose_bootloader(&mut self, cx: &mut Context<Self>) {
        if self.folder_picker_open || self.embedded.busy.is_some() {
            return;
        }
        self.folder_picker_open = true;
        let project_root = self.repo_root.clone();
        cx.notify();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose an ESP-IDF bootloader image".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = this.update(cx, |this, cx| {
                this.folder_picker_open = false;
                if this.repo_root != project_root {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            if path
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
                            {
                                this.embedded.bootloader_path = Some(path);
                                this.embedded.message = "Bootloader image selected".into();
                                this.save_embedded_settings();
                            } else {
                                this.embedded.bootloader_path = None;
                                this.embedded.message =
                                    "Choose a bootloader image with a .bin extension".into();
                                this.save_embedded_settings();
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        this.embedded.message = format!("Could not open the file picker: {error}");
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_embedded_operation(
        &mut self,
        operation: EmbeddedOperation,
        cx: &mut Context<Self>,
    ) {
        if self.embedded.busy.is_some() {
            return;
        }
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let uses_serial = matches!(
            operation,
            EmbeddedOperation::Flash
                | EmbeddedOperation::BurnBootloader(_)
                | EmbeddedOperation::FetchBoardInfo
        );
        let fetching_board_info = matches!(operation, EmbeddedOperation::FetchBoardInfo);
        let monitor_after_flash = matches!(operation, EmbeddedOperation::Flash);
        let port = self.embedded.selected_port.clone();
        if uses_serial && port.is_none() {
            let message = if fetching_board_info {
                "Select a serial port before fetching board information"
            } else {
                "Select a serial port before flashing"
            };
            self.embedded.message = message.into();
            self.write_embedded_terminal_output(&format!("\r\n[ESP error] {message}\r\n"), cx);
            cx.notify();
            return;
        }
        let monitor_was_stopped = uses_serial
            && self.embedded.monitor_stop.take().is_some_and(|stop| {
                stop.store(true, Ordering::Release);
                true
            });
        if monitor_was_stopped {
            self.write_embedded_terminal_output(
                "\r\n[ESP] Releasing the serial port from the monitor…\r\n",
                cx,
            );
        }
        if fetching_board_info {
            self.embedded.board_info = None;
        }
        let chip = self.embedded.chip.to_string();
        let release_build = self.embedded.release_build;
        let flash_baud_rate = self.embedded.flash_baud_rate;
        self.embedded.busy = Some(format!("{}…", operation.label()));
        self.embedded.message.clear();
        self.write_embedded_terminal_output(
            &format!("\r\n\x1b[1;36m[ESP] {}\x1b[0m\r\n", operation.label()),
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            let (output_tx, mut output_rx) = futures::channel::mpsc::unbounded::<String>();
            let operation_task = cx.background_executor().spawn(async move {
                if monitor_was_stopped {
                    // The monitor's serial read has a 200 ms timeout; allow its dedicated
                    // thread to observe cancellation and release the COM port before opening it.
                    std::thread::sleep(Duration::from_millis(250));
                }
                execute_embedded_operation(
                    operation,
                    &root,
                    &chip,
                    port.as_deref(),
                    release_build,
                    flash_baud_rate,
                    |chunk| {
                        let _ = output_tx.unbounded_send(chunk.to_owned());
                    },
                )
            });
            while let Some(chunk) = output_rx.next().await {
                let _ = this.update(cx, |this, cx| {
                    this.write_embedded_terminal_output(&chunk, cx);
                });
            }
            let result = operation_task.await;
            this.update(cx, |this, cx| {
                let start_monitor_after_flash =
                    monitor_after_flash && result.is_ok() && this.embedded.monitor_after_flash;
                this.embedded.busy = None;
                this.embedded.message = match result {
                    Ok(EmbeddedOutput::Message(output)) => {
                        this.write_embedded_terminal_output(&format!("{output}\r\n"), cx);
                        concise_output(&output, "Completed")
                    }
                    Ok(EmbeddedOutput::BoardInfo(info)) => {
                        let status = format!("Fetched board information from {}", info.port);
                        if this.embedded.selected_port.as_deref() == Some(info.port.as_str()) {
                            this.embedded.board_info = Some(info);
                        }
                        status
                    }
                    Err(error) => {
                        this.write_embedded_terminal_output(
                            &format!("\x1b[1;31m[ESP error]\x1b[0m {error}\r\n"),
                            cx,
                        );
                        format!("Error: {}", concise_output(&error, "Operation failed"))
                    }
                };
                if start_monitor_after_flash {
                    this.toggle_embedded_monitor(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Tool output belongs in the same interactive terminal used by the user's shell.
    /// Opening the panel lazily preserves the normal editor layout until an ESP action runs.
    fn write_embedded_terminal_output(&mut self, output: &str, cx: &mut Context<Self>) {
        #[cfg(feature = "terminal")]
        {
            let console = self
                .term
                .tabs
                .iter()
                .position(|tab| tab.read(cx).output_only);
            let console = if let Some(index) = console {
                index
            } else {
                let view = cx.new(crate::terminal::TerminalView::output_only);
                self.term.tabs.push(view);
                self.term.panel.on_tab_added(self.term.tabs.len());
                self.term.tabs.len() - 1
            };
            if self.term.panel.active != console || !self.term.panel.open {
                self.term.panel.active = console;
                self.term.panel.open = true;
                self.term.panel.focus_pending = true;
            }
            if let Some(view) = self.term.tabs.get(console).cloned() {
                view.update(cx, |terminal, cx| terminal.write_output(output, cx));
            }
        }
        #[cfg(not(feature = "terminal"))]
        let _ = (output, cx);
    }

    pub(crate) fn refresh_embedded_ports(&mut self, cx: &mut Context<Self>) {
        let project_root = self.repo_root.clone();
        self.embedded.message = "Scanning serial ports…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ports = cx
                .background_executor()
                .spawn(async move {
                    serialport::available_ports()
                        .map(|ports| ports.into_iter().map(|p| p.port_name).collect::<Vec<_>>())
                        .map_err(|e| e.to_string())
                })
                .await;
            this.update(cx, |this, cx| {
                if this.repo_root != project_root {
                    return;
                }
                match ports {
                    Ok(ports) => {
                        this.embedded.ports = ports;
                        // Keep a saved port even when its board is temporarily unplugged.
                        if this.embedded.selected_port.is_none() {
                            this.embedded.selected_port = this.embedded.ports.first().cloned();
                            this.embedded.board_info = None;
                        }
                        this.embedded.message = if this.embedded.ports.is_empty() {
                            "No serial ports found".into()
                        } else {
                            format!("{} serial port(s) found", this.embedded.ports.len())
                        };
                    }
                    Err(error) => this.embedded.message = format!("Port scan failed: {error}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_embedded_monitor(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = self.embedded.monitor_stop.take() {
            stop.store(true, Ordering::Release);
            self.embedded.message = "Serial monitor stopped".into();
            cx.notify();
            return;
        }
        if self.embedded.busy.is_some() {
            return;
        }
        let Some(port_name) = self.embedded.selected_port.clone() else {
            self.embedded.message = "Select a serial port first".into();
            cx.notify();
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (mut sender, mut receiver) =
            futures::channel::mpsc::channel::<Result<String, String>>(64);
        self.embedded.monitor_stop = Some(stop.clone());
        self.embedded.message = format!("Connecting to {port_name}…");
        let baud_rate = self.embedded.monitor_baud_rate;
        self.write_embedded_terminal_output(
            &format!("\r\n\x1b[1;36m[Serial monitor: {port_name} @ {baud_rate} baud]\x1b[0m\r\n"),
            cx,
        );
        cx.notify();
        let monitor_thread = std::thread::Builder::new()
            .name("ferritemcu-serial-monitor".into())
            .spawn(move || {
                use futures::SinkExt;
                let mut serial = match serialport::new(port_name.clone(), baud_rate)
                    .timeout(Duration::from_millis(200))
                    .open()
                {
                    Ok(serial) => serial,
                    Err(error) => {
                        let _ = futures::executor::block_on(
                            sender.send(Err(format!("Could not open {port_name}: {error}"))),
                        );
                        return;
                    }
                };
                if futures::executor::block_on(sender.send(Ok(format!(
                    "Connected to {port_name} at {baud_rate} baud\r\n"
                ))))
                .is_err()
                {
                    return;
                }
                let mut buffer = [0u8; 1024];
                while !worker_stop.load(Ordering::Acquire) {
                    match serial.read(&mut buffer) {
                        Ok(0) => {}
                        Ok(count) => {
                            let text = String::from_utf8_lossy(&buffer[..count]).into_owned();
                            if futures::executor::block_on(sender.send(Ok(text))).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(error) => {
                            let _ = futures::executor::block_on(
                                sender.send(Err(format!("Serial read failed: {error}"))),
                            );
                            break;
                        }
                    }
                }
            });
        if let Err(error) = monitor_thread {
            self.embedded.monitor_stop = None;
            self.embedded.message = format!("Could not start serial monitor: {error}");
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            let mut monitor_error = None;
            while let Some(event) = receiver.next().await {
                let keep_reading = this
                    .update(cx, |this, cx| {
                        if !this
                            .embedded
                            .monitor_stop
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &stop))
                        {
                            return false;
                        }
                        let keep_reading = match event {
                            Ok(chunk) => {
                                this.write_embedded_terminal_output(&chunk, cx);
                                if this.embedded.message.starts_with("Connecting") {
                                    this.embedded.message = "Serial monitor connected".into();
                                }
                                true
                            }
                            Err(error) => {
                                this.embedded.message = format!("Serial monitor error: {error}");
                                this.write_embedded_terminal_output(
                                    &format!(
                                        "\r\n\x1b[1;31m[Serial monitor error]\x1b[0m {error}\r\n"
                                    ),
                                    cx,
                                );
                                monitor_error = Some(error);
                                false
                            }
                        };
                        cx.notify();
                        keep_reading
                    })
                    .unwrap_or(false);
                if !keep_reading {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                if this
                    .embedded
                    .monitor_stop
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &stop))
                {
                    this.embedded.monitor_stop = None;
                    stop.store(true, Ordering::Release);
                    if monitor_error.is_none() {
                        this.embedded.message = "Serial monitor disconnected".into();
                        this.write_embedded_terminal_output(
                            "\r\n\x1b[1;36m[Serial monitor disconnected]\x1b[0m\r\n",
                            cx,
                        );
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn stop_embedded_monitor(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = self.embedded.monitor_stop.take() {
            stop.store(true, Ordering::Release);
            self.embedded.message = "Serial monitor stopped".into();
            self.write_embedded_terminal_output(
                "\r\n\x1b[1;36m[Serial monitor stopped]\x1b[0m\r\n",
                cx,
            );
            cx.notify();
        }
    }

    pub(super) fn open_esp_generator(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_name_prompt(NamePrompt::NewEspProject, window, cx);
    }

    pub(crate) fn generate_esp_project(&mut self, name: String, cx: &mut Context<Self>) {
        if self.embedded.busy.is_some() {
            return;
        }
        let Some(workspace) = self.repo_root.clone() else {
            return;
        };
        let destination = workspace.join(&name);
        let chip = self.embedded.chip.to_string();
        self.embedded.busy = Some("Generating embedded ESP-HAL project…".into());
        self.embedded.message.clear();
        self.write_embedded_terminal_output(
            &format!("\r\n\x1b[1;36m[ESP] Generating project `{name}` for {chip}…\x1b[0m\r\n"),
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    generate_esp_hal_project(&destination, &name, &chip)
                        .map(|()| format!("ESP-HAL project created: {}", destination.display()))
                })
                .await;
            this.update(cx, |this, cx| {
                this.embedded.busy = None;
                this.embedded.message = match result {
                    Ok(message) => {
                        this.refresh(cx);
                        this.write_embedded_terminal_output(&format!("{message}\r\n"), cx);
                        message
                    }
                    Err(error) => {
                        this.write_embedded_terminal_output(
                            &format!("\x1b[1;31mProject generation failed: {error}\x1b[0m\r\n"),
                            cx,
                        );
                        format!("Project generation failed: {error}")
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

pub(super) enum EmbeddedOperation {
    Build,
    Flash,
    BurnBootloader(PathBuf),
    FetchBoardInfo,
    Debug,
    Setup,
}

impl EmbeddedOperation {
    fn label(&self) -> &'static str {
        match self {
            Self::Build => "Building firmware",
            Self::Flash => "Building and flashing",
            Self::BurnBootloader(_) => "Burning bootloader",
            Self::FetchBoardInfo => "Fetching board information",
            Self::Debug => "Building and starting debugger",
            Self::Setup => "Installing Espressif toolchain",
        }
    }
}

enum EmbeddedOutput {
    Message(String),
    BoardInfo(EspBoardInfo),
}

fn execute_embedded_operation(
    operation: EmbeddedOperation,
    root: &std::path::Path,
    chip: &str,
    port: Option<&str>,
    release_build: bool,
    flash_baud_rate: u32,
    mut on_output: impl FnMut(&str),
) -> Result<EmbeddedOutput, String> {
    let result = match operation {
        EmbeddedOperation::Build => cargo_build(root, release_build, &mut on_output),
        EmbeddedOperation::Setup => {
            on_output("\r\n[ESP] Installing the Espressif Rust toolchain…\r\n");
            setup_esp_toolchain()
        }
        EmbeddedOperation::Flash => {
            let port = port.ok_or("Select a serial port before flashing")?;
            cargo_build(root, release_build, &mut on_output)?;
            let elf = find_firmware_elf(root, release_build)?;
            on_output(&format!(
                "\r\n[ESP] Flashing {} to {port}…\r\n",
                elf.display()
            ));
            flash_firmware(&elf, chip, port, flash_baud_rate, &mut on_output)?;
            Ok(format!("Flashed {} to {port}", elf.display()))
        }
        EmbeddedOperation::BurnBootloader(path) => {
            let port = port.ok_or("Select a serial port before burning the bootloader")?;
            burn_bootloader(&path, chip, port, flash_baud_rate, &mut on_output)?;
            Ok(format!("Burned bootloader {} to {port}", path.display()))
        }
        EmbeddedOperation::FetchBoardInfo => {
            let port = port.ok_or("Select a serial port before fetching board information")?;
            let info = fetch_esp_board_info(port, &mut on_output)?;
            return Ok(EmbeddedOutput::BoardInfo(info));
        }
        EmbeddedOperation::Debug => {
            cargo_build(root, release_build, &mut on_output)?;
            let elf = find_firmware_elf(root, release_build)?;
            on_output(&format!(
                "\r\n[ESP] Connecting debugger to {}…\r\n",
                elf.display()
            ));
            debug_firmware(&elf, chip)
        }
    };
    result.map(EmbeddedOutput::Message)
}

/// Cargo has no stable library API for driving builds; keep the process isolated
/// in the background executor, capture output, and never block GPUI's main thread.
fn cargo_build(
    root: &std::path::Path,
    release: bool,
    on_output: &mut impl FnMut(&str),
) -> Result<String, String> {
    run_cargo(root, &["build"], release, on_output)
}

fn run_cargo(
    root: &std::path::Path,
    args: &[&str],
    release: bool,
    on_output: &mut impl FnMut(&str),
) -> Result<String, String> {
    let mut command = Command::new("cargo");
    if requires_esp_toolchain(root) {
        // A process-level RUSTUP_TOOLCHAIN override (common in IDE launches) can mask the
        // project's rust-toolchain.toml. Cargo's explicit +toolchain selector takes precedence
        // and is required for Espressif's Xtensa compiler/sysroot.
        command.arg("+esp");
        on_output("[ESP] Using Espressif `esp` Rust toolchain for Xtensa target.\r\n");
    }
    command.args(args);
    if release {
        command.arg("--release");
    }
    let mut child = command
        .current_dir(root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start Cargo: {error}. Install Rust using rustup."))?;

    let stdout = child.stdout.take().ok_or("Cargo stdout was not captured")?;
    let stderr = child.stderr.take().ok_or("Cargo stderr was not captured")?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let stdout_sender = sender.clone();
    let stdout_reader = std::thread::Builder::new()
        .name("ferritemcu-cargo-stdout".into())
        .spawn(move || forward_process_output(stdout, stdout_sender))
        .map_err(|error| format!("Could not read Cargo output: {error}"))?;
    let stderr_reader = std::thread::Builder::new()
        .name("ferritemcu-cargo-stderr".into())
        .spawn(move || forward_process_output(stderr, sender))
        .map_err(|error| format!("Could not read Cargo errors: {error}"))?;

    while let Ok(chunk) = receiver.recv() {
        on_output(&chunk);
    }
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();
    let status = child
        .wait()
        .map_err(|error| format!("Could not wait for Cargo to finish: {error}"))?;
    if status.success() {
        Ok(if release {
            "Cargo release build completed successfully".into()
        } else {
            "Cargo debug build completed successfully".into()
        })
    } else {
        Err(format!("Cargo exited with {status}"))
    }
}

fn requires_esp_toolchain(root: &std::path::Path) -> bool {
    [
        root.join(".cargo/config.toml"),
        root.join(".cargo/config"),
        root.join("rust-toolchain.toml"),
        root.join("rust-toolchain"),
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok())
    .any(|config| {
        let config = config.to_ascii_lowercase();
        config.contains("xtensa-")
            || config.lines().any(|line| {
                let line = line.trim();
                line.starts_with("channel") && line.contains("esp")
            })
    })
}

fn forward_process_output(mut input: impl Read, sender: std::sync::mpsc::Sender<String>) {
    let mut buffer = [0u8; 4096];
    loop {
        match input.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if sender
                    .send(String::from_utf8_lossy(&buffer[..count]).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn setup_esp_toolchain() -> Result<String, String> {
    // The vendored espup manifest uses reqwest without selecting a TLS crypto
    // provider; install ring explicitly once for reqwest/rustls before download.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let targets = espup::targets::parse_targets("all")
        .map_err(|e| format!("Invalid ESP target list: {e}"))?;
    let options = espup::cli::InstallOpts {
        default_host: None,
        esp_riscv_gcc: false,
        export_file: None,
        disable_timeouts: false,
        extended_llvm: false,
        log_level: "info".into(),
        name: "esp".into(),
        stable_version: "stable".into(),
        skip_version_parse: false,
        std: false,
        targets,
        toolchain_version: None,
        crosstool_toolchain_version: None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Could not initialize ESP setup runtime: {e}"))?;
    runtime
        .block_on(espup::toolchain::install(
            options,
            espup::toolchain::InstallMode::Install,
        ))
        .map_err(|e| format!("espup toolchain setup failed: {e}"))?;
    Ok("Espressif Rust toolchain installed. Restart FerriteMCU or reopen the project to refresh environment variables.".into())
}

fn flash_firmware(
    elf_path: &std::path::Path,
    chip_name: &str,
    port_name: &str,
    baud_rate: u32,
    on_output: &mut impl FnMut(&str),
) -> Result<(), String> {
    use espflash::{
        flasher::{FlashData, FlashSettings},
        image_format::idf::IdfBootloaderFormat,
        target::XtalFrequency,
    };
    let chip = Chip::from_str(chip_name)
        .map_err(|e| format!("Unsupported ESP chip `{chip_name}`: {e}"))?;
    let mut flasher = connect_esp_flasher(chip, port_name, baud_rate)?;
    on_output(&format!(
        "[ESP] Connected to {chip_name} on {port_name} at {baud_rate} baud. Preparing image…\r\n"
    ));
    let bytes = std::fs::read(elf_path).map_err(|e| format!("Could not read firmware ELF: {e}"))?;
    let flash_data = FlashData::new(
        FlashSettings::default(),
        0,
        None,
        chip,
        XtalFrequency::default(),
    );
    let image = IdfBootloaderFormat::new(&bytes, &flash_data, None, None, None, None)
        .map_err(|e| format!("Could not prepare firmware image: {e}"))?;
    flasher
        .load_image_to_flash(&mut TerminalFlashProgress::new(on_output), image.into())
        .map_err(|e| format!("Flash failed: {e}"))
}

fn burn_bootloader(
    path: &Path,
    chip_name: &str,
    port_name: &str,
    baud_rate: u32,
    on_output: &mut impl FnMut(&str),
) -> Result<(), String> {
    let chip = Chip::from_str(chip_name)
        .map_err(|e| format!("Unsupported ESP chip `{chip_name}`: {e}"))?;
    let address = chip.boot_address();
    // The standard ESP-IDF layout places the partition table at 0x8000.
    let max_size = (0x8000 - address) as usize;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(max_size as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if bytes.len() > max_size {
        return Err(format!(
            "Bootloader exceeds {max_size} bytes and would overlap the standard partition table"
        ));
    }
    let validation = validate_bootloader_image(&bytes, chip.id());
    validation.map_err(|error| format!("{}: {error}", path.display()))?;

    let mut flasher = connect_esp_flasher(chip, port_name, baud_rate)?;
    if flasher.secure_download_mode() {
        return Err("Burning bootloaders in Secure Download Mode is unsupported".into());
    }
    on_output(&format!(
        "[ESP] Writing {} to {chip_name} on {port_name} at {address:#06x} ({baud_rate} baud)…\r\n",
        path.display()
    ));
    flasher
        .write_bin_to_flash(address, &bytes, &mut TerminalFlashProgress::new(on_output))
        .map_err(|e| format!("Bootloader flash failed: {e}"))
}

fn validate_bootloader_image(bytes: &[u8], chip_id: u16) -> Result<(), &'static str> {
    const IMAGE_HEADER_SIZE: usize = 24;
    const IMAGE_MAGIC: u8 = 0xe9;
    const CHECKSUM_SEED: u8 = 0xef;
    const INVALID_IMAGE: &str = "Invalid or incomplete ESP bootloader image";

    let (header, mut segments) = bytes
        .split_at_checked(IMAGE_HEADER_SIZE)
        .ok_or(INVALID_IMAGE)?;
    if header[0] != IMAGE_MAGIC || header[1] == 0 || header[23] > 1 {
        return Err(INVALID_IMAGE);
    }
    if u16::from_le_bytes([header[12], header[13]]) != chip_id {
        return Err("Bootloader image targets a different ESP chip");
    }
    let mut checksum = CHECKSUM_SEED;
    for _ in 0..header[1] {
        let (segment_header, data) = segments.split_at_checked(8).ok_or(INVALID_IMAGE)?;
        let length = u32::from_le_bytes([
            segment_header[4],
            segment_header[5],
            segment_header[6],
            segment_header[7],
        ]) as usize;
        let (segment, remaining) = data.split_at_checked(length).ok_or(INVALID_IMAGE)?;
        checksum = segment
            .iter()
            .fold(checksum, |checksum, byte| checksum ^ byte);
        segments = remaining;
    }
    // The checksum is the final byte of the next 16-byte block, before any SHA-256 digest.
    let checksum_offset = (bytes.len() - segments.len()) | 15;
    if bytes.get(checksum_offset) != Some(&checksum)
        || bytes.len() < checksum_offset + 1 + usize::from(header[23]) * 32
    {
        return Err(INVALID_IMAGE);
    }
    Ok(())
}

fn connect_esp_flasher(chip: Chip, port_name: &str, baud_rate: u32) -> Result<Flasher, String> {
    let connection = open_esp_connection(port_name)?;
    Flasher::connect(connection, true, true, false, Some(chip), Some(baud_rate))
        .map_err(|e| format!("Could not connect to the ESP device: {e}"))
}

fn open_esp_connection(port_name: &str) -> Result<Connection, String> {
    use espflash::connection::{ResetAfterOperation, ResetBeforeOperation};
    let port_info = serialport::available_ports()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|info| info.port_name == port_name)
        .ok_or_else(|| format!("Serial port {port_name} is no longer available"))?;
    let serialport::SerialPortType::UsbPort(usb_info) = port_info.port_type else {
        return Err("espflash requires a USB serial port with USB VID/PID information".into());
    };
    let serial = open_espflash_port(port_name)?;
    Ok(Connection::new(
        serial,
        usb_info,
        ResetAfterOperation::HardReset,
        ResetBeforeOperation::DefaultReset,
        115_200,
    ))
}

fn fetch_esp_board_info(
    port: &str,
    on_output: &mut impl FnMut(&str),
) -> Result<EspBoardInfo, String> {
    let connection = open_esp_connection(port)?;
    let mut flasher = Flasher::connect(connection, false, false, false, None, None)
        .map_err(|error| format!("Could not connect to the ESP device on {port}: {error}"))?;
    let chip = flasher.chip();
    let details = if flasher.secure_download_mode() {
        Ok(None)
    } else {
        flasher.device_info().map(Some)
    };
    let reset = flasher.connection().reset_after(false, chip);
    let info = EspBoardInfo {
        port: port.into(),
        chip,
        details: details.map_err(|error| format!("Could not read board information: {error}"))?,
    };

    on_output(&format!("[ESP] Device on {port}\r\n"));
    for (label, value) in info.fields() {
        on_output(&format!("{label}: {value}\r\n"));
    }
    reset.map_err(|error| {
        format!("Read board information on {port}, but could not restart the device: {error}")
    })?;
    Ok(info)
}

impl EspBoardInfo {
    fn fields(&self) -> Vec<(&'static str, String)> {
        let mut fields = vec![("Detected chip", self.chip.to_string())];
        let Some(details) = &self.details else {
            fields.push(("Device mode", "Secure Download Mode".into()));
            return fields;
        };
        if let Some((major, minor)) = details.revision {
            fields.push(("Revision", format!("v{major}.{minor}")));
        }
        let flash_kib = details.flash_size.size() / 1024;
        let flash_size = if flash_kib < 1024 {
            format!("{flash_kib} KiB")
        } else {
            format!("{} MiB", flash_kib / 1024)
        };
        fields.extend([
            ("Flash size", flash_size),
            ("Crystal", details.crystal_frequency.to_string()),
        ]);
        if let Some(mac) = &details.mac_address {
            fields.push(("MAC address", mac.clone()));
        }
        if !details.features.is_empty() {
            fields.push(("Features", details.features.join(", ")));
        }
        fields
    }
}

/// Reports real espflash transfer/checksum callbacks in the application's terminal.
struct TerminalFlashProgress<'a> {
    on_output: &'a mut dyn FnMut(&str),
    total_bytes: usize,
    last_percentage: Option<u8>,
}

impl<'a> TerminalFlashProgress<'a> {
    fn new(on_output: &'a mut dyn FnMut(&str)) -> Self {
        Self {
            on_output,
            total_bytes: 0,
            last_percentage: None,
        }
    }
}

impl espflash::target::ProgressCallbacks for TerminalFlashProgress<'_> {
    fn init(&mut self, address: u32, total: usize) {
        self.total_bytes = total;
        self.last_percentage = Some(0);
        (self.on_output)(&format!(
            "[ESP Flash] Writing {total} bytes at 0x{address:08X}: 0%\r"
        ));
    }

    fn update(&mut self, current: usize) {
        let percentage = if self.total_bytes == 0 {
            100
        } else {
            current
                .saturating_mul(100)
                .saturating_div(self.total_bytes)
                .min(100) as u8
        };
        if self.last_percentage != Some(percentage) {
            self.last_percentage = Some(percentage);
            (self.on_output)(&format!(
                "\r[ESP Flash] {percentage}% ({current}/{} bytes)",
                self.total_bytes
            ));
        }
    }

    fn verifying(&mut self) {
        (self.on_output)("\r\n[ESP Flash] Verifying written data…\r\n");
    }

    fn finish(&mut self, skipped: bool) {
        let status = if skipped {
            "complete (identical data skipped)"
        } else {
            "complete"
        };
        (self.on_output)(&format!("\r\n[ESP Flash] Flash {status}.\r\n"));
    }
}

#[cfg(windows)]
fn open_espflash_port(name: &str) -> Result<espflash::connection::Port, String> {
    serialport::new(name, 115_200)
        .timeout(Duration::from_secs(2))
        .open_native()
        .map_err(|e| format!("Could not open {name}: {e}"))
}
#[cfg(unix)]
fn open_espflash_port(name: &str) -> Result<espflash::connection::Port, String> {
    serialport::new(name, 115_200)
        .timeout(Duration::from_secs(2))
        .open_native()
        .map_err(|e| format!("Could not open {name}: {e}"))
}

fn debug_firmware(elf_path: &std::path::Path, chip: &str) -> Result<String, String> {
    let lister = probe_rs::probe::list::Lister::new();
    let probes = lister.list_all();
    let probe_info = probes.first().ok_or(
        "No supported debug probe found. Connect a JTAG probe (USB-UART adapters cannot debug).",
    )?;
    let probe = lister
        .open(probe_info.clone())
        .map_err(|e| format!("Could not open debug probe: {e}"))?;
    let mut session = probe
        .attach(chip, probe_rs::Permissions::default())
        .map_err(|e| format!("Could not attach to {chip}: {e}"))?;
    let bytes = std::fs::read(elf_path).map_err(|e| format!("Could not read firmware ELF: {e}"))?;
    let mut loader = session.target().flash_loader();
    loader
        .load_elf_data(&mut &bytes[..])
        .map_err(|e| format!("Could not prepare firmware for probe-rs: {e}"))?;
    loader
        .commit(&mut session, probe_rs::flashing::DownloadOptions::default())
        .map_err(|e| format!("probe-rs could not flash the firmware: {e}"))?;
    let mut core = session
        .core(0)
        .map_err(|e| format!("Could not access target core: {e}"))?;
    core.reset()
        .map_err(|e| format!("Could not reset target core: {e}"))?;
    core.run()
        .map_err(|e| format!("Could not resume target core: {e}"))?;
    Ok(format!("probe-rs flashed and started {chip}. The board is running; source-level breakpoints are not yet exposed in the editor."))
}

fn generate_esp_hal_project(
    destination: &std::path::Path,
    project_name: &str,
    chip: &str,
) -> Result<(), String> {
    use esp_generate::{config, manifest::Emit, plugin, process, Loaded, TemplateSource};
    use std::collections::HashSet;
    if !valid_project_name(project_name) {
        return Err("Project names may contain ASCII letters, digits, `_`, and `-`, and must start with a letter or digit.".into());
    }
    if destination.exists() {
        return Err(format!(
            "Destination already exists: {}",
            destination.display()
        ));
    }
    let loaded = Loaded::open(TemplateSource::Bundled)
        .map_err(|e| format!("Could not load bundled esp-generate template: {e}"))?;
    let flat = config::flatten_options(&loaded.template.options);
    let selected = vec![chip.to_string()];
    let missing = loaded.template.missing_required_groups(&selected);
    if !missing.is_empty() {
        return Err(format!(
            "ESP project template requires selection(s): {}",
            missing.join(", ")
        ));
    }
    let mut facts = loaded
        .resolved
        .facts(&plugin::selection(selected.clone(), &flat))
        .map_err(|e| format!("Could not resolve ESP template facts: {e}"))?;
    let options = loaded
        .template
        .all_options()
        .into_iter()
        .map(|o| o.name.clone())
        .chain(flat.iter().map(|o| o.name.clone()))
        .collect::<HashSet<_>>();
    let groups = loaded
        .template
        .all_options()
        .into_iter()
        .map(|o| o.selection_group.clone())
        .chain(flat.iter().map(|o| o.selection_group.clone()))
        .filter(|group| !group.is_empty())
        .collect::<HashSet<_>>();
    facts.vocabulary.options = Some(options);
    facts.vocabulary.groups = Some(groups);
    facts.set_value("generate_version", env!("CARGO_PKG_VERSION"));
    facts.set_value("project_name", project_name);
    facts.set_value(
        "generate_parameters",
        format!("--option {chip} {project_name}"),
    );
    facts.set_value("esp_hal_version_full", "1.2.2");
    let toolchain = if matches!(chip, "esp32" | "esp32s2" | "esp32s3") {
        "esp"
    } else {
        "stable"
    };
    facts.set_value("rust_toolchain", toolchain);
    let mut groups_selected = Vec::new();
    for selected_name in &selected {
        if let Some((_, option)) = config::find_option(selected_name, &flat) {
            if !option.selection_group.is_empty()
                && !groups_selected.contains(&option.selection_group)
            {
                groups_selected.push(option.selection_group.clone());
            }
            for (key, value) in &option.sets {
                if let Some(value) = value.as_scalar() {
                    facts.set_value(key.clone(), value);
                }
            }
        }
    }
    let renderer = process::Renderer::new(&selected, &groups_selected, &facts);
    let mut files = Vec::new();
    for (source_path, contents) in loaded.source.files().map_err(|e| e.clone())? {
        let Emit::When { condition, output } = loaded.manifest.emit(&source_path) else {
            continue;
        };
        if let Some(condition) = condition {
            if !renderer
                .evaluate(condition, &format!("emit condition for {source_path}"))
                .map_err(|e| format!("{source_path}: {e}"))?
            {
                continue;
            }
        }
        let mut include = |path: &str| loaded.source.read(path).map(std::borrow::Cow::into_owned);
        let rendered = renderer
            .render(&contents, &mut include)
            .map_err(|e| format!("{source_path}: {e}"))?;
        let out_path = match output {
            Some(path) => renderer
                .output_path(path, &format!("output path for {source_path}"))
                .map_err(|e| e.to_string())?,
            None => source_path.clone(),
        };
        if !process::is_safe_relative_path(&out_path) {
            return Err(format!("Unsafe generated path: {out_path}"));
        }
        files.push((out_path, rendered));
    }
    let parent = destination
        .parent()
        .ok_or("Project destination has no parent directory")?;
    let staging = parent.join(format!(
        ".{}.ferritemcu-staging-{}",
        project_name,
        std::process::id()
    ));
    if staging.exists() {
        return Err(format!(
            "A previous generation is using the staging folder {}",
            staging.display()
        ));
    }
    std::fs::create_dir(&staging)
        .map_err(|e| format!("Could not create staging folder {}: {e}", staging.display()))?;
    let write_result = (|| {
        for (relative, contents) in files {
            let path = staging.join(&relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
            }
            std::fs::write(&path, contents)
                .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
        }
        Ok::<(), String>(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staging, destination) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!(
            "Could not finish generated project at {}: {error}",
            destination.display()
        ));
    }
    Ok(())
}

fn valid_project_name(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}

fn find_firmware_elf(root: &std::path::Path, release: bool) -> Result<std::path::PathBuf, String> {
    let metadata = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cargo metadata failed: {e}"))?;
    if !metadata.status.success() {
        return Err(String::from_utf8_lossy(&metadata.stderr).trim().to_string());
    }
    let json: serde_json::Value = serde_json::from_slice(&metadata.stdout)
        .map_err(|e| format!("Invalid cargo metadata: {e}"))?;
    let target_dir = json
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or("Cargo metadata omitted target directory")?;
    let default_id = json
        .get("workspace_default_members")
        .and_then(serde_json::Value::as_array)
        .and_then(|v| v.first())
        .and_then(serde_json::Value::as_str);
    let packages = json
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or("Cargo metadata omitted packages")?;
    let package = packages
        .iter()
        .find(|p| p.get("id").and_then(serde_json::Value::as_str) == default_id)
        .or_else(|| packages.first())
        .ok_or("Cargo workspace has no package")?;
    let names = package
        .get("targets")
        .and_then(serde_json::Value::as_array)
        .ok_or("Cargo package has no targets")?
        .iter()
        .filter(|target| {
            target
                .get("kind")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"))
        })
        .filter_map(|target| target.get("name").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Err("No binary firmware target exists in this Cargo package".into());
    }
    let profile = if release { "release" } else { "debug" };
    let mut directories = vec![std::path::Path::new(target_dir).join(profile)];
    if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                directories.push(entry.path().join(profile));
            }
        }
    }
    for directory in directories {
        for name in &names {
            for candidate in [directory.join(name), directory.join(format!("{name}.elf"))] {
                if std::fs::read(&candidate).is_ok_and(|bytes| bytes.starts_with(b"\x7fELF")) {
                    return Ok(candidate);
                }
            }
        }
    }
    Err("Build completed but no ELF artifact was found. Confirm the package target is configured for an ESP chip.".into())
}

fn concise_output(output: &str, fallback: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return fallback.into();
    }
    let lines = trimmed.lines().rev().take(3).collect::<Vec<_>>();
    let mut text = lines.into_iter().rev().collect::<Vec<_>>().join(" · ");
    if text.len() > 220 {
        text.truncate(text.floor_char_boundary(217));
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    struct SettingsProject(PathBuf);

    impl SettingsProject {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ferrite-board-settings-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for SettingsProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn board_settings_persist_choices_and_relative_bootloader_between_launches() {
        let project = SettingsProject::new();
        let mut settings = BoardSettings::load(&project.0).unwrap();
        assert!(project.0.join(".ferrite/board.json").is_file());
        settings.chip = "esp32s3".into();
        settings.selected_port = Some("COM99".into());
        settings.release_build = true;
        settings.flash_baud_rate = 921_600;
        settings.monitor_baud_rate = 9_600;
        settings.monitor_after_flash = true;
        settings.advanced_open = true;
        settings.bootloader_path = Some("firmware/boot.bin".into());
        settings.save(&project.0).unwrap();
        let mut state = EmbeddedState::default();
        BoardSettings::load(&project.0)
            .unwrap()
            .apply(&mut state, &project.0);
        assert_eq!(state.chip, "esp32s3");
        assert_eq!(state.selected_port.as_deref(), Some("COM99"));
        assert!(state.release_build && state.monitor_after_flash && state.advanced_open);
        assert_eq!(
            (state.flash_baud_rate, state.monitor_baud_rate),
            (921_600, 9_600)
        );
        assert_eq!(
            state.bootloader_path,
            Some(project.0.join("firmware/boot.bin"))
        );
        assert!(state.busy.is_none() && state.monitor_stop.is_none());
        assert_eq!(
            BoardSettings::from_state(&state, &project.0).bootloader_path,
            Some("firmware/boot.bin".into())
        );
        assert_eq!(
            std::fs::read_dir(project.0.join(".ferrite"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn board_settings_invalid_file_is_preserved_and_missing_fields_use_defaults() {
        let project = SettingsProject::new();
        BoardSettings::load(&project.0).unwrap();
        let path = project.0.join(".ferrite/board.json");
        std::fs::write(&path, "{ broken").unwrap();
        assert!(BoardSettings::load(&project.0).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        std::fs::write(&path, r#"{"chip":"unknown","flash_baud_rate":0}"#).unwrap();
        let mut state = EmbeddedState::default();
        BoardSettings::load(&project.0)
            .unwrap()
            .apply(&mut state, &project.0);
        assert_eq!(state.chip, "esp32c3");
        assert_eq!(state.flash_baud_rate, 460_800);
        assert_eq!(state.monitor_baud_rate, 115_200);
    }

    #[gpui::test]
    fn board_settings_menu_autosaves_and_projects_restore_independent_choices(
        cx: &mut gpui::TestAppContext,
    ) {
        let first = SettingsProject::new();
        let second = SettingsProject::new();
        let win = cx.add_window(|_, cx| {
            FerriteMCU::new(Some(first.0.clone()), Keymap::default(), false, cx)
        });
        win.update(cx, |app, window, cx| {
            app.open_menu_by_key(
                point(px(200.0), px(120.0)),
                MenuTarget::BoardSetting(EmbeddedPicker::Board),
                cx,
            );
            app.menu_down(&MenuDown, window, cx);
            app.menu_confirm(&MenuConfirm, window, cx);
            assert_eq!(BoardSettings::load(&first.0).unwrap().chip, ESP_CHIPS[1]);
            app.open_project(second.0.clone(), cx);
            assert_eq!(app.embedded.chip, "esp32c3");
            app.embedded.chip = "esp32s3";
            app.embedded.selected_port = Some("COM99".into());
            app.save_embedded_settings();
            app.open_project(first.0.clone(), cx);
            assert_eq!(app.embedded.chip, ESP_CHIPS[1]);
            assert!(app.embedded.selected_port.is_none());
            assert_eq!(BoardSettings::load(&second.0).unwrap().chip, "esp32s3");
        })
        .unwrap();
        let reopened =
            cx.new(|cx| FerriteMCU::new(Some(second.0.clone()), Keymap::default(), false, cx));
        reopened.read_with(cx, |app, _| {
            assert_eq!(app.embedded.chip, "esp32s3");
            assert_eq!(app.embedded.selected_port.as_deref(), Some("COM99"));
        });
    }

    #[test]
    fn bootloader_validation_checks_chip_and_image_integrity() {
        let chip_id = Chip::Esp32c3.id();
        let mut image = [0; 48];
        image[0] = 0xe9;
        image[1] = 1;
        image[12..14].copy_from_slice(&chip_id.to_le_bytes());
        image[28..32].copy_from_slice(&4u32.to_le_bytes());
        image[32..36].copy_from_slice(&[1, 2, 3, 4]);
        image[47] = 0xeb;

        assert!(validate_bootloader_image(&image, chip_id).is_ok());
        assert!(validate_bootloader_image(&image, Chip::Esp32s3.id()).is_err());
        assert!(validate_bootloader_image(&image[..47], chip_id).is_err());
        image[32] ^= 1;
        assert!(validate_bootloader_image(&image, chip_id).is_err());
    }

    #[gpui::test]
    fn board_settings_all_selectors_use_the_shared_menu(cx: &mut gpui::TestAppContext) {
        let win = cx.add_window(|_, cx| FerriteMCU::new(None, Keymap::default(), false, cx));
        win.update(cx, |app, window, cx| {
            app.embedded.ports = vec!["COM3".into(), "COM9".into()];
            app.embedded.selected_port = Some("COM3".into());
            app.embedded.board_info = Some(EspBoardInfo {
                port: "COM3".into(),
                chip: Chip::Esp32c3,
                details: None,
            });
            for picker in [EmbeddedPicker::Board, EmbeddedPicker::SerialPort, EmbeddedPicker::BuildProfile, EmbeddedPicker::FlashBaud, EmbeddedPicker::MonitorBaud] {
                app.open_menu_by_key(point(px(200.0), px(120.0)), MenuTarget::BoardSetting(picker), cx);
                let menu = app.context_menu.as_ref().unwrap();
                assert!(menu.target.host() == Some(ModalKind::EspBoard));
                assert_eq!(menu.entries.iter().filter(|item| matches!(item, MenuEntry::Item { label, .. } if label.starts_with('✓'))).count(), 1);
                app.menu_down(&MenuDown, window, cx);
                app.menu_confirm(&MenuConfirm, window, cx);
                assert!(app.context_menu.is_none());
            }
            assert_eq!(app.embedded.chip, ESP_CHIPS[1]);
            assert_eq!(app.embedded.selected_port.as_deref(), Some("COM9"));
            assert!(app.embedded.board_info.is_none());
            assert!(app.embedded.release_build);
            assert_eq!(app.embedded.flash_baud_rate, 230_400);
            assert_eq!(app.embedded.monitor_baud_rate, 19_200);
        }).unwrap();
    }

    #[gpui::test]
    fn board_menu_keyboard_confirm_and_escape_keep_the_modal_open(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| apply_keymap(cx, &Keymap::default()));
        let app = cx.new(|cx| FerriteMCU::new(None, Keymap::default(), false, cx));
        let win = cx.add_window(|_, cx| {
            ModalWindow::new(
                app.clone(),
                ModalKind::EspBoard,
                "Board Settings".into(),
                cx,
            )
        });
        win.update(cx, |view, window, cx| {
            window.focus(&view.focus);
            view.ferritemcu.update(cx, |app, cx| {
                app.open_menu_by_key(
                    point(px(200.0), px(120.0)),
                    MenuTarget::BoardSetting(EmbeddedPicker::BuildProfile),
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();
        for key in ["down", "enter"] {
            win.update(cx, |_, window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        app.update(cx, |app, _| {
            assert!(app.embedded.release_build);
            assert!(app.context_menu.is_none());
        });
        win.update(cx, |view, _, cx| {
            view.ferritemcu.update(cx, |app, cx| {
                app.open_menu_by_key(
                    point(px(200.0), px(120.0)),
                    MenuTarget::BoardSetting(EmbeddedPicker::Board),
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();
        win.update(cx, |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            win.update(cx, |_, _, _| ()).is_ok(),
            "Escape dismisses the menu, not Board Settings"
        );
        app.update(cx, |app, _| assert!(app.context_menu.is_none()));
    }

    #[gpui::test]
    fn empty_port_selector_is_a_note_without_an_action(cx: &mut gpui::TestAppContext) {
        let app = cx.new(|cx| FerriteMCU::new(None, Keymap::default(), false, cx));
        app.update(cx, |app, cx| {
            app.open_menu_by_key(
                point(px(200.0), px(120.0)),
                MenuTarget::BoardSetting(EmbeddedPicker::SerialPort),
                cx,
            );
            let menu = app.context_menu.as_ref().unwrap();
            assert!(matches!(menu.entries.as_slice(), [MenuEntry::Note(_)]));
            assert!(menu.hl.is_none());
        });
    }

    #[gpui::test]
    fn board_menu_scrolls_with_keyboard_and_dismisses_on_outside_click(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| apply_keymap(cx, &Keymap::default()));
        let app = cx.new(|cx| FerriteMCU::new(None, Keymap::default(), false, cx));
        let (view, vcx) = cx.add_window_view(|_, cx| {
            ModalWindow::new(
                app.clone(),
                ModalKind::EspBoard,
                "Board Settings".into(),
                cx,
            )
        });
        app.update(vcx, |app, cx| {
            app.embedded.ports = (0..50).map(|i| format!("COM{i}")).collect();
            app.open_menu_by_key(
                point(px(200.0), px(120.0)),
                MenuTarget::BoardSetting(EmbeddedPicker::SerialPort),
                cx,
            );
        });
        vcx.run_until_parked();
        for _ in 0..35 {
            vcx.update(|window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse("down").unwrap(), cx);
            });
        }
        vcx.run_until_parked();
        app.read_with(vcx, |app, _| {
            let menu = app.context_menu.as_ref().unwrap();
            assert_eq!(menu.hl, Some(35));
            assert!(
                menu.scroll.offset().y < px(0.0),
                "long menus keep the highlighted item in view"
            );
        });
        vcx.simulate_click(point(px(20.0), px(400.0)), gpui::Modifiers::none());
        vcx.run_until_parked();
        app.read_with(vcx, |app, _| assert!(app.context_menu.is_none()));
        view.read_with(vcx, |view, _| assert!(view.kind == ModalKind::EspBoard));
    }
}
