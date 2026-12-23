//! Window geometry and coordinate mapping. Pure: no Windows calls.
//! All values are physical pixels unless they say "dips".
use mirror_core::Point;

pub const SCREEN_W: f32 = 1206.0;
pub const SCREEN_H: f32 = 2622.0;
/// Height over width of the screen, until a picture says otherwise.
pub const ASPECT: f32 = SCREEN_H / SCREEN_W;
pub const SHADOW_DIP: f32 = 12.0;
pub const BAR_DIP: f32 = 38.0;
pub const GAP_DIP: f32 = 6.0;
/// Exponent and stretch of the continuous ("squircle") corner. The shader uses the same.
pub const CORNER_N: f32 = 2.5;
pub const CORNER_EXT: f32 = 1.28;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Size {
    Smaller,
    Actual,
    Larger,
}

impl Size {
    pub fn screen_width_dip(self) -> f32 {
        match self {
            Size::Smaller => 290.0,
            Size::Actual => 344.0,
            Size::Larger => 410.0,
        }
    }
}

/// Window sizes are steps of 8 % around the actual size.
pub const ZOOM_MIN: i32 = -5;
pub const ZOOM_MAX: i32 = 8;

pub fn zoom_width_dip(step: i32) -> f32 {
    Size::Actual.screen_width_dip() * 1.08f32.powi(step)
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// DPI scale of the monitor.
    pub scale: f32,
    pub screen_w: f32,
    pub screen_h: f32,
    pub bezel: f32,
    pub radius: f32,
    pub margin: f32,
    /// Clockwise radians the phone is turned on screen.
    pub angle: f32,
    pub win_w: i32,
    pub win_h: i32,
    /// Centre of the phone inside the window.
    pub cx: f32,
    pub cy: f32,
    pub bar: Rect,
}

impl Layout {
    /// `screen_w` is the on-screen width of the phone's (portrait) screen in pixels.
    #[cfg(test)]
    pub fn new(screen_w: f32, dpi_scale: f32, angle: f32) -> Self {
        Self::shaped(ASPECT, screen_w, dpi_scale, angle)
    }

    /// The same for a screen with another `aspect` (height over width).
    pub fn shaped(aspect: f32, screen_w: f32, dpi_scale: f32, angle: f32) -> Self {
        let screen_h = screen_w * aspect;
        let bezel = (screen_w * 0.028).round();
        let radius = screen_w * 62.0 / 402.0;
        let margin = (SHADOW_DIP * dpi_scale).round();
        let (bw, bh) = bbox(screen_w + 2.0 * bezel, screen_h + 2.0 * bezel, angle);
        let bar_h = (BAR_DIP * dpi_scale).round();
        let gap = (GAP_DIP * dpi_scale).round();
        let bar_w = bw.max(260.0 * dpi_scale);
        let win_w = (bar_w + 2.0 * margin).ceil() as i32;
        let win_h = (margin + bar_h + gap + bh + margin).ceil() as i32;
        let cx = win_w as f32 / 2.0;
        let cy = margin + bar_h + gap + bh / 2.0;
        let bar = Rect { x: cx - bar_w / 2.0, y: margin, w: bar_w, h: bar_h };
        Layout { scale: dpi_scale, screen_w, screen_h, bezel, radius, margin, angle, win_w, win_h, cx, cy, bar }
    }

    /// Screen width for a size, shrunk so the window fits the work area.
    pub fn fit_width(aspect: f32, width_dip: f32, dpi_scale: f32, angle: f32, work_w: f32, work_h: f32) -> f32 {
        // Another shape gets the same area: an iPad as wide as a phone would be tiny.
        let mut w = width_dip * dpi_scale * (ASPECT / aspect).sqrt();
        for _ in 0..4 {
            let l = Layout::shaped(aspect, w, dpi_scale, angle);
            let k = (work_w / l.win_w as f32).min(work_h / l.win_h as f32);
            if k >= 1.0 {
                break;
            }
            w = (w * k * 0.995).floor();
        }
        w.round()
    }

