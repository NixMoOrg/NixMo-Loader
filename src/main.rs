//! nixmo-loader: a kexec boot loader for NixMo phones.
//!
//! As PID 1 of the loader initramfs it mounts the root filesystem, offers
//! the generations from the systemd-boot entries in /boot/loader, and
//! kexecs into the chosen one; when the phone was switched on by plugging
//! in a charger it shows a charging screen first. The same binary writes
//! those entries on the NixOS side (`install`), and can run the menu or a
//! single boot from a normal shell for testing.

mod battery;
mod bls;
mod fb;
mod fdt;
mod init;
mod input;
mod install;
mod kexec;
mod serial;
mod ui;

use input::{Event, Key};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use ui::{Action, ChargeView, Choice, Menu, Screen, Ui};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
usage:
  nixmo-loader                      (as PID 1: the boot loader)
  nixmo-loader menu [--root DIR] [--sim] [--fb DEV] [--dry-run]
  nixmo-loader screenshot [--root DIR] [--charging PERCENT] OUT.ppm
  nixmo-loader boot ENTRY [--root DIR] [--dry-run] [--load-only]
  nixmo-loader install [--root DIR] [--limit N] [--timeout N|none]
                       [--device-tree NAME] [--distro-name NAME] [TOPLEVEL]
";

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self.rest.iter().position(|a| a == name) {
            Some(i) => {
                self.rest.remove(i);
                true
            }
            None => false,
        }
    }

    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.rest.iter().position(|a| a == name) {
            Some(i) if i + 1 < self.rest.len() => {
                self.rest.remove(i);
                Ok(Some(self.rest.remove(i)))
            }
            Some(_) => Err(format!("{name} needs a value")),
            None => Ok(None),
        }
    }

    fn done(self) -> Result<Vec<String>, String> {
        if let Some(a) = self.rest.iter().find(|a| a.starts_with("--")) {
            return Err(format!("unknown option {a}"));
        }
        Ok(self.rest)
    }
}

fn plan_entry(root: &Path, e: &bls::Entry, host: &kexec::Host) -> Result<kexec::Plan, String> {
    let linux = e.linux.as_deref().ok_or("entry has no linux line")?;
    let kernel = bls::boot_file(root, linux);
    let initrds: Vec<PathBuf> = e.initrd.iter().map(|i| bls::boot_file(root, i)).collect();
    let dtb = e.devicetree.as_deref().map(|d| bls::boot_file(root, d));
    let cmdline = e.cmdline();
    let req = kexec::Request { kernel: &kernel, initrds: &initrds, dtb: dtb.as_deref(), cmdline: &cmdline };
    kexec::plan(&req, host).map_err(|e| e.to_string())
}

fn kv(label: &str, value: impl Into<String>) -> (String, String) {
    (label.to_string(), value.into())
}

fn entry_choice(i: usize, e: &bls::Entry) -> Choice {
    let d = e.details();
    let mut info = Vec::new();
    if let Some(g) = d.generation {
        info.push(kv("GENERATION", g.to_string()));
        if let Some(p) = &d.profile {
            info.push(kv("PROFILE", p.clone()));
        }
        if let Some(s) = &d.specialisation {
            info.push(kv("SPECIALISATION", s.clone()));
        }
        if let Some(s) = &d.system {
            info.push(kv("SYSTEM", s.clone()));
        }
        if let Some(k) = &d.kernel {
            info.push(kv("LINUX", k.clone()));
        }
        if let Some(b) = &d.built_on {
            info.push(kv("BUILT ON", b.clone()));
        }
    } else {
        info.push(kv("TITLE", e.display_title()));
        if let Some(v) = &e.version {
            info.push(kv("VERSION", v.clone()));
        }
    }
    Choice { name: d.short_name(e.display_title()), info, action: Action::Boot(i) }
}

