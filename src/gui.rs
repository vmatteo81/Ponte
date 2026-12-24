//! Interfaccia grafica: configurazione guidata al primo avvio e schermata
//! di stato. Il motore (server/client) gira su thread separati nello stesso
//! processo; la finestra legge lo stato da `status`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::anyhow;
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Frame, Margin, Rect, RichText, Sense,
    Stroke, StrokeKind, TextEdit, TextStyle,
};

use crate::config::{self, Config, Mode};
use crate::discovery::{self, Found};
use crate::glass::{self, palette as pal};
use crate::liquid;
use crate::protocol::Side;
use crate::status::{self, Phase};
use crate::update::{self, State as UpdateState};
#[cfg(target_os = "linux")]
use crate::vetro;

const LOGO_PNG: &[u8] = include_bytes!("../assets/ponte-256.png");
const PREVIEW_SECRET: &str = "ponte-anteprima-00000000";

pub fn preview_enabled() -> bool {
    interactive_preview() || std::env::var_os("PONTE_SCREENSHOT").is_some()
}

fn interactive_preview() -> bool {
    std::env::var("PONTE_PREVIEW").as_deref() == Ok("1")
}

fn window_backdrop(_cc: &eframe::CreationContext<'_>) -> liquid::Backdrop {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};

        match _cc.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => {
                if crate::platform::windows::enable_backdrop(handle.hwnd.get() as _) {
                    return liquid::Backdrop::Blurred;
                }
            }
            _ => log::info!("Sfondo acrilico non disponibile (HWND assente)"),
        }
    }
    #[cfg(target_os = "linux")]
    return linux_backdrop(glass_state());
    #[cfg(not(target_os = "linux"))]
    liquid::Backdrop::Plain
}

/// Sfocatura di KWin per la finestra di Ponte, se è una finestra X11.
#[cfg(target_os = "linux")]
fn kde_blur(cc: &eframe::CreationContext<'_>) -> Option<crate::kde_blur::KdeBlur> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if preview_enabled() && std::env::var_os("PONTE_SCREENSHOT_GLASS").is_some() {
        return None;
    }
    let window = match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        _ => return None,
    };
    crate::kde_blur::KdeBlur::new(window)
}

/// Trasparente solo se l'estensione GNOME sfoca lo schermo, altrimenti bianca.
#[cfg(target_os = "linux")]
fn linux_backdrop(state: vetro::State) -> liquid::Backdrop {
    if state == vetro::State::Active {
        liquid::Backdrop::Blurred
    } else {
        liquid::Backdrop::White
    }
}

#[cfg(target_os = "linux")]
fn glass_state() -> vetro::State {
    if preview_enabled() {
        // Le anteprime non dipendono dal desktop su cui girano.
        match std::env::var("PONTE_SCREENSHOT_GLASS").as_deref() {
            Ok("available") => return vetro::State::Available,
            Ok("pending") => return vetro::State::Pending,
            Ok("unsupported") => return vetro::State::Unsupported,
            _ => {}
        }
    }
    vetro::state()
}

/// C'è un display su cui aprire la finestra?
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(target_os = "linux")]
fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Su Wayland la posizione del cursore è nota solo con KDE (script KWin).
fn edge_switch_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        !is_wayland() || crate::platform::kwin::is_session()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

pub fn run(path: PathBuf, minimized: bool) -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Ponte")
        .with_transparent(true)
        .with_decorations(false)
        .with_app_id("ponte")
        .with_drag_and_drop(true)
        .with_inner_size([580.0, 720.0])
        .with_min_inner_size([480.0, 560.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(LOGO_PNG) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let (options, native_wayland) = if is_wayland() && can_use_xwayland() {
        // Il backend Wayland di winit non espone il rilascio di file.
        use winit::platform::x11::EventLoopBuilderExtX11;
        let options = eframe::NativeOptions {
            event_loop_builder: Some(Box::new(|builder| {
                builder.with_x11();
            })),
            ..options
        };
        (options, false)
    } else {
        (options, is_wayland())
    };
    #[cfg(windows)]
    let native_wayland = false;
    eframe::run_native(
        "Ponte",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, path, minimized, native_wayland)))),
    )
    .map_err(|e| anyhow!("interfaccia grafica non disponibile: {e}"))
}

#[cfg(target_os = "linux")]
fn can_use_xwayland() -> bool {
    std::env::var_os("DISPLAY").is_some()
        && xkbcommon_dl::x11::xkbcommon_x11_option().is_some()
        && x11rb::connect(None).is_ok()
}

#[derive(PartialEq)]
enum View {
    Setup,
    Status,
}

struct Form {
    mode: Mode,
    side: Side,
    server: String,
    secret: String,
    name: String,
    edge_switch: bool,
    clipboard: bool,
    file_retention_minutes: u32,
    follow_server: bool,
    /// Codice di abbinamento a 6 cifre (solo client).
    code: String,
}

type PairResult = anyhow::Result<(String, String)>;

