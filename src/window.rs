//! Win32 non-resizable Start-Menu-style flyout window, DWM Acrylic/Mica integration,
//! keyboard/mouse handling, global Alt+Space hotkey, and native right-click context menu.

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMSBT_MAINWINDOW,
    DWMSBT_TRANSIENTWINDOW, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey,
    MOD_ALT, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LBUTTON,
    VK_LEFT, VK_NEXT, VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowExW, FindWindowW,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IsWindow, IsWindowVisible, KillTimer, LoadCursorW,
    LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageTimeoutW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenu,
    TranslateMessage, CREATESTRUCTW, GWLP_HWNDPARENT, GWLP_USERDATA, HICON, HWND_TOPMOST,
    ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IDC_IBEAM, IMAGE_ICON, LR_DEFAULTCOLOR,
    MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, SMTO_ABORTIFHUNG, SMTO_NORMAL, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, TPM_LEFTBUTTON, TPM_RETURNCMD, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_CHAR, WM_CREATE, WM_DESTROY, WM_DPICHANGED, WM_HOTKEY, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NULL, WM_PAINT, WM_RBUTTONUP,
    WM_SETICON, WM_SETTINGCHANGE, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_APPWINDOW,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST, WS_POPUP,
};

use crate::actions::{
    can_open_with, can_rename, can_run_as_admin, copy_text_to_clipboard, init_shell_worker,
    open_item, open_with, read_text_from_clipboard, rename_item, reveal_in_explorer, run_as_admin,
    show_properties,
};
use crate::calc::{SharedRates, WM_APP_RATES_READY};
use crate::frecency::SharedUsage;
use crate::icons::{IconCache, WM_APP_ICON_READY};
use crate::index::SharedIndex;
use crate::model::{Category, EntryFlags, SearchHit};
use crate::renderer::{DisplayRow, HitTarget, RenameState, Renderer, UiState};
use crate::scanner::{ScannerController, WM_APP_INDEX_PROGRESS, WM_APP_INDEX_UPDATED};
use crate::search::{SearchEngine, WM_APP_SEARCH_READY};
use crate::theme::ThemePalette;

pub const WM_APP_TOGGLE_FLYOUT: u32 = 0x8000 + 105;
const WM_APP_REFOCUS_FLYOUT: u32 = 0x8000 + 107;

const FLYOUT_WIDTH_DIP: f32 = 700.0;
const FLYOUT_HEIGHT_DIP: f32 = 660.0;
const FLYOUT_MARGIN_DIP: f32 = 12.0;
const ABS_AUTOHIDE_FLAG: usize = 1;

const HOTKEY_ALT_SPACE_ID: i32 = 1;
const TIMER_CARET_ID: usize = 1;
const TIMER_TOAST_ID: usize = 2;
const TIMER_SCROLL_ID: usize = 3;

const MENU_OPEN: u32 = 1001;
const MENU_REVEAL: u32 = 1002;
const MENU_RUN_ADMIN: u32 = 1003;
const MENU_COPY_PATH: u32 = 1004;
const MENU_COPY_NAME: u32 = 1005;
const MENU_PROPERTIES: u32 = 1006;
const MENU_OPEN_WITH: u32 = 1007;
const MENU_RENAME: u32 = 1008;
const MENU_TOGGLE_PIN: u32 = 1009;

enum ContextMenuOutcome {
    None,
    Toast(&'static str),
    Hide { record_launch: bool },
    StartRename,
    TogglePin,
}

enum EditKeyOutcome {
    NotHandled,
    CursorMoved,
    TextChanged,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextDragTarget {
    Search,
    Rename,
}

enum DeferredWinAction {
    None,
    Hide { restore_prev_fg: bool },
    Close,
    ShowMenu(SearchHit, POINT),
}

struct AppWindow {
    hwnd: HWND,
    dpi: u32,
    shared_index: SharedIndex,
    usage: SharedUsage,
    rates: SharedRates,
    scanner: ScannerController,
    search_engine: SearchEngine,
    icons: IconCache,
    palette: ThemePalette,
    state: UiState,
    renderer: Option<Renderer>,
    pending_surrogate: Option<u16>,
    dragging_text: Option<TextDragTarget>,
    last_text_click: Option<(TextDragTarget, Instant, f32, u8)>,
    last_hide_time: Instant,
    owned_by_tray: Option<HWND>,
    prev_foreground_hwnd: Option<HWND>,
    peek_settle_until: Option<Instant>,
    peek_refocus_left: u8,
    in_context_menu: bool,
    is_smoke_test: bool,
    needs_redraw: bool,
}

impl AppWindow {
    fn trigger_search(&mut self) {
        self.search_engine.request_search(
            self.state.query.clone(),
            self.state.active_filter,
            self.state.semantic_mode,
        );
    }

    fn apply_theme(&mut self) {
        self.palette = ThemePalette::from_system(self.state.force_dark);
        let dark_val: i32 = i32::from(self.palette.is_dark);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const _ as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
        self.needs_redraw = true;
    }

    fn render_now(&mut self) {
        if let Some(ref mut r) = self.renderer {
            let _ = r.render(&mut self.state, &self.palette, &self.icons);
        }
        self.needs_redraw = false;
    }

    fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        insert_into_buffer(
            &mut self.state.query,
            &mut self.state.caret_byte,
            &mut self.state.sel_anchor_byte,
            text,
        );
        self.state.caret_visible = true;
        self.trigger_search();
        self.needs_redraw = true;
    }

    fn start_rename(&mut self, hit: &SearchHit) {
        let is_dir = hit.flags.has(EntryFlags::IS_DIR) || hit.category == Category::Folders;
        let disk_name = hit
            .full_path
            .rsplit('\\')
            .next()
            .unwrap_or(&hit.name);
        let lower = disk_name.to_lowercase();
        let (text, hidden_ext, sel_end) = if !is_dir
            && (lower.ends_with(".lnk") || lower.ends_with(".url") || lower.ends_with(".appref-ms"))
        {
            if let Some(dot) = disk_name.rfind('.') {
                let stem = disk_name[..dot].to_string();
                let ext = disk_name[dot..].to_string();
                let len = stem.len();
                (stem, Some(ext), len)
            } else {
                (disk_name.to_string(), None, disk_name.len())
            }
        } else {
            let full = disk_name.to_string();
            let sel = if !is_dir {
                full.rfind('.').filter(|&i| i > 0).unwrap_or(full.len())
            } else {
                full.len()
            };
            (full, None, sel)
        };

        let parent_display = if !hit.parent_path.is_empty() {
            hit.parent_path.clone()
        } else if let Some(pos) = hit.full_path.rfind('\\') {
            hit.full_path[..pos].to_string()
        } else {
            String::new()
        };

        self.state.rename = Some(RenameState {
            full_path: hit.full_path.clone(),
            parent_display,
            is_dir,
            hidden_ext,
            caret_byte: sel_end,
            sel_anchor_byte: if sel_end > 0 { Some(0) } else { None },
            text,
            error: None,
        });
        self.state.caret_visible = true;
        self.state.hovered = None;
        self.last_text_click = None;
        self.dragging_text = None;
        self.render_now();
    }