fn action_choices() -> Vec<Choice> {
    [
        ("Restart bootloader", "Restart into the bootloader (fastboot)", Action::Bootloader),
        ("Reboot", "Restart the phone", Action::Reboot),
        ("Power off", "Turn the phone off", Action::PowerOff),
    ]
    .into_iter()
    .map(|(name, what, action)| Choice { name: name.into(), info: vec![kv("ACTION", what)], action })
    .collect()
}

/// PRODUCT, SERIAL NUMBER, BATTERY, LOADER, as far as they are known.
fn device_info() -> Vec<(String, String)> {
    let live = std::fs::read("/sys/firmware/fdt").ok().and_then(|d| fdt::Fdt::parse(&d).ok());
    let prop = |name: &str| {
        live.as_ref()
            .and_then(|f| f.root.prop(name))
            .map(|v| String::from_utf8_lossy(v).trim_end_matches('\0').to_string())
            .filter(|s| !s.is_empty())
    };
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut info = Vec::new();
    if let Some(m) = prop("model") {
        info.push(kv("PRODUCT", m));
    }
    if let Some(sn) = prop("serial-number").or_else(|| kexec::serial_from_cmdline(&cmdline)) {
        info.push(kv("SERIAL NUMBER", sn));
    }
    // Only real readings: until the ADSP reports, battmgr has none.
    if let Some(b) = battery::read_now().filter(battery::Battery::known) {
        info.push(kv("BATTERY", b.summary()));
    }
    info.push(kv("LOADER", format!("nixmo-loader {VERSION}")));
    info
}

fn build_menu(cfg: &bls::Config, device: Vec<(String, String)>) -> Menu {
    let mut choices: Vec<Choice> = cfg.entries.iter().enumerate().map(|(i, e)| entry_choice(i, e)).collect();
    choices.extend(action_choices());
    let default = bls::default_index(&cfg.conf, &cfg.entries).min(choices.len() - 1);
    Menu {
        choices,
        selected: default,
        default,
        timeout: match cfg.conf.timeout {
            bls::Timeout::Seconds(s) => Some(Duration::from_secs(s.into())),
            bls::Timeout::Forever => None,
        },
        device,
        refresh: None,
        message: if cfg.entries.is_empty() {
            Some("No boot entries found".into())
        } else {
            cfg.problems.first().cloned()
        },
    }
}

fn open_screen(fb: Option<&Path>) -> Screen {
    match fb.map(fb::Framebuffer::open) {
        Some(Ok(f)) => {
            init::log(&format!("framebuffer: {}x{}", f.width, f.height));
            let c = ui::Canvas::new(f.width, f.height);
            Screen::Fb(Box::new(f), c)
        }
        Some(Err(e)) => {
            init::log(&format!("framebuffer: {e}"));
            Screen::Text
        }
        None => Screen::Text,
    }
}

/// How the menu loop is being run.
struct Mode {
    dry_run: bool,
    as_init: bool,
    /// The ADSP, once started (for the battery): stopped before kexec.
    adsp: Option<PathBuf>,
    /// Starting it in the background on a normal boot; joined before
    /// kexec, so it is never stopped half-way through booting.
    adsp_start: Option<std::thread::JoinHandle<Result<PathBuf, String>>>,
}

impl Mode {
    /// Stop the ADSP before handing over, waiting for a background start
    /// to finish first.
    fn stop_adsp(&mut self) {
        if let Some(h) = self.adsp_start.take() {
            match h.join() {
                Ok(Ok(dir)) => self.adsp = Some(dir),
                Ok(Err(e)) => init::log(&e),
                Err(_) => init::log("adsp start thread panicked"),
            }
        }
        if let Some(adsp) = &self.adsp {
            battery::stop_adsp(adsp);
        }
    }
}