struct App {
    path: PathBuf,
    view: View,
    logo: egui::TextureHandle,
    glass_program: Option<std::sync::Arc<liquid::Program>>,
    preview: bool,
    dismissed_update: Option<String>,
    dismissed_update_failure: Option<u64>,
    seen_updates: HashSet<String>,
    form: Form,
    cfg: Option<Config>,
    started: bool,
    show_secret: bool,
    scanning: Option<mpsc::Receiver<Vec<Found>>>,
    pairing: Option<mpsc::Receiver<PairResult>>,
    ips: (Vec<String>, f64),
    found: Option<Vec<Found>>,
    error: Option<String>,
    file_send: Option<crossbeam_channel::Receiver<anyhow::Result<usize>>>,
    file_result: Option<anyhow::Result<String>>,
    native_wayland: bool,
    copied_at: Option<f64>,
    frames: u32,
    /// Nome del server ricevuto con l'abbinamento.
    paired_server: Option<String>,
    fw_checked: f64,
    /// Avvio automatico: riduce la finestra appena è comparsa.
    minimize_pending: bool,
    /// Un'altra istanza ha chiesto di mostrare la finestra.
    show_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    glass: vetro::State,
    #[cfg(target_os = "linux")]
    kde_blur: Option<crate::kde_blur::KdeBlur>,
    /// Proposta dell'estensione rimandata: resta nei dettagli.
    #[cfg(target_os = "linux")]
    glass_declined: bool,
    #[cfg(target_os = "linux")]
    glass_error: Option<String>,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        path: PathBuf,
        minimized: bool,
        native_wayland: bool,
    ) -> Self {
        let egui_ctx = &cc.egui_ctx;
        glass::setup(egui_ctx);
        glass::set_backdrop(egui_ctx, window_backdrop(cc));
        let glass_program = liquid::install(egui_ctx, cc.gl.as_deref());
        let preview = preview_enabled();
        let ctx = egui_ctx.clone();
        status::on_change(move || ctx.request_repaint());
        let show_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        if !preview {
            let (ctx, flag) = (egui_ctx.clone(), show_requested.clone());
            crate::instance::on_show(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                ctx.request_repaint();
            });
        }

        let logo = {
            let icon = eframe::icon_data::from_png_bytes(LOGO_PNG).expect("logo valido");
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            egui_ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
        };

        let mut app = App {
            path: path.clone(),
            view: View::Setup,
            logo,
            glass_program,
            preview,
            dismissed_update: None,
            dismissed_update_failure: None,
            seen_updates: HashSet::new(),
            form: Form {
                mode: Mode::Server,
                side: Side::Right,
                server: String::new(),
                secret: if preview {
                    PREVIEW_SECRET.into()
                } else {
                    crate::crypto::generate_secret()
                },
                name: if preview {
                    "pc-casa".into()
                } else {
                    config::hostname()
                },
                edge_switch: true,
                clipboard: true,
                file_retention_minutes: config::DEFAULT_RETENTION_MINUTES,
                follow_server: false,
                code: String::new(),
            },
            cfg: None,
            started: false,
            show_secret: false,
            scanning: None,
            pairing: None,
            ips: (Vec::new(), -100.0),
            found: None,
            error: None,
            file_send: None,
            file_result: None,
            native_wayland,
            copied_at: None,
            frames: 0,
            paired_server: None,
            fw_checked: -100.0,
            minimize_pending: minimized,
            show_requested,
            #[cfg(target_os = "linux")]
            glass: glass_state(),
            #[cfg(target_os = "linux")]
            kde_blur: kde_blur(cc),
            #[cfg(target_os = "linux")]
            glass_declined: false,
            #[cfg(target_os = "linux")]
            glass_error: None,
        };
        if preview {
            app.setup_preview();
            return app;
        }
        #[cfg(target_os = "linux")]
        {
            app.glass_declined = app.glass_declined_file().exists();
            vetro::refresh_installed();
        }

        if path.exists() {
            match Config::load(&path) {
                Ok(cfg) => {
                    app.fill_form(&cfg);
                    sync_autostart(cfg.autostart);
                    app.start(cfg);
                }
                Err(e) => app.error = Some(format!("{e:#}")),
            }
        }
        let auto = app.cfg.as_ref().is_none_or(|c| c.update.auto_check);
        if auto {
            crate::update::spawn_periodic();
        }
        app
    }

    fn fill_form(&mut self, cfg: &Config) {
        self.form = Form {
            mode: cfg.mode,
            side: cfg.server.client_side,
            server: cfg.client.server.clone(),
            secret: cfg.secret.clone(),
            name: cfg.display_name(),
            edge_switch: cfg.server.edge_switch,
            clipboard: cfg.clipboard.enabled,
            file_retention_minutes: cfg.files.retention_minutes,
            follow_server: cfg.update.follow_server,
            code: String::new(),
        };
    }

    fn start(&mut self, cfg: Config) {
        if self.started {
            // Hook e dispositivi sono legati al processo: si riparte da capo.
            restart();
            return;
        }
        self.started = true;
        status::set(Phase::Starting, "", "");
        let run_cfg = cfg.clone();
        let _ = std::thread::Builder::new()
            .name("ponte-engine".into())
            .spawn(move || {
                let res = match run_cfg.mode {
                    Mode::Server => crate::server::run(run_cfg),
                    Mode::Client => crate::client::run(run_cfg),
                };
                if let Err(e) = res {
                    log::error!("{e:#}");
                    status::set(Phase::Error, "", format!("{e:#}"));
                }
            });
        self.cfg = Some(cfg);
        self.view = View::Status;
    }

    fn set_autostart(&mut self, on: bool) {
        let Some(cfg) = self.cfg.as_mut() else { return };
        cfg.autostart = on;
        if self.preview {
            return;
        }
        if let Err(e) = config::save(&self.path, cfg) {
            self.error = Some(format!("{e:#}"));
        }
        sync_autostart(on);
    }

    fn build_config(&self) -> anyhow::Result<Config> {
        let mut cfg = match &self.cfg {
            Some(c) => c.clone(),
            None => toml::from_str(&config::template(
                self.form.mode,
                &self.form.secret,
                &self.form.server,
            ))?,
        };
        let f = &self.form;
        cfg.mode = f.mode;
        cfg.secret = f.secret.trim().to_string();
        let name = f.name.trim();
        cfg.name = if self.preview {
            Some(if name.is_empty() { "pc-casa" } else { name }.to_owned())
        } else {
            (!name.is_empty() && name != config::hostname()).then(|| name.to_string())
        };
        cfg.server.client_side = f.side;
        cfg.server.edge_switch = f.edge_switch;
        cfg.client.server = f.server.trim().to_string();
        cfg.clipboard.enabled = f.clipboard;
        cfg.files.retention_minutes = f.file_retention_minutes;
        cfg.update.follow_server = f.follow_server;
        if let Some(n) = &self.paired_server {
            cfg.client.server_name = Some(n.clone());
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn save_and_start(&mut self) {
        if self.preview {
            if interactive_preview() {
                match self.build_config() {
                    Ok(cfg) => {
                        let phase = if cfg.mode == Mode::Server {
                            Phase::Listening
                        } else {
                            Phase::Connected
                        };
                        self.show_preview_status(cfg, phase);
                        self.error = None;
                    }
                    Err(error) => self.error = Some(format!("{error:#}")),
                }
            }
            return;
        }
        match self
            .build_config()
            .and_then(|c| config::save(&self.path, &c).map(|_| c))
        {
            Ok(cfg) => {
                self.error = None;
                sync_autostart(cfg.autostart);
                self.start(cfg);
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// IP di questo PC (aggiornati ogni pochi secondi).
    fn frames_minimize(&mut self, ctx: &egui::Context) {
        // Si riduce dopo i primi frame: prima la finestra deve esistere davvero.
        if ctx.cumulative_pass_nr() >= 2 {
            self.minimize_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        } else {
            ctx.request_repaint();
        }
    }

    fn local_ips(&mut self, ui: &egui::Ui) -> Vec<String> {
        if self.preview {
            return vec!["192.168.1.20".into()];
        }
        let now = ui.input(|i| i.time);
        if now - self.ips.1 > 5.0 {
            self.ips = (discovery::local_ips(), now);
        }
        self.ips.0.clone()
    }

    fn start_pairing(&mut self, ctx: &egui::Context) {
        if self.preview {
            if interactive_preview() {
                self.form.secret = PREVIEW_SECRET.into();
                self.form.code.clear();
                self.paired_server = Some("pc-ufficio".into());
                self.save_and_start();
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (server, code, name) = (
            self.form.server.trim().to_string(),
            self.form.code.clone(),
            self.form.name.trim().to_string(),
        );
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let addr = if server.contains(':') {
                server
            } else {
                format!("{server}:{}", crate::protocol::DEFAULT_PORT)
            };
            let _ = tx.send(crate::pairing::pair(&addr, &code, &name));
            ctx.request_repaint();
        });
        self.error = None;
        self.pairing = Some(rx);
    }

    fn copy(&mut self, ui: &egui::Ui, text: &str) {
        ui.ctx().copy_text(text.to_string());
        self.copied_at = Some(ui.input(|i| i.time));
        ui.ctx().request_repaint_after(Duration::from_millis(1500));
    }

    fn just_copied(&self, ui: &egui::Ui) -> bool {
        self.copied_at
            .is_some_and(|t| ui.input(|i| i.time) - t < 1.5)
    }
}

impl App {
    /// Solo per sviluppo: con PONTE_SCREENSHOT=file salva la finestra
    /// (RGBA premoltiplicato con intestazione larghezza/altezza) ed esce.
    fn debug_screenshot(&mut self, ctx: &egui::Context) {
        if interactive_preview() {
            return;
        }
        let Some(path) = std::env::var_os("PONTE_SCREENSHOT") else {
            return;
        };
        self.frames += 1;
        if self.frames < 20 {
            ctx.request_repaint();
        } else if self.frames == 20 {
            let context = ctx.clone();
            ctx.request_screenshot(move |img| {
                let mut out = Vec::with_capacity(8 + img.pixels.len() * 4);
                out.extend_from_slice(&(img.size[0] as u32).to_le_bytes());
                out.extend_from_slice(&(img.size[1] as u32).to_le_bytes());
                for px in &img.pixels {
                    out.extend_from_slice(&px.to_array());
                }
                if let Err(error) = std::fs::write(&path, out) {
                    log::error!("impossibile salvare la cattura: {error}");
                }
                context.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
            });
        }
    }

    fn setup_preview(&mut self) {
        let mode = if std::env::var("PONTE_SCREENSHOT_MODE").as_deref() == Ok("client") {
            Mode::Client
        } else {
            Mode::Server
        };
        let keys_blocked = std::env::var("PONTE_SCREENSHOT_KEYS_BLOCKED").as_deref() == Ok("1");
        let phase = match std::env::var("PONTE_SCREENSHOT_PHASE").as_deref() {
            Ok("listening") => Some(Phase::Listening),
            Ok("connected") => Some(Phase::Connected),
            Ok("controlling") => Some(Phase::Controlling),
            Ok("error") => Some(Phase::Error),
            _ if keys_blocked && mode == Mode::Server => Some(Phase::Connected),
            _ => None,
        };
        if let Some(phase) = phase {
            let cfg = Config {
                mode,
                secret: self.form.secret.clone(),
                name: Some(self.form.name.clone()),
                autostart: true,
                server: Default::default(),
                client: config::ClientConfig {
                    server: "192.168.1.10:24800".into(),
                    ..Default::default()
                },
                clipboard: Default::default(),
                files: Default::default(),
                update: Default::default(),
            };
            self.show_preview_status(cfg, phase);
            if keys_blocked && mode == Mode::Server {
                status::update(|s| s.keys_blocked_by = Some("Taskmgr.exe".into()));
            }
        } else {
            self.form.mode = mode;
            if mode == Mode::Client {
                self.form.secret.clear();
            }
        }
        if std::env::var_os("PONTE_SCREENSHOT_FOUND").is_some() {
            self.found = Some(preview_servers());
            self.form.server = "192.168.1.10:24800".into();
            self.form.code = "482913".into();
        }
    }

    fn show_preview_status(&mut self, cfg: Config, phase: Phase) {
        let detail = if phase == Phase::Error {
            "Impossibile raggiungere pc-ufficio."
        } else {
            ""
        };
        status::set(phase, "pc-ufficio", detail);
        if matches!(phase, Phase::Connected | Phase::Controlling) {
            status::update(|s| s.rtt_us = Some(820));
        }
        self.fill_form(&cfg);
        self.view = View::Status;
        self.started = true;
        self.cfg = Some(cfg);
    }
}

fn preview_servers() -> Vec<Found> {
    vec![
        Found {
            name: "fisso-ufficio".into(),
            addr: "192.168.1.10:24800".into(),
        },
        Found {
            name: "workstation".into(),
            addr: "192.168.1.23:24800".into(),
        },
    ]
}

fn restart() {
    if let Err(e) = std::env::current_exe().and_then(crate::instance::restart_with) {
        log::error!("impossibile riavviare Ponte: {e}");
    }
}

/// Allinea l'avvio automatico del sistema alla configurazione.
fn sync_autostart(enabled: bool) {
    if preview_enabled() {
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = crate::autostart::set(enabled) {
            log::warn!("avvio automatico: {e:#}");
        }
    });
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let (Some(program), Some(gl)) = (self.glass_program.take(), gl) {
            program.destroy(gl);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.preview {
            return;
        }
        // Eframe chiama la logica anche quando la finestra non viene disegnata.
        if let UpdateState::Available(release) = update::state() {
            if self.seen_updates.insert(release.version)
                && ctx.input(|i| i.viewport().minimized == Some(true) || !i.raw.focused)
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(rx) = &self.scanning {
            if let Ok(found) = rx.try_recv() {
                if found.len() == 1 && self.form.server.trim().is_empty() {
                    self.form.server = found[0].addr.clone();
                }
                self.found = Some(found);
                self.scanning = None;
            }
        }
        if let Some(rx) = &self.pairing {
            if let Ok(res) = rx.try_recv() {
                self.pairing = None;
                match res {
                    Ok((secret, server_name)) => {
                        log::info!("abbinato con «{server_name}»");
                        self.form.secret = secret;
                        self.form.code.clear();
                        self.paired_server = Some(server_name).filter(|n| !n.is_empty());
                        self.save_and_start();
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
        if !self.preview && ui.input(|i| i.viewport().minimized != Some(true)) {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        self.debug_screenshot(ui.ctx());
        if self.minimize_pending {
            self.frames_minimize(ui.ctx());
        }
        if self
            .show_requested
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        self.paint(ui);
    }
}

impl App {
    fn paint(&mut self, ui: &mut egui::Ui) {
        // La sfocatura si può accendere e spegnere mentre Ponte è aperto.
        #[cfg(target_os = "linux")]
        {
            self.glass = glass_state();
            let backdrop = if self.kde_blurred(ui.ctx()) {
                liquid::Backdrop::Blurred
            } else {
                linux_backdrop(self.glass)
            };
            glass::set_backdrop(ui.ctx(), backdrop);
        }
        let (update, failure_id) = if self.preview {
            (preview_update(), 0)
        } else {
            update::state_with_failure_id()
        };
        self.update_modal(ui.ctx(), &update, failure_id);

        let viewport = ui.ctx().viewport_rect();
        let maximized = ui.input(|i| i.viewport().maximized == Some(true));
        glass::window(ui, viewport, maximized);
        if !maximized {
            resize_edges(ui, viewport);
        }
        egui::Panel::top("header")
            .show_separator_line(false)
            .frame(Frame::new().inner_margin(Margin::symmetric(20, 10)))
            .show(ui, |ui| self.header(ui, viewport, maximized));

        egui::CentralPanel::default()
            .frame(Frame::new().inner_margin(Margin {
                bottom: 6,
                ..Margin::symmetric(20, 14)
            }))
            .show(ui, |ui| {
                let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
                if self.preview && !interactive_preview() {
                    if let Some(off) = std::env::var("PONTE_SCREENSHOT_SCROLL")
                        .ok()
                        .and_then(|v| v.parse().ok())
                    {
                        area = area.vertical_scroll_offset(off);
                    }
                }
                area.show(ui, |ui| {
                    #[cfg(target_os = "linux")]
                    self.glass_banner(ui);
                    match self.view {
                        View::Setup => self.setup_view(ui),
                        View::Status => self.status_view(ui, &update),
                    }
                    ui.add_space(14.0);
                });
            });
    }
}

#[cfg(target_os = "linux")]
impl App {
    fn kde_blurred(&mut self, ctx: &egui::Context) -> bool {
        let Some(blur) = &mut self.kde_blur else {
            return false;
        };
        let maximized = ctx.input(|i| i.viewport().maximized == Some(true));
        let radius = liquid::Backdrop::Blurred.surface(maximized).radius;
        let scale = ctx.pixels_per_point();
        let size = ctx.viewport_rect().size() * scale;
        blur.update(
            size.x.round() as u32,
            size.y.round() as u32,
            (radius * scale).round() as u32,
        )
    }

    fn glass_declined_file(&self) -> PathBuf {
        self.path.with_file_name("vetro-rimandato")
    }

    /// Primo avvio: propone l'estensione che rende trasparente la finestra.
    fn glass_banner(&mut self, ui: &mut egui::Ui) {
        let title = |ui: &mut egui::Ui, text: &str| {
            glass::label(
                ui,
                RichText::new(text).color(pal::text()).size(16.0).strong(),
            );
        };
        match self.glass {
            vetro::State::Available if !self.glass_declined => {
                glass::panel(ui, Some(pal::cyan()), |ui| {
                    title(ui, "Attiva la finestra di vetro");
                    hint(
                        ui,
                        "Ponte può diventare trasparente e sfocare il desktop che ha dietro. \
                         Serve una piccola estensione di GNOME: agisce solo sulla finestra di \
                         Ponte e si toglie quando vuoi.",
                    );
                    if glass::action(ui, "Installa l'estensione", true, true, false).clicked() {
                        self.install_glass();
                    }
                    self.glass_failure(ui);
                    if glass::small_button(ui, "Non ora").clicked() {
                        self.glass_declined = true;
                        if !self.preview {
                            if let Err(e) = std::fs::write(self.glass_declined_file(), "") {
                                log::warn!("scelta sull'estensione non salvata: {e}");
                            }
                        }
                    }
                });
            }
            vetro::State::Pending => {
                glass::panel(ui, Some(pal::green()), |ui| {
                    title(ui, "Estensione installata");
                    hint(
                        ui,
                        "Esci dalla sessione e rientra: da lì in poi la finestra sarà trasparente. \
                         Intanto Ponte funziona normalmente.",
                    );
                });
            }
            _ => {}
        }
    }

    fn glass_failure(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.glass_error {
            glass::label(ui, RichText::new(error).color(pal::red()).size(13.0));
        }
    }

    fn install_glass(&mut self) {
        if self.preview {
            std::env::set_var("PONTE_SCREENSHOT_GLASS", "pending");
            return;
        }
        self.glass_error = vetro::install()
            .err()
            .map(|e| format!("Installazione non riuscita: {e:#}"));
    }
}

// ------------------------------------------------------------- componenti

fn resize_edges(ui: &egui::Ui, rect: Rect) {
    use egui::{
        viewport::ResizeDirection as Direction, CursorIcon, PointerButton, ViewportCommand,
    };

    let l = rect.left();
    let r = rect.right();
    let t = rect.top();
    let b = rect.bottom();
    let edge = 6.0;
    let corner = 14.0;
    for (direction, cursor, min, max) in [
        (
            Direction::North,
            CursorIcon::ResizeNorth,
            pos2(l + corner, t),
            pos2(r - corner, t + edge),
        ),
        (
            Direction::South,
            CursorIcon::ResizeSouth,
            pos2(l + corner, b - edge),
            pos2(r - corner, b),
        ),
        (
            Direction::West,
            CursorIcon::ResizeWest,
            pos2(l, t + corner),
            pos2(l + edge, b - corner),
        ),
        (
            Direction::East,
            CursorIcon::ResizeEast,
            pos2(r - edge, t + corner),
            pos2(r, b - corner),
        ),
        (
            Direction::NorthWest,
            CursorIcon::ResizeNorthWest,
            pos2(l, t),
            pos2(l + corner, t + corner),
        ),
        (
            Direction::NorthEast,
            CursorIcon::ResizeNorthEast,
            pos2(r - corner, t),
            pos2(r, t + corner),
        ),
        (
            Direction::SouthWest,
            CursorIcon::ResizeSouthWest,
            pos2(l, b - corner),
            pos2(l + corner, b),
        ),
        (
            Direction::SouthEast,
            CursorIcon::ResizeSouthEast,
            pos2(r - corner, b - corner),
            pos2(r, b),
        ),
    ] {
        let response = ui
            .interact(
                Rect::from_min_max(min, max),
                ui.make_persistent_id(("ridimensiona", direction as u8)),
                Sense::drag() - Sense::FOCUSABLE,
            )
            .on_hover_and_drag_cursor(cursor);
        if response.drag_started_by(PointerButton::Primary) {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::BeginResize(direction));
        }
    }
}

fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    glass::label(
        ui,
        RichText::new(text).size(16.0).color(pal::text()).strong(),
    );
}

fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    glass::label(
        ui,
        RichText::new(text.into()).color(pal::muted()).size(13.0),
    );
}

/// Pillola colorata con pallino e testo.
fn badge(ui: &mut egui::Ui, color: Color32, text: &str) {
    let font = FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, pal::text());
    let size = vec2(galley.size().x + 38.0, 28.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    glass::pill(p, rect);
    p.circle_filled(pos2(rect.left() + 15.0, rect.center().y), 4.5, color);
    glass::galley(
        p,
        pos2(rect.left() + 26.0, rect.center().y - galley.size().y / 2.0),
        galley,
        pal::text(),
    );
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Right => "destro",
        Side::Left => "sinistro",
        Side::Top => "superiore",
        Side::Bottom => "inferiore",
    }
}

/// Piccolo monitor stilizzato.
fn paint_monitor(p: &egui::Painter, center: egui::Pos2, w: f32, color: Color32, fill: Color32) {
    let h = w * 0.66;
    let r = Rect::from_center_size(center - vec2(0.0, h * 0.12), vec2(w, h));
    p.rect_filled(r, CornerRadius::same(5), fill);
    p.rect_stroke(
        r,
        CornerRadius::same(5),
        Stroke::new(2.5, color),
        StrokeKind::Inside,
    );
    let base = Rect::from_center_size(pos2(center.x, r.bottom() + h * 0.18), vec2(w * 0.36, 3.5));
    p.rect_filled(base, CornerRadius::same(2), color);
}

fn paint_cursor(p: &egui::Painter, tip: egui::Pos2, s: f32, color: Color32) {
    let pts = [
        (0.0, 0.0),
        (0.0, 1.0),
        (0.26, 0.76),
        (0.44, 1.12),
        (0.58, 1.05),
        (0.4, 0.7),
        (0.72, 0.7),
    ];
    let pts: Vec<_> = pts.iter().map(|(x, y)| tip + vec2(x * s, y * s)).collect();
    p.add(egui::Shape::convex_polygon(
        pts,
        color,
        Stroke::new(1.5, pal::bg()),
    ));
}

/// Due schermi disposti come nella configurazione, con il collegamento al centro.
fn status_bridge_size(side: Side) -> egui::Vec2 {
    match side {
        Side::Left | Side::Right => vec2(200.0, 90.0),
        Side::Top | Side::Bottom => vec2(116.0, 152.0),
    }
}

fn status_bridge(ui: &egui::Ui, rect: Rect, side: Side, phase: Phase, color: Color32) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let direction = match side {
        Side::Left => vec2(-1.0, 0.0),
        Side::Right => vec2(1.0, 0.0),
        Side::Top => vec2(0.0, -1.0),
        Side::Bottom => vec2(0.0, 1.0),
    };
    let horizontal = direction.x != 0.0;
    let (center, distance, attachment, lift) = if horizontal {
        (
            rect.center() + vec2(0.0, 10.0),
            62.0,
            vec2(0.0, -21.0),
            vec2(0.0, -24.0),
        )
    } else {
        (
            rect.center() + vec2(8.0, 0.0),
            47.0,
            vec2(-32.0, -5.0),
            vec2(-24.0, 0.0),
        )
    };
    let server = center - direction * distance;
    let client = center + direction * distance;
    let a = server + attachment;
    let b = client + attachment;
    let arc = |t: f32| a.lerp(b, t) + lift * (4.0 * t * (1.0 - t));
    let p = ui.painter_at(rect);
    let waiting = matches!(
        phase,
        Phase::Starting | Phase::Listening | Phase::Connecting
    );
    let moving = phase == Phase::Controlling;
    let visible = ui.input(|i| i.viewport().minimized != Some(true));
    let time = if visible && (waiting || moving) {
        ui.ctx().request_repaint_after(Duration::from_millis(32));
        ui.input(|i| i.time) as f32
    } else {
        0.0
    };

    let bridge = |from: f32, to: f32, light: Color32| {
        let segments = ((to - from) * 32.0).ceil() as usize;
        let points: Vec<_> = (0..=segments)
            .map(|i| arc(egui::lerp(from..=to, i as f32 / segments as f32)))
            .collect();
        for (width, color) in [
            (10.0, light.gamma_multiply(0.10)),
            (5.0, light.gamma_multiply(0.30)),
            (2.0, light),
        ] {
            p.add(egui::Shape::line(points.clone(), Stroke::new(width, color)));
        }
    };
    if waiting || phase == Phase::Error {
        let opacity = if waiting {
            0.68 + 0.30 * (time * 3.0).sin()
        } else {
            0.45
        };
        for step in 0..5 {
            let from = step as f32 / 5.0;
            bridge(from, from + 0.12, color.gamma_multiply(opacity));
        }
    } else {
        bridge(0.0, 1.0, color);
    }
    if moving {
        let pulse = arc((time / 1.15).fract());
        for (radius, light) in [
            (9.0, color.gamma_multiply(0.15)),
            (5.0, color.gamma_multiply(0.44)),
            (2.5, pal::text()),
        ] {
            p.circle_filled(pulse, radius, light);
        }
    }
    for (position, accent) in [(server, pal::muted()), (client, color)] {
        paint_monitor(&p, position, 64.0, accent, pal::well());
        p.circle_filled(position + vec2(21.0, 7.0), 2.0, accent);
    }
}

/// Scheda selezionabile per il ruolo. Restituisce true se cliccata.
fn role_card(ui: &mut egui::Ui, selected: bool, title: &str, body: &str, server: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 126.0), Sense::click());
    let p = ui.painter_at(rect);
    let accent = pal::muted();
    glass::choice(ui, &resp, selected);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), selected, title)
    });

    let icon_c = pos2(rect.left() + 36.0, rect.top() + 34.0);
    paint_monitor(&p, icon_c, 38.0, accent, pal::bg());
    if server {
        // tastiera sotto il monitor
        let kb = Rect::from_center_size(icon_c + vec2(0.0, 22.0), vec2(30.0, 5.0));
        p.rect_filled(kb, CornerRadius::same(2), accent.gamma_multiply(0.7));
    } else {
        paint_cursor(&p, icon_c + vec2(2.0, -8.0), 15.0, pal::text());
    }
    if selected {
        let c = pos2(rect.right() - 15.0, rect.top() + 17.0);
        glass::checkmark(&p, c);
    }
    glass::text(
        &p,
        pos2(icon_c.x + 19.0 + 14.0, rect.top() + 26.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(19.0),
        pal::text(),
    );
    let galley = p.layout(
        body.to_string(),
        FontId::proportional(13.5),
        pal::muted(),
        rect.width() - 32.0,
    );
    glass::galley(
        &p,
        pos2(rect.left() + 18.0, rect.top() + 64.0),
        galley,
        pal::muted(),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Schema per scegliere dove sta il client rispetto al server.
fn side_picker(ui: &mut egui::Ui, side: &mut Side) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 230.0), Sense::hover());
    let p = ui.painter_at(rect);
    let c = rect.center();
    let spread = ((rect.width() - 108.0) * 0.5).clamp(124.0, 165.0);
    let me = Rect::from_center_size(c, vec2(130.0, 82.0));
    let slots = [
        (
            Side::Left,
            Rect::from_center_size(c - vec2(spread, 0.0), vec2(108.0, 70.0)),
        ),
        (
            Side::Right,
            Rect::from_center_size(c + vec2(spread, 0.0), vec2(108.0, 70.0)),
        ),
        (
            Side::Top,
            Rect::from_center_size(c - vec2(0.0, 82.0), vec2(108.0, 44.0)),
        ),
        (
            Side::Bottom,
            Rect::from_center_size(c + vec2(0.0, 82.0), vec2(108.0, 44.0)),
        ),
    ];
    for (s, r) in slots {
        let resp = ui.interact(r, ui.scope_id().with(("side", s as u8)), Sense::click());
        if resp.clicked() {
            *side = s;
        }
        let selected = *side == s;
        if selected {
            // collegamento tra i due PC
            let (a, b) = match s {
                Side::Left => (pos2(me.left(), c.y), pos2(r.right(), c.y)),
                Side::Right => (pos2(me.right(), c.y), pos2(r.left(), c.y)),
                Side::Top => (pos2(c.x, me.top()), pos2(c.x, r.bottom())),
                Side::Bottom => (pos2(c.x, me.bottom()), pos2(c.x, r.top())),
            };
            p.line_segment([a, b], Stroke::new(4.0, pal::muted()));
        }
        let label = if selected { "Altro PC" } else { "qui?" };
        glass::choice(ui, &resp, selected);
        if selected {
            glass::checkmark(&p, r.right_top() + vec2(-12.0, 12.0));
        }
        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::RadioButton,
                ui.is_enabled(),
                selected,
                side_name(s),
            )
        });
        glass::text(
            &p,
            r.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(14.0),
            if selected { pal::text() } else { pal::muted() },
        );
        resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    p.add(glass::inset(&p, me, false, 0.0));
    glass::text(
        &p,
        me.center(),
        Align2::CENTER_CENTER,
        "Questo PC",
        FontId::proportional(15.0),
        pal::text(),
    );
}

