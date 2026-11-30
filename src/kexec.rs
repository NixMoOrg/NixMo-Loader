//! Loading a generation with `kexec_load` and jumping to it.
//!
//! arm64's `kexec_file_load` always hands the next kernel the *running*
//! kernel's device tree, so it cannot boot a generation with its own DTB.
//! `kexec_load` leaves placement to us: we put the kernel, initrd and the
//! fixed-up DTB in free RAM, plus a few instructions of "purgatory" that
//! set up the arm64 boot registers (x0 = DTB) and jump to the kernel.

use crate::fdt::{self, Fdt, Node};
use std::fmt;
use std::fs;
use std::path::Path;

const PAGE: u64 = 4096;
const KERNEL_ALIGN: u64 = 2 << 20;
const MAX_DTB: usize = 2 << 20;

#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<fdt::Error> for Error {
    fn from(e: fdt::Error) -> Self {
        Error(e.to_string())
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error(msg.into()))
}

fn read(path: &Path) -> Result<Vec<u8>, Error> {
    fs::read(path).map_err(|e| Error(format!("{}: {e}", path.display())))
}

/// The arm64 Image header (Documentation/arch/arm64/booting.rst).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeader {
    pub text_offset: u64,
    /// Effective image size, including BSS.
    pub image_size: u64,
}

pub fn parse_image_header(image: &[u8]) -> Result<ImageHeader, Error> {
    if image.len() < 64 || &image[56..60] != b"ARMd" {
        return err("kernel is not an uncompressed arm64 Image (no ARMd magic)");
    }
    let le = |at: usize| u64::from_le_bytes(image[at..at + 8].try_into().unwrap());
    let flags = le(24);
    if flags & 1 != 0 {
        return err("kernel is big-endian");
    }
    let mut image_size = le(16);
    if image_size == 0 {
        // Pre-3.17 kernels: no size given; leave generous room for BSS.
        image_size = image.len() as u64 + (8 << 20);
    }
    Ok(ImageHeader { text_offset: le(8), image_size })
}

/// Purgatory: x0 = DTB, x1..x3 = 0, then branch to the kernel.
pub fn purgatory(dtb: u64, kernel: u64) -> Vec<u8> {
    let mut code = Vec::with_capacity(40);
    for insn in [
        0x5800_00c0u32, // ldr x0, #24   (dtb)
        0xaa1f_03e1,    // mov x1, xzr
        0xaa1f_03e2,    // mov x2, xzr
        0xaa1f_03e3,    // mov x3, xzr
        0x5800_0084,    // ldr x4, #16   (kernel)
        0xd61f_0080,    // br  x4
    ] {
        code.extend_from_slice(&insn.to_le_bytes());
    }
    code.extend_from_slice(&dtb.to_le_bytes());
    code.extend_from_slice(&kernel.to_le_bytes());
    code
}

/// Top-level "System RAM" ranges from /proc/iomem, as [start, end).
pub fn parse_iomem(text: &str) -> Vec<(u64, u64)> {
    text.lines()
        .filter(|l| !l.starts_with(' '))
        .filter_map(|l| {
            let (range, name) = l.split_once(" : ")?;
            if name.trim() != "System RAM" {
                return None;
            }
            let (a, b) = range.trim().split_once('-')?;
            let a = u64::from_str_radix(a, 16).ok()?;
            let b = u64::from_str_radix(b, 16).ok()?;
            (b > a).then_some((a, b + 1))
        })
        .collect()
}

/// Static reservations of a device tree: the memreserve block and every
/// /reserved-memory child with a `reg`.
pub fn reserved_regions(dt: &Fdt) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = dt.reservations.iter().map(|&(a, s)| (a, a + s)).collect();
    if let Some(rm) = dt.node("/reserved-memory") {
        let ac = rm.u32_prop("#address-cells").unwrap_or(2);
        let sc = rm.u32_prop("#size-cells").unwrap_or(2);
        for c in &rm.children {
            if let Some(reg) = c.prop("reg") {
                out.extend(fdt::decode_reg(reg, ac, sc).into_iter().map(|(a, s)| (a, a + s)));
            }
        }
    }
    out
}

/// Free RAM: a list of [start, end) ranges with used ones cut out.
#[derive(Debug, Clone)]
pub struct Allocator {
    free: Vec<(u64, u64)>,
}

