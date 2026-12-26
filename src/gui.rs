//! Native launcher UI built with eframe / egui 0.38.
//!
//! The window hosts four pages (游戏库 / 串流与连接 / 连接记录 / 设置). All real work
//! lives in [`AppState`]; this module is a thin, good-looking control surface over it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, Pos2, Rect, Response, RichText,
    ScrollArea, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, UiBuilder,
};
use serde_json::json;

use crate::app::{AppState, ClientInfo, ClientMetrics, ClientReport, ConnectionRecord, GamePauseState};
use crate::library;
use crate::models::{
    CaptureTarget, EncoderPreference, GameEntry, GamepadBackend, GamepadMode, MonitorInfo, RunningGame, Settings, WindowInfo,
    APP_NAME, APP_VERSION,
};
use crate::winutil;

const VIPGEM_URL: &str = "https://github.com/nefarius/ViGEmBus/releases/latest";

const C_BG: Color32 = Color32::from_rgb(6, 8, 15);
const C_SIDEBAR: Color32 = Color32::from_rgb(9, 11, 21);
const C_CARD: Color32 = Color32::from_rgb(15, 19, 33);
const C_CARD_2: Color32 = Color32::from_rgb(22, 27, 47);
const C_INPUT: Color32 = Color32::from_rgb(8, 10, 20);
const C_LINE: Color32 = Color32::from_rgb(36, 43, 68);
const C_LINE_SOFT: Color32 = Color32::from_rgb(27, 33, 54);
const C_TEXT: Color32 = Color32::from_rgb(238, 241, 255);
const C_MUTED: Color32 = Color32::from_rgb(148, 156, 186);
const C_MUTED_2: Color32 = Color32::from_rgb(104, 113, 148);
const C_ACCENT: Color32 = Color32::from_rgb(124, 92, 255);
const C_ACCENT_LIGHT: Color32 = Color32::from_rgb(184, 168, 255);
const C_CYAN: Color32 = Color32::from_rgb(46, 230, 214);
const C_OK: Color32 = Color32::from_rgb(62, 230, 168);
const C_WARN: Color32 = Color32::from_rgb(255, 191, 90);
const C_DANGER: Color32 = Color32::from_rgb(255, 91, 118);

const WIDTH_OPTIONS: &[(u32, &str)] = &[
    (0, "原始分辨率（不缩放）"),
    (960, "960 px（540p 级别）"),
    (1280, "1280 px（720p 级别）"),
    (1600, "1600 px（900p 级别）"),
    (1920, "1920 px（1080p 级别）"),
    (2560, "2560 px（2K 级别）"),
    (3840, "3840 px（4K 级别）"),
];

fn rounded(r: u8) -> CornerRadius {
    CornerRadius::same(r)
}
fn pos(x: f32, y: f32) -> Pos2 {
    Pos2::new(x, y)
}
fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

// ============================================================================
// App struct & state
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Stream,
    Connections,
    Settings,
}

#[derive(Clone, Copy)]
enum NavIcon {
    Library,
    Stream,
    History,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnFilter {
    All,
    Abnormal,
    Reconnected,
    Normal,
}

impl ConnFilter {
    fn label(self) -> &'static str {
        match self {
            ConnFilter::All => "全部",
            ConnFilter::Abnormal => "异常断开",
            ConnFilter::Reconnected => "自动重连",
            ConnFilter::Normal => "正常结束",
        }
    }

    fn matches(self, abnormal: bool, reconnected: bool) -> bool {
        match self {
            ConnFilter::All => true,
            ConnFilter::Abnormal => abnormal,
            ConnFilter::Reconnected => reconnected,
            ConnFilter::Normal => !abnormal && !reconnected,
        }
    }
}

const CONN_HISTORY_PAGE_SIZE: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Success,
    Error,
}

struct Toast {
    text: String,
    at: Instant,
    kind: ToastKind,
}

struct AddForm {
    path: String,
    name: String,
    args: String,
    working_dir: String,
    auto_capture: bool,
    error: Option<String>,
}

struct EditForm {
    name: String,
    path: String,
    args: String,
    working_dir: String,
    auto_capture: bool,
    error: Option<String>,
}

enum Modal {
    Add(AddForm),
    Edit { id: String, form: EditForm },
    Delete { id: String, name: String },
}

enum ModalResult {
    Save,
    Cancel,
}

#[derive(Default)]
struct HeroAction {
    launch: bool,
    stop: bool,
    resume: bool,
    edit: bool,
    delete: bool,
    cover: bool,
    clear_cover: bool,
    open_dir: bool,
}

pub struct LauncherApp {
    state: Arc<AppState>,
    port: u16,
    page: Page,
    selected_game: Option<String>,
    modal: Option<Modal>,
    settings_draft: Settings,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    windows_refreshed: Instant,
    textures: HashMap<String, Option<TextureHandle>>,
    logo: Option<TextureHandle>,
    qr: Option<(String, TextureHandle)>,
    toast: Option<Toast>,
    last_running_id: Option<String>,
    conn_filter: ConnFilter,
    conn_visible: usize,
    conn_clear_armed: bool,
    dev_shot_path: Option<PathBuf>,
    dev_frames: u32,
    dev_shot_requested: bool,
}

impl LauncherApp {
    fn new(cc: &eframe::CreationContext<'_>, state: Arc<AppState>, port: u16) -> Self {
        install_fonts(&cc.egui_ctx);
        install_visuals(&cc.egui_ctx);
        let settings_draft = state.settings.read().clone();
        let selected_game = state.games.read().first().map(|g| g.id.clone());
        let page = match std::env::var("LUMAPLAY_UI_PAGE").ok().as_deref() {
            Some("stream") => Page::Stream,
            Some("connections") | Some("history") => Page::Connections,
            Some("settings") => Page::Settings,
            _ => Page::Library,
        };
        let modal = match std::env::var("LUMAPLAY_UI_MODAL").ok().as_deref() {
            Some("add") => Some(Modal::Add(AddForm {
                path: String::new(),
                name: String::new(),
                args: String::new(),
                working_dir: String::new(),
                auto_capture: true,
                error: None,
            })),
            _ => None,
        };
        Self {
            state,
            port,
            page,
            selected_game,
            modal,
            settings_draft,
            monitors: winutil::list_monitors(),
            windows: winutil::list_windows(),
            windows_refreshed: Instant::now() - Duration::from_secs(10),
            textures: HashMap::new(),
            logo: load_logo_texture(&cc.egui_ctx),
            qr: None,
            toast: None,
            last_running_id: None,
            conn_filter: ConnFilter::All,
            conn_visible: CONN_HISTORY_PAGE_SIZE,
            conn_clear_armed: false,
            dev_shot_path: std::env::var_os("LUMAPLAY_UI_SHOT").map(PathBuf::from),
            dev_frames: 0,
            dev_shot_requested: false,
        }
    }

    fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            text: text.into(),
            at: Instant::now(),
            kind,
        });
    }

    // ------------------------------------------------------------------
    // Background data helpers
    // ------------------------------------------------------------------

    fn ensure_covers(&mut self, ctx: &egui::Context) {
        let needed: Vec<String> = {
            let games = self.state.games.read();
            games.iter().filter_map(|g| g.cover.clone()).collect()
        };
        self.textures.retain(|k, _| needed.contains(k));
        for filename in needed {
            if self.textures.contains_key(&filename) {
                continue;
            }
            let loaded = library::load_cover_rgba(&self.state.data_dir, &filename).map(|(w, h, rgba)| {
                let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                ctx.load_texture(format!("luma-cover:{filename}"), image, TextureOptions::LINEAR)
            });
            self.textures.insert(filename, loaded);
        }
    }

    fn ensure_qr(&mut self, ctx: &egui::Context) {
        let url = self.state.primary_url();
        if url.is_empty() {
            self.qr = None;
            return;
        }
        if let Some((key, _)) = &self.qr {
            if *key == url {
                return;
            }
        }
        if let Ok(code) = qrcode::QrCode::new(url.as_bytes()) {
            let modules = code.width();
            let colors = code.to_colors();
            let scale = 5usize;
            let quiet = 4usize;
            let size = (modules + quiet * 2) * scale;
            let mut rgba_pixels = vec![255u8; size * size * 4];
            for y in 0..modules {
                for x in 0..modules {
                    if colors[y * modules + x] == qrcode::Color::Dark {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                let px = (x + quiet) * scale + dx;
                                let py = (y + quiet) * scale + dy;
                                let idx = (py * size + px) * 4;
                                rgba_pixels[idx] = 10;
                                rgba_pixels[idx + 1] = 12;
                                rgba_pixels[idx + 2] = 24;
                                rgba_pixels[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
            let image = egui::ColorImage::from_rgba_unmultiplied([size, size], &rgba_pixels);
            let tex = ctx.load_texture("luma-qr", image, TextureOptions::NEAREST);
            self.qr = Some((url, tex));
        }
    }

    fn refresh_windows_if_needed(&mut self) {
        if self.page == Page::Stream && self.windows_refreshed.elapsed() > Duration::from_millis(2600) {
            self.windows = winutil::list_windows();
            self.monitors = winutil::list_monitors();
            self.windows_refreshed = Instant::now();
        }
    }

    // ------------------------------------------------------------------
    // Game actions
    // ------------------------------------------------------------------

    fn launch_game(&mut self, id: &str, ctx: &egui::Context) {
        match self.state.launch_game(id) {
            Ok(()) => {
                self.toast("游戏已启动，正在等待游戏窗口…", ToastKind::Success);
                if self.state.settings.read().minimize_on_launch {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
            }
            Err(e) => self.toast(format!("启动失败：{e}"), ToastKind::Error),
        }
    }

    fn stop_game(&mut self) {
        match self.state.stop_running_game() {
            Ok(()) => self.toast("已停止正在运行的游戏", ToastKind::Info),
            Err(e) => self.toast(format!("停止游戏失败：{e}"), ToastKind::Error),
        }
    }

    fn resume_game(&mut self) {
        match self.state.resume_running_game() {
            Ok(true) => self.toast("游戏已继续运行", ToastKind::Success),
            Ok(false) => self.toast("游戏当前未暂停", ToastKind::Info),
            Err(e) => self.toast(format!("继续游戏失败：{e}"), ToastKind::Error),
        }
    }

    fn start_add_flow(&mut self) {
        if let Some(path) = pick_game_file() {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "未命名游戏".to_string());
            self.modal = Some(Modal::Add(AddForm {
                path: path.to_string_lossy().to_string(),
                name,
                args: String::new(),
                working_dir: String::new(),
                auto_capture: true,
                error: None,
            }));
        }
    }

    fn save_add(&mut self, form: &AddForm) -> Result<(), String> {
        let path = form.path.trim();
        if path.is_empty() {
            return Err("请选择游戏程序文件".to_string());
        }
        if !Path::new(path).is_file() {
            return Err(format!("找不到游戏程序：{path}"));
        }
        let name = form.name.trim();
        let (entry, newly_added) = self.state.add_game(path, if name.is_empty() { None } else { Some(name) })?;
        let patch = json!({
            "name": if name.is_empty() { entry.name.clone() } else { name.to_string() },
            "args": form.args,
            "working_dir": form.working_dir,
            "auto_capture": form.auto_capture,
        });
        let updated = self.state.update_game(&entry.id, &patch)?;
        self.selected_game = Some(updated.id.clone());
        self.page = Page::Library;
        self.textures.clear();
        if newly_added {
            self.toast(format!("已添加「{}」到游戏库", updated.name), ToastKind::Success);
        } else {
            self.toast(format!("「{}」已在游戏库中，已更新设置", updated.name), ToastKind::Info);
        }
        Ok(())
    }

    fn save_edit(&mut self, id: &str, form: &EditForm) -> Result<(), String> {
        if form.name.trim().is_empty() {
            return Err("显示名称不能为空".to_string());
        }
        let path = form.path.trim();
        if path.is_empty() || !Path::new(path).is_file() {
            return Err("游戏程序不存在，请重新选择文件".to_string());
        }
        let patch = json!({
            "name": form.name.trim(),
            "path": path,
            "args": form.args,
            "working_dir": form.working_dir,
            "auto_capture": form.auto_capture,
        });
        let updated = self.state.update_game(id, &patch)?;
        self.toast(format!("已保存「{}」的修改", updated.name), ToastKind::Success);
        Ok(())
    }

    fn apply_cover(&mut self, id: &str, image_path: &Path) {
        let old_cover = self
            .state
            .games
            .read()
            .iter()
            .find(|g| g.id == id)
            .and_then(|g| g.cover.clone());
        match self.state.set_cover(id, image_path) {
            Ok(updated) => {
                if let Some(old) = old_cover {
                    self.textures.remove(&old);
                }
                if let Some(new_cover) = &updated.cover {
                    self.textures.remove(new_cover);
                }
                self.toast("封面已更新", ToastKind::Success);
            }
            Err(e) => self.toast(format!("设置封面失败：{e}"), ToastKind::Error),
        }
    }

    fn pick_cover(&mut self, id: &str) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("选择游戏封面图片")
            .add_filter("图片文件", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
            .pick_file()
        {
            self.apply_cover(id, &path);
        }
    }

    fn clear_cover(&mut self, id: &str) {
        let old_cover = self
            .state
            .games
            .read()
            .iter()
            .find(|g| g.id == id)
            .and_then(|g| g.cover.clone());
        match self.state.clear_cover(id) {
            Ok(_) => {
                if let Some(old) = old_cover {
                    self.textures.remove(&old);
                }
                self.textures.remove(&format!("icon_{id}.png"));
                self.toast("已恢复默认封面", ToastKind::Info);
            }
            Err(e) => self.toast(format!("移除封面失败：{e}"), ToastKind::Error),
        }
    }

    fn add_game_from_path(&mut self, path: &Path) {
        if !path.is_file() {
            self.toast("只能添加文件（.exe / .lnk / .bat / .cmd / .url）", ToastKind::Error);
            return;
        }
        let path_str = path.to_string_lossy().to_string();
        match self.state.add_game(&path_str, None) {
            Ok((entry, newly)) => {
                self.selected_game = Some(entry.id.clone());
                self.page = Page::Library;
                self.textures.remove(&format!("icon_{}.png", entry.id));
                if newly {
                    self.toast(format!("已添加「{}」到游戏库", entry.name), ToastKind::Success);
                } else {
                    self.toast(format!("「{}」已在游戏库中", entry.name), ToastKind::Info);
                }
            }
            Err(e) => self.toast(format!("添加失败：{e}"), ToastKind::Error),
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        let editing_id = match &self.modal {
            Some(Modal::Edit { id, .. }) => Some(id.clone()),
            _ => None,
        };
        for file in dropped {
            let path = file.path().to_path_buf();
            if path.as_os_str().is_empty() {
                continue;
            }
            if let Some(id) = &editing_id {
                if is_image_path(&path) {
                    self.apply_cover(id, &path);
                    continue;
                }
            }
            self.add_game_from_path(&path);
        }
    }

    // ------------------------------------------------------------------
    // Frame entry
    // ------------------------------------------------------------------

    fn ui_root(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.handle_dropped_files(&ctx);
        self.refresh_windows_if_needed();
        self.ensure_covers(&ctx);
        self.ensure_qr(&ctx);

        // Detect game exit for a friendly notification.
        let running_id = self.state.running.read().as_ref().map(|r| r.game_id.clone());
        if let Some(prev) = &self.last_running_id {
            if running_id.is_none() {
                self.toast("游戏已退出，画面已切回桌面", ToastKind::Info);
            } else if running_id.as_deref() != Some(prev.as_str()) {
                // keep tracking the newest game
            }
        }
        self.last_running_id = running_id;

        // Notifications from automatic pause/resume driven by client connects/disconnects.
        if let Some((msg, is_error)) = self.state.take_pause_notice() {
            self.toast(
                msg,
                if is_error { ToastKind::Error } else { ToastKind::Info },
            );
        }

        // Backdrop with soft ambient glows.
        let screen = ctx.content_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(screen, 0.0, C_BG);
        painter.circle_filled(pos(screen.left() + 150.0, screen.top() - 60.0), 420.0, rgba(84, 60, 235, 26));
        painter.circle_filled(pos(screen.right() - 60.0, screen.top() + 120.0), 320.0, rgba(30, 180, 200, 16));
        painter.circle_filled(pos(screen.left() + 520.0, screen.bottom() + 180.0), 380.0, rgba(255, 80, 150, 10));

        egui::Panel::left("luma-sidebar")
            .exact_size(216.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::NONE.fill(C_SIDEBAR).inner_margin(Margin::symmetric(16, 18)))
            .show(ui, |ui| self.sidebar(ui));

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin {
                        left: 26,
                        right: 26,
                        top: 20,
                        bottom: 16,
                    }),
            )
            .show(ui, |ui| match self.page {
                Page::Library => self.library_page(ui),
                Page::Stream => self.stream_page(ui),
                Page::Connections => self.connections_page(ui),
                Page::Settings => self.settings_page(ui),
            });

        self.show_modals(&ctx);
        self.show_drop_overlay(&ctx);
        self.show_toast(&ctx);
        ctx.request_repaint_after(Duration::from_millis(200));

        // Developer aid: `LUMAPLAY_UI_SHOT=<png path>` saves one rendered frame via egui's
        // screenshot callback (useful for visual checks in remote/headless sessions).
        if let Some(path) = &self.dev_shot_path {
            self.dev_frames += 1;
            if !self.dev_shot_requested && self.dev_frames >= 24 {
                self.dev_shot_requested = true;
                let path = path.clone();
                ctx.request_screenshot(move |image| {
                    let [w, h] = image.resolution();
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(e) = image::save_buffer(&path, image.as_raw(), w as u32, h as u32, image::ColorType::Rgba8) {
                        eprintln!("ui screenshot failed: {e}");
                    }
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Sidebar
    // ------------------------------------------------------------------

    fn sidebar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(38.0, 38.0), Sense::hover());
            if let Some(logo) = &self.logo {
                ui.painter().image(
                    logo.id(),
                    rect,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                draw_logo(ui.painter(), rect);
            }
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(RichText::new(APP_NAME).size(19.0).strong().color(C_TEXT));
                ui.label(RichText::new("流光启动器").size(11.5).color(C_MUTED));
            });
        });
        ui.add_space(26.0);

        let game_count = self.state.games.read().len();
        let clients = self.state.clients.load(Ordering::Relaxed);
        let mut goto: Option<Page> = None;

        if nav_item(ui, self.page == Page::Library, "游戏库", NavIcon::Library, &game_count.to_string()).clicked() {
            goto = Some(Page::Library);
        }
        ui.add_space(4.0);
        let stream_trailing = if clients > 0 { format!("{clients} 台") } else { String::new() };
        if nav_item(ui, self.page == Page::Stream, "串流与连接", NavIcon::Stream, &stream_trailing).clicked() {
            goto = Some(Page::Stream);
        }
        ui.add_space(4.0);
        let recent_abnormal = self
            .state
            .clients_summary()
            .get("recent_abnormal")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let conn_trailing = if clients > 0 {
            format!("{clients} 在线")
        } else if recent_abnormal > 0 {
            format!("异常 {recent_abnormal}")
        } else {
            String::new()
        };
        if nav_item(ui, self.page == Page::Connections, "连接记录", NavIcon::History, &conn_trailing).clicked() {
            goto = Some(Page::Connections);
        }
        ui.add_space(4.0);
        if nav_item(ui, self.page == Page::Settings, "设置", NavIcon::Settings, "").clicked() {
            goto = Some(Page::Settings);
        }
        if let Some(page) = goto {
            if page == Page::Stream && self.page != Page::Stream {
                self.windows_refreshed = Instant::now() - Duration::from_secs(10);
            }
            self.page = page;
        }

        // Bottom status card.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.label(RichText::new(format!("{APP_NAME} v{APP_VERSION}")).size(11.0).color(C_MUTED_2));
            ui.add_space(8.0);
            Frame::NONE
                .fill(Color32::from_rgb(13, 17, 31))
                .stroke(Stroke::new(1.0, C_LINE_SOFT))
                .corner_radius(rounded(12))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, C_OK);
                        ui.painter().circle_filled(r.center(), 7.0, rgba(62, 230, 168, 40));
                        ui.label(RichText::new("串流服务运行中").size(12.0).color(C_TEXT));
                    });
                    ui.add_space(2.0);
                    let lan = self.state.server.read().primary_ip();
                    ui.label(
                        RichText::new(format!("{lan}:{}", self.port))
                            .size(11.0)
                            .monospace()
                            .color(C_MUTED),
                    );
                });
        });
    }

    // ------------------------------------------------------------------
    // Library page
    // ------------------------------------------------------------------

    fn library_page(&mut self, ui: &mut Ui) {
        let games = self.state.games.read().clone();
        let running = self.state.running.read().clone();

        if let Some(sel) = &self.selected_game {
            if !games.iter().any(|g| &g.id == sel) {
                self.selected_game = games.first().map(|g| g.id.clone());
            }
        }
        if self.selected_game.is_none() {
            self.selected_game = games.first().map(|g| g.id.clone());
        }

        let mut open_add = false;
        page_header(
            ui,
            "游戏库",
            "把 Windows 游戏加入启动器，一键启动并自动切换到游戏画面",
            |ui| {
                if primary_button(ui, "＋ 添加游戏").clicked() {
                    open_add = true;
                }
            },
        );
        if open_add {
            self.start_add_flow();
        }

        if games.is_empty() {
            self.library_empty(ui);
            return;
        }

        let selected_game = games
            .iter()
            .find(|g| Some(&g.id) == self.selected_game.as_ref())
            .cloned();
        let pause = self.state.pause_snapshot();
        if let Some(game) = selected_game {
            let act = self.hero_card(ui, &game, running.as_ref(), &pause);
            // Refresh cached copy in case launching changed play count (UI refreshes next frame).
            if act.launch {
                self.launch_game(&game.id, ui.ctx());
            }
            if act.resume {
                self.resume_game();
            }
            if act.stop {
                self.stop_game();
            }
            if act.edit {
                self.modal = Some(Modal::Edit {
                    id: game.id.clone(),
                    form: EditForm {
                        name: game.name.clone(),
                        path: game.path.clone(),
                        args: game.args.clone(),
                        working_dir: game.working_dir.clone(),
                        auto_capture: game.auto_capture,
                        error: None,
                    },
                });
            }
            if act.delete {
                self.modal = Some(Modal::Delete {
                    id: game.id.clone(),
                    name: game.name.clone(),
                });
            }
            if act.cover {
                self.pick_cover(&game.id);
            }
            if act.clear_cover {
                self.clear_cover(&game.id);
            }
            if act.open_dir {
                let dir = Path::new(&game.path).parent().map(|p| p.to_path_buf());
                if let Some(dir) = dir {
                    if let Err(e) = open::that(&dir) {
                        self.toast(format!("无法打开文件夹：{e}"), ToastKind::Error);
                    }
                }
            }
        }

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("全部游戏 · {}", games.len())).size(14.5).strong().color(C_TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new("拖放 .exe / 快捷方式到窗口即可添加").size(11.0).color(C_MUTED_2));
            });
        });
        ui.add_space(10.0);

        ScrollArea::vertical()
            .id_salt("library-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let gap = 16.0;
                let min_w = 190.0;
                let cols = (((avail_w + gap) / (min_w + gap)).floor() as usize).clamp(1, 6);
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor().max(150.0);
                let cover_h = (card_w * 0.625).round();
                let card_h = cover_h + 60.0;
                let mut clicked: Option<String> = None;
                for chunk in games.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for g in chunk {
                            if self.game_card(ui, g, card_w, card_h, cover_h, running.as_ref(), &pause).clicked() {
                                clicked = Some(g.id.clone());
                            }
                        }
                    });
                    ui.add_space(gap);
                }
                if let Some(id) = clicked {
                    self.selected_game = Some(id);
                }
            });
    }

    fn library_empty(&mut self, ui: &mut Ui) {
        ui.add_space(28.0);
        let mut add = false;
        Frame::NONE
            .fill(C_CARD)
            .stroke(Stroke::new(1.0, C_LINE))
            .corner_radius(rounded(22))
            .inner_margin(Margin::same(36))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(18.0);
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(84.0, 84.0), Sense::hover());
                    if let Some(logo) = &self.logo {
                        ui.painter().image(
                            logo.id(),
                            rect,
                            Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        let p = ui.painter();
                        p.rect_filled(rect, rounded(24), rgba(124, 92, 255, 28));
                        p.rect_stroke(rect, rounded(24), Stroke::new(1.0, rgba(164, 140, 255, 110)), StrokeKind::Inside);
                        draw_play_triangle(p, rect.center(), 30.0, C_ACCENT_LIGHT);
                    }
                    ui.add_space(16.0);
                    ui.label(RichText::new("游戏库还是空的").size(22.0).strong().color(C_TEXT));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("添加一个 Windows 游戏，启动后会用浏览器串流给你，\n支持键盘、鼠标与手柄操作。")
                            .size(13.0)
                            .color(C_MUTED),
                    );
                    ui.add_space(18.0);
                    if primary_button(ui, "＋ 添加第一个游戏").clicked() {
                        add = true;
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new("也可以把 .exe 或快捷方式直接拖进这个窗口").size(11.5).color(C_MUTED_2));
                    ui.add_space(12.0);
                });
            });
        if add {
            self.start_add_flow();
        }
    }

    fn hero_card(
        &mut self,
        ui: &mut Ui,
        game: &GameEntry,
        running: Option<&RunningGame>,
        pause: &GamePauseState,
    ) -> HeroAction {
        let mut act = HeroAction::default();
        let is_running = running.map(|r| r.game_id == game.id).unwrap_or(false);
        let paused = is_running && pause.paused;
        let tex_id = game
            .cover
            .as_ref()
            .and_then(|c| self.textures.get(c))
            .and_then(|o| o.as_ref())
            .map(|t| t.id());

        Frame::NONE
            .fill(C_CARD)
            .stroke(Stroke::new(1.0, C_LINE))
            .corner_radius(rounded(20))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let hero_h = 204.0;
                let cover_w = (avail_w * 0.34).clamp(200.0, 336.0).min((avail_w - 240.0).max(170.0));
                let cover_h = cover_w / 1.6;
                let info_w = (avail_w - cover_w - 22.0).max(180.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(info_w, hero_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(info_w);
                            ui.horizontal_wrapped(|ui| {
                                if is_running && paused {
                                    pill(ui, "已暂停", Color32::from_rgb(255, 221, 160), rgba(255, 191, 90, 32));
                                } else if is_running {
                                    pill(ui, "正在运行", Color32::from_rgb(165, 246, 222), rgba(62, 230, 168, 30));
                                } else {
                                    pill(ui, "已准备就绪", C_ACCENT_LIGHT, rgba(124, 92, 255, 46));
                                }
                                if game.auto_capture {
                                    pill(ui, "自动捕获窗口", C_MUTED, rgba(255, 255, 255, 12));
                                }
                                if game.play_count > 0 {
                                    pill(ui, format!("已玩 {} 次", game.play_count), C_MUTED, rgba(255, 255, 255, 12));
                                }
                            });
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(RichText::new(&game.name).size(27.0).strong().color(C_TEXT)).truncate(),
                            );
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(RichText::new(&game.path).size(11.5).color(C_MUTED)).truncate(),
                            );
                            ui.add_space(6.0);
                            let meta = if is_running {
                                let started = running.map(|r| format_elapsed(r.started_at)).unwrap_or_default();
                                if paused {
                                    format!("{} · 已运行 {started}", pause_reason_label(&pause.reason))
                                } else {
                                    format!("正在游戏中 · 已运行 {started}")
                                }
                            } else if game.last_played.is_some() {
                                format!(
                                    "上次游玩 {} · 已玩 {} 次",
                                    format_relative(game.last_played),
                                    game.play_count
                                )
                            } else {
                                "尚未游玩 · 启动后自动打开游戏并切换到串流画面".to_string()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(meta)
                                        .size(12.0)
                                        .color(if paused {
                                            C_WARN
                                        } else if is_running {
                                            C_OK
                                        } else {
                                            C_MUTED
                                        }),
                                )
                                .truncate(),
                            );
                            if !game.args.is_empty() {
                                ui.add_space(2.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("启动参数：{}", game.args))
                                            .size(11.5)
                                            .color(C_MUTED_2),
                                    )
                                    .truncate(),
                                );
                            }
                            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    if is_running {
                                        if paused && primary_button(ui, "继续游戏").clicked() {
                                            act.resume = true;
                                        }
                                        if danger_button(ui, "停止游戏").clicked() {
                                            act.stop = true;
                                        }
                                    } else if primary_button(ui, "启动游戏").clicked() {
                                        act.launch = true;
                                    }
                                    if ghost_button(ui, "修改信息").clicked() {
                                        act.edit = true;
                                    }
                                    if ghost_button(ui, "更换封面").clicked() {
                                        act.cover = true;
                                    }
                                    if small_button(ui, "打开目录").clicked() {
                                        act.open_dir = true;
                                    }
                                    if game.cover.is_some() && small_button(ui, "恢复默认封面").clicked() {
                                        act.clear_cover = true;
                                    }
                                    if small_danger_button(ui, "移除").clicked() {
                                        act.delete = true;
                                    }
                                });
                            });
                        },
                    );
                    ui.add_space(18.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(cover_w, hero_h),
                        Layout::centered_and_justified(egui::Direction::TopDown),
                        |ui| {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(cover_w, cover_h), Sense::hover());
                            paint_cover_at(ui, rect, game, tex_id, 16);
                        },
                    );
                });
            });
        act
    }

    fn game_card(
        &self,
        ui: &mut Ui,
        game: &GameEntry,
        w: f32,
        h: f32,
        cover_h: f32,
        running: Option<&RunningGame>,
        pause: &GamePauseState,
    ) -> Response {
        let selected = Some(&game.id) == self.selected_game.as_ref();
        let is_running = running.map(|r| r.game_id == game.id).unwrap_or(false);
        let paused = is_running && pause.paused;
        let tex_id = game
            .cover
            .as_ref()
            .and_then(|c| self.textures.get(c))
            .and_then(|o| o.as_ref())
            .map(|t| t.id());
        let bg = if selected { Color32::from_rgb(23, 27, 54) } else { C_CARD };

        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), Sense::hover());
        let id = ui.scope_id().with(("game-card", &game.id));
        let cover_rect = Rect::from_min_size(rect.min, egui::vec2(w, cover_h));
        let info_rect = Rect::from_min_max(pos(rect.left(), rect.top() + cover_h), rect.max);

        {
            let mut card_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            card_ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            card_ui.painter().rect_filled(rect, rounded(16), bg);
            paint_cover_at(&mut card_ui, cover_rect, game, tex_id, 16);
            // The cover's bottom corners are rounded too; square them off with a card-colored strip.
            let join = Rect::from_min_size(pos(cover_rect.left(), cover_rect.bottom() - 14.0), egui::vec2(w, 15.0));
            card_ui.painter().rect_filled(join, 0.0, bg);

            let sub = if paused {
                "已暂停".to_string()
            } else if is_running {
                "正在运行".to_string()
            } else if game.play_count > 0 {
                format!("已玩 {} 次 · {}", game.play_count, format_relative(game.last_played))
            } else {
                "尚未游玩".to_string()
            };
            let sub_color = if paused {
                C_WARN
            } else if is_running {
                C_OK
            } else {
                C_MUTED_2
            };
            card_ui.scope_builder(
                UiBuilder::new()
                    .max_rect(info_rect)
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    ui.set_clip_rect(info_rect);
                    Frame::NONE
                        .inner_margin(Margin {
                            left: 12,
                            right: 10,
                            top: 8,
                            bottom: 2,
                        })
                        .show(ui, |ui| {
                            ui.set_width((w - 22.0).max(10.0));
                            ui.add(
                                egui::Label::new(RichText::new(&game.name).size(14.0).strong().color(C_TEXT))
                                    .truncate(),
                            );
                            ui.add(
                                egui::Label::new(RichText::new(sub).size(11.0).color(sub_color)).truncate(),
                            );
                        });
                },
            );
        }

        let resp = ui.interact(rect, id, Sense::click());
        let p = ui.painter().clone();
        if selected {
            p.rect_stroke(rect, rounded(16), Stroke::new(2.0, C_ACCENT_LIGHT), StrokeKind::Inside);
        } else if resp.hovered() {
            p.rect_stroke(
                rect,
                rounded(16),
                Stroke::new(1.5, rgba(164, 148, 255, 170)),
                StrokeKind::Inside,
            );
        } else {
            p.rect_stroke(rect, rounded(16), Stroke::new(1.0, C_LINE), StrokeKind::Inside);
        }

        if is_running {
            let (bg, stroke, dot, text, label) = if paused {
                (
                    rgba(30, 22, 6, 225),
                    rgba(255, 191, 90, 120),
                    C_WARN,
                    Color32::from_rgb(255, 221, 160),
                    "已暂停",
                )
            } else {
                (
                    rgba(6, 22, 18, 225),
                    rgba(62, 230, 168, 110),
                    C_OK,
                    Color32::from_rgb(165, 246, 222),
                    "运行中",
                )
            };
            let pill_rect = Rect::from_min_size(pos(rect.left() + 8.0, rect.top() + 8.0), egui::vec2(58.0, 22.0));
            p.rect_filled(pill_rect, rounded(8), bg);
            p.rect_stroke(pill_rect, rounded(8), Stroke::new(1.0, stroke), StrokeKind::Inside);
            p.circle_filled(pos(pill_rect.left() + 11.0, pill_rect.center().y), 3.0, dot);
            p.text(
                pos(pill_rect.left() + 19.0, pill_rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(10.5),
                text,
            );
        }

        if resp.hovered() {
            let btn_center = pos(cover_rect.right() - 26.0, cover_rect.bottom() - 26.0);
            p.circle_filled(btn_center, 17.0, rgba(124, 92, 255, 235));
            draw_play_triangle(&p, btn_center, 12.0, Color32::WHITE);
        }
        resp
    }

    // ------------------------------------------------------------------
    // Stream page
    // ------------------------------------------------------------------

    fn stream_page(&mut self, ui: &mut Ui) {
        let mut open_browser = false;
        let primary_url = self.state.primary_url();
        page_header(
            ui,
            "串流与连接",
            "用 Mac 或其他设备的浏览器扫码 / 输入配对码，即可观屏并远程游玩",
            |ui| {
                if ghost_button(ui, "在浏览器中打开").clicked() {
                    open_browser = true;
                }
            },
        );
        if open_browser && !primary_url.is_empty() {
            if let Err(e) = open::that(&primary_url) {
                self.toast(format!("无法打开浏览器：{e}"), ToastKind::Error);
            }
        }

        ScrollArea::vertical()
            .id_salt("stream-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_width();
                let gap = 16.0;
                if avail < 840.0 {
                    let w = avail;
                    self.pairing_card(ui, w);
                    ui.add_space(gap);
                    self.capture_card(ui, w);
                    ui.add_space(gap);
                    self.gamepad_card(ui, w);
                    ui.add_space(gap);
                    self.tips_card(ui, w);
                } else {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.columns(2, |cols| {
                        let left_w = cols[0].available_width();
                        self.pairing_card(&mut cols[0], left_w);
                        cols[0].add_space(gap);
                        self.gamepad_card(&mut cols[0], left_w);
                        let right_w = cols[1].available_width();
                        self.capture_card(&mut cols[1], right_w);
                        cols[1].add_space(gap);
                        self.tips_card(&mut cols[1], right_w);
                    });
                }
                ui.add_space(12.0);
            });
    }

    fn pairing_card(&mut self, ui: &mut Ui, width: f32) {
        let code = self.state.pairing_code.read().clone();
        let urls = self.state.urls();
        let primary = urls.first().cloned().unwrap_or_default();
        let clients = self.state.clients.load(Ordering::Relaxed);
        let qr_id = self
            .qr
            .as_ref()
            .filter(|(k, _)| *k == primary)
            .map(|(_, t)| t.id());
        let host_name = self.state.server.read().hostname.clone();

        let mut pending_toast: Option<(String, ToastKind)> = None;
        let mut new_code: Option<String> = None;
        let mut kicked = false;
        let mut disconnect_id: Option<u64> = None;
        let mut goto_connections = false;
        let online_rows = self.state.clients_json();
        let history_rows = self.state.clients_history_json(5);
        let summary = self.state.clients_summary();
        let history_total = summary["history_total"].as_u64().unwrap_or(0);
        let online_count = online_rows.len();
        let recent_disconnects = summary["recent_disconnects"].as_u64().unwrap_or(0);
        let recent_abnormal = summary["recent_abnormal"].as_u64().unwrap_or(0);
        let recent_reconnects = summary["recent_reconnects"].as_u64().unwrap_or(0);
        card_box(ui, width, |ui| {
            section_title(ui, "配对与连接", Some("二维码与配对码会在刷新后立即变化"));
            ui.horizontal(|ui| {
                Frame::NONE
                    .fill(Color32::WHITE)
                    .corner_radius(rounded(14))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        if let Some(id) = qr_id {
                            ui.add(egui::Image::new(egui::load::SizedTexture::new(
                                id,
                                egui::vec2(128.0, 128.0),
                            )));
                        } else {
                            ui.allocate_exact_size(egui::vec2(128.0, 128.0), Sense::hover());
                        }
                    });
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("6 位配对码").size(12.0).color(C_MUTED));
                        let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.5, if clients > 0 { C_OK } else { C_MUTED_2 });
                        ui.label(
                            RichText::new(if clients > 0 {
                                format!("{clients} 台设备已连接")
                            } else {
                                "等待设备连接".to_string()
                            })
                            .size(11.5)
                            .color(if clients > 0 { C_OK } else { C_MUTED }),
                        );
                    });
                    ui.add_space(2.0);
                    let spaced = code.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
                    ui.add(
                        egui::Label::new(
                            RichText::new(spaced)
                                .size(30.0)
                                .strong()
                                .monospace()
                                .color(C_ACCENT_LIGHT),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("主机：{host_name}"))
                                .size(11.0)
                                .color(C_MUTED_2),
                        )
                        .truncate(),
                    );
                    ui.add_space(6.0);
                    if small_button(ui, "复制配对码").clicked() {
                        ui.ctx().copy_text(code.clone());
                        pending_toast = Some(("已复制配对码".to_string(), ToastKind::Info));
                    }
                });
            });
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if ghost_button(ui, "刷新配对码").clicked() {
                    let c = self.state.refresh_pairing_code();
                    new_code = Some(c);
                }
                if ghost_button(ui, "断开所有设备").clicked() {
                    kicked = true;
                }
                if ghost_button(ui, "打开主页面").clicked() && !primary.is_empty() {
                    let _ = open::that(&primary);
                }
            });
            ui.add_space(12.0);
            ui.label(RichText::new("浏览器访问地址").size(12.0).color(C_MUTED));
            ui.add_space(2.0);
            if urls.is_empty() {
                ui.label(RichText::new("服务尚未就绪…").size(12.0).color(C_MUTED_2));
            }
            let url_count = urls.len();
            for (i, url) in urls.iter().enumerate() {
                let tag = if i == 0 {
                    "局域网"
                } else if url.contains("127.0.0.1") {
                    "本机"
                } else {
                    "备用"
                };
                let tag_color = if i == 0 { C_CYAN } else { C_MUTED };
                Frame::NONE
                    .fill(C_INPUT)
                    .corner_radius(rounded(9))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(tag).size(10.5).color(tag_color));
                            let copy_w = 46.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(url)
                                        .monospace()
                                        .size(11.0)
                                        .color(if i == 0 { C_TEXT } else { C_MUTED }),
                                )
                                .truncate(),
                            );
                            let _ = copy_w;
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if small_button(ui, "复制").clicked() {
                                    ui.ctx().copy_text(url.clone());
                                    pending_toast = Some(("已复制访问地址".to_string(), ToastKind::Info));
                                }
                            });
                        });
                    });
                if i + 1 < url_count {
                    ui.add_space(4.0);
                }
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("Mac 与 Windows 需在同一局域网；首次运行请在 Windows 防火墙中允许 LumaPlay 访问「专用网络」。")
                    .size(11.0)
                    .color(C_MUTED_2),
            );
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("在线客户端（{online_count}）")).size(12.0).color(C_MUTED));
                ui.label(
                    RichText::new(format!(
                        "近 10 分钟断开 {recent_disconnects} 次 · 异常 {recent_abnormal} · 自动重连 {recent_reconnects}"
                    ))
                    .size(10.5)
                    .color(if recent_abnormal >= 3 { C_WARN } else { C_MUTED_2 }),
                );
            });
            if online_rows.is_empty() {
                ui.label(RichText::new("暂无设备连接，等待浏览器扫码或输入配对码。").size(11.0).color(C_MUTED_2));
            }
            for c in &online_rows {
                let ip = c["ip"].as_str().unwrap_or("未知地址").to_string();
                let spectate = c["spectate"].as_bool().unwrap_or(false);
                let input_ok = c["input_connected"].as_bool().unwrap_or(false);
                let input_drops = c["input_drops"].as_u64().unwrap_or(0);
                let reconnects = c["reconnect_count"].as_u64().unwrap_or(0);
                let duration = c["duration_ms"].as_u64().unwrap_or(0);
                let bytes = c["bytes_sent"].as_u64().unwrap_or(0);
                let frames = c["frames_sent"].as_u64().unwrap_or(0);
                let m = &c["metrics"];
                let mut parts: Vec<String> = Vec::new();
                if let Some(rtt) = m["rtt_ms"].as_f64() {
                    parts.push(format!("RTT {:.0} ms", rtt));
                }
                if let Some(fps) = m["fps"].as_f64() {
                    parts.push(format!("{:.0} fps", fps));
                }
                if let Some(mbps) = m["bitrate_mbps"].as_f64() {
                    parts.push(format!("{:.1} Mbps", mbps));
                }
                parts.push(format!("已发 {:.1} MB / {} 帧", bytes as f64 / (1024.0 * 1024.0), frames));
                let metrics_line = parts.join(" · ");
                Frame::NONE
                    .fill(C_INPUT)
                    .corner_radius(rounded(9))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(&ip).size(12.0).strong().color(C_TEXT));
                                    if spectate {
                                        ui.label(RichText::new("观战").size(10.0).color(C_ACCENT_LIGHT));
                                    } else if input_ok {
                                        ui.label(RichText::new("输入通道正常").size(10.0).color(C_OK));
                                    } else {
                                        ui.label(RichText::new("输入回退主通道").size(10.0).color(C_WARN));
                                    }
                                    if input_drops > 0 {
                                        ui.label(RichText::new(format!("输入中断 {input_drops} 次")).size(10.0).color(C_WARN));
                                    }
                                    if reconnects > 0 {
                                        ui.label(RichText::new(format!("10 分钟内重连 {reconnects} 次")).size(10.0).color(C_WARN));
                                    }
                                });
                                ui.label(
                                    RichText::new(short_ua(c["user_agent"].as_str().unwrap_or(""), 46))
                                        .size(10.5)
                                        .color(C_MUTED_2),
                                );
                                ui.label(
                                    RichText::new(format!("已连接 {} · {metrics_line}", format_duration_ms(duration)))
                                        .size(10.5)
                                        .color(C_MUTED),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if small_button(ui, "断开").clicked() {
                                    if let Some(id) = c["id"].as_u64() {
                                        disconnect_id = Some(id);
                                    }
                                }
                            });
                        });
                    });
                ui.add_space(4.0);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("最近断开记录").size(12.0).color(C_MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_button(ui, &format!("查看全部状态与记录（{history_total}）")).clicked() {
                        goto_connections = true;
                    }
                });
            });
            if history_rows.is_empty() {
                ui.label(RichText::new("还没有断开记录。").size(11.0).color(C_MUTED_2));
            }
            for r in &history_rows {
                let reason = r["end_reason"].as_str().unwrap_or("");
                let (label, tone) = client_end_reason_label(reason);
                let ip = r["ip"].as_str().unwrap_or("未知地址");
                let ua = short_ua(r["user_agent"].as_str().unwrap_or(""), 32);
                let dur_ms = r["duration_ms"].as_u64().unwrap_or(0);
                let ended = format_local_clock(r["disconnected_at_ms"].as_u64().unwrap_or(0));
                let detail = r["end_detail"].as_str().unwrap_or("");
                let mut tags: Vec<String> = Vec::new();
                if r["spectate"].as_bool().unwrap_or(false) {
                    tags.push("观战".to_string());
                }
                let reconnects = r["reconnect_count"].as_u64().unwrap_or(0);
                if reconnects > 0 {
                    tags.push(format!("重连 {reconnects} 次"));
                }
                let input_drops = r["input_drops"].as_u64().unwrap_or(0);
                if input_drops > 0 {
                    tags.push(format!("输入中断 {input_drops} 次"));
                }
                let rep = &r["client_report"];
                let mut rep_text = String::new();
                if rep.is_object() {
                    let mut bits: Vec<String> = Vec::new();
                    if let Some(code) = rep["code"].as_u64() {
                        bits.push(format!("客户端关闭码 {code}"));
                    }
                    if rep["was_clean"].as_bool() == Some(false) {
                        bits.push("非正常关闭".to_string());
                    }
                    if let Some(age) = rep["last_rx_age_ms"].as_u64() {
                        bits.push(format!("断开前 {} 秒无主机数据", age / 1000));
                    }
                    if rep["hidden"].as_bool().unwrap_or(false) {
                        bits.push("页面在后台".to_string());
                    }
                    if rep["online"].as_bool() == Some(false) {
                        bits.push("浏览器离线".to_string());
                    }
                    if bits.is_empty() {
                        rep_text = "客户端已上报关闭观察".to_string();
                    } else {
                        rep_text = format!("客户端观察：{}", bits.join(" · "));
                    }
                }
                Frame::NONE
                    .fill(C_INPUT)
                    .corner_radius(rounded(9))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(label).size(11.0).color(tone));
                            ui.label(RichText::new(format!("{ip} · {ua}")).size(11.0).color(C_TEXT));
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("在线 {}", format_duration_ms(dur_ms))).size(10.5).color(C_MUTED));
                            ui.label(RichText::new(format!("{ended} 断开")).size(10.5).color(C_MUTED_2));
                            for tag in tags {
                                ui.label(RichText::new(tag).size(10.0).color(C_WARN));
                            }
                        });
                        if !detail.is_empty() {
                            ui.label(RichText::new(detail.chars().take(120).collect::<String>()).size(10.0).color(C_MUTED_2));
                        }
                        if !rep_text.is_empty() {
                            ui.label(RichText::new(rep_text).size(10.0).color(C_MUTED_2));
                        }
                    });
                ui.add_space(4.0);
            }
        });

        if let Some((msg, kind)) = pending_toast {
            self.toast(msg, kind);
        }
        if let Some(c) = new_code {
            self.qr = None;
            self.toast(format!("已刷新配对码：{c}（旧设备不受影响）"), ToastKind::Success);
        }
        if kicked {
            self.state.kick_all_clients();
            self.toast("已断开所有浏览器客户端", ToastKind::Info);
        }
        if let Some(id) = disconnect_id {
            if self.state.disconnect_client(id) {
                self.toast(format!("已断开客户端 #{id}"), ToastKind::Info);
            }
        }
        if goto_connections {
            self.page = Page::Connections;
        }
    }

    // ------------------------------------------------------------------
    // Connections page (host-side live status + persisted history)
    // ------------------------------------------------------------------

    fn connections_page(&mut self, ui: &mut Ui) {
        let online: Vec<ClientInfo> = self.state.clients_snapshot();
        let summary = self.state.clients_summary();
        let history: Vec<ConnectionRecord> = {
            let h = self.state.connection_history.lock();
            h.iter().rev().cloned().collect()
        };
        let now = library::now_ms() as u64;
        let online_count = online.len();
        let recent_disconnects = summary["recent_disconnects"].as_u64().unwrap_or(0);
        let recent_abnormal = summary["recent_abnormal"].as_u64().unwrap_or(0);
        let recent_reconnects = summary["recent_reconnects"].as_u64().unwrap_or(0);
        let history_total = summary["history_total"].as_u64().unwrap_or(0);
        let abnormal_total = summary["abnormal_total"].as_u64().unwrap_or(0);

        let filter = self.conn_filter;
        let visible_limit = self.conn_visible;
        let clear_armed = self.conn_clear_armed;

        let is_abnormal = |r: &ConnectionRecord| !is_normal_end_reason(&r.end_reason);
        let abnormal_count = history.iter().filter(|r| is_abnormal(r)).count();
        let reconnected_count = history.iter().filter(|r| r.reconnect_count > 0).count();
        let normal_count = history
            .iter()
            .filter(|r| ConnFilter::Normal.matches(is_abnormal(r), r.reconnect_count > 0))
            .count();
        let filtered: Vec<&ConnectionRecord> = history
            .iter()
            .filter(|r| filter.matches(is_abnormal(r), r.reconnect_count > 0))
            .collect();
        let shown = filtered.len().min(visible_limit);

        let mut kick_all_clicked = false;
        let mut disconnect_id: Option<u64> = None;
        let mut filter_clicked: Option<ConnFilter> = None;
        let mut load_more = false;
        let mut arm_clear = false;
        let mut cancel_clear = false;
        let mut confirm_clear = false;

        page_header(
            ui,
            "连接记录",
            "在宿主机实时查看浏览器连接状态、断线原因与历史会话（最多保留 200 条）",
            |ui| {
                if online_count > 0 && ghost_button(ui, &format!("断开全部设备（{online_count}）")).clicked() {
                    kick_all_clicked = true;
                }
            },
        );

        ScrollArea::vertical()
            .id_salt("connections-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_width();
                let gap = 10.0;
                let tile_w = ((avail - gap * 5.0) / 6.0).floor().max(96.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile(
                        ui,
                        tile_w,
                        "在线设备",
                        &online_count.to_string(),
                        if online_count > 0 { C_OK } else { C_TEXT },
                    );
                    stat_tile(
                        ui,
                        tile_w,
                        "近 10 分钟断开",
                        &recent_disconnects.to_string(),
                        if recent_disconnects > 0 { C_WARN } else { C_TEXT },
                    );
                    stat_tile(
                        ui,
                        tile_w,
                        "其中异常",
                        &recent_abnormal.to_string(),
                        if recent_abnormal > 0 { C_DANGER } else { C_OK },
                    );
                    stat_tile(
                        ui,
                        tile_w,
                        "自动重连",
                        &recent_reconnects.to_string(),
                        if recent_reconnects > 0 { C_ACCENT_LIGHT } else { C_TEXT },
                    );
                    stat_tile(ui, tile_w, "历史会话", &history_total.to_string(), C_TEXT);
                    stat_tile(
                        ui,
                        tile_w,
                        "累计异常",
                        &abnormal_total.to_string(),
                        if abnormal_total > 0 { C_DANGER } else { C_TEXT },
                    );
                });
                ui.add_space(14.0);

                // ---- Live client status ----
                card_box(ui, avail, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new("实时连接状态").size(16.0).strong().color(C_TEXT));
                            ui.label(
                                RichText::new("数据来自主机内存中的活动 WebSocket 会话，每 200 ms 刷新")
                                    .size(11.5)
                                    .color(C_MUTED),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                            ui.painter()
                                .circle_filled(dot.center(), 3.5, if online_count > 0 { C_OK } else { C_MUTED_2 });
                            ui.label(
                                RichText::new(if online_count > 0 {
                                    format!("{online_count} 台设备在线")
                                } else {
                                    "暂无设备在线".to_string()
                                })
                                .size(12.0)
                                .color(if online_count > 0 { C_OK } else { C_MUTED }),
                            );
                        });
                    });
                    ui.add_space(10.0);
                    if online.is_empty() {
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(12))
                            .inner_margin(Margin::symmetric(14, 18))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(RichText::new("暂无浏览器连接").size(13.0).strong().color(C_TEXT));
                                    ui.add_space(2.0);
                                    ui.label(
                                        RichText::new(
                                            "在另一台设备的浏览器中打开配对地址并输入配对码后，连接状态、实时遥测与输入通道状态会立即显示在这里。",
                                        )
                                        .size(11.0)
                                        .color(C_MUTED),
                                    );
                                });
                            });
                    }
                    for c in &online {
                        let duration = now.saturating_sub(c.connected_at_ms);
                        let idle = now.saturating_sub(c.last_activity_ms);
                        let metrics_text = metrics_summary(&c.metrics);
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(12))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                let row_w = ui.available_width();
                                let left_w = (row_w - 96.0).max(180.0);
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_max_width(left_w);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                                            ui.painter().circle_filled(dot.center(), 3.5, C_OK);
                                            ui.label(RichText::new(&c.ip).size(13.5).strong().color(C_TEXT));
                                            if c.spectate {
                                                pill(ui, "只读观战", C_ACCENT_LIGHT, rgba(124, 92, 255, 28));
                                            } else {
                                                pill(ui, "键鼠控制", C_OK, rgba(62, 230, 168, 22));
                                            }
                                            if c.input_connected {
                                                pill(ui, "输入通道正常", C_OK, rgba(62, 230, 168, 20));
                                            } else {
                                                pill(ui, "输入回退主通道", C_WARN, rgba(255, 191, 90, 24));
                                            }
                                            if c.input_drops > 0 {
                                                pill(
                                                    ui,
                                                    format!("输入中断 {} 次", c.input_drops),
                                                    C_WARN,
                                                    rgba(255, 191, 90, 24),
                                                );
                                            }
                                            if c.reconnect_count > 0 {
                                                pill(
                                                    ui,
                                                    format!("10 分钟内重连 {} 次", c.reconnect_count),
                                                    C_WARN,
                                                    rgba(255, 191, 90, 24),
                                                );
                                            }
                                        });
                                        ui.add_space(2.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(short_ua(&c.user_agent, 88)).size(11.0).color(C_MUTED_2),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "会话 #{} · 连接于 {} · 已连接 {} · 最近活动 {} 秒前",
                                                c.id,
                                                format_local_clock(c.connected_at_ms),
                                                format_duration_ms(duration),
                                                idle / 1000
                                            ))
                                            .size(11.0)
                                            .color(C_MUTED),
                                        );
                                        let mut counters = format!(
                                            "已发 {} / {} 帧 · 输入包 {}",
                                            format_bytes(c.bytes_sent),
                                            format_count(c.frames_sent),
                                            format_count(c.input_packets)
                                        );
                                        if c.keyframe_requests > 0 {
                                            counters.push_str(&format!(" · 关键帧请求 {}", c.keyframe_requests));
                                        }
                                        ui.label(RichText::new(counters).size(11.0).color(C_MUTED));
                                        if metrics_text.is_empty() {
                                            ui.label(RichText::new("实时遥测：等待浏览器上报…").size(11.0).color(C_MUTED_2));
                                        } else {
                                            ui.label(
                                                RichText::new(format!("实时遥测：{metrics_text}"))
                                                    .size(11.0)
                                                    .color(C_ACCENT_LIGHT),
                                            );
                                        }
                                        let mut input_line =
                                            format!("输入通道：连接 {} 次 · 中断 {} 次", c.input_connects, c.input_drops);
                                        if !c.input_last_drop.is_empty() {
                                            input_line.push_str(&format!(
                                                " · 最近中断：{}",
                                                truncate_text(&c.input_last_drop, 64)
                                            ));
                                        }
                                        ui.label(RichText::new(input_line).size(10.5).color(if c.input_drops > 0 {
                                            C_WARN
                                        } else {
                                            C_MUTED_2
                                        }));
                                        if let Some(rep) = &c.last_client_report {
                                            ui.label(
                                                RichText::new(format!("上次断开：{}", client_report_summary(rep)))
                                                    .size(10.5)
                                                    .color(C_MUTED_2),
                                            );
                                        }
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                        if small_danger_button(ui, "强制断开").clicked() {
                                            disconnect_id = Some(c.id);
                                        }
                                    });
                                });
                            });
                        ui.add_space(8.0);
                    }
                });
                ui.add_space(14.0);

                // ---- Persisted history ----
                card_box(ui, avail, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new("连接历史").size(16.0).strong().color(C_TEXT));
                            ui.label(
                                RichText::new(format!(
                                    "共保存 {} 条会话（持久化于 data/connection_history.json）· 当前筛选 {} 条",
                                    history.len(),
                                    filtered.len()
                                ))
                                .size(11.5)
                                .color(C_MUTED),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if clear_armed {
                                if small_danger_button(ui, "确认清空").clicked() {
                                    confirm_clear = true;
                                }
                                if small_button(ui, "取消").clicked() {
                                    cancel_clear = true;
                                }
                                ui.label(RichText::new("将删除全部历史记录").size(10.5).color(C_WARN));
                            } else if !history.is_empty() && small_button(ui, "清空记录").clicked() {
                                arm_clear = true;
                            }
                        });
                    });
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let counts = [
                            (ConnFilter::All, history.len()),
                            (ConnFilter::Abnormal, abnormal_count),
                            (ConnFilter::Reconnected, reconnected_count),
                            (ConnFilter::Normal, normal_count),
                        ];
                        for (f, n) in counts {
                            if filter_chip(ui, filter == f, f.label(), n).clicked() && filter != f {
                                filter_clicked = Some(f);
                            }
                        }
                    });
                    ui.add_space(10.0);

                    if history.is_empty() {
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(12))
                            .inner_margin(Margin::symmetric(14, 20))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(RichText::new("暂无连接记录").size(13.0).strong().color(C_TEXT));
                                    ui.add_space(2.0);
                                    ui.label(
                                        RichText::new(
                                            "设备连入并断开后，这里会记录断开原因、在线时长、发送数据量、遥测快照与浏览器上报的客户端观察。",
                                        )
                                        .size(11.0)
                                        .color(C_MUTED),
                                    );
                                });
                            });
                    } else if filtered.is_empty() {
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(12))
                            .inner_margin(Margin::symmetric(14, 18))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(RichText::new("当前筛选条件下没有记录").size(12.5).color(C_MUTED));
                                });
                            });
                    } else {
                        for r in &filtered[..shown] {
                            let abnormal = is_abnormal(r);
                            let (label, tone) = client_end_reason_label(&r.end_reason);
                            let stroke = if abnormal {
                                Stroke::new(1.0, rgba(tone.r(), tone.g(), tone.b(), 78))
                            } else {
                                Stroke::new(1.0, C_LINE_SOFT)
                            };
                            Frame::NONE
                                .fill(C_INPUT)
                                .stroke(stroke)
                                .corner_radius(rounded(12))
                                .inner_margin(Margin::symmetric(12, 10))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0;
                                        pill(ui, label, tone, rgba(tone.r(), tone.g(), tone.b(), 26));
                                        ui.label(
                                            RichText::new(format!("#{} {}", r.id, r.ip))
                                                .size(13.0)
                                                .strong()
                                                .color(C_TEXT),
                                        );
                                        ui.label(
                                            RichText::new(format!("在线 {}", format_duration_ms(r.duration_ms)))
                                                .size(11.0)
                                                .color(C_TEXT),
                                        );
                                        ui.label(
                                            RichText::new(format!("{} 断开", format_local_datetime(r.disconnected_at_ms)))
                                                .size(10.5)
                                                .color(C_MUTED),
                                        );
                                        if !r.tab_id.is_empty() {
                                            ui.label(
                                                RichText::new(format!("标签页 {}", truncate_text(&r.tab_id, 22)))
                                                    .size(10.0)
                                                    .color(C_MUTED_2),
                                            );
                                        }
                                    });
                                    ui.add_space(3.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(short_ua(&r.user_agent, 96)).size(10.5).color(C_MUTED_2),
                                        )
                                        .truncate(),
                                    );

                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if r.spectate {
                                            pill(ui, "只读观战", C_ACCENT_LIGHT, rgba(124, 92, 255, 26));
                                        }
                                        if r.reconnect_count > 0 {
                                            pill(
                                                ui,
                                                format!("重连 {} 次", r.reconnect_count),
                                                C_WARN,
                                                rgba(255, 191, 90, 24),
                                            );
                                        }
                                        if r.input_drops > 0 {
                                            pill(
                                                ui,
                                                format!("输入中断 {} 次", r.input_drops),
                                                C_WARN,
                                                rgba(255, 191, 90, 24),
                                            );
                                        }
                                        let mut bits: Vec<String> = Vec::new();
                                        if r.input_connects > 0 {
                                            bits.push(format!("输入连接 {} 次", r.input_connects));
                                        }
                                        bits.push(format!(
                                            "已发 {} / {} 帧",
                                            format_bytes(r.bytes_sent),
                                            format_count(r.frames_sent)
                                        ));
                                        if r.input_packets > 0 {
                                            bits.push(format!("输入包 {}", format_count(r.input_packets)));
                                        }
                                        if let Some(code) = r.ws_close_code {
                                            bits.push(format!("WS 关闭码 {code}"));
                                        }
                                        ui.label(RichText::new(bits.join(" · ")).size(10.5).color(C_MUTED));
                                    });

                                    let metrics_text = metrics_summary(&r.metrics);
                                    if !metrics_text.is_empty() {
                                        ui.label(
                                            RichText::new(format!("断开时遥测：{metrics_text}"))
                                                .size(10.5)
                                                .color(C_ACCENT_LIGHT),
                                        );
                                    }
                                    if let Some(rep) = &r.client_report {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(client_report_summary(rep)).size(10.5).color(C_TEXT),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    if !r.input_last_drop.is_empty() {
                                        ui.label(
                                            RichText::new(format!("最近输入中断：{}", truncate_text(&r.input_last_drop, 96)))
                                                .size(10.5)
                                                .color(C_WARN),
                                        );
                                    }
                                    if !r.end_detail.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("服务端记录：{}", truncate_text(&r.end_detail, 180)))
                                                    .size(10.5)
                                                    .color(C_MUTED_2),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                            ui.add_space(6.0);
                        }
                        if filtered.len() > shown {
                            ui.add_space(4.0);
                            ui.vertical_centered(|ui| {
                                if small_button(ui, &format!("加载更多（还有 {} 条）", filtered.len() - shown)).clicked() {
                                    load_more = true;
                                }
                            });
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "判定说明：正常结束 = 浏览器主动关闭、主机移出 / 断开全部、主机停止；连接突然丢失、读取 / 发送错误、发送超时、心跳超时、握手失败计为异常。客户端观察来自浏览器下一次重连时的上报。",
                        )
                        .size(10.5)
                        .color(C_MUTED_2),
                    );
                });
                ui.add_space(12.0);
            });

        if kick_all_clicked {
            self.state.kick_all_clients();
            self.toast("已断开全部浏览器客户端", ToastKind::Info);
        }
        if let Some(id) = disconnect_id {
            if self.state.disconnect_client(id) {
                self.toast(format!("已断开客户端 #{id}"), ToastKind::Info);
            }
        }
        if let Some(f) = filter_clicked {
            self.conn_filter = f;
            self.conn_visible = CONN_HISTORY_PAGE_SIZE;
            self.conn_clear_armed = false;
        }
        if load_more {
            self.conn_visible = self.conn_visible.saturating_add(CONN_HISTORY_PAGE_SIZE);
        }
        if arm_clear {
            self.conn_clear_armed = true;
        }
        if cancel_clear {
            self.conn_clear_armed = false;
        }
        if confirm_clear {
            self.state.clear_client_history();
            self.conn_clear_armed = false;
            self.conn_visible = CONN_HISTORY_PAGE_SIZE;
            self.toast("已清空连接历史记录", ToastKind::Info);
        }
    }

    fn capture_card(&mut self, ui: &mut Ui, width: f32) {
        let snapshot = self.state.capture.snapshot();
        let target = self.state.capture.target();
        let enabled = self.state.capture.enabled();
        let cfg = self.state.capture.config();
        let clients = self.state.clients.load(Ordering::Relaxed);

        let mut toggle_enabled: Option<bool> = None;
        let mut new_target: Option<CaptureTarget> = None;
        let mut refresh_now = false;

        let monitor_list = self.monitors.clone();
        let window_list = self.windows.clone();

        card_box(ui, width, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("画面采集").size(16.0).strong().color(C_TEXT));
                    ui.label(RichText::new("选择要串流给浏览器的显示器或窗口").size(11.5).color(C_MUTED));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut on = enabled;
                    if toggle_switch(ui, &mut on).changed() {
                        toggle_enabled = Some(on);
                    }
                    ui.label(
                        RichText::new(if enabled { "串流开启" } else { "已暂停" })
                            .size(12.0)
                            .color(if enabled { C_OK } else { C_MUTED }),
                    );
                });
            });
            ui.add_space(10.0);

            Frame::NONE
                .fill(C_INPUT)
                .stroke(Stroke::new(1.0, C_LINE_SOFT))
                .corner_radius(rounded(12))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        let (label, fg, bg) = match snapshot.state.as_str() {
                            "running" => ("采集中", C_OK, rgba(62, 230, 168, 26)),
                            "starting" => ("正在启动", C_WARN, rgba(255, 191, 90, 26)),
                            "stopped" => ("已暂停", C_MUTED, rgba(255, 255, 255, 12)),
                            "error" => ("采集错误", C_DANGER, rgba(255, 91, 118, 28)),
                            "closed" => ("窗口已关闭", C_WARN, rgba(255, 191, 90, 26)),
                            _ => ("空闲", C_MUTED, rgba(255, 255, 255, 12)),
                        };
                        pill(ui, label, fg, bg);
                        let target_label = if snapshot.target_label.is_empty() {
                            "尚未选择目标"
                        } else {
                            snapshot.target_label.as_str()
                        };
                        ui.add(
                            egui::Label::new(RichText::new(format!("目标：{target_label}")).size(12.0).color(C_TEXT))
                                .truncate(),
                        );
                    });
                    ui.add_space(4.0);
                    if snapshot.width > 0 && snapshot.height > 0 {
                        ui.label(
                            RichText::new(format!(
                                "输出 {}×{} · 源 {}×{} · 编码 {:.1} ms · {} FPS 上限 · H.264 码率上限 {} kbps · {} 个客户端",
                                snapshot.width,
                                snapshot.height,
                                snapshot.source_width,
                                snapshot.source_height,
                                snapshot.encode_ms,
                                cfg.fps,
                                snapshot.bitrate_kbps,
                                clients
                            ))
                            .size(11.0)
                            .color(C_MUTED),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "{} · 上限 {} FPS · H.264 画质 {}",
                                width_label(cfg.max_width),
                                cfg.fps,
                                cfg.quality
                            ))
                            .size(11.0)
                            .color(C_MUTED),
                        );
                    }
                    if snapshot.state == "error" || snapshot.state == "closed" {
                        ui.add_space(3.0);
                        ui.label(RichText::new(&snapshot.message).size(11.5).color(C_WARN));
                    }
                });
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("选择采集目标").size(13.0).strong().color(C_TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_button(ui, "刷新列表").clicked() {
                        refresh_now = true;
                    }
                });
            });
            ui.add_space(2.0);
            ui.label(RichText::new("显示器").size(11.5).color(C_MUTED));
            for m in &monitor_list {
                let tgt = CaptureTarget::Monitor { device: m.id.clone() };
                let active = target.as_ref() == Some(&tgt);
                if target_row(ui, active, &m.label(), "", "显示器").clicked() && !active {
                    new_target = Some(tgt);
                }
            }
            ui.add_space(8.0);
            let current_is_window = matches!(target, Some(CaptureTarget::Window { .. }));
            let current_window_dead = current_is_window
                && !window_list.iter().any(|w| matches!(target, Some(CaptureTarget::Window { hwnd, .. }) if hwnd == w.hwnd));
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("窗口（{}）", window_list.len())).size(11.5).color(C_MUTED));
                if current_window_dead {
                    ui.label(RichText::new("· 当前目标窗口已关闭").size(11.0).color(C_WARN));
                }
            });
            ScrollArea::vertical()
                .id_salt("window-list")
                .max_height(214.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if window_list.is_empty() {
                        ui.label(
                            RichText::new("未发现可捕获的窗口，请先打开游戏或桌面程序。")
                                .size(12.0)
                                .color(C_MUTED_2),
                        );
                    }
                    for w in &window_list {
                        let active = matches!(target, Some(CaptureTarget::Window { hwnd, .. }) if hwnd == w.hwnd);
                        let sub = format!("{} · {}×{}", w.process_name, w.width, w.height);
                        if target_row(ui, active, &w.title, &sub, "窗口").clicked() && !active {
                            new_target = Some(CaptureTarget::Window {
                                hwnd: w.hwnd,
                                pid: w.pid,
                                title: w.title.clone(),
                            });
                        }
                        ui.add_space(4.0);
                    }
                });
            ui.add_space(6.0);
            ui.label(
                RichText::new("启动游戏后会自动切换到游戏窗口；游戏退出后自动回到主显示器。浏览器端也能实时调整画质。")
                    .size(11.0)
                    .color(C_MUTED_2),
            );
        });

        if let Some(en) = toggle_enabled {
            match self.state.set_capture_enabled(en) {
                Ok(()) => {
                    self.toast(
                        if en { "画面串流已恢复" } else { "画面串流已暂停" },
                        ToastKind::Info,
                    );
                }
                Err(e) => self.toast(format!("切换串流失败：{e}"), ToastKind::Error),
            }
        }
        if let Some(tgt) = new_target {
            match self.state.set_capture_target(tgt) {
                Ok(()) => self.toast("已切换采集目标", ToastKind::Success),
                Err(e) => self.toast(format!("切换采集目标失败：{e}"), ToastKind::Error),
            }
        }
        if refresh_now {
            self.windows = winutil::list_windows();
            self.monitors = winutil::list_monitors();
            self.windows_refreshed = Instant::now();
        }
    }

    fn gamepad_card(&mut self, ui: &mut Ui, width: f32) {
        let metrics = self.state.input.metrics();
        let backend = metrics.backend;
        let mut open_vigem = false;

        card_box(ui, width, |ui| {
            section_title(ui, "手柄与输入", Some("Mac 浏览器采集手柄状态，实时回传到 Windows 主机"));
            let (accent, tint) = match backend {
                GamepadBackend::Vigem => (C_OK, rgba(62, 230, 168, 16)),
                GamepadBackend::Keyboard => (C_ACCENT_LIGHT, rgba(124, 92, 255, 18)),
                GamepadBackend::Off => (C_MUTED, rgba(255, 255, 255, 8)),
            };
            Frame::NONE
                .fill(tint)
                .stroke(Stroke::new(1.0, rgba(accent.r(), accent.g(), accent.b(), 70)))
                .corner_radius(rounded(12))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, accent);
                        ui.label(RichText::new(backend.label()).size(13.5).strong().color(C_TEXT));
                    });
                    ui.add_space(3.0);
                    ui.label(RichText::new(&metrics.backend_reason).size(11.5).color(C_MUTED));
                });
            if backend != GamepadBackend::Vigem {
                ui.add_space(8.0);
                if ghost_button(ui, "打开 ViGEmBus 官方发布页").clicked() {
                    open_vigem = true;
                }
                ui.label(
                    RichText::new("安装 ViGEmBus 驱动并重启 LumaPlay 后，手柄会自动以原生 Xbox 360 设备出现在游戏中。")
                        .size(11.0)
                        .color(C_MUTED_2),
                );
            }
            ui.add_space(12.0);
            let avail = ui.available_width();
            let gap = 8.0;
            let tile_w = ((avail - gap * 2.0) / 3.0).floor();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                stat_tile(ui, tile_w, "键盘事件", &format_count(metrics.keys_injected), C_TEXT);
                stat_tile(ui, tile_w, "鼠标事件", &format_count(metrics.mouse_injected), C_TEXT);
                stat_tile(ui, tile_w, "手柄数据包", &format_count(metrics.gamepad_packets), C_ACCENT_LIGHT);
            });
            ui.add_space(12.0);
            let slots = self.state.input.gamepad_slots_json();
            ui.horizontal(|ui| {
                ui.label(RichText::new("多玩家手柄槽位").size(12.0).strong().color(C_TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new("最多 4 个独立虚拟手柄（需 ViGEmBus）").size(10.5).color(C_MUTED_2));
                });
            });
            ui.add_space(6.0);
            let slot_gap = 6.0;
            let slot_w = ((ui.available_width() - slot_gap * 3.0) / 4.0).floor();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = slot_gap;
                for s in &slots {
                    let slot_no = s["slot"].as_u64().unwrap_or(0);
                    let occupied = s["occupied"].as_bool().unwrap_or(false);
                    let active = s["active"].as_bool().unwrap_or(false);
                    let attached = s["attached"].as_bool().unwrap_or(false);
                    let label = s["label"].as_str().unwrap_or("");
                    let packets = s["packets"].as_u64().unwrap_or(0);
                    let err = s["error"].as_str().unwrap_or("");
                    let (fg, dot) = if occupied && active && err.is_empty() {
                        (C_TEXT, C_OK)
                    } else if occupied {
                        (C_TEXT, C_ACCENT_LIGHT)
                    } else {
                        (C_MUTED_2, C_MUTED_2)
                    };
                    Frame::NONE
                        .fill(C_INPUT)
                        .stroke(Stroke::new(1.0, if active { rgba(C_OK.r(), C_OK.g(), C_OK.b(), 90) } else { C_LINE_SOFT }))
                        .corner_radius(rounded(9))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(slot_w - 16.0);
                            ui.set_max_width(slot_w - 16.0);
                            ui.horizontal(|ui| {
                                let (d, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                                ui.painter().circle_filled(d.center(), 3.0, dot);
                                ui.label(RichText::new(format!("P{slot_no}")).size(11.5).strong().color(C_TEXT));
                                if attached {
                                    ui.label(RichText::new("虚拟").size(9.5).color(C_OK));
                                }
                            });
                            let short: String = if occupied {
                                if label.is_empty() || label == "手柄" { "已占用".to_string() } else { truncate_chars(label, 9) }
                            } else {
                                "空闲".to_string()
                            };
                            ui.label(RichText::new(short).size(10.5).color(fg));
                            let status = if !err.is_empty() {
                                "错误".to_string()
                            } else if active {
                                format!("活跃 · {} 包", format_count(packets))
                            } else if occupied {
                                format!("待命 · {} 包", format_count(packets))
                            } else {
                                "等待玩家".to_string()
                            };
                            ui.label(RichText::new(status).size(9.5).color(if !err.is_empty() { C_WARN } else { C_MUTED_2 }));
                        });
                }
            });
            ui.add_space(12.0);
            if backend == GamepadBackend::Vigem {
                ui.label(
                    RichText::new("原生 XInput 手柄已启用：每个槽位（P1–P4）对应一个独立虚拟 Xbox 360 手柄；多台浏览器或同一浏览器接入多个手柄可分别控制不同玩家，震动反馈按槽位独立回传。")
                        .size(12.0)
                        .color(C_MUTED),
                );
            } else {
                ui.label(RichText::new("键鼠映射表（未安装 ViGEmBus 时的自动回退）").size(12.0).color(C_MUTED));
                ui.add_space(4.0);
                let maps: &[(&str, &str)] = &[
                    ("左摇杆", "W A S D"),
                    ("右摇杆", "鼠标移动"),
                    ("LT / RT", "鼠标左键 / 右键"),
                    ("A / B", "空格 / Ctrl"),
                    ("X / Y", "R / E"),
                    ("LB / RB", "Q / F"),
                    ("Start / Back", "Esc / Tab"),
                    ("十字键", "方向键"),
                    ("L3 / R3 / Guide", "Shift / C / Enter"),
                ];
                ui.horizontal_wrapped(|ui| {
                    for (k, v) in maps {
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(8))
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    ui.label(RichText::new(*k).size(10.5).color(C_ACCENT_LIGHT));
                                    ui.label(RichText::new("→").size(10.0).color(C_MUTED_2));
                                    ui.label(RichText::new(*v).size(10.5).monospace().color(C_TEXT));
                                });
                            });
                    }
                });
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("键盘与鼠标由浏览器直接发送扫描码级事件，兼容 RawInput / DirectInput 游戏。")
                    .size(11.0)
                    .color(C_MUTED_2),
            );
        });

        if open_vigem {
            match open::that(VIPGEM_URL) {
                Ok(()) => self.toast("已在浏览器打开 ViGEmBus 官方发布页，下载并安装后重启启动器", ToastKind::Info),
                Err(e) => self.toast(format!("无法打开浏览器：{e}"), ToastKind::Error),
            }
        }
    }

    fn tips_card(&mut self, ui: &mut Ui, width: f32) {
        card_box(ui, width, |ui| {
            section_title(ui, "串流小贴士", None);
            let tips = [
                "推荐在 Mac 上使用 Chrome / Edge / Safari 最新版访问，无需安装任何客户端。",
                "游戏请使用「无边框窗口」或「窗口化全屏」；独占全屏可能导致捕获黑屏或无法注入输入。",
                "若首次运行弹出 Windows 防火墙提示，请允许 LumaPlay 访问「专用网络」。",
                "当前版本传输画面与输入，不含音频串流。",
                "手柄在 Mac 浏览器中按任意键后才会被识别；使用完毕后关闭页面上的控制即可。",
            ];
            for tip in tips {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 18.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 2.5, C_ACCENT_LIGHT);
                    ui.add(egui::Label::new(RichText::new(tip).size(11.5).color(C_MUTED)).wrap());
                });
                ui.add_space(2.0);
            }
        });
    }

    // ------------------------------------------------------------------
    // Settings page
    // ------------------------------------------------------------------

    fn settings_page(&mut self, ui: &mut Ui) {
        let current = self.state.settings.read().clone();
        let dirty = self.settings_draft != current;
        let mut save_clicked = false;
        let mut reset_clicked = false;

        page_header(
            ui,
            "设置",
            "修改串流画质、设备与网络参数，保存后立即写入配置文件",
            |ui| {
                if dirty && ghost_button(ui, "还原修改").clicked() {
                    reset_clicked = true;
                }
                if primary_button(ui, "保存并应用").clicked() {
                    save_clicked = true;
                }
            },
        );
        if reset_clicked {
            self.settings_draft = current.clone();
            self.toast("已还原为当前生效的设置", ToastKind::Info);
        }
        if save_clicked {
            if self.settings_draft.port < 1024 {
                self.toast("端口需在 1024–65535 之间（0 为系统随机端口，仅建议调试使用）", ToastKind::Error);
            } else {
                let restart_needed = self.settings_draft.port != current.port
                    || self.settings_draft.gamepad_mode != current.gamepad_mode;
                match self.state.apply_settings(self.settings_draft.clone()) {
                    Ok(()) => {
                        self.settings_draft = self.state.settings.read().clone();
                        if restart_needed {
                            self.toast("设置已保存；端口 / 手柄模式将在重启 LumaPlay 后生效", ToastKind::Success);
                        } else {
                            self.toast("设置已保存并立即应用", ToastKind::Success);
                        }
                    }
                    Err(e) => self.toast(format!("保存设置失败：{e}"), ToastKind::Error),
                }
            }
        }

        let live_cfg = self.state.capture.config();
        let actual_port = self.port;
        let data_dir = self.state.data_dir.clone();
        let mut open_data_dir = false;

        ScrollArea::vertical()
            .id_salt("settings-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let width = ui.available_width();
                card_box(ui, width, |ui| {
                    section_title(ui, "串流画质", Some("主机默认值；浏览器端也可以在「画质」面板里临时调整"));
                    settings_label_row(ui, "目标帧率", &format!("{} FPS", self.settings_draft.fps));
                    ui.spacing_mut().slider_width = (ui.available_width() - 6.0).max(120.0);
                    ui.add(egui::Slider::new(&mut self.settings_draft.fps, 15..=120).show_value(false));
                    quick_pick_row(ui, "常用", &[("30 FPS", 30), ("60 FPS", 60), ("120 FPS", 120)], self.settings_draft.fps, |v| {
                        self.settings_draft.fps = v;
                    });
                    ui.add_space(10.0);

                    settings_label_row(ui, "分辨率上限", &width_label(self.settings_draft.stream_width));
                    egui::ComboBox::from_id_salt("set-width")
                        .selected_text(width_label(self.settings_draft.stream_width))
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for (val, label) in WIDTH_OPTIONS {
                                ui.selectable_value(&mut self.settings_draft.stream_width, *val, *label);
                            }
                        });
                    ui.label(
                        RichText::new("按比例缩小画面宽度，宽度为 0 表示不缩放（4K 原始画面会显著增加编码耗时与带宽）。")
                            .size(11.0)
                            .color(C_MUTED_2),
                    );
                    ui.add_space(10.0);

                    settings_label_row(ui, "H.264 画质", &format!("{}", self.settings_draft.jpeg_quality));
                    ui.spacing_mut().slider_width = (ui.available_width() - 6.0).max(120.0);
                    ui.add(egui::Slider::new(&mut self.settings_draft.jpeg_quality, 40..=95).show_value(false));
                    ui.label(RichText::new("按像素码率动态换算 H.264 目标码率（1080p60 约 4–18 Mbps）；画质越高越清晰，带宽占用也越大，局域网建议 70–88。").size(11.0).color(C_MUTED_2));
                    ui.add_space(10.0);
                    ui.checkbox(
                        &mut self.settings_draft.auto_bitrate,
                        RichText::new("自动码率（ABR）：网络拥塞时自动降低码率，空闲后恢复").size(12.5).color(C_TEXT),
                    );
                    ui.add_space(10.0);
                    settings_label_row(ui, "H.264 硬件编码器", self.settings_draft.encoder.label());
                    egui::ComboBox::from_id_salt("set-encoder")
                        .selected_text(self.settings_draft.encoder.label())
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for pref in [
                                EncoderPreference::Auto,
                                EncoderPreference::Nvenc,
                                EncoderPreference::Amf,
                                EncoderPreference::Mft,
                            ] {
                                ui.selectable_value(&mut self.settings_draft.encoder, pref, pref.label());
                            }
                        });
                    ui.label(
                        RichText::new("自动：按采集显卡优先用 NVIDIA NVENC / AMD AMF 原生 SDK 零拷贝编码（动态加载 nvEncodeAPI64.dll / amfrt64.dll，D3D11 纹理输入）；不可用或失败时自动回退 Media Foundation。切换后立即生效。")
                            .size(11.0)
                            .color(C_MUTED_2),
                    );
                    ui.add_space(10.0);
                    ui.checkbox(
                        &mut self.settings_draft.capture_cursor,
                        RichText::new("在串流画面中显示 Windows 鼠标指针（建议开启）").size(12.5).color(C_TEXT),
                    );
                    ui.add_space(8.0);
                    let live_snap = self.state.capture.snapshot_json();
                    let live_backend = live_snap.get("encoder_backend").and_then(|v| v.as_str()).unwrap_or("");
                    let live_zero = live_snap.get("zero_copy").and_then(|v| v.as_bool()).unwrap_or(false);
                    let live_enc = match live_backend {
                        "nvenc" => "NVENC 零拷贝",
                        "amf" => "AMF 零拷贝",
                        "" => "待机",
                        _ => "Media Foundation",
                    };
                    Frame::NONE
                        .fill(C_INPUT)
                        .corner_radius(rounded(10))
                        .inner_margin(Margin::symmetric(11, 8))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "当前生效：{} · {} FPS · H.264 画质 {} · 编码器 {} → {}",
                                    width_label(live_cfg.max_width),
                                    live_cfg.fps,
                                    live_cfg.quality,
                                    live_cfg.encoder.as_str(),
                                    if live_backend.is_empty() {
                                        live_enc.to_string()
                                    } else if live_zero {
                                        format!("{live_enc}（GPU 直通，无 CPU 回读）")
                                    } else {
                                        live_enc.to_string()
                                    }
                                ))
                                .size(11.0)
                                .color(C_MUTED),
                            );
                        });
                });
                ui.add_space(14.0);

                card_box(ui, width, |ui| {
                    section_title(ui, "启动与设备", Some("修改手柄模式或启动行为"));
                    settings_label_row(ui, "手柄模式", self.settings_draft.gamepad_mode.label());
                    egui::ComboBox::from_id_salt("set-gamepad-mode")
                        .selected_text(self.settings_draft.gamepad_mode.label())
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for mode in [GamepadMode::Auto, GamepadMode::Vigem, GamepadMode::Keyboard, GamepadMode::Off] {
                                ui.selectable_value(&mut self.settings_draft.gamepad_mode, mode, mode.label());
                            }
                        });
                    ui.label(
                        RichText::new("「自动」会优先使用 ViGEm 虚拟 Xbox 手柄；未安装 ViGEmBus 驱动时自动回退为键鼠映射。修改后需重启生效。")
                            .size(11.0)
                            .color(C_MUTED_2),
                    );
                    ui.add_space(10.0);
                    ui.checkbox(
                        &mut self.settings_draft.auto_capture_game,
                        RichText::new("启动游戏后自动把串流画面切换到游戏窗口").size(12.5).color(C_TEXT),
                    );
                    ui.add_space(2.0);
                    ui.checkbox(
                        &mut self.settings_draft.minimize_on_launch,
                        RichText::new("启动游戏时最小化 LumaPlay 窗口，让游戏窗口置顶").size(12.5).color(C_TEXT),
                    );
                    ui.add_space(2.0);
                    ui.checkbox(
                        &mut self.settings_draft.pause_on_disconnect,
                        RichText::new("客户端断开连接时自动暂停正在运行的游戏").size(12.5).color(C_TEXT),
                    );
                    ui.label(
                        RichText::new("最后一个控制端断开后挂起游戏进程，重新连接或点「继续游戏」即恢复。以管理员身份运行的游戏需以管理员身份运行 LumaPlay 才能暂停。")
                            .size(11.0)
                            .color(C_MUTED_2),
                    );
                });
                ui.add_space(14.0);

                card_box(ui, width, |ui| {
                    section_title(ui, "网络与数据", Some("局域网访问端口、数据目录与防火墙提示"));
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new("服务端口").size(12.5).color(C_TEXT));
                            ui.label(RichText::new("修改后需重启 LumaPlay 生效").size(11.0).color(C_MUTED_2));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(egui::DragValue::new(&mut self.settings_draft.port).speed(1.0));
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "当前实际监听端口：{}。若所选端口被占用，启动器会自动顺延到下一个可用端口。",
                            actual_port
                        ))
                        .size(11.0)
                        .color(C_MUTED_2),
                    );
                    ui.add_space(10.0);
                    ui.label(RichText::new("数据目录").size(12.5).color(C_TEXT));
                    ui.add_space(2.0);
                    Frame::NONE
                        .fill(C_INPUT)
                        .corner_radius(rounded(9))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(data_dir.to_string_lossy().to_string())
                                        .monospace()
                                        .size(11.0)
                                        .color(C_MUTED),
                                )
                                .truncate(),
                            );
                        });
                    ui.add_space(6.0);
                    if ghost_button(ui, "打开数据目录").clicked() {
                        open_data_dir = true;
                    }
                    ui.add_space(10.0);
                    Frame::NONE
                        .fill(rgba(255, 191, 90, 14))
                        .stroke(Stroke::new(1.0, rgba(255, 191, 90, 55)))
                        .corner_radius(rounded(11))
                        .inner_margin(Margin::same(11))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(RichText::new("Windows 防火墙提示").size(12.0).strong().color(C_WARN));
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new("首次运行时如果系统弹出防火墙提示，请勾选「专用网络」并允许访问；否则 Mac 浏览器无法连接到本机端口。")
                                    .size(11.5)
                                    .color(C_MUTED),
                            );
                        });
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("{APP_NAME} v{APP_VERSION} · 仅限局域网内使用 · 数据不会上传到互联网"))
                            .size(11.0)
                            .color(C_MUTED_2),
                    );
                });
                ui.add_space(12.0);
            });

        if open_data_dir {
            if let Err(e) = open::that(&data_dir) {
                self.toast(format!("无法打开数据目录：{e}"), ToastKind::Error);
            }
        }
    }

    // ------------------------------------------------------------------
    // Modals
    // ------------------------------------------------------------------

    fn show_modals(&mut self, ctx: &egui::Context) {
        let Some(modal) = self.modal.take() else { return };
        match modal {
            Modal::Add(mut form) => {
                let mut action: Option<ModalResult> = None;
                let resp = egui::Modal::new(Id::unique("luma-add-modal"))
                    .frame(modal_frame())
                    .backdrop_color(rgba(3, 5, 11, 190))
                    .show(ctx, |ui| {
                        ui.set_width(540.0);
                        modal_header(
                            ui,
                            "添加游戏",
                            "选择 Windows 游戏程序、脚本或快捷方式；加入游戏库后即可一键启动并串流",
                        );
                        if let Some(err) = &form.error {
                            modal_error(ui, err);
                        }
                        form_row(ui, "游戏程序", |ui| {
                            let field_w = (ui.available_width() - 92.0).max(120.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut form.path)
                                        .hint_text("例如 C:\\Games\\MyGame\\game.exe")
                                        .desired_width(field_w)
                                        .margin(Margin::symmetric(10, 8)),
                                );
                                if ghost_button(ui, "浏览…").clicked() {
                                    if let Some(p) = pick_game_file() {
                                        let old_stem = Path::new(form.path.trim())
                                            .file_stem()
                                            .map(|s| s.to_string_lossy().to_string())
                                            .unwrap_or_default();
                                        if form.name.trim().is_empty() || form.name == old_stem {
                                            form.name = p
                                                .file_stem()
                                                .map(|s| s.to_string_lossy().to_string())
                                                .unwrap_or_default();
                                        }
                                        form.path = p.to_string_lossy().to_string();
                                        form.error = None;
                                    }
                                }
                            });
                        });
                        form_row(ui, "显示名称", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.name)
                                    .hint_text("显示在游戏库中的名称")
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        form_row(ui, "启动参数（可选）", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.args)
                                    .hint_text("例如 -windowed -dx11")
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        form_row(ui, "工作目录（可选）", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.working_dir)
                                    .hint_text("留空则使用游戏所在目录")
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        ui.add_space(2.0);
                        ui.checkbox(
                            &mut form.auto_capture,
                            RichText::new("启动后自动切换到游戏窗口画面").size(12.5).color(C_TEXT),
                        );
                        ui.add_space(14.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if primary_button(ui, "添加到游戏库").clicked() {
                                action = Some(ModalResult::Save);
                            }
                            if ghost_button(ui, "取消").clicked() {
                                action = Some(ModalResult::Cancel);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new("支持 .exe / .lnk / .bat / .cmd / .url")
                                        .size(11.0)
                                        .color(C_MUTED_2),
                                );
                            });
                        });
                    });
                if resp.should_close() && action.is_none() {
                    action = Some(ModalResult::Cancel);
                }
                match action {
                    Some(ModalResult::Save) => match self.save_add(&form) {
                        Ok(()) => self.modal = None,
                        Err(e) => {
                            form.error = Some(e);
                            self.modal = Some(Modal::Add(form));
                        }
                    },
                    Some(ModalResult::Cancel) => self.modal = None,
                    None => self.modal = Some(Modal::Add(form)),
                }
            }
            Modal::Edit { id, mut form } => {
                let mut action: Option<ModalResult> = None;
                let resp = egui::Modal::new(Id::unique("luma-edit-modal"))
                    .frame(modal_frame())
                    .backdrop_color(rgba(3, 5, 11, 190))
                    .show(ctx, |ui| {
                        ui.set_width(540.0);
                        modal_header(ui, "修改游戏信息", "封面可在游戏库详情卡片中更换；这里调整名称、路径与启动参数");
                        if let Some(err) = &form.error {
                            modal_error(ui, err);
                        }
                        form_row(ui, "显示名称", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.name)
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        form_row(ui, "游戏程序", |ui| {
                            let field_w = (ui.available_width() - 92.0).max(120.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut form.path)
                                        .desired_width(field_w)
                                        .margin(Margin::symmetric(10, 8)),
                                );
                                if ghost_button(ui, "浏览…").clicked() {
                                    if let Some(p) = pick_game_file() {
                                        form.path = p.to_string_lossy().to_string();
                                        form.error = None;
                                    }
                                }
                            });
                        });
                        form_row(ui, "启动参数（可选）", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.args)
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        form_row(ui, "工作目录（可选）", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut form.working_dir)
                                    .hint_text("留空则使用游戏所在目录")
                                    .desired_width(f32::INFINITY)
                                    .margin(Margin::symmetric(10, 8)),
                            );
                        });
                        ui.add_space(2.0);
                        ui.checkbox(
                            &mut form.auto_capture,
                            RichText::new("启动后自动切换到游戏窗口画面").size(12.5).color(C_TEXT),
                        );
                        ui.add_space(14.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if primary_button(ui, "保存修改").clicked() {
                                action = Some(ModalResult::Save);
                            }
                            if ghost_button(ui, "取消").clicked() {
                                action = Some(ModalResult::Cancel);
                            }
                        });
                    });
                if resp.should_close() && action.is_none() {
                    action = Some(ModalResult::Cancel);
                }
                match action {
                    Some(ModalResult::Save) => match self.save_edit(&id, &form) {
                        Ok(()) => self.modal = None,
                        Err(e) => {
                            form.error = Some(e);
                            self.modal = Some(Modal::Edit { id, form });
                        }
                    },
                    Some(ModalResult::Cancel) => self.modal = None,
                    None => self.modal = Some(Modal::Edit { id, form }),
                }
            }
            Modal::Delete { id, name } => {
                let mut action: Option<ModalResult> = None;
                let resp = egui::Modal::new(Id::unique("luma-delete-modal"))
                    .frame(modal_frame())
                    .backdrop_color(rgba(3, 5, 11, 190))
                    .show(ctx, |ui| {
                        ui.set_width(430.0);
                        modal_header(ui, "移除游戏", "只会从游戏库移除条目和封面缓存文件，不会删除磁盘上的游戏本体。");
                        Frame::NONE
                            .fill(C_INPUT)
                            .stroke(Stroke::new(1.0, C_LINE_SOFT))
                            .corner_radius(rounded(12))
                            .inner_margin(Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(
                                    RichText::new(format!("确定要移除「{name}」吗？"))
                                        .size(14.0)
                                        .color(C_TEXT),
                                );
                            });
                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            if danger_button(ui, "确认移除").clicked() {
                                action = Some(ModalResult::Save);
                            }
                            if ghost_button(ui, "取消").clicked() {
                                action = Some(ModalResult::Cancel);
                            }
                        });
                    });
                if resp.should_close() && action.is_none() {
                    action = Some(ModalResult::Cancel);
                }
                match action {
                    Some(ModalResult::Save) => {
                        match self.state.remove_game(&id) {
                            Ok(()) => {
                                if self.selected_game.as_deref() == Some(id.as_str()) {
                                    self.selected_game = None;
                                }
                                self.textures.clear();
                                self.toast(format!("已从游戏库移除「{name}」"), ToastKind::Info);
                            }
                            Err(e) => self.toast(format!("移除失败：{e}"), ToastKind::Error),
                        }
                        self.modal = None;
                    }
                    Some(ModalResult::Cancel) => self.modal = None,
                    None => self.modal = Some(Modal::Delete { id, name }),
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Overlays: toast & drop hint
    // ------------------------------------------------------------------

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.toast else { return };
        if t.at.elapsed() > Duration::from_millis(3400) {
            self.toast = None;
            return;
        }
        let (bg, border) = match t.kind {
            ToastKind::Success => (Color32::from_rgb(11, 30, 27), rgba(62, 230, 168, 150)),
            ToastKind::Error => (Color32::from_rgb(36, 15, 24), rgba(255, 91, 118, 170)),
            ToastKind::Info => (Color32::from_rgb(18, 22, 40), rgba(150, 132, 255, 140)),
        };
        egui::Area::new(Id::unique("luma-toast"))
            .order(egui::Order::Tooltip)
            .anchor(Align2::CENTER_BOTTOM, egui::vec2(0.0, -22.0))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(bg)
                    .stroke(Stroke::new(1.0, border))
                    .corner_radius(rounded(12))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&t.text).size(13.0).color(C_TEXT));
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(120));
    }

    fn show_drop_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let screen = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::unique("luma-drop-veil")));
        painter.rect_filled(screen, 0.0, rgba(5, 7, 16, 210));
        let card = Rect::from_center_size(screen.center(), egui::vec2(460.0, 190.0));
        painter.rect_filled(card, rounded(22), rgba(24, 28, 52, 240));
        painter.rect_stroke(
            card,
            rounded(22),
            Stroke::new(1.5, rgba(164, 148, 255, 200)),
            StrokeKind::Inside,
        );
        let editing = matches!(self.modal, Some(Modal::Edit { .. }));
        painter.text(
            pos(card.center().x, card.center().y - 24.0),
            Align2::CENTER_CENTER,
            "释放文件以添加到游戏库",
            FontId::proportional(21.0),
            C_TEXT,
        );
        painter.text(
            pos(card.center().x, card.center().y + 14.0),
            Align2::CENTER_CENTER,
            if editing {
                "拖入图片可直接设为当前游戏封面"
            } else {
                "支持 .exe / .lnk / .bat / .cmd / .url"
            },
            FontId::proportional(13.0),
            C_MUTED,
        );
    }
}

