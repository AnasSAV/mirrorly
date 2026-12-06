//! Geometry of the window chrome, shared by hit-testing (main thread) and
//! drawing (present thread) so the two can never disagree. All values are
//! physical pixels.
//!
//! Like macOS iPhone Mirroring, the bar is a strip *above* the phone screen
//! (the window grows to show it), so it never covers the screen's top edge,
//! where Notification Center and Control Center are pulled down.

use input::geom::Rect;

/// Height of the hover bar, logical px.
pub const BAR_HEIGHT: f64 = 36.0;

/// Things on the hover bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Close,
    Minimize,
    Zoom,
    Rotate,
    AppSwitcher,
    Home,
    /// Disconnect from the iPhone, or connect again (the bar button).
    Power,
    /// The Connect button on the disconnected page.
    Connect,
    /// A phone in the picker (index into the list): connect to it.
    Phone(usize),
    /// Forget that phone.
    Forget(usize),
    /// Mirror that phone in a new window.
    NewWindow(usize),
    /// What was copied on the iPhone: press and drag it out of the window.
    Shelf,
    /// Use the iPad as a second monitor (bar button, iPads only).
    Display,
    /// Save the phone's screen as a picture.
    Screenshot,
    /// Start or stop recording the phone's screen.
    Record,
    /// Stop that (the button on the display page).
    StopDisplay,
    /// The settings menu (bar button).
    Settings,
    /// Mirror another device in a new window (bar button, while a listed
    /// device has no window).
    OpenWindow,
}

#[derive(Debug, Clone)]
pub struct Toolbar {
    /// The whole bar; pressing its background drags the window.
    pub bar: Rect,
    /// The window buttons, on the right as in Windows (minimise, size,
    /// close in the corner): circles, (centre x, centre y, radius).
    pub lights: [(Control, f64, f64, f64); 3],
    /// Icon buttons, left-aligned (left to right): square hit boxes.
    pub icons: Vec<(Control, Rect)>,
    /// The copied-on-iPhone chip, centred in the free middle of the bar.
    pub shelf: Option<Rect>,
}

/// Screen corner radius. iPhone corners are ~10 % of the panel width
/// (iPhone 11: 41.5 pt on a 414 pt wide screen); iPad corners are far
/// tighter (iPad 10th generation: 18 pt on 820 pt, ~2.2 %). iPads are much
/// squarer (short/long side above 0.6, iPhones below 0.5), which tells them
/// apart without knowing the model.
pub fn corner_radius(view: Rect) -> f64 {
    let (short, long) = (view.w.min(view.h), view.w.max(view.h));
    let tablet = long > 0.0 && short / long > 0.6;
    short * if tablet { 0.022 } else { 0.10 }
}

/// Lay out the controls inside `bar`, with the shelf chip when something
/// copied on the iPhone is waiting, the display button for an iPad, and the
/// new-window button while another device could have a window. Icon buttons
/// that don't fit beside the window buttons are left out, least needed
/// first.
pub fn toolbar(bar: Rect, scale: f64, shelf: bool, display: bool, new_window: bool) -> Toolbar {
    let cy = bar.y + bar.h / 2.0;
    let r = 6.5 * scale;
    let step = 20.0 * scale;
    let close_x = bar.x + bar.w - 14.0 * scale - r;
    let lights = [
        (Control::Minimize, close_x - 2.0 * step, cy, r),
        (Control::Zoom, close_x - step, cy, r),
        (Control::Close, close_x, cy, r),
    ];
    let size = (28.0 * scale).min(bar.h);
    let gap = 4.0 * scale;
    let left = bar.x + 10.0 * scale;
    let icon = |i: f64| Rect { x: left + i * (size + gap), y: cy - size / 2.0, w: size, h: size };
    // Left to right, in order of need.
    let wanted = [
        Control::Home,
        Control::AppSwitcher,
        Control::Rotate,
        Control::Power,
        Control::Screenshot,
        Control::Record,
        Control::Display,
        Control::OpenWindow,
        Control::Settings,
    ];
    let lights_start = close_x - 2.0 * step - r - 10.0 * scale;
    // Something copied on the phone comes first: it can only be dragged from
    // the chip, so the least needed buttons make room for it (the settings
    // are also on a right-click of the bar).
    let reserve = if shelf { SHELF_MIN * scale + 20.0 * scale } else { 0.0 };
    let icons: Vec<(Control, Rect)> = wanted
        .into_iter()
        .filter(|c| (*c != Control::Display || display) && (*c != Control::OpenWindow || new_window))
        .enumerate()
        .map(|(i, c)| (c, icon(i as f64)))
        .take_while(|(_, rect)| rect.x + rect.w <= lights_start - reserve)
        .collect();
    let rightmost = icons.last().map(|i| i.1.x + i.1.w).unwrap_or(left);
    let shelf = shelf.then(|| {
        let left = rightmost + 10.0 * scale;
        let right = close_x - 2.0 * step - r - 12.0 * scale;
        let w = (150.0 * scale).min(right - left);
        let h = (24.0 * scale).min(bar.h - 4.0 * scale);
        Rect { x: left + (right - left - w) / 2.0, y: cy - h / 2.0, w, h }
    });
    let shelf = shelf.filter(|r| r.w >= 60.0 * scale);
    Toolbar { bar, lights, icons, shelf }
}

