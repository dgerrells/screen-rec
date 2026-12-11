//! Tiny software renderer for the picker and pill: 0x00RRGGBB pixels, solid/blended rects,
//! rounded pills, and text from the system's sans font (via fontconfig's fc-match).

use super::Rect;

pub const ACCENT: u32 = 0x4C9AFF;
pub const PILL_BG: u32 = 0x18181B;
pub const TEXT: u32 = 0xFAFAFA;
pub const RED: u32 = 0xEF4444;

pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
}

fn blend(dst: u32, src: u32, a: u32) -> u32 {
    let mix = |s: u32| {
        let d = (dst >> s) & 0xff;
        let c = (src >> s) & 0xff;
        ((c * a + d * (255 - a) + 127) / 255) << s
    };
    mix(16) | mix(8) | mix(0)
}

impl Canvas<'_> {
    fn clip(&self, r: Rect) -> Rect {
        r.intersect(&Rect { x: 0, y: 0, w: self.w, h: self.h })
    }

    pub fn fill(&mut self, r: Rect, c: u32) {
        let r = self.clip(r);
        for y in r.y..r.y + r.h {
            let row = (y * self.w) as usize;
            self.px[row + r.x as usize..row + (r.x + r.w) as usize].fill(c);
        }
    }

    /// Copies `r` from a same-sized source image.
    pub fn copy_from(&mut self, src: &[u32], r: Rect) {
        let r = self.clip(r);
        for y in r.y..r.y + r.h {
            let a = (y * self.w + r.x) as usize;
            self.px[a..a + r.w as usize].copy_from_slice(&src[a..a + r.w as usize]);
        }
    }

    pub fn frame(&mut self, r: Rect, t: i32, c: u32) {
        self.fill(Rect { x: r.x, y: r.y, w: r.w, h: t }, c);
        self.fill(Rect { x: r.x, y: r.y + r.h - t, w: r.w, h: t }, c);
        self.fill(Rect { x: r.x, y: r.y, w: t, h: r.h }, c);
        self.fill(Rect { x: r.x + r.w - t, y: r.y, w: t, h: r.h }, c);
    }

    /// Filled rounded rect with anti-aliased corners.
    pub fn round_rect(&mut self, r: Rect, radius: f32, c: u32) {
        let cl = self.clip(r);
        let rad = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
        for y in cl.y..cl.y + cl.h {
            for x in cl.x..cl.x + cl.w {
                let fx = x as f32 + 0.5 - r.x as f32;
                let fy = y as f32 + 0.5 - r.y as f32;
                let dx = (rad - fx).max(fx - (r.w as f32 - rad)).max(0.0);
                let dy = (rad - fy).max(fy - (r.h as f32 - rad)).max(0.0);
                let cov = if dx > 0.0 && dy > 0.0 { (rad + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0) } else { 1.0 };
                if cov > 0.0 {
                    let i = (y * self.w + x) as usize;
                    self.px[i] = blend(self.px[i], c, (cov * 255.0) as u32);
                }
            }
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, rad: f32, c: u32) {
        let r = Rect { x: (cx - rad - 1.0) as i32, y: (cy - rad - 1.0) as i32, w: (rad * 2.0 + 3.0) as i32, h: (rad * 2.0 + 3.0) as i32 };
        let cl = self.clip(r);
        for y in cl.y..cl.y + cl.h {
            for x in cl.x..cl.x + cl.w {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let cov = (rad + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let i = (y * self.w + x) as usize;
                    self.px[i] = blend(self.px[i], c, (cov * 255.0) as u32);
                }
            }
        }
    }
}

pub struct Font {
    font: fontdue::Font,
}