impl Allocator {
    pub fn new(ram: &[(u64, u64)]) -> Self {
        let mut free = ram.to_vec();
        free.sort();
        Allocator { free }
    }

    pub fn exclude(&mut self, start: u64, end: u64) {
        let mut out = Vec::with_capacity(self.free.len() + 1);
        for &(a, b) in &self.free {
            if end <= a || start >= b {
                out.push((a, b));
                continue;
            }
            if a < start {
                out.push((a, start));
            }
            if end < b {
                out.push((end, b));
            }
        }
        self.free = out;
    }

    /// Lowest address `addr` with `addr % align == offset` where
    /// [addr, addr + size) is free; the range is then marked used.
    pub fn alloc(&mut self, size: u64, align: u64, offset: u64) -> Option<u64> {
        let size = size.next_multiple_of(PAGE);
        let found = self.free.iter().find_map(|&(a, b)| {
            let base = a.saturating_sub(offset).next_multiple_of(align) + offset;
            let base = if base < a { base + align } else { base };
            (base + size <= b).then_some(base)
        })?;
        self.exclude(found, found + size);
        Some(found)
    }
}

/// Everything the device tree needs from the outside world.
pub struct DtbFixups<'a> {
    /// The device tree this (loader) kernel booted with, from ABL: the
    /// source of the real memory layout and serial number.
    pub live: Option<&'a Fdt>,
    /// Used when the live tree has no serial-number.
    pub serial_fallback: Option<String>,
    pub cmdline: &'a str,
    pub initrd: Option<(u64, u64)>,
    pub seed: &'a [u8],
}

/// What the bootloader would otherwise have filled in. Mirrors U-Boot on
/// these phones: memory nodes, serial-number and /chosen.
pub fn fixup_dtb(dt: &mut Fdt, fx: &DtbFixups) {
    let cells = |n: &Node| (n.u32_prop("#address-cells").unwrap_or(2), n.u32_prop("#size-cells").unwrap_or(1));
    if let Some(live) = fx.live {
        let live_mem: Vec<&Node> = live
            .root
            .children
            .iter()
            .filter(|c| fdt::base_name(&c.name) == "memory")
            .collect();
        if !live_mem.is_empty() {
            let (lac, lsc) = cells(&live.root);
            let (tac, tsc) = cells(&dt.root);
            dt.root.children.retain(|c| fdt::base_name(&c.name) != "memory");
            for m in live_mem {
                let mut node = m.clone();
                if let Some(reg) = m.prop("reg") {
                    let pairs = fdt::decode_reg(reg, lac, lsc);
                    node.set_prop("reg", fdt::encode_reg(&pairs, tac, tsc));
                }
                dt.root.children.push(node);
            }
        }
        if let Some(sn) = live.root.prop("serial-number") {
            dt.root.set_prop("serial-number", sn.to_vec());
        }
    }
    if dt.root.prop("serial-number").is_none()
        && let Some(sn) = &fx.serial_fallback {
            dt.root.set_prop("serial-number", cstring(sn));
        }

    let chosen = dt.node_mut("/chosen");
    for p in ["linux,initrd-start", "linux,initrd-end", "linux,elfcorehdr",
              "linux,usable-memory-range", "kaslr-seed", "rng-seed"] {
        chosen.remove_prop(p);
    }
    chosen.set_prop("bootargs", cstring(fx.cmdline));
    if let Some((start, end)) = fx.initrd {
        chosen.set_prop("linux,initrd-start", start.to_be_bytes().to_vec());
        chosen.set_prop("linux,initrd-end", end.to_be_bytes().to_vec());
    }
    if fx.seed.len() >= 8 {
        chosen.set_prop("kaslr-seed", fx.seed[..8].to_vec());
        if fx.seed.len() > 8 {
            chosen.set_prop("rng-seed", fx.seed[8..].to_vec());
        }
    }
}

fn cstring(s: &str) -> Vec<u8> {
    s.bytes().chain(std::iter::once(0)).collect()
}

/// `androidboot.serialno=` from a kernel command line.
pub fn serial_from_cmdline(cmdline: &str) -> Option<String> {
    cmdline
        .split_whitespace()
        .find_map(|w| w.strip_prefix("androidboot.serialno="))
        .map(String::from)
}

pub struct Request<'a> {
    pub kernel: &'a Path,
    pub initrds: &'a [std::path::PathBuf],
    pub dtb: Option<&'a Path>,
    pub cmdline: &'a str,
}

