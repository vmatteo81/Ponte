//! Posizione del cursore su KDE Plasma Wayland.
//! Wayland non la rivela ai programmi, ma uno script dentro KWin la conosce:
//! Ponte lo carica via D-Bus e ne riceve le segnalazioni ai bordi del desktop.
//! Il server ne usa il cursore, il client la disposizione degli schermi.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;

use anyhow::{Context, Result};
use zbus::blocking::{connection, fdo::DBusProxy, Connection};

use super::Rect;

const KWIN: &str = "org.kde.KWin";
const SCRIPT_NAME: &str = "ponte-cursor";
const OBJECT_PATH: &str = "/it/ponte/Cursor";
const LOAD_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub pos: (i32, i32),
    pub bounds: Rect,
}

static LAST: Mutex<Option<Report>> = Mutex::new(None);
static ANNOUNCED: AtomicBool = AtomicBool::new(false);

fn set(report: Option<Report>) {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = report;
}

/// Ultima segnalazione di KWin. Lontano dai bordi la posizione può essere
/// vecchia, ma non risulta mai su un bordo.
pub fn last() -> Option<Report> {
    *LAST.lock().unwrap_or_else(|e| e.into_inner())
}

/// La sessione è KDE Plasma su Wayland?
pub fn is_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| is_kde(&v))
}

fn is_kde(desktop: &str) -> bool {
    desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"))
}

fn parse(text: &str) -> Option<Report> {
    let n = text
        .split(' ')
        .map(|v| v.parse().ok())
        .collect::<Option<Vec<i32>>>()?;
    let [px, py, x, y, w, h] = n[..] else {
        return None;
    };
    (w > 0 && h > 0).then_some(Report {
        pos: (px, py),
        bounds: Rect { x, y, w, h },
    })
}

fn script(destination: &str) -> String {
    include_str!("kwin-cursor.js").replace("@DESTINATION@", destination)
}

struct Receiver;

#[zbus::interface(name = "it.ponte.Cursor")]
impl Receiver {
    #[zbus(name = "Report")]
    fn report(&self, text: &str) {
        let Some(report) = parse(text) else {
            log::debug!("segnalazione di KWin non valida: {text}");
            return;
        };
        set(Some(report));
        if !ANNOUNCED.swap(true, Ordering::Relaxed) {
            log::info!("KDE Wayland: cursore e schermi letti da KWin");
        }
    }
}

/// Avvia (una volta sola) il thread che tiene lo script caricato in KWin.
pub fn start() {
    static START: Once = Once::new();
    START.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("ponte-kwin".into())
            .spawn(|| {
                if let Err(e) = run() {
                    set(None);
                    log::warn!(
                        "KDE Wayland: cursore e schermi non leggibili, per passare usa la hotkey: {e:#}"
                    );
                }
            });
        if let Err(e) = spawned {
            log::warn!("KDE Wayland: cursore e schermi non leggibili: {e}");
        }
    });
}

fn run() -> Result<()> {
    let conn = connection::Builder::session()?
        .serve_at(OBJECT_PATH, Receiver)?
        .build()
        .context("bus di sessione")?;
    let destination = conn
        .unique_name()
        .context("nome D-Bus assente")?
        .to_string();

    let mut file = tempfile::Builder::new()
        .prefix("ponte-")
        .suffix(".js")
        .tempfile()
        .context("file dello script")?;
    file.write_all(script(&destination).as_bytes())?;
    file.flush()?;
    let path = file.path().to_str().context("percorso non UTF-8")?;

    // Iscrizione prima del controllo: così non si perde un avvio di KWin.
    let dbus = DBusProxy::new(&conn)?;
    let changes = dbus.receive_name_owner_changed_with_args(&[(0, KWIN)])?;
    if dbus.name_has_owner(KWIN.try_into()?)? {
        load_with_retry(&conn, path);
    }
    for change in changes {
        set(None);
        ANNOUNCED.store(false, Ordering::Relaxed);
        if change.args()?.new_owner().is_some() {
            load_with_retry(&conn, path);
        }
    }
    anyhow::bail!("collegamento D-Bus chiuso")
}

/// Appena avviato, KWin può non avere ancora pronto il servizio degli script.
fn load_with_retry(conn: &Connection, path: &str) {
    for attempt in 1..=LOAD_ATTEMPTS {
        match load(conn, path) {
            Ok(()) => return,
            Err(e) if attempt == LOAD_ATTEMPTS => {
                log::warn!("KWin non ha caricato lo script, per passare usa la hotkey: {e:#}")
            }
            Err(e) => {
                log::debug!("script KWin, tentativo {attempt}: {e:#}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

fn load(conn: &Connection, path: &str) -> Result<()> {
    let scripting = |method: &str, args: &[&str]| {
        let iface = Some("org.kde.kwin.Scripting");
        match args {
            [a, b] => conn.call_method(Some(KWIN), "/Scripting", iface, method, &(*a, *b)),
            _ => conn.call_method(Some(KWIN), "/Scripting", iface, method, &args[0]),
        }
    };
    // Toglie lo script lasciato da un'esecuzione precedente.
    scripting("unloadScript", &[SCRIPT_NAME])?;
    let id: i32 = scripting("loadScript", &[path, SCRIPT_NAME])?
        .body()
        .deserialize()?;
    anyhow::ensure!(id >= 0, "script rifiutato");
    conn.call_method(
        Some(KWIN),
        format!("/Scripting/Script{id}"),
        Some("org.kde.kwin.Script"),
        "run",
        &(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_kde() {
        assert!(is_kde("KDE"));
        assert!(is_kde("ubuntu:KDE"));
        assert!(!is_kde("ubuntu:GNOME"));
        assert!(!is_kde(""));
    }

    #[test]
    fn parses_reports() {
        assert_eq!(
            parse("-1920 540 -1920 0 3840 1080"),
            Some(Report {
                pos: (-1920, 540),
                bounds: Rect {
                    x: -1920,
                    y: 0,
                    w: 3840,
                    h: 1080
                },
            })
        );
        for bad in [
            "",
            "1 2 3",
            "1 2 0 0 0 0",
            "a 2 0 0 10 10",
            "1 2 0 0 10 10 7",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn script_targets_our_connection() {
        let s = script(":1.42");
        assert!(s.contains("\":1.42\"") && !s.contains('@'));
        assert!(s.contains(OBJECT_PATH));
    }
}
