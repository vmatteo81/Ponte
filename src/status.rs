//! Stato del collegamento e ultime righe di log, condivisi tra il motore
//! (server/client) e l'interfaccia grafica.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Starting,
    /// Server in ascolto, nessun client.
    Listening,
    /// Client che cerca di raggiungere il server.
    Connecting,
    Connected,
    /// Mouse e tastiera stanno lavorando sull'altro PC (server) o su questo (client).
    Controlling,
    Error,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub phase: Phase,
    /// Nome dell'altro PC.
    pub peer: String,
    /// IP dell'altro PC.
    pub peer_addr: String,
    /// Dettaglio (indirizzo, messaggio d'errore, ...).
    pub detail: String,
    pub rtt_us: Option<u64>,
    /// Lato del client comunicato dal server (solo sul client).
    pub side: Option<crate::protocol::Side>,
    /// Porta TCP effettiva del server.
    pub listen_port: Option<u16>,
    /// Programma in primo piano sul server Windows che impedisce la cattura dei tasti.
    pub keys_blocked_by: Option<String>,
    warned_keys_block: Option<String>,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    phase: Phase::Starting,
    peer: String::new(),
    peer_addr: String::new(),
    detail: String::new(),
    rtt_us: None,
    side: None,
    listen_port: None,
    keys_blocked_by: None,
    warned_keys_block: None,
});
static LOGS: Mutex<VecDeque<(log::Level, String)>> = Mutex::new(VecDeque::new());
static REPAINT: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
const MAX_LOGS: usize = 300;

fn notify() {
    if let Some(f) = REPAINT.get() {
        f();
    }
}

/// L'interfaccia registra qui come farsi ridisegnare quando cambia qualcosa.
pub fn on_change(f: impl Fn() + Send + Sync + 'static) {
    let _ = REPAINT.set(Box::new(f));
}

pub fn get() -> Status {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn update(f: impl FnOnce(&mut Status)) {
    update_if(|s| {
        f(s);
        true
    });
}

#[cfg(windows)]
pub fn keys_blocked_by(program: Option<String>) {
    update_if(|s| {
        if s.keys_blocked_by == program {
            return false;
        }
        s.keys_blocked_by = program;
        true
    });
}

/// Mantiene l'avviso fino al cambio del programma bloccante, anche se il
/// controllo torna al server. Un nuovo avviso parte solo durante il controllo remoto.
fn keys_block_logs<'a>(
    warned: Option<&'a str>,
    blocked: Option<&'a str>,
    phase: Phase,
) -> (Option<&'a str>, Option<&'a str>) {
    if warned == blocked {
        return (None, None);
    }
    let started = blocked.filter(|_| phase == Phase::Controlling);
    (warned, started)
}

fn update_if(f: impl FnOnce(&mut Status) -> bool) {
    let (ended, started) = {
        let mut s = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if !f(&mut s) {
            return;
        }
        let (ended, started) = keys_block_logs(
            s.warned_keys_block.as_deref(),
            s.keys_blocked_by.as_deref(),
            s.phase,
        );
        let (ended, started) = (ended.map(str::to_owned), started.map(str::to_owned));
        if ended.is_some() || started.is_some() {
            s.warned_keys_block.clone_from(&started);
        }
        (ended, started)
    };
    if let Some(program) = ended {
        log::info!("«{program}» non blocca più la cattura dei tasti");
    }
    if let Some(program) = started {
        log::warn!(
            "«{program}» è in primo piano con privilegi più alti: Windows nasconde i tasti a Ponte"
        );
    }
    notify();
}

pub fn set(phase: Phase, peer: impl Into<String>, detail: impl Into<String>) {
    let (peer, detail) = (peer.into(), detail.into());
    update(|s| {
        if phase != Phase::Connected && phase != Phase::Controlling {
            s.rtt_us = None;
        }
        s.phase = phase;
        s.peer = peer;
        s.peer_addr.clear();
        s.detail = detail;
    });
}

/// Cambia solo la fase, mantenendo nome e dettagli.
pub fn phase(phase: Phase) {
    update(|s| s.phase = phase);
}

pub fn logs() -> Vec<(log::Level, String)> {
    LOGS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

struct Tee {
    inner: env_logger::Logger,
}

impl log::Log for Tee {
    fn enabled(&self, m: &log::Metadata) -> bool {
        self.inner.enabled(m)
    }

    fn log(&self, r: &log::Record) {
        if !self.inner.enabled(r.metadata()) {
            return;
        }
        self.inner.log(r);
        if r.level() <= log::Level::Info && r.target().starts_with("ponte") {
            let mut l = LOGS.lock().unwrap_or_else(|e| e.into_inner());
            if l.len() >= MAX_LOGS {
                l.pop_front();
            }
            l.push_back((r.level(), r.args().to_string()));
            drop(l);
            notify();
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Inizializza i log: terminale (come prima) + registro mostrato nella finestra.
pub fn init_logging(level: &str) {
    let filter = format!("{level},arboard=error,eframe=warn,egui=warn,egui_glow=warn,winit=warn,sctk=warn,calloop=warn");
    let inner = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter))
        .format_target(false)
        .build();
    let max = inner.filter();
    if log::set_boxed_logger(Box::new(Tee { inner })).is_ok() {
        log::set_max_level(max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avvisa_quando_il_blocco_inizia_durante_il_controllo() {
        let program = Some("Taskmgr.exe");
        assert_eq!(
            keys_block_logs(None, program, Phase::Controlling),
            (None, program)
        );
        assert_eq!(
            keys_block_logs(program, program, Phase::Controlling),
            (None, None)
        );
        assert_eq!(
            keys_block_logs(program, None, Phase::Controlling),
            (program, None)
        );
    }

    #[test]
    fn attende_il_passaggio_al_client_e_avvisa_una_volta() {
        let program = Some("Taskmgr.exe");
        assert_eq!(
            keys_block_logs(None, program, Phase::Connected),
            (None, None)
        );
        assert_eq!(
            keys_block_logs(None, program, Phase::Controlling),
            (None, program)
        );
        assert_eq!(
            keys_block_logs(program, program, Phase::Connected),
            (None, None)
        );
        assert_eq!(
            keys_block_logs(program, None, Phase::Connected),
            (program, None)
        );
    }

    #[test]
    fn il_cambio_di_programma_chiude_il_blocco_precedente() {
        let old = Some("Taskmgr.exe");
        let new = Some("cmd.exe");
        assert_eq!(keys_block_logs(old, new, Phase::Controlling), (old, new));
        assert_eq!(keys_block_logs(old, new, Phase::Connected), (old, None));
    }
}
