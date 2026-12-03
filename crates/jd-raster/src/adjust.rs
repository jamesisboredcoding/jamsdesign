//! Image > Adjustments: tone and colour changes applied pixel by pixel.
//!
//! Like Photoshop, adjustments work on sRGB-encoded values. Tone adjustments (levels, curves,
//! brightness/contrast, threshold, posterize, invert) reduce to a 256-entry lookup table; the
//! others are per-pixel colour maths. Work runs tile by tile in parallel; tiles with nothing
//! selected are shared with the original instead of copied.

use std::sync::Arc;

use jd_core::Hsv;
use rayon::prelude::*;

use crate::selection::Selection;
use crate::{TILE_SIZE, Tile, TileGrid};

#[derive(Debug, Clone, PartialEq)]
pub enum Adjustment {
    /// brightness -150..150, contrast -50..100 (Photoshop's ranges).
    BrightnessContrast { brightness: f32, contrast: f32 },
    /// Input black/white points, midtone gamma (0.1..9.99), output black/white points.
    /// `channels`: separate Levels for red, green and blue, applied before these.
    Levels { in_black: u8, in_white: u8, gamma: f32, out_black: u8, out_white: u8, channels: Option<Box<[Adjustment; 3]>> },
    /// Control points (input, output), any order; at least two. `channels`: separate Curves
    /// for red, green and blue, applied before this one.
    Curves { points: Vec<(u8, u8)>, channels: Option<Box<[Adjustment; 3]>> },
    /// hue -180..180 degrees, saturation -100..100, lightness -100..100.
    HueSaturation { hue: f32, saturation: f32, lightness: f32 },
    Threshold { level: u8 },
    /// 2..255 levels per channel.
    Posterize { levels: u8 },
    Invert,
    Desaturate,
    /// A separate lookup table per channel (what Auto Tone / Auto Contrast produce).
    ChannelLut(Box<[[u8; 256]; 3]>),
}

