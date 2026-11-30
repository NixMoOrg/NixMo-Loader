//! `nixmo-loader install`: write systemd-boot entries for the generations.
//!
//! Writes the same files NixOS's systemd-boot builder
//! (nixos/modules/system/boot/loader/systemd-boot/systemd-boot-builder.py)
//! writes, without bootctl or an EFI system partition:
//!
//! - each generation's kernel, initrd and device tree copied to
//!   `/boot/EFI/nixos/<store dir>-<file>.efi`;
//! - one entry per generation and specialisation, named after the SHA-256
//!   of its contents, `/boot/loader/entries/nixos-<sha256>.conf`;
//! - `/boot/loader/loader.conf` with the timeout and default entry;
//!
//! and removes kernels, initrds and `nixos-*` entries no generation uses.
//! Everything comes from each generation's bootspec (`boot.json`).
//!
//! Called by NixOS as the boot loader installer, and at image build time
//! against a staged root (`--root`).

use crate::bls::BOOT_DIR;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

pub struct Options {
    /// Root of the target filesystem ("/" on the device).
    pub root: PathBuf,
    /// Keep the newest this many generations of each profile (0 = all).
    pub limit: usize,
    /// Menu timeout in seconds; None waits for a choice (`menu-force`).
    pub timeout: Option<u32>,
    /// Device tree for generations whose bootspec has none, relative to
    /// the generation's `dtbs`, e.g. `qcom/sm7325-nothing-spacewar.dtb`.
    pub device_tree: Option<String>,
    /// The system being installed (NixOS passes the new toplevel). It
    /// becomes the default; without it, `nixos-*` (the newest).
    pub default_toplevel: Option<PathBuf>,
    pub distro_name: String,
}

const PROFILES: &str = "/nix/var/nix/profiles";
const STORE: &str = "/nix/store";
const NIXOS_DIR: &str = "EFI/nixos";

fn other(msg: String) -> io::Error {
    io::Error::other(msg)
}

/// Resolve `path` (absolute, as seen from inside `root`) following
/// symlinks, with absolute link targets taken relative to `root` too.
pub fn resolve(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let parts = |p: &Path| -> Vec<std::ffi::OsString> {
        p.components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_os_string()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect()
    };
    let mut todo: Vec<_> = parts(path).into_iter().rev().collect();
    let mut out = PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = todo.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        let candidate = out.join(&part);
        let disk = on_disk(root, &candidate);
        if fs::symlink_metadata(&disk)?.file_type().is_symlink() {
            hops += 1;
            if hops > 40 {
                return Err(other(format!("{}: too many symlinks", path.display())));
            }
            let target = fs::read_link(&disk)?;
            if target.is_absolute() {
                out = PathBuf::from("/");
            }
            todo.extend(parts(&target).into_iter().rev());
        } else {
            out = candidate;
        }
    }
    Ok(out)
}

fn on_disk(root: &Path, abs: &Path) -> PathBuf {
    root.join(abs.strip_prefix("/").unwrap_or(abs))
}

/// `SOURCE_DATE_EPOCH`, the reproducible-builds timestamp, if set.
fn source_date_epoch() -> Option<i64> {
    std::env::var("SOURCE_DATE_EPOCH").ok()?.trim().parse().ok()
}

/// YYYY-MM-DD for a Unix time (UTC).
pub fn date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// A bootspec (`boot.json`), the fields the builder uses.
#[derive(Debug, Clone)]
pub struct BootSpec {
    pub init: String,
    pub initrd: Option<String>,
    pub kernel: String,
    pub kernel_params: Vec<String>,
    pub label: String,
    pub sort_key: String,
    pub devicetree: Option<String>,
    pub extra_initrds: Vec<String>,
    pub specialisations: BTreeMap<String, BootSpec>,
}

