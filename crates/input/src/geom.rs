//! Window <-> video picture <-> phone panel geometry.
//!
//! All window coordinates are physical pixels (winit's `PhysicalPosition`),
//! so DPI scaling never enters the math.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Aspect-fit a `cw` x `ch` picture into a `ww` x `wh` window, centered.
pub fn fit(ww: f64, wh: f64, cw: f64, ch: f64) -> Rect {
    if ww <= 0.0 || wh <= 0.0 || cw <= 0.0 || ch <= 0.0 {
        return Rect { x: 0.0, y: 0.0, w: ww.max(0.0), h: wh.max(0.0) };
    }
    let s = (ww / cw).min(wh / ch);
    let (w, h) = (cw * s, ch * s);
    Rect { x: (ww - w) / 2.0, y: (wh - h) / 2.0, w, h }
}

/// How the displayed picture is rotated relative to the phone panel's native
/// portrait orientation (clockwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    pub fn next(self) -> Self {
        match self {
            Rotation::R0 => Rotation::R90,
            Rotation::R90 => Rotation::R180,
            Rotation::R180 => Rotation::R270,
            Rotation::R270 => Rotation::R0,
        }
    }

    pub fn prev(self) -> Self {
        self.next().next().next()
    }

    pub fn degrees(self) -> u32 {
        match self {
            Rotation::R0 => 0,
            Rotation::R90 => 90,
            Rotation::R180 => 180,
            Rotation::R270 => 270,
        }
    }

    /// The panel edge at the bottom of the displayed picture: where Home and
    /// App Switcher swipes start. Upright that is the panel's bottom; turned
    /// for landscape it is a side (verified on an iPad, 2026-10-19: in
    /// landscape the swipe must come from that side and be flagged so).
    pub fn bottom_side(self) -> crate::Side {
        use crate::Side;
        match self.picture_to_panel(0.5, 1.0) {
            (_, y) if y >= 1.0 => Side::Bottom,
            (_, y) if y <= 0.0 => Side::Top,
            (x, _) if x <= 0.0 => Side::Left,
            _ => Side::Right,
        }
    }

    /// Point in the displayed picture (u, v in 0..1) -> panel (x, y in 0..1).
    pub fn picture_to_panel(self, u: f64, v: f64) -> (f64, f64) {
        match self {
            Rotation::R0 => (u, v),
            Rotation::R90 => (v, 1.0 - u),
            Rotation::R180 => (1.0 - u, 1.0 - v),
            Rotation::R270 => (1.0 - v, u),
        }
    }

    /// Inverse of [`picture_to_panel`](Self::picture_to_panel).
    pub fn panel_to_picture(self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Rotation::R0 => (x, y),
            Rotation::R90 => (1.0 - y, x),
            Rotation::R180 => (1.0 - x, 1.0 - y),
            Rotation::R270 => (y, 1.0 - x),
        }
    }

    /// This turn followed by `other` (quarter turns add up).
    pub fn then(self, other: Rotation) -> Rotation {
        let mut r = self;
        for _ in 0..other.degrees() / 90 {
            r = r.next();
        }
        r
    }

    pub fn sideways(self) -> bool {
        matches!(self, Rotation::R90 | Rotation::R270)
    }
}

/// A rectangle in whole pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Encoder padding (per dimension, in pixels) still taken for alignment
/// rather than a differently sized picture. Measured padding is at most 28
/// (iPhone 1320x2868 coded as 1328x2896).
pub const MAX_PADDING: u32 = 64;

/// What the stream's picture is, relative to the device's panel.
///
/// The panel size comes from lockdown, always portrait. The stream used to
/// be portrait too (landscape apps arrived sideways), but an iPad on iPadOS
/// 27 has been seen to send a landscape raster (1488x2266 panel coded as
/// 2272x1504) holding upright content. Its SPS has no conformance window,
/// so the visible part is inferred from the panel size; see [`infer`](Self::infer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    /// The real picture inside the decoded texture (top-left anchored as the
    /// encoder pads only right and bottom), texture pixels.
    pub visible: PixelRect,
    /// The source raster is the panel turned this far clockwise: how source
    /// points map to panel (touch) points. R0 when the raster is portrait
    /// like the panel.
    pub turn: Rotation,
    /// The visible size was matched to the panel's (plus alignment padding).
    /// False: a scaled or unexpected stream, sized by aspect or coded size.
    pub native: bool,
}