/// The menu loop shared by PID 1 and `menu`. Returns when the user quits
/// (terminal only); otherwise ends in kexec or a reboot.
fn menu_loop(ui: &mut Ui, root: &Path, mode: &mut Mode) -> Result<(), String> {
    let cfg = bls::load(root).map_err(|e| format!("{}: {e}", root.join(bls::LOADER_DIR).display()))?;
    let mut menu = build_menu(&cfg, device_info());
    if mode.as_init {
        menu.refresh = Some(device_info);
    }
    loop {
        match ui.run(&mut menu) {
            Action::Quit => return Ok(()),
            Action::Boot(i) => {
                let e = &cfg.entries[i];
                ui.status(&[&format!("Starting {}", menu.choices[i].name)], false);
                let result = kexec::Host::probe()
                    .map_err(|e| e.to_string())
                    .and_then(|host| plan_entry(root, e, &host));
                match result {
                    Ok(plan) if mode.dry_run => {
                        println!("{}", plan.describe());
                        return Ok(());
                    }
                    Ok(plan) => {
                        let err = match kexec::load(&plan) {
                            Ok(()) => {
                                drop(plan);
                                mode.stop_adsp();
                                if mode.as_init {
                                    init::stop_watchdogs();
                                    serial::shutdown();
                                    init::unmount("/nix");
                                    init::unmount("/sysroot");
                                }
                                kexec::execute().to_string()
                            }
                            Err(e) => e.to_string(),
                        };
                        init::log(&err);
                        menu.message = Some(err);
                    }
                    Err(err) => {
                        init::log(&err);
                        menu.message = Some(err);
                    }
                }
                menu.timeout = None;
            }
            action @ (Action::Bootloader | Action::Reboot | Action::PowerOff) => {
                if mode.dry_run || !mode.as_init {
                    println!("would {action:?}");
                    return Ok(());
                }
                let kind = match action {
                    Action::Bootloader => init::Reboot::Bootloader,
                    Action::PowerOff => init::Reboot::PowerOff,
                    _ => init::Reboot::Restart,
                };
                menu.message = Some(init::reboot(kind));
            }
        }
    }
}

const SCREEN_ON: Duration = Duration::from_secs(10);
const HOLD_TO_BOOT: Duration = Duration::from_secs(2);
const UNPLUG_GRACE: Duration = Duration::from_secs(3);
/// The off-mode charging screen. Returns true to go on and boot (power
/// key held), false to power off (charger unplugged).
fn charging_loop(ui: &mut Ui, adsp_error: Option<String>) -> bool {
    let mut view = ChargeView { message: adsp_error, ..Default::default() };
    let mut screen_until = Instant::now() + SCREEN_ON;
    let mut blanked = false;
    let mut unplugged_since: Option<Instant> = None;
    // Only power off after the charger has been seen online: until the
    // ADSP reports, the battery driver says nothing is plugged in.
    let mut seen_charger = false;
    let mut power_down: Option<Instant> = None;
    loop {
        let now = Instant::now();
        view.battery = battery::read_now();
        match &view.battery {
            Some(b) if b.known() && b.external_power => {
                seen_charger = true;
                unplugged_since = None;
            }
            Some(b) if b.known() && seen_charger => {
                if now.duration_since(*unplugged_since.get_or_insert(now)) >= UNPLUG_GRACE {
                    return false;
                }
            }
            _ => unplugged_since = None,
        }
        if now < screen_until {
            ui.charging(&view);
            blanked = false;
        } else if !blanked {
            ui.blank();
            blanked = true;
        }

        let wait = if power_down.is_some() { Duration::from_millis(100) } else { Duration::from_secs(1) };
        let ev = ui.input.wait(wait);
        if power_down.is_some_and(|t| t.elapsed() >= HOLD_TO_BOOT) {
            return true;
        }
        match ev {
            Some(Event { key: Key::Select, pressed: true }) => {
                power_down.get_or_insert(Instant::now());
                screen_until = Instant::now() + SCREEN_ON;
            }
            Some(Event { key: Key::Select, pressed: false }) => power_down = None,
            Some(Event { key: Key::Quit, .. }) => return false,
            Some(Event { pressed: true, .. }) => screen_until = Instant::now() + SCREEN_ON,
            _ => {}
        }
    }
}