impl eframe::App for LauncherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.ui_root(ui);
    }
}

// ============================================================================
// Public entry point
// ============================================================================

pub fn run(state: Arc<AppState>, port: u16) -> Result<(), String> {
    let app_state = state.clone();
    // Developer aid for automated UI screenshots: print the pairing code so a test client
    // can connect while the screenshot is being captured.
    if std::env::var_os("LUMAPLAY_UI_SHOT").is_some() {
        println!("Pairing code: {}", state.pairing_code.read());
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1240.0, 820.0])
        .with_min_inner_size([1000.0, 680.0])
        .with_title(format!("{APP_NAME} · 局域网串流游戏启动器"));
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(LauncherApp::new(cc, app_state, port)))),
    )
    .map_err(|e| format!("{e}"))
}

/// Embedded 256×256 app icon shared by the taskbar / window icon and sidebar brand mark.
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

fn decode_app_icon() -> Option<image::RgbaImage> {
    Some(image::load_from_memory(APP_ICON_PNG).ok()?.to_rgba8())
}

fn load_logo_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let img = decode_app_icon()?;
    let (width, height) = img.dimensions();
    let image = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], img.as_raw());
    Some(ctx.load_texture("luma-logo", image, TextureOptions::LINEAR))
}

fn load_app_icon() -> Option<egui::IconData> {
    let img = decode_app_icon()?;
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

// ============================================================================
// Theme & fonts
// ============================================================================

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        ("deng", "C:\\Windows\\Fonts\\Deng.ttf"),
        ("msyh", "C:\\Windows\\Fonts\\msyh.ttc"),
    ];
    for (name, path) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push(name.to_owned());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn install_visuals(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut v = egui::Visuals::dark();
    v.panel_fill = C_BG;
    v.window_fill = C_CARD;
    v.extreme_bg_color = C_INPUT;
    v.faint_bg_color = C_CARD_2;
    v.override_text_color = Some(C_TEXT);
    v.window_stroke = Stroke::new(1.0, C_LINE);
    v.window_corner_radius = rounded(18);
    v.selection.bg_fill = rgba(124, 92, 255, 130);
    v.selection.stroke = Stroke::new(1.0, C_ACCENT_LIGHT);
    v.hyperlink_color = C_CYAN;

    v.widgets.noninteractive.bg_fill = C_CARD;
    v.widgets.noninteractive.weak_bg_fill = C_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, C_LINE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, C_TEXT);
    v.widgets.noninteractive.corner_radius = rounded(8);

    v.widgets.inactive.bg_fill = Color32::from_rgb(28, 34, 58);
    v.widgets.inactive.weak_bg_fill = C_CARD_2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, C_LINE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, C_TEXT);
    v.widgets.inactive.corner_radius = rounded(9);

    v.widgets.hovered.bg_fill = Color32::from_rgb(38, 46, 78);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(34, 41, 70);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(92, 104, 156));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.hovered.corner_radius = rounded(9);

    v.widgets.active.bg_fill = Color32::from_rgb(46, 54, 92);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(44, 52, 88);
    v.widgets.active.bg_stroke = Stroke::new(1.0, C_ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.active.corner_radius = rounded(9);

    v.widgets.open.bg_fill = C_CARD_2;
    v.widgets.open.weak_bg_fill = C_CARD_2;
    v.widgets.open.bg_stroke = Stroke::new(1.0, C_LINE);
    v.widgets.open.fg_stroke = Stroke::new(1.0, C_TEXT);
    v.widgets.open.corner_radius = rounded(9);

    ctx.set_visuals(v);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 7.0);
        style.spacing.interact_size.y = 32.0;
        style.spacing.combo_width = 180.0;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = false;
    });
}

