//! Cmd+W / Cmd+Shift+W close the frontmost PiP window.
//!
//! mpv players are separate accessory processes, so they do not own the menu
//! bar. macOS delivers Command shortcuts to Pipster instead, and the File >
//! Close item then targets the library window (or no-ops). Image PiPs live in
//! this process, but `performClose:` during key-equivalent handling does not
//! dismiss them either.
//!
//! A local monitor handles the shortcut while Pipster is active. A global
//! monitor covers the case where an mpv window itself is the active app.

use crate::player_host::AppController;
use block2::RcBlock;
use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

const KEY_W: u16 = 13;

thread_local! {
    static HOTKEY_APP: RefCell<Option<Rc<AppController>>> = const { RefCell::new(None) };
}

pub fn install(app: &Rc<AppController>) {
    HOTKEY_APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(app)));

    let local = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
        let handled = unsafe { close_from_local_event(event.as_ref()) };
        if handled {
            std::ptr::null_mut()
        } else {
            event.as_ptr()
        }
    });
    if let Some(token) = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &local)
    } {
        std::mem::forget(token);
    }
    std::mem::forget(local);

    let pool = app.pool_handle();
    let global = RcBlock::new(move |event: NonNull<NSEvent>| {
        let event = unsafe { event.as_ref() };
        let Some(chord) = close_chord(event) else {
            return;
        };
        if let Some(pid) = frontmost_mpv_pid(&pool.pids()) {
            if pool.quit_pid(pid) {
                tracing::info!(pid, shift = chord.shift, "closed mpv PiP via global Cmd+W");
            }
        }
    });
    if let Some(token) =
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &global)
    {
        std::mem::forget(token);
    }
    std::mem::forget(global);
}

struct CloseChord {
    shift: bool,
}

fn close_chord(event: &NSEvent) -> Option<CloseChord> {
    if event.isARepeat() {
        return None;
    }
    let flags = event.modifierFlags();
    if !flags.contains(NSEventModifierFlags::Command)
        || flags.contains(NSEventModifierFlags::Control)
        || flags.contains(NSEventModifierFlags::Option)
    {
        return None;
    }
    let chars = event
        .charactersIgnoringModifiers()
        .map(|s| s.to_string())
        .unwrap_or_default();
    // Match the character so non-US layouts still mean Cmd+W, not the ANSI keycode.
    let is_w = if chars.is_empty() {
        event.keyCode() == KEY_W
    } else {
        chars.eq_ignore_ascii_case("w")
    };
    if !is_w {
        return None;
    }
    Some(CloseChord {
        shift: flags.contains(NSEventModifierFlags::Shift),
    })
}

fn close_from_local_event(event: &NSEvent) -> bool {
    let Some(chord) = close_chord(event) else {
        return false;
    };
    let Some(app) = HOTKEY_APP.with(|slot| slot.borrow().clone()) else {
        return false;
    };
    close_frontmost(&app, chord.shift)
}

fn close_frontmost(app: &AppController, shift: bool) -> bool {
    let mpv: HashSet<u32> = app.mpv_pids().into_iter().collect();
    let images: HashSet<i64> = app.image_window_numbers().into_iter().collect();
    let our_pid = std::process::id();

    for win in on_screen_windows() {
        if !is_app_window_layer(win.layer) {
            continue;
        }
        if win.pid > 0 && mpv.contains(&(win.pid as u32)) {
            let closed = app.quit_mpv(win.pid as u32);
            if closed {
                tracing::info!(pid = win.pid, shift, "closed mpv PiP via Cmd+W");
            }
            return closed;
        }
        if win.pid as u32 == our_pid {
            if images.contains(&win.number) {
                let closed = app.close_image_window(win.number);
                if closed {
                    tracing::info!(window = win.number, shift, "closed image PiP via Cmd+W");
                }
                return closed;
            }
            // Library window is in front. Cmd+W keeps the system Close item.
            // Cmd+Shift+W keeps looking for a PiP underneath it.
            if !shift {
                return false;
            }
            continue;
        }
        return false;
    }
    false
}

