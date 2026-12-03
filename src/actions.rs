//! Non-blocking native Windows shell actions backed by a pre-warmed COM STA worker thread.

use std::ffi::c_void;
use std::path::Path;
use std::sync::{mpsc, OnceLock};
use std::thread;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::UI::Shell::{
    ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, SHOpenWithDialog, ShellExecuteExW,
    OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC,
    SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY, SW_SHOWNORMAL};

use crate::model::{extract_ext_lower, Category, EntryFlags, SearchHit};

const CF_UNICODETEXT_U32: u32 = 13;

enum ShellJob {
    Open(String),
    Reveal(String),
    RunAsAdmin(String),
    Properties(String),
}

static SHELL_TX: OnceLock<mpsc::Sender<ShellJob>> = OnceLock::new();

/// Spawns and pre-warms the COM STA shell worker thread on startup.
pub fn init_shell_worker() {
    let _ = SHELL_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ShellJob>();
        let _ = thread::Builder::new()
            .name("altsearch-shell".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(
                    None,
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                );
                while let Ok(job) = rx.recv() {
                    match job {
                        ShellJob::Open(target) => exec_open(&target),
                        ShellJob::Reveal(path) => exec_reveal(&path),
                        ShellJob::RunAsAdmin(target) => exec_run_as_admin(&target),
                        ShellJob::Properties(path) => exec_properties(&path),
                    }
                }
                CoUninitialize();
            });
        tx
    });
}

fn dispatch_shell(job: ShellJob) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    init_shell_worker();
    if let Some(tx) = SHELL_TX.get() {
        let _ = tx.send(job);
    }
}

pub fn open_item(target: &str) {
    dispatch_shell(ShellJob::Open(target.to_string()));
}

pub fn reveal_in_explorer(path: &str) {
    dispatch_shell(ShellJob::Reveal(path.to_string()));
}

pub fn run_as_admin(target: &str) {
    dispatch_shell(ShellJob::RunAsAdmin(target.to_string()));
}

pub fn show_properties(path: &str) {
    dispatch_shell(ShellJob::Properties(path.to_string()));
}

fn ext_lower_from_path(full_path: &str) -> String {
    let file_part = full_path.rsplit('\\').next().unwrap_or(full_path);
    let lower = file_part.to_lowercase();
    extract_ext_lower(&lower).to_string()
}

pub fn can_run_as_admin(hit: &SearchHit) -> bool {
    if hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING)
        || hit.flags.has(EntryFlags::IS_DIR)
        || hit.category == Category::Folders
    {
        return false;
    }
    let ext = ext_lower_from_path(&hit.full_path);
    matches!(
        ext.as_str(),
        "exe" | "lnk" | "msi" | "bat" | "cmd" | "ps1" | "msc" | "com" | "vbs"
    )
}

pub fn can_open_with(hit: &SearchHit) -> bool {
    if hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING)
        || hit.flags.has(EntryFlags::IS_DIR)
        || hit.category == Category::Folders
    {
        return false;
    }
    let ext = ext_lower_from_path(&hit.full_path);
    !matches!(
        ext.as_str(),
        "exe" | "lnk" | "msi" | "msc" | "cpl" | "url" | "appref-ms" | "com" | "scr"
    )
}

pub fn open_with(path: &str) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let owned = path.to_string();
    let _ = thread::Builder::new()
        .name("altsearch-openwith".into())
        .spawn(move || unsafe {
            let _ = CoInitializeEx(
                None,
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let wide: Vec<u16> = owned.encode_utf16().chain(Some(0)).collect();
            let info = OPENASINFO {
                pcszFile: PCWSTR(wide.as_ptr()),
                pcszClass: PCWSTR::null(),
                oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
            };
            let _ = SHOpenWithDialog(HWND::default(), &info);
            CoUninitialize();
        });
}

