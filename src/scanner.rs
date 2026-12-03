//! Whole-system dual-tier indexer (NTFS MFT + fast parallel FindFirstFileExW)
//! and real-time `ReadDirectoryChangesW` filesystem watcher.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, HANDLE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, WPARAM,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, ReadDirectoryChangesW,
    FILE_ACTION_ADDED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_CommonStartMenu, FOLDERID_Desktop, FOLDERID_Documents,
    FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile, FOLDERID_Programs,
    FOLDERID_StartMenu, FOLDERID_Videos, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::index::{ArenaIndex, SharedIndex};
use crate::model::{
    classify_entry, extract_ext_lower, is_noisy_dir_name_lower, Category, EntryFlags,
};

pub const WM_APP_INDEX_PROGRESS: u32 = 0x8000 + 101;
pub const WM_APP_INDEX_UPDATED: u32 = 0x8000 + 102;

const DRIVE_FIXED: u32 = 3;
const FRN_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const NTFS_ROOT_FRN: u64 = 5;

#[repr(C)]
#[derive(Default)]
struct UsnJournalDataV0 {
    usn_journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[repr(C)]
struct MftEnumDataV0 {
    start_file_reference_number: u64,
    low_usn: i64,
    high_usn: i64,
}

#[repr(C)]
struct UsnRecordV2Header {
    record_length: u32,
    major_version: u16,
    minor_version: u16,
    file_reference_number: u64,
    parent_file_reference_number: u64,
    usn: i64,
    time_stamp: i64,
    reason: u32,
    source_info: u32,
    security_id: u32,
    file_attributes: u32,
    file_name_length: u16,
    file_name_offset: u16,
}

#[derive(Clone, Debug)]
pub struct ScanStatus {
    pub is_scanning: bool,
    pub is_ntfs_turbo: bool,
    pub is_elevated: bool,
    pub indexed_items: usize,
    pub drives_label: String,
    pub phase_label: String,
}

pub struct ScannerController {
    shared_index: SharedIndex,
    status: Arc<Mutex<ScanStatus>>,
    rescan_flag: Arc<(Mutex<u64>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    hwnd_raw: Arc<AtomicUsize>,
    watcher_started: Arc<AtomicBool>,
    watcher_queue: Arc<Mutex<Vec<(bool, bool, String)>>>,
}

impl ScannerController {
    pub fn new(shared_index: SharedIndex) -> Self {
        let elevated = is_elevated();
        let drives = get_fixed_drives();
        let drives_label = drives
            .iter()
            .map(|d| d.trim_end_matches('\\'))
            .collect::<Vec<_>>()
            .join(", ");

        Self {
            shared_index,
            status: Arc::new(Mutex::new(ScanStatus {
                is_scanning: true,
                is_ntfs_turbo: elevated,
                is_elevated: elevated,
                indexed_items: 0,
                drives_label,
                phase_label: "Starting...".to_string(),
            })),
            rescan_flag: Arc::new((Mutex::new(1), Condvar::new())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            hwnd_raw: Arc::new(AtomicUsize::new(0)),
            watcher_started: Arc::new(AtomicBool::new(false)),
            watcher_queue: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd_raw.store(hwnd.0 as usize, Ordering::Release);
    }

    pub fn status(&self) -> ScanStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn trigger_rescan(&self) {
        let (lock, cvar) = &*self.rescan_flag;
        let mut gen = lock.lock().unwrap();
        *gen = gen.wrapping_add(1);
        cvar.notify_all();
    }

    pub fn start(&self, load_cache_first: bool) {
        let shared = self.shared_index.clone();
        let status = self.status.clone();
        let rescan_flag = self.rescan_flag.clone();
        let stop_flag = self.stop_flag.clone();
        let hwnd_raw = self.hwnd_raw.clone();
        let watcher_started = self.watcher_started.clone();
        let watcher_queue = self.watcher_queue.clone();

        thread::Builder::new()
            .name("altsearch-scanner".into())
            .spawn(move || {
                // 1. Instant cached startup or Phase-1 priority index
                let mut had_cache = false;
                if load_cache_first {
                    if let Some(cached) = ArenaIndex::load_cache() {
                        let count = cached.item_count();
                        shared.publish(cached);
                        had_cache = true;
                        {
                            let mut st = status.lock().unwrap();
                            st.indexed_items = count;
                            st.phase_label = "Refreshing drives...".to_string();
                        }
                        post_ui(&hwnd_raw, WM_APP_INDEX_UPDATED);
                    }
                }

                if !had_cache {
                    let phase1 = build_phase1_priority_index();
                    let count = phase1.item_count();
                    shared.publish(phase1);
                    {
                        let mut st = status.lock().unwrap();
                        st.indexed_items = count;
                        st.phase_label = "Scanning drives...".to_string();
                    }
                    post_ui(&hwnd_raw, WM_APP_INDEX_UPDATED);
                } else {
                    // Let initial UI frame, icons, and first keystrokes settle before background refresh.
                    let (lock, cvar) = &*rescan_flag;
                    let guard = lock.lock().unwrap();
                    let _ = cvar.wait_timeout_while(guard, Duration::from_millis(350), |_| {
                        !stop_flag.load(Ordering::Acquire)
                    });
                    if stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                }

                // Start live directory watchers + batch applier once
                if !watcher_started.swap(true, Ordering::AcqRel) {
                    spawn_drive_watchers(
                        get_fixed_drives(),
                        watcher_queue.clone(),
                        stop_flag.clone(),
                    );
                    spawn_watcher_applier(
                        shared.clone(),
                        status.clone(),
                        watcher_queue.clone(),
                        hwnd_raw.clone(),
                        stop_flag.clone(),
                    );
                }

                let mut last_seen_gen = 0u64;
                while !stop_flag.load(Ordering::Acquire) {
                    let current_gen = {
                        let (lock, _) = &*rescan_flag;
                        *lock.lock().unwrap()
                    };

                    if current_gen != last_seen_gen {
                        last_seen_gen = current_gen;
                        run_full_scan(
                            &shared,
                            &status,
                            &hwnd_raw,
                            &stop_flag,
                            &rescan_flag,
                            current_gen,
                            had_cache,
                        );
                        had_cache = true;
                    }

                    let (lock, cvar) = &*rescan_flag;
                    let mut guard = lock.lock().unwrap();
                    while *guard == last_seen_gen && !stop_flag.load(Ordering::Acquire) {
                        guard = cvar.wait(guard).unwrap();
                    }
                }
            })
            .expect("failed to spawn scanner thread");
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let (_, cvar) = &*self.rescan_flag;
        cvar.notify_all();
    }
}

/// Runs a complete whole-system scan (Phase 1 priority + Tier 1 NTFS or Tier 2 parallel walker).
fn run_full_scan(
    shared: &SharedIndex,
    status: &Arc<Mutex<ScanStatus>>,
    hwnd_raw: &Arc<AtomicUsize>,
    stop_flag: &AtomicBool,
    rescan_flag: &Arc<(Mutex<u64>, Condvar)>,
    my_gen: u64,
    had_cache: bool,
) {
    let drives = get_fixed_drives();
    let drives_label = drives
        .iter()
        .map(|d| d.trim_end_matches('\\'))
        .collect::<Vec<_>>()
        .join(", ");
    let elevated = is_elevated();

    {
        let mut st = status.lock().unwrap();
        st.is_scanning = true;
        st.is_elevated = elevated;
        st.drives_label = drives_label.clone();
        st.phase_label = if elevated {
            format!("NTFS Turbo scan ({})", drives_label)
        } else {
            format!("Scanning {}", drives_label)
        };
    }
    post_ui(hwnd_raw, WM_APP_INDEX_PROGRESS);

    let priority_ctx = PriorityPaths::gather();
    let live_count = Arc::new(AtomicU64::new(0));
    let mut full_index = ArenaIndex::with_capacity(65536, 262144);
    full_index.drives = drives.clone();
    full_index.add_builtin_windows_settings();

    // Also include Start Menu entries first so Apps are always top-priority & present.
    let mut seen_start_menu = HashSet::new();
    for sm_path in &priority_ctx.start_menu_dirs {
        walk_single_subtree(
            sm_path,
            &mut full_index,
            &priority_ctx,
            true,
            &mut seen_start_menu,
        );
    }

    let mut used_ntfs_turbo = false;
    let mut fallback_drives = Vec::new();

    if elevated {
        for drv in &drives {
            if stop_flag.load(Ordering::Acquire) || is_gen_stale(rescan_flag, my_gen) {
                return;
            }
            if let Some(letter) = drv.chars().next() {
                if scan_ntfs_volume(
                    letter,
                    &mut full_index,
                    &priority_ctx,
                    &live_count,
                    status,
                    hwnd_raw,
                ) {
                    used_ntfs_turbo = true;
                } else {
                    fallback_drives.push(drv.clone());
                }
            }
        }
    } else {
        fallback_drives = drives;
    }

    if !fallback_drives.is_empty() {
        parallel_walk_drives(
            &fallback_drives,
            &mut full_index,
            &priority_ctx,
            &live_count,
            shared,
            status,
            hwnd_raw,
            stop_flag,
            rescan_flag,
            my_gen,
            !had_cache,
        );
    }

    if stop_flag.load(Ordering::Acquire) || is_gen_stale(rescan_flag, my_gen) {
        return;
    }

    full_index.is_complete = true;
    full_index.is_ntfs_turbo = used_ntfs_turbo;
    let total = full_index.item_count();
    let _ = full_index.save_cache();
    shared.publish(full_index);

    {
        let mut st = status.lock().unwrap();
        st.is_scanning = false;
        st.is_ntfs_turbo = used_ntfs_turbo;
        st.indexed_items = total;
        st.phase_label = if used_ntfs_turbo {
            format!("NTFS Turbo · {}", drives_label)
        } else {
            drives_label
        };
    }
    post_ui(hwnd_raw, WM_APP_INDEX_UPDATED);
}

#[inline]
fn is_gen_stale(rescan_flag: &Arc<(Mutex<u64>, Condvar)>, my_gen: u64) -> bool {
    let (lock, _) = &**rescan_flag;
    *lock.lock().unwrap() != my_gen
}

fn post_ui(hwnd_raw: &AtomicUsize, msg: u32) {
    let raw = hwnd_raw.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut c_void), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Checks if the current process has Administrator elevation.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Returns all fixed drives on the system, e.g. `["C:\\", "D:\\"]`.
pub fn get_fixed_drives() -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root = format!("{}:\\", letter);
            let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
            let dtype = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
            if dtype == DRIVE_FIXED {
                drives.push(root);
            }
        }
    }
    if drives.is_empty() {
        drives.push("C:\\".to_string());
    }
    drives
}

struct PriorityPaths {
    start_menu_dirs: Vec<String>,
    user_roots_lower: Vec<String>,
    start_menu_lower: Vec<String>,
}

impl PriorityPaths {
    fn gather() -> Self {
        let mut start_menu_dirs = Vec::new();
        for guid in [
            &FOLDERID_CommonPrograms,
            &FOLDERID_Programs,
            &FOLDERID_CommonStartMenu,
            &FOLDERID_StartMenu,
        ] {
            if let Some(p) = known_folder(guid) {
                if !start_menu_dirs
                    .iter()
                    .any(|x: &String| x.eq_ignore_ascii_case(&p))
                {
                    start_menu_dirs.push(p);
                }
            }
        }

        let mut user_roots_lower = Vec::new();
        for guid in [
            &FOLDERID_Desktop,
            &FOLDERID_Documents,
            &FOLDERID_Downloads,
            &FOLDERID_Pictures,
            &FOLDERID_Videos,
            &FOLDERID_Music,
            &FOLDERID_Profile,
        ] {
            if let Some(p) = known_folder(guid) {
                let low = p.trim_end_matches('\\').to_lowercase();
                if !user_roots_lower.contains(&low) {
                    user_roots_lower.push(low);
                }
            }
        }

        let start_menu_lower = start_menu_dirs
            .iter()
            .map(|s| s.trim_end_matches('\\').to_lowercase())
            .collect();

        Self {
            start_menu_dirs,
            user_roots_lower,
            start_menu_lower,
        }
    }