// ============================================================================
// Shared widgets & painting helpers
// ============================================================================

fn primary_button(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.5).strong().color(Color32::WHITE))
            .fill(C_ACCENT)
            .stroke(Stroke::NONE)
            .corner_radius(rounded(10))
            .min_size(egui::vec2(0.0, 36.0)),
    )
}

fn ghost_button(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.0).color(C_TEXT))
            .fill(C_CARD_2)
            .stroke(Stroke::new(1.0, C_LINE))
            .corner_radius(rounded(10))
            .min_size(egui::vec2(0.0, 36.0)),
    )
}

fn danger_button(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.5).strong().color(Color32::from_rgb(255, 170, 186)))
            .fill(rgba(255, 91, 118, 26))
            .stroke(Stroke::new(1.0, rgba(255, 91, 118, 120)))
            .corner_radius(rounded(10))
            .min_size(egui::vec2(0.0, 36.0)),
    )
}

fn small_button(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).color(C_TEXT))
            .fill(rgba(255, 255, 255, 12))
            .stroke(Stroke::new(1.0, C_LINE_SOFT))
            .corner_radius(rounded(8))
            .min_size(egui::vec2(0.0, 26.0)),
    )
}

fn small_danger_button(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).color(Color32::from_rgb(255, 150, 168)))
            .fill(rgba(255, 91, 118, 14))
            .stroke(Stroke::new(1.0, rgba(255, 91, 118, 70)))
            .corner_radius(rounded(8))
            .min_size(egui::vec2(0.0, 26.0)),
    )
}