pub fn can_rename(hit: &SearchHit) -> bool {
    if hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
        return false;
    }
    let trimmed = hit.full_path.trim_end_matches('\\');
    if trimmed.is_empty()
        || trimmed.len() <= 3
        || (trimmed.len() == 2 && trimmed.as_bytes()[1] == b':')
    {
        return false;
    }
    let lower = trimmed.to_lowercase();
    let rel = lower.get(3..).unwrap_or(&lower);
    let ext = ext_lower_from_path(&hit.full_path);

    if rel == "windows"
        || rel.starts_with("windows\\")
        || rel == "$recycle.bin"
        || rel.starts_with("$recycle.bin\\")
        || rel == "system volume information"
        || rel.starts_with("system volume information\\")
        || rel == "recovery"
        || rel.starts_with("recovery\\")
        || rel == "perflogs"
        || rel.starts_with("perflogs\\")
        || rel == "program files\\windowsapps"
        || rel.starts_with("program files\\windowsapps\\")
        || rel == "users"
        || rel == "programdata"
    {
        return false;
    }

    if (rel == "program files"
        || rel.starts_with("program files\\")
        || rel == "program files (x86)"
        || rel.starts_with("program files (x86)\\"))
        && !matches!(ext.as_str(), "lnk" | "url")
    {
        return false;
    }

    true
}

pub fn validate_new_filename(name: &str) -> Result<(), &'static str> {
    if name.trim().is_empty() {
        return Err("Name cannot be empty");
    }
    if name == "." || name == ".." {
        return Err("Invalid file or folder name");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("Name cannot end with a space or period");
    }
    if name.chars().any(|c| {
        (c as u32) < 0x20 || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return Err("Name cannot contain \\ / : * ? \" < > |");
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err("Reserved Windows device name");
    }
    Ok(())
}

pub fn rename_item(old_path: &str, new_file_name: &str) -> Result<String, String> {
    validate_new_filename(new_file_name).map_err(|e| e.to_string())?;

    let old = Path::new(old_path);
    let Some(parent) = old.parent() else {
        return Err("Cannot rename a root drive".to_string());
    };
    let old_name = old
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if old_name == new_file_name {
        return Ok(old_path.to_string());
    }

    let new_path_buf = parent.join(new_file_name);
    let new_path = new_path_buf.to_string_lossy().into_owned();
    if !old_path.eq_ignore_ascii_case(&new_path) && new_path_buf.exists() {
        return Err("An item with that name already exists".to_string());
    }

    match std::fs::rename(old_path, &new_path_buf) {
        Ok(()) => Ok(new_path),
        Err(e) => match e.kind() {
            std::io::ErrorKind::PermissionDenied => {
                Err("Permission denied (item is protected or in use)".to_string())
            }
            std::io::ErrorKind::AlreadyExists => {
                Err("An item with that name already exists".to_string())
            }
            std::io::ErrorKind::NotFound => Err("Item no longer exists".to_string()),
            _ => Err(format!("Rename failed: {}", e)),
        },
    }
}

pub fn ensure_startup_registered() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let cmd = format!("\"{}\" --background", exe.to_string_lossy());
    let bytes: Vec<u8> = cmd
        .encode_utf16()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect();

    unsafe {
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .0 == 0
        {
            let _ = RegSetValueExW(hkey, w!("AltSearch"), 0, REG_SZ, Some(&bytes));
            let _ = RegCloseKey(hkey);
        }

        let mut approved = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run"),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut approved,
            None,
        )
        .0 == 0
        {
            const ENABLED_BYTES: [u8; 12] = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let _ = RegSetValueExW(approved, w!("AltSearch"), 0, REG_BINARY, Some(&ENABLED_BYTES));
            let _ = RegCloseKey(approved);
        }

        let mut approved32 = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run32"),
            0,
            KEY_SET_VALUE,
            &mut approved32,
        )
        .0 == 0
        {
            let _ = RegDeleteValueW(approved32, w!("AltSearch"));
            let _ = RegCloseKey(approved32);
        }
    }
}

