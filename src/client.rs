//! Client: riceve gli eventi e li inietta subito dal thread di lettura
//! (nessun passaggio intermedio = latenza minima). Tiene un cursore virtuale
//! per sapere quando l'utente esce dal bordo di ritorno.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::Sender;

use crate::clipboard::{self, Clip, ClipHandle};
use crate::config::Config;
use crate::keys::{self, KeySet};
use crate::net;
use crate::platform::{self, Injector, Rect};
use crate::protocol::{
    along_to_frac, frac_to_along, Button, Msg, Side, LEGACY_VERSION, VERSION, VERSION_WITH_FILES,
};

pub struct ClientState {
    inj: Box<dyn Injector>,
    pub side: Side,
    active: bool,
    pos: (i32, i32),
    buttons: u8,
    keys: KeySet,
}

impl ClientState {
    pub fn new(inj: Box<dyn Injector>) -> Self {
        Self {
            inj,
            side: Side::Right,
            active: false,
            pos: (0, 0),
            buttons: 0,
            keys: KeySet::default(),
        }
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Gestisce un messaggio del server. Restituisce eventuali risposte.
    pub fn handle(&mut self, msg: Msg, out: &Sender<Msg>) {
        match msg {
            Msg::Enter { along, center } => {
                let s = self.inj.screen();
                let f = along_to_frac(along);
                let ax = s.x + (f * (s.w - 1) as f64).round() as i32;
                let ay = s.y + (f * (s.h - 1) as f64).round() as i32;
                self.pos = if center {
                    s.center()
                } else {
                    // Il client entra dal lato opposto a quello in cui si trova.
                    match self.side {
                        Side::Right => (s.x, ay),
                        Side::Left => (s.right(), ay),
                        Side::Top => (ax, s.bottom()),
                        Side::Bottom => (ax, s.y),
                    }
                };
                self.active = true;
                crate::status::phase(crate::status::Phase::Controlling);
                self.inj.move_to(self.pos.0, self.pos.1);
            }
            Msg::Move { dx, dy } if self.active => self.on_move(dx as i32, dy as i32, out),
            Msg::Button { button, down } => {
                let bit = button.bit();
                if down && self.active {
                    self.buttons |= bit;
                    self.inj.button(button, true);
                } else if !down && self.buttons & bit != 0 {
                    self.buttons &= !bit;
                    self.inj.button(button, false);
                }
            }
            Msg::Wheel { dx, dy } if self.active => self.inj.wheel(dx, dy),
            Msg::Key { code, down } => {
                if keys::is_modifier(code) {
                    // I modificatori restano premuti finché il server li rilascia.
                    if down && self.active {
                        if self.keys.insert(code) {
                            self.inj.key(code, true);
                        }
                    } else if !down && self.keys.remove(code) {
                        self.inj.key(code, false);
                    }
                } else if down && self.active {
                    // Gli altri tasti si premono e rilasciano subito: la ripetizione
                    // la decide il server (ogni sua ripetizione arriva come nuova
                    // pressione), così un rilascio in ritardo sul Wi-Fi non fa
                    // scattare l'autorepeat di questo PC.
                    self.tap(code);
                }
            }
            Msg::Text { code, ch } if self.active => self.type_text(code, ch),
            Msg::Leave { .. } => {
                self.release_all();
                self.active = false;
                crate::status::phase(crate::status::Phase::Connected);
            }
            Msg::Ping(t) => {
                let _ = out.send(Msg::Pong(t));
            }
            _ => {}
        }
    }

    fn tap(&mut self, code: u16) {
        self.inj.key(code, true);
        self.inj.key(code, false);
    }

    /// Scrive `ch` col layout di questo PC: trova il tasto che lo produce,
    /// sistema temporaneamente Shift/AltGr e lo preme.
    fn type_text(&mut self, code: u16, ch: char) {
        use keys::*;
        let Some(ck) = self.inj.char_key(ch) else {
            if !self.inj.type_char(ch) {
                log::debug!("carattere {ch:?} non presente nel layout: invio il tasto {code}");
                self.tap(code);
            }
            return;
        };
        let held: Vec<u16> = self.keys.iter().collect();
        let shift_held = held
            .iter()
            .any(|k| matches!(*k, KEY_LEFTSHIFT | KEY_RIGHTSHIFT));
        let altgr_held = held.contains(&KEY_RIGHTALT);
        let release: Vec<u16> = held
            .iter()
            .copied()
            .filter(|k| match *k {
                KEY_LEFTSHIFT | KEY_RIGHTSHIFT => !ck.level.shift,
                KEY_RIGHTALT => !ck.level.altgr,
                // Ctrl/Alt (es. Ctrl+Alt usato come AltGr su Windows) e Win
                // trasformerebbero il carattere in una scorciatoia.
                _ => true,
            })
            .collect();
        let needs_juggling = release
            .iter()
            .any(|k| !matches!(*k, KEY_LEFTSHIFT | KEY_RIGHTSHIFT | KEY_RIGHTALT));
        // Dove si può scrivere Unicode diretto si evita di rilasciare Ctrl/Alt
        // (su Windows un Alt premuto e rilasciato da solo apre i menu).
        if needs_juggling && self.inj.type_char(ch) {
            return;
        }
        let mut press = Vec::new();
        if ck.level.shift && !shift_held {
            press.push(KEY_LEFTSHIFT);
        }
        if ck.level.altgr && !altgr_held {
            press.push(KEY_RIGHTALT);
        }
        for k in &release {
            self.inj.key(*k, false);
        }
        for k in &press {
            self.inj.key(*k, true);
        }
        self.tap(ck.code);
        for k in press.iter().rev() {
            self.inj.key(*k, false);
        }
        for k in release.iter().rev() {
            self.inj.key(*k, true);
        }
    }

    fn on_move(&mut self, dx: i32, dy: i32, out: &Sender<Msg>) {
        let s = self.inj.screen();
        if let Some(p) = self.inj.cursor_pos() {
            // Riallinea se nel frattempo è stato usato il mouse locale.
            self.pos = p;
        }
        let (nx, ny) = (self.pos.0 + dx, self.pos.1 + dy);
        let leave = match self.side {
            Side::Right => (nx < s.x).then(|| (ny - s.y) as f64 / (s.h - 1).max(1) as f64),
            Side::Left => (nx > s.right()).then(|| (ny - s.y) as f64 / (s.h - 1).max(1) as f64),
            Side::Top => (ny > s.bottom()).then(|| (nx - s.x) as f64 / (s.w - 1).max(1) as f64),
            Side::Bottom => (ny < s.y).then(|| (nx - s.x) as f64 / (s.w - 1).max(1) as f64),
        };
        if let Some(f) = leave {
            if self.buttons == 0 {
                self.release_all();
                self.active = false;
                crate::status::phase(crate::status::Phase::Connected);
                let _ = out.send(Msg::Leave {
                    along: frac_to_along(f),
                });
                return;
            }
        }
        let p = (nx.clamp(s.x, s.right()), ny.clamp(s.y, s.bottom()));
        if p != self.pos {
            self.pos = p;
            self.inj.move_to(p.0, p.1);
        }
    }

    /// Rilascia tutto quello che è premuto (mai tasti bloccati sul client).
    pub fn release_all(&mut self) {
        for b in Button::ALL {
            if self.buttons & b.bit() != 0 {
                self.inj.button(b, false);
            }
        }
        self.buttons = 0;
        let keys: Vec<u16> = self.keys.iter().collect();
        for k in keys {
            self.inj.key(k, false);
        }
        self.keys.clear();
    }

    pub fn reset(&mut self) {
        self.release_all();
        self.active = false;
    }
}

pub fn run(cfg: Config) -> Result<()> {
    let inj = platform::create_injector(cfg.client.screen)?;
    let screen = inj.screen();
    log::info!("schermo del client: {}x{}", screen.w, screen.h);
    let mut state = ClientState::new(inj);

    let current: Arc<Mutex<Option<Sender<Msg>>>> = Arc::new(Mutex::new(None));
    let clip = if cfg.clipboard.enabled {
        let cur = current.clone();
        clipboard::start(&cfg.clipboard, move |clip| {
            if let Some(tx) = cur.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = tx.send(crate::server::clip_msg(clip));
            }
        })
    } else {
        None
    };

