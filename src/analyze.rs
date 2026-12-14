//! Reduces a small, downscaled screen image to a single representative color.

use serde::{Deserialize, Serialize};

use crate::color::{luminance, rgb_to_hsv, srgb8_lut};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorMethod {
    /// Weighted average that favors saturated, bright pixels.
    #[default]
    Vivid,
    /// The most common strong hue on screen.
    Dominant,
    /// Plain average of every pixel.
    Average,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    #[default]
    Full,
    /// Outer 20% band of the picture (skips most of the HUD-free center).
    Edges,
    /// Middle 60% of the picture (skips HUD elements near the edges).
    Center,
}

/// Packed BGRA8 pixels, `width * height * 4` bytes, rows top to bottom.
pub struct Frame<'a> {
    pub width: usize,
    pub height: usize,
    pub bgra: &'a [u8],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Analysis {
    /// Representative color in linear light. Not normalized; all zeros for a black picture.
    pub color: [f32; 3],
    /// Mean relative luminance of the analyzed area (linear light, 0..1).
    pub luminance: f32,
}

const HUE_BINS: usize = 36;
/// Rows/columns whose brightest channel stays at or below this are treated as letterbox bars.
const BAR_LEVEL: u8 = 14;
/// Never crop more than this share of the picture from one side as "letterbox".
const MAX_BAR_SHARE: f32 = 0.3;

pub struct Analyzer {
    lut: [f32; 256],
}

impl Default for Analyzer {
    fn default() -> Self {
        Self { lut: srgb8_lut() }
    }
}

#[derive(Clone, Copy, Default)]
struct Bin {
    weight: f32,
    rgb: [f32; 3],
}

impl Analyzer {
    pub fn analyze(&self, frame: &Frame, method: ColorMethod, region: Region) -> Analysis {
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 || frame.bgra.len() < w * h * 4 {
            return Analysis::default();
        }
        let (x0, x1, y0, y1) = content_bounds(frame);
        let (cw, ch) = ((x1 - x0) as f32, (y1 - y0) as f32);

        let mut count = 0u32;
        let mut sum = [0f32; 3];
        let mut sum_y = 0f32;
        let mut vivid_w = 0f32;
        let mut vivid = [0f32; 3];
        let mut bins = [Bin::default(); HUE_BINS];

        for y in y0..y1 {
            let fy = (y - y0) as f32 / ch + 0.5 / ch;
            for x in x0..x1 {
                let fx = (x - x0) as f32 / cw + 0.5 / cw;
                let inner = (0.2..0.8).contains(&fx) && (0.2..0.8).contains(&fy);
                match region {
                    Region::Full => {}
                    Region::Edges if inner => continue,
                    Region::Center if !inner => continue,
                    _ => {}
                }
                let i = (y * w + x) * 4;
                let px = &frame.bgra[i..i + 4];
                let lin = [self.lut[px[2] as usize], self.lut[px[1] as usize], self.lut[px[0] as usize]];
                let srgb = [px[2] as f32 / 255.0, px[1] as f32 / 255.0, px[0] as f32 / 255.0];
                let (hue, s, v) = rgb_to_hsv(srgb);

                count += 1;
                sum_y += luminance(lin);
                add_scaled(&mut sum, lin, 1.0);

                let wv = v * (0.04 + s * s);
                vivid_w += wv;
                add_scaled(&mut vivid, lin, wv);

                if s >= 0.2 && v >= 0.12 {
                    let wd = s * v;
                    let bin = &mut bins[(hue / (360.0 / HUE_BINS as f32)) as usize % HUE_BINS];
                    bin.weight += wd;
                    add_scaled(&mut bin.rgb, lin, wd);
                }
            }
        }

        if count == 0 {
            return Analysis::default();
        }
        let n = count as f32;
        let average = sum.map(|c| c / n);
        let vivid = if vivid_w > 1e-6 { vivid.map(|c| c / vivid_w) } else { average };

        let color = match method {
            ColorMethod::Average => average,
            ColorMethod::Vivid => vivid,
            ColorMethod::Dominant => dominant(&bins, n).unwrap_or(vivid),
        };
        Analysis { color, luminance: sum_y / n }
    }
}

fn add_scaled(acc: &mut [f32; 3], v: [f32; 3], k: f32) {
    for (a, x) in acc.iter_mut().zip(v) {
        *a += x * k;
    }
}

/// Weighted color of the strongest hue (with its two neighbours), if enough of the picture is colorful.
fn dominant(bins: &[Bin; HUE_BINS], pixel_count: f32) -> Option<[f32; 3]> {
    let total: f32 = bins.iter().map(|b| b.weight).sum();
    if total / pixel_count < 0.03 {
        return None;
    }
    let around = |i: usize| [(i + HUE_BINS - 1) % HUE_BINS, i, (i + 1) % HUE_BINS];
    let score = |i: usize| {
        let [a, b, c] = around(i);
        0.5 * bins[a].weight + bins[b].weight + 0.5 * bins[c].weight
    };
    let best = (0..HUE_BINS).max_by(|&a, &b| score(a).total_cmp(&score(b)))?;
    let mut weight = 0.0;
    let mut rgb = [0f32; 3];
    for j in around(best) {
        weight += bins[j].weight;
        add_scaled(&mut rgb, bins[j].rgb, 1.0);
    }
    (weight > 1e-6).then(|| rgb.map(|c| c / weight))
}

