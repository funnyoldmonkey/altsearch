//! Low-level Windows-key tap interceptor (`WH_KEYBOARD_LL`).
//! Solo `LWin` / `RWin` taps toggle AltSearch while suppressing the Start Menu via the
//! standard `0xE8` mask key, leaving `Win+<key>` shortcuts and taskbar Start clicks untouched.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CallNextHookEx, PostMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, ASFW_ANY, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::window::WM_APP_TOGGLE_FLYOUT;

const MASK_VK_CODE: u16 = 0xE8;

static TARGET_HWND_RAW: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKER: Cell<WinKeyTracker> = const { Cell::new(WinKeyTracker::new()) };
}

/// Pure state machine tracking solo Windows-key taps vs `Win+<key>` combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinKeyTracker {
    win_down: bool,
    active_vk: u32,
    other_key_pressed: bool,
}

impl WinKeyTracker {
    pub const fn new() -> Self {
        Self {
            win_down: false,
            active_vk: 0,
            other_key_pressed: false,
        }
    }

    #[inline]
    fn is_win_vk(vk: u32) -> bool {
        vk == VK_LWIN.0 as u32 || vk == VK_RWIN.0 as u32
    }

    /// Processes a key event and returns `true` only when a solo Windows key tap finishes.
    pub fn on_key_event(&mut self, is_down: bool, vk: u32, other_mod_held: bool) -> bool {
        if Self::is_win_vk(vk) {
            if is_down {
                if !self.win_down {
                    self.win_down = true;
                    self.active_vk = vk;
                    self.other_key_pressed = other_mod_held;
                } else if vk != self.active_vk {
                    self.other_key_pressed = true;
                }
                return false;
            } else if self.win_down {
                let is_solo = !self.other_key_pressed;
                self.win_down = false;
                self.active_vk = 0;
                self.other_key_pressed = false;
                return is_solo;
            }
            return false;
        }

        if is_down && self.win_down {
            self.other_key_pressed = true;
        }
        false
    }
}

/// RAII guard for the installed `WH_KEYBOARD_LL` hook.
pub struct WinKeyHook {
    hhook: HHOOK,
}

impl Drop for WinKeyHook {
    fn drop(&mut self) {
        TARGET_HWND_RAW.store(0, Ordering::Release);
        if !self.hhook.is_invalid() {
            unsafe {
                let _ = UnhookWindowsHookEx(self.hhook);
            }
        }
    }
}

pub fn install(hwnd: HWND) -> Option<WinKeyHook> {
    TARGET_HWND_RAW.store(hwnd.0 as usize, Ordering::Release);
    TRACKER.with(|t| t.set(WinKeyTracker::new()));
    let hhook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) }.ok()?;
    Some(WinKeyHook { hhook })
}

unsafe extern "system" fn ll_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode != HC_ACTION as i32 {
        return CallNextHookEx(None, ncode, wparam, lparam);
    }

    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    if (kb.flags.0 & LLKHF_INJECTED.0) != 0 {
        return CallNextHookEx(None, ncode, wparam, lparam);
    }

    let msg_id = wparam.0 as u32;
    let is_down = msg_id == WM_KEYDOWN || msg_id == WM_SYSKEYDOWN;
    let is_up = msg_id == WM_KEYUP || msg_id == WM_SYSKEYUP;
    if !is_down && !is_up {
        return CallNextHookEx(None, ncode, wparam, lparam);
    }

    let other_mod_held = is_down
        && WinKeyTracker::is_win_vk(kb.vkCode)
        && ((GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0
            || (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0
            || (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0);

    let solo_tap = TRACKER.with(|cell| {
        let mut st = cell.get();
        let res = st.on_key_event(is_down, kb.vkCode, other_mod_held);
        cell.set(st);
        res
    });

    if solo_tap {
        let mask_inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(MASK_VK_CODE),
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(MASK_VK_CODE),
                        dwFlags: KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            },
        ];
        SendInput(&mask_inputs, std::mem::size_of::<INPUT>() as i32);

        let raw = TARGET_HWND_RAW.load(Ordering::Acquire);
        if raw != 0 {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = PostMessageW(
                HWND(raw as *mut c_void),
                WM_APP_TOGGLE_FLYOUT,
                WPARAM(1),
                LPARAM(0),
            );
        }
    }

    CallNextHookEx(None, ncode, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LWIN: u32 = VK_LWIN.0 as u32;
    const RWIN: u32 = VK_RWIN.0 as u32;
    const KEY_E: u32 = b'E' as u32;
    const KEY_S: u32 = b'S' as u32;
    const LSHIFT: u32 = 0xA0;

    #[test]
    fn solo_lwin_and_rwin_tap_trigger() {
        let mut t = WinKeyTracker::new();
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(t.on_key_event(false, LWIN, false));

        assert!(!t.on_key_event(true, RWIN, false));
        assert!(t.on_key_event(false, RWIN, false));
    }

    #[test]
    fn hold_repeat_still_triggers_solo_release() {
        let mut t = WinKeyTracker::new();
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(t.on_key_event(false, LWIN, false));
    }

    #[test]
    fn win_combos_do_not_trigger() {
        let mut t = WinKeyTracker::new();
        // Win + E
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(!t.on_key_event(true, KEY_E, false));
        assert!(!t.on_key_event(false, KEY_E, false));
        assert!(!t.on_key_event(false, LWIN, false));

        // Win + Shift + S
        assert!(!t.on_key_event(true, LWIN, false));
        assert!(!t.on_key_event(true, LSHIFT, false));
        assert!(!t.on_key_event(true, KEY_S, false));
        assert!(!t.on_key_event(false, KEY_S, false));
        assert!(!t.on_key_event(false, LSHIFT, false));
        assert!(!t.on_key_event(false, LWIN, false));

        // Ctrl + Win
        assert!(!t.on_key_event(true, LWIN, true));
        assert!(!t.on_key_event(false, LWIN, false));
    }
}