    let mut addr = cfg.server_addr();
    let mut backoff = Duration::from_millis(500);
    loop {
        let started = Instant::now();
        match session(&cfg, &addr, &mut state, &current, clip.as_ref()) {
            Ok(()) => log::info!("disconnesso dal server"),
            Err(e) => {
                log::warn!("{addr}: {e:#}");
                let unreachable = format!("{e:#}").contains("non raggiungibile");
                if unreachable {
                    let host = addr
                        .rsplit_once(':')
                        .map(|(h, _)| h)
                        .unwrap_or(&addr)
                        .to_string();
                    if let Some(found) =
                        crate::discovery::rediscover(&host, cfg.client.server_name.as_deref())
                    {
                        if found != addr {
                            log::info!("server ritrovato in rete a {found}");
                            addr = found;
                            continue;
                        }
                    }
                }
                let msg = format!("{e:#}");
                crate::status::update(|s| {
                    s.phase = crate::status::Phase::Connecting;
                    s.peer.clear();
                    s.peer_addr.clear();
                    s.detail = msg;
                    s.rtt_us = None;
                });
            }
        }
        *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
        state.reset();
        if started.elapsed() > Duration::from_secs(10) {
            backoff = Duration::from_millis(500);
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

pub(crate) fn session(
    cfg: &Config,
    addr: &str,
    state: &mut ClientState,
    current: &Arc<Mutex<Option<Sender<Msg>>>>,
    clip: Option<&ClipHandle>,
) -> Result<()> {
    crate::status::update(|s| {
        if s.phase != crate::status::Phase::Connecting {
            s.phase = crate::status::Phase::Connecting;
            s.detail = format!("connessione a {addr}…");
        }
    });
    let s = state.inj.screen();
    let (mut reader, mut writer, mut server_ip) = greet(cfg, addr, s, VERSION)?;
    let mut expected = VERSION;
    let welcome =
        loop {
            match reader.read_msg() {
                Ok(welcome) => break welcome,
                Err(_) if expected > LEGACY_VERSION => {
                    // I server precedenti chiudono il socket quando ricevono una versione sconosciuta.
                    expected -= 1;
                    (reader, writer, server_ip) = greet(cfg, addr, s, expected)?;
                }
                Err(e) => return Err(e).context(
                    "il server ha rifiutato la connessione (il `secret` è identico sui due PC?)",
                ),
            }
        };
    let Msg::Welcome {
        version,
        name,
        side,
        release,
    } = welcome
    else {
        bail!("risposta inattesa dal server");
    };
    if version != expected {
        bail!("versione del protocollo diversa (server {version}, client {expected})");
    }
    state.side = side;
    let server_release = release
        .as_deref()
        .map_or_else(String::new, |v| format!(" v{v}"));
    log::info!("connesso a «{name}»{server_release} ({addr}), questo PC è a {side:?} del server");
    crate::status::update(|s| {
        s.phase = crate::status::Phase::Connected;
        s.peer = name;
        s.side = Some(side);
        s.peer_addr = server_ip;
        s.detail = addr.to_string();
    });

    let (tx, rx) = crossbeam_channel::unbounded();
    let epoch = Instant::now();
    std::thread::Builder::new()
        .name("ponte-writer".into())
        .spawn(move || net::writer_loop(writer, rx, epoch))?;
    *current.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
    let mut files = (version >= VERSION_WITH_FILES).then(|| {
        let files = crate::files::Session::new(tx.clone(), cfg.files.retention_minutes);
        files.activate();
        files
    });
    if let Some(release) = release {
        crate::update::on_server_version(&release, &cfg.update);
    }

    loop {
        let msg = reader.read_msg()?;
        let msg = if let Some(files) = &mut files {
            let Some(msg) = files.handle(msg) else {
                continue;
            };
            msg
        } else {
            msg
        };
        match msg {
            Msg::Clipboard(text) => {
                if let Some(c) = clip {
                    c.apply_remote(Clip::Text(text));
                }
            }
            Msg::ClipboardImage(png) => {
                if let Some(c) = clip {
                    c.apply_remote(Clip::Image(png));
                }
            }
            Msg::Pong(t) => {
                let rtt = (epoch.elapsed().as_micros() as u64).saturating_sub(t);
                crate::status::update(|s| s.rtt_us = Some(rtt));
            }
            msg => state.handle(msg, &tx),
        }
    }
}

fn greet(
    cfg: &Config,
    addr: &str,
    screen: Rect,
    version: u16,
) -> Result<(net::FrameReader, net::FrameWriter, String)> {
    let stream = net::connect(addr)?;
    let server_ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let (reader, mut writer) = net::handshake(stream, cfg.secret.as_bytes(), false)?;
    writer.send(Msg::Hello {
        version,
        name: cfg.display_name(),
        width: screen.w as u32,
        height: screen.h as u32,
    })?;
    Ok((reader, writer, server_ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{CharKey, Level};
    use crate::platform::Rect;
    use crossbeam_channel::unbounded;

    #[derive(Debug, PartialEq)]
    enum Ev {
        Move(i32, i32),
        Btn(Button, bool),
        Key(u16, bool),
        Wheel(i16, i16),
    }

    struct Rec(Arc<Mutex<Vec<Ev>>>, Vec<(char, CharKey)>);

    impl Injector for Rec {
        fn screen(&self) -> Rect {
            Rect {
                x: 0,
                y: 0,
                w: 1000,
                h: 500,
            }
        }
        fn cursor_pos(&self) -> Option<(i32, i32)> {
            None
        }
        fn move_to(&mut self, x: i32, y: i32) {
            self.0.lock().unwrap().push(Ev::Move(x, y));
        }
        fn button(&mut self, b: Button, d: bool) {
            self.0.lock().unwrap().push(Ev::Btn(b, d));
        }
        fn wheel(&mut self, dx: i16, dy: i16) {
            self.0.lock().unwrap().push(Ev::Wheel(dx, dy));
        }
        fn key(&mut self, c: u16, d: bool) {
            self.0.lock().unwrap().push(Ev::Key(c, d));
        }
        fn char_key(&mut self, ch: char) -> Option<CharKey> {
            self.1.iter().find(|(c, _)| *c == ch).map(|(_, k)| *k)
        }
    }

    fn setup(side: Side) -> (ClientState, Arc<Mutex<Vec<Ev>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let layout = vec![
            (
                'a',
                CharKey {
                    code: 30,
                    level: Level {
                        shift: false,
                        altgr: false,
                    },
                },
            ),
            (
                '@',
                CharKey {
                    code: 39,
                    level: Level {
                        shift: false,
                        altgr: true,
                    },
                },
            ),
        ];
        let mut s = ClientState::new(Box::new(Rec(log.clone(), layout)));
        s.side = side;
        (s, log)
    }

    #[test]
    fn enter_move_and_leave_on_left_edge() {
        let (mut c, log) = setup(Side::Right);
        let (tx, rx) = unbounded();
        c.handle(Msg::Move { dx: 5, dy: 5 }, &tx); // ignorato: non attivo
        c.handle(
            Msg::Enter {
                along: frac_to_along(0.5),
                center: false,
            },
            &tx,
        );
        assert!(c.is_active());
        c.handle(Msg::Move { dx: 10, dy: -3 }, &tx);
        c.handle(
            Msg::Key {
                code: 30,
                down: true,
            },
            &tx,
        );
        c.handle(Msg::Move { dx: -2000, dy: 0 }, &tx); // oltre il bordo sinistro
        assert!(!c.is_active());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::Move(0, 250),
                Ev::Move(10, 247),
                Ev::Key(30, true),
                Ev::Key(30, false)
            ]
        );
        match rx.try_recv().unwrap() {
            Msg::Leave { along } => assert!((along_to_frac(along) - 247.0 / 499.0).abs() < 0.01),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn clamps_inside_screen_and_no_leave_while_dragging() {
        let (mut c, log) = setup(Side::Right);
        let (tx, rx) = unbounded();
        c.handle(
            Msg::Enter {
                along: 0,
                center: true,
            },
            &tx,
        );
        c.handle(
            Msg::Button {
                button: Button::Left,
                down: true,
            },
            &tx,
        );
        c.handle(
            Msg::Move {
                dx: -5000,
                dy: 9000,
            },
            &tx,
        );
        assert!(c.is_active(), "durante il trascinamento resta sul client");
        assert!(rx.try_recv().is_err());
        assert_eq!(log.lock().unwrap().last(), Some(&Ev::Move(0, 499)));
        c.handle(Msg::Wheel { dx: 0, dy: 120 }, &tx);
        c.handle(Msg::Leave { along: 0 }, &tx); // hotkey sul server
        assert!(!c.is_active());
        assert_eq!(
            log.lock().unwrap().last(),
            Some(&Ev::Btn(Button::Left, false))
        );
    }

    #[test]
    fn enter_positions_per_side() {
        for (side, expected) in [
            (Side::Left, Ev::Move(999, 0)),
            (Side::Top, Ev::Move(0, 499)),
            (Side::Bottom, Ev::Move(0, 0)),
        ] {
            let (mut c, log) = setup(side);
            let (tx, _rx) = unbounded();
            c.handle(
                Msg::Enter {
                    along: 0,
                    center: false,
                },
                &tx,
            );
            assert_eq!(log.lock().unwrap()[0], expected);
        }
    }

    #[test]
    fn keys_are_tapped_and_modifiers_held() {
        let (mut c, log) = setup(Side::Right);
        let (tx, _rx) = unbounded();
        c.handle(
            Msg::Enter {
                along: 0,
                center: true,
            },
            &tx,
        );
        log.lock().unwrap().clear();
        let k = |code, down| Msg::Key { code, down };
        c.handle(k(42, true), &tx); // Shift
        c.handle(k(14, true), &tx); // Backspace
        c.handle(k(14, true), &tx); // ripetizione del server
        c.handle(k(14, false), &tx);
        c.handle(k(42, false), &tx);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::Key(42, true),
                Ev::Key(14, true),
                Ev::Key(14, false),
                Ev::Key(14, true),
                Ev::Key(14, false),
                Ev::Key(42, false),
            ]
        );
    }

    #[test]
    fn text_uses_local_layout_and_fixes_modifiers() {
        let (mut c, log) = setup(Side::Right);
        let (tx, _rx) = unbounded();
        c.handle(
            Msg::Enter {
                along: 0,
                center: true,
            },
            &tx,
        );
        log.lock().unwrap().clear();
        // Ctrl+Alt+ò sul server (Windows) = '@': qui serve AltGr+ò senza Ctrl/Alt.
        c.handle(
            Msg::Key {
                code: 29,
                down: true,
            },
            &tx,
        );
        c.handle(
            Msg::Key {
                code: 56,
                down: true,
            },
            &tx,
        );
        c.handle(Msg::Text { code: 40, ch: '@' }, &tx);
        // Carattere assente dal layout: si ripiega sul tasto fisico.
        c.handle(
            Msg::Text {
                code: 18, ch: '€'
            },
            &tx,
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                Ev::Key(29, true),
                Ev::Key(56, true),
                Ev::Key(29, false),
                Ev::Key(56, false),
                Ev::Key(100, true),
                Ev::Key(39, true),
                Ev::Key(39, false),
                Ev::Key(100, false),
                Ev::Key(56, true),
                Ev::Key(29, true),
                Ev::Key(18, true),
                Ev::Key(18, false),
            ]
        );
    }

    #[test]
    fn answers_ping_and_ignores_stray_releases() {
        let (mut c, log) = setup(Side::Right);
        let (tx, rx) = unbounded();
        c.handle(Msg::Ping(9), &tx);
        assert_eq!(rx.try_recv().unwrap(), Msg::Pong(9));
        c.handle(
            Msg::Key {
                code: 30,
                down: false,
            },
            &tx,
        );
        c.handle(
            Msg::Button {
                button: Button::Right,
                down: false,
            },
            &tx,
        );
        assert!(log.lock().unwrap().is_empty());
    }
}
