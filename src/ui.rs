//! The boot screen, laid out like Android's ABL fastboot menu: the current
//! choice in a bar at the top (cycled with the volume keys, taken with
//! power), the key hint under it, then `LABEL - value` lines about the
//! choice and the device. Plus the off-mode charging screen.
//!
//! Colours from the Nix palette: Argentinian Blue for text, Afghani Blue
//! for everything else (bar, divider, battery), on black (an OLED panel:
//! black pixels are off). Text is Noto Sans Mono at the largest raster the
//! crate has (32 px). The bar's text is scaled by a whole number (one up
//! from about 30 columns); the text below it a little smaller (about 42
//! columns, a fractional scale drawn with bilinear sampling).

use crate::battery::Battery;
use crate::fb::Framebuffer;
use crate::input::{Input, Key};
use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};
use std::io::Write;
use std::time::{Duration, Instant};

const RASTER: RasterHeight = RasterHeight::Size32;
const COLUMNS: usize = 30;
/// Text below the bar: a little smaller than the whole-number scale
/// (14 px glyphs: 2x is 38 columns on a 1080 px screen, this ~1.84x).
const BODY_COLUMNS: usize = 42;

pub const BG: u32 = 0x000000;
/// Nix "Argentinian Blue".
pub const TEXT: u32 = 0x5fb8f2;
/// Nix "Afghani Blue".
pub const ELEMENT: u32 = 0x4d6fb7;
/// Only for errors (ABL shows warnings in red too).
pub const ERROR: u32 = 0xff6b6b;

pub const HINT: &str = "Press Volume key to select generation or action, press power key to select";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Boot entry n (index into the loaded entries).
    Boot(usize),
    Bootloader,
    Reboot,
    PowerOff,
    /// Leave the menu (terminal mode only).
    Quit,
}

/// `LABEL - value` lines.
pub type InfoLines = Vec<(String, String)>;

/// One thing the volume keys can select.
#[derive(Debug, Clone)]
pub struct Choice {
    /// Shown in the bar, e.g. `NixOS 42`.
    pub name: String,
    /// `LABEL - value` lines about it.
    pub info: Vec<(String, String)>,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct Menu {
    pub choices: Vec<Choice>,
    pub selected: usize,
    /// Chosen when the countdown runs out.
    pub default: usize,
    pub timeout: Option<Duration>,
    /// Lines about the device, after the divider.
    pub device: Vec<(String, String)>,
    /// Re-reads `device` every second while the menu is shown (the battery
    /// appears once the ADSP reports).
    pub refresh: Option<fn() -> InfoLines>,
    pub message: Option<String>,
}

impl Menu {
    pub fn move_by(&mut self, delta: isize) {
        let n = self.choices.len() as isize;
        if n > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        }
    }
}