    fn handle_text_click(&mut self, hwnd: HWND, target: TextDragTarget, x_dip: f32, shift: bool) {
        let new_caret = match target {
            TextDragTarget::Search => self
                .renderer
                .as_ref()
                .map_or(self.state.query.len(), |r| r.hit_test_search_caret(&self.state, x_dip)),
            TextDragTarget::Rename => self
                .renderer
                .as_ref()
                .map_or(0, |r| r.hit_test_rename_caret(&self.state, x_dip)),
        };

        let click_count = if !shift {
            match self.last_text_click {
                Some((prev_t, prev_when, prev_x, prev_count))
                    if prev_t == target
                        && prev_when.elapsed() <= Duration::from_millis(450)
                        && (x_dip - prev_x).abs() <= 5.0 =>
                {
                    (prev_count % 3) + 1
                }
                _ => 1,
            }
        } else {
            1
        };
        self.last_text_click = Some((target, Instant::now(), x_dip, click_count));

        let (text, caret, anchor) = match target {
            TextDragTarget::Search => (
                self.state.query.as_str(),
                &mut self.state.caret_byte,
                &mut self.state.sel_anchor_byte,
            ),
            TextDragTarget::Rename => {
                let Some(ref mut ren) = self.state.rename else {
                    return;
                };
                (
                    ren.text.as_str(),
                    &mut ren.caret_byte,
                    &mut ren.sel_anchor_byte,
                )
            }
        };

        let mut start_capture = false;
        if shift {
            if anchor.is_none() {
                *anchor = Some(*caret);
            }
            *caret = new_caret;
            self.dragging_text = Some(target);
            start_capture = true;
        } else if click_count == 2 {
            let (lo, hi) = word_bounds_at(text, new_caret);
            *anchor = if lo < hi { Some(lo) } else { None };
            *caret = hi;
            self.dragging_text = None;
        } else if click_count == 3 {
            *anchor = if !text.is_empty() { Some(0) } else { None };
            *caret = text.len();
            self.dragging_text = None;
        } else {
            *anchor = Some(new_caret);
            *caret = new_caret;
            self.dragging_text = Some(target);
            start_capture = true;
        }

        self.state.caret_visible = true;
        self.render_now();
        if start_capture {
            unsafe {
                SetCapture(hwnd);
            }
        }
    }

    fn commit_rename(&mut self) {
        let Some(r) = self.state.rename.clone() else {
            return;
        };
        let final_name = match &r.hidden_ext {
            Some(ext) => format!("{}{}", r.text.trim(), ext),
            None => r.text.clone(),
        };
        match rename_item(&r.full_path, &final_name) {
            Ok(new_path) => {
                self.state.rename = None;
                if new_path != r.full_path {
                    let mut next = (*self.shared_index.snapshot()).clone();
                    next.apply_fs_changes(&[
                        (true, r.is_dir, r.full_path.clone()),
                        (false, r.is_dir, new_path.clone()),
                    ]);
                    self.shared_index.publish(next);
                    self.usage.migrate_path(&r.full_path, &new_path);
                    self.state.scan_status = self.scanner.status();
                    self.trigger_search();
                    self.state.set_toast(format!("Renamed to {}", final_name));
                }
                self.render_now();
            }
            Err(err_msg) => {
                if let Some(ref mut ren) = self.state.rename {
                    ren.error = Some(err_msg);
                }
                self.render_now();
            }
        }
    }

    /// Activates a row. Returns `true` if the flyout should hide afterward.
    fn activate_row(&mut self, row_idx: usize, reveal_only: bool) -> bool {
        let Some(row) = self.state.flat_rows.get(row_idx).cloned() else {
            return false;
        };
        match row {
            DisplayRow::CalcResult(ans) => {
                copy_text_to_clipboard(self.hwnd, &ans.copy_value);
                self.state.set_toast(format!("Copied {}", ans.copy_value));
                true
            }
            DisplayRow::Hit(hit) => {
                let key = SharedUsage::key_for_item(
                    &hit.full_path,
                    &hit.launch_target,
                    hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING),
                );
                self.usage.record_launch(&key);
                if reveal_only && !hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
                    reveal_in_explorer(&hit.full_path);
                } else {
                    open_item(&hit.launch_target);
                }
                true
            }
            DisplayRow::ShowMore { category, .. } => {
                self.state.active_filter = Some(category);
                self.state.scroll_y = 0.0;
                self.trigger_search();
                self.needs_redraw = true;
                false
            }
            DisplayRow::SectionHeader { .. } | DisplayRow::PinnedHeader { .. } => false,
        }
    }

    fn cycle_category(&mut self, backwards: bool) {
        let mut opts: Vec<Option<Category>> = Vec::with_capacity(Category::COUNT + 1);
        opts.push(None);
        for cat in Category::ALL {
            if self.state.results.category_counts[cat as usize] > 0
                || self.state.active_filter == Some(cat)
            {
                opts.push(Some(cat));
            }
        }
        if opts.len() <= 1 {
            return;
        }
        let cur = opts
            .iter()
            .position(|&x| x == self.state.active_filter)
            .unwrap_or(0);
        let next = if backwards {
            if cur == 0 {
                opts.len() - 1
            } else {
                cur - 1
            }
        } else {
            (cur + 1) % opts.len()
        };
        self.state.active_filter = opts[next];
        self.state.scroll_y = 0.0;
        self.state.target_scroll_y = 0.0;
        self.state.scroll_animating = false;
        self.trigger_search();
        self.needs_redraw = true;
    }
}

