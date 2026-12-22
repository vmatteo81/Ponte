//! Estensione GNOME «Vetro di Ponte»: sfoca lo schermo dietro la finestra.
//! GNOME 50 non lo permette alle app, quindi Ponte porta con sé l'estensione,
//! la propone al primo avvio e la installa nella cartella dell'utente.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

const UUID: &str = "ponte-vetro@ponte.local";
const FILES: [(&str, &str); 2] = [
    (
        "metadata.json",
        include_str!("../gnome-extension/ponte-vetro@ponte.local/metadata.json"),
    ),
    (
        "extension.js",
        include_str!("../gnome-extension/ponte-vetro@ponte.local/extension.js"),
    ),
];
/// Versione di GNOME Shell per cui è scritta l'estensione.
const GNOME: &str = "50";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Sta sfocando: Ponte può essere trasparente.
    Active,
    /// Installata: GNOME la carica al prossimo accesso.
    Pending,
    /// Si può installare.
    Available,
    /// Questo desktop non la supporta.
    Unsupported,
}

pub fn state() -> State {
    if active() {
        State::Active
    } else if session_file("ponte-vetro-installato").is_some_and(|f| f.exists()) {
        State::Pending
    } else if supported() {
        State::Available
    } else {
        State::Unsupported
    }
}

/// L'estensione tiene un file nella cartella di sessione finché è attiva.
fn active() -> bool {
    std::env::var("PONTE_BLUR").as_deref() == Ok("1")
        || session_file("ponte-vetro").is_some_and(|f| f.exists())
}

/// File che spariscono quando si esce dalla sessione.
fn session_file(name: &str) -> Option<PathBuf> {
    Some(Path::new(&std::env::var_os("XDG_RUNTIME_DIR")?).join(name))
}

fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("GNOME"))
            && Command::new("gnome-shell")
                .arg("--version")
                .output()
                .is_ok_and(|out| is_supported_version(&String::from_utf8_lossy(&out.stdout)))
    })
}

fn is_supported_version(output: &str) -> bool {
    output
        .split_whitespace()
        .last()
        .and_then(|v| v.split('.').next())
        == Some(GNOME)
}

fn folder() -> Result<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(Path::new(&std::env::var_os("HOME")?).join(".local/share")))
        .context("cartella dell'utente non trovata")?;
    Ok(data.join("gnome-shell/extensions").join(UUID))
}

fn write_files(folder: &Path) -> Result<()> {
    std::fs::create_dir_all(folder)
        .with_context(|| format!("impossibile creare {}", folder.display()))?;
    for (name, content) in FILES {
        let path = folder.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|old| old == content) {
            continue;
        }
        std::fs::write(&path, content)
            .with_context(|| format!("impossibile scrivere {}", path.display()))?;
    }
    Ok(())
}

/// Dopo un aggiornamento di Ponte rinfresca l'estensione, se c'è già.
pub fn refresh_installed() {
    let Ok(folder) = folder() else { return };
    // Un collegamento simbolico punta ai sorgenti: non va toccato.
    if folder.is_dir() && !folder.is_symlink() {
        if let Err(e) = write_files(&folder) {
            log::warn!("estensione GNOME non aggiornata: {e:#}");
        }
    }
}

/// Installa e attiva l'estensione per l'utente corrente.
pub fn install() -> Result<()> {
    if gsettings(&["get", "org.gnome.shell", "disable-user-extensions"])? == "true" {
        bail!("le estensioni sono disattivate in GNOME: riattivale dall'app Estensioni e riprova");
    }
    write_files(&folder()?)?;
    let disabled = gsettings(&["get", "org.gnome.shell", "disabled-extensions"])?;
    if let Some(list) = without_extension(&disabled) {
        gsettings(&["set", "org.gnome.shell", "disabled-extensions", &list])?;
    }
    let enabled = gsettings(&["get", "org.gnome.shell", "enabled-extensions"])?;
    if let Some(list) = with_extension(&enabled) {
        gsettings(&["set", "org.gnome.shell", "enabled-extensions", &list])?;
    }
    // Se GNOME la conosce già parte subito, altrimenti al prossimo accesso.
    let known = Command::new("gnome-extensions")
        .args(["info", UUID])
        .output()
        .is_ok_and(|out| out.status.success());
    if !known {
        if let Some(file) = session_file("ponte-vetro-installato") {
            std::fs::write(file, "").context("cartella di sessione non scrivibile")?;
        }
    }
    log::info!("estensione GNOME installata");
    Ok(())
}

fn gsettings(args: &[&str]) -> Result<String> {
    let out = Command::new("gsettings")
        .args(args)
        .output()
        .context("gsettings non disponibile")?;
    if !out.status.success() {
        bail!(
            "impostazioni di GNOME non modificate: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Aggiunge l'estensione a una lista GVariant; `None` se c'è già.
fn with_extension(list: &str) -> Option<String> {
    let quoted = format!("'{UUID}'");
    if list.contains(&quoted) {
        return None;
    }
    let items = list.strip_prefix("@as ").unwrap_or(list);
    let items = items.strip_prefix('[')?.strip_suffix(']')?.trim();
    Some(if items.is_empty() {
        format!("[{quoted}]")
    } else {
        format!("[{items}, {quoted}]")
    })
}

/// Toglie l'estensione da una lista GVariant; `None` se non c'era.
fn without_extension(list: &str) -> Option<String> {
    let quoted = format!("'{UUID}'");
    if !list.contains(&quoted) {
        return None;
    }
    let items: Vec<_> = list
        .strip_prefix('[')?
        .strip_suffix(']')?
        .split(", ")
        .filter(|item| *item != quoted)
        .collect();
    Some(format!("[{}]", items.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_lists() {
        let ours = format!("['{UUID}']");
        assert_eq!(with_extension("@as []").as_deref(), Some(ours.as_str()));
        assert_eq!(
            with_extension("['a@b', 'c@d']"),
            Some(format!("['a@b', 'c@d', '{UUID}']"))
        );
        assert_eq!(with_extension(&ours), None);
        assert_eq!(with_extension("non una lista"), None);

        assert_eq!(without_extension("['a@b']"), None);
        assert_eq!(without_extension(&ours).as_deref(), Some("[]"));
        assert_eq!(
            without_extension(&format!("['a@b', '{UUID}', 'c@d']")).as_deref(),
            Some("['a@b', 'c@d']")
        );
    }

    #[test]
    fn only_the_tested_gnome_version() {
        assert!(is_supported_version("GNOME Shell 50.1\n"));
        assert!(!is_supported_version("GNOME Shell 49.3\n"));
        assert!(!is_supported_version("GNOME Shell 51.beta\n"));
        assert!(!is_supported_version(""));
        assert!(FILES[0].1.contains(&format!("\"{GNOME}\"")));
        assert!(FILES[0].1.contains(UUID));
    }
}