impl Font {
    pub fn load() -> Option<Font> {
        let mut paths: Vec<String> = Vec::new();
        for pat in ["sans-serif:weight=semibold", "sans-serif:bold", "sans-serif"] {
            if let Ok(o) = std::process::Command::new("fc-match").args(["-f", "%{file}", pat]).output() {
                let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !p.is_empty() {
                    paths.push(p);
                }
            }
        }
        paths.extend(
            [
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
                "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/noto/NotoSans-Bold.ttf",
                "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
                "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        for p in paths {
            // fontdue reads TrueType/OpenType, not Type1/bitmap fonts.
            if !(p.ends_with(".ttf") || p.ends_with(".otf") || p.ends_with(".ttc")) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&p) {
                if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()) {
                    return Some(Font { font });
                }
            }
        }
        None
    }

    pub fn measure(&self, text: &str, size: f32) -> (i32, i32) {
        let w: f32 = text.chars().map(|c| self.font.metrics(c, size).advance_width).sum();
        let lm = self.font.horizontal_line_metrics(size);
        let h = lm.map(|m| m.ascent - m.descent).unwrap_or(size);
        (w.ceil() as i32, h.ceil() as i32)
    }

    /// Draws with the top of the line box at `y`.
    pub fn draw(&self, cv: &mut Canvas, text: &str, x: i32, y: i32, size: f32, c: u32) {
        let ascent = self.font.horizontal_line_metrics(size).map(|m| m.ascent).unwrap_or(size * 0.8);
        let base = y as f32 + ascent;
        let mut pen = x as f32;
        for ch in text.chars() {
            let (m, cov) = self.font.rasterize(ch, size);
            let gx = (pen + m.xmin as f32).round() as i32;
            let gy = (base - m.height as f32 - m.ymin as f32).round() as i32;
            for row in 0..m.height as i32 {
                let py = gy + row;
                if py < 0 || py >= cv.h {
                    continue;
                }
                for col in 0..m.width as i32 {
                    let px = gx + col;
                    if px < 0 || px >= cv.w {
                        continue;
                    }
                    let a = cov[(row * m.width as i32 + col) as usize] as u32;
                    if a > 0 {
                        let i = (py * cv.w + px) as usize;
                        cv.px[i] = blend(cv.px[i], c, a);
                    }
                }
            }
            pen += m.advance_width;
        }
    }
}

/// Dark rounded label. `y` is its top if `below`, else its bottom. Kept inside `bounds`.
pub fn pill(cv: &mut Canvas, font: Option<&Font>, text: &str, x: i32, y: i32, below: bool, bounds: Rect, scale: f32) {
    let size = 14.0 * scale;
    let (tw, th) = font.map(|f| f.measure(text, size)).unwrap_or(((text.chars().count() as f32 * size * 0.55) as i32, size as i32));
    let (padx, pady) = ((10.0 * scale) as i32, (5.0 * scale) as i32);
    let (w, h) = (tw + padx * 2, th + pady * 2);
    let x = x.clamp(bounds.x + 4, (bounds.x + bounds.w - w - 4).max(bounds.x + 4));
    let mut y = if below { y } else { y - h };
    y = y.clamp(bounds.y + 4, (bounds.y + bounds.h - h - 4).max(bounds.y + 4));
    cv.round_rect(Rect { x, y, w, h }, 7.0 * scale, PILL_BG);
    if let Some(f) = font {
        f.draw(cv, text, x + padx, y + pady, size, TEXT);
    }
}

/// The recording pill: ● 0:12 | ■ Stop. Returns the x where the Stop area starts.
pub fn hud(cv: &mut Canvas, font: Option<&Font>, secs: u64, scale: f32) -> i32 {
    let (w, h) = (cv.w, cv.h);
    cv.fill(Rect { x: 0, y: 0, w, h }, 0x000000);
    cv.round_rect(Rect { x: 0, y: 0, w, h }, h as f32 / 2.0, PILL_BG);
    let s = scale;
    let cy = h as f32 / 2.0;
    cv.circle(16.0 * s, cy, 5.0 * s, RED);
    let size = 14.0 * s;
    let th = font.map(|f| f.measure("0", size).1).unwrap_or(size as i32);
    if let Some(f) = font {
        f.draw(cv, &format!("{}:{:02}", secs / 60, secs % 60), (28.0 * s) as i32, (cy - th as f32 / 2.0) as i32, size, TEXT);
    }
    let sep = (84.0 * s) as i32;
    cv.fill(Rect { x: sep, y: (8.0 * s) as i32, w: 1.max(s as i32), h: h - (16.0 * s) as i32 }, 0x3F3F46);
    let q = (4.0 * s) as i32;
    let qx = (100.0 * s) as i32;
    cv.fill(Rect { x: qx - q, y: cy as i32 - q, w: q * 2, h: q * 2 }, TEXT);
    if let Some(f) = font {
        f.draw(cv, "Stop", (110.0 * s) as i32, (cy - th as f32 / 2.0) as i32, size, TEXT);
    }
    sep
}

pub fn save_png(path: &str, px: &[u32], w: i32, h: i32) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    let mut data = Vec::with_capacity(px.len() * 3);
    for p in px {
        data.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    wr.write_image_data(&data).map_err(|e| e.to_string())
}
