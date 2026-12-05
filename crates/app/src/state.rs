//! State shared between the window (main) thread and the present thread.

use std::sync::{Arc, Mutex, atomic::AtomicBool};

use device::hid::HidStats;
use input::geom::{Mapper, Rotation, Source, fit};

use crate::{layout::Control, metrics::Counters, onboarding::Welcome};

/// iPhone 11 panel, used only until the phone reports its own size.
const DEFAULT_SCREEN: (u32, u32) = (828, 1792);

/// See [`View::landscape_turn`].
pub const DEFAULT_LANDSCAPE_TURN: Rotation = Rotation::R270;

#[derive(Debug, Clone, Copy)]
pub struct Indicator {
    /// Panel coordinates, 0..1.
    pub panel: (f64, f64),
    pub down_us: u64,
    pub released_us: Option<u64>,
}

#[derive(Debug)]
pub struct View {
    /// Back-buffer / client area size in physical pixels.
    pub window: (u32, u32),
    /// Size of the decoder texture holding the latest picture.
    pub tex: Option<(u32, u32)>,
    /// Coded size of the latest picture (cleared when a session starts).
    pub coded: Option<(u32, u32)>,
    /// Panel size in pixels, portrait, as reported by the phone. Touches are
    /// sent in this panel's space.
    pub screen: (u32, u32),
    /// How the picture is turned for display, on top of the source raster.
    /// iPhones stream the panel in portrait (verified at GATE 1: landscape
    /// apps arrive sideways), and no API to read the orientation is known,
    /// so the user picks this.
    pub rotation: Rotation,
    /// Panel -> raster turn assumed when the stream's raster is the other
    /// way round from the panel (seen on an iPad: landscape raster, upright
    /// content). Nothing says which way, so this defaults to the landscape
    /// turn verified on an iPad on 2026-10-19 and can be cycled by hand (F8).
    pub landscape_turn: Rotation,
    /// The device's interface as the panel turned, when the device says
    /// (SpringBoard). The view follows it; F12 still overrides until
    /// the device turns again.
    pub device_turn: Option<Rotation>,
    pub indicator: Option<Indicator>,
    /// Dark frame around the screen, physical px.
    pub bezel: f64,
}

impl Default for View {
    fn default() -> Self {
        Self {
            window: (1, 1),
            tex: None,
            coded: None,
            screen: DEFAULT_SCREEN,
            rotation: Rotation::R0,
            landscape_turn: DEFAULT_LANDSCAPE_TURN,
            device_turn: None,
            indicator: None,
            bezel: 0.0,
        }
    }
}

impl View {
    /// An iPad: its panel is much squarer than an iPhone's (short/long side
    /// above 0.6; iPhones are below 0.5).
    pub fn is_tablet(&self) -> bool {
        let (w, h) = (self.screen.0 as f64, self.screen.1 as f64);
        w.min(h) / w.max(h).max(1.0) > 0.6
    }

    pub fn sideways(&self) -> bool {
        self.rotation.sideways()
    }

    /// What the stream's picture is, once a frame has arrived.
    pub fn source(&self) -> Option<Source> {
        Source::infer(self.screen, self.coded?, self.landscape_turn)
    }

    /// How the displayed picture relates to the panel: the source's own turn,
    /// then the view's. Touches and edge swipes go through this.
    pub fn panel_rotation(&self) -> Rotation {
        self.source().map_or(Rotation::R0, |s| s.turn).then(self.rotation)
    }

    /// The panel edge at the bottom of what is shown.
    pub fn bottom_side(&self) -> input::Side {
        self.panel_rotation().bottom_side()
    }

    /// Size of the picture as displayed (after rotation): the stream's
    /// visible picture, or the panel until the first frame.
    pub fn content(&self) -> (f64, f64) {
        let (w, h) = self.source().map_or(self.screen, |s| s.size());
        let (w, h) = (w as f64, h as f64);
        if self.sideways() { (h, w) } else { (w, h) }
    }

    /// The screen sits inside the window, inset by the bezel. (The hover bar
    /// is a window of its own above this one.) Maps to panel coordinates.
    pub fn mapper(&self) -> Mapper {
        let (cw, ch) = self.content();
        let b = self.bezel;
        let mut view = fit(self.window.0 as f64 - 2.0 * b, self.window.1 as f64 - 2.0 * b, cw, ch);
        view.x += b;
        view.y += b;
        Mapper { view, rotation: self.panel_rotation() }
    }

