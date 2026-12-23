//! Aggiornamento automatico dalle Release di GitHub.
//!
//! Controlla l'ultima versione pubblicata; se è più recente scarica il file
//! giusto per la piattaforma, ne verifica lo SHA-256 con `SHA256SUMS.txt` e:
//! - Windows: sostituisce l'eseguibile in uso (stesso percorso, così le
//!   regole del firewall restano valide) e si riavvia;
//! - Linux: installa il `.deb` con `pkexec dpkg -i` (finestra della password
//!   di sistema) e si riavvia. App Center non viene coinvolto.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPO: &str = "vmatteo81/Ponte";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub page: String,
    pub asset_name: String,
    pub asset_url: String,
    pub sums_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading {
        version: String,
        done: u64,
        total: u64,
    },
    Installing(String),
    Failed(String),
}

struct UpdateState {
    current: State,
    failure_id: u64,
}

static STATE: Mutex<UpdateState> = Mutex::new(UpdateState {
    current: State::Idle,
    failure_id: 0,
});
static STATE_CHANGED: Condvar = Condvar::new();
struct ServerAnnouncement {
    latest: Option<(u64, u64, u64)>,
    running: bool,
}

static ANNOUNCED: Mutex<ServerAnnouncement> = Mutex::new(ServerAnnouncement {
    latest: None,
    running: false,
});

pub fn state() -> State {
    STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current
        .clone()
}

/// Identifica ogni errore anche se la GUI non vede gli stati intermedi.
pub fn state_with_failure_id() -> (State, u64) {
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    (state.current.clone(), state.failure_id)
}

fn set(s: State) {
    let finished = !busy(&s);
    {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(s, State::Failed(_)) {
            state.failure_id += 1;
        }
        state.current = s;
    }
    if finished {
        STATE_CHANGED.notify_all();
    }
    crate::status::update(|_| {}); // ridisegna la finestra
}

fn busy(state: &State) -> bool {
    matches!(
        state,
        State::Checking | State::Downloading { .. } | State::Installing(_)
    )
}

fn begin(next: State, wait: bool) -> bool {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if wait {
        state = STATE_CHANGED
            .wait_while(state, |value| busy(&value.current))
            .unwrap_or_else(|e| e.into_inner());
    } else if busy(&state.current) {
        return false;
    }
    state.current = next;
    drop(state);
    crate::status::update(|_| {});
    true
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim().trim_start_matches('v');
    let core = s.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        it.next()??,
        it.next().flatten().unwrap_or(0),
        it.next().flatten().unwrap_or(0),
    ))
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    matches!((parse_version(remote), parse_version(current)), (Some(r), Some(c)) if r > c)
}

