//! Battery and charger state from /sys/class/power_supply.
//!
//! On Spacewar these come from the ADSP (qcom_battmgr over pmic_glink),
//! so they only exist once the ADSP is running; see `start_adsp`.

use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Battery {
    /// Percent, 0..=100.
    pub capacity: Option<u8>,
    /// `Charging`, `Discharging`, `Full`, `Not charging`, ...
    pub status: Option<String>,
    /// A charger (USB, mains, wireless) reports `online`.
    pub external_power: bool,
    /// The online charger delivering the most power, if any reports it.
    pub charger: Option<Charger>,
    /// Seconds to full, when the firmware estimates it.
    pub time_to_full: Option<u64>,
    /// The battery's own current, in µA (its sign varies by driver; on
    /// Spacewar negative while charging), for the detail line.
    pub current_ua: Option<i64>,
}

/// What the charger supplies: its input voltage and current. (The
/// battery's own power_now is not usable on Spacewar: it reads ~55 W.)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Charger {
    pub microvolts: u64,
    pub microamps: u64,
}

impl Charger {
    pub fn watts(&self) -> f64 {
        (self.microvolts as f64 / 1e6) * (self.microamps as f64 / 1e6)
    }

    /// Above plain USB's 5 V (which reads a little over 5 V): a
    /// negotiated USB-PD (or similar) contract.
    pub fn fast(&self) -> bool {
        self.microvolts > 5_500_000
    }

    /// e.g. `8.5W 8.8V 0.9A`.
    pub fn line(&self) -> String {
        format!("{:.1}W {:.1}V {:.1}A", self.watts(), self.microvolts as f64 / 1e6, self.microamps as f64 / 1e6)
    }
}

/// `1 h 10 m`, `25 m`.
pub fn duration_text(secs: u64) -> String {
    let m = secs.div_ceil(60);
    if m >= 60 { format!("{} h {} m", m / 60, m % 60) } else { format!("{m} m") }
}


impl Battery {
    /// Whether the readings are real: the battery driver registers before
    /// the DSP behind it reports anything, and until then says "Unknown"
    /// (or nothing) and no charger.
    pub fn known(&self) -> bool {
        self.capacity.is_some() && self.status.as_deref().is_some_and(|s| !s.is_empty() && s != "Unknown")
    }

    pub fn charging(&self) -> bool {
        self.status.as_deref() == Some("Charging")
    }

    pub fn full(&self) -> bool {
        self.status.as_deref() == Some("Full") || self.capacity == Some(100)
    }

    /// e.g. `BATT +1.41A`: current into (+) or out of (-) the battery. The
    /// sign follows the status, as drivers disagree on the raw sign.
    pub fn current_line(&self) -> Option<String> {
        let amps = self.current_ua?.unsigned_abs() as f64 / 1e6;
        let sign = match self.status.as_deref() {
            Some("Charging") => "+",
            Some("Discharging") => "-",
            _ => "",
        };
        Some(format!("BATT {sign}{amps:.2}A"))
    }

    /// One line for the info list, e.g. `84%, charging, 2.0 W`.
    pub fn summary(&self) -> String {
        let pct = self.capacity.map(|c| format!("{c}%")).unwrap_or_else(|| "?".into());
        let mut s = match self.status.as_deref() {
            Some(s) if !s.is_empty() && s != "Unknown" => format!("{pct}, {}", s.to_lowercase()),
            _ => pct,
        };
        if let Some(c) = self.charger.as_ref().filter(|c| c.watts() >= 0.05) {
            s += &format!(", {:.1}W", c.watts());
        }
        s
    }
}

fn read(dir: &Path, attr: &str) -> Option<String> {
    fs::read_to_string(dir.join(attr)).ok().map(|s| s.trim().to_string())
}

/// The first battery under `class_dir`, and whether any charger is online.
pub fn read_from(class_dir: &Path) -> Option<Battery> {
    let mut battery: Option<Battery> = None;
    let mut external = false;
    let mut charger: Option<Charger> = None;
    let num = |dir: &Path, attr: &str| read(dir, attr).and_then(|v| v.parse::<i64>().ok());
    let mut supplies: Vec<_> = fs::read_dir(class_dir).ok()?.flatten().map(|d| d.path()).collect();
    supplies.sort();
    for dir in supplies {
        match read(&dir, "type").as_deref() {
            Some("Battery") => {
                if battery.is_none() {
                    let ttf = num(&dir, "time_to_full_now").or_else(|| num(&dir, "time_to_full_avg"));
                    battery = Some(Battery {
                        capacity: read(&dir, "capacity").and_then(|c| c.parse::<u8>().ok()).map(|c| c.min(100)),
                        status: read(&dir, "status"),
                        external_power: false,
                        charger: None,
                        time_to_full: ttf.filter(|&t| t > 0).map(|t| t as u64),
                        current_ua: num(&dir, "current_now"),
                    });
                }
            }
            Some(_) if read(&dir, "online").as_deref() == Some("1") => {
                external = true;
                let c = Charger {
                    microvolts: num(&dir, "voltage_now").unwrap_or(0).max(0) as u64,
                    microamps: num(&dir, "current_now").unwrap_or(0).unsigned_abs(),
                };
                if charger.as_ref().is_none_or(|best| c.watts() > best.watts()) {
                    charger = Some(c);
                }
            }
            _ => {}
        }
    }
    let mut b = battery?;
    b.external_power = external || b.charging() || b.status.as_deref() == Some("Full");
    b.charger = charger;
    Some(b)
}