    /// Texture coordinates (u0, v0, u1, v1) of the real picture. The encoder
    /// pads right and bottom (Phase 1 measurement on the iPhone 11: 828x1792
    /// inside a 832x1808 coded frame, inside a larger, aligned decoder
    /// texture); the visible part is [`Source::infer`]'s.
    pub fn uv(&self) -> [f32; 4] {
        match (self.source(), self.tex) {
            (Some(s), Some(tex)) => s.uv(tex),
            _ => [0.0, 0.0, 1.0, 1.0],
        }
    }

    /// A one-line description of the geometry, for the log.
    pub fn describe(&self) -> String {
        let m = self.mapper();
        let src = match self.source() {
            Some(s) => format!(
                "visible {}x{}+{}+{} ({}), source turn {}°",
                s.visible.w,
                s.visible.h,
                s.visible.x,
                s.visible.y,
                if s.native { "panel size" } else { "scaled or unknown" },
                s.turn.degrees()
            ),
            None => "no picture yet".into(),
        };
        let [u0, v0, u1, v1] = self.uv();
        format!(
            "panel {}x{}, coded {:?}, texture {:?}, {src}, view {}°, uv {u0:.4},{v0:.4}..{u1:.4},{v1:.4}, viewport {:.0}x{:.0}",
            self.screen.0,
            self.screen.1,
            self.coded,
            self.tex,
            self.rotation.degrees(),
            m.view.w,
            m.view.h
        )
    }

    /// Turn the view to match the device's interface, if the device has
    /// said which way it is turned: the source's own turn, then the view's,
    /// must come to the device's. True if the view turned.
    pub fn follow_device(&mut self) -> bool {
        let Some(device) = self.device_turn else { return false };
        let source = self.source().map_or(Rotation::R0, |s| s.turn);
        let rotation = device.then(source.inverse());
        let turned = rotation != self.rotation;
        self.rotation = rotation;
        turned
    }

    /// Forget the previous stream's picture and orientation (a new session
    /// is starting).
    pub fn new_session(&mut self, screen: (u32, u32)) {
        self.screen = screen;
        self.coded = None;
        self.tex = None;
        self.device_turn = None;
    }
}

/// Photos or files copied on the iPhone, waiting on the bar to be dragged
/// out.
#[derive(Debug, Clone)]
pub struct Shelf {
    pub label: String,
    /// Only photos and videos (picks the chip's icon).
    pub media: bool,
}

/// Window chrome state, written by the main thread, drawn by the present
/// thread.
#[derive(Debug, Default)]
pub struct Chrome {
    /// Control under the pointer (bar buttons, picker rows).
    pub hover: Option<Control>,
    /// Status page (title, detail) shown while there is no video.
    pub status: (String, String),
    /// First-run checklist, shown instead of the plain status page.
    pub welcome: Option<Welcome>,
    /// DPI scale of the window.
    pub scale: f64,
    pub shelf: Option<Shelf>,
    /// Files from the PC are being dragged over the window.
    pub drop_hover: bool,
    /// A short message at the bottom of the screen (file transfer).
    pub toast: Option<String>,
    /// The user disconnected: the page offers Connect, the bar button too.
    pub disconnected: bool,
    /// iPhones to choose from on the disconnected page.
    pub phones: Vec<device::phones::Phone>,
    /// The iPad is a display: the address to open in its Safari.
    pub display: Option<String>,
    /// Light or dark, as Windows' app mode is.
    pub theme: &'static crate::theme::Theme,
}

#[derive(Default)]
pub struct Shared {
    pub chrome: Mutex<Chrome>,
    pub view: Mutex<View>,
    /// Debug overlay on/off (F10).
    pub overlay: AtomicBool,
    pub counters: Counters,
    /// The current session's input statistics, once a device is running.
    pub hid_stats: Mutex<Option<Arc<HidStats>>>,
    /// "USB" / "Wi-Fi" while connected.
    pub transport: Mutex<Option<&'static str>>,
    /// While recording: where the network thread hands each access unit.
    pub recording: Mutex<Option<std::sync::mpsc::Sender<crate::record::Msg>>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(screen: (u32, u32), coded: (u32, u32), tex: (u32, u32)) -> View {
        View { window: (1000, 1000), screen, coded: Some(coded), tex: Some(tex), ..View::default() }
    }

    fn aspect(v: &View) -> f64 {
        let (w, h) = v.content();
        w / h
    }

