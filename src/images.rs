//! Image cache: decoded images, terminal graphics protocols and a
//! unicode half-block renderer that works in any true-color terminal.

use std::collections::{HashMap, HashSet};

use image::{DynamicImage, GenericImageView, imageops::FilterType};
use ratatui::{
    buffer::Buffer,
    layout::{Rect, Size},
    style::{Color, Style},
};
use ratatui_image::{
    Image, Resize,
    picker::{Picker, ProtocolType},
    protocol::Protocol,
};

pub enum Entry {
    Loading,
    Failed(std::time::Instant),
    Ready(Box<DynamicImage>),
}

pub struct ImageCache {
    pub picker: Picker,
    /// Whether to use the real graphics protocol (vs. half blocks).
    pub graphics: bool,
    entries: HashMap<String, Entry>,
    protocols: HashMap<(String, u16, u16, u16, u16, u16), Protocol>,
    halfblocks: HashMap<(String, u16, u16), Vec<Vec<(Color, Color)>>>,
    /// Keys requested during the last render that are not loaded yet.
    pub wanted: HashSet<String>,
}

impl ImageCache {
    pub fn new(picker: Picker) -> Self {
        let graphics = picker.protocol_type() != ProtocolType::Halfblocks;
        Self {
            picker,
            graphics,
            entries: HashMap::new(),
            protocols: HashMap::new(),
            halfblocks: HashMap::new(),
            wanted: HashSet::new(),
        }
    }

    pub fn font_size(&self) -> (u16, u16) {
        let f = self.picker.font_size();
        (f.width.max(1), f.height.max(1))
    }

    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key)
    }

    pub fn image(&self, key: &str) -> Option<&DynamicImage> {
        match self.entries.get(key) {
            Some(Entry::Ready(i)) => Some(i),
            _ => None,
        }
    }

    /// Mark an image as wanted; returns true if a load should be started.
    pub fn want(&mut self, key: &str) -> bool {
        match self.entries.get(key) {
            Some(Entry::Failed(at)) if at.elapsed().as_secs() >= 60 => {}
            Some(_) => return false,
            None => {}
        }
        self.wanted.insert(key.to_string());
        true
    }

    pub fn take_wanted(&mut self) -> Vec<String> {
        let w: Vec<String> = self.wanted.drain().collect();
        for k in &w {
            self.entries.insert(k.clone(), Entry::Loading);
        }
        w
    }

    pub fn insert(&mut self, key: String, img: Option<DynamicImage>) {
        match img {
            Some(i) => {
                self.protocols.retain(|(k, ..), _| k != &key);
                self.halfblocks.retain(|(k, _, _), _| k != &key);
                self.entries.insert(key, Entry::Ready(Box::new(i)));
            }
            None => {
                self.entries.insert(key, Entry::Failed(std::time::Instant::now()));
            }
        }
        // keep memory bounded
        if self.protocols.len() > 400 {
            self.protocols.clear();
        }
        if self.halfblocks.len() > 800 {
            self.halfblocks.clear();
        }
    }

    /// Size in cells an image should take, fitting into max_w x max_h.
    pub fn fit_cells(&self, key: &str, max_w: u16, max_h: u16) -> Option<(u16, u16)> {
        let img = self.image(key)?;
        Some(fit_cells(img.dimensions(), self.font_size(), max_w, max_h))
    }

    /// Render the image at `area` (full image, fit). When `clip_top` is
    /// non-zero, only the lower part is visible: the first `clip_top` rows of
    /// the full `w x h` image are skipped, and half blocks are used.
    pub fn render(&mut self, key: &str, full: (u16, u16), area: Rect, clip_top: u16, buf: &mut Buffer, crop: bool) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let (w, h) = full;
        if self.graphics {
            // Render the visible slice of the picture with the graphics
            // protocol (works for images cut off at the top or bottom).
            let vis_h = area.height.min(h.saturating_sub(clip_top));
            let vis_w = area.width.min(w);
            if vis_h == 0 || vis_w == 0 {
                return;
            }
            let k = (key.to_string(), w, h, clip_top, vis_w, vis_h);
            if !self.protocols.contains_key(&k) {
                let Some(img) = self.image(key) else { return };
                let (fw, fh) = self.font_size();
                let (tw, th) = (w as u32 * fw as u32, h as u32 * fh as u32);
                let base = if crop { crop_square(img) } else { img.clone() };
                let full_img = base.resize_exact(tw.max(1), th.max(1), FilterType::Triangle);
                let slice = full_img.crop_imm(
                    0,
                    clip_top as u32 * fh as u32,
                    vis_w as u32 * fw as u32,
                    vis_h as u32 * fh as u32,
                );
                match self.picker.new_protocol(slice, Size::new(vis_w, vis_h), Resize::Fit(None)) {
                    Ok(p) => {
                        self.protocols.insert(k.clone(), p);
                    }
                    Err(_) => return,
                }
            }
            if let Some(p) = self.protocols.get(&k) {
                let r = Rect { x: area.x, y: area.y, width: vis_w, height: vis_h };
                Image::new(p).render_into(r, buf);
            }
            return;
        }
        // half block fallback (supports clipping)
        let k = (key.to_string(), w, h);
        if !self.halfblocks.contains_key(&k) {
            let Some(img) = self.image(key) else { return };
            let img = if crop { crop_square(img) } else { img.clone() };
            self.halfblocks.insert(k.clone(), halfblock_cells(&img, w, h, crop));
        }
        let Some(cells) = self.halfblocks.get(&k) else { return };
        for (row_i, row) in cells.iter().enumerate().skip(clip_top as usize) {
            let y = area.y + (row_i as u16 - clip_top);
            if y >= area.y + area.height {
                break;
            }
            for (col_i, (top, bot)) in row.iter().enumerate() {
                let x = area.x + col_i as u16;
                if x >= area.x + area.width {
                    break;
                }
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol("▀");
                    cell.set_style(Style::default().fg(*top).bg(*bot));
                }
            }
        }
    }
}