impl Adjustment {
    pub fn name(&self) -> &'static str {
        match self {
            Self::BrightnessContrast { .. } => "Brightness/Contrast",
            Self::Levels { .. } => "Levels",
            Self::Curves { .. } => "Curves",
            Self::HueSaturation { .. } => "Hue/Saturation",
            Self::Threshold { .. } => "Threshold",
            Self::Posterize { .. } => "Posterize",
            Self::Invert => "Invert",
            Self::Desaturate => "Desaturate",
            Self::ChannelLut(_) => "Levels",
        }
    }

    /// Levels that change nothing.
    pub fn levels() -> Self {
        Self::Levels { in_black: 0, in_white: 255, gamma: 1.0, out_black: 0, out_white: 255, channels: None }
    }

    /// Curves that change nothing.
    pub fn curves() -> Self {
        Self::Curves { points: vec![(0, 0), (255, 255)], channels: None }
    }

    /// Levels / Curves, one channel: 0 the composite (RGB), 1..=3 red, green, blue. Anything
    /// else is returned whole.
    pub fn channel(&self, c: usize) -> Adjustment {
        let blank = match self {
            Self::Levels { .. } => Self::levels(),
            Self::Curves { .. } => Self::curves(),
            _ => return self.clone(),
        };
        match (self, c) {
            (Self::Levels { channels, .. } | Self::Curves { channels, .. }, 1..=3) => channels.as_ref().map_or(blank, |ch| ch[c - 1].clone()),
            (Self::Levels { in_black, in_white, gamma, out_black, out_white, .. }, _) => Self::Levels {
                in_black: *in_black, in_white: *in_white, gamma: *gamma, out_black: *out_black, out_white: *out_white, channels: None,
            },
            (Self::Curves { points, .. }, _) => Self::Curves { points: points.clone(), channels: None },
            _ => unreachable!(),
        }
    }

    /// This Levels / Curves with channel `c` (as [`Adjustment::channel`]) replaced by `adj`.
    pub fn with_channel(&self, c: usize, adj: Adjustment) -> Adjustment {
        let channels = match self {
            Self::Levels { channels, .. } | Self::Curves { channels, .. } => channels.clone(),
            _ => return adj,
        };
        if !(1..=3).contains(&c) {
            return match adj {
                Self::Levels { in_black, in_white, gamma, out_black, out_white, .. } => Self::Levels { in_black, in_white, gamma, out_black, out_white, channels },
                Self::Curves { points, .. } => Self::Curves { points, channels },
                other => other,
            };
        }
        let mut ch = channels.unwrap_or_else(|| Box::new(std::array::from_fn(|i| self.channel(i + 1))));
        ch[c - 1] = adj.channel(0);
        // Back to `None` when no channel changes anything, so "no per-channel edits" has one form.
        let identity: [u8; 256] = std::array::from_fn(|v| v as u8);
        let channels = ch.iter().any(|a| a.lut() != Some(identity)).then_some(ch);
        match self.channel(0) {
            Self::Levels { in_black, in_white, gamma, out_black, out_white, .. } => Self::Levels { in_black, in_white, gamma, out_black, out_white, channels },
            Self::Curves { points, .. } => Self::Curves { points, channels },
            other => other,
        }
    }

    /// Separate tables for red, green and blue, when the per-channel settings change anything.
    fn channel_luts(&self) -> Option<[[u8; 256]; 3]> {
        let (Self::Levels { channels: Some(ch), .. } | Self::Curves { channels: Some(ch), .. }) = self else { return None };
        let main = self.channel(0).lut()?;
        Some(std::array::from_fn(|c| {
            let own = ch[c].channel(0).lut().unwrap_or(std::array::from_fn(|v| v as u8));
            std::array::from_fn(|v| main[own[v] as usize])
        }))
    }

    /// The same value for every channel, for tone adjustments.
    fn lut(&self) -> Option<[u8; 256]> {
        let f: Box<dyn Fn(f32) -> f32> = match *self {
            Self::BrightnessContrast { brightness, contrast } => {
                // Brightness bends the midtones (keeps black and white), contrast pivots on grey.
                let gamma = 2f32.powf(-brightness / 100.0);
                let k = if contrast >= 0.0 { 1.0 + contrast / 50.0 } else { 1.0 + contrast / 100.0 };
                Box::new(move |v| (0.5 + (v.powf(gamma) - 0.5) * k).clamp(0.0, 1.0))
            }
            Self::Levels { in_black, in_white, gamma, out_black, out_white, .. } => {
                let (ib, iw) = (in_black as f32 / 255.0, (in_white.max(in_black.saturating_add(1))) as f32 / 255.0);
                let (ob, ow) = (out_black as f32 / 255.0, out_white as f32 / 255.0);
                let g = gamma.clamp(0.1, 9.99);
                Box::new(move |v| {
                    let t = ((v - ib) / (iw - ib)).clamp(0.0, 1.0).powf(1.0 / g);
                    ob + t * (ow - ob)
                })
            }
            Self::Curves { ref points, .. } => {
                let curve = curve_table(points);
                return Some(curve);
            }
            Self::Threshold { level } => {
                let l = level as f32 / 255.0;
                Box::new(move |v| if v >= l { 1.0 } else { 0.0 })
            }
            Self::Posterize { levels } => {
                let n = levels.max(2) as f32 - 1.0;
                Box::new(move |v| (v * n).round() / n)
            }
            Self::Invert => Box::new(|v| 1.0 - v),
            Self::HueSaturation { .. } | Self::Desaturate | Self::ChannelLut(_) => return None,
        };
        Some(std::array::from_fn(|i| (f(i as f32 / 255.0) * 255.0).round().clamp(0.0, 255.0) as u8))
    }

    /// A per-pixel function equivalent to this adjustment.
    pub fn pixel_fn(&self) -> impl Fn([u8; 4]) -> [u8; 4] + Sync + use<> {
        let luts = self.channel_luts();
        let lut = self.lut();
        let this = self.clone();
        move |p: [u8; 4]| {
            if let Some(t) = &luts {
                return [t[0][p[0] as usize], t[1][p[1] as usize], t[2][p[2] as usize], p[3]];
            }
            if let Some(lut) = &lut {
                return match this {
                    // Threshold works on luminance, producing black or white.
                    Adjustment::Threshold { .. } => {
                        let v = lut[luma(p) as usize];
                        [v, v, v, p[3]]
                    }
                    _ => [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize], p[3]],
                };
            }
            match &this {
                Adjustment::ChannelLut(t) => [t[0][p[0] as usize], t[1][p[1] as usize], t[2][p[2] as usize], p[3]],
                Adjustment::Desaturate => {
                    // Photoshop's Desaturate: HSL lightness, (max + min) / 2.
                    let v = ((p[0].max(p[1]).max(p[2]) as u16 + p[0].min(p[1]).min(p[2]) as u16 + 1) / 2) as u8;
                    [v, v, v, p[3]]
                }
                &Adjustment::HueSaturation { hue, saturation, lightness } => {
                    let rgb = [p[0], p[1], p[2]].map(|c| c as f32 / 255.0);
                    let mut hsv = Hsv::from_srgb(rgb);
                    hsv.h = (hsv.h + hue).rem_euclid(360.0);
                    hsv.s = (hsv.s * (1.0 + saturation / 100.0)).clamp(0.0, 1.0);
                    let mut c = hsv.to_srgb();
                    let l = lightness / 100.0;
                    for v in &mut c {
                        *v = if l >= 0.0 { *v + (1.0 - *v) * l } else { *v * (1.0 + l) };
                    }
                    let [r, g, b] = c.map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8);
                    [r, g, b, p[3]]
                }
                _ => p,
            }
        }
    }
}

