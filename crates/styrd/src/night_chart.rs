//! The report's chart: one row per variant, its change in the primary metric against
//! the baseline with the confidence interval, coloured by verdict. Drawn into a
//! plain RGB buffer with a built-in 5×7 pixel font and saved as PNG (no fonts or
//! plotting libraries needed on the Mac).

use anyhow::Result;
use styr_core::night::Verdict;

pub struct Row {
    pub label: String,
    /// Shown as a percentage when `relative`, else in the metric's units.
    pub value: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub verdict: Option<Verdict>,
    /// Text after the bar ("23% FASTER", "DISQUALIFIED: CHANGED EVAL/X").
    pub note: String,
}

const W: usize = 900;
/// The plot's width; the canvas grows to fit the notes on the right.
const PLOT_W: usize = W - LEFT - RIGHT;
const ROW_H: usize = 56;
const TOP: usize = 70;
const LEFT: usize = 150;
const RIGHT: usize = 260;
const BG: [u8; 3] = [255, 255, 255];
const INK: [u8; 3] = [33, 37, 41];
const MUTED: [u8; 3] = [134, 142, 150];
const GRID: [u8; 3] = [222, 226, 230];

fn colour(v: Option<Verdict>) -> [u8; 3] {
    match v {
        Some(Verdict::Better) => [47, 158, 68],
        Some(Verdict::Worse) => [224, 49, 49],
        Some(Verdict::Disqualified) => [134, 142, 150],
        Some(Verdict::Incomplete) => [240, 140, 0],
        Some(Verdict::NotBetter) | None => [73, 80, 87],
    }
}

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        let mut px = Vec::with_capacity(w * h * 3);
        for _ in 0..w * h {
            px.extend_from_slice(&BG);
        }
        Canvas { w, h, px }
    }
    fn set(&mut self, x: usize, y: usize, c: [u8; 3]) {
        if x < self.w && y < self.h {
            let i = (y * self.w + x) * 3;
            self.px[i..i + 3].copy_from_slice(&c);
        }
    }
    fn rect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, c: [u8; 3]) {
        for y in y0..y1.min(self.h) {
            for x in x0..x1.min(self.w) {
                self.set(x, y, c);
            }
        }
    }
    /// Text at `scale` (1 = 5×7 px per glyph, 6 px advance).
    fn text(&mut self, x: usize, y: usize, s: &str, scale: usize, c: [u8; 3]) -> usize {
        let mut cx = x;
        for ch in s.chars() {
            let g = glyph(ch.to_ascii_uppercase());
            for (row, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if bits & (0x10 >> col) != 0 {
                        self.rect(
                            cx + col * scale,
                            y + row * scale,
                            cx + (col + 1) * scale,
                            y + (row + 1) * scale,
                            c,
                        );
                    }
                }
            }
            cx += 6 * scale;
        }
        cx
    }
}

pub fn text_width(s: &str, scale: usize) -> usize {
    s.chars().count() * 6 * scale
}

/// Draw the chart and encode it as PNG.
pub fn render(title: &str, axis: &str, relative: bool, rows: &[Row]) -> Result<Vec<u8>> {
    let h = TOP + rows.len().max(1) * ROW_H + 50;
    let notes = rows
        .iter()
        .map(|r| text_width(&r.note, 2))
        .max()
        .unwrap_or(0);
    let w = (LEFT + PLOT_W + 16 + notes + 20)
        .max(W)
        .max(text_width(title, 3) + 40);
    let mut c = Canvas::new(w, h);
    c.text(20, 18, title, 3, INK);
    let plot_l = LEFT;
    let plot_r = LEFT + PLOT_W;

    // Scale: symmetric around 0, covering every interval.
    let mut extent = rows
        .iter()
        .flat_map(|r| [r.value, r.low, r.high])
        .flatten()
        .filter(|v| v.is_finite())
        .fold(0.0f64, |m, v| m.max(v.abs()));
    if extent <= 0.0 {
        extent = 1.0;
    }
    extent *= 1.1;
    let x_of = |v: f64| -> usize {
        let t = ((v + extent) / (2.0 * extent)).clamp(0.0, 1.0);
        plot_l + (t * (plot_r - plot_l) as f64).round() as usize
    };
    let fmt = |v: f64| -> String {
        if relative {
            format!("{:+.0}%", v * 100.0)
        } else if v.abs() >= 100.0 {
            format!("{v:+.0}")
        } else {
            format!("{v:+.2}")
        }
    };

    let bottom = TOP + rows.len().max(1) * ROW_H;
    // Grid: zero and the two ends.
    for (v, col) in [(-extent / 1.1, GRID), (0.0, MUTED), (extent / 1.1, GRID)] {
        let x = x_of(v);
        c.rect(x, TOP - 6, x + 1, bottom, col);
        let label = if v == 0.0 { "0".to_string() } else { fmt(v) };
        let tw = text_width(&label, 2);
        c.text(x.saturating_sub(tw / 2), bottom + 8, &label, 2, MUTED);
    }
    let tw = text_width(axis, 2);
    c.text(
        (plot_l + plot_r) / 2 - tw.min((plot_l + plot_r) / 2) / 2,
        bottom + 30,
        axis,
        2,
        MUTED,
    );

    for (i, r) in rows.iter().enumerate() {
        let y = TOP + i * ROW_H + ROW_H / 2;
        let col = colour(r.verdict);
        c.text(20, y - 7, &r.label, 2, INK);
        if let (Some(lo), Some(hi)) = (r.low, r.high) {
            let (a, b) = (x_of(lo), x_of(hi));
            c.rect(a.min(b), y - 2, a.max(b) + 1, y + 3, col);
            c.rect(a, y - 9, a + 2, y + 10, col);
            c.rect(b.saturating_sub(1), y - 9, b + 1, y + 10, col);
        }
        if let Some(v) = r.value {
            let x = x_of(v);
            c.rect(x.saturating_sub(6), y - 6, x + 7, y + 7, col);
        }
        c.text(plot_r + 16, y - 7, &r.note, 2, col);
    }

    let mut out = vec![];
    {
        let mut enc = png::Encoder::new(&mut out, c.w as u32, c.h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&c.px)?;
    }
    Ok(out)
}

/// 5×7 glyphs, one byte per row, bit 4 = leftmost column.
fn glyph(c: char) -> [u8; 7] {
    match c {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0A, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x0C, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '/' => [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        ' ' => [0; 7],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_png() {
        let rows = vec![
            Row {
                label: "B".into(),
                value: Some(-0.23),
                low: Some(-0.27),
                high: Some(-0.19),
                verdict: Some(Verdict::Better),
                note: "23% faster".into(),
            },
            Row {
                label: "C".into(),
                value: None,
                low: None,
                high: None,
                verdict: Some(Verdict::Disqualified),
                note: "disqualified".into(),
            },
        ];
        let png = render("Faster agent", "seconds vs baseline", true, &rows).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let dec = png::Decoder::new(std::io::Cursor::new(&png));
        let reader = dec.read_info().unwrap();
        assert_eq!(reader.info().width, W as u32);
        // An empty chart still draws.
        assert!(render("x", "y", false, &[]).is_ok());
    }
}