    fn is_user_path(&self, lower_path: &str) -> bool {
        self.user_roots_lower
            .iter()
            .any(|u| lower_path == u || lower_path.starts_with(&format!("{}\\", u)))
    }

    fn is_start_menu_path(&self, lower_path: &str) -> bool {
        self.start_menu_lower
            .iter()
            .any(|s| lower_path == s || lower_path.starts_with(&format!("{}\\", s)))
    }
}

fn known_folder(rfid: &GUID) -> Option<String> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(rfid, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        s
    }
}

/// Builds an ultra-fast (< 150 ms) Phase 1 index with Windows Settings, Start Menu apps,
/// and user priority folders (Desktop/Documents/Downloads/Pictures/Videos/Music).
pub fn build_phase1_priority_index() -> ArenaIndex {
    let mut idx = ArenaIndex::with_capacity(4096, 16384);
    idx.drives = get_fixed_drives();
    idx.add_builtin_windows_settings();

    let ctx = PriorityPaths::gather();
    let mut seen_dirs = HashSet::new();
    for sm in &ctx.start_menu_dirs {
        walk_single_subtree(sm, &mut idx, &ctx, true, &mut seen_dirs);
    }
    for guid in [
        &FOLDERID_Desktop,
        &FOLDERID_Documents,
        &FOLDERID_Downloads,
        &FOLDERID_Pictures,
        &FOLDERID_Videos,
        &FOLDERID_Music,
    ] {
        if let Some(p) = known_folder(guid) {
            walk_limited_subtree(&p, &mut idx, &ctx, 3, &mut seen_dirs);
        }
    }
    idx
}