fn pill(ui: &mut Ui, label: impl Into<String>, fg: Color32, bg: Color32) {
    Frame::NONE
        .fill(bg)
        .corner_radius(rounded(20))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(label.into()).size(11.0).color(fg));
        });
}

fn filter_chip(ui: &mut Ui, selected: bool, label: &str, count: usize) -> Response {
    let fg = if selected { Color32::WHITE } else { C_MUTED };
    let fill = if selected { C_ACCENT } else { rgba(255, 255, 255, 8) };
    let stroke = if selected {
        Stroke::NONE
    } else {
        Stroke::new(1.0, C_LINE_SOFT)
    };
    ui.add(
        egui::Button::new(RichText::new(format!("{label} {count}")).size(11.5).color(fg))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(rounded(8))
            .min_size(egui::vec2(0.0, 28.0)),
    )
}

fn toggle_switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(42.0, 23.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on);
    let bg = if *on {
        C_ACCENT
    } else {
        Color32::from_rgb(46, 53, 80)
    };
    ui.painter().rect_filled(rect, rounded(12), bg);
    let r = 8.5;
    let start = rect.left() + r + 3.0;
    let end = rect.right() - r - 3.0;
    let cx = start + (end - start) * t;
    ui.painter().circle_filled(pos(cx, rect.center().y), r, Color32::WHITE);
    resp
}