impl Source {
    /// Work out the visible picture from the portrait `panel` size and the
    /// decoder's `coded` size. `landscape_turn` is the panel -> raster turn
    /// assumed when the raster's orientation differs from the panel's: no
    /// metadata says which way round it is, so that is the caller's choice
    /// (a default, and a manual override). `None` for zero sizes.
    ///
    /// - Native stream (oriented panel fits the coded size with at most
    ///   [`MAX_PADDING`] spare): the panel size, oriented like the raster.
    /// - Scaled stream: the largest panel-shaped rectangle that fits, if
    ///   that leaves only padding; otherwise the whole coded picture (never
    ///   crop real content on a guess).
    pub fn infer(panel: (u32, u32), coded: (u32, u32), landscape_turn: Rotation) -> Option<Source> {
        let ((pw, ph), (cw, ch)) = (panel, coded);
        if pw == 0 || ph == 0 || cw == 0 || ch == 0 {
            return None;
        }
        // A square raster says nothing about orientation: keep the panel's.
        let flipped = cw != ch && (cw > ch) != (pw > ph);
        let (ow, oh) = if flipped { (ph, pw) } else { (pw, ph) };
        let turn = if flipped { landscape_turn } else { Rotation::R0 };
        let at = |w: u32, h: u32, native: bool| Source { visible: PixelRect { x: 0, y: 0, w, h }, turn, native };
        let padding_only = |w: u32, h: u32| w <= cw && h <= ch && cw - w <= MAX_PADDING && ch - h <= MAX_PADDING;
        if padding_only(ow, oh) {
            return Some(at(ow, oh, true));
        }
        let s = (cw as f64 / ow as f64).min(ch as f64 / oh as f64);
        let (w, h) = (((ow as f64 * s).round() as u32).clamp(1, cw), ((oh as f64 * s).round() as u32).clamp(1, ch));
        if padding_only(w, h) {
            return Some(at(w, h, false));
        }
        Some(at(cw, ch, false))
    }

    /// Size of the visible picture (source raster, before any view turn).
    pub fn size(&self) -> (u32, u32) {
        (self.visible.w, self.visible.h)
    }

    /// Texture coordinates of the visible picture, (u0, v0, u1, v1), for a
    /// `tex`-sized texture; clamped inside it. Full texture if `tex` is zero.
    pub fn uv(&self, tex: (u32, u32)) -> [f32; 4] {
        let (tw, th) = tex;
        if tw == 0 || th == 0 {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let f = |a: u32, n: u32| (a as f64 / n as f64).clamp(0.0, 1.0) as f32;
        let r = self.visible;
        [f(r.x, tw), f(r.y, th), f(r.x.saturating_add(r.w), tw), f(r.y.saturating_add(r.h), th)]
    }

    /// The visible rectangle for an NV12 read-back: inside `coded`, origin
    /// and size even (chroma is subsampled 2x2). `None` if nothing is left.
    pub fn nv12_rect(&self, coded: (u32, u32)) -> Option<PixelRect> {
        let r = self.visible;
        let x = (r.x + 1) & !1;
        let y = (r.y + 1) & !1;
        let right = r.x.saturating_add(r.w).min(coded.0);
        let bottom = r.y.saturating_add(r.h).min(coded.1);
        let w = right.saturating_sub(x) & !1;
        let h = bottom.saturating_sub(y) & !1;
        (w > 0 && h > 0).then_some(PixelRect { x, y, w, h })
    }
}

/// Maps window pixels to normalized panel coordinates for the picture drawn
/// in `view`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapper {
    pub view: Rect,
    pub rotation: Rotation,
}