    /// Move the whole picture onto a bigger canvas, keeping it centred.
    pub fn on_canvas(mut self, win_w: i32, win_h: i32) -> Self {
        let (dx, dy) = (win_w as f32 / 2.0 - self.cx, win_h as f32 / 2.0 - self.cy);
        self.cx += dx;
        self.cy += dy;
        self.bar.x += dx;
        self.bar.y += dy;
        (self.win_w, self.win_h) = (win_w, win_h);
        self
    }

    /// Window pixel -> position on the phone's native screen, 0..1 inside it.
    pub fn to_native(&self, x: f32, y: f32) -> (f32, f32) {
        let (dx, dy) = self.unrotate(x - self.cx, y - self.cy);
        (dx / self.screen_w + 0.5, dy / self.screen_h + 0.5)
    }

    /// A window-space movement expressed in native screen axes (pixels).
    pub fn unrotate(&self, x: f32, y: f32) -> (f32, f32) {
        let (s, c) = self.angle.sin_cos();
        (x * c + y * s, -x * s + y * c)
    }

    pub fn on_screen(&self, x: f32, y: f32) -> bool {
        let (dx, dy) = self.unrotate(x - self.cx, y - self.cy);
        corner_sdf(dx, dy, self.screen_w / 2.0, self.screen_h / 2.0, self.radius) <= 0.0
    }

    /// Outline of the phone body grown by the shadow margin, in window pixels (for the window region).
    pub fn outline(&self) -> Vec<(i32, i32)> {
        let grow = self.bezel + self.margin;
        let (hw, hh) = (self.screen_w / 2.0 + grow, self.screen_h / 2.0 + grow);
        let r = ((self.radius + grow) * CORNER_EXT).min(hw).min(hh);
        let (s, c) = self.angle.sin_cos();
        let mut out = Vec::new();
        // Quadrants clockwise from bottom right.
        for (q, sx, sy) in [(0, 1.0f32, 1.0f32), (1, -1.0, 1.0), (2, -1.0, -1.0), (3, 1.0, -1.0)] {
            for i in 0..=16 {
                let t = (q as f32 + i as f32 / 16.0) * std::f32::consts::FRAC_PI_2;
                let (ts, tc) = t.sin_cos();
                let x = sx * (hw - r + r * tc.abs().powf(2.0 / CORNER_N));
                let y = sy * (hh - r + r * ts.abs().powf(2.0 / CORNER_N));
                out.push(((self.cx + x * c - y * s).round() as i32, (self.cy + x * s + y * c).round() as i32));
            }
        }
        out
    }
}

pub fn corner_sdf(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let ext = (r * CORNER_EXT).min(hw).min(hh);
    let (qx, qy) = (x.abs() - (hw - ext), y.abs() - (hh - ext));
    if qx > 0.0 && qy > 0.0 {
        (qx.powf(CORNER_N) + qy.powf(CORNER_N)).powf(1.0 / CORNER_N) - ext
    } else {
        qx.max(qy) - ext
    }
}

fn bbox(w: f32, h: f32, angle: f32) -> (f32, f32) {
    let (s, c) = angle.sin_cos();
    // Snap away float noise so 90 degrees gives exact sizes.
    let snap = |v: f32| (v * 100.0).round() / 100.0;
    (snap(w * c.abs() + h * s.abs()), snap(w * s.abs() + h * c.abs()))
}

/// The part of a decoded picture that is the phone's screen. The decoder pads to its
/// coding block size (1216x2656 for 1206x2622) with black on the right and bottom. `screen` is what
/// the phone says its size is, upright.
pub fn visible(w: u32, h: u32, screen: Option<(u32, u32)>) -> (u32, u32) {
    let turned = |(short, long): (u32, u32)| if w > h { (long, short) } else { (short, long) };
    // Only padding is cut off: a size that does not belong to this picture would crop it.
    let fits = |&(sw, sh): &(u32, u32)| (sw..sw + 64).contains(&w) && (sh..sh + 64).contains(&h);
    let known = [screen, Some((SCREEN_W as u32, SCREEN_H as u32))];
    let (w, h) = known.into_iter().flatten().map(turned).find(fits).unwrap_or((w, h));
    (w & !1, h & !1)
}