trait RenderInto {
    fn render_into(self, area: Rect, buf: &mut Buffer);
}

impl RenderInto for Image<'_> {
    fn render_into(self, area: Rect, buf: &mut Buffer) {
        use ratatui::widgets::Widget;
        self.render(area, buf);
    }
}

fn crop_square(img: &DynamicImage) -> DynamicImage {
    let (w, h) = img.dimensions();
    let s = w.min(h);
    img.crop_imm((w - s) / 2, (h - s) / 2, s, s)
}

pub fn fit_cells(dims: (u32, u32), font: (u16, u16), max_w: u16, max_h: u16) -> (u16, u16) {
    let (iw, ih) = (dims.0.max(1) as f64, dims.1.max(1) as f64);
    let (fw, fh) = (font.0 as f64, font.1 as f64);
    // natural size in cells
    let nat_w = (iw / fw).ceil();
    let nat_h = (ih / fh).ceil();
    let scale = (max_w as f64 / nat_w).min(max_h as f64 / nat_h).min(1.0);
    let w = (nat_w * scale).round().max(1.0) as u16;
    let h = (nat_h * scale).round().max(1.0) as u16;
    (w.min(max_w), h.min(max_h))
}

/// Resize to w x 2h pixels and produce (top, bottom) colors per cell.
fn halfblock_cells(img: &DynamicImage, w: u16, h: u16, exact: bool) -> Vec<Vec<(Color, Color)>> {
    let tw = w as u32;
    let th = h as u32 * 2;
    let resized =
        if exact { img.resize_exact(tw, th, FilterType::Triangle) } else { img.resize(tw, th, FilterType::Triangle) };
    let rgba = resized.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    // center inside the box
    let ox = (tw.saturating_sub(rw)) / 2;
    let oy = (th.saturating_sub(rh)) / 2;
    let px = |x: u32, y: u32| -> Color {
        if x < ox || y < oy || x - ox >= rw || y - oy >= rh {
            return Color::Reset;
        }
        let p = rgba.get_pixel(x - ox, y - oy);
        let a = p[3] as u32;
        // blend on a dark background
        let bl = |c: u8| ((c as u32 * a) / 255) as u8;
        Color::Rgb(bl(p[0]), bl(p[1]), bl(p[2]))
    };
    (0..h as u32).map(|row| (0..tw).map(|col| (px(col, row * 2), px(col, row * 2 + 1))).collect()).collect()
}

