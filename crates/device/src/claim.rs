//! Which Mirrorly window mirrors which device, so that two windows never
//! mirror the same one. A device accepts a second mirroring session while
//! another is running (and with two on one phone, its camera stayed busy
//! after one let go), so Mirrorly has to keep them apart itself.
//!
//! A window claims a device when it connects and holds the claim until it
//! lets go of the device (disconnected by the user, or another device
//! chosen); through reconnects it keeps it. The claim is a small named
//! shared-memory block per device, `Local\Mirrorly.Device.<udid>`, holding
//! the claiming window's handle: it can't outlive the copy of Mirrorly that
//! holds it, and another copy can bring that window forward.
//!
//! The block's one word is 0 while nobody holds the device, else the
//! holder's window handle tagged with a low 1 bit. It is set and cleared
//! atomically, so a copy that merely looked (and still has the block open)
//! never stops the next copy from claiming the device.
//!
//! An iPad that is this PC's display (a second monitor) is no longer
//! mirrored, so nobody claims it; the window showing the display marks it
//! instead, and automatic choice leaves it alone (the user can still pick it).

use std::sync::{
    Mutex,
    atomic::{AtomicI64, AtomicIsize, Ordering},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Memory::{
                CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
                PAGE_READWRITE, UnmapViewOfFile,
            },
            Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
        },
    },
    core::HSTRING,
};

use crate::conn::valid_udid;

/// This copy's window, recorded in its claims.
static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// The devices this copy holds (in practice at most one).
static OWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Record this copy's window: claims made from now on point to it.
pub fn set_window(hwnd: isize) {
    WINDOW.store(hwnd, Ordering::Relaxed);
}

fn name(udid: &str) -> HSTRING {
    HSTRING::from(format!(r"Local\Mirrorly.Device.{udid}"))
}

fn tag(hwnd: isize) -> i64 {
    ((hwnd as i64) << 1) | 1
}

/// The claim word of a mapped block.
///
/// # Safety
/// `view` must be a live mapping of at least 8 bytes (page aligned).
unsafe fn word<'a>(view: MEMORY_MAPPED_VIEW_ADDRESS) -> &'a AtomicI64 {
    unsafe { AtomicI64::from_ptr(view.Value as *mut i64) }
}

/// A device held by this copy of Mirrorly. Dropping it lets go.
#[derive(Debug)]
pub struct Claim {
    udid: String,
    handle: isize,
    view: usize,
}

impl Claim {
    pub fn udid(&self) -> &str {
        &self.udid
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as *mut _ };
        unsafe {
            word(view).store(0, Ordering::SeqCst);
            let _ = UnmapViewOfFile(view);
            let _ = CloseHandle(HANDLE(self.handle as *mut _));
        }
        OWN.lock().unwrap().retain(|u| *u != self.udid);
    }
}

/// Claim `udid` for this copy: `None` if another copy (or this one) holds it.
pub fn take(udid: &str) -> Option<Claim> {
    if !valid_udid(udid) {
        return None;
    }
    unsafe {
        let handle = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 8, &name(udid)).ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, 8);
        let won = !view.Value.is_null()
            && word(view)
                .compare_exchange(0, tag(WINDOW.load(Ordering::Relaxed)), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
        if !won {
            if !view.Value.is_null() {
                let _ = UnmapViewOfFile(view);
            }
            let _ = CloseHandle(handle);
            return None;
        }
        OWN.lock().unwrap().push(udid.to_string());
        Some(Claim { udid: udid.to_string(), handle: handle.0 as isize, view: view.Value as usize })
    }
}

/// The window of the other copy of Mirrorly that holds `udid`, if one does
/// (0 if that copy has no window yet).
pub fn window_elsewhere(udid: &str) -> Option<isize> {
    if !valid_udid(udid) || held_here(udid) {
        return None;
    }
    unsafe {
        let handle = OpenFileMappingW(FILE_MAP_READ.0, false, &name(udid)).ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 8);
        let v = if view.Value.is_null() { 0 } else { word(view).load(Ordering::SeqCst) };
        if !view.Value.is_null() {
            let _ = UnmapViewOfFile(view);
        }
        let _ = CloseHandle(handle);
        (v & 1 == 1).then_some((v >> 1) as isize)
    }
}