/// An off-screen 0xRRGGBB image.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    /// Whole-number scale for about `COLUMNS` columns; line widths derive
    /// from it.
    pub unit: usize,
    /// Text below the bar: slightly smaller than `unit`, about
    /// `BODY_COLUMNS` columns (fractional, drawn with bilinear sampling).
    pub body: f32,
    /// The bar's text: the next whole scale up.
    pub bar: f32,
    /// The charging percentage.
    pub big: f32,
    glyph_w: usize,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        let glyph_w = get_raster_width(FontWeight::Regular, RASTER);
        let unit = (width / (COLUMNS * glyph_w)).max(1);
        let body = (width as f32 / (BODY_COLUMNS * glyph_w) as f32).clamp(1.0, unit as f32);
        Canvas {
            width,
            height,
            pixels: vec![BG; width * height],
            unit,
            body,
            bar: (unit + 1) as f32,
            big: (unit + 2) as f32,
            glyph_w,
        }
    }

    pub fn char_w(&self, scale: f32) -> usize {
        (self.glyph_w as f32 * scale).round() as usize
    }

    pub fn line_h(&self, scale: f32) -> usize {
        (RASTER.val() as f32 * scale * 1.25) as usize
    }

    /// Height of the glyphs themselves at `scale`.
    pub fn glyph_h(&self, scale: f32) -> usize {
        (RASTER.val() as f32 * scale).round() as usize
    }

    pub fn columns(&self, width: usize, scale: f32) -> usize {
        (width as f32 / (self.glyph_w as f32 * scale)) as usize
    }

    pub fn clear(&mut self) {
        self.pixels.fill(BG);
    }

    pub fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        for row in y.min(self.height)..(y + h).min(self.height) {
            let line = &mut self.pixels[row * self.width..(row + 1) * self.width];
            line[x.min(self.width)..(x + w).min(self.width)].fill(color);
        }
    }

    /// A rectangle outline `t` pixels thick.
    pub fn frame(&mut self, x: usize, y: usize, w: usize, h: usize, t: usize, color: u32) {
        self.fill(x, y, w, t, color);
        self.fill(x, (y + h).saturating_sub(t), w, t, color);
        self.fill(x, y, t, h, color);
        self.fill((x + w).saturating_sub(t), y, t, h, color);
    }

    fn blend(bg: u32, fg: u32, a: u8) -> u32 {
        let a = a as u32;
        let mix = |s: u32| {
            let (b, f) = ((bg >> s) & 0xff, (fg >> s) & 0xff);
            ((f * a + b * (255 - a)) / 255) << s
        };
        mix(16) | mix(8) | mix(0)
    }

    /// Draw `text` with its top-left at (x, y); clipped at the right edge.
    /// Whole-number scales copy pixels exactly; others sample bilinearly.
    pub fn text(&mut self, x: usize, y: usize, text: &str, color: u32, bold: bool, s: f32) {
        let weight = if bold { FontWeight::Bold } else { FontWeight::Regular };
        let exact = s.fract() == 0.0;
        let mut cx = x as f32;
        for ch in text.chars() {
            let Some(glyph) = get_raster(ch, weight, RASTER).or_else(|| get_raster('?', weight, RASTER)) else {
                continue;
            };
            let (gw, gh) = (glyph.width(), glyph.height());
            let (dw, dh) = ((gw as f32 * s).round() as usize, (gh as f32 * s).round() as usize);
            let x0 = cx.round() as usize;
            if x0 + dw > self.width {
                break;
            }
            let px = |gx: isize, gy: isize| -> f32 {
                if gx < 0 || gy < 0 {
                    return 0.0;
                }
                glyph.pixel(gx as usize, gy as usize).unwrap_or(0) as f32
            };
            for dy in 0..dh {
                let py = y + dy;
                if py >= self.height {
                    break;
                }
                let fy = (dy as f32 + 0.5) / s - 0.5;
                for dx in 0..dw {
                    let fx = (dx as f32 + 0.5) / s - 0.5;
                    let a = if exact {
                        px((dx as f32 / s) as isize, (dy as f32 / s) as isize)
                    } else {
                        let (x0f, y0f) = (fx.floor(), fy.floor());
                        let (tx, ty) = (fx - x0f, fy - y0f);
                        let (ix, iy) = (x0f as isize, y0f as isize);
                        let top = px(ix, iy) * (1.0 - tx) + px(ix + 1, iy) * tx;
                        let bottom = px(ix, iy + 1) * (1.0 - tx) + px(ix + 1, iy + 1) * tx;
                        top * (1.0 - ty) + bottom * ty
                    };
                    if a < 1.0 {
                        continue;
                    }
                    let i = py * self.width + x0 + dx;
                    self.pixels[i] = Self::blend(self.pixels[i], color, a.min(255.0) as u8);
                }
            }
            cx += gw as f32 * s;
        }
    }

    /// Text shortened with "..." to fit `max_w` pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn text_fit(&mut self, x: usize, y: usize, max_w: usize, text: &str, color: u32, bold: bool, s: f32) {
        let t = fit(text, self.columns(max_w, s));
        self.text(x, y, &t, color, bold, s);
    }

    /// Text wrapped at word boundaries to `max_w`; returns the height used.
    pub fn text_wrap(&mut self, x: usize, y: usize, max_w: usize, text: &str, color: u32, s: f32) -> usize {
        let lines = wrap(text, self.columns(max_w, s));
        let lh = self.line_h(s);
        for (i, l) in lines.iter().enumerate() {
            self.text(x, y + i * lh, l, color, false, s);
        }
        lines.len() * lh
    }

    /// Text centred horizontally.
    pub fn text_center(&mut self, cx: usize, y: usize, text: &str, color: u32, bold: bool, s: f32) {
        let w = text.chars().count() * self.char_w(s);
        self.text(cx.saturating_sub(w / 2), y, text, color, bold, s);
    }

    /// The image as a binary PPM (for checking layouts on a PC).
    pub fn ppm(&self) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        for &p in &self.pixels {
            out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
        }
        out
    }
}