/// Suffisso del file da scaricare per questa piattaforma.
fn asset_suffix() -> Option<&'static str> {
    if cfg!(windows) {
        Some("-windows-x64.exe")
    } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        Some("_amd64.deb")
    } else {
        None
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .user_agent(concat!("ponte-updater/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn fetch_latest() -> Result<Option<Release>> {
    fetch_release(None)
}

fn fetch_release(version: Option<&str>) -> Result<Option<Release>> {
    let lookup = match version {
        Some(version) => format!("tags/v{version}"),
        None => "latest".into(),
    };
    let url = format!("https://api.github.com/repos/{REPO}/releases/{lookup}");
    let rel: GhRelease = agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .context("impossibile contattare GitHub")?
        .body_mut()
        .read_json()?;
    release_for_platform(rel, version)
}

fn release_for_platform(rel: GhRelease, requested: Option<&str>) -> Result<Option<Release>> {
    let version = rel.tag_name.trim_start_matches('v');
    if rel.draft
        || rel.prerelease
        || !is_newer(version, CURRENT)
        || requested.is_some_and(|requested| rel.tag_name != format!("v{requested}"))
    {
        return Ok(None);
    }
    let suffix =
        asset_suffix().context("aggiornamento automatico non disponibile su questa piattaforma")?;
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.ends_with(suffix))
        .with_context(|| format!("la release {} non contiene il file {suffix}", rel.tag_name))?;
    let sums = rel
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .context("SHA256SUMS.txt assente dalla release")?;
    Ok(Some(Release {
        version: version.to_string(),
        page: rel.html_url,
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        sums_url: sums.browser_download_url.clone(),
    }))
}

/// Controlla se c'è una nuova versione (in background). Con `manual` gli
/// errori vengono mostrati; il controllo automatico fallisce in silenzio.
pub fn check(manual: bool) {
    if !begin(State::Checking, false) {
        return;
    }
    std::thread::spawn(move || report_check(fetch_latest(), manual));
}

fn report_check(result: Result<Option<Release>>, manual: bool) {
    match result {
        Ok(Some(r)) => {
            log::info!("nuova versione disponibile: {}", r.version);
            set(State::Available(r));
        }
        Ok(None) => set(if manual { State::UpToDate } else { State::Idle }),
        Err(e) => {
            log::debug!("controllo aggiornamenti: {e:#}");
            set(if manual {
                State::Failed(format!("{e:#}"))
            } else {
                State::Idle
            });
        }
    }
}

fn announced_version(version: &str, current: &str) -> Option<(u64, u64, u64)> {
    let (major, minor, patch) = parse_version(version)?;
    (version == format!("{major}.{minor}.{patch}") && is_newer(version, current))
        .then_some((major, minor, patch))
}

/// Il server fornisce soltanto la versione. L'asset e il checksum arrivano da GitHub.
pub fn on_server_version(version: &str, config: &crate::config::UpdateConfig) {
    if !config.auto_check {
        return;
    }
    let Some(newer) = announced_version(version, CURRENT) else {
        return;
    };
    let mut last = ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
    if last.latest.is_some_and(|previous| previous >= newer) {
        return;
    }
    last.latest = Some(newer);
    if last.running {
        return;
    }
    last.running = true;
    drop(last);

    let install = config.follow_server;
    std::thread::spawn(move || {
        let mut current = newer;
        loop {
            let (major, minor, patch) = current;
            let version = format!("{major}.{minor}.{patch}");
            check_server_release(&version, install);

            let mut last = ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(newer) = last.latest.filter(|&version| version > current) {
                current = newer;
            } else {
                last.running = false;
                break;
            }
        }
    });
}

fn check_server_release(version: &str, install: bool) {
    begin(State::Checking, true);
    if !install {
        report_check(fetch_latest(), false);
        return;
    }
    match fetch_release(Some(version)) {
        Ok(Some(release)) => {
            set(State::Downloading {
                version: release.version.clone(),
                done: 0,
                total: 0,
            });
            install_and_restart(release);
        }
        Ok(None) => set(State::Failed(format!(
            "versione {version} del server non disponibile come release stabile"
        ))),
        Err(e) => set(State::Failed(format!(
            "impossibile verificare la versione {version} del server: {e:#}"
        ))),
    }
}

/// Controllo all'avvio e poi periodico.
pub fn spawn_periodic() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        loop {
            if matches!(state(), State::Idle | State::UpToDate) {
                check(false);
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

fn expected_sha(sums_url: &str, name: &str) -> Result<String> {
    let text = agent().get(sums_url).call()?.body_mut().read_to_string()?;
    text.lines()
        .find_map(|l| {
            let mut parts = l.split_whitespace();
            let (hash, file) = (parts.next()?, parts.next()?);
            (file.trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
        })
        .with_context(|| format!("{name} non presente in SHA256SUMS.txt"))
}

fn download(rel: &Release) -> Result<(tempfile::TempDir, PathBuf)> {
    let want = expected_sha(&rel.sums_url, &rel.asset_name)?;
    let filename = Path::new(&rel.asset_name);
    if filename.file_name() != Some(filename.as_os_str()) {
        bail!("nome del file di aggiornamento non valido");
    }
    let dir = tempfile::Builder::new().prefix("ponte-update-").tempdir()?;
    let path = dir.path().join(filename);
    let mut resp = agent()
        .get(&rel.asset_url)
        .call()
        .context("download non riuscito")?;
    let total = resp.body().content_length().unwrap_or(0);
    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create_new(&path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        done += n as u64;
        set(State::Downloading {
            version: rel.version.clone(),
            done,
            total,
        });
    }
    file.flush()?;
    drop(file);
    let got = hex::encode(hasher.finalize());
    if got != want {
        bail!("il file scaricato è corrotto (SHA-256 diverso): riprova");
    }
    Ok((dir, path))
}

/// Scarica e installa la release, poi riavvia Ponte.
pub fn install(rel: Release) {
    if begin(
        State::Downloading {
            version: rel.version.clone(),
            done: 0,
            total: 0,
        },
        false,
    ) {
        std::thread::spawn(move || install_and_restart(rel));
    }
}

fn install_and_restart(rel: Release) {
    let result = download(&rel).and_then(|(dir, path)| {
        set(State::Installing(rel.version.clone()));
        let exe = apply_download(dir, &path)?;
        log::info!("aggiornato alla versione {}: riavvio", rel.version);
        crate::instance::restart_with(exe).context("impossibile riavviare Ponte aggiornato")
    });
    if let Err(e) = result {
        log::error!("aggiornamento non riuscito: {e:#}");
        set(State::Failed(format!("{e:#}")));
    }
}

fn apply_download(dir: tempfile::TempDir, path: &Path) -> Result<PathBuf> {
    let result = apply(path);
    if result.is_err() && cfg!(target_os = "linux") {
        // Il messaggio di errore può indicare il percorso da installare a mano.
        let _ = dir.keep();
    }
    result
}

/// Applica il file scaricato e restituisce l'eseguibile da avviare.
#[cfg(windows)]
fn apply(downloaded: &Path) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let old = old_path(&exe);
    let _ = std::fs::remove_file(&old);
    // Un .exe in esecuzione non si può sovrascrivere ma si può rinominare.
    std::fs::rename(&exe, &old).context("impossibile sostituire ponte.exe (cartella protetta?)")?;
    if let Err(e) = std::fs::copy(downloaded, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e).context("impossibile scrivere il nuovo ponte.exe");
    }
    let _ = std::fs::remove_file(downloaded);
    Ok(exe)
}

#[cfg(target_os = "linux")]
fn apply(downloaded: &Path) -> Result<PathBuf> {
    const INSTALLED: &str = "/usr/bin/ponte";
    let exe = std::env::current_exe()?;
    if exe != Path::new(INSTALLED) {
        bail!(
            "Ponte non è installato dal pacchetto .deb (in uso: {}). Installa il file scaricato con:  sudo apt install {}",
            exe.display(),
            downloaded.display()
        );
    }
    let status = std::process::Command::new("pkexec")
        .arg("dpkg")
        .arg("-i")
        .arg(downloaded)
        .status()
        .with_context(|| {
            format!(
                "pkexec non disponibile: esegui  sudo apt install {}",
                downloaded.display()
            )
        })?;
    if !status.success() {
        bail!("installazione annullata o non riuscita");
    }
    let _ = std::fs::remove_file(downloaded);
    Ok(PathBuf::from(INSTALLED))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn apply(_: &Path) -> Result<PathBuf> {
    bail!("aggiornamento automatico non disponibile su questa piattaforma")
}

#[cfg(windows)]
fn old_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    exe.with_file_name(name)
}

/// All'avvio: rimuove l'eseguibile precedente lasciato dall'aggiornamento.
pub fn cleanup_previous() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

/// `ponte update` da terminale: controlla e installa in modo sincrono.
pub fn update_cli() -> Result<()> {
    println!("Versione installata: {CURRENT}");
    let Some(rel) = fetch_latest()? else {
        println!("Hai già l'ultima versione.");
        return Ok(());
    };
    println!("Scarico la versione {}…", rel.version);
    let (dir, path) = download(&rel)?;
    println!("Installo…");
    apply_download(dir, &path)?;
    println!("Aggiornato alla versione {}. Riavvia Ponte.", rel.version);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.3.0"), Some((0, 3, 0)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("2.0.1-beta"), Some((2, 0, 1)));
        assert_eq!(parse_version("pippo"), None);
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.3.0"));
        assert!(!is_newer("v0.3.0", "0.3.0"));
        assert!(!is_newer("v0.2.9", "0.3.0"));
        assert!(!is_newer("boh", "0.3.0"));
    }

    #[test]
    fn server_announcements_require_a_newer_stable_version_number() {
        assert_eq!(announced_version("1.2.3", "1.2.2"), Some((1, 2, 3)));
        for invalid in [
            "1.2.2",
            "1.2.1",
            "1.3",
            "v1.3.0",
            "1.3.0-beta",
            "1.3.0+build",
            "../latest",
        ] {
            assert_eq!(announced_version(invalid, "1.2.2"), None, "{invalid}");
        }
    }

    #[test]
    fn server_updates_require_the_exact_published_release_and_checksum() {
        let Some(suffix) = asset_suffix() else { return };
        let fixture = |tag: &str, draft, prerelease, checksum| {
            let mut assets = vec![GhAsset {
                name: format!("ponte{suffix}"),
                browser_download_url: "https://example.test/ponte".into(),
            }];
            if checksum {
                assets.push(GhAsset {
                    name: "SHA256SUMS.txt".into(),
                    browser_download_url: "https://example.test/sums".into(),
                });
            }
            GhRelease {
                tag_name: tag.into(),
                html_url: "https://example.test/release".into(),
                draft,
                prerelease,
                assets,
            }
        };
        let requested = Some("99.1.2");
        let release = release_for_platform(fixture("v99.1.2", false, false, true), requested)
            .unwrap()
            .unwrap();
        assert_eq!(release.version, "99.1.2");
        assert_eq!(release.sums_url, "https://example.test/sums");
        for release in [
            fixture("v99.1.3", false, false, true),
            fixture("v99.1.2", true, false, true),
            fixture("v99.1.2", false, true, true),
        ] {
            assert!(release_for_platform(release, requested).unwrap().is_none());
        }
        assert!(release_for_platform(fixture("v99.1.2", false, false, false), requested).is_err());
    }
}
