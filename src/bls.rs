//! Boot Loader Specification (Type #1) entries, as systemd-boot reads them.
//!
//! `$BOOT/loader/loader.conf` and `$BOOT/loader/entries/*.conf`, where
//! `$BOOT` is `/boot` on the root filesystem. Paths in an entry (`linux`,
//! `initrd`, `devicetree`) are relative to `$BOOT`, as in the spec. The
//! entries are the ones NixOS's systemd-boot builder writes (or
//! `nixmo-loader install`, which writes the same thing); `Details` decodes
//! their `version` line back into the generation it describes.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::Path;

/// `$BOOT`, relative to the root filesystem.
pub const BOOT_DIR: &str = "boot";
/// Directory of `loader.conf` and `entries/`, relative to the root.
pub const LOADER_DIR: &str = "boot/loader";

/// A path from an entry (relative to `$BOOT`), as found under `root`.
pub fn boot_file(root: &Path, p: &str) -> std::path::PathBuf {
    root.join(BOOT_DIR).join(p.trim_start_matches('/'))
}

/// Entry id from a file name: without `.conf` and without a boot counter
/// (`+3` or `+2-1`), as systemd-boot does.
pub fn entry_id(file_name: &str) -> Option<&str> {
    let id = file_name.strip_suffix(".conf")?;
    if let Some((base, counter)) = id.rsplit_once('+') {
        let mut parts = counter.splitn(2, '-');
        let ok = parts.all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()));
        if ok {
            return Some(base);
        }
    }
    Some(id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Timeout {
    /// Boot the default entry after this many seconds.
    Seconds(u32),
    /// Show the menu until something is chosen (`menu-force`).
    Forever,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderConf {
    pub timeout: Timeout,
    /// Glob matched against entry ids, with or without `.conf`.
    pub default: Option<String>,
}

impl Default for LoaderConf {
    fn default() -> Self {
        LoaderConf { timeout: Timeout::Seconds(10), default: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    /// File name without `.conf`.
    pub id: String,
    pub title: Option<String>,
    pub version: Option<String>,
    pub machine_id: Option<String>,
    pub sort_key: Option<String>,
    pub linux: Option<String>,
    pub initrd: Vec<String>,
    pub options: Vec<String>,
    pub devicetree: Option<String>,
    pub architecture: Option<String>,
}

impl Entry {
    /// Kernel command line: all `options` lines joined.
    pub fn cmdline(&self) -> String {
        self.options.join(" ")
    }

    pub fn display_title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.id)
    }

    pub fn details(&self) -> Details {
        Details::decode(self.title.as_deref(), self.version.as_deref())
    }
}

/// What a NixOS entry says about its generation.
///
/// systemd-boot's builder writes `title NixOS[ [profile]][ (specialisation)]`
/// and `version Generation N <bootspec label>, built on YYYY-MM-DD`, where
/// the label is `NixOS <codename> <version> (Linux <kernel>)`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Details {
    pub generation: Option<u64>,
    pub profile: Option<String>,
    pub specialisation: Option<String>,
    /// The bootspec label without the kernel part, e.g. `NixOS Xantusia 26.11.20261008.e7439b6`.
    pub system: Option<String>,
    pub kernel: Option<String>,
    pub built_on: Option<String>,
}

impl Details {
    pub fn decode(title: Option<&str>, version: Option<&str>) -> Details {
        let mut d = Details::default();
        if let Some(t) = title {
            if let (Some(a), Some(b)) = (t.find(" ["), t.rfind(']'))
                && b > a
            {
                d.profile = Some(t[a + 2..b].to_string());
            }
            if t.ends_with(')')
                && let Some(a) = t.rfind(" (")
            {
                d.specialisation = Some(t[a + 2..t.len() - 1].to_string());
            }
        }
        let Some(v) = version else { return d };
        let Some(rest) = v.strip_prefix("Generation ") else { return d };
        let (num, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        d.generation = num.parse().ok();
        let (label, date) = match rest.rsplit_once(", built on ") {
            Some((l, date)) => (l, Some(date)),
            None => (rest, None),
        };
        d.built_on = date.map(str::to_string);
        match label.rsplit_once(" (Linux ") {
            Some((sys, k)) => {
                d.system = Some(sys.to_string()).filter(|s| !s.is_empty());
                d.kernel = Some(k.trim_end_matches(')').to_string());
            }
            None => d.system = Some(label.to_string()).filter(|s| !s.is_empty()),
        }
        d
    }

    /// Short name for the menu bar: `NixOS 42`, `NixOS 42 (spec)`.
    pub fn short_name(&self, title: &str) -> String {
        let base = title.split(" [").next().unwrap_or(title);
        let base = base.split(" (").next().unwrap_or(base);
        let mut s = match self.generation {
            Some(g) => format!("{base} {g}"),
            None => title.to_string(),
        };
        if self.generation.is_some() {
            if let Some(p) = &self.profile {
                s += &format!(" [{p}]");
            }
            if let Some(sp) = &self.specialisation {
                s += &format!(" ({sp})");
            }
        }
        s
    }
}

/// Split a line into key and value: the key is the first word, the value
/// the rest with surrounding whitespace removed. Comments and blank lines
/// give `None`.
fn key_value(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    match line.find(char::is_whitespace) {
        Some(i) => Some((&line[..i], line[i..].trim())),
        None => Some((line, "")),
    }
}

pub fn parse_loader_conf(text: &str) -> LoaderConf {
    let mut conf = LoaderConf::default();
    for (key, value) in text.lines().filter_map(key_value) {
        match key {
            "timeout" => {
                conf.timeout = match value {
                    "menu-force" => Timeout::Forever,
                    "menu-hidden" | "menu-disabled" => Timeout::Seconds(0),
                    v => v.parse().map(Timeout::Seconds).unwrap_or(conf.timeout),
                }
            }
            "default" if !value.is_empty() => conf.default = Some(value.to_string()),
            _ => {}
        }
    }
    conf
}

pub fn parse_entry(id: &str, text: &str) -> Entry {
    let mut e = Entry { id: id.to_string(), ..Default::default() };
    for (key, value) in text.lines().filter_map(key_value) {
        let v = value.to_string();
        match key {
            "title" => e.title = Some(v),
            "version" => e.version = Some(v),
            "machine-id" => e.machine_id = Some(v),
            "sort-key" => e.sort_key = Some(v),
            "linux" => e.linux = Some(v),
            "initrd" => e.initrd.extend(value.split_whitespace().map(String::from)),
            "options" => e.options.push(v),
            "devicetree" => e.devicetree = Some(v),
            "architecture" => e.architecture = Some(v),
            _ => {}
        }
    }
    e
}

/// Version comparison in the spirit of systemd's `strverscmp_improved`:
/// runs of digits compare numerically, everything else byte by byte.
pub fn vercmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        match (i < a.len(), j < b.len()) {
            (false, false) => return Ordering::Equal,
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            _ => {}
        }
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na = trim_zeros(&a[si..i]);
            let nb = trim_zeros(&b[sj..j]);
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[i].cmp(&b[j]);
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
}

fn trim_zeros(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&c| c == b'0').count();
    &s[n..]
}

