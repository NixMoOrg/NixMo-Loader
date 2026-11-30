//! A USB serial console for the loader: a CDC ACM gadget made through
//! configfs, with the same IDs NixMo's own gadget uses, so the PC sees the
//! loader on the same /dev/ttyACM0 as the booted system.
//!
//! The loader's log and screen state are mirrored to it, and lines typed
//! on it become key presses, so the menu (and charging screen) can be
//! driven without touching the phone:
//!
//! ```text
//! up | down | select        press and release Volume up / Volume down / Power
//! hold [SECONDS]            hold Power (default 2.5 s), as on the charging screen
//! state                     print the screen again
//! battery                   every power_supply's raw values
//! dmesg [LINES]             the end of the kernel log (default 40 lines)
//! irqs                      /proc/interrupts
//! inputs                    /proc/bus/input/devices
//! evtest [SECONDS]          key events as the kernel delivers them (default 10 s)
//! help
//! ```

use crate::input::Key;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const VENDOR: &str = "0x18d1";
const PRODUCT: &str = "0x4a23";
const GADGET: &str = "/sys/kernel/config/usb_gadget/nixmo-loader";
const TTY: &str = "/dev/ttyGS0";

const HELP: &str = "nixmo-loader serial: up | down | select | hold [SECONDS] | state | battery | dmesg [LINES] | irqs | inputs | evtest [SECONDS] | help\r\n";

/// The tty, opened non-blocking for writing. Output must never stall the
/// loader: with nobody reading on the PC the ACM buffer fills up after a
/// few redraws, and a blocking write then froze the menu (keys "died" when
/// pressed quickly). When the buffer is full, output is dropped instead.
static CONSOLE: OnceLock<Mutex<File>> = OnceLock::new();
/// The last screen, for `state` and for a host that connects late.
static SCREEN: Mutex<String> = Mutex::new(String::new());

/// Write to the serial console if it is up. Newlines become CRLF.
pub fn write(text: &str) {
    if let Some(c) = CONSOLE.get()
        && let Ok(mut f) = c.lock()
    {
        let _ = f.write_all(text.replace('\n', "\r\n").as_bytes());
    }
}

/// Record (and print) what the screen shows now.
pub fn screen(text: &str) {
    if let Ok(mut s) = SCREEN.lock() {
        if *s == text {
            return;
        }
        *s = text.to_string();
    }
    write(text);
}

/// Detach the gadget from the USB controller before kexec. A controller
/// still moving data into the loader's memory while the next kernel starts
/// corrupts it (seen: NixOS's systemd crashing in early boot after the PC
/// had been talking to the console during the hand-over).
pub fn shutdown() {
    write("nixmo-loader: handing over, USB console closing\n");
    let _ = fs::write(format!("{GADGET}/UDC"), "\n");
    // And stop the controller in whichever role UCSI put it (host mode
    // would have xHCI doing DMA too).
    if let Ok(rd) = fs::read_dir("/sys/class/usb_role") {
        for d in rd.flatten() {
            let _ = fs::write(d.path().join("role"), "none");
        }
    }
}

/// Print key events from every /dev/input/event* for `dur`, read on our own
/// file descriptors: whether the kernel delivers them, independently of
/// the menu's input loop.
fn evtest(dur: Duration) {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut devs: Vec<(String, File)> = fs::read_dir("/dev/input")
        .map(|rd| {
            rd.flatten()
                .filter(|d| d.file_name().to_string_lossy().starts_with("event"))
                .filter_map(|d| {
                    let f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(d.path()).ok()?;
                    Some((d.file_name().to_string_lossy().into_owned(), f))
                })
                .collect()
        })
        .unwrap_or_default();
    write(&format!("evtest: {} devices for {} s\n", devs.len(), dur.as_secs()));
    let end = std::time::Instant::now() + dur;
    while std::time::Instant::now() < end {
        let mut fds: Vec<libc::pollfd> =
            devs.iter().map(|(_, f)| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 200) } <= 0 {
            continue;
        }
        for (i, p) in fds.iter().enumerate() {
            if p.revents == 0 {
                continue;
            }
            let mut buf = [0u8; 24 * 16];
            let Ok(n) = devs[i].1.read(&mut buf) else { continue };
            for ev in buf[..n].as_chunks::<24>().0 {
                let ty = u16::from_ne_bytes([ev[16], ev[17]]);
                let code = u16::from_ne_bytes([ev[18], ev[19]]);
                let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                if ty == 1 {
                    write(&format!("evtest: {} key {code} = {value}\n", devs[i].0));
                }
            }
        }
    }
    write("evtest: done\n");
}

