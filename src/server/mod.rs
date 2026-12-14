pub mod engine;

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use anyhow::{bail, Context, Result};

use crate::clipboard::{self, Clip, ClipHandle};
use crate::config::Config;
use crate::net;
use crate::platform;
use crate::protocol::{
    Msg, LEGACY_VERSION, VERSION, VERSION_WITH_FILES, VERSION_WITH_SERVER_RELEASE,
};
use engine::{ClientLink, Engine, Settings};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn run(cfg: Config) -> Result<()> {
    let slot: Arc<OnceLock<Arc<Engine>>> = Arc::new(OnceLock::new());
    let platform = platform::start_server_capture(slot.clone())?;
    let settings = Settings {
        side: cfg.server.client_side,
        edge_switch: cfg.server.edge_switch,
        hotkeys: cfg.hotkey_codes()?,
        speed: cfg.server.pointer_speed,
        accel: cfg.server.pointer_accel,
        lock_while_dragging: cfg.server.lock_while_dragging,
    };
    let engine = Arc::new(Engine::new(platform, settings));
    let _ = slot.set(engine.clone());

    let clip = if cfg.clipboard.enabled {
        let e = engine.clone();
        clipboard::start(&cfg.clipboard, move |clip| e.send(clip_msg(clip)))
    } else {
        None
    };

    let listener = bind_with_fallback(&cfg.server.listen)?;
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(crate::protocol::DEFAULT_PORT);
    let ip = crate::discovery::local_ip().unwrap_or_else(|| "?".into());
    crate::status::set(crate::status::Phase::Listening, "", format!("{ip}:{port}"));
    crate::status::update(|s| s.listen_port = Some(port));
    crate::discovery::spawn_responder(cfg.display_name(), port);
    crate::pairing::current_code();
    log::info!(
        "server «{}» in ascolto su {} — client a {:?}, hotkey {:?}",
        cfg.display_name(),
        listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default(),
        cfg.server.client_side,
        cfg.server.hotkeys
    );
    let secret = Arc::new(cfg.secret.clone().into_bytes());
    let name = Arc::new(cfg.display_name());
    let side = cfg.server.client_side;
    let retention_minutes = cfg.files.retention_minutes;
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                log::warn!("accept fallita: {e}");
                continue;
            }
        };
        let (engine, clip, secret, name) =
            (engine.clone(), clip.clone(), secret.clone(), name.clone());
        std::thread::Builder::new()
            .name("ponte-conn".into())
            .spawn(move || {
                let peer = stream
                    .peer_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                if let Err(e) = handle_conn(
                    stream,
                    &engine,
                    clip.as_ref(),
                    &secret,
                    &name,
                    side,
                    retention_minutes,
                ) {
                    log::warn!("connessione {peer}: {e:#}");
                }
            })?;
    }
    Ok(())
}

/// Apre la porta configurata; se è occupata riprova per un paio di secondi
/// (riavvio dopo un aggiornamento) e poi passa alle porte successive.
/// La porta effettiva viene annunciata dalla ricerca in rete.
fn bind_with_fallback(listen: &str) -> Result<TcpListener> {
    use std::io::ErrorKind::AddrInUse;
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().context("porta non valida in `listen`")?,
        ),
        None => (listen.to_string(), crate::protocol::DEFAULT_PORT),
    };
    for attempt in 0..8 {
        match TcpListener::bind((host.as_str(), port)) {
            Ok(l) => return Ok(l),
            Err(e) if e.kind() == AddrInUse && attempt < 7 => {
                std::thread::sleep(std::time::Duration::from_millis(250))
            }
            Err(e) if e.kind() == AddrInUse => break,
            Err(e) => return Err(e).with_context(|| format!("impossibile ascoltare su {listen}")),
        }
    }
    let (_, last) = crate::firewall::TCP_PORTS;
    for p in port.saturating_add(1)..=last.max(port.saturating_add(10)) {
        if let Ok(l) = TcpListener::bind((host.as_str(), p)) {
            log::warn!(
                "la porta {port} è occupata da un altro programma (Synergy o Barrier?): uso la {p}"
            );
            return Ok(l);
        }
    }
    anyhow::bail!(
        "porte {port}-{last} tutte occupate: chiudi il programma che le usa \
         (forse Synergy o Barrier) oppure cambia `listen` nella configurazione"
    )
}

