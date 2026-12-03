//! Projects landing view (recents, welcome hero) + project open/switch/session plumbing.
//! Crate-root child module.

use crate::*;

impl FerriteMCU {
    pub(crate) fn render_projects(
        &self,
        ui: &'static str,
        fs: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // No recent projects → the animated welcome hero (no search box, nothing to search).
        if self.recents.paths.is_empty() {
            return self.render_welcome(ui, fs, cx);
        }
        let query = self.project_search.read(cx).text().to_lowercase();

        // A draggable title strip holds the macOS traffic lights on its own line, so the search
        // row sits cleanly *below* them (not tucked under the close/minimise buttons). Off
        // macOS it holds the menu button (and, drawing its own decorations, the window's).
        let titlebar = self.render_bare_title_strip(38.0, cx);
        // One row below the titlebar: search box fills the left, New Project / Open inline right.
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme::get().divider)
            // ↑↓ / ⏎ from the search box walk + open the recents below (issue #81).
            .child(
                nav_keys(
                    div().key_context(ui::nav::NAV_LIST),
                    NavTarget::Projects,
                    cx,
                )
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_color(theme::get().line_number)
                .child(
                    svg()
                        .path("icons/search.svg")
                        .size(px(15.0))
                        .text_color(theme::get().line_number),
                )
                .child(div().flex_1().child(self.project_search.clone())),
            )
            .child(
                btn_secondary("projects-new", "New Project")
                    .py_1p5()
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _e, _w, cx| this.pick_folder(cx)),
                    ),
            )
            .child(
                btn_primary("projects-open", "Open")
                    .py_1p5()
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _e, _w, cx| this.pick_folder(cx)),
                    ),
            );

        let body = self.render_recents_list(&query, cx);

        let mut root = div()
            .key_context("FerriteMCU")
            .track_focus(&self.focus_handle)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::get().main_bg)
            .font_family(ui)
            .text_size(fs)
            .child(titlebar)
            .child(header)
            .child(body)
            // Git-op error + crash banners pinned to the bottom of the window.
            .when(self.op_error.is_some(), |d| {
                d.child(self.render_op_error_banner(ui, cx))
            })
            .when(self.pending_crash.is_some(), |d| {
                d.child(self.render_crash_banner(ui, cx))
            });

        if self.onboarding.open {
            root = root.child(self.render_onboarding(ui, fs, cx));
        }
        self.with_title_strip_extras(root, cx).into_any_element()
    }

    /// Recent projects matching the landing search (name or path), most recent first.
    pub(crate) fn project_matches(&self, query: &str) -> Vec<&PathBuf> {
        self.recents
            .paths
            .iter()
            .filter(|p| {
                query.is_empty()
                    || projects::name_of(p).to_lowercase().contains(query)
                    || p.to_string_lossy().to_lowercase().contains(query)
            })
            .collect()
    }

    /// The scrollable recent-projects list (Projects screen, when there are recents).
    fn render_recents_list(&self, query: &str, cx: &mut Context<Self>) -> gpui::AnyElement {
        let rows = self
            .project_matches(query)
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                let lit = self.projects_hl == Some(i);
                let name = projects::name_of(p);
                let icon_color = gpui::rgb(projects::color_for(&name));
                let pretty = projects::pretty_path(p);
                let pclone = p.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .when(lit, |d| d.bg(theme::get().selected_bg))
                    .hover(|s| s.bg(theme::get().caret_row))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(34.0))
                            .rounded_md()
                            .bg(icon_color)
                            .text_color(gpui::white())
                            .child(SharedString::from(projects::initials(&name))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::get().text)
                                    .child(SharedString::from(name)),
                            )
                            .child(
                                div()
                                    .text_color(theme::get().line_number)
                                    .child(SharedString::from(pretty)),
                            ),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _e, _w, cx| this.open_folder(pclone.clone(), cx)),
                    )
            });
        div()
            .id("recents")
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .flex_1()
            .children(rows)
            .into_any_element()
    }

    /// First-run / no-recents welcome: the FerriteMCU brand wordmark and project actions.
    fn render_welcome(
        &self,
        ui: &'static str,
        fs: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let luminance = 0.2126 * t.frame_bg.r + 0.7152 * t.frame_bg.g + 0.0722 * t.frame_bg.b;
        let wordmark = if luminance < 0.5 {
            "branding/ferriteMCU-wordmark-dark.svg"
        } else {
            "branding/ferriteMCU-wordmark.svg"
        };

        let new_btn = btn_primary("welcome-new", "New Project")
            .w_full()
            .flex()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _e, _w, cx| this.pick_folder(cx)),
            );
        let open_btn = btn_secondary("welcome-open", "Open Folder")
            .w_full()
            .flex()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _e, _w, cx| this.pick_folder(cx)),
            );

        let hero = div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(svg().path(wordmark).w(px(360.0)).h(px(90.0))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .w(px(220.0))
                    .mt_4()
                    .child(new_btn)
                    .child(open_btn),
            );

        let mut root = div()
            .key_context("FerriteMCU")
            .track_focus(&self.focus_handle)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.frame_bg)
            .font_family(ui)
            .text_size(fs)
            // Draggable strip over the traffic lights (the window has a transparent titlebar);
            // off macOS it holds the menu button.
            .child(self.render_bare_title_strip(40.0, cx))
            .child(hero)
            // Git-op error + crash banners pinned to the bottom of the window.
            .when(self.op_error.is_some(), |d| {
                d.child(self.render_op_error_banner(ui, cx))
            })
            .when(self.pending_crash.is_some(), |d| {
                d.child(self.render_crash_banner(ui, cx))
            });
        if self.onboarding.open {
            root = root.child(self.render_onboarding(ui, fs, cx));
        }
        self.with_title_strip_extras(root, cx).into_any_element()
    }

    /// Editor tab strip: one tab per open file, left→right in open order. Click activates,
    /// the `×` closes, right-click opens the tab context menu (close / others / to the right).
    /// What you're working on, in the title bar just right of the traffic lights.
    pub(crate) fn render_titlebar_project(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(root) = self.repo_root.as_ref() else {
            return div().into_any_element();
        };
        let t = theme::get();
        let name = self.project_label(root);
        let chip_color = gpui::rgb(projects::color_for(&name));
        let project = div()
            .id("titlebar-project")
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .flex_none()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|d| d.bg(t.bg_mid))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .flex_none()
                    .rounded_md()
                    .bg(chip_color)
                    .text_color(gpui::white())
                    .text_size(px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .child(SharedString::from(projects::initials(&name))),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .child(SharedString::from(name)),
            )
            .child(
                svg()
                    .path("icons/chevron-down.svg")
                    .flex_none()
                    .size(px(14.0))
                    .text_color(t.secondary_text),
            )
            .tooltip(ui::tip("Switch project"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &gpui::MouseDownEvent, _w, cx| {
                    let at = gpui::point(e.position.x - px(8.0), e.position.y + px(16.0));
                    this.open_menu(at, MenuTarget::Projects, cx);
                }),
            );
        let row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(project);
        row.into_any_element()
    }

    /// The project crumb's menu: the open projects, then Open…
    pub(crate) fn projects_menu_entries(&self) -> Vec<MenuEntry> {
        let current = self.repo_root.clone();
        let item = |root: PathBuf, label: String| {
            let label = if current.as_ref() == Some(&root) {
                format!("✓ {label}")
            } else {
                label
            };
            MenuEntry::item(label, move |this, _w, cx| {
                this.switch_project(root.clone(), cx);
            })
        };
        let mut out: Vec<MenuEntry> = self
            .open_projects
            .iter()
            .map(|p| item(p.clone(), self.project_label(p)))
            .collect();
        out.push(MenuEntry::Divider);
        out.push(MenuEntry::item("Open…", |this, _w, cx| {
            this.pick_folder(cx);
        }));
        out
    }

    /// Show project `root`.
    pub(crate) fn switch_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if self.repo_root.as_ref() != Some(&root) {
            self.open_project(root, cx);
        }
    }

    /// Project tabs strip: one pill per open project, above all other UI (under the title
    /// bar). Click switches projects; the `×` closes one. Rendered only when >1 is open.
    pub(crate) fn render_project_tabs(
        &self,
        ui: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = theme::get();
        let tabs = self.open_projects.iter().enumerate().map(|(i, root)| {
            let active = self.repo_root.as_ref() == Some(root);
            let name: SharedString = self.project_label(root).into();
            let grp = SharedString::from(format!("projgrp-{i}"));
            let close = div()
                .id(SharedString::from(format!("project-close-{i}")))
                .flex_none()
                .w(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .text_size(px(15.0))
                .text_color(t.line_number)
                .hover(|d| d.bg(t.bg_light).text_color(t.text))
                .when(!active, |d| {
                    d.opacity(0.0).group_hover(grp.clone(), |s| s.opacity(1.0))
                })
                .child("×")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener({
                        let root = root.clone();
                        move |this, _e, _w, cx| {
                            cx.stop_propagation();
                            this.close_project(root.clone(), cx);
                        }
                    }),
                );
            div()
                .id(SharedString::from(format!("project-tab-{i}")))
                .group(grp.clone())
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(28.0))
                .flex_none()
                .max_w(px(220.0))
                .rounded_md()
                .border_1()
                .cursor_pointer()
                .when(active, |d| {
                    d.bg(gpui::rgba(0x3574F026)).border_color(t.primary)
                })
                .when(!active, |d| {
                    d.border_color(gpui::rgba(0x00000000))
                        .hover(|d| d.bg(t.bg_mid))
                })
                .text_color(if active { t.text } else { t.line_number })
                .child(div().min_w_0().truncate().child(name))
                .child(close)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener({
                        let root = root.clone();
                        move |this, _e, _w, cx| this.switch_project(root.clone(), cx)
                    }),
                )
        });
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .flex_none()
            .w_full()
            .px_2()
            .pb(px(theme::FRAME_GAP))
            .bg(t.frame_bg)
            .font_family(ui)
            .text_size(px(t.ui_font_size))
            .children(tabs)
            .into_any_element()
    }

    /// Open a folder as the active project (or switch to it if already open): record it in
    /// recents, add a project tab, and load its state. Each open project is a tab above the
    /// UI; switching preserves the one you're leaving (see `ProjectSession`).
    pub(crate) fn open_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.recents.touch(&path);
        self.recents.save();
        // Keep the Dock + menu-bar "Recent Projects" lists in sync with the new order.
        cx.set_dock_menu(dock_menu(&self.recents));
        cx.set_menus(crate::app_menus(&self.recents));
        // Stash the project we're leaving so a later switch back restores it.
        self.save_active_session();
        if !self.open_projects.contains(&path) {
            self.open_projects.push(path.clone());
        }
        self.load_project_state(path, cx);
        cx.notify();
    }

    /// Snapshot the active project's UI state into `project_sessions` (no-op on the landing
    /// view). Called before switching away so switching back restores it.
    fn save_active_session(&mut self) {
        if let Some(root) = self.repo_root.clone() {
            self.project_sessions.insert(
                root,
                crate::ProjectSession {
                    mode: self.mode,
                    open_path: self.browse.open_path.clone(),
                    open_tabs: self.browse.open_tabs.clone(),
                    preview_tab: self.browse.preview_tab.clone(),
                    selected: self.selected,
                    expanded: self.browse.expanded.clone(),
                },
            );
        }
    }

    /// Make `path` the active project, restoring its saved session if we have one (which file
    /// was open, the editor tabs, tree expansion, mode) or starting fresh otherwise.
    fn load_project_state(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.stop_lsp_project(cx);
        self.stop_embedded_monitor(cx);
        self.repo_root = Some(path.clone());
        self.load_embedded_settings();
        self.refresh_embedded_ports(cx);
        if let Some(s) = self.project_sessions.remove(&path) {
            self.mode = s.mode;
            self.browse.expanded = s.expanded;
            self.browse.open_tabs = s.open_tabs;
            self.browse.preview_tab = s.preview_tab;
            self.selected = s.selected;
            self.refresh(cx);
            // Reload the file that was open into the editor; else leave it empty.
            // Restore as permanent — `open_file` would clear the preview slot, so save it
            // first and put it back (the restored active file may itself be the preview).
            let preview = self.browse.preview_tab.clone();
            match s.open_path {
                Some(p) => self.open_file(p, cx),
                None => self.browse.open_path = None,
            }
            self.browse.preview_tab = preview;
        } else {
            self.mode = Mode::Browse; // open into the code view, not git
            self.browse.open_path = None;
            self.browse.open_tabs.clear();
            self.browse.preview_tab = None;
            self.browse.multi_selected.clear();
            self.browse.nav_history.clear();
            self.browse.nav_index = 0;
            self.selected = None;
            self.browse.extra_dirs.clear();
            self.browse.expanded.clear();
            self.browse.expanded.insert(PathBuf::new()); // root folder visible by default
            self.refresh(cx);
        }
    }

    /// What a project tab / the title bar calls `root`.
    fn project_label(&self, root: &std::path::Path) -> String {
        projects::name_of(root)
    }

    /// Close an open-project tab. Switches to a neighbour if it was active; closing the last
    /// one returns to the Projects landing view.
    pub(crate) fn close_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let Some(idx) = self.open_projects.iter().position(|p| p == &root) else {
            return;
        };
        let was_active = self.repo_root.as_ref() == Some(&root);
        self.open_projects.remove(idx);
        self.project_sessions.remove(&root);
        if !was_active {
            cx.notify();
            return;
        }
        if self.open_projects.is_empty() {
            self.stop_lsp_project(cx);
            self.stop_embedded_monitor(cx);
            // Back to the landing view.
            self.repo_root = None;
            self.browse.open_path = None;
            self.browse.open_tabs.clear();
            self.browse.preview_tab = None;
            self.browse.multi_selected.clear();
            self.browse.nav_history.clear();
            self.browse.nav_index = 0;
            self.selected = None;
        } else {
            // Prefer the tab that shifted into this slot, else the previous one.
            let next = self.open_projects[idx.min(self.open_projects.len() - 1)].clone();
            self.load_project_state(next, cx);
        }
        cx.notify();
    }

    /// Open a project chosen from the Dock's "Recent Projects" submenu.
    pub(crate) fn open_recent_project(
        &mut self,
        a: &OpenRecentProject,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_folder(PathBuf::from(&a.0), cx);
    }

    /// File → Open… — pick a folder and open it as a new project tab.
    pub(crate) fn act_open_project(
        &mut self,
        _: &OpenProject,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_folder(cx);
    }

    /// Native folder picker for the "Open" / "New Project" buttons.
    pub(crate) fn pick_folder(&mut self, cx: &mut Context<Self>) {
        self.prompt_folder("Open", cx, Self::open_folder);
    }

    /// Open a folder you chose — File → Open, the Projects view, Recent Projects, `fmc <path>`.
    pub(crate) fn open_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.open_project(path, cx);
    }

    /// The native folder picker, then `then` with the folder picked — unless a picker is
    /// already open. Off macOS the picker is the desktop portal's own window and doesn't block
    /// FerriteMCU, so a second press used to open a second picker, which could land hidden behind
    /// the first; the first then wouldn't close until the hidden one did.
    pub(crate) fn prompt_folder(
        &mut self,
        prompt: &str,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        if self.folder_picker_open {
            return;
        }
        self.folder_picker_open = true;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.to_string().into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = rx.await;
            this.update(cx, |this, cx| {
                // closed, picked or failed: the next press opens a picker again
                this.folder_picker_open = false;
                let Ok(picked) = picked else { return };
                if let Some(p) = this.picked_folder(picked, cx) {
                    then(this, p, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The folder a native picker returned, if one was picked. A picker that couldn't open
    /// (Linux with no XDG desktop portal running, e.g. a bare i3 or sway session) says so on
    /// the error banner, rather than leave an Open button that silently does nothing.
    pub(crate) fn picked_folder(
        &mut self,
        picked: anyhow::Result<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        match picked {
            Ok(paths) => paths?.into_iter().next(),
            Err(e) => {
                self.fail("Opening the folder picker", e);
                cx.notify();
                None
            }
        }
    }
}