/// The last `lines` records of the kernel log (read from /dev/kmsg).
fn kernel_log(lines: usize) -> String {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut f) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg") else {
        return "no /dev/kmsg\n".into();
    };
    let mut records = std::collections::VecDeque::new();
    let mut buf = vec![0u8; 8192];
    loop {
        // One record per read; EAGAIN at the end, EPIPE if one was overwritten.
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let rec = String::from_utf8_lossy(&buf[..n]).into_owned();
                // "prio,seq,usec,flags;message\n"
                let (head, msg) = rec.split_once(';').unwrap_or(("", &rec));
                let usec: u64 = head.split(',').nth(2).and_then(|u| u.parse().ok()).unwrap_or(0);
                let msg = msg.lines().next().unwrap_or("");
                records.push_back(format!("[{:>5}.{:06}] {msg}", usec / 1_000_000, usec % 1_000_000));
                if records.len() > lines {
                    records.pop_front();
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
            Err(_) => break,
        }
    }
    records.into_iter().map(|r| r + "\n").collect()
}

/// Every power supply's uevent, one per line.
fn power_supplies() -> String {
    let mut out = String::new();
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else { return "no power supplies\n".into() };
    let mut dirs: Vec<_> = rd.flatten().map(|d| d.path()).collect();
    dirs.sort();
    for d in dirs {
        let ev = fs::read_to_string(d.join("uevent")).unwrap_or_default();
        let fields: Vec<&str> = ev.lines().map(|l| l.trim_start_matches("POWER_SUPPLY_")).filter(|l| !l.starts_with("OF_") && !l.starts_with("DEVTYPE")).collect();
        out += &format!("{}\n", fields.join(" "));
    }
    if out.is_empty() { "no power supplies\n".into() } else { out }
}

/// A key event in the pipe from the serial thread to the input loop.
pub fn encode(key: Key, pressed: bool) -> [u8; 2] {
    let k = match key {
        Key::Up => 1,
        Key::Down => 2,
        Key::Select => 3,
        Key::Quit => 4,
    };
    [k, pressed as u8]
}

pub fn decode(b: [u8; 2]) -> Option<(Key, bool)> {
    let key = match b[0] {
        1 => Key::Up,
        2 => Key::Down,
        3 => Key::Select,
        4 => Key::Quit,
        _ => return None,
    };
    Some((key, b[1] != 0))
}

/// Whether a line looks like something typed at us. A PC whose port still
/// has echo on sends our own output back (banner, screen lines); those are
/// longer than any command, so they are dropped without an answer.
pub fn looks_like_command(line: &str) -> bool {
    let words = line.split_whitespace().count();
    (1..=2).contains(&words) && line.len() <= 16
}

/// What a typed line asks for: a list of (key, pressed, then wait).
pub fn parse_command(line: &str) -> Result<Vec<(Key, bool, Duration)>, String> {
    let mut words = line.split_whitespace();
    let tap = |k| vec![(k, true, Duration::from_millis(50)), (k, false, Duration::ZERO)];
    match words.next() {
        Some("up" | "u" | "+") => Ok(tap(Key::Up)),
        Some("down" | "d" | "-") => Ok(tap(Key::Down)),
        Some("select" | "power" | "s" | "p") => Ok(tap(Key::Select)),
        Some("hold") => {
            let secs: f32 = words.next().map_or(Ok(2.5), str::parse).map_err(|e| format!("hold: {e}"))?;
            Ok(vec![(Key::Select, true, Duration::from_secs_f32(secs)), (Key::Select, false, Duration::ZERO)])
        }
        Some(other) => Err(format!("unknown command {other}")),
        None => Ok(Vec::new()),
    }
}

fn put(path: &str, value: &str) -> Result<(), String> {
    fs::write(path, value).map_err(|e| format!("{path}: {e}"))
}

fn mkdir(path: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("{path}: {e}"))
}

/// Make the gadget (it binds once a UDC exists).
fn create_gadget(serial: &str) -> Result<(), String> {
    if !Path::new("/sys/kernel/config/usb_gadget").exists() {
        mkdir("/sys/kernel/config")?;
        let r = unsafe {
            libc::mount(c"configfs".as_ptr(), c"/sys/kernel/config".as_ptr(), c"configfs".as_ptr(), 0, std::ptr::null())
        };
        if r != 0 {
            return Err(format!("mount configfs: {}", std::io::Error::last_os_error()));
        }
    }
    mkdir(GADGET)?;
    put(&format!("{GADGET}/idVendor"), VENDOR)?;
    put(&format!("{GADGET}/idProduct"), PRODUCT)?;
    put(&format!("{GADGET}/bcdUSB"), "0x0200")?;
    mkdir(&format!("{GADGET}/strings/0x409"))?;
    put(&format!("{GADGET}/strings/0x409/manufacturer"), "NixMo")?;
    put(&format!("{GADGET}/strings/0x409/product"), "NixMo loader console")?;
    put(&format!("{GADGET}/strings/0x409/serialnumber"), serial)?;
    mkdir(&format!("{GADGET}/functions/acm.usb0"))?;
    mkdir(&format!("{GADGET}/configs/c.1/strings/0x409"))?;
    put(&format!("{GADGET}/configs/c.1/strings/0x409/configuration"), "ACM")?;
    put(&format!("{GADGET}/configs/c.1/MaxPower"), "500")?;
    let link = format!("{GADGET}/configs/c.1/acm.usb0");
    if !Path::new(&link).exists() {
        std::os::unix::fs::symlink(format!("{GADGET}/functions/acm.usb0"), &link).map_err(|e| format!("{link}: {e}"))?;
    }
    Ok(())
}

