//! A small flattened device tree (DTB) reader and writer.
//!
//! Parses a blob into a tree, lets properties and nodes be changed, and
//! writes it back out. Enough for the fixups the loader makes; no phandle
//! or overlay handling.

use std::fmt;

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;
const HEADER_LEN: usize = 40;

#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "device tree: {}", self.0)
    }
}

impl std::error::Error for Error {}

fn err<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error(msg.into()))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Node {
    pub name: String,
    pub props: Vec<(String, Vec<u8>)>,
    pub children: Vec<Node>,
}

impl Node {
    pub fn new(name: &str) -> Self {
        Node { name: name.to_string(), ..Default::default() }
    }

    pub fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_slice())
    }

    pub fn set_prop(&mut self, name: &str, value: Vec<u8>) {
        match self.props.iter_mut().find(|(n, _)| n == name) {
            Some(p) => p.1 = value,
            None => self.props.push((name.to_string(), value)),
        }
    }

    pub fn remove_prop(&mut self, name: &str) {
        self.props.retain(|(n, _)| n != name);
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// The named child, created if missing.
    pub fn child_mut(&mut self, name: &str) -> &mut Node {
        match self.children.iter().position(|c| c.name == name) {
            Some(i) => &mut self.children[i],
            None => {
                self.children.push(Node::new(name));
                self.children.last_mut().unwrap()
            }
        }
    }

    /// Value of a 32-bit cell property such as `#address-cells`.
    pub fn u32_prop(&self, name: &str) -> Option<u32> {
        self.prop(name).filter(|v| v.len() == 4).map(|v| u32::from_be_bytes(v.try_into().unwrap()))
    }
}