fn ensure_dir_path(index: &mut ArenaIndex, path: &str, ctx: &PriorityPaths, is_sm: bool) -> u32 {
    let clean = path.trim_end_matches('\\');
    let mut parent = u32::MAX;
    let mut accum = String::with_capacity(clean.len());
    for (i, seg) in clean.split('\\').enumerate() {
        if i == 0 {
            accum.push_str(seg);
        } else {
            accum.push('\\');
            accum.push_str(seg);
        }
        let low = accum.to_lowercase();
        let mut flags = EntryFlags::IS_DIR;
        if ctx.is_user_path(&low) {
            flags |= EntryFlags::IS_USER_SPACE;
        }
        if is_sm || ctx.is_start_menu_path(&low) {
            flags |= EntryFlags::IS_START_MENU;
        }
        if is_noisy_dir_name_lower(&seg.to_lowercase()) {
            flags |= EntryFlags::IS_NOISY_PATH;
        }
        parent = index.add_dir(parent, seg, EntryFlags(flags));
    }
    parent
}

fn walk_single_subtree(
    root: &str,
    index: &mut ArenaIndex,
    ctx: &PriorityPaths,
    is_start_menu: bool,
    seen_paths: &mut HashSet<String>,
) {
    walk_limited_subtree(root, index, ctx, 16, seen_paths);
    let _ = is_start_menu;
}