fn show_context_menu(
    hwnd: HWND,
    hit: &SearchHit,
    is_pinned: bool,
    client_pt: POINT,
) -> ContextMenuOutcome {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return ContextMenuOutcome::None;
        };
        let is_virtual = hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
        let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, w!("Open"));
        let pin_label = if is_pinned {
            w!("Unpin from Top")
        } else {
            w!("Pin to Top")
        };
        let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_PIN as usize, pin_label);
        if can_open_with(hit) {
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_WITH as usize, w!("Open with..."));
        }
        if can_run_as_admin(hit) {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_RUN_ADMIN as usize,
                w!("Run as Administrator"),
            );
        }
        if !is_virtual {
            let _ = AppendMenuW(menu, MF_STRING, MENU_REVEAL as usize, w!("Open Folder"));
        }
        if can_rename(hit) {
            let _ = AppendMenuW(menu, MF_STRING, MENU_RENAME as usize, w!("Rename"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, MENU_COPY_PATH as usize, w!("Copy Full Path"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_COPY_NAME as usize, w!("Copy Name"));
        if !is_virtual {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let props_label = if hit.flags.has(EntryFlags::IS_DIR)
                || hit.category == Category::Folders
            {
                w!("Folder Properties")
            } else {
                w!("File Properties")
            };
            let _ = AppendMenuW(menu, MF_STRING, MENU_PROPERTIES as usize, props_label);
        }

        let mut screen_pt = client_pt;
        let _ = ClientToScreen(hwnd, &mut screen_pt);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTBUTTON | TPM_RETURNCMD,
            screen_pt.x,
            screen_pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        match cmd.0 as u32 {
            MENU_OPEN => {
                open_item(&hit.launch_target);
                ContextMenuOutcome::Hide {
                    record_launch: true,
                }
            }
            MENU_TOGGLE_PIN => ContextMenuOutcome::TogglePin,
            MENU_OPEN_WITH => {
                open_with(&hit.full_path);
                ContextMenuOutcome::Hide {
                    record_launch: true,
                }
            }
            MENU_REVEAL => {
                reveal_in_explorer(&hit.full_path);
                ContextMenuOutcome::Hide {
                    record_launch: true,
                }
            }
            MENU_RENAME => ContextMenuOutcome::StartRename,
            MENU_RUN_ADMIN => {
                run_as_admin(&hit.launch_target);
                ContextMenuOutcome::Hide {
                    record_launch: true,
                }
            }
            MENU_COPY_PATH => {
                copy_text_to_clipboard(hwnd, &hit.full_path);
                ContextMenuOutcome::Toast("Copied full path to clipboard")
            }
            MENU_COPY_NAME => {
                copy_text_to_clipboard(hwnd, &hit.name);
                ContextMenuOutcome::Toast("Copied name to clipboard")
            }
            MENU_PROPERTIES => {
                show_properties(&hit.full_path);
                ContextMenuOutcome::Hide {
                    record_launch: false,
                }
            }
            _ => ContextMenuOutcome::None,
        }
    }
}

/// Computes the Windows 11 Start-Menu-style flyout rectangle, effective monitor DPI,
/// target monitor handle, and whether auto-hide taskbar is currently enabled.
fn compute_flyout_rect_and_dpi() -> (RECT, u32, HMONITOR, bool) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let dpi = if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
        .is_ok()
    {
        dpi_x.max(96)
    } else {
        96
    };
    let scale = dpi as f32 / 96.0;
    let margin = (FLYOUT_MARGIN_DIP * scale).round() as i32;

    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let has_mi = unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool();
    let mon = if has_mi {
        mi.rcMonitor
    } else {
        RECT {
            left: 0,
            top: 0,
            right: (1920.0 * scale) as i32,
            bottom: (1080.0 * scale) as i32,
        }
    };
    let work = if has_mi { mi.rcWork } else { mon };

    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    let tb_state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) };
    let autohide = (tb_state & ABS_AUTOHIDE_FLAG) != 0;

    let anchor_bottom = if !autohide && work.bottom < mon.bottom {
        work.bottom
    } else {
        // Auto-hide taskbar (or work == mon): reserve taskbar height so flyout always floats
        // cleanly above the taskbar line itself, matching the Windows 11 Start Menu.
        let default_tb_h = (48.0 * scale).round() as i32;
        let min_tb_h = (40.0 * scale).round() as i32;
        let max_tb_h = (72.0 * scale).round() as i32;
        let mut taskbar_h = default_tb_h;
        if let Ok(tray) = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) } {
            if !tray.is_invalid() {
                let mut tray_rc = RECT::default();
                if unsafe { GetWindowRect(tray, &mut tray_rc) }.is_ok() {
                    let h = tray_rc.bottom - tray_rc.top;
                    if h >= min_tb_h && h <= max_tb_h {
                        taskbar_h = h;
                    }
                }
            }
        }
        mon.bottom - taskbar_h
    };

    let mon_w = (mon.right - mon.left).max(400);
    let avail_h = (anchor_bottom - mon.top).max(400);
    let win_w = ((FLYOUT_WIDTH_DIP * scale).round() as i32).min(mon_w - margin * 2);
    let win_h = ((FLYOUT_HEIGHT_DIP * scale).round() as i32).min(avail_h - margin * 2);

    let x = mon.left + (mon_w - win_w) / 2;
    let y = (anchor_bottom - margin - win_h).max(mon.top + margin);

    (
        RECT {
            left: x,
            top: y,
            right: x + win_w,
            bottom: y + win_h,
        },
        dpi,
        hmon,
        autohide,
    )
}

fn find_taskbar_on_monitor(hmon: HMONITOR) -> Option<HWND> {
    unsafe {
        let primary = FindWindowW(w!("Shell_TrayWnd"), None).ok();
        if let Some(tray) = primary {
            if !tray.is_invalid() && MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST) == hmon {
                return Some(tray);
            }
        }

        let mut prev = HWND::default();
        while let Ok(sec) =
            FindWindowExW(HWND::default(), prev, w!("Shell_SecondaryTrayWnd"), PCWSTR::null())
        {
            if sec.is_invalid() {
                break;
            }
            if MonitorFromWindow(sec, MONITOR_DEFAULTTONEAREST) == hmon {
                return Some(sec);
            }
            prev = sec;
        }

        primary.filter(|t| !t.is_invalid())
    }
}

fn start_scroll_animation(hwnd: HWND, a: &mut AppWindow) {
    a.state.last_scroll_tick = Instant::now();
    a.state.scroll_animating = true;
    unsafe {
        SetTimer(hwnd, TIMER_SCROLL_ID, 10, None);
    }
}

fn show_flyout(hwnd: HWND, app: &RefCell<AppWindow>, peek_taskbar: bool) {
    let (r, dpi, hmon, autohide) = compute_flyout_rect_and_dpi();
    let w = (r.right - r.left).max(1) as u32;
    let h = (r.bottom - r.top).max(1) as u32;

    let tray_to_peek = if peek_taskbar && autohide {
        find_taskbar_on_monitor(hmon)
    } else {
        None
    };
    let prev_fg_opt = if tray_to_peek.is_some() {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_invalid() && fg != hwnd && Some(fg) != tray_to_peek {
            Some(fg)
        } else {
            None
        }
    } else {
        None
    };

    {
        if let Ok(mut a) = app.try_borrow_mut() {
            a.dpi = dpi;
            a.dragging_text = None;
            a.last_text_click = None;
            a.owned_by_tray = tray_to_peek;
            a.prev_foreground_hwnd = prev_fg_opt;
            if tray_to_peek.is_some() {
                a.peek_settle_until = Some(Instant::now() + Duration::from_millis(350));
                a.peek_refocus_left = 4;
            } else {
                a.peek_settle_until = None;
                a.peek_refocus_left = 0;
            }
            a.state.rename = None;
            a.state.semantic_mode = true;
            a.state.query.clear();
            a.state.caret_byte = 0;
            a.state.sel_anchor_byte = None;
            a.state.active_filter = None;
            a.state.scroll_y = 0.0;
            a.state.target_scroll_y = 0.0;
            a.state.scroll_animating = false;
            a.state.caret_visible = true;
            if let Some(ref mut ren) = a.renderer {
                let _ = ren.resize(w, h, dpi as f32);
            }
            a.trigger_search();
            a.render_now();
        }
    }

    unsafe {
        if let Some(tray) = tray_to_peek {
            force_foreground(tray);
            let _ = SendMessageTimeoutW(
                tray,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_NORMAL,
                40,
                None,
            );
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, tray.0 as isize);
        } else {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
        }
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            r.left,
            r.top,
            w as i32,
            h as i32,
            SWP_SHOWWINDOW,
        );
        force_foreground(hwnd);
    }
}

