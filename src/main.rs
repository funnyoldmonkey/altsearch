//! AltSearch — Ultra-fast, lightweight native Windows 11 system-wide search flyout.

#![windows_subsystem = "windows"]

mod actions;
mod calc;
mod frecency;
mod icons;
mod index;
mod model;
mod renderer;
mod scanner;
mod search;
mod semantic;
mod theme;
mod win_hook;
mod window;

use std::thread;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, PostMessageW, ASFW_ANY,
};

fn main() {
    let smoke_test = std::env::args().any(|a| a == "--smoke-test");
    let relaunch = std::env::args().any(|a| a == "--relaunch");
    let start_hidden = std::env::args().any(|a| a == "--background");

    if !smoke_test {
        if !start_hidden {
            actions::ensure_startup_registered();
        }

        let start = Instant::now();
        let mutex = loop {
            let m = unsafe { CreateMutexW(None, false, w!("Local\\AltSearch_SingleInstance_Mutex")) };
            let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            if !already {
                break m;
            }
            if relaunch && start.elapsed() < Duration::from_secs(5) {
                if let Ok(h) = m {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                }
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            if !start_hidden {
                if let Ok(existing) = unsafe { FindWindowW(w!("AltSearchWindowClass"), None) } {
                    if !existing.is_invalid() {
                        unsafe {
                            let _ = AllowSetForegroundWindow(ASFW_ANY);
                            let _ = PostMessageW(
                                existing,
                                window::WM_APP_TOGGLE_FLYOUT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            }
            if let Ok(h) = m {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
            return;
        };

        let code = window::run_app(false, start_hidden);
        if let Ok(h) = mutex {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        std::process::exit(code);
    } else {
        let code = window::run_app(true, false);
        std::process::exit(code);
    }
}