fn page_header(ui: &mut Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(25.0).strong().color(C_TEXT));
            ui.label(RichText::new(subtitle).size(12.0).color(C_MUTED));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| right(ui));
    });
    ui.add_space(14.0);
}

fn section_title(ui: &mut Ui, title: &str, subtitle: Option<&str>) {
    ui.label(RichText::new(title).size(16.0).strong().color(C_TEXT));
    if let Some(s) = subtitle {
        ui.label(RichText::new(s).size(11.5).color(C_MUTED));
    }
    ui.add_space(8.0);
}

fn card_box<R>(ui: &mut Ui, outer_width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::NONE
        .fill(C_CARD)
        .stroke(Stroke::new(1.0, C_LINE))
        .corner_radius(rounded(18))
        .inner_margin(Margin::same(20))
        .show(ui, |ui| {
            ui.set_min_width((outer_width - 42.0).max(120.0));
            add(ui)
        })
        .inner
}

fn nav_item(ui: &mut Ui, selected: bool, label: &str, icon: NavIcon, trailing: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, rounded(11), rgba(124, 92, 255, 44));
        p.rect_stroke(rect, rounded(11), Stroke::new(1.0, rgba(140, 116, 255, 110)), StrokeKind::Inside);
        let bar = Rect::from_min_size(pos(rect.left(), rect.top() + 9.0), egui::vec2(3.0, rect.height() - 18.0));
        p.rect_filled(bar, rounded(2), C_ACCENT_LIGHT);
    } else if resp.hovered() {
        p.rect_filled(rect, rounded(11), rgba(255, 255, 255, 10));
    }
    let fg = if selected {
        C_TEXT
    } else if resp.hovered() {
        C_TEXT
    } else {
        C_MUTED
    };
    let icon_color = if selected { C_ACCENT_LIGHT } else { fg };
    draw_nav_icon(p, pos(rect.left() + 22.0, rect.center().y), icon, icon_color);
    p.text(
        pos(rect.left() + 42.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        fg,
    );
    if !trailing.is_empty() {
        p.text(
            pos(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            trailing,
            FontId::monospace(11.0),
            if selected { C_ACCENT_LIGHT } else { C_MUTED_2 },
        );
    }
    resp
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn stat_tile(ui: &mut Ui, width: f32, label: &str, value: &str, color: Color32) {
    Frame::NONE
        .fill(C_INPUT)
        .stroke(Stroke::new(1.0, C_LINE_SOFT))
        .corner_radius(rounded(11))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width((width - 26.0).max(10.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(label).size(10.5).color(C_MUTED));
            ui.label(RichText::new(value).size(17.0).monospace().color(color));
        });
}

fn target_row(ui: &mut Ui, active: bool, title: &str, sub: &str, _tag: &str) -> Response {
    let w = ui.available_width();
    let h = if sub.is_empty() { 34.0 } else { 42.0 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), Sense::click());
    let p = ui.painter();
    let bg = if active {
        rgba(124, 92, 255, 42)
    } else if resp.hovered() {
        rgba(255, 255, 255, 12)
    } else {
        rgba(255, 255, 255, 5)
    };
    let stroke = if active {
        Stroke::new(1.0, rgba(164, 140, 255, 170))
    } else {
        Stroke::new(1.0, rgba(255, 255, 255, 14))
    };
    p.rect_filled(rect, rounded(10), bg);
    p.rect_stroke(rect, rounded(10), stroke, StrokeKind::Inside);
    let cx = rect.left() + 16.0;
    let cy = rect.center().y;
    p.circle_stroke(
        pos(cx, cy),
        6.0,
        Stroke::new(1.5, if active { C_ACCENT_LIGHT } else { C_MUTED_2 }),
    );
    if active {
        p.circle_filled(pos(cx, cy), 3.2, C_ACCENT_LIGHT);
    }
    let text_left = cx + 16.0;
    let clipped = p.with_clip_rect(rect.shrink(2.0));
    let title_y = if sub.is_empty() {
        cy
    } else {
        rect.top() + 14.0
    };
    clipped.text(
        pos(text_left, title_y),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(12.5),
        C_TEXT,
    );
    if !sub.is_empty() {
        clipped.text(
            pos(text_left, rect.top() + 29.0),
            Align2::LEFT_CENTER,
            sub,
            FontId::proportional(10.5),
            C_MUTED,
        );
    }
    resp
}