fn walk_limited_subtree(
    root: &str,
    index: &mut ArenaIndex,
    ctx: &PriorityPaths,
    max_depth: usize,
    seen_paths: &mut HashSet<String>,
) {
    let clean = root.trim_end_matches('\\').to_string();
    let low_root = clean.to_lowercase();
    if !seen_paths.insert(low_root.clone()) {
        return;
    }

    let is_sm = ctx.is_start_menu_path(&low_root);
    let root_id = ensure_dir_path(index, &clean, ctx, is_sm);

    let mut queue: VecDeque<(String, u32, usize, EntryFlags)> = VecDeque::new();
    let root_flags = index.dirs[root_id as usize].flags;
    queue.push_back((clean, root_id, 0, root_flags));

    while let Some((dir_path, dir_id, depth, dir_flags)) = queue.pop_front() {
        let mut child_dirs = Vec::new();
        enumerate_dir_win32(&dir_path, |name, attrs| {
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            let mut eflags = if is_dir {
                EntryFlags::IS_DIR
            } else {
                EntryFlags::NONE
            };
            if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
                eflags |= EntryFlags::IS_HIDDEN;
            }
            if (attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                eflags |= EntryFlags::IS_SYSTEM;
            }
            if dir_flags.has(EntryFlags::IS_USER_SPACE) {
                eflags |= EntryFlags::IS_USER_SPACE;
            }
            if dir_flags.has(EntryFlags::IS_START_MENU) {
                eflags |= EntryFlags::IS_START_MENU;
            }
            if dir_flags.has(EntryFlags::IS_NOISY_PATH) {
                eflags |= EntryFlags::IS_NOISY_PATH;
            }

            let lower = name.to_lowercase();
            if is_dir && is_noisy_dir_name_lower(&lower) {
                eflags |= EntryFlags::IS_NOISY_PATH;
            }
            let ext = if is_dir {
                ""
            } else {
                extract_ext_lower(&lower)
            };
            let cat = classify_entry(is_dir, ext, (eflags & EntryFlags::IS_START_MENU) != 0);
            index.add_entry(dir_id, name, cat, EntryFlags(eflags), None);

            if is_dir && !is_reparse && depth < max_depth {
                let child_path = format!("{}\\{}", dir_path, name);
                if seen_paths.insert(child_path.to_lowercase()) {
                    let cid = index.add_dir(dir_id, name, EntryFlags(eflags));
                    child_dirs.push((child_path, cid, depth + 1, EntryFlags(eflags)));
                }
            }
        });
        for c in child_dirs {
            queue.push_back(c);
        }
    }
}

struct NtfsRawDir {
    parent_frn: u64,
    name: String,
    attrs: u32,
}

struct NtfsRawFile {
    parent_frn: u64,
    name: String,
    attrs: u32,
}