fn is_taskbar_focus_bounce(
    hwnd: HWND,
    owned_by_tray: Option<HWND>,
    prev_fg: Option<HWND>,
) -> bool {
    unsafe {
        if (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0
            || (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0
        {
            return false;
        }
        let fg = GetForegroundWindow();
        if fg.is_invalid() || fg == hwnd || Some(fg) == prev_fg {
            return true;
        }
        if let Some(tray) = owned_by_tray {
            if fg == tray {
                return true;
            }
            let mut tray_pid = 0u32;
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(tray, Some(&mut tray_pid));
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            if tray_pid != 0 && fg_pid == tray_pid {
                return true;
            }
        }
    }
    false
}

fn force_foreground(hwnd: HWND) {
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() {
            return;
        }
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.is_invalid() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        if fg_tid != 0 && fg_tid != cur_tid {
            let attached = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        } else {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn hide_flyout(hwnd: HWND, app: &RefCell<AppWindow>, restore_prev_fg: bool) {
    let mut owned_tray = None;
    let mut prev_fg = None;
    if let Ok(mut a) = app.try_borrow_mut() {
        a.last_hide_time = Instant::now();
        a.dragging_text = None;
        a.last_text_click = None;
        owned_tray = a.owned_by_tray.take();
        prev_fg = a.prev_foreground_hwnd.take();
        a.peek_settle_until = None;
        a.peek_refocus_left = 0;
        a.state.hovered = None;
        a.state.rename = None;
        a.state.scroll_animating = false;
    }
    unsafe {
        let _ = KillTimer(hwnd, TIMER_SCROLL_ID);
        if owned_tray.is_some() {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
        }
        let _ = ShowWindow(hwnd, SW_HIDE);
        if restore_prev_fg {
            if let (Some(tray), Some(prev)) = (owned_tray, prev_fg) {
                if IsWindow(prev).as_bool() {
                    let cur_fg = GetForegroundWindow();
                    if cur_fg == tray || cur_fg == hwnd || cur_fg.is_invalid() {
                        let _ = SetForegroundWindow(prev);
                    }
                }
            }
        }
    }
}

pub fn run_app(smoke_test: bool, start_hidden: bool) -> i32 {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let hmodule = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hinstance = HINSTANCE::from(hmodule);
    let class_name = w!("AltSearchWindowClass");

    let hicon = unsafe {
        LoadImageW(
            hinstance,
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            32,
            32,
            LR_DEFAULTCOLOR,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    };
    let hicon_sm = unsafe {
        LoadImageW(
            hinstance,
            PCWSTR(1usize as *const u16),
            IMAGE_ICON,
            16,
            16,
            LR_DEFAULTCOLOR,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        hIcon: hicon,
        hIconSm: hicon_sm,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: class_name,
        ..Default::default()
    };

    unsafe {
        if RegisterClassExW(&wc) == 0 && GetLastError().0 != 1410 {
            return 1;
        }
    }

    let shared_index = SharedIndex::new(if smoke_test {
        crate::scanner::build_phase1_priority_index()
    } else {
        crate::index::ArenaIndex::new()
    });
    let scanner = ScannerController::new(shared_index.clone());
    if !smoke_test {
        scanner.start(true);
    }
    let usage = if smoke_test {
        SharedUsage::empty()
    } else {
        SharedUsage::load()
    };
    let rates = SharedRates::new(!smoke_test);
    let search_engine = SearchEngine::new(shared_index.clone(), usage.clone(), rates.clone());
    let icons = IconCache::new();
    let palette = ThemePalette::from_system(None);
    let state = UiState::new(scanner.status(), true);

    let app = Rc::new(RefCell::new(AppWindow {
        hwnd: HWND::default(),
        dpi: 96,
        shared_index,
        usage: usage.clone(),
        rates: rates.clone(),
        scanner,
        search_engine,
        icons,
        palette,
        state,
        renderer: None,
        pending_surrogate: None,
        dragging_text: None,
        last_text_click: None,
        last_hide_time: Instant::now() - Duration::from_secs(10),
        owned_by_tray: None,
        prev_foreground_hwnd: None,
        peek_settle_until: None,
        peek_refocus_left: 0,
        in_context_menu: false,
        is_smoke_test: smoke_test,
        needs_redraw: true,
    }));

    let (initial_rect, init_dpi, _, _) = compute_flyout_rect_and_dpi();
    let init_w = initial_rect.right - initial_rect.left;
    let init_h = initial_rect.bottom - initial_rect.top;

    let raw_ptr = Rc::into_raw(app.clone()) as *mut c_void;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST,
            class_name,
            w!("AltSearch"),
            WS_POPUP,
            if smoke_test { -2000 } else { initial_rect.left },
            if smoke_test { -2000 } else { initial_rect.top },
            init_w,
            init_h,
            None,
            None,
            hinstance,
            Some(raw_ptr),
        )
    };

    let Ok(hwnd) = hwnd else {
        unsafe {
            let _ = Rc::from_raw(raw_ptr as *const RefCell<AppWindow>);
        }
        return 1;
    };

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(init_dpi);
    {
        let mut a = app.borrow_mut();
        a.hwnd = hwnd;
        a.dpi = dpi;
    }

    // Allow WM_APP_TOGGLE_FLYOUT across UIPI boundaries so non-admin launches can always toggle
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_APP_TOGGLE_FLYOUT, MSGFLT_ALLOW, None);
    }

    // Bind big & small embedded icons for Taskbar & Alt+Tab
    unsafe {
        if !hicon.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_BIG as usize),
                LPARAM(hicon.0 as isize),
            );
        }
        if !hicon_sm.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_SMALL as usize),
                LPARAM(hicon_sm.0 as isize),
            );
        }
    }

    // Apply Windows 11 Start-Menu Acrylic backdrop (with Mica fallback) + rounded corners
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let backdrop_ok = unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let acrylic = DWMSBT_TRANSIENTWINDOW;
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &acrylic as *const _ as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
        .is_ok()
        {
            true
        } else {
            let mica = DWMSBT_MAINWINDOW;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &mica as *const _ as *const c_void,
                std::mem::size_of::<i32>() as u32,
            )
            .is_ok()
        }
    };

    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let cw = (rc.right - rc.left).max(1) as u32;
    let ch = (rc.bottom - rc.top).max(1) as u32;

    {
        let mut a = app.borrow_mut();
        a.state.mica_supported = backdrop_ok;
        a.apply_theme();

        match Renderer::new(hwnd, cw, ch, dpi as f32) {
            Ok(r) => a.renderer = Some(r),
            Err(_) => return 2,
        }

        a.scanner.set_hwnd(hwnd);
        a.state.scan_status = a.scanner.status();
        a.search_engine.set_hwnd(hwnd);
        a.icons.set_hwnd(hwnd);
    }

    if smoke_test {
        if cw < 400 || ch < 400 {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return 5;
        }
        if hicon.is_invalid() || hicon_sm.is_invalid() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return 4;
        }
        {
            let mut a = app.borrow_mut();
            let snap = a.shared_index.snapshot();
            let res = crate::search::execute_search(
                &snap,
                "settings",
                None,
                false,
                &a.usage,
                &a.rates,
                None,
                1,
                None,
            )
            .expect("smoke-test search failed");
            if res.total_matches == 0 {
                drop(a);
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return 3;
            }
            a.state.results = res;
            a.state.rebuild_flat_rows(false);
            a.render_now();
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return 0;
    }

    if !start_hidden {
        {
            let mut a = app.borrow_mut();
            let snap = a.shared_index.snapshot();
            if !snap.entries.is_empty() {
                if let Some(res) = crate::search::execute_search(
                    &snap,
                    "",
                    None,
                    false,
                    &a.usage,
                    &a.rates,
                    None,
                    1,
                    None,
                ) {
                    a.state.results = res;
                    a.state.rebuild_flat_rows(false);
                }
            } else {
                a.trigger_search();
            }
            a.render_now();
        }

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            force_foreground(hwnd);
        }
    } else {
        let mut a = app.borrow_mut();
        a.trigger_search();
    }

    unsafe {
        let _ = RegisterHotKey(
            hwnd,
            HOTKEY_ALT_SPACE_ID,
            MOD_ALT,
            VK_SPACE.0 as u32,
        );
        SetTimer(hwnd, TIMER_CARET_ID, 530, None);
        SetTimer(hwnd, TIMER_TOAST_ID, 250, None);
    }

    init_shell_worker();
    rates.refresh_async(hwnd);
    let _win_hook = crate::win_hook::install(hwnd);

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if let Ok(mut a) = app.try_borrow_mut() {
                if a.needs_redraw {
                    a.render_now();
                }
            }
        }
    }

    0
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return LRESULT(0);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppWindow>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &*ptr;

    match msg {
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w == 0 || h == 0 {
                return LRESULT(0);
            }
            if let Ok(mut a) = app.try_borrow_mut() {
                let dpi = a.dpi as f32;
                if let Some(ref mut r) = a.renderer {
                    let _ = r.resize(w, h, dpi);
                }
                a.render_now();
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let (r, mon_dpi, _, _) = compute_flyout_rect_and_dpi();
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(mon_dpi);
            {
                if let Ok(mut a) = app.try_borrow_mut() {
                    a.dpi = new_dpi;
                }
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOACTIVATE,
            );
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            if let Ok(mut a) = app.try_borrow_mut() {
                let dpi_f = a.dpi as f32;
                if let Some(ref mut ren) = a.renderer {
                    let _ = ren.resize(
                        (rc.right - rc.left).max(1) as u32,
                        (rc.bottom - rc.top).max(1) as u32,
                        dpi_f,
                    );
                }
                a.render_now();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            if let Ok(mut a) = app.try_borrow_mut() {
                a.render_now();
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if let Ok(mut a) = app.try_borrow_mut() {
                if a.state.force_dark.is_none() {
                    a.apply_theme();
                    a.render_now();
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            let mut should_hide = false;
            let mut should_refocus = false;
            if let Ok(mut a) = app.try_borrow_mut() {
                if active {
                    a.state.caret_visible = true;
                    a.needs_redraw = true;
                } else if !a.in_context_menu && !a.is_smoke_test {
                    let in_settle = a.peek_settle_until.is_some_and(|u| Instant::now() < u);
                    if in_settle
                        && a.peek_refocus_left > 0
                        && is_taskbar_focus_bounce(hwnd, a.owned_by_tray, a.prev_foreground_hwnd)
                    {
                        a.peek_refocus_left -= 1;
                        should_refocus = true;
                    } else {
                        should_hide = true;
                    }
                }
            }
            if should_refocus {
                let _ = PostMessageW(hwnd, WM_APP_REFOCUS_FLYOUT, WPARAM(0), LPARAM(0));
            } else if should_hide {
                hide_flyout(hwnd, app, false);
            }
            LRESULT(0)
        }
        WM_APP_REFOCUS_FLYOUT => {
            if IsWindowVisible(hwnd).as_bool() {
                force_foreground(hwnd);
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_ALT_SPACE_ID {
                if IsWindowVisible(hwnd).as_bool() {
                    hide_flyout(hwnd, app, true);
                } else {
                    show_flyout(hwnd, app, false);
                }
            }
            LRESULT(0)
        }
        WM_APP_TOGGLE_FLYOUT => {
            if IsWindowVisible(hwnd).as_bool() {
                hide_flyout(hwnd, app, true);
            } else {
                let from_win_key = wparam.0 == 1;
                let allow_show = from_win_key
                    || app
                        .try_borrow()
                        .map_or(true, |a| a.last_hide_time.elapsed() > Duration::from_millis(180));
                if allow_show {
                    show_flyout(hwnd, app, from_win_key);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let mut stop_scroll_timer = false;
            if let Ok(mut a) = app.try_borrow_mut() {
                if wparam.0 == TIMER_SCROLL_ID {
                    let animating = a.state.step_smooth_scroll();
                    a.render_now();
                    if !animating {
                        stop_scroll_timer = true;
                    }
                } else if wparam.0 == TIMER_CARET_ID {
                    if IsWindowVisible(hwnd).as_bool() {
                        a.state.caret_visible = !a.state.caret_visible;
                        a.render_now();
                    }
                } else if wparam.0 == TIMER_TOAST_ID {
                    if let Some((_, when)) = a.state.toast {
                        if when.elapsed().as_secs_f32() >= 1.8 {
                            a.state.toast = None;
                            a.render_now();
                        }
                    }
                }
            }
            if stop_scroll_timer {
                let _ = KillTimer(hwnd, TIMER_SCROLL_ID);
            }
            LRESULT(0)
        }
        WM_APP_INDEX_PROGRESS => {
            if let Ok(mut a) = app.try_borrow_mut() {
                a.state.scan_status = a.scanner.status();
                if IsWindowVisible(hwnd).as_bool() {
                    a.render_now();
                }
            }
            LRESULT(0)
        }
        WM_APP_INDEX_UPDATED => {
            if let Ok(mut a) = app.try_borrow_mut() {
                a.state.scan_status = a.scanner.status();
                a.trigger_search();
                if IsWindowVisible(hwnd).as_bool() {
                    a.render_now();
                }
            }
            LRESULT(0)
        }
        WM_APP_SEARCH_READY => {
            if let Ok(mut a) = app.try_borrow_mut() {
                let res = a.search_engine.latest_results();
                let keep = res.query == a.state.query && res.filter == a.state.active_filter;
                a.state.results = res;
                a.state.rebuild_flat_rows(keep);
                if IsWindowVisible(hwnd).as_bool() {
                    a.render_now();
                }
            }
            LRESULT(0)
        }
        WM_APP_ICON_READY => {
            if let Ok(mut a) = app.try_borrow_mut() {
                if IsWindowVisible(hwnd).as_bool() {
                    a.render_now();
                }
            }
            LRESULT(0)
        }
        WM_APP_RATES_READY => {
            if let Ok(mut a) = app.try_borrow_mut() {
                if IsWindowVisible(hwnd).as_bool() && !a.state.query.is_empty() {
                    a.trigger_search();
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let ch_u16 = wparam.0 as u16;
            let ctrl_down = (GetKeyState(VK_CONTROL.0 as i32) & (0x8000u16 as i16)) != 0;
            if ctrl_down {
                return LRESULT(0);
            }
            let mut a = app.borrow_mut();
            if (0xD800..=0xDBFF).contains(&ch_u16) {
                a.pending_surrogate = Some(ch_u16);
                return LRESULT(0);
            }
            let ch = if (0xDC00..=0xDFFF).contains(&ch_u16) {
                if let Some(hi) = a.pending_surrogate.take() {
                    let pair = [hi, ch_u16];
                    String::from_utf16_lossy(&pair).chars().next()
                } else {
                    None
                }
            } else {
                a.pending_surrogate = None;
                char::from_u32(ch_u16 as u32)
            };

            if let Some(c) = ch {
                if !c.is_control() {
                    let mut buf = [0u8; 4];
                    let s = c.encode_utf8(&mut buf);
                    if let Some(ref mut ren) = a.state.rename {
                        insert_into_buffer(
                            &mut ren.text,
                            &mut ren.caret_byte,
                            &mut ren.sel_anchor_byte,
                            s,
                        );
                        ren.error = None;
                        a.state.caret_visible = true;
                        a.needs_redraw = true;
                    } else {
                        a.insert_text(s);
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) & (0x8000u16 as i16)) != 0;
            let shift = (GetKeyState(VK_SHIFT.0 as i32) & (0x8000u16 as i16)) != 0;
            let mut hide_restore_fg: Option<bool> = None;
            {
                let mut a = app.borrow_mut();
                a.state.caret_visible = true;

                if a.state.rename.is_some() {
                    if vk == VK_RETURN.0 {
                        a.commit_rename();
                    } else if vk == VK_ESCAPE.0 {
                        a.state.rename = None;
                        a.needs_redraw = true;
                    } else if let Some(ref mut ren) = a.state.rename {
                        match handle_edit_keydown(
                            hwnd,
                            &mut ren.text,
                            &mut ren.caret_byte,
                            &mut ren.sel_anchor_byte,
                            vk,
                            ctrl,
                            shift,
                        ) {
                            EditKeyOutcome::TextChanged => {
                                ren.error = None;
                                a.needs_redraw = true;
                            }
                            EditKeyOutcome::CursorMoved => {
                                a.needs_redraw = true;
                            }
                            EditKeyOutcome::NotHandled => {}
                        }
                    }
                } else {
                    let outcome = {
                        let st = &mut a.state;
                        handle_edit_keydown(
                            hwnd,
                            &mut st.query,
                            &mut st.caret_byte,
                            &mut st.sel_anchor_byte,
                            vk,
                            ctrl,
                            shift,
                        )
                    };
                    match outcome {
                        EditKeyOutcome::TextChanged => {
                            a.trigger_search();
                            a.needs_redraw = true;
                        }
                        EditKeyOutcome::CursorMoved => {
                            a.needs_redraw = true;
                        }
                        EditKeyOutcome::NotHandled => {
                            if ctrl && vk == b'C' as u16 {
                                if let Some(hit) = a.state.selected_hit().cloned() {
                                    copy_text_to_clipboard(hwnd, &hit.full_path);
                                    a.state.set_toast("Copied full path to clipboard");
                                    a.needs_redraw = true;
                                }
                            } else if vk == VK_UP.0 {
                                a.state.move_selection(-1);
                                if (a.state.target_scroll_y - a.state.scroll_y).abs() > 0.35 {
                                    start_scroll_animation(hwnd, &mut a);
                                }
                                a.needs_redraw = true;
                            } else if vk == VK_DOWN.0 {
                                a.state.move_selection(1);
                                if (a.state.target_scroll_y - a.state.scroll_y).abs() > 0.35 {
                                    start_scroll_animation(hwnd, &mut a);
                                }
                                a.needs_redraw = true;
                            } else if vk == VK_PRIOR.0 {
                                a.state.move_selection(-8);
                                if (a.state.target_scroll_y - a.state.scroll_y).abs() > 0.35 {
                                    start_scroll_animation(hwnd, &mut a);
                                }
                                a.needs_redraw = true;
                            } else if vk == VK_NEXT.0 {
                                a.state.move_selection(8);
                                if (a.state.target_scroll_y - a.state.scroll_y).abs() > 0.35 {
                                    start_scroll_animation(hwnd, &mut a);
                                }
                                a.needs_redraw = true;
                            } else if vk == VK_TAB.0 {
                                a.cycle_category(shift);
                            } else if vk == VK_RETURN.0 {
                                if let Some(sel) = a.state.selected_row {
                                    let is_calc = matches!(
                                        a.state.flat_rows.get(sel),
                                        Some(DisplayRow::CalcResult(_))
                                    );
                                    if a.activate_row(sel, ctrl) {
                                        hide_restore_fg = Some(is_calc);
                                    }
                                }
                            } else if vk == VK_ESCAPE.0 {
                                if !a.state.query.is_empty() || a.state.active_filter.is_some() {
                                    a.state.query.clear();
                                    a.state.caret_byte = 0;
                                    a.state.sel_anchor_byte = None;
                                    a.state.active_filter = None;
                                    a.trigger_search();
                                    a.needs_redraw = true;
                                } else {
                                    hide_restore_fg = Some(true);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(restore_prev_fg) = hide_restore_fg {
                hide_flyout(hwnd, app, restore_prev_fg);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let Ok(mut a) = app.try_borrow_mut() else {
                return LRESULT(0);
            };
            let scale = a.dpi as f32 / 96.0;
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;

            if a.state.dragging_scrollbar {
                let vp = a.state.list_viewport;
                let track_h = (vp.bottom - vp.top - 8.0).max(20.0);
                let dy = y - a.state.drag_start_y;
                let scroll_delta = (dy / track_h) * a.state.content_height;
                let clamped =
                    (a.state.drag_start_scroll + scroll_delta).clamp(0.0, a.state.max_scroll);
                a.state.scroll_y = clamped;
                a.state.target_scroll_y = clamped;
                a.state.scroll_animating = false;
                a.render_now();
                return LRESULT(0);
            }

            if let Some(drag_target) = a.dragging_text {
                if let Ok(cur) = LoadCursorW(None, IDC_IBEAM) {
                    windows::Win32::UI::WindowsAndMessaging::SetCursor(cur);
                }
                let changed = match drag_target {
                    TextDragTarget::Search => {
                        let new_caret = a
                            .renderer
                            .as_ref()
                            .map_or(a.state.query.len(), |r| r.hit_test_search_caret(&a.state, x));
                        let prev = a.state.caret_byte;
                        a.state.caret_byte = new_caret;
                        prev != new_caret
                    }
                    TextDragTarget::Rename => {
                        let new_caret = a
                            .renderer
                            .as_ref()
                            .map_or(0, |r| r.hit_test_rename_caret(&a.state, x));
                        if let Some(ref mut ren) = a.state.rename {
                            let prev = ren.caret_byte;
                            ren.caret_byte = new_caret;
                            prev != new_caret
                        } else {
                            false
                        }
                    }
                };
                if changed {
                    a.state.caret_visible = true;
                    a.render_now();
                }
                return LRESULT(0);
            }

            let hit = a.state.hit_test(x, y);
            let cursor_id = match hit {
                Some(HitTarget::SearchBox) | Some(HitTarget::RenameInput) => IDC_IBEAM,
                Some(HitTarget::ClearBtn)
                | Some(HitTarget::SemanticBtn)
                | Some(HitTarget::ThemeBtn)
                | Some(HitTarget::RescanBtn)
                | Some(HitTarget::QuitBtn)
                | Some(HitTarget::CategoryPill(_))
                | Some(HitTarget::ResultRow(_))
                | Some(HitTarget::RowRevealBtn(_))
                | Some(HitTarget::RowPropertiesBtn(_))
                | Some(HitTarget::ShowMoreRow(_))
                | Some(HitTarget::RenameConfirmBtn)
                | Some(HitTarget::RenameCancelBtn) => IDC_HAND,
                _ => IDC_ARROW,
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                windows::Win32::UI::WindowsAndMessaging::SetCursor(cur);
            }
            if hit != a.state.hovered {
                a.state.hovered = hit;
                a.render_now();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let shift = (GetKeyState(VK_SHIFT.0 as i32) & (0x8000u16 as i16)) != 0;
            let mut action = DeferredWinAction::None;
            {
                let mut a = app.borrow_mut();
                let scale = a.dpi as f32 / 96.0;
                let x = sx as f32 / scale;
                let y = sy as f32 / scale;
                let target = a.state.hit_test(x, y);

                match target {
                    Some(HitTarget::QuitBtn) => {
                        action = DeferredWinAction::Close;
                    }
                    Some(HitTarget::ThemeBtn) => {
                        let next_dark = !a.palette.is_dark;
                        a.state.force_dark = Some(next_dark);
                        a.apply_theme();
                        a.render_now();
                    }
                    Some(HitTarget::RescanBtn) => {
                        a.scanner.trigger_rescan();
                        a.state.set_toast("Rescanning all fixed drives...");
                        a.render_now();
                    }
                    Some(HitTarget::ClearBtn) => {
                        a.state.query.clear();
                        a.state.caret_byte = 0;
                        a.state.sel_anchor_byte = None;
                        a.trigger_search();
                        a.render_now();
                    }
                    Some(HitTarget::SemanticBtn) => {
                        a.state.semantic_mode = !a.state.semantic_mode;
                        a.state.scroll_y = 0.0;
                        a.state.target_scroll_y = 0.0;
                        a.state.scroll_animating = false;
                        a.trigger_search();
                        a.render_now();
                    }
                    Some(HitTarget::SearchBox) => {
                        a.handle_text_click(hwnd, TextDragTarget::Search, x, shift);
                    }
                    Some(HitTarget::CategoryPill(cat_opt)) => {
                        a.state.active_filter = cat_opt;
                        a.state.scroll_y = 0.0;
                        a.state.target_scroll_y = 0.0;
                        a.state.scroll_animating = false;
                        a.trigger_search();
                        a.render_now();
                    }
                    Some(HitTarget::RowRevealBtn(idx)) => {
                        if let Some(DisplayRow::Hit(hit)) = a.state.flat_rows.get(idx).cloned() {
                            let key = SharedUsage::key_for_item(
                                &hit.full_path,
                                &hit.launch_target,
                                hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING),
                            );
                            a.usage.record_launch(&key);
                            reveal_in_explorer(&hit.full_path);
                            action = DeferredWinAction::Hide {
                                restore_prev_fg: false,
                            };
                        }
                    }
                    Some(HitTarget::RowPropertiesBtn(idx)) => {
                        if let Some(DisplayRow::Hit(hit)) = a.state.flat_rows.get(idx).cloned() {
                            a.state.selected_row = Some(idx);
                            a.in_context_menu = true;
                            a.render_now();
                            action = DeferredWinAction::ShowMenu(hit, POINT { x: sx, y: sy });
                        }
                    }
                    Some(HitTarget::ResultRow(idx)) => {
                        a.state.selected_row = Some(idx);
                        let is_calc = matches!(
                            a.state.flat_rows.get(idx),
                            Some(DisplayRow::CalcResult(_))
                        );
                        if a.activate_row(idx, false) {
                            action = DeferredWinAction::Hide {
                                restore_prev_fg: is_calc,
                            };
                        } else {
                            a.render_now();
                        }
                    }
                    Some(HitTarget::ShowMoreRow(cat)) => {
                        a.state.active_filter = Some(cat);
                        a.state.scroll_y = 0.0;
                        a.state.target_scroll_y = 0.0;
                        a.state.scroll_animating = false;
                        a.trigger_search();
                        a.render_now();
                    }
                    Some(HitTarget::ScrollbarThumb) => {
                        a.state.dragging_scrollbar = true;
                        a.state.drag_start_y = y;
                        a.state.drag_start_scroll = a.state.scroll_y;
                        a.state.target_scroll_y = a.state.scroll_y;
                        a.state.scroll_animating = false;
                        SetCapture(hwnd);
                    }
                    Some(HitTarget::ScrollbarTrack) => {
                        let vp = a.state.list_viewport;
                        let ratio = ((y - vp.top) / (vp.bottom - vp.top).max(1.0)).clamp(0.0, 1.0);
                        let next_y = (ratio * a.state.max_scroll).clamp(0.0, a.state.max_scroll);
                        a.state.target_scroll_y = next_y;
                        start_scroll_animation(hwnd, &mut a);
                        a.render_now();
                    }
                    Some(HitTarget::RenameInput) => {
                        a.handle_text_click(hwnd, TextDragTarget::Rename, x, shift);
                    }
                    Some(HitTarget::RenameConfirmBtn) => {
                        a.commit_rename();
                    }
                    Some(HitTarget::RenameCancelBtn) | Some(HitTarget::RenameBackdrop) => {
                        a.state.rename = None;
                        a.state.hovered = None;
                        a.render_now();
                    }
                    Some(HitTarget::RenameCard) | None => {}
                }
            }
            match action {
                DeferredWinAction::None => {}
                DeferredWinAction::Hide { restore_prev_fg } => {
                    hide_flyout(hwnd, app, restore_prev_fg);
                }
                DeferredWinAction::Close => {
                    let _ = DestroyWindow(hwnd);
                }
                DeferredWinAction::ShowMenu(hit, pt) => {
                    let key = SharedUsage::key_for_item(
                        &hit.full_path,
                        &hit.launch_target,
                        hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING),
                    );
                    let is_pinned = app
                        .try_borrow()
                        .map_or(hit.is_pinned, |a| a.usage.is_pinned(&key));
                    let outcome = show_context_menu(hwnd, &hit, is_pinned, pt);
                    let mut should_hide = false;
                    if let Ok(mut a) = app.try_borrow_mut() {
                        a.in_context_menu = false;
                        match outcome {
                            ContextMenuOutcome::None => a.render_now(),
                            ContextMenuOutcome::Toast(msg) => {
                                a.state.set_toast(msg);
                                a.render_now();
                            }
                            ContextMenuOutcome::Hide { record_launch } => {
                                if record_launch {
                                    a.usage.record_launch(&key);
                                }
                                should_hide = true;
                            }
                            ContextMenuOutcome::StartRename => {
                                a.start_rename(&hit);
                            }
                            ContextMenuOutcome::TogglePin => {
                                let now_pinned = a.usage.toggle_pin(&key);
                                a.state
                                    .set_toast(if now_pinned { "Pinned to top" } else { "Unpinned" });
                                a.trigger_search();
                                a.render_now();
                            }
                        }
                    }
                    if should_hide {
                        hide_flyout(hwnd, app, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut need_release = false;
            {
                let mut a = app.borrow_mut();
                if a.state.dragging_scrollbar {
                    a.state.dragging_scrollbar = false;
                    need_release = true;
                    a.render_now();
                }
                if let Some(drag_target) = a.dragging_text.take() {
                    need_release = true;
                    match drag_target {
                        TextDragTarget::Search => {
                            if a.state.sel_anchor_byte == Some(a.state.caret_byte) {
                                a.state.sel_anchor_byte = None;
                            }
                        }
                        TextDragTarget::Rename => {
                            if let Some(ref mut ren) = a.state.rename {
                                if ren.sel_anchor_byte == Some(ren.caret_byte) {
                                    ren.sel_anchor_byte = None;
                                }
                            }
                        }
                    }
                    a.render_now();
                }
            }
            if need_release {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if let Ok(mut a) = app.try_borrow_mut() {
                a.state.dragging_scrollbar = false;
                a.dragging_text = None;
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => LRESULT(0),
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let mut a = app.borrow_mut();
            if a.state.rename.is_some() {
                return LRESULT(0);
            }
            let step = -(delta / 120.0) * 78.0;
            a.state.target_scroll_y =
                (a.state.target_scroll_y + step).clamp(0.0, a.state.max_scroll);
            if !a.state.scroll_animating {
                a.state.last_scroll_tick = Instant::now();
            }
            let still_anim = a.state.step_smooth_scroll();
            if still_anim {
                start_scroll_animation(hwnd, &mut a);
            }
            a.render_now();
            LRESULT(0)
        }
        WM_DESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
            let _ = UnregisterHotKey(hwnd, HOTKEY_ALT_SPACE_ID);
            {
                let a = app.borrow();
                a.scanner.stop();
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Rc::from_raw(ptr));
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn prev_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    if p == 0 {
        return 0;
    }
    p -= 1;
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

fn next_char_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    if p >= s.len() {
        return s.len();
    }
    p += 1;
    while p < s.len() && !s.is_char_boundary(p) {
        p += 1;
    }
    p
}

fn prev_word_boundary(s: &str, pos: usize) -> usize {
    let mut p = prev_char_boundary(s, pos);
    while p > 0 && s[..p].ends_with(|c: char| c.is_whitespace() || c == '\\' || c == '/') {
        p = prev_char_boundary(s, p);
    }
    while p > 0 && !s[..p].ends_with(|c: char| c.is_whitespace() || c == '\\' || c == '/') {
        p = prev_char_boundary(s, p);
    }
    p
}

fn next_word_boundary(s: &str, pos: usize) -> usize {
    let mut p = pos.min(s.len());
    while p < s.len() && s[p..].starts_with(|c: char| c.is_whitespace() || c == '\\' || c == '/') {
        p = next_char_boundary(s, p);
    }
    while p < s.len() && !s[p..].starts_with(|c: char| c.is_whitespace() || c == '\\' || c == '/') {
        p = next_char_boundary(s, p);
    }
    p
}

fn delete_range_selection(
    text: &mut String,
    caret: &mut usize,
    anchor: &mut Option<usize>,
) -> bool {
    let Some(anc) = *anchor else {
        return false;
    };
    *anchor = None;
    let lo = anc.min(*caret).min(text.len());
    let hi = anc.max(*caret).min(text.len());
    if lo == hi {
        return false;
    }
    text.replace_range(lo..hi, "");
    *caret = lo;
    true
}

fn insert_into_buffer(text: &mut String, caret: &mut usize, anchor: &mut Option<usize>, ins: &str) {
    delete_range_selection(text, caret, anchor);
    let pos = (*caret).min(text.len());
    text.insert_str(pos, ins);
    *caret = pos + ins.len();
}

fn handle_edit_keydown(
    hwnd: HWND,
    text: &mut String,
    caret: &mut usize,
    anchor: &mut Option<usize>,
    vk: u16,
    ctrl: bool,
    shift: bool,
) -> EditKeyOutcome {
    if vk == VK_BACK.0 {
        if !delete_range_selection(text, caret, anchor) && *caret > 0 {
            let target = if ctrl {
                prev_word_boundary(text, *caret)
            } else {
                prev_char_boundary(text, *caret)
            };
            text.replace_range(target..*caret, "");
            *caret = target;
        }
        return EditKeyOutcome::TextChanged;
    }
    if vk == VK_DELETE.0 {
        if !delete_range_selection(text, caret, anchor) && *caret < text.len() {
            let next = next_char_boundary(text, *caret);
            text.replace_range(*caret..next, "");
        }
        return EditKeyOutcome::TextChanged;
    }
    if vk == VK_LEFT.0 {
        if shift && anchor.is_none() {
            *anchor = Some(*caret);
        } else if !shift {
            *anchor = None;
        }
        *caret = if ctrl {
            prev_word_boundary(text, *caret)
        } else {
            prev_char_boundary(text, *caret)
        };
        return EditKeyOutcome::CursorMoved;
    }
    if vk == VK_RIGHT.0 {
        if shift && anchor.is_none() {
            *anchor = Some(*caret);
        } else if !shift {
            *anchor = None;
        }
        *caret = if ctrl {
            next_word_boundary(text, *caret)
        } else {
            next_char_boundary(text, *caret)
        };
        return EditKeyOutcome::CursorMoved;
    }
    if vk == VK_HOME.0 {
        if shift && anchor.is_none() {
            *anchor = Some(*caret);
        } else if !shift {
            *anchor = None;
        }
        *caret = 0;
        return EditKeyOutcome::CursorMoved;
    }
    if vk == VK_END.0 {
        if shift && anchor.is_none() {
            *anchor = Some(*caret);
        } else if !shift {
            *anchor = None;
        }
        *caret = text.len();
        return EditKeyOutcome::CursorMoved;
    }
    if ctrl && vk == b'A' as u16 {
        if !text.is_empty() {
            *anchor = Some(0);
            *caret = text.len();
            return EditKeyOutcome::CursorMoved;
        }
        return EditKeyOutcome::NotHandled;
    }
    if ctrl && vk == b'V' as u16 {
        if let Some(txt) = read_text_from_clipboard(hwnd) {
            let clean = txt.replace(['\r', '\n'], " ");
            if !clean.is_empty() {
                insert_into_buffer(text, caret, anchor, &clean);
                return EditKeyOutcome::TextChanged;
            }
        }
        return EditKeyOutcome::NotHandled;
    }
    if ctrl && vk == b'X' as u16 {
        if let Some(anc) = *anchor {
            let lo = anc.min(*caret).min(text.len());
            let hi = anc.max(*caret).min(text.len());
            if lo < hi {
                copy_text_to_clipboard(hwnd, &text[lo..hi]);
                delete_range_selection(text, caret, anchor);
                return EditKeyOutcome::TextChanged;
            }
        }
        return EditKeyOutcome::NotHandled;
    }
    if ctrl && vk == b'C' as u16 {
        if let Some(anc) = *anchor {
            let lo = anc.min(*caret).min(text.len());
            let hi = anc.max(*caret).min(text.len());
            if lo < hi {
                copy_text_to_clipboard(hwnd, &text[lo..hi]);
                return EditKeyOutcome::CursorMoved;
            }
        }
        return EditKeyOutcome::NotHandled;
    }
    EditKeyOutcome::NotHandled
}

fn word_bounds_at(s: &str, pos: usize) -> (usize, usize) {
    if s.is_empty() {
        return (0, 0);
    }
    let idx = if pos >= s.len() {
        prev_char_boundary(s, s.len())
    } else {
        let mut p = pos;
        while p > 0 && !s.is_char_boundary(p) {
            p -= 1;
        }
        p
    };
    let Some(ch) = s[idx..].chars().next() else {
        return (0, 0);
    };
    let kind = if ch.is_alphanumeric() || ch == '_' {
        0u8
    } else if ch.is_whitespace() {
        1u8
    } else {
        2u8
    };
    let matches_kind = |c: char| -> bool {
        if kind == 0 {
            c.is_alphanumeric() || c == '_'
        } else if kind == 1 {
            c.is_whitespace()
        } else {
            !c.is_alphanumeric() && c != '_' && !c.is_whitespace()
        }
    };

    let mut start = idx;
    while start > 0 {
        let prev = prev_char_boundary(s, start);
        if let Some(pc) = s[prev..start].chars().next() {
            if matches_kind(pc) {
                start = prev;
                continue;
            }
        }
        break;
    }

    let mut end = idx + ch.len_utf8();
    while end < s.len() {
        if let Some(nc) = s[end..].chars().next() {
            if matches_kind(nc) {
                end += nc.len_utf8();
                continue;
            }
        }
        break;
    }

    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_bounds_selects_expected_spans() {
        let s = "Report 2026_final.pdf";
        assert_eq!(word_bounds_at(s, 0), (0, 6));
        assert_eq!(&s[0..6], "Report");

        let (lo, hi) = word_bounds_at(s, 9);
        assert_eq!(&s[lo..hi], "2026_final");

        let (lo_end, hi_end) = word_bounds_at(s, s.len());
        assert_eq!(&s[lo_end..hi_end], "pdf");

        let (dot_lo, dot_hi) = word_bounds_at(s, 17);
        assert_eq!(&s[dot_lo..dot_hi], ".");
    }
}
