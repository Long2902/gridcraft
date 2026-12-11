//! WASM-safe auto-updater state, service contract, top notification banner, and settings controls.
//!
//! All native network, download, checksum verification and installer spawning live in the desktop
//! binary (`apps/gridcraft/src/updater.rs`) and are injected through [`crate::Services::updater`].
//! When `Services::updater` is `None` (web builds, embedders, default test harnesses), neither the
//! banner nor the update controls are shown.

use std::sync::mpsc::{Receiver, TryRecvError};

use egui::{Color32, Sense, Stroke, StrokeKind, Ui, vec2};

use crate::SheetApp;
use crate::icons::{self, Icon};
use crate::theme::{self, Tokens};
use crate::widgets;

/// How a downloaded release asset is installed on the host platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    WindowsMsi,
    WindowsPortable,
    MacosDmg,
    LinuxAppImage,
    Manual,
}

/// Metadata describing an available update release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub release_notes: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub checksums_url: Option<String>,
    /// Verified lowercase hex SHA-256 digest captured during download and re-verified right before install.
    pub expected_sha256: Option<String>,
    pub asset_size: Option<u64>,
    pub install_kind: InstallKind,
}

/// Asynchronous events emitted by the platform updater worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEvent {
    UpToDate { current_version: String },
    Available(UpdateInfo),
    DownloadProgress { downloaded: u64, total: Option<u64> },
    ReadyToInstall { info: UpdateInfo, file_path: String },
    Installing,
    Error(String),
}

pub type CheckFn = Box<dyn Fn(egui::Context) -> Receiver<UpdateEvent>>;
pub type DownloadFn = Box<dyn Fn(UpdateInfo, egui::Context) -> Receiver<UpdateEvent>>;
pub type InstallFn = Box<dyn Fn(&UpdateInfo, &str) -> Result<(), String>>;

/// Platform-provided update check, download, and install hooks.
pub struct UpdaterService {
    pub current_version: String,
    pub check: CheckFn,
    pub download: DownloadFn,
    pub install: InstallFn,
}

/// Current state of the updater UI state machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Downloading {
        info: UpdateInfo,
        downloaded: u64,
        total: Option<u64>,
    },
    ReadyToInstall {
        info: UpdateInfo,
        file_path: String,
    },
    Installing,
    Error(String),
}

/// Per-window auto-updater UI state (never serialized).
#[derive(Default)]
pub struct UpdateUi {
    pub status: UpdateStatus,
    pub dismissed_version: Option<String>,
    pub silent: bool,
    pub confirm_unsaved_install: bool,
    rx: Option<Receiver<UpdateEvent>>,
    startup_pending: bool,
}

impl UpdateUi {
    /// Schedules a silent update check on the first frame once an [`egui::Context`] is available.
    pub fn trigger_startup_check(&mut self) {
        self.startup_pending = true;
        self.silent = true;
    }

    /// Starts an update check via `service`.
    pub fn start_check(&mut self, ctx: &egui::Context, service: &UpdaterService, silent: bool) {
        if matches!(self.status, UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing) {
            return;
        }
        self.startup_pending = false;
        self.silent = silent;
        self.confirm_unsaved_install = false;
        self.status = UpdateStatus::Checking;
        self.rx = Some((service.check)(ctx.clone()));
        ctx.request_repaint();
    }

    /// Starts downloading `info` via `service`.
    pub fn start_download(&mut self, ctx: &egui::Context, service: &UpdaterService, info: UpdateInfo) {
        if matches!(self.status, UpdateStatus::Downloading { .. } | UpdateStatus::Installing) {
            return;
        }
        self.startup_pending = false;
        self.silent = false;
        self.dismissed_version = None;
        self.confirm_unsaved_install = false;
        let total = info.asset_size;
        self.status = UpdateStatus::Downloading { info: info.clone(), downloaded: 0, total };
        self.rx = Some((service.download)(info, ctx.clone()));
        ctx.request_repaint();
    }