/// Tier 1: Elevated NTFS USN/MFT enumeration (`FSCTL_ENUM_USN_DATA`).
fn scan_ntfs_volume(
    drive_letter: char,
    index: &mut ArenaIndex,
    ctx: &PriorityPaths,
    live_count: &AtomicU64,
    status: &Arc<Mutex<ScanStatus>>,
    hwnd_raw: &Arc<AtomicUsize>,
) -> bool {
    let vol_path = format!("\\\\.\\{}:", drive_letter);
    let wide: Vec<u16> = vol_path.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0x8000_0000, // GENERIC_READ
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let Ok(handle) = handle else {
        return false;
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }

    let mut journal = UsnJournalDataV0::default();
    let mut bytes_ret = 0u32;
    let q_ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut journal as *mut _ as *mut c_void),
            std::mem::size_of::<UsnJournalDataV0>() as u32,
            Some(&mut bytes_ret),
            None,
        )
        .is_ok()
    };
    if !q_ok {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return false;
    }

    let mut dirs_by_frn: HashMap<u64, NtfsRawDir> = HashMap::with_capacity(65536);
    let mut files: Vec<NtfsRawFile> = Vec::with_capacity(262144);

    let mut med = MftEnumDataV0 {
        start_file_reference_number: 0,
        low_usn: 0,
        high_usn: journal.next_usn,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut last_ui = Instant::now();

    loop {
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_ENUM_USN_DATA,
                Some(&med as *const _ as *const c_void),
                std::mem::size_of::<MftEnumDataV0>() as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                buf.len() as u32,
                Some(&mut ret),
                None,
            )
            .is_ok()
        };
        if !ok || ret <= 8 {
            break;
        }

        let next_frn = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let mut offset = 8usize;
        while offset + std::mem::size_of::<UsnRecordV2Header>() <= ret as usize {
            let rec = unsafe { &*(buf.as_ptr().add(offset) as *const UsnRecordV2Header) };
            if rec.record_length == 0 || offset + rec.record_length as usize > ret as usize {
                break;
            }
            if rec.major_version == 2 && rec.file_name_length > 0 {
                let name_start = offset + rec.file_name_offset as usize;
                let name_bytes = rec.file_name_length as usize;
                if name_start + name_bytes <= ret as usize {
                    let u16_slice = unsafe {
                        std::slice::from_raw_parts(
                            buf.as_ptr().add(name_start) as *const u16,
                            name_bytes / 2,
                        )
                    };
                    let name = String::from_utf16_lossy(u16_slice);
                    let frn = rec.file_reference_number & FRN_MASK;
                    let parent_frn = rec.parent_file_reference_number & FRN_MASK;
                    if !name.starts_with('$') || name.eq_ignore_ascii_case("$Recycle.Bin") {
                        if (rec.file_attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                            dirs_by_frn.insert(
                                frn,
                                NtfsRawDir {
                                    parent_frn,
                                    name,
                                    attrs: rec.file_attributes,
                                },
                            );
                        } else {
                            files.push(NtfsRawFile {
                                parent_frn,
                                name,
                                attrs: rec.file_attributes,
                            });
                        }
                    }
                }
            }
            offset += rec.record_length as usize;
        }

        med.start_file_reference_number = next_frn;
        let total_so_far = (dirs_by_frn.len() + files.len()) as u64;
        if last_ui.elapsed() >= Duration::from_millis(200) {
            live_count.store(total_so_far, Ordering::Relaxed);
            if let Ok(mut st) = status.lock() {
                st.indexed_items = index.item_count() + total_so_far as usize;
            }
            post_ui(hwnd_raw, WM_APP_INDEX_PROGRESS);
            last_ui = Instant::now();
        }
    }

    unsafe {
        let _ = CloseHandle(handle);
    }

    if dirs_by_frn.is_empty() && files.is_empty() {
        return false;
    }

    let root_name = format!("{}:", drive_letter);
    let root_dir_id = index.add_dir(u32::MAX, &root_name, EntryFlags(EntryFlags::IS_DIR));
    let mut frn_to_dir: HashMap<u64, u32> = HashMap::with_capacity(dirs_by_frn.len() + 4);
    frn_to_dir.insert(NTFS_ROOT_FRN, root_dir_id);

    let all_frns: Vec<u64> = dirs_by_frn.keys().copied().collect();
    let mut chain_buf = Vec::with_capacity(32);
    let mut path_buf = String::with_capacity(128);
    for frn in all_frns {
        resolve_frn_dir_iter(
            frn,
            &dirs_by_frn,
            &mut frn_to_dir,
            &mut chain_buf,
            &mut path_buf,
            index,
            ctx,
            root_dir_id,
        );
    }

    for (&frn, raw) in &dirs_by_frn {
        if let Some(&dir_id) = frn_to_dir.get(&frn) {
            let parent_id = index.dirs[dir_id as usize].parent;
            if parent_id == u32::MAX {
                continue;
            }
            let mut flags = index.dirs[dir_id as usize].flags.0;
            if (raw.attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
                flags |= EntryFlags::IS_HIDDEN;
            }
            if (raw.attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                flags |= EntryFlags::IS_SYSTEM;
            }
            index.add_entry(parent_id, &raw.name, Category::Folders, EntryFlags(flags), None);
        }
    }

    for f in files {
        let parent_id = frn_to_dir
            .get(&f.parent_frn)
            .copied()
            .unwrap_or(root_dir_id);
        let pflags = index.dirs[parent_id as usize].flags;
        if pflags.has(EntryFlags::IS_START_MENU) {
            continue;
        }
        let mut eflags = EntryFlags::NONE;
        if (f.attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            eflags |= EntryFlags::IS_HIDDEN;
        }
        if (f.attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            eflags |= EntryFlags::IS_SYSTEM;
        }
        if pflags.has(EntryFlags::IS_USER_SPACE) {
            eflags |= EntryFlags::IS_USER_SPACE;
        }
        if pflags.has(EntryFlags::IS_NOISY_PATH) {
            eflags |= EntryFlags::IS_NOISY_PATH;
        }

        let lower = f.name.to_lowercase();
        let ext = extract_ext_lower(&lower);
        let cat = classify_entry(false, ext, false);
        index.add_entry(parent_id, &f.name, cat, EntryFlags(eflags), None);
    }
    true
}