pub fn parse_bootspec(v: &Value) -> Result<BootSpec, String> {
    let main = v.get("org.nixos.bootspec.v1").ok_or("no org.nixos.bootspec.v1")?;
    let s = |o: &Value, k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    let ext = v.get("org.nixos.systemd-boot");
    let mut specialisations = BTreeMap::new();
    if let Some(Value::Object(m)) = v.get("org.nixos.specialisation.v1") {
        for (name, sv) in m {
            specialisations.insert(name.clone(), parse_bootspec(sv)?);
        }
    }
    Ok(BootSpec {
        init: s(main, "init").ok_or("bootspec has no init")?,
        initrd: s(main, "initrd"),
        kernel: s(main, "kernel").ok_or("bootspec has no kernel")?,
        kernel_params: main
            .get("kernelParams")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        label: s(main, "label").unwrap_or_default(),
        sort_key: ext.and_then(|e| s(e, "sortKey")).unwrap_or_else(|| "nixos".into()),
        devicetree: ext.and_then(|e| s(e, "devicetree")),
        extra_initrds: v
            .get("org.nixos.extra-initrd.v1")
            .and_then(|e| e.get("paths"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        specialisations,
    })
}

/// Where a store file is copied: `EFI/nixos/<store dir>-<file name>.efi`
/// (or `<store dir>.efi` when the file is the store path itself).
fn boot_path(root: &Path, file: &Path) -> io::Result<(String, PathBuf)> {
    let real = resolve(root, file)?;
    let rel = real
        .strip_prefix(STORE)
        .map_err(|_| other(format!("{}: not in {STORE}", real.display())))?;
    let subdir = rel.components().next().ok_or_else(|| other("empty store path".into()))?;
    let subdir = subdir.as_os_str().to_string_lossy();
    let name = real.file_name().unwrap_or_default().to_string_lossy();
    let path = if name == subdir {
        format!("{NIXOS_DIR}/{name}.efi")
    } else {
        format!("{NIXOS_DIR}/{subdir}-{name}.efi")
    };
    Ok((path, real))
}

/// One profile generation: `/nix/var/nix/profiles/system-N-link` or
/// `.../system-profiles/<profile>-N-link`.
#[derive(Debug, Clone)]
struct Generation {
    profile: Option<String>,
    number: u64,
    link: PathBuf,
}

fn generations(root: &Path, profile: Option<&str>) -> io::Result<Vec<Generation>> {
    let (dir, prefix) = match profile {
        Some(p) => (Path::new(PROFILES).join("system-profiles"), format!("{p}-")),
        None => (PathBuf::from(PROFILES), "system-".to_string()),
    };
    let mut gens = Vec::new();
    for dent in fs::read_dir(on_disk(root, &dir))? {
        let name = dent?.file_name().to_string_lossy().into_owned();
        let Some(n) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix("-link")) else { continue };
        let Ok(number) = n.parse() else { continue };
        gens.push(Generation { profile: profile.map(str::to_string), number, link: dir.join(&name) });
    }
    gens.sort_by_key(|g| g.number);
    Ok(gens)
}

fn profiles(root: &Path) -> Vec<String> {
    let dir = on_disk(root, &Path::new(PROFILES).join("system-profiles"));
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<String> = rd
        .flatten()
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with("-link"))
        .collect();
    out.sort();
    out
}

/// A file to put under `/boot`.
enum BootFile {
    Copy { path: String, source: PathBuf },
    Entry { path: String, contents: Vec<u8> },
}

impl BootFile {
    fn path(&self) -> &str {
        match self {
            BootFile::Copy { path, .. } | BootFile::Entry { path, .. } => path,
        }
    }
}

struct EntryFiles {
    files: Vec<BootFile>,
    /// `nixos-<sha256>.conf`, as loader.conf refers to it.
    id: String,
}