    /// Polls pending worker events and kicks off any queued startup check.
    pub fn poll(&mut self, ctx: &egui::Context, service: Option<&UpdaterService>) {
        if self.startup_pending {
            self.startup_pending = false;
            if let Some(svc) = service {
                self.start_check(ctx, svc, true);
            }
        }
        let mut disconnect = false;
        if let Some(rx) = &self.rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => match ev {
                        UpdateEvent::UpToDate { .. } => {
                            self.status = if self.silent { UpdateStatus::Idle } else { UpdateStatus::UpToDate };
                            disconnect = true;
                            break;
                        }
                        UpdateEvent::Available(info) => {
                            if !self.silent {
                                self.dismissed_version = None;
                            }
                            self.status = UpdateStatus::Available(info);
                            disconnect = true;
                            break;
                        }
                        UpdateEvent::DownloadProgress { downloaded, total } => {
                            if let UpdateStatus::Downloading { info, .. } = &self.status {
                                let info = info.clone();
                                let total = total.or(info.asset_size);
                                self.status = UpdateStatus::Downloading { info, downloaded, total };
                            }
                        }
                        UpdateEvent::ReadyToInstall { info, file_path } => {
                            self.dismissed_version = None;
                            self.confirm_unsaved_install = false;
                            self.status = UpdateStatus::ReadyToInstall { info, file_path };
                            disconnect = true;
                            break;
                        }
                        UpdateEvent::Installing => {
                            self.status = UpdateStatus::Installing;
                            disconnect = true;
                            break;
                        }
                        UpdateEvent::Error(msg) => {
                            self.status = if self.silent { UpdateStatus::Idle } else { UpdateStatus::Error(msg) };
                            disconnect = true;
                            break;
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnect = true;
                        if matches!(self.status, UpdateStatus::Checking | UpdateStatus::Downloading { .. }) {
                            self.status =
                                if self.silent { UpdateStatus::Idle } else { UpdateStatus::Error("Update worker stopped unexpectedly.".into()) };
                        }
                        break;
                    }
                }
            }
        }
        if disconnect {
            self.rx = None;
        }
        if self.rx.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.status, UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing)
    }
}

fn install_closes_app(kind: InstallKind) -> bool {
    matches!(kind, InstallKind::WindowsMsi | InstallKind::WindowsPortable | InstallKind::LinuxAppImage)
}

fn has_unsaved_changes(app: &SheetApp) -> bool {
    app.editor.is_some() || app.session.documents().iter().any(|d| d.is_dirty())
}

