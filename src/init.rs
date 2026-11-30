//! Running as PID 1 in the loader's initramfs.

use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The kernel log only (for chatty debug lines; see `dmesg` on the serial
/// console).
pub fn kmsg(msg: &str) {
    if let Ok(mut k) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = k.write_all(format!("nixmo-loader: {msg}\n").as_bytes());
    }
}

/// Log to the console and the kernel log (so it ends up in ramoops too).
pub fn log(msg: &str) {
    let line = format!("nixmo-loader: {msg}\n");
    eprint!("{line}");
    crate::serial::write(&line);
    // One write() is one kernel log record.
    if let Ok(mut k) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        let _ = k.write_all(line.as_bytes());
    }
}

fn mount(src: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: Option<&str>) -> Result<(), String> {
    let _ = fs::create_dir_all(target);
    let c = |s: &str| CString::new(s).unwrap();
    let data = data.map(c);
    let r = unsafe {
        libc::mount(c(src).as_ptr(), c(target).as_ptr(), c(fstype).as_ptr(), flags,
                    data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr().cast()))
    };
    if r != 0 {
        return Err(format!("mount {target} ({fstype}): {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// The basic filesystems.
pub fn setup() {
    let flags = libc::MS_NOSUID | libc::MS_NOEXEC;
    for (src, target, fstype, f) in [
        ("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID),
        ("proc", "/proc", "proc", flags | libc::MS_NODEV),
        ("sysfs", "/sys", "sysfs", flags | libc::MS_NODEV),
        ("tmpfs", "/run", "tmpfs", libc::MS_NOSUID | libc::MS_NODEV),
    ] {
        if let Err(e) = mount(src, target, fstype, f, None) {
            log(&e);
        }
    }
    // The initramfs has no /dev/console, so the kernel could not give us
    // stdin/stdout/stderr; take them from devtmpfs now.
    if let Ok(console) = fs::OpenOptions::new().read(true).write(true).open("/dev/console") {
        use std::os::fd::AsRawFd;
        for fd in 0..3 {
            unsafe { libc::dup2(console.as_raw_fd(), fd) };
        }
    }
}

/// Stop the hardware watchdog(s), as U-Boot does: the bootloader may leave
/// one running, and the generation we kexec into expects it off. Writing
/// the magic 'V' before closing makes the kernel stop it rather than leave
/// it running. Returns how many were stopped.
pub fn stop_watchdogs() -> usize {
    let Ok(rd) = fs::read_dir("/dev") else { return 0 };
    let mut stopped = 0;
    for d in rd.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        let numbered = name.strip_prefix("watchdog").is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
        if !numbered {
            continue;
        }
        match fs::OpenOptions::new().write(true).open(d.path()) {
            Ok(mut f) => {
                if f.write_all(b"V").is_ok() {
                    stopped += 1;
                }
            }
            Err(e) => log(&format!("{name}: {e}")),
        }
    }
    stopped
}

/// Devices that fw_devlink is holding back because a supplier never
/// probed: the usual reason a driver the loader needs didn't appear.
pub fn log_waiting_devices() {
    let Ok(rd) = fs::read_dir("/sys/bus/platform/devices") else { return };
    let mut waiting: Vec<String> = rd
        .flatten()
        .filter(|d| fs::read_to_string(d.path().join("waiting_for_supplier")).is_ok_and(|v| v.trim() == "1"))
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .collect();
    waiting.sort();
    log(&format!("waiting for a supplier: {}", if waiting.is_empty() { "none".into() } else { waiting.join(" ") }));
}

/// What the kernel brought up, for the log: watchdogs and devices still
/// waiting for a supplier (the framebuffer is logged when it is opened).
pub fn log_hardware() {
    let wdts: Vec<String> = fs::read_dir("/sys/class/watchdog")
        .map(|rd| {
            rd.flatten()
                .map(|d| {
                    let name = d.file_name().to_string_lossy().into_owned();
                    let ident = fs::read_to_string(d.path().join("identity")).unwrap_or_default();
                    let state = fs::read_to_string(d.path().join("state")).unwrap_or_default();
                    format!("{name} ({}, {})", ident.trim(), if state.trim().is_empty() { "state unknown" } else { state.trim() })
                })
                .collect()
        })
        .unwrap_or_default();
    log(&format!("watchdogs: {}", if wdts.is_empty() { "none".into() } else { wdts.join(", ") }));
    log_waiting_devices();
}

/// The block device whose GPT partition name is `name`, once it appears.
pub fn find_partition(name: &str, timeout: Duration) -> Option<PathBuf> {
    let start = Instant::now();
    loop {
        if let Ok(rd) = fs::read_dir("/sys/class/block") {
            for d in rd.flatten() {
                let Ok(uevent) = fs::read_to_string(d.path().join("uevent")) else { continue };
                let field = |k: &str| uevent.lines().find_map(|l| l.strip_prefix(k).map(str::to_string));
                if field("PARTNAME=").as_deref() == Some(name)
                    && let Some(dev) = field("DEVNAME=") {
                        let path = Path::new("/dev").join(dev);
                        if path.exists() {
                            return Some(path);
                        }
                    }
            }
        }
        if start.elapsed() > timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn mount_root(dev: &Path, target: &str) -> Result<(), String> {
    mount(&dev.to_string_lossy(), target, "ext4", libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
          None)
}

/// Make `src` visible at `target` as well (read-only, like its source).
pub fn bind_mount(src: &str, target: &str) -> Result<(), String> {
    mount(src, target, "none", libc::MS_BIND | libc::MS_REC, None)
}

pub fn unmount(target: &str) {
    let c = CString::new(target).unwrap();
    unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
}

#[derive(Debug, Clone, Copy)]
pub enum Reboot {
    Restart,
    /// Into the bootloader's fastboot mode (via the PMIC reboot reason).
    Bootloader,
    PowerOff,
}

/// Only returns on failure.
pub fn reboot(kind: Reboot) -> String {
    unsafe { libc::sync() };
    let r = unsafe {
        match kind {
            Reboot::Restart => libc::reboot(libc::LINUX_REBOOT_CMD_RESTART),
            Reboot::PowerOff => libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF),
            Reboot::Bootloader => {
                let arg = CString::new("bootloader").unwrap();
                libc::syscall(libc::SYS_reboot, libc::LINUX_REBOOT_MAGIC1, libc::LINUX_REBOOT_MAGIC2,
                              libc::LINUX_REBOOT_CMD_RESTART2, arg.as_ptr()) as i32
            }
        }
    };
    format!("reboot failed ({r}): {}", std::io::Error::last_os_error())
}