/// Query the terminal for sixel support (DA1) and the cell size in pixels
/// (XTWINOPS 16t / 14t). Must be called in raw mode before the event
/// reader starts. Reads with a hard deadline, so no reader is left behind.
fn query_terminal() -> (bool, Option<(u16, u16)>) {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let mut out = std::io::stdout();
    // DA1 is answered by every terminal and comes last, so it marks the end.
    if out.write_all(b"\x1b[16t\x1b[14t\x1b[c").is_err() || out.flush().is_err() {
        return (false, None);
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let ms = (deadline - now).as_millis() as i32;
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: valid pollfd pointer, count 1.
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r <= 0 {
            break;
        }
        let mut tmp = [0u8; 512];
        // SAFETY: reading into a stack buffer of the given length.
        let n = unsafe { libc::read(0, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n as usize]);
        if parse_da1(&buf).is_some() {
            break;
        }
    }
    let sixel = parse_da1(&buf).map(|p| p.iter().any(|x| x == "4")).unwrap_or(false);
    let mut font = parse_csi_t(&buf, "6").and_then(|(h, w)| (h > 0 && w > 0).then_some((w, h)));
    if font.is_none()
        && let Some((ph, pw)) = parse_csi_t(&buf, "4")
        && let Ok((cols, rows)) = crossterm::terminal::size()
        && cols > 0
        && rows > 0
        && pw > 0
    {
        font = Some((pw / cols, ph / rows));
    }
    (sixel, font)
}

/// Parameters of a DA1 response `ESC [ ? p1 ; p2 ... c`.
fn parse_da1(buf: &[u8]) -> Option<Vec<String>> {
    let s = String::from_utf8_lossy(buf);
    let start = s.find("\x1b[?")?;
    let rest = &s[start + 3..];
    let end = rest.find('c')?;
    let body = &rest[..end];
    if !body.chars().all(|c| c.is_ascii_digit() || c == ';') {
        return None;
    }
    Some(body.split(';').map(|x| x.to_string()).collect())
}

/// Parse `ESC [ <kind> ; a ; b t`.
fn parse_csi_t(buf: &[u8], kind: &str) -> Option<(u16, u16)> {
    let s = String::from_utf8_lossy(buf);
    let pat = format!("\x1b[{kind};");
    let start = s.find(&pat)?;
    let rest = &s[start + pat.len()..];
    let end = rest.find('t')?;
    let mut it = rest[..end].split(';');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    Some((a, b))
}

/// Choose the picker according to the config (xterm: sixel or half blocks).
pub fn make_picker(protocol: &str) -> Picker {
    if protocol == "halfblocks" || protocol == "none" {
        return Picker::halfblocks();
    }
    let (sixel, font) = query_terminal();
    let font = font.filter(|(w, h)| *w >= 4 && *h >= 8).unwrap_or((10, 20));
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(font.into());
    let proto = match protocol {
        "sixel" => ProtocolType::Sixel,
        "kitty" => ProtocolType::Kitty,
        "iterm2" => ProtocolType::Iterm2,
        _ if sixel => ProtocolType::Sixel,
        _ => ProtocolType::Halfblocks,
    };
    picker.set_protocol_type(proto);
    picker
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_terminal_answers() {
        let buf = b"\x1b[6;20;10t\x1b[4;800;1200t\x1b[?63;1;2;4;6;9;15;22c";
        assert_eq!(parse_csi_t(buf, "6"), Some((20, 10)));
        assert_eq!(parse_csi_t(buf, "4"), Some((800, 1200)));
        let p = parse_da1(buf).unwrap();
        assert!(p.iter().any(|x| x == "4"));
        assert!(parse_da1(b"\x1b[?1;2c").unwrap().iter().all(|x| x != "4"));
    }
}