/// Per-channel histograms (R, G, B) of the selected (or all) non-transparent pixels.
pub fn channel_histograms(grid: &TileGrid, sel: Option<&Selection>) -> [[u32; 256]; 3] {
    let mut h = [[0u32; 256]; 3];
    for (tx, ty, tile) in grid.iter() {
        if sel.is_some_and(|s| s.tile_is_empty(tx, ty)) {
            continue;
        }
        for (i, p) in tile.data().chunks_exact(4).enumerate() {
            if p[3] == 0 {
                continue;
            }
            if let Some(s) = sel
                && s.get(tx * TILE_SIZE + i as u32 % TILE_SIZE, ty * TILE_SIZE + i as u32 / TILE_SIZE) < 128
            {
                continue;
            }
            for c in 0..3 {
                h[c][p[c] as usize] += 1;
            }
        }
    }
    h
}

/// Levels that stretch a histogram so the darkest/brightest 0.1% clip to black/white.
fn stretch(h: &[u32; 256]) -> [u8; 256] {
    let total: u32 = h.iter().sum();
    let clip = (total as f32 * 0.001) as u32;
    let mut acc = 0;
    let lo = h.iter().position(|&v| { acc += v; acc > clip }).unwrap_or(0);
    acc = 0;
    let hi = 255 - h.iter().rev().position(|&v| { acc += v; acc > clip }).unwrap_or(0);
    if hi <= lo {
        return std::array::from_fn(|i| i as u8);
    }
    std::array::from_fn(|i| (((i as f32 - lo as f32) / (hi - lo) as f32).clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Auto Tone: stretches each channel on its own (also neutralises casts, like Photoshop's).
pub fn auto_tone(grid: &TileGrid, sel: Option<&Selection>) -> Adjustment {
    let h = channel_histograms(grid, sel);
    Adjustment::ChannelLut(Box::new([stretch(&h[0]), stretch(&h[1]), stretch(&h[2])]))
}

/// Auto Contrast: one stretch for all channels (keeps colours, adjusts contrast only).
pub fn auto_contrast(grid: &TileGrid, sel: Option<&Selection>) -> Adjustment {
    let h = channel_histograms(grid, sel);
    let combined: [u32; 256] = std::array::from_fn(|i| h[0][i] + h[1][i] + h[2][i]);
    let t = stretch(&combined);
    Adjustment::ChannelLut(Box::new([t, t, t]))
}

/// Rec. 601 luma, like Photoshop's grayscale conversion for Threshold.
pub fn luma(p: [u8; 4]) -> u8 {
    ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114 + 500) / 1000) as u8
}

/// Smooth curve through the control points (monotone cubic, so it never overshoots between
/// points). Inputs before the first / after the last point clamp to those points' outputs.
pub fn curve_table(points: &[(u8, u8)]) -> [u8; 256] {
    let mut pts: Vec<(f32, f32)> = points.iter().map(|&(x, y)| (x as f32, y as f32)).collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|a, b| a.0 == b.0);
    if pts.len() < 2 {
        return std::array::from_fn(|i| i as u8);
    }
    let n = pts.len();
    let d: Vec<f32> = (0..n - 1).map(|i| (pts[i + 1].1 - pts[i].1) / (pts[i + 1].0 - pts[i].0)).collect();
    // Fritsch-Carlson tangents.
    let mut m = vec![0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = if d[i - 1] * d[i] <= 0.0 { 0.0 } else { (d[i - 1] + d[i]) / 2.0 };
    }
    for i in 0..n - 1 {
        if d[i] == 0.0 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let (a, b) = (m[i] / d[i], m[i + 1] / d[i]);
            let s = a * a + b * b;
            if s > 9.0 {
                let t = 3.0 / s.sqrt();
                m[i] = t * a * d[i];
                m[i + 1] = t * b * d[i];
            }
        }
    }
    std::array::from_fn(|xi| {
        let x = xi as f32;
        if x <= pts[0].0 {
            return pts[0].1.round().clamp(0.0, 255.0) as u8;
        }
        if x >= pts[n - 1].0 {
            return pts[n - 1].1.round().clamp(0.0, 255.0) as u8;
        }
        let i = (0..n - 1).find(|&i| x <= pts[i + 1].0).unwrap_or(n - 2);
        let h = pts[i + 1].0 - pts[i].0;
        let t = (x - pts[i].0) / h;
        let (t2, t3) = (t * t, t * t * t);
        let y = (2.0 * t3 - 3.0 * t2 + 1.0) * pts[i].1
            + (t3 - 2.0 * t2 + t) * h * m[i]
            + (-2.0 * t3 + 3.0 * t2) * pts[i + 1].1
            + (t3 - t2) * h * m[i + 1];
        y.round().clamp(0.0, 255.0) as u8
    })
}