pub fn read_now() -> Option<Battery> {
    read_from(Path::new("/sys/class/power_supply"))
}

/// ABL boots the phone in "charger mode" when it was powered on by plugging
/// in a charger, and says so on the kernel command line.
pub fn charger_boot(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|w| w == "androidboot.mode=charger")
}

/// Start the ADSP so the battery can be read: point the firmware loader at
/// `firmware_dir` (the default generation's firmware) and start the
/// remoteproc called `adsp`. Returns its sysfs dir. The firmware directory
/// is full of absolute /nix/store links, so the root's /nix has to be
/// mounted at /nix first (see main.rs).
pub fn start_adsp(firmware_dir: Option<&Path>) -> Result<std::path::PathBuf, String> {
    if let Some(dir) = firmware_dir {
        fs::write("/sys/module/firmware_class/parameters/path", dir.to_string_lossy().as_bytes())
            .map_err(|e| format!("firmware path: {e}"))?;
    }
    let rd = fs::read_dir("/sys/class/remoteproc").map_err(|e| format!("remoteproc: {e}"))?;
    for d in rd.flatten() {
        let dir = d.path();
        if read(&dir, "name").as_deref() != Some("adsp") {
            continue;
        }
        if read(&dir, "state").as_deref() != Some("running") {
            fs::write(dir.join("state"), "start").map_err(|e| format!("starting adsp: {e}"))?;
        }
        return Ok(dir);
    }
    Err("no adsp remoteproc".into())
}

/// Stop the ADSP again before handing over to a generation, so its kernel
/// finds it as it would after U-Boot.
pub fn stop_adsp(dir: &Path) {
    if read(dir, "state").as_deref() == Some("running") {
        let _ = fs::write(dir.join("state"), "stop");
    }
}

/// `firmware_class.path=` from a kernel command line.
pub fn firmware_path(cmdline: &str) -> Option<&str> {
    cmdline.split_whitespace().find_map(|w| w.strip_prefix("firmware_class.path="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_supplies() {
        let root = std::env::temp_dir().join(format!("nixmo-psy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bat = root.join("qcom-battmgr-bat");
        let usb = root.join("qcom-battmgr-usb");
        fs::create_dir_all(&bat).unwrap();
        fs::create_dir_all(&usb).unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();
        fs::write(bat.join("capacity"), "84\n").unwrap();
        fs::write(bat.join("status"), "Charging\n").unwrap();
        fs::write(usb.join("type"), "USB\n").unwrap();
        fs::write(usb.join("online"), "1\n").unwrap();
        fs::write(usb.join("voltage_now"), "5072000\n").unwrap();
        fs::write(usb.join("current_now"), "400000\n").unwrap();
        fs::write(usb.join("usb_type"), "Unknown [SDP] DCP CDP PD\n").unwrap();
        fs::write(bat.join("time_to_full_avg"), "-1\n").unwrap();
        // A second, weaker report of the same port (UCSI's nominal values).
        let ucsi = root.join("ucsi-source-psy");
        fs::create_dir_all(&ucsi).unwrap();
        fs::write(ucsi.join("type"), "USB\n").unwrap();
        fs::write(ucsi.join("online"), "1\n").unwrap();
        fs::write(ucsi.join("voltage_now"), "5000000\n").unwrap();
        fs::write(ucsi.join("current_now"), "100000\n").unwrap();
        fs::write(ucsi.join("usb_type"), "[C] PD\n").unwrap();
        let b = read_from(&root).unwrap();
        assert_eq!(b.capacity, Some(84));
        assert!(b.external_power && b.charging());
        assert_eq!(b.time_to_full, None);
        let c = b.charger.as_ref().unwrap();
        assert_eq!(c.line(), "2.0W 5.1V 0.4A");
        assert!(!c.fast());
        assert!(Charger { microvolts: 8_800_000, microamps: 900_000 }.fast());
        fs::write(bat.join("current_now"), "-1410000\n").unwrap();
        assert_eq!(read_from(&root).unwrap().current_line().as_deref(), Some("BATT +1.41A"));
        assert_eq!(b.summary(), "84%, charging, 2.0W");
        assert_eq!(duration_text(4200), "1 h 10 m");
        assert_eq!(duration_text(90), "2 m");
        fs::write(usb.join("online"), "0\n").unwrap();
        fs::write(ucsi.join("online"), "0\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        assert!(!read_from(&root).unwrap().external_power);
        fs::write(bat.join("status"), "Unknown\n").unwrap();
        assert!(!read_from(&root).unwrap().known());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cmdline() {
        assert!(charger_boot("x androidboot.mode=charger y"));
        assert!(!charger_boot("androidboot.mode=normal"));
        assert_eq!(firmware_path("a firmware_class.path=/nix/store/f/lib/firmware b"), Some("/nix/store/f/lib/firmware"));
    }
}