/// The environment to load into: normally the live system's, but tests
/// and `--dry-run` can supply their own.
pub struct Host {
    pub ram: Vec<(u64, u64)>,
    pub live_fdt: Option<Fdt>,
    pub live_cmdline: String,
}

impl Host {
    pub fn probe() -> Result<Host, Error> {
        let iomem = fs::read_to_string("/proc/iomem").map_err(|e| Error(format!("/proc/iomem: {e}")))?;
        let ram = parse_iomem(&iomem);
        if ram.is_empty() || ram.iter().all(|&(a, _)| a == 0) {
            return err("no usable System RAM in /proc/iomem (not running as root?)");
        }
        let live_fdt = fs::read("/sys/firmware/fdt").ok().and_then(|d| Fdt::parse(&d).ok());
        let live_cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
        Ok(Host { ram, live_fdt, live_cmdline })
    }
}

#[derive(Debug)]
pub struct Segment {
    pub data: Vec<u8>,
    pub mem: u64,
    pub memsz: u64,
}

#[derive(Debug)]
pub struct Plan {
    pub entry: u64,
    pub segments: Vec<Segment>,
}

impl Plan {
    pub fn describe(&self) -> String {
        let mut s = format!("entry {:#x}\n", self.entry);
        for seg in &self.segments {
            s += &format!("  {:#011x}-{:#011x} ({} bytes)\n", seg.mem, seg.mem + seg.memsz, seg.data.len());
        }
        s
    }
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        let r = unsafe { libc::getrandom(buf[got..].as_mut_ptr().cast(), n - got, 0) };
        if r <= 0 {
            break;
        }
        got += r as usize;
    }
    buf
}

/// Work out where everything goes.
pub fn plan(req: &Request, host: &Host) -> Result<Plan, Error> {
    let image = read(req.kernel)?;
    let hdr = parse_image_header(&image)?;

    let mut initrd = Vec::new();
    for p in req.initrds {
        initrd.extend_from_slice(&read(p)?);
    }

    let mut dt = match req.dtb {
        Some(p) => Fdt::parse(&read(p)?)?,
        None => host
            .live_fdt
            .clone()
            .ok_or_else(|| Error("no devicetree in the entry and no live device tree".into()))?,
    };

    let mut mem = Allocator::new(&host.ram);
    let mut reserved = reserved_regions(&dt);
    if let Some(live) = &host.live_fdt {
        reserved.extend(reserved_regions(live));
    }
    for (a, b) in reserved {
        mem.exclude(a, b);
    }

    let kernel_addr = mem
        .alloc(hdr.image_size, KERNEL_ALIGN, hdr.text_offset % KERNEL_ALIGN)
        .ok_or_else(|| Error("no room for the kernel".into()))?;
    let initrd_range = if initrd.is_empty() {
        None
    } else {
        let a = mem.alloc(initrd.len() as u64, PAGE, 0).ok_or_else(|| Error("no room for the initrd".into()))?;
        Some((a, a + initrd.len() as u64))
    };

    let serial_fallback = serial_from_cmdline(&host.live_cmdline);
    fixup_dtb(&mut dt, &DtbFixups {
        live: host.live_fdt.as_ref(),
        serial_fallback,
        cmdline: req.cmdline,
        initrd: initrd_range,
        seed: &random_bytes(72),
    });
    let dtb = dt.to_bytes();
    if dtb.len() > MAX_DTB {
        return err("device tree is larger than 2 MiB");
    }
    let dtb_addr = mem.alloc(dtb.len() as u64, KERNEL_ALIGN, 0)
        .or_else(|| mem.alloc(dtb.len() as u64, PAGE, 0))
        .ok_or_else(|| Error("no room for the device tree".into()))?;
    let purg = purgatory(dtb_addr, kernel_addr);
    let purg_addr = mem.alloc(purg.len() as u64, PAGE, 0).ok_or_else(|| Error("no room for purgatory".into()))?;

    let seg = |data: Vec<u8>, mem: u64, size: u64| Segment { data, mem, memsz: size.next_multiple_of(PAGE) };
    let mut segments = vec![seg(image, kernel_addr, hdr.image_size)];
    if let Some((a, b)) = initrd_range {
        segments.push(seg(initrd, a, b - a));
    }
    let dtb_len = dtb.len() as u64;
    segments.push(seg(dtb, dtb_addr, dtb_len));
    let purg_len = purg.len() as u64;
    segments.push(seg(purg, purg_addr, purg_len));
    Ok(Plan { entry: purg_addr, segments })
}