/// Whether another copy of Mirrorly holds `udid`.
pub fn elsewhere(udid: &str) -> bool {
    window_elsewhere(udid).is_some()
}

/// Whether this copy holds `udid`.
pub fn held_here(udid: &str) -> bool {
    OWN.lock().unwrap().iter().any(|u| u == udid)
}

/// A named object that exists while this copy holds it.
#[derive(Debug)]
pub struct Named(isize);

impl Named {
    /// Create `name`: `None` if something already holds it.
    pub fn create(name: &str) -> Option<Named> {
        unsafe {
            let h = CreateMutexW(None, false, &HSTRING::from(name)).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Named(h.0 as isize))
        }
    }

    /// Whether some copy holds `name`.
    pub fn exists(name: &str) -> bool {
        unsafe {
            match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) {
                Ok(h) => {
                    let _ = CloseHandle(h);
                    true
                }
                Err(_) => false,
            }
        }
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut _));
        }
    }
}

fn showing_name(udid: &str) -> String {
    format!(r"Local\Mirrorly.Showing.{udid}")
}

/// Mark `udid` as this PC's display while the result is held.
pub fn mark_showing(udid: &str) -> Option<Named> {
    if !valid_udid(udid) {
        return None;
    }
    Named::create(&showing_name(udid))
}

/// Whether `udid` is this PC's display (in any copy of Mirrorly).
pub fn showing(udid: &str) -> bool {
    valid_udid(udid) && Named::exists(&showing_name(udid))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ids unique to each test: the claims are visible to everything
    // running as this user (other tests, a running Mirrorly).
    fn id(test: &str) -> String {
        format!("test-{test}-{}", std::process::id())
    }

    #[test]
    fn a_device_is_held_once() {
        let udid = id("once");
        let first = take(&udid).expect("free");
        assert!(take(&udid).is_none(), "already held");
        assert!(held_here(&udid));
        assert!(!elsewhere(&udid), "held by this copy, not another");
        drop(first);
        assert!(!held_here(&udid));
        let again = take(&udid).expect("free again after letting go");
        drop(again);
    }

    #[test]
    fn looking_does_not_block_the_next_claim() {
        let udid = id("look");
        let first = take(&udid).expect("free");
        // Another copy looking keeps the block open while it reads.
        let looker = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &name(&udid)) }.expect("open");
        drop(first);
        let second = take(&udid).expect("claimable while someone has the block open");
        unsafe {
            let _ = CloseHandle(looker);
        }
        drop(second);
    }

    #[test]
    fn records_the_window() {
        let udid = id("window");
        set_window(0x1234);
        let claim = take(&udid).expect("free");
        // As another copy would see it (this copy's own claims are hidden).
        OWN.lock().unwrap().retain(|u| *u != udid);
        assert_eq!(window_elsewhere(&udid), Some(0x1234));
        OWN.lock().unwrap().push(udid.clone());
        drop(claim);
        assert_eq!(window_elsewhere(&udid), None, "let go");
    }

    #[test]
    fn the_display_mark() {
        let udid = id("showing");
        assert!(!showing(&udid));
        let mark = mark_showing(&udid).expect("unmarked");
        assert!(showing(&udid));
        drop(mark);
        assert!(!showing(&udid));
    }

    #[test]
    fn a_named_object_is_held_once() {
        let name = format!(r"Local\Mirrorly.Test.{}", std::process::id());
        assert!(!Named::exists(&name));
        let first = Named::create(&name).expect("free");
        assert!(Named::exists(&name));
        assert!(Named::create(&name).is_none(), "held");
        drop(first);
        assert!(!Named::exists(&name));
    }

    #[test]
    fn odd_ids_are_refused() {
        assert!(take(r"..\x").is_none());
        assert!(!elsewhere(r"..\x"));
    }
}