/// Width the copied-on-iPhone chip gets before buttons, logical px.
const SHELF_MIN: f64 = 96.0;

impl Toolbar {
    /// Which control is under (x, y), if any. Light hit areas are a bit
    /// larger than the drawn circle.
    pub fn hit(&self, x: f64, y: f64) -> Option<Control> {
        for &(c, cx, cy, r) in &self.lights {
            if (x - cx).hypot(y - cy) <= r * 1.6 {
                return Some(c);
            }
        }
        if self.shelf.is_some_and(|r| inside(r, x, y)) {
            return Some(Control::Shelf);
        }
        self.icons.iter().find(|(_, rect)| inside(*rect, x, y)).map(|(c, _)| *c)
    }
}

/// The Connect button on the disconnected page, under the page's text.
pub fn connect_button(view: Rect, scale: f64) -> Rect {
    let (w, h) = (150.0 * scale, 38.0 * scale);
    Rect { x: view.x + (view.w - w) / 2.0, y: view.y + view.h * 0.42 + 112.0 * scale, w, h }
}

/// Height of the picker's header (title and hint) above the rows.
pub const PICKER_HEADER: f64 = 96.0;

/// A row of the iPhone picker and its buttons.
#[derive(Debug, Clone, Copy)]
pub struct PickerRow {
    pub row: Rect,
    pub forget: Rect,
    pub new_window: Rect,
}

/// Rows of the iPhone picker on the disconnected page, for as many of `n`
/// phones as fit.
pub fn picker_rows(view: Rect, scale: f64, n: usize) -> Vec<PickerRow> {
    let pad = 18.0 * scale;
    let (h, gap) = (60.0 * scale, 10.0 * scale);
    let top = picker_top(view, scale) + PICKER_HEADER * scale;
    let bottom = view.y + view.h - 24.0 * scale;
    (0..n)
        .map(|i| Rect { x: view.x + pad, y: top + i as f64 * (h + gap), w: view.w - 2.0 * pad, h })
        .take_while(|r| r.y + r.h <= bottom)
        .map(|r| {
            let (fw, bh) = (72.0 * scale, 30.0 * scale);
            let forget = Rect { x: r.x + r.w - fw - 8.0 * scale, y: r.y + (r.h - bh) / 2.0, w: fw, h: bh };
            let nw = 34.0 * scale;
            let new_window = Rect { x: forget.x - nw - 4.0 * scale, w: nw, ..forget };
            PickerRow { row: r, forget, new_window }
        })
        .collect()
}

/// Where the picker's title sits.
pub fn picker_top(view: Rect, _scale: f64) -> f64 {
    view.y + view.h * 0.16
}