fn settings_label_row(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.5).color(C_TEXT));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(value).size(12.0).monospace().color(C_ACCENT_LIGHT));
        });
    });
}

fn quick_pick_row(ui: &mut Ui, hint: &str, options: &[(&str, u32)], current: u32, mut set: impl FnMut(u32)) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(hint).size(11.0).color(C_MUTED_2));
        for (label, value) in options {
            let active = current == *value;
            let btn = egui::Button::new(
                RichText::new(*label)
                    .size(11.0)
                    .color(if active { Color32::WHITE } else { C_MUTED }),
            )
            .fill(if active { rgba(124, 92, 255, 110) } else { rgba(255, 255, 255, 10) })
            .stroke(Stroke::new(1.0, if active { C_ACCENT } else { C_LINE_SOFT }))
            .corner_radius(rounded(7))
            .min_size(egui::vec2(0.0, 24.0));
            if ui.add(btn).clicked() {
                set(*value);
            }
        }
    });
}

fn form_row(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.label(RichText::new(label).size(12.0).color(C_MUTED));
    ui.add_space(2.0);
    add(ui);
    ui.add_space(9.0);
}

fn modal_frame() -> Frame {
    Frame::NONE
        .fill(Color32::from_rgb(16, 20, 36))
        .stroke(Stroke::new(1.0, Color32::from_rgb(58, 66, 106)))
        .corner_radius(rounded(20))
        .inner_margin(Margin::same(24))
}

fn modal_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).size(20.0).strong().color(C_TEXT));
    ui.add_space(2.0);
    ui.add(egui::Label::new(RichText::new(subtitle).size(12.0).color(C_MUTED)).wrap());
    ui.add_space(14.0);
}

fn modal_error(ui: &mut Ui, message: &str) {
    Frame::NONE
        .fill(rgba(255, 91, 118, 20))
        .stroke(Stroke::new(1.0, rgba(255, 91, 118, 110)))
        .corner_radius(rounded(10))
        .inner_margin(Margin::symmetric(11, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(message).size(12.0).color(Color32::from_rgb(255, 170, 186))).wrap());
        });
    ui.add_space(10.0);
}

fn pick_game_file() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("选择游戏程序")
        .add_filter("游戏程序", &["exe", "lnk", "url", "bat", "cmd", "com"])
        .add_filter("所有文件", &["*"])
        .pick_file()
}

fn is_image_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif")
    )
}

// ============================================================================
// Icons & cover art
// ============================================================================

fn draw_logo(painter: &egui::Painter, rect: Rect) {
    let r = rounded((rect.width() * 0.28) as u8);
    painter.rect_filled(rect, r, Color32::from_rgb(20, 18, 48));
    painter.rect_stroke(
        rect,
        r,
        Stroke::new(1.0, rgba(150, 130, 255, 130)),
        StrokeKind::Inside,
    );
    draw_play_triangle(painter, pos(rect.center().x + 1.5, rect.center().y), rect.width() * 0.44, C_ACCENT_LIGHT);
    let s = rect.width();
    painter.line_segment(
        [
            pos(rect.left() + s * 0.20, rect.top() + s * 0.34),
            pos(rect.left() + s * 0.28, rect.top() + s * 0.20),
        ],
        Stroke::new(2.0, C_CYAN),
    );
}