#[repr(C)]
struct KexecSegment {
    buf: *const libc::c_void,
    bufsz: libc::size_t,
    mem: *const libc::c_void,
    memsz: libc::size_t,
}

/// Hand the plan to the kernel (needs CAP_SYS_BOOT).
pub fn load(plan: &Plan) -> Result<(), Error> {
    let segs: Vec<KexecSegment> = plan
        .segments
        .iter()
        .map(|s| KexecSegment {
            buf: s.data.as_ptr().cast(),
            bufsz: s.data.len(),
            mem: s.mem as *const libc::c_void,
            memsz: s.memsz as usize,
        })
        .collect();
    const KEXEC_ARCH_DEFAULT: libc::c_ulong = 0;
    let r = unsafe {
        libc::syscall(libc::SYS_kexec_load, plan.entry as libc::c_ulong, segs.len() as libc::c_ulong,
                      segs.as_ptr(), KEXEC_ARCH_DEFAULT)
    };
    if r != 0 {
        return err(format!("kexec_load: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Jump into the loaded kernel. Only returns on failure.
pub fn execute() -> Error {
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_KEXEC);
    }
    Error(format!("kexec reboot: {}", std::io::Error::last_os_error()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iomem() {
        let t = "00000000-00000000 : reserved\n80000000-80dfffff : System RAM\n  80010000-8001ffff : Kernel code\n\
                 a0000000-bfffffff : System RAM\n";
        assert_eq!(parse_iomem(t), vec![(0x8000_0000, 0x80e0_0000), (0xa000_0000, 0xc000_0000)]);
    }

    #[test]
    fn allocator() {
        let mut a = Allocator::new(&[(0x8000_0000, 0x9000_0000)]);
        a.exclude(0x8000_0000, 0x8030_0000);
        assert_eq!(a.alloc(0x1000, KERNEL_ALIGN, 0), Some(0x8040_0000));
        assert_eq!(a.alloc(0x1000, PAGE, 0), Some(0x8030_0000));
        assert_eq!(a.alloc(0x2000_0000, PAGE, 0), None);
    }

    #[test]
    fn purgatory_layout() {
        let p = purgatory(0x1122_3344_5566_7788, 0x8000_0000);
        assert_eq!(p.len(), 40);
        assert_eq!(&p[24..32], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&p[32..40], &0x8000_0000u64.to_le_bytes());
    }

    #[test]
    fn fixups() {
        let mut live = Fdt { boot_cpuid_phys: 0, reservations: vec![], root: Node::new("") };
        live.root.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        live.root.set_prop("#size-cells", 2u32.to_be_bytes().to_vec());
        live.root.set_prop("serial-number", b"abc\0".to_vec());
        let mut m = Node::new("memory@80000000");
        m.set_prop("reg", fdt::encode_reg(&[(0x8000_0000, 0x2_0000_0000)], 2, 2));
        live.root.children.push(m);

        let mut target = live.clone();
        target.root.remove_prop("serial-number");
        target.root.children[0].set_prop("reg", fdt::encode_reg(&[(0x8000_0000, 0)], 2, 2));
        fixup_dtb(&mut target, &DtbFixups {
            live: Some(&live), serial_fallback: None, cmdline: "init=/x",
            initrd: Some((0x1000, 0x2000)), seed: &[7u8; 72],
        });
        assert_eq!(target.root.prop("serial-number"), Some(&b"abc\0"[..]));
        let reg = target.node("/memory@80000000").unwrap().prop("reg").unwrap();
        assert_eq!(fdt::decode_reg(reg, 2, 2), vec![(0x8000_0000, 0x2_0000_0000)]);
        let ch = target.node("/chosen").unwrap();
        assert_eq!(ch.prop("bootargs"), Some(&b"init=/x\0"[..]));
        assert_eq!(ch.prop("linux,initrd-end"), Some(&0x2000u64.to_be_bytes()[..]));
        assert_eq!(ch.prop("rng-seed").map(|s| s.len()), Some(64));
    }

    #[test]
    fn serial() {
        assert_eq!(serial_from_cmdline("a androidboot.serialno=6ac5cc64 b").as_deref(), Some("6ac5cc64"));
    }
}