fn resolve_frn_dir_iter(
    start_frn: u64,
    dirs_by_frn: &HashMap<u64, NtfsRawDir>,
    frn_to_dir: &mut HashMap<u64, u32>,
    chain: &mut Vec<u64>,
    path_buf: &mut String,
    index: &mut ArenaIndex,
    ctx: &PriorityPaths,
    root_dir_id: u32,
) {
    if frn_to_dir.contains_key(&start_frn) {
        return;
    }
    chain.clear();
    let mut cur = start_frn;
    let mut base_dir_id = root_dir_id;
    let mut steps = 0usize;

    while !frn_to_dir.contains_key(&cur) && steps < 96 {
        let Some(raw) = dirs_by_frn.get(&cur) else {
            break;
        };
        chain.push(cur);
        if raw.parent_frn == cur || raw.parent_frn == 0 {
            break;
        }
        cur = raw.parent_frn;
        steps += 1;
    }

    if let Some(&resolved) = frn_to_dir.get(&cur) {
        base_dir_id = resolved;
    }

    for &frn in chain.iter().rev() {
        if let Some(&existing) = frn_to_dir.get(&frn) {
            base_dir_id = existing;
            continue;
        }
        let raw = &dirs_by_frn[&frn];
        let pflags = index.dirs[base_dir_id as usize].flags;
        let mut flags = EntryFlags::IS_DIR;
        if pflags.has(EntryFlags::IS_USER_SPACE) {
            flags |= EntryFlags::IS_USER_SPACE;
        }
        if pflags.has(EntryFlags::IS_START_MENU) {
            flags |= EntryFlags::IS_START_MENU;
        }
        if pflags.has(EntryFlags::IS_NOISY_PATH) {
            flags |= EntryFlags::IS_NOISY_PATH;
        }

        let name_lower = raw.name.to_lowercase();
        if is_noisy_dir_name_lower(&name_lower) {
            flags |= EntryFlags::IS_NOISY_PATH;
        }

        if (flags & (EntryFlags::IS_USER_SPACE | EntryFlags::IS_START_MENU))
            != (EntryFlags::IS_USER_SPACE | EntryFlags::IS_START_MENU)
        {
            index.reconstruct_dir_path(base_dir_id, path_buf);
            let full_lower = format!("{}\\{}", path_buf.trim_end_matches('\\'), name_lower)
                .to_lowercase();
            if ctx.is_user_path(&full_lower) {
                flags |= EntryFlags::IS_USER_SPACE;
            }
            if ctx.is_start_menu_path(&full_lower) {
                flags |= EntryFlags::IS_START_MENU;
            }
        }

        let new_id = index.add_dir(base_dir_id, &raw.name, EntryFlags(flags));
        frn_to_dir.insert(frn, new_id);
        base_dir_id = new_id;
    }
}