pub fn inside(r: Rect, x: f64, y: f64) -> bool {
    x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar() -> Rect {
        Rect { x: 0.0, y: 0.0, w: 412.0, h: BAR_HEIGHT }
    }

    #[test]
    fn controls_are_inside_the_bar_and_distinct() {
        let t = toolbar(bar(), 1.0, false, true, false);
        assert_eq!(t.icons.last().map(|i| i.0), Some(Control::Settings));
        assert!(t.icons.iter().any(|i| i.0 == Control::Display));
        assert!(t.icons.iter().any(|i| i.0 == Control::Record) && t.icons.iter().any(|i| i.0 == Control::Screenshot));
        assert!(!toolbar(bar(), 1.0, false, false, false).icons.iter().any(|i| i.0 == Control::Display), "iPads only");
        for &(c, cx, cy, _) in &t.lights {
            assert!(inside(t.bar, cx, cy));
            assert_eq!(t.hit(cx, cy), Some(c));
        }
        for &(c, r) in &t.icons {
            let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
            assert!(inside(t.bar, cx, cy));
            assert_eq!(t.hit(cx, cy), Some(c));
        }
        // Window buttons on the right, in Windows' order; icons on the left.
        let order: Vec<Control> = t.lights.iter().map(|l| l.0).collect();
        assert_eq!(order, [Control::Minimize, Control::Zoom, Control::Close]);
        assert!(t.lights[2].1 > t.lights[0].1 && t.lights[0].1 > t.bar.w / 2.0);
        assert_eq!(t.icons[0].0, Control::Home, "the most needed nearest the edge");
        assert!(t.icons[0].1.x < t.bar.w / 4.0);
        // Between the icons and the window buttons is plain background
        // (the drag area).
        let last = t.icons.last().unwrap().1;
        let gap = (last.x + last.w + t.lights[0].1 - t.lights[0].3) / 2.0;
        assert_eq!(t.hit(gap, 18.0), None);
        assert!(inside(t.bar, gap, 18.0));
        assert!(!inside(t.bar, gap, 60.0));
    }

    #[test]
    fn a_narrow_bar_drops_the_least_needed_buttons() {
        let t = toolbar(Rect { w: 260.0, ..bar() }, 1.0, false, true, false);
        let have: Vec<Control> = t.icons.iter().map(|i| i.0).collect();
        assert_eq!(&have[..3], &[Control::Home, Control::AppSwitcher, Control::Rotate]);
        assert!(!have.contains(&Control::Display), "dropped first");
        let lights_start = t.lights[0].1 - t.lights[0].3;
        assert!(t.icons.iter().all(|(_, r)| r.x + r.w < lights_start), "never over the window buttons");
    }

    #[test]
    fn shelf_sits_between_lights_and_icons() {
        let t = toolbar(bar(), 1.0, true, true, false);
        let s = t.shelf.expect("room for the shelf");
        let last = t.icons.last().unwrap().1;
        assert!(s.x > last.x + last.w);
        assert!(s.x + s.w < t.lights[0].1 - t.lights[0].3);
        assert_eq!(t.hit(s.x + s.w / 2.0, s.y + s.h / 2.0), Some(Control::Shelf));
        // A tiny bar has no room: no chip rather than an overlap.
        assert!(toolbar(Rect { w: 140.0, ..bar() }, 1.0, true, false, false).shelf.is_none());
    }

    #[test]
    fn a_narrow_bar_drops_buttons_to_show_the_chip() {
        // An iPhone-sized window: without a chip the buttons fill the bar,
        // with one the least needed make room, and Home stays.
        let narrow = Rect { w: 300.0, ..bar() };
        assert!(toolbar(narrow, 1.0, false, false, false).icons.len() > toolbar(narrow, 1.0, true, false, false).icons.len());
        let t = toolbar(narrow, 1.0, true, false, false);
        let s = t.shelf.expect("the chip is shown");
        assert!(s.w >= SHELF_MIN);
        assert_eq!(t.icons[0].0, Control::Home);
        let last = t.icons.last().unwrap().1;
        assert!(last.x + last.w < s.x && s.x + s.w < t.lights[0].1 - t.lights[0].3);
        // Scaled for DPI the same way.
        assert!(toolbar(Rect { w: 600.0, h: 2.0 * BAR_HEIGHT, ..bar() }, 2.0, true, false, false).shelf.is_some());
    }

    #[test]
    fn new_window_button_only_when_offered() {
        let has = |t: Toolbar| t.icons.iter().any(|i| i.0 == Control::OpenWindow);
        assert!(!has(toolbar(bar(), 1.0, false, false, false)));
        let t = toolbar(bar(), 1.0, false, true, true);
        assert!(has(t.clone()));
        let order: Vec<Control> = t.icons.iter().map(|i| i.0).collect();
        let at = |c| order.iter().position(|x| *x == c).unwrap();
        assert!(at(Control::Display) < at(Control::OpenWindow) && at(Control::OpenWindow) < at(Control::Settings));
    }

    #[test]
    fn picker_rows_fit_and_do_not_overlap() {
        let view = Rect { x: 6.0, y: 6.0, w: 400.0, h: 860.0 };
        let rows = picker_rows(view, 1.0, 20);
        assert!(!rows.is_empty() && rows.len() < 20, "only as many rows as fit");
        for w in rows.windows(2) {
            assert!(w[0].row.y + w[0].row.h < w[1].row.y);
        }
        for r in &rows {
            assert!(r.row.y + r.row.h <= view.y + view.h);
            assert!(inside(r.row, r.forget.x + 1.0, r.forget.y + 1.0), "Forget sits inside its row");
            assert!(inside(r.row, r.new_window.x + 1.0, r.new_window.y + 1.0), "so does New window");
            assert!(r.new_window.x + r.new_window.w < r.forget.x, "beside Forget, not over it");
        }
    }

    #[test]
    fn ipad_corners_are_tighter_than_iphone_corners() {
        // iPhone 11 panel and iPad 10th generation panel, either way up.
        let iphone = corner_radius(Rect { x: 0.0, y: 0.0, w: 414.0, h: 896.0 });
        let ipad = corner_radius(Rect { x: 0.0, y: 0.0, w: 820.0, h: 1180.0 });
        let ipad_landscape = corner_radius(Rect { x: 0.0, y: 0.0, w: 1180.0, h: 820.0 });
        assert!((iphone - 41.4).abs() < 0.1);
        assert!((ipad - 18.0).abs() < 0.2);
        assert_eq!(ipad, ipad_landscape);
    }

    #[test]
    fn scales_with_dpi() {
        let a = toolbar(bar(), 1.0, false, false, false);
        let b = toolbar(Rect { h: 2.0 * BAR_HEIGHT, w: 824.0, ..bar() }, 2.0, false, false, false);
        assert!((b.lights[0].3 - 2.0 * a.lights[0].3).abs() < 1e-9);
    }
}