/// Base name of a node (`memory` for `memory@80000000`).
pub fn base_name(name: &str) -> &str {
    name.split('@').next().unwrap_or(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fdt {
    pub boot_cpuid_phys: u32,
    /// The memory reservation block (address, size).
    pub reservations: Vec<(u64, u64)>,
    pub root: Node,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}

impl Reader<'_> {
    fn u32(&mut self) -> Result<u32, Error> {
        if self.pos + 4 > self.end {
            return err("structure block truncated");
        }
        let v = be32(self.data, self.pos);
        self.pos += 4;
        Ok(v)
    }

    fn align(&mut self) {
        self.pos = (self.pos + 3) & !3;
    }
}

fn be32(d: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(d[at..at + 4].try_into().unwrap())
}

fn be64(d: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(d[at..at + 8].try_into().unwrap())
}

fn cstr(d: &[u8], at: usize, end: usize) -> Result<&str, Error> {
    let s = d.get(at..end).ok_or_else(|| Error("string out of range".into()))?;
    let n = s.iter().position(|&c| c == 0).ok_or_else(|| Error("unterminated string".into()))?;
    std::str::from_utf8(&s[..n]).map_err(|_| Error("string is not UTF-8".into()))
}

impl Fdt {
    pub fn parse(data: &[u8]) -> Result<Fdt, Error> {
        if data.len() < HEADER_LEN || be32(data, 0) != MAGIC {
            return err("bad magic");
        }
        let total = be32(data, 4) as usize;
        let off_struct = be32(data, 8) as usize;
        let off_strings = be32(data, 12) as usize;
        let off_rsv = be32(data, 16) as usize;
        let version = be32(data, 20);
        let boot_cpuid_phys = be32(data, 28);
        let size_strings = be32(data, 32) as usize;
        let size_struct = be32(data, 36) as usize;
        if version < 17 {
            return err(format!("unsupported version {version}"));
        }
        if total > data.len()
            || off_struct + size_struct > total
            || off_strings + size_strings > total
            || off_rsv > total
        {
            return err("blocks out of range");
        }

        let mut reservations = Vec::new();
        let mut at = off_rsv;
        loop {
            if at + 16 > total {
                return err("reservation block truncated");
            }
            let (addr, size) = (be64(data, at), be64(data, at + 8));
            at += 16;
            if addr == 0 && size == 0 {
                break;
            }
            reservations.push((addr, size));
        }

        let strings_end = off_strings + size_strings;
        let mut r = Reader { data, pos: off_struct, end: off_struct + size_struct };
        let mut stack: Vec<Node> = Vec::new();
        let mut root = None;
        loop {
            match r.u32()? {
                BEGIN_NODE => {
                    let name = cstr(data, r.pos, r.end)?.to_string();
                    r.pos += name.len() + 1;
                    r.align();
                    stack.push(Node::new(&name));
                }
                END_NODE => {
                    let node = stack.pop().ok_or_else(|| Error("unbalanced END_NODE".into()))?;
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => root = Some(node),
                    }
                }
                PROP => {
                    let len = r.u32()? as usize;
                    let nameoff = r.u32()? as usize;
                    if r.pos + len > r.end {
                        return err("property truncated");
                    }
                    let name = cstr(data, off_strings + nameoff, strings_end)?.to_string();
                    let value = data[r.pos..r.pos + len].to_vec();
                    r.pos += len;
                    r.align();
                    stack
                        .last_mut()
                        .ok_or_else(|| Error("property outside a node".into()))?
                        .props
                        .push((name, value));
                }
                NOP => {}
                END => break,
                t => return err(format!("unknown token {t:#x}")),
            }
        }
        let root = root.ok_or_else(|| Error("no root node".into()))?;
        Ok(Fdt { boot_cpuid_phys, reservations, root })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut strings: Vec<u8> = Vec::new();
        let mut structure: Vec<u8> = Vec::new();
        emit(&self.root, &mut structure, &mut strings);
        structure.extend_from_slice(&END.to_be_bytes());

        let mut rsv = Vec::new();
        for &(a, s) in &self.reservations {
            rsv.extend_from_slice(&a.to_be_bytes());
            rsv.extend_from_slice(&s.to_be_bytes());
        }
        rsv.extend_from_slice(&[0u8; 16]);

        let off_rsv = HEADER_LEN.next_multiple_of(8);
        let off_struct = off_rsv + rsv.len();
        let off_strings = off_struct + structure.len();
        let total = off_strings + strings.len();

        let mut out = Vec::with_capacity(total);
        for v in [
            MAGIC,
            total as u32,
            off_struct as u32,
            off_strings as u32,
            off_rsv as u32,
            17,
            16,
            self.boot_cpuid_phys,
            strings.len() as u32,
            structure.len() as u32,
        ] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.resize(off_rsv, 0);
        out.extend_from_slice(&rsv);
        out.extend_from_slice(&structure);
        out.extend_from_slice(&strings);
        out
    }

    /// Node at an absolute path such as `/chosen`.
    pub fn node(&self, path: &str) -> Option<&Node> {
        path.split('/').filter(|s| !s.is_empty()).try_fold(&self.root, |n, part| n.child(part))
    }

    /// Node at an absolute path, created (with any missing parents) if needed.
    pub fn node_mut(&mut self, path: &str) -> &mut Node {
        path.split('/').filter(|s| !s.is_empty()).fold(&mut self.root, |n, part| n.child_mut(part))
    }
}

fn emit(node: &Node, out: &mut Vec<u8>, strings: &mut Vec<u8>) {
    out.extend_from_slice(&BEGIN_NODE.to_be_bytes());
    out.extend_from_slice(node.name.as_bytes());
    out.push(0);
    pad4(out);
    for (name, value) in &node.props {
        out.extend_from_slice(&PROP.to_be_bytes());
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(&string_offset(strings, name).to_be_bytes());
        out.extend_from_slice(value);
        pad4(out);
    }
    for child in &node.children {
        emit(child, out, strings);
    }
    out.extend_from_slice(&END_NODE.to_be_bytes());
}

fn pad4(v: &mut Vec<u8>) {
    v.resize(v.len().next_multiple_of(4), 0);
}