/// The default entry's firmware directory (`firmware_class.path`). It is a
/// /nix/store path; `mount_store` makes it resolve inside the loader.
fn default_firmware(root: &Path) -> Option<PathBuf> {
    let cfg = bls::load(root).ok()?;
    let e = cfg.entries.get(bls::default_index(&cfg.conf, &cfg.entries))?;
    Some(PathBuf::from(battery::firmware_path(&e.cmdline())?))
}

/// PID 1. Never returns.
fn run_init() -> ! {
    init::setup();
    init::log(&format!("nixmo-loader {VERSION} starting"));
    // First thing: a watchdog left running by the bootloader would reset
    // the phone a few seconds from now.
    let n = init::stop_watchdogs();
    init::log(&format!("stopped {n} watchdog(s)"));
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    // The simple-framebuffer usually exists before init runs; give it a
    // moment in case it doesn't.
    let fb_path = Path::new("/dev/fb0");
    for _ in 0..20 {
        if fb_path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // The USB console comes up in the background once the controller has
    // probed; it carries the log and takes key presses.
    let device = device_info();
    let serial_number = device.iter().find(|(l, _)| l == "SERIAL NUMBER").map_or("nixmo-loader", |(_, v)| v.as_str());
    let remote = serial::start(serial_number);
    let input = input::Input::Evdev(input::Evdev::new().with_remote(remote));
    let mut ui = Ui { screen: open_screen(Some(fb_path)), input };
    ui.status(&["Looking for NixOS..."], false);

    let root = Path::new("/sysroot");
    let failure = match init::find_partition("userdata", Duration::from_secs(20)) {
        None => {
            init::log_waiting_devices();
            "No userdata partition found".to_string()
        }
        Some(dev) => match init::mount_root(&dev, "/sysroot") {
            Err(e) => e,
            Ok(()) => {
                // The watchdog driver has usually probed by now.
                let n = init::stop_watchdogs();
                init::log(&format!("stopped {n} watchdog(s)"));
                init::log_hardware();
                let mut mode = Mode { dry_run: false, as_init: true, adsp: None, adsp_start: None };
                // The ADSP firmware is a tree of /nix/store links.
                if let Err(e) = init::bind_mount("/sysroot/nix", "/nix") {
                    init::log(&e);
                }
                let firmware = default_firmware(root);
                if battery::charger_boot(&cmdline) {
                    init::log("started by a charger: charging screen");
                    let adsp = battery::start_adsp(firmware.as_deref());
                    if let Err(e) = &adsp {
                        init::log(e);
                    }
                    mode.adsp = adsp.as_ref().ok().cloned();
                    if !charging_loop(&mut ui, adsp.err()) {
                        init::log("charger unplugged: powering off");
                        mode.stop_adsp();
                        init::reboot(init::Reboot::PowerOff);
                    }
                } else {
                    // For the BATTERY line: in the background, so the menu
                    // doesn't wait for it.
                    mode.adsp_start = Some(std::thread::spawn(move || battery::start_adsp(firmware.as_deref())));
                }
                match menu_loop(&mut ui, root, &mut mode) {
                    Ok(()) => "Menu closed".to_string(),
                    Err(e) => e,
                }
            }
        },
    };
    init::log(&failure);

    // Nothing to boot: offer the reboot actions only.
    let mut menu = Menu {
        choices: action_choices(),
        selected: 0,
        default: 0,
        timeout: None,
        device: device_info(),
        refresh: Some(device_info),
        message: Some(failure),
    };
    loop {
        let kind = match ui.run(&mut menu) {
            Action::PowerOff => init::Reboot::PowerOff,
            Action::Reboot => init::Reboot::Restart,
            _ => init::Reboot::Bootloader,
        };
        menu.message = Some(init::reboot(kind));
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut a = Args { rest: args };
    if a.rest.is_empty() {
        return Err(USAGE.into());
    }
    let cmd = a.rest.remove(0);
    let root = PathBuf::from(a.value("--root")?.unwrap_or_else(|| "/".into()));
    match cmd.as_str() {
        "menu" => {
            let sim = a.flag("--sim");
            let dry_run = a.flag("--dry-run") || sim;
            let fb = a.value("--fb")?;
            a.done()?;
            let (screen, input) = if sim || fb.is_none() {
                (Screen::Text, input::Input::Terminal(input::Terminal::new()))
            } else {
                (open_screen(fb.as_deref().map(Path::new)), input::Input::Evdev(input::Evdev::new()))
            };
            let mut ui = Ui { screen, input };
            menu_loop(&mut ui, &root, &mut Mode { dry_run, as_init: false, adsp: None, adsp_start: None })
        }
        "screenshot" => {
            let charging = a.value("--charging")?;
            let rest = a.done()?;
            let [out] = rest.as_slice() else { return Err("screenshot needs an output file".into()) };
            let mut c = ui::Canvas::new(1080, 2400);
            match charging {
                Some(p) => {
                    let capacity = p.parse::<u8>().map_err(|e| format!("--charging: {e}"))?;
                    let b = battery::Battery {
                        capacity: Some(capacity),
                        status: Some("Charging".into()),
                        external_power: true,
                        charger: Some(battery::Charger { microvolts: 8_800_000, microamps: 960_000 }),
                        time_to_full: Some(1800),
                        current_ua: Some(-1_410_000),
                    };
                    ui::draw_charging(&mut c, &ChargeView { battery: Some(b), ..Default::default() });
                }
                None => {
                    let cfg = bls::load(&root).map_err(|e| e.to_string())?;
                    let device = vec![
                        kv("PRODUCT", "Nothing Phone (1)"),
                        kv("SERIAL NUMBER", "6ac5cc64"),
                        kv("BATTERY", "84%, charging"),
                        kv("LOADER", format!("nixmo-loader {VERSION}")),
                    ];
                    let menu = build_menu(&cfg, device);
                    let deadline = menu.timeout.map(|t| Instant::now() + t);
                    ui::draw_menu(&mut c, &menu, deadline);
                }
            }
            std::fs::write(out, c.ppm()).map_err(|e| format!("{out}: {e}"))
        }
        "boot" => {
            let dry_run = a.flag("--dry-run");
            let load_only = a.flag("--load-only");
            let rest = a.done()?;
            let [id] = rest.as_slice() else { return Err("boot needs one entry id".into()) };
            let id = id.strip_suffix(".conf").unwrap_or(id);
            let cfg = bls::load(&root).map_err(|e| e.to_string())?;
            let e = cfg.entries.iter().find(|e| e.id == id).ok_or(format!("no entry {id}"))?;
            let host = kexec::Host::probe().map_err(|e| e.to_string())?;
            let plan = plan_entry(&root, e, &host)?;
            print!("{}", plan.describe());
            if dry_run {
                return Ok(());
            }
            kexec::load(&plan).map_err(|e| e.to_string())?;
            if load_only {
                println!("loaded; start it with `systemctl kexec`");
                return Ok(());
            }
            Err(kexec::execute().to_string())
        }
        "install" => {
            let limit = a.value("--limit")?.map(|v| v.parse::<usize>()).transpose().map_err(|e| e.to_string())?;
            let timeout = match a.value("--timeout")?.as_deref() {
                None => Some(10),
                Some("none" | "menu-force") => None,
                Some(v) => Some(v.parse::<u32>().map_err(|e| format!("--timeout: {e}"))?),
            };
            let device_tree = a.value("--device-tree")?;
            let distro_name = a.value("--distro-name")?.unwrap_or_else(|| "NixOS".into());
            let rest = a.done()?;
            let opts = install::Options {
                root,
                limit: limit.unwrap_or(10),
                timeout,
                device_tree,
                default_toplevel: rest.first().map(PathBuf::from),
                distro_name,
            };
            let ids = install::install(&opts).map_err(|e| e.to_string())?;
            println!("nixmo-loader: wrote {} boot entries", ids.len());
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

fn main() -> ExitCode {
    if std::process::id() == 1 {
        run_init();
    }
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nixmo-loader: {e}");
            ExitCode::FAILURE
        }
    }
}
