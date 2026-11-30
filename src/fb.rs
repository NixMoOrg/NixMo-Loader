//! Linux fbdev output: the simple-framebuffer the bootloader left set up.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Bitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
#[derive(Default)]
struct VarScreeninfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: Bitfield,
    green: Bitfield,
    blue: Bitfield,
    transp: Bitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct FixScreeninfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    type_: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

pub struct Framebuffer {
    _file: File,
    map_base: *mut libc::c_void,
    map_len: usize,
    /// Start of the visible screen inside the mapping (pan offset).
    visible: usize,
    pub width: usize,
    pub height: usize,
    stride: usize,
    bytes_pp: usize,
    red: Bitfield,
    green: Bitfield,
    blue: Bitfield,
    /// The last frame presented, to skip rows that haven't changed.
    last: Vec<u32>,
}

impl Framebuffer {
    pub fn open(path: &Path) -> io::Result<Framebuffer> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let fd = file.as_raw_fd();
        let mut var = VarScreeninfo::default();
        let mut fix = FixScreeninfo::default();
        unsafe {
            if libc::ioctl(fd, FBIOGET_VSCREENINFO as _, &mut var) < 0
                || libc::ioctl(fd, FBIOGET_FSCREENINFO as _, &mut fix) < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let bytes_pp = (var.bits_per_pixel as usize).div_ceil(8);
        if !(2..=4).contains(&bytes_pp) {
            return Err(io::Error::other(format!("unsupported {} bpp", var.bits_per_pixel)));
        }
        let stride = fix.line_length as usize;
        let visible = var.yoffset as usize * stride + var.xoffset as usize * bytes_pp;
        let map_len = visible + stride * var.yres as usize;
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ | libc::PROT_WRITE,
                       libc::MAP_SHARED, fd, 0)
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Framebuffer {
            _file: file,
            map_base: map,
            map_len,
            visible,
            width: var.xres as usize,
            height: var.yres as usize,
            stride,
            bytes_pp,
            red: var.red,
            green: var.green,
            blue: var.blue,
            last: Vec::new(),
        })
    }

    /// Whether the framebuffer stores pixels exactly as we draw them:
    /// 32-bit, red/green/blue at bits 16/8/0 (a8r8g8b8 / x8r8g8b8).
    fn native(&self) -> bool {
        self.bytes_pp == 4
            && (self.red.offset, self.red.length) == (16, 8)
            && (self.green.offset, self.green.length) == (8, 8)
            && (self.blue.offset, self.blue.length) == (0, 8)
    }

    /// Copy a 0xRRGGBB image of exactly width x height to the screen.
    /// Framebuffer memory is slow to write (uncached), and converting
    /// 2.6 M pixels one by one made the menu lag behind the keys; so rows
    /// equal to the previous frame are skipped, and the common 32-bit
    /// format is copied row by row as is.
    pub fn present(&mut self, pixels: &[u32]) {
        let w = self.width;
        let full = self.last.len() != pixels.len();
        if self.native() {
            for y in 0..self.height {
                let src = &pixels[y * w..(y + 1) * w];
                if !full && self.last[y * w..(y + 1) * w] == *src {
                    continue;
                }
                unsafe {
                    let dst = (self.map_base as *mut u8).add(self.visible + y * self.stride);
                    std::ptr::copy_nonoverlapping(src.as_ptr().cast::<u8>(), dst, w * 4);
                }
            }
            self.last = pixels.to_vec();
            return;
        }
        let chan = |v: u32, f: &Bitfield| -> u32 {
            if f.length == 0 {
                return 0;
            }
            (v >> (8 - f.length.min(8))) << f.offset
        };
        let mut row = vec![0u8; self.width * self.bytes_pp];
        for y in 0..self.height {
            let src = &pixels[y * w..(y + 1) * w];
            if !full && self.last[y * w..(y + 1) * w] == *src {
                continue;
            }
            for (x, &p) in src.iter().enumerate() {
                let (r, g, b) = ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
                let v = chan(r, &self.red) | chan(g, &self.green) | chan(b, &self.blue);
                let bytes = v.to_le_bytes();
                row[x * self.bytes_pp..(x + 1) * self.bytes_pp].copy_from_slice(&bytes[..self.bytes_pp]);
            }
            unsafe {
                let dst = (self.map_base as *mut u8).add(self.visible + y * self.stride);
                std::ptr::copy_nonoverlapping(row.as_ptr(), dst, row.len());
            }
        }
        self.last = pixels.to_vec();
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.map_base, self.map_len) };
    }
}
