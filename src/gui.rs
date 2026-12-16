//! egui frontend (feature `gui`).
//!
//! Port of `gui_tools.py` + `launch.pyw`/`flaunch.pyw`: a frameless
//! 900x600 window with two tabs (Launch / Mods), a terminal overlay
//! (800x400) with a single-line progress bar, toast notifications and
//! a mod table. All blocking work runs on the [`TaskManager`] pool and
//! reports back through [`TaskEvent`]s drained once per frame — the UI
//! thread never touches the network or the disk (except brief,
//! lock-guarded state reads), exactly like the Python version.
//!
//! Visuals approximate `ui/style.css` (dark #2b2b2b theme, #3c3c3c
//! buttons) and reuse the same assets: `icons/back.png`,
//! `icons/tback.png`, `icons/b3.png`, `ui/ShareTech-Regular.ttf` for
//! the UI and `ui/FiraCode-Regular.ttf` for the terminal.

use crate::config::{Config, ProgressCb};
use crate::error::{Error, Result};
use crate::launch_game::{launch as launch_game, DEFAULT_LAUNCH_ARGS};
use crate::task::{JobResult, TaskEvent, TaskManager};
use crate::upd::{Modlist, Services};
use egui::{
    Align2, Area, Color32, Context, Direction, FontFamily, FontId, Id, Layout, RichText, Sense,
    Stroke, TextureHandle, Vec2, ViewportBuilder, ViewportCommand,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// Normal launch (`launch.pyw`): background update check.
    Normal,
    /// `launch.pyw upd`: terminal + autoupdate, then the check.
    Upd,
    /// `flaunch.pyw`: terminal + first-launch bootstrap.
    FirstLaunch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Launch,
    Mods,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Success kept for parity with the Python ToastNotification API.
enum ToastLevel {
    Error,
    Warning,
    Info,
    Success,
}

impl ToastLevel {
    fn color(self) -> Color32 {
        match self {
            ToastLevel::Error => Color32::from_rgb(0xe7, 0x4c, 0x3c),
            ToastLevel::Warning => Color32::from_rgb(0xf1, 0xc4, 0x0f),
            ToastLevel::Info => Color32::from_rgb(0x34, 0x98, 0xdb),
            ToastLevel::Success => Color32::from_rgb(0x2e, 0xcc, 0x71),
        }
    }
    fn duration(self) -> Duration {
        match self {
            ToastLevel::Error | ToastLevel::Warning => Duration::from_secs(4),
            ToastLevel::Info | ToastLevel::Success => Duration::from_secs(3),
        }
    }
}

struct Toast {
    message: String,
    level: ToastLevel,
    expires: Instant,
}

/// Render ``[####------] 42% label`` (percent<0 = indeterminate),
/// identical to the Python `Terminal.bar_text`.
fn bar_text(percent: i32, label: &str, tick: u64) -> String {
    const WIDTH: usize = 20;
    let (blocks, pct_text): (Vec<char>, String) = if percent < 0 {
        let mut blocks = vec![' '; WIDTH];
        let pos = (tick as usize) % WIDTH;
        for i in [pos, (pos + 1) % WIDTH, (pos + 2) % WIDTH] {
            blocks[i] = '#';
        }
        (blocks, "--%".to_string())
    } else {
        let pct = percent.clamp(0, 100) as usize;
        let filled = WIDTH * pct / 100;
        let mut blocks = vec![' '; WIDTH];
        for slot in blocks.iter_mut().take(filled) {
            *slot = '#';
        }
        (blocks, format!("{pct}%"))
    };
    let suffix = if label.is_empty() {
        String::new()
    } else {
        format!(" {label}")
    };
    format!(
        "[{}] {}{}",
        blocks.iter().collect::<String>(),
        pct_text,
        suffix
    )
}

fn load_texture(ctx: &Context, path: &std::path::Path) -> Option<TextureHandle> {
    let image = image::open(path).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    let color =
        egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], image.as_raw());
    Some(ctx.load_texture(
        path.to_string_lossy().into_owned(),
        color,
        egui::TextureOptions::default(),
    ))
}

