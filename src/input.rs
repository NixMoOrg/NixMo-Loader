//! Key input: evdev on the device (volume and power keys), or the
//! terminal in `--sim` mode.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Select,
    /// Leave the menu (terminal only).
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub key: Key,
    /// false for a release. Autorepeat counts as a press.
    pub pressed: bool,
}

const EV_KEY: u16 = 1;
const KEY_ENTER: u16 = 28;
const KEY_SPACE: u16 = 57;
const KEY_UP: u16 = 103;
const KEY_DOWN: u16 = 108;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;
const KEY_POWER: u16 = 116;

pub fn map_key(code: u16) -> Option<Key> {
    match code {
        KEY_VOLUMEUP | KEY_UP => Some(Key::Up),
        KEY_VOLUMEDOWN | KEY_DOWN => Some(Key::Down),
        KEY_POWER | KEY_ENTER | KEY_SPACE => Some(Key::Select),
        _ => None,
    }
}

/// `struct input_event` on 64-bit Linux: timeval, type, code, value.
const EVENT_SIZE: usize = 24;

pub struct Evdev {
    devices: Vec<(PathBuf, File)>,
    seen: HashSet<PathBuf>,
    last_scan: Option<Instant>,
    /// Key events from the serial console (see serial.rs).
    remote: Option<File>,
    /// Events already read but not handed out yet: one read can hold
    /// several presses and releases when keys are pressed quickly.
    pending: VecDeque<Event>,
}

impl Default for Evdev {
    fn default() -> Self {
        Self::new()
    }
}

impl Evdev {
    pub fn new() -> Self {
        Evdev { devices: Vec::new(), seen: HashSet::new(), last_scan: None, remote: None, pending: VecDeque::new() }
    }

    /// Also take key events from `fd` (two bytes each, serial::encode).
    pub fn with_remote(mut self, fd: Option<OwnedFd>) -> Self {
        self.remote = fd.map(File::from);
        self
    }

    /// Open event devices that have appeared since the last scan (the key
    /// drivers may probe after we start).
    fn rescan(&mut self) {
        if self.last_scan.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.last_scan = Some(Instant::now());
        let Ok(rd) = fs::read_dir("/dev/input") else { return };
        for d in rd.flatten() {
            let path = d.path();
            let is_event = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event"));
            if !is_event || self.seen.contains(&path) {
                continue;
            }
            if let Ok(f) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(&path) {
                crate::init::kmsg(&format!("input: opened {}", path.display()));
                self.seen.insert(path.clone());
                self.devices.push((path, f));
            }
        }
    }

    /// Wait up to `timeout` for a key event.
    pub fn wait(&mut self, timeout: Duration) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Some(ev);
            }
            self.rescan();
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let slice = (deadline - now).min(Duration::from_millis(500));
            let mut fds: Vec<libc::pollfd> = self
                .devices
                .iter()
                .map(|(_, f)| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 })
                .collect();
            if let Some(r) = &self.remote {
                fds.push(libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            }
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, slice.as_millis() as i32) };
            if n <= 0 {
                continue;
            }
            if let Some(r) = &mut self.remote
                && fds.last().is_some_and(|p| p.revents & libc::POLLIN != 0)
            {
                let mut b = [0u8; 2];
                if r.read_exact(&mut b).is_ok()
                    && let Some((key, pressed)) = crate::serial::decode(b)
                {
                    return Some(Event { key, pressed });
                }
            }
            fds.truncate(self.devices.len());
            let mut gone = Vec::new();
            for (i, pfd) in fds.iter().enumerate() {
                if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    gone.push(i);
                    continue;
                }
                if pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let mut buf = [0u8; EVENT_SIZE * 16];
                let Ok(len) = self.devices[i].1.read(&mut buf) else { continue };
                for ev in buf[..len].as_chunks::<EVENT_SIZE>().0 {
                    let ty = u16::from_ne_bytes([ev[16], ev[17]]);
                    let code = u16::from_ne_bytes([ev[18], ev[19]]);
                    let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                    if ty == EV_KEY
                        && let Some(key) = map_key(code)
                    {
                        // value 1 = press, 2 = autorepeat, 0 = release.
                        self.pending.push_back(Event { key, pressed: value != 0 });
                    }
                }
            }
            for i in gone.into_iter().rev() {
                let (path, _) = self.devices.remove(i);
                crate::init::kmsg(&format!("input: dropped {} (poll error)", path.display()));
                self.seen.remove(&path);
            }
        }
    }
}

/// Terminal keys for `--sim`: arrows or j/k, Enter or space, q. A terminal
/// has no key releases; each key is reported as a press then a release.
pub struct Terminal {
    saved: Option<libc::termios>,
    pending_release: Option<Key>,
}

impl Terminal {
    pub fn new() -> Self {
        let fd = libc::STDIN_FILENO;
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
            return Terminal { saved: None, pending_release: None };
        }
        let saved = t;
        t.c_lflag &= !(libc::ICANON | libc::ECHO);
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
        Terminal { saved: Some(saved), pending_release: None }
    }

    pub fn wait(&mut self, timeout: Duration) -> Option<Event> {
        if let Some(key) = self.pending_release.take() {
            return Some(Event { key, pressed: false });
        }
        let mut pfd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as i32) } <= 0 {
            return None;
        }
        let mut buf = [0u8; 8];
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        let key = if n <= 0 {
            Key::Quit
        } else {
            match &buf[..n as usize] {
                [0x1b, b'[', b'A', ..] | [b'k', ..] | [b'w', ..] => Key::Up,
                [0x1b, b'[', b'B', ..] | [b'j', ..] | [b's', ..] => Key::Down,
                [b'\n', ..] | [b'\r', ..] | [b' ', ..] => Key::Select,
                [b'q', ..] | [0x1b] => Key::Quit,
                _ => return None,
            }
        };
        self.pending_release = Some(key);
        Some(Event { key, pressed: true })
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(t) = &self.saved {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t) };
        }
    }
}

pub enum Input {
    Evdev(Evdev),
    Terminal(Terminal),
}

impl Input {
    pub fn wait(&mut self, timeout: Duration) -> Option<Event> {
        match self {
            Input::Evdev(e) => e.wait(timeout),
            Input::Terminal(t) => t.wait(timeout),
        }
    }

    /// Wait for a key press, ignoring releases.
    pub fn wait_press(&mut self, timeout: Duration) -> Option<Key> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.wait(left)? {
                Event { key, pressed: true } => return Some(key),
                _ if left.is_zero() => return None,
                _ => {}
            }
        }
    }
}