pub(crate) fn clip_msg(clip: Clip) -> Msg {
    match clip {
        Clip::Text(t) => Msg::Clipboard(t),
        Clip::Image(png) => Msg::ClipboardImage(png),
    }
}

pub(crate) fn handle_conn(
    stream: TcpStream,
    engine: &Engine,
    clip: Option<&ClipHandle>,
    secret: &[u8],
    name: &str,
    side: crate::protocol::Side,
    retention_minutes: u32,
) -> Result<()> {
    let peer = stream.peer_addr()?;
    let mut stream = stream;
    net::tune(&stream)?;
    if let net::Incoming::Pair = net::read_magic(&mut stream)? {
        return crate::pairing::serve(stream, &String::from_utf8_lossy(secret), name);
    }
    let close_handle = stream.try_clone()?;
    let (mut reader, mut writer) = net::handshake(stream, secret, true)?;
    let hello = reader
        .read_msg()
        .context("autenticazione fallita: il `secret` del client è diverso?")?;
    let Msg::Hello {
        version,
        name: client_name,
        width,
        height,
    } = hello
    else {
        bail!("il client non ha inviato Hello");
    };
    if !(LEGACY_VERSION..=VERSION).contains(&version) {
        bail!("versione del protocollo diversa (client {version}, server {VERSION})");
    }
    writer.send(Msg::Welcome {
        version,
        name: name.to_string(),
        side,
        release: (version >= VERSION_WITH_SERVER_RELEASE)
            .then(|| crate::update::CURRENT.to_string()),
    })?;
    log::debug!("handshake ok con {peer}");

    let (tx, rx) = crossbeam_channel::unbounded();
    let epoch = Instant::now();
    std::thread::Builder::new()
        .name("ponte-writer".into())
        .spawn(move || net::writer_loop(writer, rx, epoch))?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut files = (version >= VERSION_WITH_FILES)
        .then(|| crate::files::Session::new(tx.clone(), retention_minutes));
    engine.attach(
        ClientLink {
            id,
            tx,
            addr: peer.ip().to_string(),
            name: client_name,
            width,
            height,
            stream: Some(close_handle),
        },
        files.as_ref(),
    );

    let result = loop {
        let msg = match reader.read_msg() {
            Ok(msg) => msg,
            Err(e) => break Err(e),
        };
        let msg = if let Some(files) = &mut files {
            let Some(msg) = files.handle(msg) else {
                continue;
            };
            msg
        } else {
            msg
        };
        match msg {
            Msg::Leave { along } => engine.client_left(id, along),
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
            Msg::Ping(t) => engine.send_to(id, Msg::Pong(t)),
            Msg::Pong(t) => {
                let rtt = (epoch.elapsed().as_micros() as u64).saturating_sub(t);
                log::trace!("latenza andata/ritorno {rtt} µs");
                crate::status::update(|s| s.rtt_us = Some(rtt));
            }
            Msg::FileChunk { .. } | Msg::FileAck { .. } => {
                break Err(anyhow::anyhow!(
                    "il peer deve aggiornare Ponte per trasferire file"
                ));
            }
            other => log::debug!("messaggio inatteso dal client: {other:?}"),
        }
    };
    drop(files);
    engine.detach(id);
    result.map_err(|e| e.context("connessione chiusa"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_port_falls_back_to_next() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = busy.local_addr().unwrap().port();
        if port > 65000 {
            return; // nessuno spazio per le porte successive
        }
        let got = bind_with_fallback(&format!("127.0.0.1:{port}")).unwrap();
        let got = got.local_addr().unwrap().port();
        // Una porta diversa e libera tra le successive (altre possono essere già in uso).
        assert!(
            got > port && got <= port + 10,
            "porta {port} occupata, scelta {got}"
        );
        drop(busy);
    }
}
