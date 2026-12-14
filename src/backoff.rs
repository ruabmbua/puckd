//! Detect other processes (Steam, SDL games) that have a controller's hidraw node open.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

#[derive(Debug, Clone)]
pub struct Opener {
    pub pid: u32,
    pub comm: String,
}

impl Opener {
    pub fn is_steam(&self) -> bool {
        self.comm == "steam" || self.comm.starts_with("steam") && !self.comm.starts_with("steamwebhelper")
    }
}

/// For each of `devs`, the other processes holding it open. Only processes we may
/// inspect (our own user's) are seen, which covers Steam and games.
pub fn openers(devs: &[PathBuf]) -> HashMap<PathBuf, Vec<Opener>> {
    let mut out: HashMap<PathBuf, Vec<Opener>> = HashMap::new();
    if devs.is_empty() {
        return out;
    }
    let me = std::process::id();
    let Ok(procs) = fs::read_dir("/proc") else { return out };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let Ok(fds) = fs::read_dir(p.path().join("fd")) else { continue };
        let mut comm: Option<String> = None;
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else { continue };
            if !target.as_os_str().as_encoded_bytes().starts_with(b"/dev/hidraw") {
                continue;
            }
            if let Some(dev) = devs.iter().find(|d| d.as_path() == Path::new(&target)) {
                let c = comm.get_or_insert_with(|| {
                    fs::read_to_string(p.path().join("comm")).map(|s| s.trim().to_string()).unwrap_or_default()
                });
                let list = out.entry(dev.clone()).or_default();
                if !list.iter().any(|o| o.pid == pid) {
                    list.push(Opener { pid, comm: c.clone() });
                }
            }
        }
    }
    out
}

/// The result of one scan: who holds each of the nodes asked about.
pub struct Scan {
    devs: Vec<PathBuf>,
    openers: HashMap<PathBuf, Vec<Opener>>,
}

impl Scan {
    /// The other processes holding `dev`; None if `dev` wasn't part of this scan.
    pub fn get(&self, dev: &Path) -> Option<&[Opener]> {
        if !self.devs.iter().any(|d| d == dev) {
            return None;
        }
        Some(self.openers.get(dev).map_or(&[], Vec::as_slice))
    }
}

/// Runs `openers` on a worker thread. Reading every process's fd links takes hundreds of
/// milliseconds when a game holds tens of thousands of them (Proton's ntsync objects are
/// fds), and the main loop must keep forwarding the controller's input meanwhile.
pub struct Scanner {
    req: Sender<Vec<PathBuf>>,
    res: Receiver<Scan>,
    /// eventfd, signalled when a result is ready.
    wake: OwnedFd,
    pending: bool,
}

impl Scanner {
    pub fn new() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let wake = unsafe { OwnedFd::from_raw_fd(fd) };
        let notify = wake.try_clone()?;
        let (req, req_rx) = mpsc::channel::<Vec<PathBuf>>();
        let (res_tx, res) = mpsc::channel();
        std::thread::Builder::new().name("puckd-procscan".into()).spawn(move || {
            for devs in req_rx {
                let openers = openers(&devs);
                if res_tx.send(Scan { devs, openers }).is_err() {
                    return;
                }
                let one = 1u64.to_ne_bytes();
                unsafe { libc::write(notify.as_raw_fd(), one.as_ptr().cast(), one.len()) };
            }
        })?;
        Ok(Self { req, res, wake, pending: false })
    }

    pub fn fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// A scan is running.
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// Start a scan for `devs`; the result comes from `take` once `fd` is readable.
    pub fn request(&mut self, devs: Vec<PathBuf>) {
        self.pending = self.req.send(devs).is_ok();
    }

    pub fn take(&mut self) -> Option<Scan> {
        let mut b = [0u8; 8];
        unsafe { libc::read(self.wake.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
        let scan = self.res.try_recv().ok()?;
        self.pending = false;
        Some(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_answers_off_thread() {
        let mut s = Scanner::new().unwrap();
        let dev = PathBuf::from("/dev/hidraw-puckd-test");
        s.request(vec![dev.clone()]);
        assert!(s.pending());
        let r = crate::sys::poll(&[s.fd()], Some(std::time::Duration::from_secs(10))).unwrap();
        assert!(r[0] & libc::POLLIN != 0);
        let scan = s.take().unwrap();
        assert!(!s.pending());
        assert_eq!(scan.get(&dev).map(<[Opener]>::len), Some(0));
        assert!(scan.get(Path::new("/dev/hidraw-other")).is_none());
    }
}