// ---------------------------------------------------------------- viste

impl App {
    fn header(&mut self, ui: &mut egui::Ui, viewport: Rect, maximized: bool) {
        use egui::{PointerButton, ViewportCommand};

        let row = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if glass::window_button(ui, "Chiudi", true).clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            }
            if glass::window_button(ui, "Riduci a icona", false).clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
            }
            let right = ui.available_rect_before_wrap().right();
            let (color, text) = if self.started {
                phase_badge(status::get().phase)
            } else {
                (pal::muted(), "configurazione")
            };
            badge(ui, color, text);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.image(egui::load::SizedTexture::new(
                    self.logo.id(),
                    vec2(46.0, 46.0),
                ));
                ui.vertical(|ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    ui.add_space(2.0);
                    glass::label(
                        ui,
                        RichText::new("Ponte")
                            .size(23.0)
                            .color(pal::text())
                            .strong(),
                    );
                    glass::label(
                        ui,
                        RichText::new("Mouse, tastiera e appunti condivisi")
                            .color(pal::muted())
                            .size(13.0),
                    );
                });
            });
            right
        });

        // La fascia dei pulsanti e quella di ridimensionamento hanno hitbox distinte.
        let drag_rect = Rect::from_min_max(
            viewport.min + vec2(14.0, 6.0),
            pos2(row.inner, row.response.rect.bottom() + 10.0),
        );
        let drag = ui.interact(
            drag_rect,
            ui.make_persistent_id("trascina finestra"),
            Sense::click_and_drag() - Sense::FOCUSABLE,
        );
        if drag.double_clicked_by(PointerButton::Primary) {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        } else if drag.drag_started_by(PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }

    fn setup_view(&mut self, ui: &mut egui::Ui) {
        glass::label(
            ui,
            RichText::new(if self.started {
                "Impostazioni"
            } else {
                "Benvenuto! Configuriamo Ponte"
            })
            .size(20.0)
            .color(pal::text())
            .strong(),
        );
        hint(ui, "Serve un'installazione di Ponte su ognuno dei due PC.");
        ui.add_space(4.0);

        section(ui, "Come usi questo PC?");
        let mut pick = None;
        ui.columns(2, |cols| {
            if role_card(
                &mut cols[0],
                self.form.mode == Mode::Server,
                "Server",
                "Ha mouse e tastiera collegati e li condivide con l'altro PC.",
                true,
            ) {
                pick = Some(Mode::Server);
            }
            if role_card(
                &mut cols[1],
                self.form.mode == Mode::Client,
                "Client",
                "Viene comandato dal mouse e dalla tastiera del server.",
                false,
            ) {
                pick = Some(Mode::Client);
            }
        });
        if let Some(m) = pick {
            if m != self.form.mode && self.cfg.is_none() {
                // Il server genera il codice, il client lo riceve: niente precompilato.
                self.form.secret = match m {
                    Mode::Server if self.preview => PREVIEW_SECRET.into(),
                    Mode::Server => crate::crypto::generate_secret(),
                    Mode::Client => String::new(),
                };
            }
            self.form.mode = m;
        }

        match self.form.mode {
            Mode::Server => self.server_form(ui),
            Mode::Client => self.client_form(ui),
        }

        section(ui, "Opzioni");
        glass::panel(ui, None, |ui| {
            ui.horizontal(|ui| {
                glass::label(ui, "Nome di questo PC");
                glass::field(
                    ui,
                    TextEdit::singleline(&mut self.form.name).desired_width(f32::INFINITY),
                );
            });
            let ips = self.local_ips(ui);
            hint(
                ui,
                format!(
                    "Indirizzo IP di questo PC: {}",
                    if ips.is_empty() {
                        "non rilevato".into()
                    } else {
                        ips.join(", ")
                    }
                ),
            );
            glass::toggle(
                ui,
                &mut self.form.clipboard,
                "Condividi gli appunti (copia e incolla tra i PC)",
            );
            ui.horizontal_wrapped(|ui| {
                glass::label(ui, "Elimina i file ricevuti dopo");
                ui.add(
                    egui::DragValue::new(&mut self.form.file_retention_minutes)
                        .range(1..=u32::MAX)
                        .suffix(" min"),
                );
            });
            if self.form.mode == Mode::Client {
                glass::toggle(
                    ui,
                    &mut self.form.follow_server,
                    "Aggiorna automaticamente quando si aggiorna il server",
                );
            }
        });

        if let Some(err) = &self.error {
            ui.add_space(4.0);
            glass::panel(ui, Some(pal::red()), |ui| {
                glass::label(ui, RichText::new(err).color(pal::red()));
            });
        }

        ui.add_space(8.0);
        let client = self.form.mode == Mode::Client;
        let code_ok = crate::pairing::normalize(&self.form.code).is_some();
        let valid = self.pairing.is_none()
            && if client {
                !self.form.server.trim().is_empty()
                    && (code_ok || self.form.secret.trim().len() >= 16)
            } else {
                self.form.secret.trim().len() >= 16
            };
        let label = if self.pairing.is_some() {
            "Abbinamento in corso…"
        } else if client && code_ok {
            "Abbina e avvia"
        } else if self.started {
            "Salva e riavvia"
        } else {
            "Salva e avvia"
        };
        if glass::action(ui, label, valid, true, false).clicked() {
            if client && code_ok {
                self.start_pairing(ui.ctx());
            } else {
                self.save_and_start();
            }
        }
        if self.started && glass::button(ui, "Annulla").clicked() {
            if let Some(c) = self.cfg.clone() {
                self.fill_form(&c);
            }
            self.error = None;
            self.view = View::Status;
        }
        ui.add_space(8.0);
    }

    fn server_form(&mut self, ui: &mut egui::Ui) {
        section(ui, "Dove si trova l'altro PC?");
        glass::panel(ui, None, |ui| {
            hint(
                ui,
                "Clicca sulla posizione dello schermo del client rispetto a questo.",
            );
            side_picker(ui, &mut self.form.side);
            glass::toggle(
                ui,
                &mut self.form.edge_switch,
                format!(
                    "Passa all'altro PC spingendo il mouse oltre il bordo {}",
                    side_name(self.form.side)
                ),
            );
            if !edge_switch_supported() {
                hint(ui, "Su questo desktop Wayland il passaggio verso il client si fa con il tasto rapido; il ritorno dal bordo funziona sempre.");
            }
            hint(
                ui,
                "Tasto rapido: ScrollLock oppure Ctrl destro + Shift destro.",
            );
        });

        section(ui, "Abbinamento");
        glass::panel(ui, None, |ui| {
            hint(
                ui,
                "Dopo «Salva e avvia» la finestra mostrerà un codice di 6 cifre: \
                 sull'altro PC basta inserire quello. Nient'altro da copiare.",
            );
            glass::collapse(ui, "Avanzate: codice segreto completo", 13.0, |ui| {
                ui.horizontal(|ui| {
                    let w = ui.available_width() - 170.0;
                    glass::field(
                        ui,
                        TextEdit::singleline(&mut self.form.secret)
                            .font(TextStyle::Monospace)
                            .desired_width(w),
                    );
                    let secret = self.form.secret.clone();
                    let label = if self.just_copied(ui) {
                        "Copiato!"
                    } else {
                        "Copia"
                    };
                    if glass::button(ui, label).clicked() {
                        self.copy(ui, &secret);
                    }
                    if glass::button(ui, "Nuovo").clicked() && !self.preview {
                        self.form.secret = crate::crypto::generate_secret();
                    }
                });
                hint(
                    ui,
                    "Cambiandolo, i PC già abbinati dovranno abbinarsi di nuovo.",
                );
            });
        });
    }

    fn client_form(&mut self, ui: &mut egui::Ui) {
        section(ui, "A quale server collegarsi?");
        glass::panel(ui, None, |ui| {
            ui.horizontal(|ui| {
                let w = ui.available_width() - 155.0;
                glass::field(
                    ui,
                    TextEdit::singleline(&mut self.form.server)
                        .hint_text("es. 192.168.1.10")
                        .desired_width(w),
                );
                if self.scanning.is_some() {
                    ui.add(egui::Spinner::new());
                    glass::label(ui, RichText::new("Ricerca…").color(pal::muted()));
                } else if glass::button(ui, "Cerca in rete").clicked() {
                    if interactive_preview() {
                        self.found = Some(preview_servers());
                    } else if !self.preview {
                        let (tx, rx) = mpsc::channel();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(discovery::scan(Duration::from_millis(1500)));
                            ctx.request_repaint();
                        });
                        self.scanning = Some(rx);
                        self.found = None;
                    }
                }
            });
            match &self.found {
                Some(list) if list.is_empty() => hint(
                    ui,
                    "Nessun server trovato. Avvia Ponte come server sull'altro PC, oppure scrivi qui il suo indirizzo IP.",
                ),
                Some(list) => {
                    for f in list.clone() {
                        if server_row(ui, &f, self.form.server.trim() == f.addr) {
                            self.form.server = f.addr.clone();
                        }
                    }
                }
                None => hint(ui, "«Cerca in rete» trova da solo i server Ponte sulla tua rete locale."),
            }
        });

        section(ui, "Codice di abbinamento");
        glass::panel(ui, None, |ui| {
            hint(
                ui,
                "Inserisci le 6 cifre mostrate nella finestra di Ponte sul server.",
            );
            glass::field(
                ui,
                TextEdit::singleline(&mut self.form.code)
                    .font(FontId::monospace(28.0))
                    .hint_text("000 000")
                    .char_limit(7)
                    .align(Align2::CENTER_CENTER)
                    .desired_width(200.0),
            );
            if self.pairing.is_some() {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    glass::label(
                        ui,
                        RichText::new("Abbinamento con il server…").color(pal::muted()),
                    );
                });
            } else if self.cfg.is_some() && self.form.secret.len() >= 16 {
                hint(
                    ui,
                    "Questo PC è già abbinato: lascia vuoto per mantenere l'abbinamento attuale.",
                );
            }
            glass::collapse(
                ui,
                "Avanzate: incolla il codice segreto completo",
                13.0,
                |ui| {
                    glass::field(
                        ui,
                        TextEdit::singleline(&mut self.form.secret)
                            .font(TextStyle::Monospace)
                            .hint_text("codice segreto del server")
                            .desired_width(f32::INFINITY),
                    );
                },
            );
        });
    }

    fn status_view(&mut self, ui: &mut egui::Ui, update: &UpdateState) {
        let st = status::get();
        let Some(cfg) = self.cfg.clone() else { return };
        let server = cfg.mode == Mode::Server;
        let peer = match (st.peer.is_empty(), st.peer_addr.is_empty()) {
            (true, _) => "altro PC".to_string(),
            (false, true) => st.peer.clone(),
            (false, false) => format!("{} ({})", st.peer, st.peer_addr),
        };
        let ips = self.local_ips(ui);
        let hotkey = "ScrollLock (o Ctrl destro + Shift destro)";

        let (title, sub): (String, String) = match (st.phase, server) {
            (Phase::Starting, _) => ("Avvio in corso…".into(), String::new()),
            (Phase::Listening, _) => (
                "In attesa dell'altro PC".into(),
                "Sull'altro PC scegli «Client», premi «Cerca in rete» e inserisci il codice qui sotto.".into(),
            ),
            (Phase::Connecting, _) => ("Collegamento al server…".into(), st.detail.clone()),
            (Phase::Connected, true) => (
                format!("Collegato a «{peer}»"),
                if cfg.server.edge_switch && edge_switch_supported() {
                    format!(
                        "Porta il mouse oltre il bordo {} oppure premi {hotkey}.",
                        side_name(cfg.server.client_side)
                    )
                } else {
                    format!("Premi {hotkey} per passare all'altro PC.")
                },
            ),
            (Phase::Connected, false) => (
                format!("Collegato a «{peer}»"),
                "Pronto: il mouse del server può arrivare su questo PC.".into(),
            ),
            (Phase::Controlling, true) => (
                format!("Stai usando «{peer}»"),
                format!("Per tornare esci dal bordo dello schermo oppure premi {hotkey}."),
            ),
            (Phase::Controlling, false) => (
                format!("In uso da «{peer}»"),
                "Mouse e tastiera del server stanno lavorando su questo PC.".into(),
            ),
            (Phase::Error, _) => ("Si è verificato un problema".into(), st.detail.clone()),
        };

        // Scheda di stato principale
        let (color, _) = phase_badge(st.phase);
        glass::panel(ui, Some(color), |ui| {
            // Sul client vale il lato comunicato dal server, non la configurazione locale.
            let side = st
                .side
                .filter(|_| !server)
                .unwrap_or(cfg.server.client_side);
            let size = status_bridge_size(side);
            let text = |ui: &mut egui::Ui| {
                glass::label(
                    ui,
                    RichText::new(title).size(22.0).color(pal::text()).strong(),
                );
                if !sub.is_empty() {
                    glass::label(ui, RichText::new(sub).color(pal::muted()));
                }
                if let Some(rtt) = st.rtt_us {
                    glass::label(
                        ui,
                        RichText::new(format!("Latenza di rete {:.2} ms", rtt as f64 / 1000.0))
                            .color(pal::green())
                            .size(13.0),
                    );
                }
                if st.phase == Phase::Error {
                    if let Some(h) = error_hint(&st.detail) {
                        glass::label(ui, RichText::new(h).color(pal::amber()));
                    }
                    if glass::button(ui, "Riprova").clicked() && !self.preview {
                        restart();
                    }
                }
                if st.phase == Phase::Connecting
                    && (st.detail.contains("secret") || st.detail.contains("rifiutato"))
                {
                    glass::label(ui,
                        RichText::new("Il server non riconosce questo PC: apri «Impostazioni» e inserisci di nuovo il codice di abbinamento.")
                            .color(pal::amber()),
                    );
                }
            };
            if ui.ctx().viewport_rect().width() <= 480.0 {
                let (row, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), size.y), Sense::hover());
                status_bridge(
                    ui,
                    Rect::from_center_size(row.center(), size),
                    side,
                    st.phase,
                    color,
                );
                text(ui);
            } else {
                let bounds = ui.available_rect_before_wrap();
                let id = ui.make_persistent_id("status_text_height");
                let previous_height = ui.data_mut(|data| data.get_temp::<f32>(id));
                let inset = |height: f32| ((size.y - height) * 0.5).max(0.0).round();
                let text_inset = inset(previous_height.unwrap_or(size.y));
                let top = bounds.top() + text_inset;
                let left = bounds.left() + size.x + ui.spacing().item_spacing.x;
                let mut column = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("status_text")
                        .max_rect(Rect::from_min_max(pos2(left, top), bounds.max))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                text(&mut column);
                let height = column.min_rect().height();
                ui.data_mut(|data| data.insert_temp(id, height));
                if inset(height) != text_inset {
                    ui.ctx().request_discard("status illustration alignment");
                }

                let row_height = size.y.max(height);
                let art =
                    Rect::from_min_size(bounds.min + vec2(0.0, (row_height - size.y) * 0.5), size);
                status_bridge(ui, art, side, st.phase, color);
                ui.advance_cursor_after_rect(Rect::from_min_size(
                    bounds.min,
                    vec2(bounds.width(), row_height),
                ));
            }
            if let Some(program) = st
                .keys_blocked_by
                .as_deref()
                .filter(|_| server && matches!(st.phase, Phase::Connected | Phase::Controlling))
            {
                glass::label(
                    ui,
                    RichText::new(format!(
                        "«{program}» è aperto come amministratore e Windows nasconde i tasti a Ponte. Finché è in primo piano la tastiera non arriva all'altro PC: clicca un'altra finestra."
                    ))
                    .color(pal::amber()),
                );
            }
        });

        self.files_card(
            ui,
            matches!(st.phase, Phase::Connected | Phase::Controlling),
        );

        if server && !self.preview {
            let now = ui.input(|i| i.time);
            if now - self.fw_checked > 30.0 {
                self.fw_checked = now;
                crate::firewall::refresh();
            }
            firewall_card(ui);
        }

        if server {
            let waiting = matches!(st.phase, Phase::Listening | Phase::Starting);
            if waiting {
                section(ui, "Abbina un nuovo PC");
                glass::panel(ui, None, |ui| pairing_card(ui, self.preview));
            } else {
                ui.add_space(4.0);
                glass::collapse(ui, "Abbina un altro PC", 15.0, |ui| {
                    glass::panel(ui, None, |ui| pairing_card(ui, self.preview))
                });
            }
        }

        section(ui, "Dettagli");
        let ip = if ips.is_empty() {
            "non rilevato".to_string()
        } else {
            ips.join(", ")
        };
        glass::panel(ui, None, |ui| {
            let column_width = ui.available_width() - 136.0;
            egui::Grid::new("info")
                .num_columns(2)
                .min_col_width(118.0)
                .max_col_width(column_width)
                .spacing(vec2(18.0, 10.0))
                .show(ui, |ui| {
                    let k = |ui: &mut egui::Ui, t: &str| {
                        glass::label(ui, RichText::new(t).color(pal::muted()))
                    };
                    k(ui, "Ruolo");
                    glass::label(
                        ui,
                        if server {
                            "Server (mouse e tastiera)"
                        } else {
                            "Client (comandato)"
                        },
                    );
                    ui.end_row();
                    k(ui, "Questo PC");
                    glass::label(ui, cfg.display_name());
                    ui.end_row();
                    k(ui, "Indirizzo IP");
                    glass::label(ui, RichText::new(ip).monospace());
                    ui.end_row();
                    if server {
                        k(ui, "Porta");
                        let configured = cfg
                            .server
                            .listen
                            .rsplit(':')
                            .next()
                            .unwrap_or("24800")
                            .to_string();
                        match st.listen_port {
                            Some(p) if p.to_string() != configured => glass::label(
                                ui,
                                RichText::new(format!("{p}  (la {configured} era occupata)"))
                                    .color(pal::amber()),
                            ),
                            Some(p) => glass::label(ui, p.to_string()),
                            None => glass::label(ui, configured),
                        };
                        ui.end_row();
                        k(ui, "Altro PC");
                        glass::label(ui, format!("lato {}", side_name(cfg.server.client_side)));
                        ui.end_row();
                    } else {
                        k(ui, "Server");
                        glass::label(
                            ui,
                            if st.peer.is_empty() {
                                cfg.server_addr()
                            } else {
                                format!("{}  ·  {}", st.peer, cfg.server_addr())
                            },
                        );
                        ui.end_row();
                    }
                    k(ui, "Codice segreto");
                    ui.horizontal_wrapped(|ui| {
                        ui.set_max_width(column_width);
                        let shown = if self.show_secret {
                            cfg.secret.clone()
                        } else {
                            format!("{}…", cfg.secret.chars().take(6).collect::<String>())
                        };
                        glass::draw_label(
                            ui,
                            egui::Label::new(RichText::new(shown).monospace()).wrap(),
                        );
                        if glass::small_button(
                            ui,
                            if self.show_secret {
                                "Nascondi"
                            } else {
                                "Mostra"
                            },
                        )
                        .clicked()
                        {
                            self.show_secret = !self.show_secret;
                        }
                        let label = if self.just_copied(ui) {
                            "Copiato!"
                        } else {
                            "Copia"
                        };
                        if glass::small_button(ui, label).clicked() {
                            self.copy(ui, &cfg.secret);
                        }
                    });
                    ui.end_row();
                    k(ui, "Appunti");
                    glass::label(
                        ui,
                        if cfg.clipboard.enabled {
                            "testo e immagini condivisi"
                        } else {
                            "non condivisi"
                        },
                    );
                    ui.end_row();
                    k(ui, "Avvio automatico");
                    let mut on = cfg.autostart;
                    if glass::toggle(ui, &mut on, "all'accesso, con la finestra ridotta").changed()
                    {
                        self.set_autostart(on);
                    }
                    ui.end_row();
                    #[cfg(target_os = "linux")]
                    if self.glass == vetro::State::Available && self.glass_declined {
                        k(ui, "Finestra di vetro");
                        ui.vertical(|ui| {
                            if glass::small_button(ui, "Installa l'estensione").clicked() {
                                self.install_glass();
                            }
                            self.glass_failure(ui);
                        });
                        ui.end_row();
                    }
                });
        });

        ui.add_space(4.0);
        glass::collapse(ui, "Registro attività", 15.0, |ui| {
            Frame::new()
                .fill(pal::well())
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .max_height(200.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            let logs = status::logs();
                            if logs.is_empty() {
                                glass::label(
                                    ui,
                                    RichText::new("Nessun evento.").color(pal::muted()),
                                );
                            }
                            for (lvl, line) in logs {
                                let c = match lvl {
                                    log::Level::Error => pal::red(),
                                    log::Level::Warn => pal::amber(),
                                    _ => pal::muted(),
                                };
                                glass::label(
                                    ui,
                                    RichText::new(line).monospace().size(12.5).color(c),
                                );
                            }
                        });
                });
        });

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if glass::button(ui, "Impostazioni").clicked() {
                self.view = View::Setup;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if glass::button(ui, "Esci").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
        hint(
            ui,
            "Chiudendo la finestra la condivisione si ferma: riducila a icona per lasciarla attiva.",
        );
        ui.add_space(6.0);
        self.update_footer(ui, update);
    }

    fn files_card(&mut self, ui: &mut egui::Ui, peer_connected: bool) {
        if let Some(rx) = &self.file_send {
            let result = match rx.try_recv() {
                Ok(result) => Some(result.map(|count| format!("{count} file inviati"))),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Some(Err(anyhow!("invio interrotto")))
                }
                Err(crossbeam_channel::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.file_send = None;
                self.file_result = Some(result);
            }
        }

        let connected = if self.preview {
            peer_connected
        } else {
            crate::files::connected()
        };
        let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        let dropped = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        if !dropped.is_empty() && self.file_send.is_none() && !self.preview {
            let paths = dropped
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect();
            self.start_file_send(crate::files::send(paths));
        }

        section(ui, "Trasferisci file");
        glass::panel(ui, (hovering && connected).then_some(pal::cyan()), |ui| {
            if self.file_send.is_some() {
                glass::label(ui, "Invio in corso…");
            } else if connected {
                glass::label(
                    ui,
                    if self.native_wayland {
                        "Copia i file dal gestore file e premi «Invia file copiati»."
                    } else {
                        "Trascina qui i file da inviare all'altro PC."
                    },
                );
                hint(
                    ui,
                    format!(
                        "Fino a {} file, {} MiB in totale.",
                        crate::files::MAX_FILES,
                        crate::files::MAX_MIB
                    ),
                );
            } else if peer_connected {
                hint(ui, "Aggiorna Ponte sull'altro PC per inviare file.");
            } else {
                hint(ui, "Collega l'altro PC per inviare file.");
            }
            ui.horizontal_wrapped(|ui| {
                if glass::action(
                    ui,
                    "Invia file copiati",
                    connected && self.file_send.is_none(),
                    false,
                    false,
                )
                .clicked()
                    && !self.preview
                {
                    self.start_file_send(crate::files::send_copied());
                }
                if glass::button(ui, "Apri file ricevuti").clicked() && !self.preview {
                    if let Err(e) = crate::files::open_received() {
                        self.file_result = Some(Err(e));
                    }
                }
            });
            if let Some(result) = &self.file_result {
                match result {
                    Ok(message) => {
                        glass::label(ui, RichText::new(message).color(pal::green()));
                    }
                    Err(error) => {
                        glass::label(ui, RichText::new(format!("{error:#}")).color(pal::amber()));
                    }
                }
            }
            if let Some(received) = (!self.preview).then(crate::files::last_received).flatten() {
                glass::label(
                    ui,
                    RichText::new(format!(
                        "{} file ricevuti. Sposta quelli da conservare entro {} min.",
                        received.count,
                        received.minutes_left()
                    ))
                    .color(pal::amber()),
                );
            }
        });
    }

    fn start_file_send(
        &mut self,
        result: anyhow::Result<crossbeam_channel::Receiver<anyhow::Result<usize>>>,
    ) {
        self.file_result = None;
        match result {
            Ok(rx) => self.file_send = Some(rx),
            Err(error) => self.file_result = Some(Err(error)),
        }
    }
}