/// Tier 2: Fast parallel directory walker using `FindFirstFileExW` across all fixed drives.
fn parallel_walk_drives(
    drives: &[String],
    index: &mut ArenaIndex,
    ctx: &PriorityPaths,
    live_count: &AtomicU64,
    shared: &SharedIndex,
    status: &Arc<Mutex<ScanStatus>>,
    hwnd_raw: &Arc<AtomicUsize>,
    stop_flag: &AtomicBool,
    rescan_flag: &Arc<(Mutex<u64>, Condvar)>,
    my_gen: u64,
    stream_snapshots: bool,
) {
    struct WalkTask {
        path: String,
        parent_dir_id: u32,
        flags: EntryFlags,
    }

    struct LocalChild {
        name: String,
        category: Category,
        flags: EntryFlags,
        is_dir: bool,
        is_reparse: bool,
    }

    let index_mutex = Arc::new(Mutex::new(std::mem::replace(
        index,
        ArenaIndex::new(),
    )));

    let queue: Arc<(Mutex<VecDeque<WalkTask>>, Condvar)> =
        Arc::new((Mutex::new(VecDeque::with_capacity(4096)), Condvar::new()));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));

    {
        let mut idx_guard = index_mutex.lock().unwrap();
        let mut q_guard = queue.0.lock().unwrap();
        for drv in drives {
            let root_name = drv.trim_end_matches('\\');
            let root_id = idx_guard.add_dir(u32::MAX, root_name, EntryFlags(EntryFlags::IS_DIR));
            q_guard.push_back(WalkTask {
                path: root_name.to_string(),
                parent_dir_id: root_id,
                flags: EntryFlags(EntryFlags::IS_DIR),
            });
        }
    }

    let num_threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);

    let base_count = {
        let idx_guard = index_mutex.lock().unwrap();
        idx_guard.item_count() as u64
    };
    live_count.store(base_count, Ordering::Relaxed);

    let last_snapshot_items = Arc::new(AtomicU64::new(base_count));
    let last_ui_ms = Arc::new(AtomicU64::new(0));
    let start_instant = Instant::now();

    thread::scope(|s| {
        for _ in 0..num_threads {
            let queue = queue.clone();
            let active_workers = active_workers.clone();
            let done = done.clone();
            let index_mutex = index_mutex.clone();
            let live_count = live_count;
            let last_snapshot_items = last_snapshot_items.clone();
            let last_ui_ms = last_ui_ms.clone();

            s.spawn(move || {
                let mut local_entries: Vec<LocalChild> = Vec::with_capacity(64);
                let mut new_tasks: Vec<(String, usize, EntryFlags)> = Vec::with_capacity(16);

                loop {
                    if stop_flag.load(Ordering::Acquire) || is_gen_stale(rescan_flag, my_gen) {
                        done.store(true, Ordering::Release);
                        queue.1.notify_all();
                        break;
                    }

                    let task = {
                        let (lock, cvar) = &*queue;
                        let mut q = lock.lock().unwrap();
                        loop {
                            if let Some(t) = q.pop_front() {
                                active_workers.fetch_add(1, Ordering::AcqRel);
                                break Some(t);
                            }
                            if done.load(Ordering::Acquire)
                                || active_workers.load(Ordering::Acquire) == 0
                            {
                                done.store(true, Ordering::Release);
                                cvar.notify_all();
                                break None;
                            }
                            q = cvar.wait(q).unwrap();
                        }
                    };

                    let Some(task) = task else {
                        break;
                    };

                    local_entries.clear();
                    enumerate_dir_win32(&task.path, |name, attrs| {
                        let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                        let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
                        let mut eflags = if is_dir {
                            EntryFlags::IS_DIR
                        } else {
                            EntryFlags::NONE
                        };
                        if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
                            eflags |= EntryFlags::IS_HIDDEN;
                        }
                        if (attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                            eflags |= EntryFlags::IS_SYSTEM;
                        }
                        if task.flags.has(EntryFlags::IS_USER_SPACE) {
                            eflags |= EntryFlags::IS_USER_SPACE;
                        }
                        if task.flags.has(EntryFlags::IS_START_MENU) {
                            eflags |= EntryFlags::IS_START_MENU;
                        }
                        if task.flags.has(EntryFlags::IS_NOISY_PATH) {
                            eflags |= EntryFlags::IS_NOISY_PATH;
                        }

                        let lower = name.to_lowercase();
                        if is_dir && is_noisy_dir_name_lower(&lower) {
                            eflags |= EntryFlags::IS_NOISY_PATH;
                        }

                        let child_full_lower = if is_dir
                            && (eflags & (EntryFlags::IS_USER_SPACE | EntryFlags::IS_START_MENU))
                                != (EntryFlags::IS_USER_SPACE | EntryFlags::IS_START_MENU)
                        {
                            Some(format!("{}\\{}", task.path, lower).to_lowercase())
                        } else {
                            None
                        };

                        if let Some(ref full_low) = child_full_lower {
                            if ctx.is_user_path(full_low) {
                                eflags |= EntryFlags::IS_USER_SPACE;
                            }
                            if ctx.is_start_menu_path(full_low) {
                                eflags |= EntryFlags::IS_START_MENU;
                            }
                        }

                        let ext = if is_dir {
                            ""
                        } else {
                            extract_ext_lower(&lower)
                        };
                        let cat = classify_entry(
                            is_dir,
                            ext,
                            (eflags & EntryFlags::IS_START_MENU) != 0,
                        );
                        local_entries.push(LocalChild {
                            name: name.to_string(),
                            category: cat,
                            flags: EntryFlags(eflags),
                            is_dir,
                            is_reparse,
                        });
                    });

                    if !local_entries.is_empty() {
                        new_tasks.clear();
                        let skip_files_in_sm = task.flags.has(EntryFlags::IS_START_MENU);
                        let added_count;
                        {
                            let mut idx = index_mutex.lock().unwrap();
                            let before = idx.item_count();
                            for child in &local_entries {
                                if !skip_files_in_sm || child.is_dir {
                                    idx.add_entry(
                                        task.parent_dir_id,
                                        &child.name,
                                        child.category,
                                        child.flags,
                                        None,
                                    );
                                }
                                if child.is_dir && !child.is_reparse {
                                    let child_dir_id = idx.add_dir(
                                        task.parent_dir_id,
                                        &child.name,
                                        child.flags,
                                    );
                                    let child_path = format!("{}\\{}", task.path, child.name);
                                    new_tasks.push((
                                        child_path,
                                        child_dir_id as usize,
                                        child.flags,
                                    ));
                                }
                            }
                            added_count = (idx.item_count() - before) as u64;
                        }

                        if !new_tasks.is_empty() {
                            let (lock, cvar) = &*queue;
                            let mut q = lock.lock().unwrap();
                            for (p, cid, fl) in new_tasks.drain(..) {
                                q.push_back(WalkTask {
                                    path: p,
                                    parent_dir_id: cid as u32,
                                    flags: fl,
                                });
                            }
                            cvar.notify_all();
                        }

                        let total_now = live_count.fetch_add(added_count, Ordering::Relaxed) + added_count;
                        let elapsed_ms = start_instant.elapsed().as_millis() as u64;
                        let prev_ui = last_ui_ms.load(Ordering::Relaxed);
                        if elapsed_ms.saturating_sub(prev_ui) >= 220
                            && last_ui_ms
                                .compare_exchange(
                                    prev_ui,
                                    elapsed_ms,
                                    Ordering::AcqRel,
                                    Ordering::Relaxed,
                                )
                                .is_ok()
                        {
                            if let Ok(mut st) = status.lock() {
                                st.indexed_items = total_now as usize;
                            }
                            post_ui(hwnd_raw, WM_APP_INDEX_PROGRESS);

                            if stream_snapshots {
                                let prev_snap = last_snapshot_items.load(Ordering::Relaxed);
                                if total_now.saturating_sub(prev_snap) >= 25_000 {
                                    last_snapshot_items.store(total_now, Ordering::Relaxed);
                                    let snap = { index_mutex.lock().unwrap().clone() };
                                    shared.publish(snap);
                                    post_ui(hwnd_raw, WM_APP_INDEX_UPDATED);
                                }
                            }
                        }
                    }

                    if active_workers.fetch_sub(1, Ordering::AcqRel) == 1 {
                        let (lock, cvar) = &*queue;
                        let q = lock.lock().unwrap();
                        if q.is_empty() {
                            done.store(true, Ordering::Release);
                            cvar.notify_all();
                        }
                    }
                }
            });
        }
    });

    *index = Arc::try_unwrap(index_mutex)
        .map(|m| m.into_inner().unwrap())
        .unwrap_or_else(|arc| arc.lock().unwrap().clone());
}