/// Picture area without letterbox/pillarbox bars: (x0, x1, y0, y1), end-exclusive.
fn content_bounds(frame: &Frame) -> (usize, usize, usize, usize) {
    let (w, h) = (frame.width, frame.height);
    let dark = |x: usize, y: usize| {
        let i = (y * w + x) * 4;
        frame.bgra[i..i + 3].iter().all(|&c| c <= BAR_LEVEL)
    };
    let row_dark = |y: usize| (0..w).all(|x| dark(x, y));
    let col_dark = |x: usize, y0: usize, y1: usize| (y0..y1).all(|y| dark(x, y));

    let max_rows = (h as f32 * MAX_BAR_SHARE) as usize;
    let max_cols = (w as f32 * MAX_BAR_SHARE) as usize;
    let top = (0..max_rows).take_while(|&y| row_dark(y)).count();
    let bottom = (0..max_rows).take_while(|&i| row_dark(h - 1 - i)).count();
    let (y0, y1) = (top, h - bottom);
    if y0 >= y1 {
        return (0, w, 0, h);
    }
    let left = (0..max_cols).take_while(|&x| col_dark(x, y0, y1)).count();
    let right = (0..max_cols).take_while(|&i| col_dark(w - 1 - i, y0, y1)).count();
    let (x0, x1) = (left, w - right);
    if x0 >= x1 {
        return (0, w, 0, h);
    }
    (x0, x1, y0, y1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a frame from a closure returning sRGB (r, g, b) for (x, y).
    fn frame(w: usize, h: usize, f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = f(x, y);
                v.extend_from_slice(&[b, g, r, 255]);
            }
        }
        v
    }

    fn run(data: &[u8], w: usize, h: usize, m: ColorMethod, r: Region) -> Analysis {
        Analyzer::default().analyze(&Frame { width: w, height: h, bgra: data }, m, r)
    }

    fn dominant_channel(c: [f32; 3]) -> usize {
        (0..3).max_by(|&a, &b| c[a].total_cmp(&c[b])).unwrap()
    }

    #[test]
    fn solid_color() {
        let data = frame(16, 9, |_, _| [255, 0, 0]);
        for m in [ColorMethod::Average, ColorMethod::Vivid, ColorMethod::Dominant] {
            let a = run(&data, 16, 9, m, Region::Full);
            assert!((a.color[0] - 1.0).abs() < 1e-4 && a.color[1] < 1e-4 && a.color[2] < 1e-4, "{m:?} {a:?}");
            assert!((a.luminance - 0.2126).abs() < 1e-3);
        }
    }

    #[test]
    fn small_colorful_area_wins_in_vivid_and_dominant() {
        // 25% saturated green on the left, the rest mid gray.
        let data = frame(40, 20, |x, _| if x < 10 { [20, 220, 40] } else { [110, 110, 110] });
        let avg = run(&data, 40, 20, ColorMethod::Average, Region::Full).color;
        let vivid = run(&data, 40, 20, ColorMethod::Vivid, Region::Full).color;
        let dom = run(&data, 40, 20, ColorMethod::Dominant, Region::Full).color;
        let chroma = |c: [f32; 3]| {
            let max = c.iter().cloned().fold(0.0, f32::max);
            let min = c.iter().cloned().fold(1.0, f32::min);
            (max - min) / max
        };
        assert_eq!(dominant_channel(dom), 1);
        assert_eq!(dominant_channel(vivid), 1);
        assert!(chroma(dom) > chroma(vivid) && chroma(vivid) > chroma(avg), "{avg:?} {vivid:?} {dom:?}");
    }

    #[test]
    fn gray_picture_falls_back_from_dominant() {
        let data = frame(16, 9, |_, _| [128, 128, 128]);
        let a = run(&data, 16, 9, ColorMethod::Dominant, Region::Full);
        assert!((a.color[0] - a.color[1]).abs() < 1e-4 && (a.color[1] - a.color[2]).abs() < 1e-4);
    }

    #[test]
    fn letterbox_is_ignored() {
        let data = frame(32, 18, |_, y| if !(3..15).contains(&y) { [0, 0, 0] } else { [0, 0, 255] });
        let a = run(&data, 32, 18, ColorMethod::Average, Region::Full);
        assert!((a.luminance - 0.0722).abs() < 1e-3, "{a:?}");
    }

    #[test]
    fn black_frame_is_black() {
        let data = frame(16, 9, |_, _| [0, 0, 0]);
        let a = run(&data, 16, 9, ColorMethod::Vivid, Region::Full);
        assert_eq!(a.luminance, 0.0);
        assert_eq!(a.color, [0.0; 3]);
    }

    #[test]
    fn regions_split_center_and_edges() {
        // Red border, blue center.
        let data = frame(20, 20, |x, y| {
            if (4..16).contains(&x) && (4..16).contains(&y) { [0, 0, 255] } else { [255, 0, 0] }
        });
        let center = run(&data, 20, 20, ColorMethod::Average, Region::Center).color;
        let edges = run(&data, 20, 20, ColorMethod::Average, Region::Edges).color;
        assert_eq!(dominant_channel(center), 2);
        assert_eq!(dominant_channel(edges), 0);
    }
}