/// Avviso firewall sul server, con il pulsante per autorizzare la rete locale.
fn firewall_card(ui: &mut egui::Ui) {
    use crate::firewall::Status;
    let st = crate::firewall::status();
    if matches!(st, Status::Ok | Status::Unknown) {
        return;
    }
    let color = if matches!(st, Status::Failed(_)) {
        pal::red()
    } else {
        pal::amber()
    };
    glass::panel(ui, Some(color), |ui| {
        glass::label(
            ui,
            RichText::new("Il firewall potrebbe bloccare l'altro PC")
                .color(pal::text())
                .size(16.0)
                .strong(),
        );
        let what = if cfg!(windows) {
            "il firewall di Windows"
        } else {
            "ufw"
        };
        hint(
                ui,
                format!(
                    "Per ricevere il collegamento serve consentire Ponte su {what}, solo dalla rete locale. \
                     Si fa una volta sola e chiede i permessi di amministratore."
                ),
            );
        if let Status::Failed(msg) = &st {
            glass::label(ui, RichText::new(msg).color(pal::red()));
        }
        if st == Status::Applying {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                glass::label(ui, "Conferma la richiesta di autorizzazione…");
            });
        } else {
            if glass::action(ui, "Consenti in rete locale", true, true, false).clicked() {
                crate::firewall::allow_lan();
            }
        }
    });
    ui.add_space(8.0);
}