impl Mapper {
    /// Panel coordinates in 0..1, or `None` outside the picture. With
    /// `clamp`, points outside are pulled to the nearest edge (used while a
    /// drag is in progress so the finger can slide off the picture).
    pub fn to_panel(&self, px: f64, py: f64, clamp: bool) -> Option<(f64, f64)> {
        if self.view.w <= 0.0 || self.view.h <= 0.0 {
            return None;
        }
        let mut u = (px - self.view.x) / self.view.w;
        let mut v = (py - self.view.y) / self.view.h;
        let inside = (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v);
        if !inside {
            if !clamp {
                return None;
            }
            u = u.clamp(0.0, 1.0);
            v = v.clamp(0.0, 1.0);
        }
        Some(self.rotation.picture_to_panel(u, v))
    }

    /// A distance in window pixels as a distance in panel units.
    pub fn panel_delta(&self, dx: f64, dy: f64) -> (f64, f64) {
        if self.view.w <= 0.0 || self.view.h <= 0.0 {
            return (0.0, 0.0);
        }
        let (x0, y0) = self.rotation.picture_to_panel(0.0, 0.0);
        let (x1, y1) = self.rotation.picture_to_panel(dx / self.view.w, dy / self.view.h);
        (x1 - x0, y1 - y0)
    }

    /// Panel coordinates (0..1) -> window pixels, for drawing overlays.
    pub fn to_window(&self, x: f64, y: f64) -> (f64, f64) {
        let (u, v) = self.rotation.panel_to_picture(x, y);
        (self.view.x + u * self.view.w, self.view.y + v * self.view.h)
    }
}

