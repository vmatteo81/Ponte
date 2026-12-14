//! Trasferimenti di file sul collegamento autenticato. Ogni blocco aspetta
//! una conferma, così nella coda di rete resta spazio per mouse e tastiera.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{Receiver, Sender};

use crate::protocol::{Msg, FILE_CHUNK_SIZE};

pub const MAX_MIB: usize = 16;
pub const MAX_FILES: usize = 32;
const MAX_BYTES: usize = MAX_MIB * 1024 * 1024;
const MAX_NAME: usize = 255;
const MAX_BATCH: usize = MAX_BYTES + 2 + MAX_FILES * (6 + MAX_NAME);
const ACK_TIMEOUT: Duration = Duration::from_secs(8);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(5);
const SUFFIX_LENGTH: usize = 12;

static ACTIVE: Mutex<Option<Weak<Outgoing>>> = Mutex::new(None);
static LAST_RECEIVED: Mutex<Option<Received>> = Mutex::new(None);

#[derive(Clone)]
pub struct Received {
    pub count: usize,
    folder: PathBuf,
    expires: u64,
}

impl Received {
    pub fn minutes_left(&self) -> u64 {
        self.expires.saturating_sub(unix_seconds()).div_ceil(60)
    }
}

struct Outgoing {
    tx: Sender<Msg>,
    acks: Receiver<u32>,
    ack_id: Mutex<Option<u64>>,
    busy: AtomicBool,
}

pub struct Session {
    outgoing: Arc<Outgoing>,
    acks: Sender<u32>,
    incoming: Option<Incoming>,
    retention_minutes: u32,
}

struct Incoming {
    id: u64,
    total: u32,
    data: Vec<u8>,
}

impl Session {
    pub fn new(tx: Sender<Msg>, retention_minutes: u32) -> Self {
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        Self {
            outgoing: Arc::new(Outgoing {
                tx,
                acks: ack_rx,
                ack_id: Mutex::new(None),
                busy: AtomicBool::new(false),
            }),
            acks: ack_tx,
            incoming: None,
            retention_minutes,
        }
    }

