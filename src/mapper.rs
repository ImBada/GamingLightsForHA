//! Turns per-frame analysis into a smoothed light command (color or white, plus brightness).

use std::time::{Duration, Instant};

use crate::analyze::Analysis;
use crate::color::{cct_kelvin, hsv_to_rgb, linear_to_srgb, rgb_to_hsv};

/// Device limits from the strip spec (Gledopto GL-C-008P: 158..500 mired).
pub const MIN_KELVIN: u16 = 2000;
pub const MAX_KELVIN: u16 = 6329;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightTarget {
    Color { rgb: [u8; 3], brightness: u8 },
    White { kelvin: u16, brightness: u8 },
}

impl LightTarget {
    pub fn brightness(&self) -> u8 {
        match *self {
            LightTarget::Color { brightness, .. } | LightTarget::White { brightness, .. } => brightness,
        }
    }

    /// Approximate on-screen preview color (full value, brightness not applied).
    pub fn preview_rgb(&self) -> [u8; 3] {
        match *self {
            LightTarget::Color { rgb, .. } => rgb,
            LightTarget::White { kelvin, .. } => kelvin_preview(kelvin),
        }
    }

    /// Whether moving from `self` to `other` is big enough to be worth a Zigbee command.
    pub fn differs_noticeably(&self, other: &LightTarget) -> bool {
        const COLOR_STEP: i32 = 8;
        const KELVIN_STEP: i32 = 120;
        const BRIGHTNESS_STEP: i32 = 4;
        let db = (self.brightness() as i32 - other.brightness() as i32).abs();
        match (self, other) {
            (LightTarget::Color { rgb: a, .. }, LightTarget::Color { rgb: b, .. }) => {
                db >= BRIGHTNESS_STEP || (0..3).any(|i| (a[i] as i32 - b[i] as i32).abs() >= COLOR_STEP)
            }
            (LightTarget::White { kelvin: a, .. }, LightTarget::White { kelvin: b, .. }) => {
                db >= BRIGHTNESS_STEP || (*a as i32 - *b as i32).abs() >= KELVIN_STEP
            }
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapperParams {
    /// 0..=100; 0 keeps the picture's saturation.
    pub saturation_boost: u8,
    /// Brightness range in percent (1..=100).
    pub min_brightness: u8,
    pub max_brightness: u8,
    /// Follow on-screen brightness; otherwise always use `max_brightness`.
    pub follow_brightness: bool,
    /// Use the white (CCT) channels for washed-out scenes.
    pub white_for_gray: bool,
    /// 0..=100; 100 reacts almost immediately, 0 is very slow.
    pub responsiveness: u8,
}

/// Saturation below which a scene switches to white, and above which it switches back.
const WHITE_ENTER: f32 = 0.10;
const WHITE_EXIT: f32 = 0.18;
const MODE_DWELL: Duration = Duration::from_secs(2);

pub struct Mapper {
    /// Smoothed chroma (linear RGB normalized to max channel 1).
    chroma: Option<[f32; 3]>,
    /// Smoothed mean luminance.
    luminance: f32,
    white: bool,
    mode_since: Instant,
    last: Option<Instant>,
}

impl Mapper {
    pub fn new(now: Instant) -> Self {
        Self { chroma: None, luminance: 0.0, white: false, mode_since: now, last: None }
    }

    pub fn update(&mut self, a: &Analysis, p: &MapperParams, now: Instant) -> LightTarget {
        let first = self.last.is_none();
        let dt = self.last.map_or(1.0, |t| now.duration_since(t).as_secs_f32());
        self.last = Some(now);
        let r = p.responsiveness.min(100) as f32 / 100.0;
        let tau = 0.05 + (1.0 - r).powi(2) * 1.5;
        let alpha = 1.0 - (-dt / tau).exp();

        let max = a.color.iter().cloned().fold(0.0f32, f32::max);
        // Very dark pixels carry no reliable hue: keep the previous one.
        if max > 0.002 {
            let new = a.color.map(|c| c / max);
            self.chroma = Some(match self.chroma {
                Some(old) => std::array::from_fn(|i| old[i] + (new[i] - old[i]) * alpha),
                None => new,
            });
        }
        self.luminance = if first { a.luminance } else { self.luminance + (a.luminance - self.luminance) * alpha };

        let brightness = brightness_for(self.luminance, p);
        let chroma = self.chroma.unwrap_or([1.0, 1.0, 1.0]);

        // Saturation is judged in sRGB, which matches how the picture looks.
        let (h, s, _) = rgb_to_hsv(chroma.map(linear_to_srgb));
        let boost = 1.0 + p.saturation_boost.min(100) as f32 / 100.0 * 1.5;
        let s = (s * boost).min(1.0);

        if !p.white_for_gray {
            self.white = false;
        } else if first || now.duration_since(self.mode_since) >= MODE_DWELL {
            let want_white = if self.white { s < WHITE_EXIT } else { s < WHITE_ENTER };
            if want_white != self.white {
                self.white = want_white;
                self.mode_since = now;
            }
        }

        if self.white {
            let k = cct_kelvin(chroma).unwrap_or(4000.0);
            let k = (k / 50.0).round() * 50.0;
            LightTarget::White { kelvin: (k as u16).clamp(MIN_KELVIN, MAX_KELVIN), brightness }
        } else {
            let rgb = hsv_to_rgb(h, s, 1.0).map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8);
            LightTarget::Color { rgb, brightness }
        }
    }
}

/// Maps mean scene luminance to HA brightness (1..=255).
fn brightness_for(luminance: f32, p: &MapperParams) -> u8 {
    let lo = p.min_brightness.clamp(1, 100) as f32;
    let hi = (p.max_brightness.clamp(1, 100) as f32).max(lo);
    let level = if p.follow_brightness {
        // Perceptual level; a typical bright game scene (~0.7) already reaches the maximum.
        (luminance.max(0.0).powf(1.0 / 2.2) / 0.7).min(1.0)
    } else {
        1.0
    };
    let pct = lo + (hi - lo) * level;
    ((pct / 100.0 * 255.0).round() as u8).max(1)
}

/// Rough sRGB look of a color temperature, for the UI preview only.
fn kelvin_preview(k: u16) -> [u8; 3] {
    let t = ((k.clamp(MIN_KELVIN, MAX_KELVIN) - MIN_KELVIN) as f32) / (MAX_KELVIN - MIN_KELVIN) as f32;
    let warm = [255.0, 147.0, 44.0];
    let cool = [235.0, 238.0, 255.0];
    std::array::from_fn(|i| (warm[i] + (cool[i] - warm[i]) * t) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> MapperParams {
        MapperParams {
            saturation_boost: 0,
            min_brightness: 10,
            max_brightness: 100,
            follow_brightness: true,
            white_for_gray: true,
            responsiveness: 100,
        }
    }

    fn analysis(color: [f32; 3]) -> Analysis {
        Analysis { color, luminance: crate::color::luminance(color) }
    }

    #[test]
    fn saturated_color_goes_out_as_rgb() {
        let t0 = Instant::now();
        let mut m = Mapper::new(t0);
        let out = m.update(&analysis([0.8, 0.05, 0.0]), &params(), t0);
        match out {
            LightTarget::Color { rgb, .. } => assert!(rgb[0] == 255 && rgb[2] < 10, "{rgb:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gray_switches_to_white_and_back_with_hysteresis() {
        let t0 = Instant::now();
        let mut m = Mapper::new(t0);
        let p = params();
        assert!(matches!(m.update(&analysis([0.5, 0.5, 0.5]), &p, t0), LightTarget::White { .. }));
        // A colorful frame right away does not flip back (dwell time).
        let t1 = t0 + Duration::from_millis(500);
        assert!(matches!(m.update(&analysis([0.9, 0.1, 0.1]), &p, t1), LightTarget::White { .. }));
        let t2 = t0 + Duration::from_secs(3);
        assert!(matches!(m.update(&analysis([0.9, 0.1, 0.1]), &p, t2), LightTarget::Color { .. }));
    }

    #[test]
    fn white_mode_off_keeps_rgb() {
        let t0 = Instant::now();
        let mut m = Mapper::new(t0);
        let p = MapperParams { white_for_gray: false, ..params() };
        assert!(matches!(m.update(&analysis([0.5, 0.5, 0.5]), &p, t0), LightTarget::Color { .. }));
    }

    #[test]
    fn brightness_range_is_respected() {
        let p = params();
        assert_eq!(brightness_for(0.0, &p), 26); // 10%
        assert_eq!(brightness_for(1.0, &p), 255);
        let fixed = MapperParams { follow_brightness: false, max_brightness: 50, ..p };
        assert_eq!(brightness_for(0.0, &fixed), 128);
        let tiny = MapperParams { min_brightness: 1, ..p };
        assert!(brightness_for(0.0, &tiny) >= 1);
    }

    #[test]
    fn dark_frame_keeps_previous_hue() {
        let t0 = Instant::now();
        let mut m = Mapper::new(t0);
        let p = params();
        m.update(&analysis([0.0, 0.0, 0.7]), &p, t0);
        let out = m.update(&analysis([0.0, 0.0, 0.0]), &p, t0 + Duration::from_millis(500));
        match out {
            LightTarget::Color { rgb, brightness } => {
                assert!(rgb[2] == 255 && rgb[0] < 10, "{rgb:?}");
                assert!(brightness < 60, "{brightness}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn smoothing_moves_gradually() {
        let t0 = Instant::now();
        let mut m = Mapper::new(t0);
        let p = MapperParams { responsiveness: 40, white_for_gray: false, ..params() };
        m.update(&analysis([0.0, 0.0, 0.8]), &p, t0);
        let out = m.update(&analysis([0.8, 0.0, 0.0]), &p, t0 + Duration::from_millis(66));
        let LightTarget::Color { rgb, .. } = out else { panic!() };
        assert!(rgb[2] > rgb[0], "should still be mostly blue: {rgb:?}");
    }

    #[test]
    fn noticeable_difference() {
        let a = LightTarget::Color { rgb: [255, 0, 0], brightness: 100 };
        assert!(!a.differs_noticeably(&LightTarget::Color { rgb: [250, 3, 0], brightness: 102 }));
        assert!(a.differs_noticeably(&LightTarget::Color { rgb: [240, 0, 0], brightness: 100 }));
        assert!(a.differs_noticeably(&LightTarget::Color { rgb: [255, 0, 0], brightness: 110 }));
        assert!(a.differs_noticeably(&LightTarget::White { kelvin: 4000, brightness: 100 }));
    }
}