/// Attempts to launch the downloaded installer, guarding unsaved workbook edits for self-closing
/// installers unless `force` is set.
fn try_install(app: &mut SheetApp, ctx: &egui::Context, info: &UpdateInfo, file_path: &str, force: bool) {
    if install_closes_app(info.install_kind) && has_unsaved_changes(app) && !force {
        app.update_ui.confirm_unsaved_install = true;
        return;
    }
    app.update_ui.confirm_unsaved_install = false;
    let res = app.services.updater.as_ref().map(|svc| (svc.install)(info, file_path));
    match res {
        Some(Ok(())) => match info.install_kind {
            InstallKind::WindowsMsi | InstallKind::WindowsPortable | InstallKind::LinuxAppImage => {
                app.update_ui.status = UpdateStatus::Installing;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            InstallKind::MacosDmg | InstallKind::Manual => {
                app.update_ui.status = UpdateStatus::Idle;
                app.toast = Some(("Update installer opened.".into(), crate::now_ms()));
            }
        },
        Some(Err(e)) => {
            app.update_ui.status = UpdateStatus::Error(e);
        }
        None => {}
    }
}

/// Commits any active cell/control/text-box edit and saves every dirty workbook before installing.
/// Aborts (keeping the confirmation prompt visible) if any commit or save fails or is cancelled.
fn save_all_and_install(app: &mut SheetApp, ctx: &egui::Context, info: &UpdateInfo, file_path: &str) {
    app.close_control_edit();
    if let Err(e) = app.commit_text_box_edit() {
        app.message = Some(("Text Box".into(), crate::clean_error(&e)));
        return;
    }
    if !app.commit_edit(0, 0, false, false) {
        return;
    }
    let orig_active = app.session.active_index();
    let doc_count = app.session.documents().len();
    for i in 0..doc_count {
        if app.session.documents().get(i).is_some_and(|d| d.is_dirty()) {
            app.session.set_active(i);
            if app.session.active().is_some_and(|d| d.path.is_some()) {
                app.run_or_alert("file.save", serde_json::json!({}));
            } else {
                app.open_dialog("saveAs", serde_json::json!({}));
            }
            if app.session.documents().get(i).is_some_and(|d| d.is_dirty()) {
                app.update_ui.confirm_unsaved_install = true;
                return;
            }
        }
    }
    app.session.set_active(orig_active);
    if has_unsaved_changes(app) {
        app.update_ui.confirm_unsaved_install = true;
        return;
    }
    try_install(app, ctx, info, file_path, true);
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

enum BannerAction {
    None,
    Download(UpdateInfo),
    Install { info: UpdateInfo, file_path: String, force: bool },
    SaveAndInstall { info: UpdateInfo, file_path: String },
    CancelUnsaved,
    OpenUrl(String),
    RetryCheck,
    DismissVersion(String),
    ClearError,
}

/// Top update banner independent of [`SheetApp::notice`]; never drawn when `Services::updater` is `None`.
pub fn banner(app: &mut SheetApp, ui: &mut Ui) {
    if app.services.updater.is_none() {
        return;
    }
    let status = app.update_ui.status.clone();
    let confirm_unsaved = app.update_ui.confirm_unsaved_install;
    let visible = match &status {
        UpdateStatus::Available(info) | UpdateStatus::ReadyToInstall { info, .. } => {
            app.update_ui.dismissed_version.as_deref() != Some(info.latest_version.as_str())
        }
        UpdateStatus::Downloading { .. } | UpdateStatus::Installing => true,
        UpdateStatus::Error(_) => !app.update_ui.silent,
        UpdateStatus::Idle | UpdateStatus::Checking | UpdateStatus::UpToDate => false,
    };
    if !visible {
        return;
    }

    let ctx = ui.ctx().clone();
    let t = Tokens::get(&ctx);
    let is_warn = matches!(status, UpdateStatus::Error(_)) || confirm_unsaved;
    let (bg, border) = if is_warn { (t.notice_warn_bg, t.notice_warn_border) } else { (t.notice_info_bg, t.notice_info_border) };
    let mut action = BannerAction::None;

    egui::Panel::top("duylong_update_banner").frame(egui::Frame::NONE.fill(bg).inner_margin(egui::Margin::symmetric(12, 4))).show(ui, |ui| {
        let bar = ui.max_rect();
        ui.painter().rect_stroke(bar, 0.0, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.horizontal_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            icons::paint(ui.painter(), r, Icon::Info, border);
            ui.add_space(6.0);
            match &status {
                UpdateStatus::Available(info) => {
                    ui.label(
                        egui::RichText::new(format!("DuyLong Excel v{} is available (current: v{}).", info.latest_version, info.current_version))
                            .font(theme::ui_font(12.5))
                            .color(t.text),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, t.text_dim, "Dismiss", vec2(20.0, 20.0)).clicked() {
                            action = BannerAction::DismissVersion(info.latest_version.clone());
                        }
                        if !info.release_url.is_empty() && ui.button("Release Notes").clicked() {
                            action = BannerAction::OpenUrl(info.release_url.clone());
                        }
                        if info.asset_url.is_some() && info.install_kind != InstallKind::Manual {
                            if ui.add(egui::Button::new(egui::RichText::new("Download & Update").color(Color32::WHITE)).fill(t.accent)).clicked() {
                                action = BannerAction::Download(info.clone());
                            }
                        } else if !info.release_url.is_empty() && ui.button("Open Release Page").clicked() {
                            action = BannerAction::OpenUrl(info.release_url.clone());
                        }
                    });
                }
                UpdateStatus::Downloading { info, downloaded, total } => {
                    let detail = match total.filter(|&tot| tot > 0) {
                        Some(tot) => {
                            let pct = ((*downloaded as f64 / tot as f64) * 100.0).clamp(0.0, 100.0);
                            format!(
                                "Downloading DuyLong Excel v{}… {:.0}% ({} / {})",
                                info.latest_version,
                                pct,
                                format_bytes(*downloaded),
                                format_bytes(tot)
                            )
                        }
                        None => format!("Downloading DuyLong Excel v{}… {}", info.latest_version, format_bytes(*downloaded)),
                    };
                    ui.label(egui::RichText::new(detail).font(theme::ui_font(12.5)).color(t.text));
                    if let Some(tot) = total.filter(|&tot| tot > 0) {
                        let frac = (*downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                        ui.add(egui::ProgressBar::new(frac).desired_width(140.0));
                    }
                }
                UpdateStatus::ReadyToInstall { info, file_path } => {
                    if confirm_unsaved {
                        ui.label(
                            egui::RichText::new("You have unsaved workbook changes. Save before installing the update?")
                                .font(theme::ui_font(12.5))
                                .color(t.text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                action = BannerAction::CancelUnsaved;
                            }
                            if ui.button("Discard & Update").clicked() {
                                action = BannerAction::Install { info: info.clone(), file_path: file_path.clone(), force: true };
                            }
                            if ui.add(egui::Button::new(egui::RichText::new("Save & Update").color(Color32::WHITE)).fill(t.accent)).clicked() {
                                action = BannerAction::SaveAndInstall { info: info.clone(), file_path: file_path.clone() };
                            }
                        });
                    } else {
                        ui.label(
                            egui::RichText::new(format!("DuyLong Excel v{} is downloaded and ready to install.", info.latest_version))
                                .font(theme::ui_font(12.5))
                                .color(t.text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if widgets::icon_button(ui, Icon::Close, t.text_dim, "Dismiss", vec2(20.0, 20.0)).clicked() {
                                action = BannerAction::DismissVersion(info.latest_version.clone());
                            }
                            let btn_label = match info.install_kind {
                                InstallKind::MacosDmg | InstallKind::Manual => "Open Installer",
                                _ => "Install & Restart",
                            };
                            if ui.add(egui::Button::new(egui::RichText::new(btn_label).color(Color32::WHITE)).fill(t.accent)).clicked() {
                                action = BannerAction::Install { info: info.clone(), file_path: file_path.clone(), force: false };
                            }
                        });
                    }
                }
                UpdateStatus::Installing => {
                    ui.label(egui::RichText::new("Installing update and restarting…").font(theme::ui_font(12.5)).color(t.text));
                }
                UpdateStatus::Error(msg) => {
                    ui.label(egui::RichText::new(format!("Update failed: {msg}")).font(theme::ui_font(12.5)).color(t.text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, t.text_dim, "Dismiss", vec2(20.0, 20.0)).clicked() {
                            action = BannerAction::ClearError;
                        }
                        if ui.button("Retry").clicked() {
                            action = BannerAction::RetryCheck;
                        }
                    });
                }
                UpdateStatus::Idle | UpdateStatus::Checking | UpdateStatus::UpToDate => {}
            }
        });
    });

    apply_action(app, &ctx, action);
}