#[allow(clippy::too_many_arguments)]
fn entry_files(root: &Path, opts: &Options, g: &Generation, specialisation: Option<&str>,
               spec: &BootSpec, system_dir: &Path, machine_id: Option<&str>) -> io::Result<EntryFiles> {
    let mut files = Vec::new();
    let mut copy = |file: &str| -> io::Result<String> {
        let (path, source) = boot_path(root, Path::new(file))?;
        files.push(BootFile::Copy { path: path.clone(), source });
        Ok(path)
    };
    let kernel = copy(&spec.kernel)?;
    let initrd = spec.initrd.as_deref().map(&mut copy).transpose()?;
    let devicetree = match &spec.devicetree {
        Some(dt) => Some(copy(dt)?),
        None => match &opts.device_tree {
            Some(name) => match resolve(root, &system_dir.join("dtbs").join(name)) {
                Ok(real) if on_disk(root, &real).is_file() => Some(copy(&real.to_string_lossy())?),
                _ => None,
            },
            None => None,
        },
    };

    // As nixpkgs' systemd-boot builder: the system directory's ctime. But
    // a build that sets SOURCE_DATE_EPOCH (an image builder writing the
    // first entry) gets that instead: the image's file system carries it
    // as every timestamp, so the device later computes the same date and
    // the same entry, rather than renaming it on the first switch.
    let build_time = match source_date_epoch() {
        Some(t) => t,
        None => fs::metadata(on_disk(root, &resolve(root, system_dir)?))?.ctime(),
    };
    let mut title = opts.distro_name.clone();
    if let Some(p) = &g.profile {
        title += &format!(" [{p}]");
    }
    if let Some(s) = specialisation {
        title += &format!(" ({s})");
    }

    let mut params = vec![format!("init={}", spec.init)];
    params.extend(spec.kernel_params.iter().cloned());
    let mut lines = vec![
        format!("title {title}"),
        format!("version Generation {} {}, built on {}", g.number, spec.label, date(build_time)),
        format!("linux /{kernel}"),
    ];
    if let Some(i) = &initrd {
        lines.push(format!("initrd /{i}"));
    }
    lines.extend(spec.extra_initrds.iter().map(|i| format!("initrd /{i}")));
    lines.push(format!("options {}", params.join(" ")));
    if let Some(m) = machine_id {
        lines.push(format!("machine-id {m}"));
    }
    if let Some(dt) = &devicetree {
        lines.push(format!("devicetree /{dt}"));
    }
    lines.push(format!("sort-key {}", spec.sort_key));

    let contents = lines.join("\n").into_bytes();
    let hash: String = Sha256::digest(&contents).iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("nixos-{hash}.conf");
    files.push(BootFile::Entry { path: format!("loader/entries/{id}"), contents });
    Ok(EntryFiles { files, id })
}

/// Write `contents` (or copy `source`) to `path` unless it exists, via a
/// temporary file and rename.
fn write_new(path: &Path, data: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create(&tmp)?;
    data(&mut f)?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

fn bootspec_of(root: &Path, system_dir: &Path) -> Option<Result<BootSpec, String>> {
    let path = resolve(root, &system_dir.join("boot.json")).ok()?;
    let text = fs::read_to_string(on_disk(root, &path)).ok()?;
    Some(
        serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("{}: {e}", path.display()))
            .and_then(|v| parse_bootspec(&v)),
    )
}