pub fn fit(text: &str, cols: usize) -> String {
    if text.chars().count() <= cols {
        return text.to_string();
    }
    text.chars().take(cols.saturating_sub(3)).collect::<String>() + "..."
}

/// Greedy word wrap; words longer than a line are cut.
pub fn wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let wl = word.chars().count();
        let cl = cur.chars().count();
        if cl > 0 && cl + 1 + wl > cols {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur += &fit(word, cols);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn countdown(menu: &Menu, deadline: Option<Instant>) -> Option<String> {
    let d = deadline?;
    let secs = d.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64;
    let c = menu.choices.get(menu.default)?;
    Some(format!("{} in {secs} s", c.name))
}

pub fn draw_menu(c: &mut Canvas, menu: &Menu, deadline: Option<Instant>) {
    c.clear();
    let (w, h) = (c.width, c.height);
    let u = c.unit;
    let unit = u as f32;
    let s = c.body;
    let lh = c.line_h(s);
    let m = c.char_w(unit);
    let t = (u * 3).max(2);
    let inner = w - 2 * m;
    let mut y = h / 16;

    // The bar: the selected choice, and where it is in the list.
    let bar_h = c.line_h(c.bar) + c.line_h(unit);
    c.frame(m / 2, y, w - m, bar_h, t, ELEMENT);
    if let Some(ch) = menu.choices.get(menu.selected) {
        let pos = format!("{}/{}", menu.selected + 1, menu.choices.len());
        let pos_w = pos.len() * c.char_w(unit);
        let name_w = inner - pos_w - m;
        let ty = y + (bar_h - c.glyph_h(c.bar)) / 2;
        c.text_fit(m, ty, name_w, &ch.name, TEXT, true, c.bar);
        c.text(w - m - pos_w, y + (bar_h - c.glyph_h(unit)) / 2, &pos, TEXT, false, unit);
    }
    y += bar_h + lh / 2;

    y += c.text_wrap(m, y, inner, HINT, TEXT, s);
    y += lh / 2;

    let line = |c: &mut Canvas, y: &mut usize, label: &str, value: &str, color: u32| {
        let text = format!("{label} - {value}");
        *y += c.text_wrap(m, *y, inner, &text, color, s);
    };
    if let Some(ch) = menu.choices.get(menu.selected) {
        for (l, v) in &ch.info {
            line(c, &mut y, l, v, TEXT);
        }
        if menu.selected == menu.default && matches!(ch.action, Action::Boot(_)) {
            line(c, &mut y, "DEFAULT", "yes", TEXT);
        }
    }

    y += lh / 2;
    c.fill(m, y, inner, (u * 2).max(2), ELEMENT);
    y += lh / 2 + u * 2;
    for (l, v) in &menu.device {
        line(c, &mut y, l, v, TEXT);
    }
    if let Some(text) = countdown(menu, deadline) {
        line(c, &mut y, "STARTING", &text, TEXT);
    }
    if let Some(msg) = &menu.message {
        y += lh / 2;
        c.text_wrap(m, y, inner, msg, ERROR, s);
    }
}

pub fn draw_status(c: &mut Canvas, lines: &[&str], error: bool) {
    c.clear();
    let u = c.unit;
    let s = c.body;
    let m = c.char_w(u as f32);
    let lh = c.line_h(s);
    let inner = c.width - 2 * m;
    let mut y = c.height / 16;
    let bar_h = c.line_h(c.bar) + c.line_h(u as f32);
    c.frame(m / 2, y, c.width - m, bar_h, (u * 3).max(2), ELEMENT);
    c.text(m, y + (bar_h - c.glyph_h(c.bar)) / 2, "NixMo", TEXT, true, c.bar);
    y += bar_h + lh;
    for l in lines {
        y += c.text_wrap(m, y, inner, l, if error { ERROR } else { TEXT }, s);
    }
}

/// The off-mode charging screen.
#[derive(Debug, Clone, Default)]
pub struct ChargeView {
    pub battery: Option<Battery>,
    pub message: Option<String>,
}

pub fn draw_charging(c: &mut Canvas, v: &ChargeView) {
    c.clear();
    let s = c.body;
    let u = c.unit;
    let (w, h) = (c.width as isize, c.height as isize);
    // (No burn-in shifting: the screen goes black 10 s after the last key.)
    let at = |x: isize, y: isize| (x.max(0) as usize, y.max(0) as usize);

    // A battery, standing up.
    let bw = w / 3;
    let bh = bw * 9 / 5;
    let bx = (w - bw) / 2;
    let by = h / 2 - bh * 2 / 3;
    let t = (u * 4).max(3);
    let cap_w = bw / 3;
    let cap_h = bh / 16;
    let (x, y) = at(bx, by);
    let (cx, cy) = at(bx + (bw - cap_w) / 2, by - cap_h);
    c.fill(cx, cy, cap_w as usize, cap_h as usize, ELEMENT);
    c.frame(x, y, bw as usize, bh as usize, t, ELEMENT);
    let pct = v.battery.as_ref().and_then(|b| b.capacity).unwrap_or(0) as usize;
    let gap = t * 2;
    let inner_h = bh as usize - 2 * gap;
    let level = inner_h * pct / 100;
    c.fill(x + gap, y + gap + inner_h - level, bw as usize - 2 * gap, level, ELEMENT);

    let big = c.big;
    let (tx, ty) = at(w / 2, by + bh + c.line_h(s) as isize);
    let pct_text = v.battery.as_ref().and_then(|b| b.capacity).map_or("--%".into(), |c| format!("{c}%"));
    c.text_center(tx, ty, &pct_text, TEXT, true, big);
    let status = match &v.battery {
        None => "Battery unknown".to_string(),
        Some(b) if b.full() => "Charged".into(),
        Some(b) if b.charging() && b.charger.as_ref().is_some_and(crate::battery::Charger::fast) => "Fast Charging".into(),
        Some(b) if b.charging() => "Charging".into(),
        Some(b) => b.status.clone().unwrap_or_default(),
    };
    let mut ty2 = ty + c.line_h(big);
    c.text_center(tx, ty2, &status, TEXT, false, s);
    // How fast: charger power and type, and time to full if estimated.
    if let Some(b) = &v.battery {
        if let Some(ch) = b.charger.as_ref().filter(|ch| ch.watts() >= 0.05) {
            ty2 += c.line_h(s);
            c.text_center(tx, ty2, &ch.line(), TEXT, false, s);
        }
        if let Some(line) = b.current_line() {
            ty2 += c.line_h(s);
            c.text_center(tx, ty2, &line, TEXT, false, s);
        }
        if let Some(t) = b.time_to_full.filter(|_| b.charging()) {
            ty2 += c.line_h(s);
            c.text_center(tx, ty2, &format!("Full in {}", crate::battery::duration_text(t)), TEXT, false, s);
        }
    }
    c.text_center(tx, ty2 + c.line_h(s) * 2, "Hold power key to start", TEXT, false, s);
    if let Some(msg) = &v.message {
        let m = c.char_w(s);
        c.text_wrap(m, ty2 + c.line_h(s) * 4, c.width - 2 * m, msg, ERROR, s);
    }
}

/// The menu as text: for the terminal in --sim mode, and the serial console.
fn term_menu(menu: &Menu, deadline: Option<Instant>) -> String {
    let mut s = String::new();
    if let Some(ch) = menu.choices.get(menu.selected) {
        s += &format!("[ {} ]  {}/{}\n\n{HINT}\n\n", ch.name, menu.selected + 1, menu.choices.len());
        for (l, v) in &ch.info {
            s += &format!("{l} - {v}\n");
        }
    }
    s += "----\n";
    for (l, v) in &menu.device {
        s += &format!("{l} - {v}\n");
    }
    if let Some(t) = countdown(menu, deadline) {
        s += &format!("STARTING - {t}\n");
    }
    if let Some(msg) = &menu.message {
        s += &format!("\n! {msg}\n");
    }
    s
}

pub enum Screen {
    Fb(Box<Framebuffer>, Canvas),
    /// Text on stdout (the PC in --sim mode, or a serial console).
    Text,
}

pub struct Ui {
    pub screen: Screen,
    pub input: Input,
}

impl Ui {
    pub fn status(&mut self, lines: &[&str], error: bool) {
        if let Screen::Fb(fb, c) = &mut self.screen {
            draw_status(c, lines, error);
            fb.present(&c.pixels);
        }
        let text = lines.join("\n");
        crate::serial::screen(&format!("\n== {text}\n"));
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{text}");
        let _ = out.flush();
    }

    pub fn charging(&mut self, v: &ChargeView) {
        match &mut self.screen {
            Screen::Fb(fb, c) => {
                draw_charging(c, v);
                fb.present(&c.pixels);
            }
            Screen::Text => {}
        }
        let b = v.battery.as_ref().map_or("battery unknown".into(), Battery::summary);
        crate::serial::screen(&format!("\n== charging: {b} (screen on; `hold` to start)\n"));
    }

    /// Turn the screen black (an OLED panel is then off).
    pub fn blank(&mut self) {
        if let Screen::Fb(fb, c) = &mut self.screen {
            c.clear();
            fb.present(&c.pixels);
        }
        crate::serial::screen("\n== charging: screen off (any key wakes it)\n");
    }

    fn show(&mut self, menu: &Menu, deadline: Option<Instant>) {
        match &mut self.screen {
            Screen::Fb(fb, c) => {
                draw_menu(c, menu, deadline);
                fb.present(&c.pixels);
            }
            Screen::Text => {
                let mut out = std::io::stdout();
                let text = format!("\x1b[2J\x1b[H{}\n(terminal: up/down or j/k, enter, q)\n", term_menu(menu, deadline));
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }
        }
        // The whole screen when it changes; the countdown as its own line.
        crate::serial::screen(&format!("\n{}", term_menu(menu, None)));
        if let Some(t) = countdown(menu, deadline) {
            crate::serial::write(&format!("STARTING - {t}\n"));
        }
    }

    /// Show the menu until something is chosen or the countdown ends.
    pub fn run(&mut self, menu: &mut Menu) -> Action {
        let mut deadline = menu.timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                if let Some(ch) = menu.choices.get(menu.default) {
                    return ch.action;
                }
                deadline = None;
            }
            self.show(menu, deadline);
            let wait = match deadline {
                // Wake on the next whole second to redraw the countdown.
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    let frac = left.as_millis() % 1000;
                    Duration::from_millis(if frac == 0 { 1000 } else { frac as u64 })
                }
                None => Duration::from_secs(3600),
            };
            let wait = if menu.refresh.is_some() { wait.min(Duration::from_secs(1)) } else { wait };
            let Some(key) = self.input.wait_press(wait) else {
                if let Some(f) = menu.refresh {
                    menu.device = f();
                }
                continue;
            };
            deadline = None;
            menu.message = None;
            match key {
                Key::Up => menu.move_by(-1),
                Key::Down => menu.move_by(1),
                Key::Select => {
                    if let Some(ch) = menu.choices.get(menu.selected) {
                        return ch.action;
                    }
                }
                Key::Quit => return Action::Quit,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_and_wrapping() {
        assert_eq!(fit("short", 10), "short");
        assert_eq!(fit("a very long line", 8), "a ver...");
        assert_eq!(wrap("press the power key", 10), ["press the", "power key"]);
        assert_eq!(wrap("", 10), Vec::<String>::new());
    }

    fn menu() -> Menu {
        Menu {
            choices: vec![Choice {
                name: "NixOS 42".into(),
                info: vec![("LINUX".into(), "7.2.9".into())],
                action: Action::Boot(0),
            }],
            selected: 0,
            default: 0,
            timeout: None,
            device: vec![("PRODUCT".into(), "x".into())],
            refresh: None,
            message: Some("oops".into()),
        }
    }

    #[test]
    fn draws_in_palette() {
        let mut c = Canvas::new(1080, 2400);
        assert!(c.columns(1080, c.unit as f32) >= COLUMNS);
        assert!(c.body < c.unit as f32 && c.columns(1080, c.body) >= BODY_COLUMNS);
        draw_menu(&mut c, &menu(), None);
        assert!(c.pixels.contains(&ELEMENT));
        assert!(c.pixels.contains(&TEXT));
        assert!(c.pixels.contains(&ERROR));
        draw_charging(&mut c, &ChargeView::default());
        assert!(c.pixels.contains(&ELEMENT));
    }

    #[test]
    fn wraps_selection() {
        let mut m = menu();
        m.choices.clear();
        m.move_by(1);
        assert_eq!(m.selected, 0);
        m.choices = vec![menu().choices[0].clone(); 3];
        m.move_by(-1);
        assert_eq!(m.selected, 2);
    }
}