/// Bind to the first UDC once the controller has probed, in device role.
fn bind() -> Result<(), String> {
    let udc = loop {
        if let Some(d) = fs::read_dir("/sys/class/udc").ok().and_then(|mut r| r.next()).and_then(Result::ok) {
            break d.file_name().to_string_lossy().into_owned();
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    // dwc3 registers a role switch (usb-role-switch in the DT); the Type-C
    // side that would set it lives on the ADSP, which isn't running.
    if let Ok(rd) = fs::read_dir("/sys/class/usb_role") {
        for d in rd.flatten() {
            let _ = fs::write(d.path().join("role"), "device");
        }
    }
    put(&format!("{GADGET}/UDC"), &udc)?;
    crate::init::log(&format!("usb serial: bound to {udc}"));
    Ok(())
}

fn open_tty() -> File {
    loop {
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(TTY) {
            let fd = f.as_raw_fd();
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(fd, &mut t) } == 0 {
                unsafe { libc::cfmakeraw(&mut t) };
                unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
            }
            return f;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Start the console in the background. Key events typed on it are
/// written to the returned pipe, which the input loop polls.
pub fn start(serial: &str) -> Option<OwnedFd> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return None;
    }
    let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let mut events = unsafe { File::from_raw_fd(fds[1]) };
    let serial = serial.to_string();
    std::thread::spawn(move || {
        if let Err(e) = create_gadget(&serial).and_then(|()| bind()) {
            crate::init::log(&format!("usb serial: {e}"));
            return;
        }
        // A separate open: O_NONBLOCK belongs to the open file, so a dup of
        // the (blocking) reader would share it.
        let reader = open_tty();
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(writer) = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(TTY) else {
            crate::init::log("usb serial: can't open the console for writing");
            return;
        };
        let _ = CONSOLE.set(Mutex::new(writer));
        write(&format!("\nnixmo-loader {}\n{HELP}", env!("CARGO_PKG_VERSION")));
        if let Ok(s) = SCREEN.lock() {
            write(&s);
        }
        let mut line = String::new();
        let mut r = BufReader::new(reader);
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    // Host closed the port; keep listening.
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                Ok(_) => {}
            }
            let cmd = line.trim();
            match cmd {
                "state" => {
                    if let Ok(s) = SCREEN.lock() {
                        write(&s);
                    }
                }
                "help" | "?" => write(HELP),
                "battery" => write(&power_supplies()),
                "irqs" => write(&fs::read_to_string("/proc/interrupts").unwrap_or_else(|e| format!("{e}\n"))),
                "inputs" => write(&fs::read_to_string("/proc/bus/input/devices").unwrap_or_else(|e| format!("{e}\n"))),
                c if c == "evtest" || c.starts_with("evtest ") => {
                    let secs = c[6..].trim().parse().unwrap_or(10);
                    evtest(Duration::from_secs(secs));
                }
                c if c == "dmesg" || c.starts_with("dmesg ") => {
                    let n = c[5..].trim().parse().unwrap_or(40);
                    write(&kernel_log(n));
                }
                _ => match parse_command(cmd) {
                    Ok(steps) => {
                        for (key, pressed, wait) in steps {
                            let _ = events.write_all(&encode(key, pressed));
                            std::thread::sleep(wait);
                        }
                    }
                    Err(e) if looks_like_command(cmd) => write(&format!("{e}\n{HELP}")),
                    Err(_) => {}
                },
            }
        }
    });
    Some(read_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        assert_eq!(parse_command("up").unwrap()[0].0, Key::Up);
        assert_eq!(parse_command("select").unwrap().len(), 2);
        let h = parse_command("hold 3").unwrap();
        assert_eq!(h[0], (Key::Select, true, Duration::from_secs(3)));
        assert!(parse_command("fly").is_err());
        assert!(parse_command("").unwrap().is_empty());
    }

    #[test]
    fn echoes_are_not_commands() {
        assert!(looks_like_command("hold 3"));
        assert!(looks_like_command("fly"));
        assert!(!looks_like_command("nixmo-loader 0.1.0 starting up"));
        assert!(!looks_like_command("GENERATION - 1"));
        assert!(!looks_like_command("nixmo-loader serial: up | down"));
        assert!(!looks_like_command(""));
    }

    #[test]
    fn pipe_encoding() {
        for (k, p) in [(Key::Up, true), (Key::Select, false), (Key::Down, true)] {
            assert_eq!(decode(encode(k, p)), Some((k, p)));
        }
        assert_eq!(decode([9, 0]), None);
    }
}