fn exec_open(target: &str) {
    let wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
    let lower = target.to_lowercase();
    let use_parent_dir = !target.contains(':')
        || (target.as_bytes().get(1) == Some(&b':')
            && !lower.ends_with(".lnk")
            && !lower.ends_with(".url")
            && !lower.ends_with(".appref-ms")
            && !Path::new(target).is_dir());

    let dir_wide: Option<Vec<u16>> = if use_parent_dir {
        Path::new(target)
            .parent()
            .and_then(|p| p.to_str())
            .map(|s| s.encode_utf16().chain(Some(0)).collect())
    } else {
        None
    };

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: PCWSTR::null(),
        lpFile: PCWSTR(wide.as_ptr()),
        lpDirectory: dir_wide
            .as_ref()
            .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut sei);
    }
}

fn exec_reveal(path: &str) {
    let target_path = Path::new(path);
    if !target_path.exists() {
        let mut cur = target_path.parent();
        while let Some(p) = cur {
            if p.exists() {
                if let Some(s) = p.to_str() {
                    exec_open(s);
                }
                return;
            }
            cur = p.parent();
        }
        return;
    }

    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        if !pidl.is_null() {
            let ok = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
            ILFree(Some(pidl));
            if ok {
                return;
            }
        }
        let arg = format!("/select,\"{}\"", path);
        let arg_w: Vec<u16> = arg.encode_utf16().chain(Some(0)).collect();
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC,
            lpVerb: w!("open"),
            lpFile: w!("explorer.exe"),
            lpParameters: PCWSTR(arg_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let _ = ShellExecuteExW(&mut sei);
    }
}

fn exec_run_as_admin(target: &str) {
    let lower = target.to_lowercase();
    if lower.ends_with(".ps1") {
        let params = format!("-ExecutionPolicy Bypass -File \"{}\"", target);
        let params_w: Vec<u16> = params.encode_utf16().chain(Some(0)).collect();
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: w!("powershell.exe"),
            lpParameters: PCWSTR(params_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe {
            let _ = ShellExecuteExW(&mut sei);
        }
        return;
    }

    let wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
    let dir_wide: Option<Vec<u16>> = if !lower.ends_with(".lnk") {
        Path::new(target)
            .parent()
            .and_then(|p| p.to_str())
            .map(|s| s.encode_utf16().chain(Some(0)).collect())
    } else {
        None
    };

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(wide.as_ptr()),
        lpDirectory: dir_wide
            .as_ref()
            .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut sei);
    }
}

fn exec_properties(path: &str) {
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
        lpVerb: w!("properties"),
        lpFile: PCWSTR(wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut sei);
    }
}

pub fn copy_text_to_clipboard(hwnd: HWND, text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let byte_len = utf16.len() * 2;
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT_U32, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
            }
        } else {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
    }
}