/// Normalised native position -> wire coordinates, clamped to the screen.
pub fn point(x: f32, y: f32) -> Point {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
    Point { x: q(x), y: q(y) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_and_centre_map_in_every_rotation() {
        for deg in [0.0f32, 90.0, 180.0, 270.0] {
            let l = Layout::new(360.0, 1.0, deg.to_radians());
            let (x, y) = l.to_native(l.cx, l.cy);
            assert_eq!(point(x, y), Point { x: 32768, y: 32768 });
            // Native top-left, rotated clockwise into the window, maps back to (0,0).
            let (s, c) = deg.to_radians().sin_cos();
            let (dx, dy) = (-l.screen_w / 2.0, -l.screen_h / 2.0);
            let (x, y) = l.to_native(l.cx + dx * c - dy * s, l.cy + dx * s + dy * c);
            assert!(x.abs() < 1e-3 && y.abs() < 1e-3, "{deg}: {x} {y}");
        }
    }

    #[test]
    fn landscape_swaps_the_window_shape_and_top_of_view_is_native_side() {
        let p = Layout::new(360.0, 1.0, 0.0);
        let l = Layout::new(360.0, 1.0, 90f32.to_radians());
        assert!(p.win_h > p.win_w && l.win_w > l.win_h);
        // Turned 90 clockwise: the top of the view is the native left edge.
        let (x, _) = l.to_native(l.cx, l.cy - l.screen_w / 2.0 + 1.0);
        assert!(x < 0.01);
    }

    #[test]
    fn rounded_corner_is_not_part_of_the_screen() {
        let l = Layout::new(360.0, 1.0, 0.0);
        assert!(!l.on_screen(l.cx - 179.0, l.cy - l.screen_h / 2.0 + 1.0));
        assert!(l.on_screen(l.cx, l.cy - l.screen_h / 2.0 + 1.0));
    }

    #[test]
    fn window_corner_is_outside_the_click_region() {
        let l = Layout::new(360.0, 1.0, 0.0);
        let min_sum = l.outline().iter().map(|p| p.0 + p.1).min().unwrap();
        assert!(min_sum > 40);
        assert!(l.outline().iter().all(|p| p.0 >= 0 && p.0 <= l.win_w && p.1 >= 0 && p.1 <= l.win_h));
    }

    #[test]
    fn fits_a_small_work_area() {
        let w = Layout::fit_width(ASPECT, Size::Larger.screen_width_dip(), 1.5, 0.0, 1920.0, 1032.0);
        assert!(Layout::new(w, 1.5, 0.0).win_h <= 1032);
    }

    #[test]
    fn decoder_padding_is_cropped() {
        assert_eq!(visible(1216, 2656, None), (1206, 2622));
        assert_eq!(visible(2656, 1216, None), (2622, 1206));
        assert_eq!(visible(590, 1280, None), (590, 1280));
    }

    #[test]
    fn other_iphones_are_shown_whole() {
        // 16 Pro Max: used to be cut down to 1206x2622.
        assert_eq!(visible(1328, 2896, Some((1320, 2868))), (1320, 2868));
        assert_eq!(visible(2896, 1328, Some((1320, 2868))), (2868, 1320));
        assert_eq!(visible(1328, 2896, None), (1328, 2896), "a black edge, but nothing missing");
        assert_eq!(visible(1216, 2656, Some((1179, 2000))), (1206, 2622), "a size that cannot be right");
    }

    #[test]
    fn another_screen_shape_is_not_stretched() {
        let aspect = 2752.0 / 2064.0;
        let w = Layout::fit_width(aspect, Size::Actual.screen_width_dip(), 1.0, 0.0, 4000.0, 3000.0);
        let l = Layout::shaped(aspect, w, 1.0, 0.0);
        assert!((l.screen_h / l.screen_w - aspect).abs() < 1e-3);
        let phone = Layout::new(Size::Actual.screen_width_dip(), 1.0, 0.0);
        let area = |l: &Layout| l.screen_w * l.screen_h;
        assert!((area(&l) / area(&phone) - 1.0).abs() < 0.02);
    }

    #[test]
    fn points_clamp() {
        assert_eq!(point(-1.0, 2.0), Point { x: 0, y: 65535 });
    }
}
