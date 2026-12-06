//! Several copies of Mirrorly, one window per device: what they share on
//! this PC and must not trip over. Which window mirrors which device is
//! `device::claim`; here are the log files, the iPad display, and finding
//! the other windows.

use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow},
    },
    core::HSTRING,
};

pub use device::claim::Named;

/// The iPad display: one virtual monitor and one port for the whole PC, so
/// one window at a time.
const DISPLAY: &str = r"Local\Mirrorly.Display";

/// Take the iPad display for this window: `None` if another window has it.
pub fn take_display() -> Option<Named> {
    Named::create(DISPLAY)
}

/// Whether another window has the iPad display on.
pub fn display_elsewhere() -> bool {
    Named::exists(DISPLAY)
}

/// Log file of the `n`th copy running at once.
fn log_file(n: u32) -> String {
    if n <= 1 { "Mirrorly.log".to_string() } else { format!("Mirrorly-{n}.log") }
}

/// This copy's log file: `Mirrorly.log`, or `Mirrorly-2.log` and so on
/// while other copies are writing theirs. Each is rewritten when a copy
/// starts, so a copy must never take one in use.
pub fn log_name() -> String {
    for n in 1..=16 {
        if let Some(slot) = Named::create(&format!(r"Local\Mirrorly.Log.{n}")) {
            // Held for the life of the process.
            std::mem::forget(slot);
            return log_file(n);
        }
    }
    format!("Mirrorly-{}.log", std::process::id())
}

/// Bring a Mirrorly window forward (restored if minimised).
pub fn bring_forward(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let h = HWND(hwnd as _);
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}

/// Where another Mirrorly window is, so a new one can open beside it rather
/// than on top of it.
pub fn other_window(class: &str) -> Option<RECT> {
    unsafe {
        let h = FindWindowW(&HSTRING::from(class), None).ok()?;
        let mut r = RECT::default();
        GetWindowRect(h, &mut r).ok()?;
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_files_are_numbered() {
        assert_eq!(log_file(1), "Mirrorly.log");
        assert_eq!(log_file(2), "Mirrorly-2.log");
    }
}