/// Returns the entry ids written.
pub fn install(opts: &Options) -> io::Result<Vec<String>> {
    let root = &opts.root;
    let boot = on_disk(root, &Path::new("/").join(BOOT_DIR));
    fs::create_dir_all(boot.join(NIXOS_DIR))?;
    fs::create_dir_all(boot.join("loader/entries"))?;

    let machine_id = fs::read_to_string(root.join("etc/machine-id"))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty());
    let default_toplevel = opts.default_toplevel.as_ref().map(|p| resolve(root, p)).transpose()?;

    let mut gens = Vec::new();
    for profile in std::iter::once(None).chain(profiles(root).into_iter().map(Some)) {
        let mut g = generations(root, profile.as_deref())?;
        if opts.limit > 0 && g.len() > opts.limit {
            g.drain(..g.len() - opts.limit);
        }
        gens.extend(g);
    }
    if gens.is_empty() {
        return Err(other("no system generations found; refusing to remove all boot entries".into()));
    }

    let mut files: Vec<BootFile> = Vec::new();
    let mut ids = Vec::new();
    let mut default_id = None;
    for g in &gens {
        let spec = match bootspec_of(root, &g.link) {
            Some(Ok(s)) => s,
            Some(Err(e)) => return Err(other(e)),
            None => {
                eprintln!("nixmo-loader: skipping generation {}: no boot.json", g.number);
                continue;
            }
        };
        let is_default = |s: &BootSpec| {
            default_toplevel.as_ref().is_some_and(|d| Path::new(&s.init).parent() == Some(d.as_path()))
        };
        let e = entry_files(root, opts, g, None, &spec, &g.link, machine_id.as_deref())?;
        if is_default(&spec) {
            default_id = Some(e.id.clone());
        }
        ids.push(e.id);
        files.extend(e.files);
        for (name, sspec) in &spec.specialisations {
            let dir = g.link.join("specialisation").join(name);
            let e = entry_files(root, opts, g, Some(name), sspec, &dir, machine_id.as_deref())?;
            if is_default(sspec) {
                default_id = Some(e.id.clone());
            }
            ids.push(e.id);
            files.extend(e.files);
        }
    }

    // Garbage-collect first, as the builder does.
    let keep: BTreeSet<PathBuf> = files.iter().map(|f| boot.join(f.path())).collect();
    for dir in [boot.join(NIXOS_DIR), boot.join("loader/entries")] {
        for dent in fs::read_dir(&dir)? {
            let dent = dent?;
            let name = dent.file_name().to_string_lossy().into_owned();
            let ours = dir.ends_with(NIXOS_DIR) || (name.starts_with("nixos-") && name.ends_with(".conf"));
            if ours && dent.path().is_file() && !keep.contains(&dent.path()) {
                fs::remove_file(dent.path())?;
            }
        }
    }

    // Kernels and initrds before the entries that refer to them.
    let mut seen = BTreeSet::new();
    for f in &files {
        if !seen.insert(f.path().to_string()) {
            continue;
        }
        let dest = boot.join(f.path());
        match f {
            BootFile::Copy { source, .. } => {
                let src = on_disk(root, source);
                write_new(&dest, |out| io::copy(&mut fs::File::open(&src)?, out).map(|_| ()))?;
            }
            BootFile::Entry { contents, .. } => write_new(&dest, |out| out.write_all(contents))?,
        }
    }

    let mut conf = String::new();
    conf += &match opts.timeout {
        Some(t) => format!("timeout {t}\n"),
        None => "timeout menu-force\n".to_string(),
    };
    conf += &format!("default {}\n", default_id.as_deref().unwrap_or("nixos-*"));
    conf += "editor 0\nconsole-mode keep\n";
    let lc = boot.join("loader/loader.conf");
    let tmp = lc.with_extension("tmp");
    fs::write(&tmp, conf)?;
    fs::rename(&tmp, &lc)?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_795_996_800), "2026-11-30");
    }

    /// A store with one kernel and a system toplevel with a bootspec.
    fn fake_system(root: &Path, name: &str, specialise: bool) -> PathBuf {
        let store = root.join("nix/store");
        let k = store.join(format!("{name}-linux-7.2.9"));
        fs::create_dir_all(k.join("dtbs/qcom")).unwrap();
        fs::write(k.join("Image"), format!("kernel {name}")).unwrap();
        fs::write(k.join("dtbs/qcom/x.dtb"), "dtb").unwrap();
        let i = store.join(format!("{name}-initrd-linux-7.2.9"));
        fs::create_dir_all(&i).unwrap();
        fs::write(i.join("initrd"), "initrd").unwrap();
        let top_rel = format!("/nix/store/{name}-nixos-system");
        let top = root.join(&top_rel[1..]);
        fs::create_dir_all(&top).unwrap();
        symlink(format!("/nix/store/{name}-linux-7.2.9/dtbs"), top.join("dtbs")).unwrap();
        let spec = |top: &str| {
            serde_json::json!({
                "init": format!("{top}/init"),
                "initrd": format!("/nix/store/{name}-initrd-linux-7.2.9/initrd"),
                "kernel": format!("/nix/store/{name}-linux-7.2.9/Image"),
                "kernelParams": ["quiet", "loglevel=4"],
                "label": "NixOS Xantusia 26.11.20261008.e7439b6 (Linux 7.2.9)",
                "system": "aarch64-linux",
                "toplevel": top,
            })
        };
        let mut json = serde_json::json!({
            "org.nixos.bootspec.v1": spec(&top_rel),
            "org.nixos.specialisation.v1": {},
        });
        if specialise {
            let st = format!("{top_rel}-spec");
            json["org.nixos.specialisation.v1"]["lite"] = serde_json::json!({
                "org.nixos.bootspec.v1": spec(&st),
                "org.nixos.specialisation.v1": {},
            });
            fs::create_dir_all(top.join("specialisation")).unwrap();
            fs::create_dir_all(root.join(&st[1..])).unwrap();
            symlink(&st, top.join("specialisation/lite")).unwrap();
        }
        fs::write(top.join("boot.json"), json.to_string()).unwrap();
        PathBuf::from(top_rel)
    }

    #[test]
    fn writes_systemd_boot_entries() {
        let root = std::env::temp_dir().join(format!("nixmo-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let prof = root.join("nix/var/nix/profiles");
        fs::create_dir_all(&prof).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/machine-id"), "0123abcd\n").unwrap();
        let a = fake_system(&root, "aaa", false);
        let b = fake_system(&root, "bbb", true);
        symlink(&a, prof.join("system-1-link")).unwrap();
        symlink(&b, prof.join("system-2-link")).unwrap();
        fs::create_dir_all(root.join("boot/loader/entries")).unwrap();
        fs::create_dir_all(root.join("boot/EFI/nixos")).unwrap();
        fs::write(root.join("boot/loader/entries/nixos-stale.conf"), "x").unwrap();
        fs::write(root.join("boot/loader/entries/other.conf"), "x").unwrap();
        fs::write(root.join("boot/EFI/nixos/old-Image.efi"), "x").unwrap();

        let opts = Options {
            root: root.clone(), limit: 10, timeout: Some(10),
            device_tree: Some("qcom/x.dtb".into()), default_toplevel: Some(a.clone()),
            distro_name: "NixOS".into(),
        };
        let ids = install(&opts).unwrap();
        assert_eq!(ids.len(), 3);
        assert!(!root.join("boot/loader/entries/nixos-stale.conf").exists());
        assert!(root.join("boot/loader/entries/other.conf").exists());
        assert!(!root.join("boot/EFI/nixos/old-Image.efi").exists());
        assert_eq!(fs::read_to_string(root.join("boot/EFI/nixos/aaa-linux-7.2.9-Image.efi")).unwrap(), "kernel aaa");

        let cfg = crate::bls::load(&root).unwrap();
        assert_eq!(cfg.entries.len(), 3);
        let def = &cfg.entries[crate::bls::default_index(&cfg.conf, &cfg.entries)];
        assert_eq!(def.details().generation, Some(1));
        assert_eq!(def.linux.as_deref(), Some("/EFI/nixos/aaa-linux-7.2.9-Image.efi"));
        assert_eq!(def.devicetree.as_deref(), Some("/EFI/nixos/aaa-linux-7.2.9-x.dtb.efi"));
        assert_eq!(def.machine_id.as_deref(), Some("0123abcd"));
        assert_eq!(def.cmdline(), "init=/nix/store/aaa-nixos-system/init quiet loglevel=4");
        assert!(crate::bls::boot_file(&root, def.linux.as_deref().unwrap()).is_file());
        // Newest first; the specialisation carries its name.
        let d = cfg.entries[0].details();
        assert_eq!(d.generation, Some(2));
        assert_eq!(d.kernel.as_deref(), Some("7.2.9"));
        assert!(cfg.entries.iter().any(|e| e.details().specialisation.as_deref() == Some("lite")));

        // The entry is named after the hash of what it says.
        let name = fs::read_dir(root.join("boot/loader/entries")).unwrap().flatten()
            .map(|d| d.path()).find(|p| p.file_name().unwrap().to_str().unwrap().starts_with("nixos-")).unwrap();
        let body = fs::read(&name).unwrap();
        let hash: String = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(name.file_name().unwrap().to_str().unwrap(), format!("nixos-{hash}.conf"));

        // Running again changes nothing.
        assert_eq!(install(&opts).unwrap(), ids);
        fs::remove_dir_all(&root).unwrap();
    }
}