fn load_window_icon(path: &std::path::Path) -> Option<Arc<egui::IconData>> {
    let image = image::open(path).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    }))
}

pub fn run(config: Arc<Config>, mode: LaunchMode) -> Result<()> {
    let services = Arc::new(Services::new(config.clone())?);
    let mut viewport = ViewportBuilder::default()
        .with_inner_size([900.0, 600.0])
        .with_min_inner_size([900.0, 600.0])
        .with_max_inner_size([900.0, 600.0])
        .with_title("Q3V#1D")
        .with_clamp_size_to_monitor_size(false)
        .with_decorations(false);
    if let Some(icon) = load_window_icon(&config.engines_dir.join("icons/b3.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Q3V#1D",
        options,
        Box::new(move |cc| {
            let app = LauncherApp::new(cc, config, services, mode);
            Ok(Box::new(app) as Box<dyn eframe::App>)
        }),
    )
    .map_err(|e| Error::other(e.to_string()))
}

struct LauncherApp {
    config: Arc<Config>,
    services: Arc<Services>,
    tasks: TaskManager,
    mode: LaunchMode,
    started: bool,

    tab: Tab,
    force_opengl: bool,
    need_update: bool,
    main_button_enabled: bool,
    modlist: Option<Modlist>,

    logs: String,
    terminal_visible: bool,
    progress: Option<(i32, String)>,
    progress_state: HashMap<String, i32>,
    progress_tick: u64,
    last_progress_render: Instant,
    last_tick: Instant,

    task_info: HashMap<String, (String, String)>,
    toasts: Vec<Toast>,

    back_tex: Option<TextureHandle>,
    tback_tex: Option<TextureHandle>,
    tab_icon_tex: Option<TextureHandle>,

    window_size: Vec2,
    tabbar_hovered_prev: bool,
    close_hovered_prev: bool,
    want_close: bool,
    cleaned_up: bool,
    quit_at: Option<Instant>,
}

impl LauncherApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        config: Arc<Config>,
        services: Arc<Services>,
        mode: LaunchMode,
    ) -> LauncherApp {
        let ctx = &cc.egui_ctx;

        // Fonts: ShareTech for the UI, FiraCode for the terminal.
        let mut fonts = egui::FontDefinitions::default();
        let ui_dir = config.engines_dir.join("ui");
        if let Ok(bytes) = std::fs::read(ui_dir.join("ShareTech-Regular.ttf")) {
            fonts
                .font_data
                .insert("sharetech".to_string(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "sharetech".to_string());
        }
        if let Ok(bytes) = std::fs::read(ui_dir.join("FiraCode-Regular.ttf")) {
            fonts
                .font_data
                .insert("firacode".to_string(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "firacode".to_string());
        }
        ctx.set_fonts(fonts);

        // Dark theme approximating ui/style.css.
        let mut style = egui::Style::default();
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = Color32::from_rgb(0x2b, 0x2b, 0x2b);
        style.visuals.window_fill = Color32::from_rgb(0x2b, 0x2b, 0x2b);
        style.visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(0x2b, 0x2b, 0x2b);
        style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x3c, 0x3c, 0x3c);
        style.visuals.widgets.inactive.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(0x55, 0x55, 0x55));
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x4a, 0x4a, 0x4a);
        style.visuals.widgets.hovered.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(0x55, 0x55, 0x55));
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(0x2a, 0x2a, 0x2a);
        style.visuals.widgets.active.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(0x55, 0x55, 0x55));
        ctx.set_style(style);

        let icons = config.engines_dir.join("icons");
        let now = Instant::now();
        LauncherApp {
            config,
            services,
            tasks: TaskManager::new(4),
            mode,
            started: false,
            tab: Tab::Launch,
            force_opengl: false,
            need_update: false,
            main_button_enabled: false,
            modlist: None,
            logs: String::new(),
            terminal_visible: false,
            progress: None,
            progress_state: HashMap::new(),
            progress_tick: 0,
            last_progress_render: now,
            last_tick: now,
            task_info: HashMap::new(),
            toasts: Vec::new(),
            back_tex: load_texture(ctx, &icons.join("back.png")),
            tback_tex: load_texture(ctx, &icons.join("tback.png")),
            tab_icon_tex: load_texture(ctx, &icons.join("b3.png")),
            window_size: Vec2::new(900.0, 600.0),
            tabbar_hovered_prev: false,
            close_hovered_prev: false,
            want_close: false,
            cleaned_up: false,
            quit_at: None,
        }
    }

    // -- toasts -----------------------------------------------------------

    fn toast(&mut self, message: impl Into<String>, level: ToastLevel) {
        self.toasts.push(Toast {
            message: message.into(),
            level,
            expires: Instant::now() + level.duration(),
        });
    }

    // -- terminal / window size ------------------------------------------

    /// Resize the window to an exact size. The window is kept
    /// non-resizable by pinning min/max inner size to the current
    /// target (900x600 normally, 800x400 with the terminal open,
    /// like the Python fixed-size windows). `with_resizable(false)`
    /// must NOT be used for this: it makes the WM ignore
    /// programmatic `InnerSize` requests entirely.
    /// Order matters: widen the limits before growing, and shrink
    /// the size before narrowing the limits.
    fn set_window_size(&mut self, ctx: &Context, size: Vec2) {
        if size == self.window_size {
            return;
        }
        // The WM clamps InnerSize requests to the current min/max
        // hints, so the limit that would block the resize must be
        // relaxed first: MinInnerSize when shrinking, MaxInnerSize
        // when growing. The other limit is tightened afterwards.
        let shrinking = size.x * size.y < self.window_size.x * self.window_size.y;
        if shrinking {
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
            ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
        } else {
            ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
        }
        self.window_size = size;
    }

    fn open_terminal(&mut self, ctx: &Context) {
        if !self.terminal_visible {
            self.terminal_visible = true;
            self.set_window_size(ctx, Vec2::new(800.0, 400.0));
        }
    }

    fn close_terminal(&mut self, ctx: &Context) {
        if self.terminal_visible {
            self.terminal_visible = false;
            self.progress = None;
            self.set_window_size(ctx, Vec2::new(900.0, 600.0));
        }
    }

    fn append_log(&mut self, text: &str) {
        self.logs.push_str(text);
        // Cap the buffer (keep the tail) so a long session cannot grow
        // the terminal widget without bound.
        const MAX: usize = 512 * 1024;
        if self.logs.len() > MAX {
            let cut = self.logs.len() - MAX;
            let cut = self.logs[cut..]
                .find('\n')
                .map(|i| cut + i + 1)
                .unwrap_or(cut);
            self.logs.drain(..cut);
        }
    }

    // -- task submission ---------------------------------------------------

    fn submit<F>(&mut self, kind: &str, label: &str, func: F)
    where
        F: FnOnce(
                &ProgressCb,
                &crate::config::CancelToken,
                &crate::config::LogCb,
            ) -> Result<JobResult>
            + Send
            + 'static,
    {
        let id = self.tasks.submit(label, func);
        self.task_info
            .insert(id, (kind.to_string(), label.to_string()));
    }

    fn check_updates_async(&mut self) {
        if self.tasks.has_running(Some("check-updates")) {
            return;
        }
        let services = self.services.clone();
        self.submit("check", "check-updates", move |progress, cancel, log| {
            let modlist = services
                .get_modlist(false)
                .ok_or_else(|| Error::Modlist("Не удалось загрузить список модов".to_string()))?;
            let updates =
                services.get_updates(Some(modlist.clone()), Some(progress), cancel, Some(log))?;
            Ok(JobResult::Check {
                need_update: !updates.is_empty(),
                modlist,
            })
        });
    }

    fn start_update(&mut self, ctx: &Context) {
        if self.tasks.has_running(Some("autoupdate")) {
            return;
        }
        self.open_terminal(ctx);
        self.main_button_enabled = false;
        let services = self.services.clone();
        self.submit("autoupdate", "autoupdate", move |progress, cancel, log| {
            let outcome = services.autoupdate(false, Some(progress), cancel, Some(log), None)?;
            Ok(JobResult::Autoupdate(outcome))
        });
    }

    fn start_first_launch(&mut self) {
        if self.tasks.has_running(Some("first-launch")) {
            return;
        }
        let services = self.services.clone();
        self.submit(
            "first_launch",
            "first-launch",
            move |progress, cancel, log| {
                let outcome = services.first_launch(Some(progress), cancel, Some(log))?;
                Ok(JobResult::FirstLaunch(outcome))
            },
        );
    }

    fn submit_mod_operation(&mut self, ctx: &Context, mod_name: &str) {
        let is_remove = self.services.bmod().contains(mod_name) && mod_name != "scripts";
        let (kind, label) = if is_remove {
            ("remove", format!("remove:{mod_name}"))
        } else {
            ("install", format!("install:{mod_name}"))
        };
        if self.tasks.has_running(Some(&label)) {
            self.toast(
                format!("{mod_name}: операция уже выполняется"),
                ToastLevel::Info,
            );
            return;
        }
        self.open_terminal(ctx);
        let services = self.services.clone();
        let name = mod_name.to_string();
        if is_remove {
            self.submit(kind, &label, move |progress, cancel, log| {
                services.remove(&name, None, Some(progress), cancel, Some(log))?;
                Ok(JobResult::Remove { mod_name: name })
            });
        } else {
            self.submit(kind, &label, move |progress, cancel, log| {
                let restart =
                    services.update(&name, false, None, Some(progress), cancel, Some(log))?;
                Ok(JobResult::Install {
                    mod_name: name,
                    restart,
                })
            });
        }
    }

    // -- task events --------------------------------------------------------

    fn on_task_progress(&mut self, task_id: &str, percent: i32) {
        if !self.terminal_visible {
            return;
        }
        let label = self
            .task_info
            .get(task_id)
            .map(|(_, label)| label.clone())
            .unwrap_or_default();
        // Throttle redraws (byte progress can arrive many times/sec).
        let now = Instant::now();
        if percent >= 0 && now.duration_since(self.last_progress_render) < Duration::from_millis(80)
        {
            self.progress_state.insert(task_id.to_string(), percent);
            return;
        }
        self.last_progress_render = now;
        self.progress_state.insert(task_id.to_string(), percent);
        self.progress = Some((percent, label));
    }

    fn finish_progress_bar(&mut self, task_id: &str, label: &str, ok: bool, error: &str) {
        let last = self.progress_state.remove(task_id).unwrap_or(-1);
        self.progress = None;
        if !self.terminal_visible {
            return;
        }
        let line = if ok {
            format!("{} done\n", bar_text(100, label, self.progress_tick))
        } else {
            let err = if error.is_empty() { "error" } else { error };
            format!(
                "{} failed: {err}\n",
                bar_text(last, label, self.progress_tick)
            )
        };
        self.append_log(&line);
    }

    fn restart_after_scripts_update(&mut self) {
        // The `scripts` mod is the launcher itself: spawn the new
        // binary in `upd` mode, then close through the normal path.
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("upd")
                .current_dir(&self.config.engines_dir)
                .spawn();
        }
        self.want_close = true;
    }

    fn on_task_finished(
        &mut self,
        ctx: &Context,
        task_id: &str,
        ok: bool,
        error: &str,
        result: Option<JobResult>,
    ) {
        let (kind, label) = self.task_info.remove(task_id).unwrap_or_default();
        self.tasks.forget(task_id);
        self.finish_progress_bar(task_id, &label, ok, error);

        if kind == "check" {
            match result {
                Some(JobResult::Check {
                    need_update,
                    modlist,
                }) if ok => self.upd_status(need_update, Some(modlist)),
                _ => {
                    self.upd_status(false, Some(Modlist::default()));
                    self.toast(
                        if error.is_empty() {
                            "Не удалось загрузить список модов".to_string()
                        } else {
                            error.to_string()
                        },
                        ToastLevel::Warning,
                    );
                }
            }
            return;
        }

        self.close_terminal(ctx);
        match kind.as_str() {
            "autoupdate" => {
                if !ok {
                    self.toast(
                        if error.is_empty() {
                            "Update failed".to_string()
                        } else {
                            error.to_string()
                        },
                        ToastLevel::Error,
                    );
                }
                self.upd_status(false, None);
                if let Some(JobResult::Autoupdate(outcome)) = result {
                    if outcome.restart {
                        self.restart_after_scripts_update();
                    }
                }
            }
            "install" | "remove" => {
                self.modlist = self.services.get_modlist_cached();
                if !ok {
                    self.toast(
                        if error.is_empty() {
                            "Operation failed".to_string()
                        } else {
                            error.to_string()
                        },
                        ToastLevel::Error,
                    );
                }
                if let Some(JobResult::Install { restart, .. }) = result {
                    if restart {
                        self.restart_after_scripts_update();
                    }
                }
            }
            "first_launch" => match self.services.get_modlist_cached() {
                Some(modlist) => {
                    self.upd_status(false, Some(modlist));
                    if !ok {
                        self.toast(
                            if error.is_empty() {
                                "First launch failed".to_string()
                            } else {
                                error.to_string()
                            },
                            ToastLevel::Error,
                        );
                    }
                    if let Some(JobResult::FirstLaunch(outcome)) = result {
                        if outcome.restart {
                            self.restart_after_scripts_update();
                        }
                    }
                }
                None => self.qerror("Internet connection error."),
            },
            _ => {}
        }
    }

    fn qerror(&mut self, error: &str) {
        self.toast(error.to_string(), ToastLevel::Error);
        self.quit_at = Some(Instant::now() + Duration::from_secs(3));
    }

    fn upd_status(&mut self, need_update: bool, modlist: Option<Modlist>) {
        // Memory-cached modlist only — never network on the UI thread.
        self.modlist =
            Some(modlist.unwrap_or_else(|| self.services.get_modlist_cached().unwrap_or_default()));
        self.need_update = need_update;
        self.main_button_enabled = true;
    }

    fn launch_game(&mut self) {
        if launch_game(&self.config, DEFAULT_LAUNCH_ARGS, "", self.force_opengl) {
            self.want_close = true;
        } else {
            self.toast(
                "Launch error!\nCheck \"engine\" installiation.",
                ToastLevel::Warning,
            );
        }
    }

    fn cleanup_and_close(&mut self, ctx: &Context) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.tasks.cancel_all();
        self.tasks.wait_for_done(Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(self.config.temp_files_dir());
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    // -- rendering ----------------------------------------------------------

    fn paint_background(&self, ui: &egui::Ui, tex: &Option<TextureHandle>, darken: u8) {
        let rect = ui.max_rect();
        if let Some(tex) = tex {
            // Cover-crop like the Python load_cover_pixmap: scale the
            // image to fill the rect and crop the overflow centrally,
            // instead of stretching it.
            let tex_size = tex.size_vec2();
            let rect_size = rect.size();
            let uv = if tex_size.x > 0.0
                && tex_size.y > 0.0
                && rect_size.x > 0.0
                && rect_size.y > 0.0
            {
                let tex_aspect = tex_size.x / tex_size.y;
                let rect_aspect = rect_size.x / rect_size.y;
                if tex_aspect > rect_aspect {
                    let frac = rect_aspect / tex_aspect;
                    let x0 = (1.0 - frac) / 2.0;
                    egui::Rect::from_min_max(egui::pos2(x0, 0.0), egui::pos2(x0 + frac, 1.0))
                } else {
                    let frac = tex_aspect / rect_aspect;
                    let y0 = (1.0 - frac) / 2.0;
                    egui::Rect::from_min_max(egui::pos2(0.0, y0), egui::pos2(1.0, y0 + frac))
                }
            } else {
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
            };
            ui.painter().image(tex.id(), rect, uv, Color32::WHITE);
            if darken > 0 {
                ui.painter().rect_filled(
                    rect,
                    egui::Rounding::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, darken),
                );
            }
        }
    }

    fn drag_strip(&self, ctx: &Context, ui: &mut egui::Ui) {
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), Sense::drag());
        ui.painter().rect_filled(
            rect,
            egui::Rounding::ZERO,
            Color32::from_rgba_unmultiplied(0, 0, 0, 110),
        );
        if response.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }

    /// The tab bar is always visible on the Launch tab; on the Mods
    /// tab it slides in only when the pointer is near the left edge
    /// (or already over the bar), like the Python version.
    fn tabbar_visible(&self, ctx: &Context) -> bool {
        if self.tab == Tab::Launch {
            return true;
        }
        let near_left = ctx
            .input(|i| i.pointer.hover_pos())
            .map(|p| p.x < 40.0)
            .unwrap_or(false);
        near_left || self.tabbar_hovered_prev
    }

    fn show_tabbar(&mut self, ctx: &Context) {
        if !self.tabbar_visible(ctx) {
            self.tabbar_hovered_prev = false;
            return;
        }
        let mut hovered = false;
        Area::new(Id::new("tabbar"))
            .anchor(Align2::LEFT_TOP, Vec2::ZERO)
            .show(ctx, |ui| {
                let frame = egui::Frame::default()
                    .fill(Color32::from_rgba_unmultiplied(0, 0, 0, 160))
                    .inner_margin(4.0);
                let resp = frame.show(ui, |ui| {
                    ui.set_width(52.0);
                    ui.vertical_centered(|ui| {
                        if let Some(tex) = &self.tab_icon_tex {
                            ui.image((tex.id(), Vec2::new(30.0, 30.0)));
                        }
                        ui.add_space(4.0);
                        let launch_selected = self.tab == Tab::Launch;
                        if ui.selectable_label(launch_selected, "Launch").clicked() {
                            self.tab = Tab::Launch;
                        }
                        let mods_selected = self.tab == Tab::Mods;
                        if ui.selectable_label(mods_selected, "mods").clicked() {
                            self.tab = Tab::Mods;
                        }
                    });
                });
                hovered = resp.response.hovered();
            });
        self.tabbar_hovered_prev = hovered;
    }

    fn show_close_button(&mut self, ctx: &Context) {
        let screen = ctx.screen_rect();
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let near_corner = pointer
            .map(|p| p.x >= screen.width() - 40.0 && p.y <= 40.0)
            .unwrap_or(false);
        if !near_corner && !self.close_hovered_prev {
            self.close_hovered_prev = false;
            return;
        }
        let mut hovered = false;
        Area::new(Id::new("close_button"))
            .anchor(Align2::RIGHT_TOP, Vec2::new(-4.0, 4.0))
            .show(ctx, |ui| {
                let btn = egui::Button::new(RichText::new("×").color(Color32::RED).size(18.0))
                    .frame(false);
                let resp = ui.add(btn);
                hovered = resp.hovered();
                if resp.clicked() {
                    self.want_close = true;
                }
            });
        self.close_hovered_prev = hovered;
    }

    fn show_toasts(&mut self, ctx: &Context) {
        if self.toasts.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut remove: Vec<usize> = Vec::new();
        Area::new(Id::new("toasts"))
            .anchor(Align2::RIGHT_TOP, Vec2::new(-16.0, 36.0))
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.set_max_width(320.0);
                for (idx, toast) in self.toasts.iter().enumerate() {
                    if now >= toast.expires {
                        remove.push(idx);
                        continue;
                    }
                    let frame = egui::Frame::default()
                        .fill(Color32::from_rgba_unmultiplied(30, 30, 30, 235))
                        .rounding(egui::Rounding::same(8.0))
                        .inner_margin(10.0);
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::new(4.0, 20.0), Sense::hover());
                            ui.painter().rect_filled(
                                rect,
                                egui::Rounding::ZERO,
                                toast.level.color(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&toast.message).color(Color32::WHITE),
                                )
                                .wrap(),
                            );
                            if ui.button("×").clicked() {
                                remove.push(idx);
                            }
                        });
                    });
                    ui.add_space(8.0);
                }
            });
        remove.sort_unstable();
        for idx in remove.into_iter().rev() {
            if idx < self.toasts.len() {
                self.toasts.remove(idx);
            }
        }
    }

    fn show_terminal(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(Color32::from_rgb(0x2b, 0x2b, 0x2b)))
            .show(ctx, |ui| {
                self.paint_background(ui, &self.back_tex.clone(), 140);
                ui.vertical(|ui| {
                    self.drag_strip(ctx, ui);
                    let progress_h = if self.progress.is_some() { 24.0 } else { 0.0 };
                    let avail = (ui.available_height() - progress_h).max(10.0);
                    egui::ScrollArea::vertical()
                        .max_height(avail)
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.logs)
                                        .font(FontId::monospace(13.0))
                                        .color(Color32::WHITE),
                                )
                                .wrap(),
                            );
                        });
                    if let Some((percent, label)) = &self.progress {
                        let text = bar_text(*percent, label, self.progress_tick);
                        ui.label(
                            RichText::new(text)
                                .font(FontId::monospace(13.0))
                                .color(Color32::WHITE),
                        );
                    }
                });
            });
    }

    fn show_launch_tab(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(Color32::from_rgb(0x2b, 0x2b, 0x2b)))
            .show(ctx, |ui| {
                self.paint_background(ui, &self.back_tex.clone(), 0);
                self.drag_strip(ctx, ui);

                let button_text = if !self.main_button_enabled {
                    "Checking..."
                } else if self.need_update {
                    "Update"
                } else {
                    "Launch"
                };
                let need_update = self.need_update;
                let enabled = self.main_button_enabled;
                let mut clicked = false;
                Area::new(Id::new("launch_controls"))
                    .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-50.0, -10.0))
                    .show(ctx, |ui| {
                        ui.vertical(|ui| {
                            let btn = egui::Button::new(RichText::new(button_text).size(18.0))
                                .min_size(Vec2::new(200.0, 60.0));
                            let mut resp_clicked = false;
                            ui.allocate_ui_with_layout(
                                Vec2::new(200.0, 60.0),
                                Layout::centered_and_justified(Direction::TopDown),
                                |ui| {
                                    let resp = if enabled {
                                        ui.add(btn)
                                    } else {
                                        ui.add_enabled(false, btn)
                                    };
                                    resp_clicked = resp.clicked();
                                },
                            );
                            if resp_clicked {
                                clicked = true;
                            }
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add_space(10.0);
                                ui.checkbox(&mut self.force_opengl, "Force OpenGL launch");
                            });
                        });
                    });
                if clicked {
                    if need_update {
                        self.start_update(ctx);
                    } else {
                        self.launch_game();
                    }
                }
            });
    }

    fn show_mods_tab(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(Color32::from_rgb(0x2b, 0x2b, 0x2b)))
            .show(ctx, |ui| {
                self.paint_background(ui, &self.tback_tex.clone(), 140);
                // Keep the table clear of the overlaying tab bar.
                let indent = if self.tabbar_visible(ctx) { 64.0 } else { 0.0 };
                let mut clicked_mod: Option<String> = None;
                ui.vertical(|ui| {
                    self.drag_strip(ctx, ui);
                    ui.horizontal(|ui| {
                        if indent > 0.0 {
                            ui.add_space(indent);
                        }
                        ui.vertical(|ui| {
                            let empty = Modlist::default();
                            let modlist = self.modlist.as_ref().unwrap_or(&empty);
                            let rows: Vec<(String, String, String)> = modlist
                                .iter()
                                .map(|(name, info)| {
                                    let description = info
                                        .get("description")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let button_text = if name == "scripts" {
                                        "update"
                                    } else if !self.services.bmod().contains(name) {
                                        "download"
                                    } else {
                                        "delete"
                                    }
                                    .to_string();
                                    (name.clone(), description, button_text)
                                })
                                .collect();
                            let table = egui_extras::TableBuilder::new(ui)
                                .column(
                                    egui_extras::Column::initial(150.0)
                                        .at_least(80.0)
                                        .clip(true),
                                )
                                .column(egui_extras::Column::remainder().clip(true))
                                .column(
                                    egui_extras::Column::initial(110.0)
                                        .at_least(80.0)
                                        .clip(true),
                                )
                                .resizable(false)
                                .header(24.0, |mut header| {
                                    header.col(|ui| {
                                        ui.strong("Name");
                                    });
                                    header.col(|ui| {
                                        ui.strong("Description");
                                    });
                                    header.col(|ui| {
                                        ui.strong("Action");
                                    });
                                });
                            table.body(|body| {
                                body.rows(24.0, rows.len(), |mut row| {
                                    let idx = row.index();
                                    let (name, description, button_text) = &rows[idx];
                                    row.col(|ui| {
                                        ui.label(name.as_str()).on_hover_text(description.as_str());
                                    });
                                    row.col(|ui| {
                                        ui.label(description.as_str())
                                            .on_hover_text(description.as_str());
                                    });
                                    row.col(|ui| {
                                        if ui.button(button_text.as_str()).clicked() {
                                            clicked_mod = Some(name.clone());
                                        }
                                    });
                                });
                            });
                        });
                    });
                });
                if let Some(name) = clicked_mod {
                    self.submit_mod_operation(ctx, &name);
                }
            });
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // Startup actions (mirror launch.pyw / flaunch.pyw).
        if !self.started {
            self.started = true;
            match self.mode {
                LaunchMode::FirstLaunch => {
                    self.open_terminal(ctx);
                    self.start_first_launch();
                }
                LaunchMode::Upd => {
                    self.open_terminal(ctx);
                    self.start_update(ctx);
                    self.check_updates_async();
                }
                LaunchMode::Normal => {
                    self.check_updates_async();
                }
            }
        }

        // Drain background-task events.
        for event in self.tasks.poll_events() {
            match event {
                TaskEvent::Started { .. } => {}
                TaskEvent::Progress { id, percent } => {
                    self.on_task_progress(&id, percent);
                }
                TaskEvent::Log(message) => {
                    let line = if message.ends_with('\n') {
                        message
                    } else {
                        format!("{message}\n")
                    };
                    self.append_log(&line);
                }
                TaskEvent::Finished {
                    id,
                    ok,
                    error,
                    result,
                } => {
                    self.on_task_finished(ctx, &id, ok, &error, result);
                }
            }
        }

        // Indeterminate progress animation tick (120 ms, like Python).
        if let Some((percent, _)) = &self.progress {
            if *percent < 0 && self.last_tick.elapsed() >= Duration::from_millis(120) {
                self.progress_tick += 1;
                self.last_tick = Instant::now();
            }
        }

        // Keep polling while work is running / animations are active.
        if self.tasks.has_running(None)
            || self.progress.is_some()
            || !self.toasts.is_empty()
            || self.quit_at.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        // Close handling: OS close request, custom × button, delayed
        // qerror quit, or a successful game launch / scripts restart.
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let quit_time = self.quit_at.map(|t| Instant::now() >= t).unwrap_or(false);
        if close_requested || self.want_close || quit_time {
            self.cleanup_and_close(ctx);
            return;
        }

        if self.terminal_visible {
            self.show_terminal(ctx);
        } else {
            match self.tab {
                Tab::Launch => self.show_launch_tab(ctx),
                Tab::Mods => self.show_mods_tab(ctx),
            }
            self.show_tabbar(ctx);
        }
        self.show_close_button(ctx);
        self.show_toasts(ctx);
    }
}