fn string_offset(strings: &mut Vec<u8>, name: &str) -> u32 {
    let needle: Vec<u8> = name.bytes().chain(std::iter::once(0)).collect();
    // Reuse an earlier copy (only whole strings, so offsets stay simple).
    let mut at = 0;
    while at < strings.len() {
        let end = at + strings[at..].iter().position(|&c| c == 0).unwrap() + 1;
        if strings[at..end] == needle[..] {
            return at as u32;
        }
        at = end;
    }
    let off = strings.len() as u32;
    strings.extend_from_slice(&needle);
    off
}

/// Encode a list of (address, size) pairs with the given cell counts.
pub fn encode_reg(pairs: &[(u64, u64)], addr_cells: u32, size_cells: u32) -> Vec<u8> {
    let mut v = Vec::new();
    for &(a, s) in pairs {
        push_cells(&mut v, a, addr_cells);
        push_cells(&mut v, s, size_cells);
    }
    v
}

fn push_cells(v: &mut Vec<u8>, x: u64, cells: u32) {
    if cells >= 2 {
        v.extend_from_slice(&x.to_be_bytes());
    } else {
        v.extend_from_slice(&(x as u32).to_be_bytes());
    }
}

/// Decode a `reg`-style property into (address, size) pairs.
pub fn decode_reg(v: &[u8], addr_cells: u32, size_cells: u32) -> Vec<(u64, u64)> {
    let cell = |b: &[u8]| b.chunks(4).fold(0u64, |acc, c| (acc << 32) | be32(c, 0) as u64);
    let (a, s) = (addr_cells as usize * 4, size_cells as usize * 4);
    if a + s == 0 {
        return Vec::new();
    }
    v.chunks_exact(a + s).map(|c| (cell(&c[..a]), cell(&c[a..]))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Fdt {
        let mut root = Node::new("");
        root.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        root.set_prop("#size-cells", 2u32.to_be_bytes().to_vec());
        let mut mem = Node::new("memory@80000000");
        mem.set_prop("device_type", b"memory\0".to_vec());
        mem.set_prop("reg", encode_reg(&[(0x8000_0000, 0x1_0000_0000)], 2, 2));
        root.children.push(mem);
        root.children.push(Node::new("chosen"));
        Fdt { boot_cpuid_phys: 0, reservations: vec![(0x1000, 0x2000)], root }
    }

    #[test]
    fn round_trip() {
        let f = sample();
        let bytes = f.to_bytes();
        let g = Fdt::parse(&bytes).unwrap();
        assert_eq!(f, g);
        assert_eq!(g.to_bytes(), bytes);
    }

    #[test]
    fn paths_and_reg() {
        let mut f = sample();
        f.node_mut("/chosen").set_prop("bootargs", b"quiet\0".to_vec());
        f.node_mut("/a/b").set_prop("x", vec![1]);
        let g = Fdt::parse(&f.to_bytes()).unwrap();
        assert_eq!(g.node("/chosen").unwrap().prop("bootargs"), Some(&b"quiet\0"[..]));
        assert_eq!(g.node("/a/b").unwrap().prop("x"), Some(&[1u8][..]));
        let reg = g.node("/memory@80000000").unwrap().prop("reg").unwrap();
        assert_eq!(decode_reg(reg, 2, 2), vec![(0x8000_0000, 0x1_0000_0000)]);
        assert_eq!(decode_reg(&encode_reg(&[(5, 6)], 1, 1), 1, 1), vec![(5, 6)]);
    }

    /// Round-trips a real DTB when one is given (NIXMO_TEST_DTB=path).
    #[test]
    fn real_dtb() {
        let Ok(path) = std::env::var("NIXMO_TEST_DTB") else { return };
        let data = std::fs::read(path).unwrap();
        let f = Fdt::parse(&data).unwrap();
        assert!(f.node("/chosen").is_some());
        assert_eq!(Fdt::parse(&f.to_bytes()).unwrap(), f);
    }
}