fn preview_update() -> UpdateState {
    let version = "99.0.0".to_owned();
    match std::env::var("PONTE_SCREENSHOT_UPDATE").as_deref() {
        Ok("available") => UpdateState::Available(update::Release {
            version,
            page: "https://github.com/vmatteo81/Ponte/releases".into(),
            asset_name: String::new(),
            asset_url: String::new(),
            sums_url: String::new(),
        }),
        Ok("downloading") => UpdateState::Downloading {
            version,
            done: 42,
            total: 100,
        },
        Ok("installing") => UpdateState::Installing(version),
        Ok("failed") => UpdateState::Failed("Impossibile scaricare l'aggiornamento.".into()),
        Ok("uptodate") => UpdateState::UpToDate,
        Ok("checking") => UpdateState::Checking,
        _ => UpdateState::Idle,
    }
}

fn update_modal_visible(
    state: &UpdateState,
    dismissed_version: Option<&str>,
    dismissed_failure: Option<u64>,
    failure_id: u64,
) -> bool {
    match state {
        UpdateState::Available(release) => dismissed_version != Some(release.version.as_str()),
        UpdateState::Downloading { .. } | UpdateState::Installing(_) => true,
        UpdateState::Failed(_) => dismissed_failure != Some(failure_id),
        UpdateState::Idle | UpdateState::Checking | UpdateState::UpToDate => false,
    }
}