/// 0..1 -> the 0..=65535 range HID touch reports use.
pub fn to_u16(v: f64) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_side_follows_the_view() {
        use crate::Side;
        assert_eq!(Rotation::R0.bottom_side(), Side::Bottom);
        assert_eq!(Rotation::R90.bottom_side(), Side::Right);
        assert_eq!(Rotation::R180.bottom_side(), Side::Top);
        // The iPad landscape case measured on 2026-10-19.
        assert_eq!(Rotation::R270.bottom_side(), Side::Left);
    }

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9
    }

    #[test]
    fn fit_letterboxes_and_pillarboxes() {
        // Tall phone picture in a wide window: pillarbox.
        let r = fit(1000.0, 1000.0, 828.0, 1792.0);
        assert!((r.h - 1000.0).abs() < 1e-9);
        assert!((r.w - 1000.0 * 828.0 / 1792.0).abs() < 1e-9);
        assert!((r.x - (1000.0 - r.w) / 2.0).abs() < 1e-9 && r.y == 0.0);
        // Wide picture in a tall window: letterbox.
        let r = fit(400.0, 1000.0, 1792.0, 828.0);
        assert!((r.w - 400.0).abs() < 1e-9 && r.x == 0.0);
    }

    #[test]
    fn rotations_round_trip() {
        for rot in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
            for p in [(0.1, 0.2), (0.0, 1.0), (0.75, 0.33)] {
                let q = rot.picture_to_panel(p.0, p.1);
                assert!(close(rot.panel_to_picture(q.0, q.1), p), "{rot:?} {p:?}");
            }
        }
    }

    #[test]
    fn r90_maps_picture_corners() {
        // Picture is the panel turned 90 deg clockwise: the panel's top-left
        // corner ends up at the picture's top-right.
        assert!(close(Rotation::R90.panel_to_picture(0.0, 0.0), (1.0, 0.0)));
        assert!(close(Rotation::R90.picture_to_panel(1.0, 0.0), (0.0, 0.0)));
    }

    #[test]
    fn mapper_inside_outside_and_clamp() {
        let m = Mapper { view: Rect { x: 100.0, y: 0.0, w: 200.0, h: 400.0 }, rotation: Rotation::R0 };
        assert!(close(m.to_panel(200.0, 200.0, false).unwrap(), (0.5, 0.5)));
        assert_eq!(m.to_panel(50.0, 200.0, false), None);
        assert!(close(m.to_panel(50.0, 500.0, true).unwrap(), (0.0, 1.0)));
        let (wx, wy) = m.to_window(0.5, 0.5);
        assert!(close((wx, wy), (200.0, 200.0)));
    }

    #[test]
    fn panel_delta_matches_moving_the_point() {
        for rotation in ALL {
            let m = Mapper { view: Rect { x: 10.0, y: 20.0, w: 400.0, h: 300.0 }, rotation };
            let (a, b) = (m.to_panel(110.0, 120.0, false).unwrap(), m.to_panel(150.0, 90.0, false).unwrap());
            assert!(close(m.panel_delta(40.0, -30.0), (b.0 - a.0, b.1 - a.1)), "{rotation:?}");
        }
    }

    fn near(a: [f32; 4], b: [f64; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (*x as f64 - y).abs() < 1e-6)
    }

    const ALL: [Rotation; 4] = [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270];

    #[test]
    fn iphone11_portrait_unchanged() {
        // Phase 1 measurement; texture assumed 64-aligned (not verified).
        let s = Source::infer((828, 1792), (832, 1808), Rotation::R270).unwrap();
        assert_eq!(s.visible, PixelRect { x: 0, y: 0, w: 828, h: 1792 });
        assert_eq!(s.turn, Rotation::R0);
        assert!(s.native);
        assert!(near(s.uv((832, 1856)), [0.0, 0.0, 828.0 / 832.0, 1792.0 / 1856.0]));
    }

    #[test]
    fn observed_iphone_matches_old_uv() {
        // 2026-12-05 log: coded 1328x2896 in a 1408x2944 texture; panel 1320x2868.
        let s = Source::infer((1320, 2868), (1328, 2896), Rotation::R270).unwrap();
        assert_eq!(s.size(), (1320, 2868));
        assert_eq!(s.turn, Rotation::R0);
        // The same as the old panel / texture maxima.
        assert!(near(s.uv((1408, 2944)), [0.0, 0.0, 1320.0 / 1408.0, 2868.0 / 2944.0]));
    }

    #[test]
    fn observed_ipad_landscape_raster() {
        // 2026-12-05 log: coded 2272x1504 in a 2304x1536 texture; panel 1488x2266.
        // Visible 2266x1488 is inferred (padding pattern), not read from metadata.
        let s = Source::infer((1488, 2266), (2272, 1504), Rotation::R270).unwrap();
        assert_eq!(s.visible, PixelRect { x: 0, y: 0, w: 2266, h: 1488 });
        assert!(s.native);
        assert_eq!(s.turn, Rotation::R270);
        let uv = s.uv((2304, 1536));
        // Not truncated to the panel's 1488 columns (the bug: 0.6458).
        assert!(uv[2] > 0.98);
        assert!(near(uv, [0.0, 0.0, 2266.0 / 2304.0, 1488.0 / 1536.0]));
        // The override's choice is what is used.
        assert_eq!(Source::infer((1488, 2266), (2272, 1504), Rotation::R90).unwrap().turn, Rotation::R90);
    }

    #[test]
    fn older_ipad_portrait_stream() {
        // An iPad's 1640x2360 panel came as 1648x2384 (mp4.rs).
        let s = Source::infer((1640, 2360), (1648, 2384), Rotation::R270).unwrap();
        assert_eq!((s.size(), s.turn), ((1640, 2360), Rotation::R0));
    }

    #[test]
    fn scaled_streams_are_not_cropped_by_panel_size() {
        // Half-resolution portrait: never sample the panel's 1320 columns.
        let s = Source::infer((1320, 2868), (672, 1456), Rotation::R270).unwrap();
        assert!(!s.native);
        assert!(s.visible.w <= 672 && s.visible.h <= 1456);
        let aspect = s.visible.w as f64 / s.visible.h as f64;
        assert!((aspect - 1320.0 / 2868.0).abs() < 0.005, "{aspect}");
        // Half-resolution landscape on a portrait panel.
        let s = Source::infer((1488, 2266), (1136, 752), Rotation::R270).unwrap();
        assert_eq!(s.turn, Rotation::R270);
        assert!(s.visible.w <= 1136 && s.visible.h <= 752 && s.visible.w > s.visible.h);
        // A stream unlike the panel's shape: show all of it.
        let s = Source::infer((1320, 2868), (1080, 1920), Rotation::R270).unwrap();
        assert_eq!(s.size(), (1080, 1920));
    }

    #[test]
    fn offset_aperture_uv_and_readback() {
        let s = Source {
            visible: PixelRect { x: 16, y: 8, w: 100, h: 50 },
            turn: Rotation::R0,
            native: true,
        };
        assert!(near(s.uv((200, 100)), [0.08, 0.08, 0.58, 0.58]));
        assert_eq!(s.nv12_rect((128, 64)), Some(PixelRect { x: 16, y: 8, w: 100, h: 50 }));
        let odd = Source { visible: PixelRect { x: 1, y: 3, w: 9, h: 7 }, ..s };
        assert_eq!(odd.nv12_rect((100, 100)), Some(PixelRect { x: 2, y: 4, w: 8, h: 6 }));
        // The observed iPad screenshot: the whole landscape picture.
        let ipad = Source::infer((1488, 2266), (2272, 1504), Rotation::R270).unwrap();
        assert_eq!(ipad.nv12_rect((2272, 1504)), Some(PixelRect { x: 0, y: 0, w: 2266, h: 1488 }));
    }

    #[test]
    fn invalid_sizes_are_safe() {
        assert_eq!(Source::infer((0, 2266), (2272, 1504), Rotation::R270), None);
        assert_eq!(Source::infer((1488, 2266), (0, 0), Rotation::R270), None);
        let s = Source::infer((1488, 2266), (2272, 1504), Rotation::R270).unwrap();
        assert_eq!(s.uv((0, 0)), [0.0, 0.0, 1.0, 1.0]);
        let uv = s.uv((1000, 1000));
        assert!(uv.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
        let empty = Source { visible: PixelRect { x: 0, y: 0, w: 1, h: 1 }, ..s };
        assert_eq!(empty.nv12_rect((1, 1)), None);
        // Square raster: the panel's orientation is kept.
        assert_eq!(Source::infer((1488, 2266), (2048, 2048), Rotation::R270).unwrap().turn, Rotation::R0);
    }

    #[test]
    fn turns_compose() {
        for a in ALL {
            for b in ALL {
                let ab = a.then(b);
                assert_eq!(ab.degrees(), (a.degrees() + b.degrees()) % 360);
                for p in [(0.1, 0.2), (0.0, 1.0), (0.75, 0.33)] {
                    // Displayed -> source (view turn b), source -> panel (a).
                    let via = b.picture_to_panel(p.0, p.1);
                    let via = a.picture_to_panel(via.0, via.1);
                    assert!(close(ab.picture_to_panel(p.0, p.1), via), "{a:?} {b:?} {p:?}");
                    let back = ab.panel_to_picture(via.0, via.1);
                    assert!(close(back, p));
                }
            }
        }
    }

    #[test]
    fn landscape_source_touch_mapping() {
        // The iPad's landscape raster with the assumed R270 source turn and
        // no view turn: the same panel mapping as the old portrait stream
        // turned R270 by hand (verified 2026-10-19): bottom of the view is
        // the panel's left side.
        let panel = Rotation::R270.then(Rotation::R0);
        assert_eq!(panel.bottom_side(), crate::Side::Left);
        let m = Mapper { view: Rect { x: 0.0, y: 0.0, w: 2266.0, h: 1488.0 }, rotation: panel };
        // Displayed top-left corner is the panel's (portrait) top-right.
        assert!(close(m.to_panel(0.0, 0.0, false).unwrap(), (1.0, 0.0)));
        for p in [(10.0, 10.0), (2256.0, 10.0), (10.0, 1478.0), (2256.0, 1478.0), (1133.0, 744.0)] {
            let q = m.to_panel(p.0, p.1, false).unwrap();
            assert!(close(m.to_window(q.0, q.1), p));
        }
    }

    #[test]
    fn to_u16_bounds() {
        assert_eq!(to_u16(0.0), 0);
        assert_eq!(to_u16(1.0), 65535);
        assert_eq!(to_u16(-3.0), 0);
        assert_eq!(to_u16(0.5), 32768);
    }
}