/// Applies a per-pixel function to `grid`, limited to `sel` (blended by coverage). Tiles with
/// nothing selected are shared, not copied. Runs tiles in parallel.
pub fn map_pixels(grid: &TileGrid, sel: Option<&Selection>, f: impl Fn([u8; 4]) -> [u8; 4] + Sync) -> TileGrid {
    map_pixels_xy(grid, sel, |_, _, p| f(p))
}

/// Like [`map_pixels`], but the function also gets the pixel's document coordinates.
pub fn map_pixels_xy(
    grid: &TileGrid,
    sel: Option<&Selection>,
    f: impl Fn(u32, u32, [u8; 4]) -> [u8; 4] + Sync,
) -> TileGrid {
    let tiles: Vec<(u32, u32, Arc<Tile>)> = grid.iter().map(|(x, y, t)| (x, y, t.clone())).collect();
    let done: Vec<(u32, u32, Arc<Tile>)> = tiles
        .into_par_iter()
        .map(|(tx, ty, tile)| {
            if sel.is_some_and(|s| s.tile_is_empty(tx, ty)) {
                return (tx, ty, tile);
            }
            let mut data = tile.data().to_vec();
            for (i, px) in data.chunks_exact_mut(4).enumerate() {
                let p: [u8; 4] = px.try_into().expect("4 bytes");
                if p[3] == 0 {
                    continue;
                }
                let (x, y) = (tx * TILE_SIZE + i as u32 % TILE_SIZE, ty * TILE_SIZE + i as u32 / TILE_SIZE);
                let mut out = f(x, y, p);
                if let Some(s) = sel {
                    let m = s.get(x, y) as u32;
                    if m == 0 {
                        continue;
                    }
                    if m < 255 {
                        for c in 0..4 {
                            out[c] = ((out[c] as u32 * m + p[c] as u32 * (255 - m) + 127) / 255) as u8;
                        }
                    }
                }
                px.copy_from_slice(&out);
            }
            (tx, ty, Arc::new(Tile::new(data.into_boxed_slice())))
        })
        .collect();
    let mut out = TileGrid::empty(grid.width(), grid.height());
    for (x, y, t) in done {
        out.set_tile(x, y, Some(t));
    }
    out
}