    #[test]
    fn iphone_geometry_unchanged() {
        let v = view((1320, 2868), (1328, 2896), (1408, 2944));
        assert!((aspect(&v) - 1320.0 / 2868.0).abs() < 1e-9);
        let uv = v.uv();
        assert!((uv[2] as f64 - 1320.0 / 1408.0).abs() < 1e-6 && (uv[3] as f64 - 2868.0 / 2944.0).abs() < 1e-6);
        assert_eq!(v.panel_rotation(), Rotation::R0);
        assert_eq!(v.bottom_side(), input::Side::Bottom);
    }

    #[test]
    fn ipad_landscape_raster_is_shown_landscape() {
        let mut v = view((1488, 2266), (2272, 1504), (2304, 1536));
        assert!((aspect(&v) - 2266.0 / 1488.0).abs() < 1e-9);
        let m = v.mapper();
        assert!(m.view.w > m.view.h);
        assert_eq!(v.bottom_side(), input::Side::Left);
        // Turning the view: the shape follows, touches stay consistent.
        for r in [Rotation::R90, Rotation::R180, Rotation::R270, Rotation::R0] {
            v.rotation = r;
            let expect = if r.sideways() { 1488.0 / 2266.0 } else { 2266.0 / 1488.0 };
            assert!((aspect(&v) - expect).abs() < 1e-9, "{r:?}");
            let m = v.mapper();
            let p = m.to_panel(m.view.x + 5.0, m.view.y + 7.0, false).unwrap();
            let (x, y) = m.to_window(p.0, p.1);
            assert!((x - m.view.x - 5.0).abs() < 1e-9 && (y - m.view.y - 7.0).abs() < 1e-9);
        }
    }

    #[test]
    fn view_follows_the_ipad() {
        // The iPad's landscape stream (source turn 270°) in each orientation
        // (device turns as device::orientation gives them).
        let mut v = view((1488, 2266), (2272, 1504), (2304, 1536));
        for (device, view_turn, landscape) in [
            (Rotation::R270, Rotation::R0, true),  // LandscapeRight: as streamed
            (Rotation::R0, Rotation::R90, false),  // Portrait
            (Rotation::R90, Rotation::R180, true), // LandscapeLeft
            (Rotation::R180, Rotation::R270, false), // PortraitUpsideDown
        ] {
            v.device_turn = Some(device);
            v.follow_device();
            assert_eq!(v.rotation, view_turn, "{device:?}");
            // Touches map to the panel the way the device's interface is turned.
            assert_eq!(v.panel_rotation(), device);
            let (w, h) = v.content();
            assert_eq!(w > h, landscape, "{device:?}");
        }
        // Already there: nothing to do.
        assert!(!v.follow_device());
    }

    #[test]
    fn view_follows_an_iphone() {
        // Portrait stream: the view turns exactly as the device does.
        let mut v = view((1320, 2868), (1328, 2896), (1408, 2944));
        v.device_turn = Some(Rotation::R270);
        assert!(v.follow_device());
        assert_eq!((v.rotation, v.panel_rotation()), (Rotation::R270, Rotation::R270));
        let (w, h) = v.content();
        assert!(w > h);
        // No orientation (Wi-Fi): the view is left as the user set it.
        v.device_turn = None;
        v.rotation = Rotation::R90;
        assert!(!v.follow_device());
        assert_eq!(v.rotation, Rotation::R90);
    }

    #[test]
    fn new_session_forgets_the_orientation() {
        let mut v = view((1488, 2266), (2272, 1504), (2304, 1536));
        v.device_turn = Some(Rotation::R0);
        v.new_session((1320, 2868));
        assert_eq!(v.device_turn, None);
    }

    #[test]
    fn device_switch_forgets_the_old_stream() {
        let mut v = view((1488, 2266), (2272, 1504), (2304, 1536));
        v.new_session((1320, 2868));
        // Until the iPhone's first frame: its panel, upright, whole texture.
        assert_eq!(v.source(), None);
        assert!((aspect(&v) - 1320.0 / 2868.0).abs() < 1e-9);
        assert_eq!(v.uv(), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(v.panel_rotation(), Rotation::R0);
        v.coded = Some((1328, 2896));
        v.tex = Some((1408, 2944));
        assert_eq!(v.source().unwrap().size(), (1320, 2868));
        // And back to the iPad.
        v.new_session((1488, 2266));
        v.coded = Some((2272, 1504));
        v.tex = Some((2304, 1536));
        assert_eq!(v.source().unwrap().size(), (2266, 1488));
    }
}
