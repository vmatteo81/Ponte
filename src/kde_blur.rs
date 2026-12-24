//! Finestra di vetro su KDE: KWin sfoca da sé ciò che sta dietro la finestra
//! se questa glielo chiede con una proprietà X11 (vale anche con XWayland).

use std::time::{Duration, Instant};

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, PropMode};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// KWin mette la stessa proprietà sulla radice finché l'effetto è attivo.
const REGION: &[u8] = b"_KDE_NET_WM_BLUR_BEHIND_REGION";
const CHECK_EVERY: Duration = Duration::from_secs(1);

pub struct KdeBlur {
    conn: RustConnection,
    root: u32,
    window: u32,
    atom: Atom,
    active: bool,
    checked: Instant,
    /// Larghezza, altezza e raggio già comunicati, in pixel.
    shape: Option<(u32, u32, u32)>,
}

impl KdeBlur {
    pub fn new(window: u32) -> Option<Self> {
        Self::connect(window)
            .inspect_err(|e| log::debug!("sfocatura di KDE: {e:#}"))
            .ok()
    }

    fn connect(window: u32) -> Result<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atom = conn.intern_atom(false, REGION)?.reply()?.atom;
        let mut blur = Self {
            conn,
            root,
            window,
            atom,
            active: false,
            checked: Instant::now(),
            shape: None,
        };
        blur.active = blur.announced()?;
        Ok(blur)
    }

    fn announced(&self) -> Result<bool> {
        let reply = self
            .conn
            .get_property(false, self.root, self.atom, AtomEnum::ANY, 0, 0)?
            .reply()?;
        Ok(reply.type_ != x11rb::NONE)
    }

    /// Chiede la sfocatura per la finestra di queste dimensioni (in pixel).
    /// `false` = KWin non sfoca: serve lo sfondo opaco.
    pub fn update(&mut self, width: u32, height: u32, radius: u32) -> bool {
        if self.checked.elapsed() >= CHECK_EVERY {
            self.checked = Instant::now();
            self.active = self.announced().unwrap_or(false);
        }
        let shape = (width, height, radius);
        if self.active && self.shape != Some(shape) {
            match self.send(&region(width, height, radius)) {
                Ok(()) => self.shape = Some(shape),
                Err(e) => {
                    log::debug!("sfocatura di KDE: {e:#}");
                    return false;
                }
            }
        }
        self.active
    }

    fn send(&self, region: &[u32]) -> Result<()> {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.window,
                self.atom,
                AtomEnum::CARDINAL,
                region,
            )?
            .check()?;
        Ok(())
    }
}

/// Rettangoli (x, y, larghezza, altezza) che coprono la finestra arrotondata:
/// una riga per volta negli angoli, un blocco unico in mezzo.
fn region(width: u32, height: u32, radius: u32) -> Vec<u32> {
    let radius = radius.min(width / 2).min(height / 2);
    let r = f64::from(radius);
    let mut out = vec![0, radius, width, height - 2 * radius];
    for row in 0..radius {
        let dy = r - f64::from(row) - 0.5;
        // Per eccesso: la sfocatura non deve sporgere dal bordo sfumato.
        let inset = (r - (r * r - dy * dy).sqrt()).ceil() as u32;
        let line = width - 2 * inset;
        if line > 0 {
            out.extend([inset, row, line, 1]);
            out.extend([inset, height - 1 - row, line, 1]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::region;

    #[test]
    fn square_region_is_one_rectangle() {
        assert_eq!(region(580, 720, 0), [0, 0, 580, 720]);
    }

    #[test]
    fn rounded_region_stays_inside_and_skips_corners() {
        let rects = region(100, 80, 28);
        for r in rects.chunks(4) {
            assert!(r[0] + r[2] <= 100 && r[1] + r[3] <= 80);
        }
        let covers = |x, y| {
            rects
                .chunks(4)
                .any(|r| (r[0]..r[0] + r[2]).contains(&x) && (r[1]..r[1] + r[3]).contains(&y))
        };
        for (x, y) in [(0, 0), (99, 0), (0, 79), (99, 79)] {
            assert!(!covers(x, y));
        }
        for (x, y) in [(50, 0), (50, 79), (0, 40), (99, 40)] {
            assert!(covers(x, y));
        }
    }

    #[test]
    fn tiny_window_does_not_overflow() {
        region(3, 2, 28);
        region(0, 0, 28);
    }
}