/// Update controls rendered inside Help ▸ About and File ▸ Info; no-op when `Services::updater` is `None`.
pub fn controls_ui(app: &mut SheetApp, ui: &mut Ui) {
    let Some(current_version) = app.services.updater.as_ref().map(|svc| svc.current_version.clone()) else {
        return;
    };
    let ctx = ui.ctx().clone();
    let t = Tokens::get(&ctx);
    let status = app.update_ui.status.clone();
    let busy = app.update_ui.is_busy();
    let confirm_unsaved = app.update_ui.confirm_unsaved_install;
    let mut action = BannerAction::None;

    ui.horizontal(|ui| {
        if ui.add_enabled(!busy, egui::Button::new("Check for Updates")).clicked() {
            action = BannerAction::RetryCheck;
        }
        ui.checkbox(&mut app.ui.auto_check_updates, "Automatically check for updates on startup");
    });

    match &status {
        UpdateStatus::Idle => {}
        UpdateStatus::Checking => {
            ui.label(egui::RichText::new("Checking for updates…").small().color(t.text_dim));
        }
        UpdateStatus::UpToDate => {
            ui.label(egui::RichText::new(format!("DuyLong Excel v{current_version} is up to date.")).small().color(t.text_dim));
        }
        UpdateStatus::Available(info) => {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("Version v{} is available.", info.latest_version)).strong());
                if info.asset_url.is_some() && info.install_kind != InstallKind::Manual {
                    if ui.button("Download & Update").clicked() {
                        action = BannerAction::Download(info.clone());
                    }
                } else if !info.release_url.is_empty() && ui.button("Open Release Page").clicked() {
                    action = BannerAction::OpenUrl(info.release_url.clone());
                }
            });
        }
        UpdateStatus::Downloading { info, downloaded, total } => {
            let label = match total.filter(|&tot| tot > 0) {
                Some(tot) => format!("Downloading v{} ({} / {})…", info.latest_version, format_bytes(*downloaded), format_bytes(tot)),
                None => format!("Downloading v{} ({})…", info.latest_version, format_bytes(*downloaded)),
            };
            ui.label(egui::RichText::new(label).small().color(t.text_dim));
        }
        UpdateStatus::ReadyToInstall { info, file_path } => {
            if confirm_unsaved {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Unsaved changes will be lost.").color(t.notice_warn_border));
                    if ui.add(egui::Button::new(egui::RichText::new("Save & Update").color(Color32::WHITE)).fill(t.accent)).clicked() {
                        action = BannerAction::SaveAndInstall { info: info.clone(), file_path: file_path.clone() };
                    }
                    if ui.button("Discard & Update").clicked() {
                        action = BannerAction::Install { info: info.clone(), file_path: file_path.clone(), force: true };
                    }
                    if ui.button("Cancel").clicked() {
                        action = BannerAction::CancelUnsaved;
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("Version v{} is ready to install.", info.latest_version)).strong());
                    let btn_label = match info.install_kind {
                        InstallKind::MacosDmg | InstallKind::Manual => "Open Installer",
                        _ => "Install & Restart",
                    };
                    if ui.button(btn_label).clicked() {
                        action = BannerAction::Install { info: info.clone(), file_path: file_path.clone(), force: false };
                    }
                });
            }
        }
        UpdateStatus::Installing => {
            ui.label(egui::RichText::new("Installing update and restarting…").small().color(t.text_dim));
        }
        UpdateStatus::Error(msg) => {
            ui.label(egui::RichText::new(format!("Update failed: {msg}")).small().color(t.notice_warn_border));
        }
    }

    apply_action(app, &ctx, action);
}

fn apply_action(app: &mut SheetApp, ctx: &egui::Context, action: BannerAction) {
    match action {
        BannerAction::None => {}
        BannerAction::Download(info) => {
            if let Some(svc) = &app.services.updater {
                app.update_ui.start_download(ctx, svc, info);
            }
        }
        BannerAction::Install { info, file_path, force } => {
            try_install(app, ctx, &info, &file_path, force);
        }
        BannerAction::SaveAndInstall { info, file_path } => {
            save_all_and_install(app, ctx, &info, &file_path);
        }
        BannerAction::CancelUnsaved => {
            app.update_ui.confirm_unsaved_install = false;
        }
        BannerAction::OpenUrl(url) => {
            if let Some(open) = &app.services.open_url {
                open(&url);
            }
        }
        BannerAction::RetryCheck => {
            if let Some(svc) = &app.services.updater {
                app.update_ui.start_check(ctx, svc, false);
            }
        }
        BannerAction::DismissVersion(ver) => {
            app.update_ui.dismissed_version = Some(ver);
            app.update_ui.confirm_unsaved_install = false;
        }
        BannerAction::ClearError => {
            app.update_ui.status = UpdateStatus::Idle;
        }
    }
}