/// systemd-boot's order: entries with a sort-key first, by sort-key, then
/// machine-id, then version newest first; then the rest by id, newest first.
pub fn compare(a: &Entry, b: &Entry) -> Ordering {
    match (&a.sort_key, &b.sort_key) {
        (Some(x), Some(y)) => x
            .cmp(y)
            .then_with(|| a.machine_id.cmp(&b.machine_id))
            .then_with(|| match (&a.version, &b.version) {
                (Some(va), Some(vb)) => vercmp(vb, va),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| vercmp(&b.id, &a.id)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => vercmp(&b.id, &a.id),
    }
}

/// Shell-style glob with `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// Index of the default entry: the first (in menu order) whose id matches
/// `default`, else the first entry.
pub fn default_index(conf: &LoaderConf, entries: &[Entry]) -> usize {
    conf.default
        .as_deref()
        .and_then(|pat| {
            entries.iter().position(|e| {
                glob_match(pat, &e.id) || glob_match(pat, &format!("{}.conf", e.id))
            })
        })
        .unwrap_or(0)
}

#[derive(Debug, Default)]
pub struct Config {
    pub conf: LoaderConf,
    /// Sorted into menu order.
    pub entries: Vec<Entry>,
    /// Entries that could not be read, with the reason.
    pub problems: Vec<String>,
}

/// Read `loader.conf` and every entry under `root/boot/loader`. Entries
/// without a `linux` line, or for another architecture, are skipped.
pub fn load(root: &Path) -> io::Result<Config> {
    let dir = root.join(LOADER_DIR);
    let mut cfg = Config::default();
    match fs::read_to_string(dir.join("loader.conf")) {
        Ok(text) => cfg.conf = parse_loader_conf(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => cfg.problems.push(format!("loader.conf: {e}")),
    }
    for dent in fs::read_dir(dir.join("entries"))? {
        let dent = dent?;
        let name = dent.file_name().to_string_lossy().into_owned();
        let Some(id) = entry_id(&name) else { continue };
        match fs::read_to_string(dent.path()) {
            Ok(text) => {
                let e = parse_entry(id, &text);
                if e.linux.is_none() {
                    cfg.problems.push(format!("{name}: no linux line"));
                } else if e.architecture.as_deref().is_some_and(|a| a != "aa64") {
                    // Not for us; systemd-boot skips these too.
                } else {
                    cfg.entries.push(e);
                }
            }
            Err(e) => cfg.problems.push(format!("{name}: {e}")),
        }
    }
    cfg.entries.sort_by(compare);
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_conf() {
        let c = parse_loader_conf("# c\ntimeout 15\ndefault nixos-generation-4.conf\nfoo bar\n");
        assert_eq!(c.timeout, Timeout::Seconds(15));
        assert_eq!(c.default.as_deref(), Some("nixos-generation-4.conf"));
        assert_eq!(parse_loader_conf("timeout menu-force").timeout, Timeout::Forever);
        assert_eq!(parse_loader_conf("timeout x").timeout, Timeout::Seconds(10));
    }

    #[test]
    fn entry() {
        let e = parse_entry(
            "nixos-generation-3",
            "title  NixOS generation 3\nversion 3 (Linux 7.2.9)\nlinux /nix/store/a/Image\n\
             initrd /nix/store/b/initrd\noptions init=/x/init\noptions quiet\n",
        );
        assert_eq!(e.display_title(), "NixOS generation 3");
        assert_eq!(e.linux.as_deref(), Some("/nix/store/a/Image"));
        assert_eq!(e.initrd, vec!["/nix/store/b/initrd"]);
        assert_eq!(e.cmdline(), "init=/x/init quiet");
    }

    #[test]
    fn versions() {
        assert_eq!(vercmp("10", "9"), Ordering::Greater);
        assert_eq!(vercmp("generation-9", "generation-10"), Ordering::Less);
        assert_eq!(vercmp("7.2.9", "7.2.10"), Ordering::Less);
        assert_eq!(vercmp("007", "7"), Ordering::Equal);
    }

    #[test]
    fn order_and_default() {
        let mk = |id: &str, v: &str| Entry {
            id: id.into(),
            sort_key: Some("nixos".into()),
            version: Some(v.into()),
            linux: Some("/k".into()),
            ..Default::default()
        };
        let mut es = vec![mk("nixos-generation-9", "9 (x)"), mk("nixos-generation-10", "10 (x)"),
                          Entry { id: "other".into(), ..Default::default() }];
        es.sort_by(compare);
        let ids: Vec<_> = es.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["nixos-generation-10", "nixos-generation-9", "other"]);
        let conf = LoaderConf { default: Some("nixos-generation-9.conf".into()), ..Default::default() };
        assert_eq!(default_index(&conf, &es), 1);
        let conf = LoaderConf { default: Some("nixos-*".into()), ..Default::default() };
        assert_eq!(default_index(&conf, &es), 0);
    }

    #[test]
    fn ids() {
        assert_eq!(entry_id("nixos-abc.conf"), Some("nixos-abc"));
        assert_eq!(entry_id("nixos-abc+3.conf"), Some("nixos-abc"));
        assert_eq!(entry_id("nixos-abc+2-1.conf"), Some("nixos-abc"));
        assert_eq!(entry_id("a+b.conf"), Some("a+b"));
        assert_eq!(entry_id("x.txt"), None);
    }

    #[test]
    fn decode_systemd_boot() {
        let d = Details::decode(
            Some("NixOS (no-phosh)"),
            Some("Generation 42 NixOS Xantusia 26.11.20261008.e7439b6 (Linux 7.2.9), built on 2026-11-30"),
        );
        assert_eq!(d.generation, Some(42));
        assert_eq!(d.system.as_deref(), Some("NixOS Xantusia 26.11.20261008.e7439b6"));
        assert_eq!(d.kernel.as_deref(), Some("7.2.9"));
        assert_eq!(d.built_on.as_deref(), Some("2026-11-30"));
        assert_eq!(d.specialisation.as_deref(), Some("no-phosh"));
        assert_eq!(d.short_name("NixOS (no-phosh)"), "NixOS 42 (no-phosh)");
        let d = Details::decode(Some("Arch"), Some("6.1"));
        assert_eq!(d.generation, None);
        assert_eq!(d.short_name("Arch"), "Arch");
    }

    #[test]
    fn globs() {
        assert!(glob_match("nixos-*", "nixos-generation-3"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a*d", "abc"));
        assert!(glob_match("*", ""));
    }
}