impl App {
    fn update_footer(&mut self, ui: &mut egui::Ui, state: &UpdateState) {
        ui.horizontal(|ui| {
            hint(ui, format!("Ponte {}", update::CURRENT));
            if glass::small_button(ui, "Controlla aggiornamenti").clicked() && !self.preview {
                update::check(true);
            }
            match state {
                UpdateState::Checking => {
                    ui.add(egui::Spinner::new().size(14.0));
                    hint(ui, "Controllo in corso…");
                }
                UpdateState::UpToDate => {
                    glass::label(
                        ui,
                        RichText::new("Hai già l'ultima versione")
                            .size(13.0)
                            .color(pal::green()),
                    );
                }
                UpdateState::Available(release)
                    if self.dismissed_update.as_deref() == Some(release.version.as_str())
                        && glass::small_button(
                            ui,
                            &format!("Aggiorna alla {}", release.version),
                        )
                        .clicked() =>
                {
                    self.dismissed_update = None;
                    ui.ctx().request_repaint();
                }
                _ => {}
            }
        });
    }

    fn update_modal(&mut self, ctx: &egui::Context, state: &UpdateState, failure_id: u64) {
        if !update_modal_visible(
            state,
            self.dismissed_update.as_deref(),
            self.dismissed_update_failure,
            failure_id,
        ) {
            return;
        }

        let modal = egui::Modal::new(egui::Id::unique("aggiornamento"))
            .frame(glass::modal_frame())
            .show(ctx, |ui| {
                ui.set_width(360.0);
                let title = match state {
                    UpdateState::Available(_) => "Aggiornamento disponibile",
                    UpdateState::Failed(_) => "Aggiornamento non riuscito",
                    _ => "Aggiornamento in corso",
                };
                glass::label(
                    ui,
                    RichText::new(title).size(20.0).strong().color(pal::text()),
                );

                match state {
                    UpdateState::Available(release) => {
                        glass::label(
                            ui,
                            format!(
                                "Hai la {}, è uscita la {}",
                                update::CURRENT,
                                release.version
                            ),
                        );
                        hint(
                            ui,
                            "Ponte installa l'aggiornamento e si riavvia da solo. \
                             La condivisione si ferma per qualche secondo.",
                        );
                        if glass::action(ui, "Aggiorna ora", true, true, false).clicked()
                            && !self.preview
                        {
                            update::install(release.clone());
                        }
                        ui.horizontal(|ui| {
                            if glass::small_button(ui, "Più tardi").clicked() {
                                ui.close();
                            }
                            glass::hyperlink(ui, "Novità", &release.page);
                        });
                    }
                    UpdateState::Downloading {
                        version,
                        done,
                        total,
                    } => {
                        glass::label(ui, format!("Scaricamento della versione {version}…"));
                        let progress = if *total > 0 {
                            *done as f32 / *total as f32
                        } else {
                            0.0
                        };
                        glass::progress(ui, progress);
                    }
                    UpdateState::Installing(version) => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new());
                            glass::label(ui, format!("Installazione della versione {version}…"));
                        });
                        if cfg!(target_os = "linux") {
                            hint(
                                ui,
                                "Inserisci la password nella finestra di sistema \
                                 per completare l'installazione.",
                            );
                        }
                    }
                    UpdateState::Failed(message) => {
                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .show(ui, |ui| {
                                glass::label(ui, RichText::new(message).color(pal::red()));
                            });
                        if glass::action(ui, "Riprova", true, true, false).clicked()
                            && !self.preview
                        {
                            update::check(true);
                        }
                        if glass::small_button(ui, "Chiudi").clicked() {
                            ui.close();
                        }
                    }
                    _ => {}
                }
            });

        match state {
            UpdateState::Available(release) if modal.should_close() => {
                self.dismissed_update = Some(release.version.clone());
                ctx.request_repaint();
            }
            UpdateState::Failed(_) if modal.should_close() => {
                self.dismissed_update_failure = Some(failure_id);
                ctx.request_repaint();
            }
            _ => {}
        }
    }
}