fn draw_play_triangle(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let h = size * 0.5;
    let pts = vec![
        pos(center.x - h * 0.62, center.y - h),
        pos(center.x - h * 0.62, center.y + h),
        pos(center.x + h * 0.86, center.y),
    ];
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

fn draw_nav_icon(painter: &egui::Painter, c: Pos2, icon: NavIcon, color: Color32) {
    let s = Stroke::new(1.7, color);
    match icon {
        NavIcon::Library => {
            for (dx, dy) in [(-6.0, -6.0), (2.0, -6.0), (-6.0, 2.0), (2.0, 2.0)] {
                let r = Rect::from_min_size(pos(c.x + dx, c.y + dy), egui::vec2(5.0, 5.0));
                painter.rect_stroke(r, rounded(1), s, StrokeKind::Inside);
            }
        }
        NavIcon::Stream => {
            let m = Rect::from_min_size(pos(c.x - 8.0, c.y - 7.0), egui::vec2(16.0, 11.0));
            painter.rect_stroke(m, rounded(2), s, StrokeKind::Inside);
            painter.line_segment([pos(c.x - 3.0, c.y + 7.0), pos(c.x + 3.0, c.y + 7.0)], s);
            painter.line_segment([pos(c.x, c.y + 4.0), pos(c.x, c.y + 7.0)], s);
            draw_play_triangle(painter, pos(c.x + 0.5, c.y - 1.5), 4.6, color);
        }
        NavIcon::History => {
            // Small pulse line inside a rounded square: represents connection activity history.
            let r = Rect::from_min_size(pos(c.x - 8.0, c.y - 8.0), egui::vec2(16.0, 16.0));
            painter.rect_stroke(r, rounded(3), s, StrokeKind::Inside);
            let pts = vec![
                pos(c.x - 5.5, c.y + 1.0),
                pos(c.x - 2.4, c.y + 1.0),
                pos(c.x - 1.0, c.y - 3.2),
                pos(c.x + 1.2, c.y + 3.8),
                pos(c.x + 2.8, c.y + 1.0),
                pos(c.x + 5.5, c.y + 1.0),
            ];
            for pair in pts.windows(2) {
                painter.line_segment([pair[0], pair[1]], Stroke::new(1.6, color));
            }
        }
        NavIcon::Settings => {
            for (i, dy) in [-6.0f32, 0.0, 6.0].iter().enumerate() {
                painter.line_segment([pos(c.x - 8.0, c.y + dy), pos(c.x + 8.0, c.y + dy)], s);
                let kx = match i {
                    0 => -3.0,
                    1 => 3.0,
                    _ => -1.0,
                };
                painter.circle_filled(pos(c.x + kx, c.y + dy), 2.2, color);
            }
        }
    }
}

fn name_hash(name: &str) -> usize {
    let mut h: u32 = 2166136261;
    for b in name.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    h as usize
}

fn palette_for(name: &str) -> (Color32, Color32) {
    const PALETTES: [(Color32, Color32); 6] = [
        (Color32::from_rgb(48, 34, 108), Color32::from_rgb(156, 128, 255)),
        (Color32::from_rgb(16, 70, 94), Color32::from_rgb(64, 218, 222)),
        (Color32::from_rgb(84, 32, 88), Color32::from_rgb(235, 120, 188)),
        (Color32::from_rgb(22, 52, 114), Color32::from_rgb(96, 156, 255)),
        (Color32::from_rgb(92, 48, 36), Color32::from_rgb(255, 156, 96)),
        (Color32::from_rgb(24, 78, 62), Color32::from_rgb(78, 220, 164)),
    ];
    PALETTES[name_hash(name) % PALETTES.len()]
}

/// Paints a cover into `rect` (which must already be allocated inside `ui`'s layout).
fn paint_cover_at(ui: &mut Ui, rect: Rect, game: &GameEntry, tex_id: Option<egui::TextureId>, radius: u8) {
    let kind = match game.cover.as_deref() {
        Some(f) if f.starts_with("icon_") => 1,
        Some(_) => 2,
        None => 0,
    };
    let (base, accent) = palette_for(&game.name);

    if kind == 2 {
        if let Some(id) = tex_id {
            ui.put(
                rect,
                egui::Image::new(egui::load::SizedTexture::new(id, rect.size()))
                    .fit_to_exact_size(rect.size())
                    .corner_radius(rounded(radius)),
            );
        } else {
            paint_generated_cover(&ui.painter().clone(), rect, game, base, accent, radius);
        }
    } else if kind == 1 {
        let p = ui.painter().clone();
        p.rect_filled(rect, rounded(radius), base);
        let r1 = rect.height() * 0.28;
        let c1 = pos(
            rect.right() - r1 - 12.0,
            rect.top() + r1 + 8.0,
        );
        p.circle_filled(c1, r1, rgba(accent.r(), accent.g(), accent.b(), 70));
        let r2 = r1 * 0.85;
        let c2 = pos(rect.left() + r2 + 10.0, rect.bottom() - r2 - 8.0);
        p.circle_filled(c2, r2, rgba(accent.r(), accent.g(), accent.b(), 40));
        if let Some(id) = tex_id {
            let s = (rect.height() * 0.56).min(rect.width() * 0.42);
            let irect = Rect::from_center_size(rect.center(), egui::vec2(s, s));
            ui.put(
                irect,
                egui::Image::new(egui::load::SizedTexture::new(id, egui::vec2(s, s)))
                    .fit_to_exact_size(egui::vec2(s, s))
                    .corner_radius(rounded(12)),
            );
        } else {
            paint_initial(&p, rect, game, 0.42);
        }
    } else {
        paint_generated_cover(&ui.painter().clone(), rect, game, base, accent, radius);
    }

    ui.painter().rect_stroke(
        rect,
        rounded(radius),
        Stroke::new(1.0, rgba(255, 255, 255, 34)),
        StrokeKind::Inside,
    );
}

fn paint_generated_cover(
    p: &egui::Painter,
    rect: Rect,
    game: &GameEntry,
    base: Color32,
    accent: Color32,
    radius: u8,
) {
    p.rect_filled(rect, rounded(radius), base);
    let h = rect.height();
    let r_big = h * 0.26;
    // Rings are inset so they stay strictly inside the rounded rectangle.
    let ring_r = r_big * 1.45;
    let c1 = pos(rect.right() - ring_r - 10.0, rect.top() + ring_r + 8.0);
    p.circle_stroke(c1, ring_r, Stroke::new(1.0, rgba(255, 255, 255, 26)));
    p.circle_filled(c1, r_big, rgba(accent.r(), accent.g(), accent.b(), 64));
    let r2 = h * 0.30;
    let c2 = pos(rect.left() + r2 + 8.0, rect.bottom() - r2 - 8.0);
    p.circle_filled(c2, r2, rgba(accent.r(), accent.g(), accent.b(), 34));
    paint_initial(p, rect, game, 0.46);
}

fn paint_initial(p: &egui::Painter, rect: Rect, game: &GameEntry, ratio: f32) {
    let ch = game
        .name
        .chars()
        .find(|c| !c.is_whitespace())
        .unwrap_or('L')
        .to_uppercase()
        .to_string();
    let size = (rect.height() * ratio).clamp(22.0, 96.0);
    p.text(
        pos(rect.center().x, rect.center().y - size * 0.04),
        Align2::CENTER_CENTER,
        ch,
        FontId::proportional(size),
        rgba(255, 255, 255, 232),
    );
}

// ============================================================================
// Formatting helpers
// ============================================================================

fn width_label(width: u32) -> String {
    if width == 0 {
        "原始分辨率".to_string()
    } else {
        format!("{width} px")
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_relative(ts_ms: Option<i64>) -> String {
    let Some(ts) = ts_ms else {
        return "从未".to_string();
    };
    let now = library::now_ms();
    let diff = (now - ts).max(0) / 1000;
    if diff < 60 {
        "刚刚".to_string()
    } else if diff < 3600 {
        format!("{} 分钟前", diff / 60)
    } else if diff < 86400 {
        format!("{} 小时前", diff / 3600)
    } else if diff < 86400 * 30 {
        format!("{} 天前", diff / 86400)
    } else if diff < 86400 * 365 {
        format!("{} 个月前", diff / (86400 * 30))
    } else {
        format!("{} 年前", diff / (86400 * 365))
    }
}

fn format_elapsed(started_ms: i64) -> String {
    let diff = (library::now_ms() - started_ms).max(0) / 1000;
    if diff < 60 {
        format!("{diff} 秒")
    } else if diff < 3600 {
        format!("{} 分钟", diff / 60)
    } else {
        format!("{} 小时 {} 分钟", diff / 3600, (diff % 3600) / 60)
    }
}

fn format_duration_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("{} 小时 {} 分", s / 3600, (s % 3600) / 60)
    }
}

/// Human label for why the running game is paused.
fn pause_reason_label(reason: &str) -> &'static str {
    match reason {
        "client_disconnect" => "客户端断开，已自动暂停",
        "manual" => "已手动暂停",
        _ => "游戏已暂停",
    }
}

/// End reasons that are considered a normal finish (not counted as an abnormal disconnect).
fn is_normal_end_reason(reason: &str) -> bool {
    matches!(
        reason,
        "client_close" | "client_disconnect" | "kicked" | "kick_all" | "host_shutdown" | "server_shutdown"
    )
}

/// Human label + tone colour for a persisted connection `end_reason`.
fn client_end_reason_label(reason: &str) -> (&'static str, Color32) {
    match reason {
        "client_close" | "client_disconnect" => ("浏览器正常关闭", C_MUTED),
        "kicked" => ("主机移出", C_WARN),
        "kick_all" => ("主机断开全部", C_WARN),
        "host_shutdown" | "server_shutdown" => ("主机停止/重启", C_WARN),
        "connection_lost" => ("连接突然丢失", C_DANGER),
        "read_error" => ("读取错误", C_DANGER),
        "write_error" => ("发送失败", C_DANGER),
        "write_timeout" => ("发送阻塞超时", C_DANGER),
        "idle_timeout" => ("心跳超时", C_DANGER),
        "handshake_error" => ("握手发送失败", C_DANGER),
        "handshake_timeout" => ("握手发送超时", C_DANGER),
        _ => ("连接结束", C_MUTED_2),
    }
}

fn format_local_clock(ms: u64) -> String {
    // Keep the GUI lightweight: show HH:MM:SS derived from UTC+8 (the local timezone on
    // the Windows host this app targets), falling back to a raw timestamp if out of range.
    let secs = (ms / 1000) as i64 + 8 * 3600;
    let day = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let _ = day;
    format!("{:02}:{:02}:{:02}", tod / 3600, (tod % 3600) / 60, tod % 60)
}

/// Proleptic Gregorian date from days since 1970-01-01 (Howard Hinnant's civil_from_days).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Full local timestamp `YYYY-MM-DD HH:MM:SS` (UTC+8) for persisted history rows.
fn format_local_datetime(ms: u64) -> String {
    let secs = (ms / 1000) as i64 + 8 * 3600;
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let n = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if n < MIB {
        format!("{:.1} KB", n / KIB)
    } else if n < GIB {
        format!("{:.1} MB", n / MIB)
    } else {
        format!("{:.2} GB", n / GIB)
    }
}

fn truncate_text(text: &str, max: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > max {
        let mut out: String = cleaned.chars().take(max).collect();
        out.push('…');
        out
    } else {
        cleaned
    }
}

/// One-line summary of browser telemetry (used by both live status and history rows).
fn metrics_summary(m: &ClientMetrics) -> String {
    let mut bits: Vec<String> = Vec::new();
    if let Some(rtt) = m.rtt_ms {
        bits.push(format!("RTT {rtt:.0} ms"));
    }
    if let Some(fps) = m.fps {
        if let Some(target) = m.target_fps {
            bits.push(format!("{fps:.0}/{target:.0} fps"));
        } else {
            bits.push(format!("{fps:.0} fps"));
        }
    }
    if let Some(mbps) = m.bitrate_mbps {
        bits.push(format!("{mbps:.1} Mbps"));
    }
    if !m.mode.is_empty() {
        let mode = match m.mode.as_str() {
            "webcodecs" => "WebCodecs",
            "mse" => "MSE",
            other => other,
        };
        bits.push(format!("解码 {mode}"));
    }
    if let Some(q) = m.queue {
        bits.push(format!("队列 {q}"));
    }
    if let Some(auto) = m.auto_bitrate {
        bits.push(format!("自动码率 {}", if auto { "开" } else { "关" }));
    }
    if m.resync == Some(true) {
        bits.push("正在重新同步".to_string());
    }
    bits.join(" · ")
}

/// Human-readable summary of the close observation reported by the browser on its next connect.
fn client_report_summary(rep: &ClientReport) -> String {
    let mut bits: Vec<String> = Vec::new();
    if let Some(code) = rep.code {
        bits.push(format!("关闭码 {code}"));
    }
    if !rep.was_clean {
        bits.push("非正常关闭".to_string());
    }
    if let Some(age) = rep.last_rx_age_ms {
        bits.push(format!("断开前 {} 秒无主机数据", age / 1000));
    }
    match rep.hidden {
        Some(true) => bits.push("页面在后台".to_string()),
        Some(false) => bits.push("页面在前台".to_string()),
        None => {}
    }
    match rep.online {
        Some(false) => bits.push("浏览器离线".to_string()),
        Some(true) => bits.push("浏览器在线".to_string()),
        None => {}
    }
    if let Some(et) = &rep.effective_type {
        if !et.is_empty() {
            bits.push(format!("网络制式 {et}"));
        }
    }
    if let Some(dl) = rep.downlink_mbps {
        bits.push(format!("下行估算 {dl:.1} Mbps"));
    }
    if let Some(rtt) = rep.rtt_ms {
        bits.push(format!("当时 RTT {rtt:.0} ms"));
    }
    if let Some(fps) = rep.fps {
        bits.push(format!("当时 {fps:.0} fps"));
    }
    if let Some(mbps) = rep.bitrate_mbps {
        bits.push(format!("当时 {mbps:.1} Mbps"));
    }
    if let Some(t) = &rep.input_transport {
        if !t.is_empty() {
            bits.push(format!("输入通道 {t}"));
        }
    }
    if !rep.reason.is_empty() {
        bits.push(format!("浏览器原因：{}", truncate_text(&rep.reason, 48)));
    }
    if bits.is_empty() {
        "已上报关闭观察".to_string()
    } else {
        format!("客户端观察：{}", bits.join(" · "))
    }
}

fn short_ua(ua: &str, max: usize) -> String {
    let cleaned = ua.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return "未知浏览器".to_string();
    }
    if cleaned.chars().count() > max {
        let mut s: String = cleaned.chars().take(max).collect();
        s.push('…');
        s
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_datetime_formats_utc8() {
        assert_eq!(format_local_datetime(0), "1970-01-01 08:00:00");
        // 2024-02-29 00:00:00 UTC (leap day) -> 08:00:00 in UTC+8.
        assert_eq!(format_local_datetime(1_709_164_800_000), "2024-02-29 08:00:00");
    }

    #[test]
    fn connection_filter_matches_abnormal_and_reconnect() {
        assert!(ConnFilter::All.matches(true, true));
        assert!(ConnFilter::Abnormal.matches(true, false));
        assert!(!ConnFilter::Abnormal.matches(false, true));
        assert!(ConnFilter::Reconnected.matches(false, true));
        assert!(ConnFilter::Reconnected.matches(true, true));
        assert!(ConnFilter::Normal.matches(false, false));
        assert!(!ConnFilter::Normal.matches(false, true));
        assert!(!ConnFilter::Normal.matches(true, false));
    }

    #[test]
    fn end_reason_normal_classification() {
        for r in ["client_close", "kicked", "kick_all", "host_shutdown", "server_shutdown"] {
            assert!(is_normal_end_reason(r), "{r} should be normal");
        }
        for r in ["idle_timeout", "write_timeout", "connection_lost", "read_error", "handshake_error"] {
            assert!(!is_normal_end_reason(r), "{r} should be abnormal");
        }
    }

    #[test]
    fn pause_reason_labels_are_readable() {
        assert_eq!(pause_reason_label("client_disconnect"), "客户端断开，已自动暂停");
        assert_eq!(pause_reason_label("manual"), "已手动暂停");
        assert_eq!(pause_reason_label(""), "游戏已暂停");
    }

    #[test]
    fn client_report_and_metrics_summary_are_readable() {
        let rep = ClientReport {
            code: Some(1006),
            reason: "e2e simulated drop".to_string(),
            was_clean: false,
            last_rx_age_ms: Some(7300),
            hidden: Some(false),
            online: Some(true),
            effective_type: Some("4g".to_string()),
            ..Default::default()
        };
        let text = client_report_summary(&rep);
        assert!(text.contains("关闭码 1006"));
        assert!(text.contains("非正常关闭"));
        assert!(text.contains("断开前 7 秒无主机数据"));
        assert!(text.contains("网络制式 4g"));
        let m = ClientMetrics {
            rtt_ms: Some(12.5),
            fps: Some(60.0),
            target_fps: Some(60.0),
            bitrate_mbps: Some(9.5),
            queue: Some(0),
            mode: "webcodecs".to_string(),
            auto_bitrate: Some(true),
            ..Default::default()
        };
        let line = metrics_summary(&m);
        assert!(line.contains("RTT 12 ms"));
        assert!(line.contains("60/60 fps"));
        assert!(line.contains("解码 WebCodecs"));
        assert!(line.contains("自动码率 开"));
    }
}