    pub fn activate(&self) {
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&self.outgoing));
    }

    pub fn handle(&mut self, msg: Msg) -> Option<Msg> {
        let retention_minutes = self.retention_minutes;
        self.handle_with(msg, |batch| {
            let root = received_root()?;
            fs::create_dir_all(&root)?;
            let received = save(batch, &root, retention_minutes)?;
            log::info!(
                "{} file ricevuti in {}",
                received.count,
                received.folder.display()
            );
            if let Err(e) = open_folder(&received.folder) {
                log::warn!("impossibile aprire la cartella dei file ricevuti: {e:#}");
            }
            *LAST_RECEIVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(received);
            Ok(())
        })
    }

    fn handle_with(
        &mut self,
        msg: Msg,
        save_batch: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Option<Msg> {
        match msg {
            Msg::FileAck { id, received } => {
                let expected = self
                    .outgoing
                    .ack_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if *expected == Some(id) {
                    let _ = self.acks.try_send(received);
                }
            }
            Msg::FileChunk {
                id,
                offset,
                total,
                data,
            } => {
                let received = match self.receive(id, offset, total, &data, save_batch) {
                    Ok(n) => n,
                    Err(e) => {
                        self.incoming = None;
                        log::warn!("file ricevuti: {e:#}");
                        0
                    }
                };
                let _ = self.outgoing.tx.send(Msg::FileAck { id, received });
            }
            other => return Some(other),
        }
        None
    }

    fn receive(
        &mut self,
        id: u64,
        offset: u32,
        total: u32,
        data: &[u8],
        save_batch: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<u32> {
        if total as usize > MAX_BATCH || data.is_empty() || data.len() > FILE_CHUNK_SIZE {
            bail!("dimensione del trasferimento non valida");
        }
        let end = offset
            .checked_add(data.len() as u32)
            .filter(|&n| n <= total)
            .context("blocco oltre la fine del trasferimento")?;
        if offset == 0 {
            self.incoming = Some(Incoming {
                id,
                total,
                data: Vec::with_capacity(total as usize),
            });
        }
        let pending = self.incoming.as_mut().context("trasferimento assente")?;
        if pending.id != id || pending.total != total || pending.data.len() != offset as usize {
            bail!("blocco fuori sequenza");
        }
        pending.data.extend_from_slice(data);
        if end == total {
            let pending = self.incoming.take().unwrap();
            save_batch(&pending.data)?;
        }
        Ok(end)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if active
            .as_ref()
            .is_some_and(|link| link.as_ptr() == Arc::as_ptr(&self.outgoing))
        {
            *active = None;
        }
    }
}

pub fn connected() -> bool {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub fn last_received() -> Option<Received> {
    LAST_RECEIVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .filter(|received| received.minutes_left() > 0 && received.folder.is_dir())
}

pub fn send(paths: Vec<PathBuf>) -> Result<Receiver<Result<usize>>> {
    start_send(move || Ok(paths))
}

pub fn send_copied() -> Result<Receiver<Result<usize>>> {
    start_send(|| {
        arboard::Clipboard::new()?
            .get()
            .file_list()
            .context("copia prima i file dal gestore file")
    })
}

fn start_send(
    source: impl FnOnce() -> Result<Vec<PathBuf>> + Send + 'static,
) -> Result<Receiver<Result<usize>>> {
    let link = ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(Weak::upgrade)
        .context("collega prima l'altro PC")?;
    if link.busy.swap(true, Ordering::AcqRel) {
        bail!("c'è già un invio in corso");
    }
    let (done, result) = crossbeam_channel::bounded(1);
    let worker_link = link.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("ponte-files".into())
        .spawn(move || {
            let report = source().and_then(|paths| {
                let batch = pack(&paths)?;
                worker_link.send(&batch)?;
                Ok(paths.len())
            });
            worker_link.busy.store(false, Ordering::Release);
            let _ = done.send(report);
        })
    {
        link.busy.store(false, Ordering::Release);
        return Err(e.into());
    }
    Ok(result)
}

impl Outgoing {
    fn send(&self, batch: &[u8]) -> Result<()> {
        let id = rand::random();
        {
            let mut expected = self.ack_id.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.acks.try_recv();
            *expected = Some(id);
        }
        let total = batch.len() as u32;
        let mut offset = 0;
        for data in batch.chunks(FILE_CHUNK_SIZE) {
            self.tx
                .send(Msg::FileChunk {
                    id,
                    total,
                    offset,
                    data: data.to_vec(),
                })
                .map_err(|_| anyhow::anyhow!("collegamento interrotto"))?;
            offset += data.len() as u32;
            let received = self
                .acks
                .recv_timeout(ACK_TIMEOUT)
                .context("conferma del trasferimento assente")?;
            if received != offset {
                bail!("l'altro PC ha rifiutato il trasferimento");
            }
        }
        Ok(())
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn received_root() -> Result<PathBuf> {
    Ok(dirs::cache_dir()
        .context("cartella temporanea dei file ricevuti non disponibile")?
        .join("ponte")
        .join("received"))
}

pub fn open_received() -> Result<()> {
    let folder = match last_received() {
        Some(received) => received.folder,
        None => {
            let root = received_root()?;
            fs::create_dir_all(&root)?;
            root
        }
    };
    open_folder(&folder)
}

fn open_folder(folder: &Path) -> Result<()> {
    #[cfg(windows)]
    let opener = "explorer.exe";
    #[cfg(target_os = "linux")]
    let opener = "xdg-open";
    let mut child = std::process::Command::new(opener).arg(folder).spawn()?;
    std::thread::spawn(move || {
        let result = child.wait();
        if cfg!(target_os = "linux") && result.is_ok_and(|status| !status.success()) {
            log::warn!("il gestore file non ha aperto la cartella dei file ricevuti");
        }
    });
    Ok(())
}

pub fn start_cleanup() {
    let Ok(root) = received_root() else { return };
    // Il motore non è ancora partito. Le cartelle di lavoro rimaste sono
    // invii interrotti durante una precedente esecuzione.
    clean_expired(&root, unix_seconds(), true);
    if let Err(e) = std::thread::Builder::new()
        .name("ponte-file-cleanup".into())
        .spawn(move || loop {
            std::thread::sleep(CLEANUP_INTERVAL);
            clean_expired(&root, unix_seconds(), false);
        })
    {
        log::warn!("impossibile avviare la pulizia dei file ricevuti: {e}");
    }
}

fn valid_suffix(suffix: &str) -> bool {
    suffix.len() == SUFFIX_LENGTH && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn clean_expired(root: &Path, now: u64, clean_staging: bool) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            log::debug!("impossibile leggere la cartella dei file ricevuti: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let expired = name
            .strip_prefix("Invio-")
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(deadline, suffix)| {
                valid_suffix(suffix) && deadline.parse::<u64>().is_ok_and(|expires| expires <= now)
            });
        let interrupted = clean_staging && name.strip_prefix(".ponte-").is_some_and(valid_suffix);
        if (expired || interrupted) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if let Err(e) = fs::remove_dir_all(entry.path()) {
                log::debug!("impossibile rimuovere i file temporanei scaduti: {e}");
            }
        }
    }
}

fn checked_name<'a>(name: &'a str, names: &mut HashSet<String>) -> Result<&'a str> {
    // Un nome deve restare un singolo componente sia su Linux sia su Windows.
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if name.is_empty()
        || name.len() > MAX_NAME
        || name.ends_with(['.', ' '])
        || reserved
        || name.contains(|ch: char| ch.is_control() || "<>:\"/\\|?*".contains(ch))
    {
        bail!("nome del file non valido: {name:?}");
    }
    if !names.insert(name.to_lowercase()) {
        bail!("più file con lo stesso nome: {name}");
    }
    Ok(name)
}