pub fn read_text_from_clipboard(hwnd: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT_U32).ok()?;
            let hglobal = HGLOBAL(handle.0 as *mut c_void);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 8192 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hit(name: &str, full_path: &str, category: Category, flags: u8) -> SearchHit {
        SearchHit {
            entry_idx: 0,
            name: name.to_string(),
            full_path: full_path.to_string(),
            parent_path: String::new(),
            launch_target: full_path.to_string(),
            category,
            flags: EntryFlags(flags),
            score: 0,
            is_pinned: false,
            match_ranges: Vec::new(),
        }
    }

    #[test]
    fn action_eligibility_matches_item_type() {
        let lnk_app = make_hit(
            "Google Chrome",
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Google Chrome.lnk",
            Category::Apps,
            EntryFlags::IS_START_MENU,
        );
        assert!(can_run_as_admin(&lnk_app));
        assert!(!can_open_with(&lnk_app));

        let exe_app = make_hit(
            "code.exe",
            "C:\\Program Files\\Microsoft VS Code\\Code.exe",
            Category::Apps,
            EntryFlags::NONE,
        );
        assert!(can_run_as_admin(&exe_app));
        assert!(!can_open_with(&exe_app));

        let ps1 = make_hit("setup.ps1", "C:\\Scripts\\setup.ps1", Category::Code, EntryFlags::NONE);
        assert!(can_run_as_admin(&ps1));
        assert!(can_open_with(&ps1));

        let bat = make_hit("run.bat", "C:\\Scripts\\run.bat", Category::Code, EntryFlags::NONE);
        assert!(can_run_as_admin(&bat));
        assert!(can_open_with(&bat));

        let doc = make_hit("Report.pdf", "C:\\Docs\\Report.pdf", Category::Documents, EntryFlags::NONE);
        assert!(!can_run_as_admin(&doc));
        assert!(can_open_with(&doc));

        let rust_src = make_hit("main.rs", "C:\\Proj\\src\\main.rs", Category::Code, EntryFlags::NONE);
        assert!(!can_run_as_admin(&rust_src));
        assert!(can_open_with(&rust_src));

        let no_ext = make_hit("README", "C:\\Proj\\README", Category::Files, EntryFlags::NONE);
        assert!(!can_run_as_admin(&no_ext));
        assert!(can_open_with(&no_ext));

        let folder = make_hit("Projects", "C:\\Projects", Category::Folders, EntryFlags::IS_DIR);
        assert!(!can_run_as_admin(&folder));
        assert!(!can_open_with(&folder));

        let setting = make_hit(
            "Display Settings",
            "Windows Settings > System > Display Settings",
            Category::Apps,
            EntryFlags::IS_VIRTUAL_SETTING,
        );
        assert!(!can_run_as_admin(&setting));
        assert!(!can_open_with(&setting));
    }

    #[test]
    fn rename_eligibility_and_filesystem_roundtrip() {
        assert!(!can_rename(&make_hit(
            "Display Settings",
            "Windows Settings > System > Display Settings",
            Category::Apps,
            EntryFlags::IS_VIRTUAL_SETTING,
        )));
        assert!(!can_rename(&make_hit("C:", "C:\\", Category::Folders, EntryFlags::IS_DIR)));
        assert!(!can_rename(&make_hit(
            "notepad.exe",
            "C:\\Windows\\System32\\notepad.exe",
            Category::Apps,
            EntryFlags::NONE,
        )));
        assert!(!can_rename(&make_hit(
            "Users",
            "C:\\Users",
            Category::Folders,
            EntryFlags::IS_DIR,
        )));
        assert!(!can_rename(&make_hit(
            "Code.exe",
            "C:\\Program Files\\Microsoft VS Code\\Code.exe",
            Category::Apps,
            EntryFlags::NONE,
        )));
        assert!(can_rename(&make_hit(
            "Google Chrome",
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Google Chrome.lnk",
            Category::Apps,
            EntryFlags::IS_START_MENU,
        )));
        assert!(can_rename(&make_hit(
            "Report.pdf",
            "C:\\Users\\Test\\Documents\\Report.pdf",
            Category::Documents,
            EntryFlags::NONE,
        )));

        assert!(validate_new_filename("").is_err());
        assert!(validate_new_filename("bad/name.txt").is_err());
        assert!(validate_new_filename("CON.txt").is_err());
        assert!(validate_new_filename("trail.").is_err());
        assert!(validate_new_filename("Good Name.txt").is_ok());

        let base = std::env::temp_dir().join(format!("altsearch_rename_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let orig = base.join("old.txt");
        std::fs::write(&orig, b"hello").unwrap();
        let renamed = rename_item(orig.to_str().unwrap(), "new.txt").expect("rename failed");
        assert!(Path::new(&renamed).exists());
        assert!(!orig.exists());

        let dup = base.join("other.txt");
        std::fs::write(&dup, b"world").unwrap();
        assert!(rename_item(&renamed, "other.txt").is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