/// Enumerates immediate children of `dir_path` using `FindFirstFileExW` (`FindExInfoBasic` + `LARGE_FETCH`).
fn enumerate_dir_win32(dir_path: &str, mut on_entry: impl FnMut(&str, u32)) {
    let clean = dir_path.trim_end_matches('\\');
    let pattern = if clean.starts_with("\\\\?\\") {
        format!("{}\\*", clean)
    } else {
        format!("\\\\?\\{}\\*", clean)
    };
    let wide: Vec<u16> = pattern.encode_utf16().chain(Some(0)).collect();

    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(wide.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let Ok(handle) = handle else {
        return;
    };
    if handle == INVALID_HANDLE_VALUE {
        return;
    }

    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        if len > 0 {
            let slice = &data.cFileName[..len];
            // Skip "." and ".."
            let is_dot = len == 1 && slice[0] == b'.' as u16;
            let is_dotdot = len == 2 && slice[0] == b'.' as u16 && slice[1] == b'.' as u16;
            if !is_dot && !is_dotdot {
                let name = String::from_utf16_lossy(slice);
                on_entry(&name, data.dwFileAttributes);
            }
        }

        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES || err == ERROR_MORE_DATA {
                break;
            }
            break;
        }
    }

    unsafe {
        let _ = FindClose(handle);
    }
}

/// Spawns one background `ReadDirectoryChangesW` watcher thread per fixed drive.
fn spawn_drive_watchers(
    drives: Vec<String>,
    queue: Arc<Mutex<Vec<(bool, bool, String)>>>,
    stop_flag: Arc<AtomicBool>,
) {
    for drv in drives {
        let q = queue.clone();
        let stop = stop_flag.clone();
        let _ = thread::Builder::new()
            .name(format!("altsearch-watch-{}", drv))
            .spawn(move || watch_drive_loop(&drv, &q, &stop));
    }
}

fn watch_drive_loop(
    drive_root: &str,
    queue: &Mutex<Vec<(bool, bool, String)>>,
    stop_flag: &AtomicBool,
) {
    let wide: Vec<u16> = drive_root.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let Ok(handle) = handle else {
        return;
    };
    if handle == INVALID_HANDLE_VALUE {
        return;
    }

    let mut buf = vec![0u8; 64 * 1024];
    let root_trim = drive_root.trim_end_matches('\\');

    while !stop_flag.load(Ordering::Acquire) {
        let mut bytes_ret = 0u32;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                Some(&mut bytes_ret),
                None,
                None,
            )
            .is_ok()
        };
        if !ok || bytes_ret == 0 {
            thread::sleep(Duration::from_millis(500));
            continue;
        }

        let mut offset = 0usize;
        let mut batch = Vec::new();
        while offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= bytes_ret as usize {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_bytes = info.FileNameLength as usize;
            let name_ptr = info.FileName.as_ptr();
            let u16_len = name_bytes / 2;
            let name_slice = unsafe { std::slice::from_raw_parts(name_ptr, u16_len) };
            let rel_path = String::from_utf16_lossy(name_slice);

            // Ignore AltSearch's own index.bin writes and noisy temporary churn
            if !rel_path.contains("\\AltSearch\\index.bin") {
                let full_path = format!("{}\\{}", root_trim, rel_path);
                let is_delete = info.Action == FILE_ACTION_REMOVED
                    || info.Action == FILE_ACTION_RENAMED_OLD_NAME;
                let is_add = info.Action == FILE_ACTION_ADDED
                    || info.Action == FILE_ACTION_RENAMED_NEW_NAME;

                if is_delete {
                    batch.push((true, false, full_path));
                } else if is_add {
                    let is_dir = Path::new(&full_path).is_dir() || is_dir_attr(&full_path);
                    batch.push((false, is_dir, full_path));
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }

        if !batch.is_empty() {
            if let Ok(mut guard) = queue.lock() {
                if guard.len() < 4096 {
                    guard.extend(batch);
                }
            }
        }
    }

    unsafe {
        let _ = CloseHandle(handle);
    }
}

fn is_dir_attr(path: &str) -> bool {
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != u32::MAX && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

fn spawn_watcher_applier(
    shared: SharedIndex,
    status: Arc<Mutex<ScanStatus>>,
    queue: Arc<Mutex<Vec<(bool, bool, String)>>>,
    hwnd_raw: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
) {
    let _ = thread::Builder::new()
        .name("altsearch-watch-apply".into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(650));
                let pending = {
                    let mut guard = queue.lock().unwrap();
                    if guard.is_empty() {
                        continue;
                    }
                    std::mem::take(&mut *guard)
                };

                let snap = shared.snapshot();
                if !snap.is_complete {
                    continue;
                }
                let mut next = (*snap).clone();
                next.apply_fs_changes(&pending);
                let total = next.item_count();
                shared.publish(next);
                if let Ok(mut st) = status.lock() {
                    if !st.is_scanning {
                        st.indexed_items = total;
                    }
                }
                post_ui(&hwnd_raw, WM_APP_INDEX_UPDATED);
            }
        });
}