fn pack(paths: &[PathBuf]) -> Result<Vec<u8>> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        bail!("seleziona da 1 a {MAX_FILES} file");
    }
    let mut batch = Vec::new();
    batch.extend_from_slice(&(paths.len() as u16).to_le_bytes());
    let mut names = HashSet::new();
    let mut remaining = MAX_BYTES;
    for path in paths {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("nome del file non leggibile")?;
        let name = checked_name(name, &mut names)?;
        let metadata = fs::metadata(path).with_context(|| format!("impossibile leggere {name}"))?;
        if !metadata.is_file() {
            bail!("{name}: seleziona solo file");
        }
        if metadata.len() > remaining as u64 {
            bail!("la selezione supera il limite di {MAX_MIB} MiB");
        }
        let file = File::open(path).with_context(|| format!("impossibile aprire {name}"))?;
        batch.extend_from_slice(&(name.len() as u16).to_le_bytes());
        batch.extend_from_slice(name.as_bytes());
        let length_pos = batch.len();
        batch.extend_from_slice(&0u32.to_le_bytes());
        let len = file.take(remaining as u64 + 1).read_to_end(&mut batch)?;
        if len > remaining {
            bail!("la selezione supera il limite di {MAX_MIB} MiB");
        }
        batch[length_pos..length_pos + 4].copy_from_slice(&(len as u32).to_le_bytes());
        remaining -= len;
    }
    Ok(batch)
}