/// Riga cliccabile di un server trovato in rete: nome e IP.
fn server_row(ui: &mut egui::Ui, f: &Found, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
    let p = ui.painter_at(rect);
    glass::choice(ui, &resp, selected);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::RadioButton,
            ui.is_enabled(),
            selected,
            format!("{} · {}", f.name, f.addr),
        )
    });
    paint_monitor(
        &p,
        pos2(rect.left() + 26.0, rect.center().y + 2.0),
        24.0,
        pal::muted(),
        pal::bg(),
    );
    let label_right = rect.right() - if selected { 96.0 } else { 14.0 };
    let label_painter = p.with_clip_rect(Rect::from_min_max(
        rect.min,
        pos2(label_right, rect.bottom()),
    ));
    glass::text(
        &label_painter,
        pos2(rect.left() + 50.0, rect.center().y - 9.0),
        Align2::LEFT_CENTER,
        &f.name,
        FontId::proportional(15.0),
        pal::text(),
    );
    glass::text(
        &label_painter,
        pos2(rect.left() + 50.0, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        &f.addr,
        FontId::monospace(12.5),
        pal::muted(),
    );
    if selected {
        glass::text(
            &p,
            pos2(rect.right() - 14.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "selezionato",
            FontId::proportional(12.5),
            pal::text(),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Codice di abbinamento in grande, cifra per cifra.
fn pairing_card(ui: &mut egui::Ui, preview: bool) {
    let (code, left) = if preview {
        ("482913".into(), Duration::from_secs(240))
    } else {
        crate::pairing::current_code()
    };
    hint(
        ui,
        "Sull'altro PC: scegli «Client», premi «Cerca in rete», seleziona questo PC e inserisci:",
    );
    let (bw, bh, gap, mid) = (46.0, 62.0, 8.0, 18.0);
    let total = 6.0 * bw + 4.0 * gap + mid;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), bh + 8.0), Sense::hover());
    let p = ui.painter();
    let mut x = rect.center().x - total / 2.0;
    for (i, ch) in code.chars().enumerate() {
        if i == 3 {
            x += mid - gap;
        }
        let r = Rect::from_min_size(pos2(x, rect.top() + 4.0), vec2(bw, bh));
        p.add(glass::inset(p, r, false, 0.0));
        glass::text(
            p,
            r.center(),
            Align2::CENTER_CENTER,
            ch,
            FontId::monospace(32.0),
            pal::text(),
        );
        x += bw + gap;
    }
    ui.vertical_centered(|ui| {
        let mins = left.as_secs().div_ceil(60);
        hint(
            ui,
            format!("Valido ancora {mins} min · cambia dopo l'uso o dopo 3 tentativi sbagliati"),
        );
        if glass::small_button(ui, "Nuovo codice").clicked() && !preview {
            crate::pairing::new_code();
        }
    });
}

fn phase_badge(phase: Phase) -> (Color32, &'static str) {
    match phase {
        Phase::Starting => (pal::muted(), "avvio"),
        Phase::Listening => (pal::amber(), "in attesa"),
        Phase::Connecting => (pal::amber(), "connessione"),
        Phase::Connected => (pal::green(), "collegato"),
        Phase::Controlling => (pal::cyan(), "attivo"),
        Phase::Error => (pal::red(), "errore"),
    }
}

/// Suggerimenti pratici per gli errori più comuni.
fn error_hint(detail: &str) -> Option<&'static str> {
    if detail.contains("sudo") {
        None // il messaggio contiene già le istruzioni
    } else if detail.contains("/dev/input") {
        Some("Esegui nel terminale:  sudo usermod -aG input $USER  poi esci e rientra nella sessione.")
    } else if detail.contains("uinput") {
        Some("Installa il pacchetto .deb di Ponte (regola udev) ed esci e rientra nella sessione.")
    } else if detail.contains("ascoltare") || detail.contains("in use") || detail.contains("10048")
    {
        Some("La porta è già usata: forse Ponte è già aperto in un'altra finestra o come servizio (systemctl --user stop ponte).")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn available(version: &str) -> UpdateState {
        UpdateState::Available(update::Release {
            version: version.into(),
            page: String::new(),
            asset_name: String::new(),
            asset_url: String::new(),
            sums_url: String::new(),
        })
    }

    #[test]
    fn update_modal_respects_dismissed_version() {
        let version = "1.2.3";
        let state = available(version);
        assert!(update_modal_visible(&state, None, None, 0));
        assert!(!update_modal_visible(&state, Some(version), None, 0));
        assert!(update_modal_visible(
            &available("1.2.4"),
            Some(version),
            None,
            0,
        ));
        assert!(update_modal_visible(
            &UpdateState::Downloading {
                version: version.into(),
                done: 0,
                total: 100
            },
            Some(version),
            None,
            0,
        ));
    }

    #[test]
    fn update_modal_shows_new_failure_after_dismissal() {
        let state = UpdateState::Failed("Errore di rete".into());
        let dismissed = Some(1);
        assert!(!update_modal_visible(&state, None, dismissed, 1));
        assert!(update_modal_visible(&state, None, dismissed, 2));
    }
}