pub fn apply(grid: &TileGrid, adj: &Adjustment, sel: Option<&Selection>) -> TileGrid {
    map_pixels(grid, sel, adj.pixel_fn())
}

/// Luminance histogram of the selected (or all) non-transparent pixels, for Levels/Curves.
pub fn histogram(grid: &TileGrid, sel: Option<&Selection>) -> [u32; 256] {
    let mut h = [0u32; 256];
    for (tx, ty, tile) in grid.iter() {
        if sel.is_some_and(|s| s.tile_is_empty(tx, ty)) {
            continue;
        }
        for (i, p) in tile.data().chunks_exact(4).enumerate() {
            if p[3] == 0 {
                continue;
            }
            if let Some(s) = sel {
                let (x, y) = (tx * TILE_SIZE + i as u32 % TILE_SIZE, ty * TILE_SIZE + i as u32 / TILE_SIZE);
                if s.get(x, y) < 128 {
                    continue;
                }
            }
            h[luma([p[0], p[1], p[2], p[3]]) as usize] += 1;
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(adj: Adjustment, p: [u8; 4]) -> [u8; 4] {
        adj.pixel_fn()(p)
    }

    #[test]
    fn invert_threshold_posterize_desaturate() {
        assert_eq!(px(Adjustment::Invert, [0, 100, 255, 7]), [255, 155, 0, 7]);
        assert_eq!(px(Adjustment::Threshold { level: 128 }, [200, 200, 200, 255]), [255, 255, 255, 255]);
        assert_eq!(px(Adjustment::Threshold { level: 128 }, [20, 20, 200, 255]), [0, 0, 0, 255]);
        assert_eq!(px(Adjustment::Posterize { levels: 2 }, [100, 130, 255, 255]), [0, 255, 255, 255]);
        assert_eq!(px(Adjustment::Desaturate, [255, 0, 0, 255]), [128, 128, 128, 255]);
    }

    #[test]
    fn levels_maps_points_and_identity_is_identity() {
        let id = Adjustment::levels();
        for v in [0u8, 1, 77, 128, 254, 255] {
            assert_eq!(px(id.clone(), [v, v, v, 255])[0], v);
        }
        let l = Adjustment::Levels { in_black: 50, in_white: 200, gamma: 1.0, out_black: 0, out_white: 255, channels: None };
        let p = px(l.clone(), [50, 200, 125, 255]);
        // 125 lands exactly on 127.5, so either neighbour is right.
        assert!(p[0] == 0 && p[1] == 255 && (127..=128).contains(&p[2]), "{p:?}");
        let dark = Adjustment::Levels { in_black: 0, in_white: 255, gamma: 0.5, out_black: 0, out_white: 255, channels: None };
        assert!(px(dark, [128, 0, 0, 255])[0] < 100);
    }

    #[test]
    fn per_channel_levels_and_curves() {
        // Red's own Levels darken only red; the composite then applies to all three.
        let red = Adjustment::Levels { in_black: 0, in_white: 255, gamma: 1.0, out_black: 0, out_white: 100, channels: None };
        let l = Adjustment::levels().with_channel(1, red.clone());
        assert_eq!(px(l.clone(), [255, 255, 255, 255]), [100, 255, 255, 255]);
        assert_eq!(l.channel(1), red);
        assert_eq!(l.channel(2), Adjustment::levels());
        let both = l.with_channel(0, Adjustment::Levels { in_black: 0, in_white: 255, gamma: 1.0, out_black: 0, out_white: 200, channels: None });
        assert_eq!(px(both.clone(), [255, 255, 255, 255]), [78, 200, 200, 255], "channel first, then the composite");
        // Undoing the channel edit drops the per-channel settings again.
        assert!(matches!(both.with_channel(1, Adjustment::levels()), Adjustment::Levels { channels: None, out_white: 200, .. }));

        let blue = Adjustment::Curves { points: vec![(0, 255), (255, 0)], channels: None };
        let c = Adjustment::curves().with_channel(3, blue);
        assert_eq!(px(c, [10, 20, 30, 255]), [10, 20, 225, 255]);
    }

    #[test]
    fn curves_pass_through_points_and_stay_monotone() {
        let t = curve_table(&[(0, 0), (64, 100), (192, 220), (255, 255)]);
        assert_eq!((t[0], t[64], t[192], t[255]), (0, 100, 220, 255));
        assert!(t.windows(2).all(|w| w[1] >= w[0]));
        let id = curve_table(&[(0, 0), (255, 255)]);
        assert!(id.iter().enumerate().all(|(i, &v)| v as usize == i));
        // Clamps outside the points.
        let c = curve_table(&[(30, 10), (200, 240)]);
        assert_eq!((c[0], c[255]), (10, 240));
    }

    #[test]
    fn hue_saturation() {
        let shift = Adjustment::HueSaturation { hue: 120.0, saturation: 0.0, lightness: 0.0 };
        assert_eq!(px(shift, [255, 0, 0, 255]), [0, 255, 0, 255]);
        let grey = Adjustment::HueSaturation { hue: 0.0, saturation: -100.0, lightness: 0.0 };
        let p = px(grey, [200, 50, 50, 255]);
        assert!(p[0] == p[1] && p[1] == p[2]);
        let white = Adjustment::HueSaturation { hue: 0.0, saturation: 0.0, lightness: 100.0 };
        assert_eq!(px(white, [10, 20, 30, 255]), [255, 255, 255, 255]);
    }

    #[test]
    fn brightness_contrast_extremes() {
        let id = Adjustment::BrightnessContrast { brightness: 0.0, contrast: 0.0 };
        assert_eq!(px(id, [37, 128, 220, 255]), [37, 128, 220, 255]);
        let bright = Adjustment::BrightnessContrast { brightness: 100.0, contrast: 0.0 };
        let p = px(bright, [0, 128, 255, 255]);
        assert!(p[0] == 0 && p[1] > 160 && p[2] == 255, "{p:?}");
    }

    #[test]
    fn selection_limits_and_unselected_tiles_are_shared() {
        let grid = TileGrid::from_rgba8(600, 10, &[100, 100, 100, 255].repeat(6000));
        let sel = Selection::rect(600, 10, 0.0, 0.0, 10.0, 10.0);
        let out = apply(&grid, &Adjustment::Invert, Some(&sel));
        assert_eq!(out.pixel(5, 5), [155, 155, 155, 255]);
        assert_eq!(out.pixel(50, 5), [100, 100, 100, 255]);
        let id = |g: &TileGrid, x| g.tile(x, 0).unwrap().id();
        assert_eq!(id(&out, 2), id(&grid, 2), "untouched tile shared");
        assert_ne!(id(&out, 0), id(&grid, 0));
    }

    #[test]
    fn auto_contrast_stretches_to_full_range() {
        let px: Vec<u8> = (0..256u32).flat_map(|i| { let v = (60 + i * 100 / 255) as u8; [v, v, v, 255] }).collect();
        let g = TileGrid::from_rgba8(256, 1, &px);
        let out = apply(&g, &auto_contrast(&g, None), None);
        assert_eq!((out.pixel(0, 0)[0], out.pixel(255, 0)[0]), (0, 255));
        // Auto Tone fixes a colour cast: a red-tinted grey ramp becomes neutral.
        let tinted: Vec<u8> = (0..256u32).flat_map(|i| { let v = (i / 2) as u8; [v.saturating_add(100), v, v, 255] }).collect();
        let g = TileGrid::from_rgba8(256, 1, &tinted);
        let p = apply(&g, &auto_tone(&g, None), None).pixel(128, 0);
        assert!((p[0] as i32 - p[1] as i32).abs() <= 3, "{p:?}");
    }

    #[test]
    fn histogram_counts_visible_pixels() {
        let mut grid = TileGrid::from_rgba8(4, 1, &[0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 9, 9, 9, 0]);
        grid.set_pixel(3, 0, [9, 9, 9, 0]);
        let h = histogram(&grid, None);
        assert_eq!((h[0], h[255], h.iter().sum::<u32>()), (1, 2, 3));
    }
}