/// Normal windows (0) and floating PiP (`NSFloatingWindowLevel`, 3).
/// Menu bar, Dock, and cursor sit on higher layers and stay out of the scan.
fn is_app_window_layer(layer: i64) -> bool {
    layer == 0 || layer == 3
}

/// True when a PiP is behind some other app. The library window is ignored so
/// it can sit in front of the PiPs without counting as "buried".
/// Front-to-back. Minimized windows are omitted by the on-screen list.
pub(crate) fn any_mini_buried(
    mpv: &HashSet<u32>,
    images: &HashSet<i64>,
    host_number: Option<i64>,
) -> bool {
    if mpv.is_empty() && images.is_empty() {
        return false;
    }
    let wins = on_screen_windows();
    if wins.is_empty() {
        return true;
    }
    let our_pid = std::process::id();
    let mut covered = false;
    for win in wins {
        if !is_app_window_layer(win.layer) {
            continue;
        }
        let is_host =
            host_number.is_some_and(|number| win.pid as u32 == our_pid && win.number == number);
        if is_host {
            continue;
        }
        let is_mpv = win.pid > 0 && mpv.contains(&(win.pid as u32));
        let is_image = win.pid as u32 == our_pid && images.contains(&win.number);
        if is_mpv || is_image {
            if covered {
                return true;
            }
        } else {
            covered = true;
        }
    }
    false
}

/// Frontmost on-screen window that belongs to one of our mpv processes.
fn frontmost_mpv_pid(pids: &[u32]) -> Option<u32> {
    let pids: HashSet<u32> = pids.iter().copied().collect();
    for win in on_screen_windows() {
        if !is_app_window_layer(win.layer) {
            continue;
        }
        if win.pid > 0 && pids.contains(&(win.pid as u32)) {
            return Some(win.pid as u32);
        }
        return None;
    }
    None
}

#[derive(Debug)]
struct ScreenWindow {
    pid: i32,
    number: i64,
    layer: i64,
}

fn on_screen_windows() -> Vec<ScreenWindow> {
    // On-screen, skip desktop icons. Front-to-back.
    const ON_SCREEN_EXCLUDE_DESKTOP: u32 = (1 << 0) | (1 << 4);
    let array = unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_EXCLUDE_DESKTOP, 0) };
    if array.is_null() {
        return Vec::new();
    }
    let array = CfArray(array);
    let count = unsafe { CFArrayGetCount(array.0) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(array.0, i) };
        if dict.is_null() {
            continue;
        }
        let Some(pid) = cf_i64(dict, unsafe { kCGWindowOwnerPID }) else {
            continue;
        };
        let Some(number) = cf_i64(dict, unsafe { kCGWindowNumber }) else {
            continue;
        };
        let layer = cf_i64(dict, unsafe { kCGWindowLayer }).unwrap_or(0);
        out.push(ScreenWindow {
            pid: pid as i32,
            number,
            layer,
        });
    }
    out
}

fn cf_i64(dict: *const c_void, key: *const c_void) -> Option<i64> {
    let value = unsafe { CFDictionaryGetValue(dict, key) };
    if value.is_null() {
        return None;
    }
    let mut out: i64 = 0;
    // CFNumberGetValue returns CoreFoundation `Boolean` (unsigned char), not `_Bool`.
    // 4 = kCFNumberSInt64Type.
    let ok = unsafe { CFNumberGetValue(value, 4, &mut out as *mut i64 as *mut c_void) };
    if ok != 0 {
        Some(out)
    } else {
        None
    }
}

struct CfArray(*const c_void);
impl Drop for CfArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    static kCGWindowOwnerPID: *const c_void;
    static kCGWindowNumber: *const c_void;
    static kCGWindowLayer: *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: i32, value: *mut c_void) -> u8;
    fn CFRelease(cf: *const c_void);
}

#[cfg(test)]
mod tests {
    #[test]
    fn on_screen_windows_have_real_pids() {
        let wins = super::on_screen_windows();
        assert!(
            !wins.is_empty(),
            "CGWindowList returned no windows; CoreGraphics keys may be wrong"
        );
        assert!(
            wins.iter().any(|w| w.pid > 1 && w.number > 0),
            "window records were not parsed: {wins:?}"
        );
    }
}