fn save(batch: &[u8], root: &Path, retention_minutes: u32) -> Result<Received> {
    let mut data = Cursor::new(batch);
    let mut count = [0; 2];
    data.read_exact(&mut count)?;
    let count = u16::from_le_bytes(count) as usize;
    if !(1..=MAX_FILES).contains(&count) {
        bail!("numero di file non valido");
    }

    let staging = tempfile::Builder::new()
        .prefix(".ponte-")
        .rand_bytes(SUFFIX_LENGTH)
        .tempdir_in(root)?;
    let mut names = HashSet::new();
    let mut remaining = MAX_BYTES;
    for _ in 0..count {
        let mut name_len = [0; 2];
        data.read_exact(&mut name_len)?;
        let mut name = vec![0; u16::from_le_bytes(name_len) as usize];
        data.read_exact(&mut name)?;
        let name = checked_name(std::str::from_utf8(&name)?, &mut names)?;
        let mut len = [0; 4];
        data.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        let pos = data.position() as usize;
        if len > remaining || len > batch.len() - pos {
            bail!("dimensione del file non valida");
        }
        let mut file = File::create_new(staging.path().join(name))?;
        std::io::copy(&mut (&mut data).take(len as u64), &mut file)?;
        remaining -= len;
    }
    if data.position() as usize != batch.len() {
        bail!("dati in eccesso nel trasferimento");
    }
    let suffix = staging
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(".ponte-"))
        .context("cartella temporanea non valida")?;
    let expires = unix_seconds() + u64::from(retention_minutes) * 60;
    let destination = root.join(format!("Invio-{expires}-{suffix}"));
    if destination.exists() {
        bail!("la cartella di destinazione esiste già");
    }
    fs::rename(staging.path(), &destination)?;
    Ok(Received {
        count,
        folder: destination,
        expires,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_RETENTION_MINUTES;

    #[test]
    fn saves_multiple_files_and_keeps_each_delivery_separate() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let binary = src.path().join("dati è.bin");
        let empty = src.path().join("vuoto.txt");
        let bytes = vec![0xB7; FILE_CHUNK_SIZE + 17];
        fs::write(&binary, &bytes).unwrap();
        fs::write(&empty, []).unwrap();
        let batch = pack(&[binary, empty]).unwrap();
        let first = save(&batch, dst.path(), DEFAULT_RETENTION_MINUTES).unwrap();
        let second = save(&batch, dst.path(), DEFAULT_RETENTION_MINUTES).unwrap();
        assert_eq!(first.count, 2);
        assert_ne!(first.folder, second.folder);
        for folder in [first.folder, second.folder] {
            assert_eq!(fs::read(folder.join("dati è.bin")).unwrap(), bytes);
            assert!(fs::read(folder.join("vuoto.txt")).unwrap().is_empty());
        }
    }

    #[test]
    fn rejects_traversal_and_removes_partial_files() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let first = src.path().join("primo");
        let second = src.path().join("secondo");
        fs::write(&first, [1, 2, 3]).unwrap();
        fs::write(&second, [4, 5, 6]).unwrap();
        let batch = pack(&[first, second]).unwrap();
        assert!(save(
            &batch[..batch.len() - 1],
            dst.path(),
            DEFAULT_RETENTION_MINUTES
        )
        .is_err());
        let traversal = b"\x01\x00\x04\x00../x\x01\x00\x00\x00a";
        assert!(save(traversal, dst.path(), DEFAULT_RETENTION_MINUTES).is_err());
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[test]
    fn expiry_removes_only_managed_deliveries_and_keeps_moved_files() {
        let root = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let source = kept.path().join("esempio.txt");
        fs::write(&source, b"dati").unwrap();
        let batch = pack(&[source]).unwrap();
        let expired = save(&batch, root.path(), 1).unwrap();
        let moved = save(&batch, root.path(), 1).unwrap();
        let current = save(&batch, root.path(), 15).unwrap();
        let archived = kept.path().join("salvato.txt");
        fs::rename(moved.folder.join("esempio.txt"), &archived).unwrap();
        let unrelated = root.path().join("Invio-da-conservare");
        fs::create_dir(&unrelated).unwrap();
        let interrupted = root.path().join(".ponte-AbC012345678");
        fs::create_dir(&interrupted).unwrap();

        let deadline = expired.expires.max(moved.expires);
        clean_expired(root.path(), deadline, false);
        assert!(!expired.folder.exists());
        assert!(!moved.folder.exists());
        assert!(current.folder.exists());
        assert!(unrelated.exists());
        assert!(interrupted.exists());
        assert_eq!(fs::read(archived).unwrap(), b"dati");

        clean_expired(root.path(), deadline, true);
        assert!(!interrupted.exists());
        assert!(current.folder.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn rejects_large_files_and_out_of_sequence_chunks() {
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join("big");
        File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(pack(&[path]).is_err());
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut session = Session::new(tx, DEFAULT_RETENTION_MINUTES);
        for (offset, expected) in [(0, 1), (2, 0), (1, 0)] {
            assert!(session
                .handle(Msg::FileChunk {
                    id: 12,
                    offset,
                    total: 4,
                    data: vec![0],
                })
                .is_none());
            assert_eq!(
                rx.recv().unwrap(),
                Msg::FileAck {
                    id: 12,
                    received: expected
                }
            );
        }
    }

    #[test]
    fn sends_and_confirms_multiple_chunks_over_encrypted_tcp() {
        use crate::net::{handshake, read_magic};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = dst.path().to_path_buf();
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join("test.bin");
        let bytes = vec![0xBC; FILE_CHUNK_SIZE * 2 + 5];
        fs::write(&path, &bytes).unwrap();
        let batch = pack(&[path]).unwrap();
        let parts = batch.len().div_ceil(FILE_CHUNK_SIZE);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_magic(&mut stream).unwrap();
            let (mut reader, mut writer) = handshake(stream, b"file-test", true).unwrap();
            let (tx, rx) = crossbeam_channel::unbounded();
            let mut session = Session::new(tx, DEFAULT_RETENTION_MINUTES);
            for _ in 0..parts {
                let chunk = reader.read_msg().unwrap();
                assert!(session
                    .handle_with(chunk, |batch| save(batch, &root, DEFAULT_RETENTION_MINUTES)
                        .map(|_| ()))
                    .is_none());
                writer.send(rx.try_recv().unwrap()).unwrap();
            }
        });

        let (mut reader, mut writer) =
            handshake(TcpStream::connect(addr).unwrap(), b"file-test", false).unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut session = Session::new(tx, DEFAULT_RETENTION_MINUTES);
        std::thread::scope(|scope| {
            let outgoing = session.outgoing.clone();
            let job = scope.spawn(move || outgoing.send(&batch));
            for _ in 0..parts {
                writer.send(rx.recv_timeout(ACK_TIMEOUT).unwrap()).unwrap();
                assert!(session.handle(reader.read_msg().unwrap()).is_none());
            }
            job.join().unwrap().unwrap();
        });
        server.join().unwrap();
        let folder = fs::read_dir(dst.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(folder.join("test.bin")).unwrap(), bytes);
    }
}
