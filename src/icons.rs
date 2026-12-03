//! Asynchronous native Windows shell icon extractor & premultiplied-BGRA cache.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, PostMessageW, HICON, ICONINFO,
};

use crate::model::{extract_ext_lower, Category, EntryFlags, SearchHit};

pub const WM_APP_ICON_READY: u32 = 0x8000 + 104;
const MAX_CACHED_ICONS: usize = 1024;

#[derive(Clone)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub premul_bgra: Vec<u8>,
}

#[derive(Clone)]
struct IconRequest {
    cache_key: String,
    path: String,
    is_dir: bool,
    is_virtual: bool,
    ext_hint: String,
}

pub struct IconCache {
    cache: Arc<Mutex<HashMap<String, Option<Arc<IconBitmap>>>>>,
    order: Arc<Mutex<VecDeque<String>>>,
    inflight: Arc<Mutex<HashSet<String>>>,
    queue: Arc<(Mutex<VecDeque<IconRequest>>, Condvar)>,
    hwnd_raw: Arc<AtomicUsize>,
}

fn ext_lower_for_hit(hit: &SearchHit) -> String {
    let file_part = if !hit.full_path.is_empty() {
        hit.full_path
            .rsplit('\\')
            .next()
            .unwrap_or(&hit.full_path)
    } else {
        hit.name.as_str()
    };
    let lower = file_part.to_lowercase();
    extract_ext_lower(&lower).to_string()
}

impl IconCache {
    pub fn new() -> Self {
        let mgr = Self {
            cache: Arc::new(Mutex::new(HashMap::with_capacity(256))),
            order: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CACHED_ICONS))),
            inflight: Arc::new(Mutex::new(HashSet::new())),
            queue: Arc::new((Mutex::new(VecDeque::with_capacity(64)), Condvar::new())),
            hwnd_raw: Arc::new(AtomicUsize::new(0)),
        };
        mgr.spawn_worker();
        mgr
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd_raw.store(hwnd.0 as usize, Ordering::Release);
    }

    /// Computes a deterministic cache key for a hit.
    /// Generic files share icons by extension; apps/shortcuts/executables cache by full path.
    pub fn key_for_hit(hit: &SearchHit) -> String {
        if hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
            if hit.launch_target.starts_with("ms-settings:") {
                return "__win_settings__".to_string();
            }
            return format!("__v__{}", hit.launch_target.to_lowercase());
        }
        if hit.category == Category::Folders || hit.flags.has(EntryFlags::IS_DIR) {
            return "__folder__".to_string();
        }
        let ext = ext_lower_for_hit(hit);
        if matches!(
            ext.as_str(),
            "exe" | "lnk" | "ico" | "url" | "msc" | "cpl" | "appref-ms"
        ) {
            return format!("__p__{}", hit.full_path.to_lowercase());
        }
        if ext.is_empty() {
            "__file__".to_string()
        } else {
            format!("__e__.{}", ext)
        }
    }

    /// Returns cached icon if ready; otherwise queues extraction in the background.
    pub fn get_or_request(&self, hit: &SearchHit) -> Option<Arc<IconBitmap>> {
        let key = Self::key_for_hit(hit);
        {
            let map = self.cache.lock().unwrap();
            if let Some(entry) = map.get(&key) {
                return entry.clone();
            }
        }

        {
            let mut inf = self.inflight.lock().unwrap();
            if !inf.insert(key.clone()) {
                return None;
            }
        }

        let ext = ext_lower_for_hit(hit);
        let req = IconRequest {
            cache_key: key,
            path: if hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
                hit.launch_target.clone()
            } else {
                hit.full_path.clone()
            },
            is_dir: hit.category == Category::Folders || hit.flags.has(EntryFlags::IS_DIR),
            is_virtual: hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING),
            ext_hint: ext,
        };

        let (lock, cvar) = &*self.queue;
        {
            let mut q = lock.lock().unwrap();
            if q.len() < 256 {
                q.push_back(req);
            }
        }
        cvar.notify_one();
        None
    }

    fn spawn_worker(&self) {
        let cache = self.cache.clone();
        let order = self.order.clone();
        let inflight = self.inflight.clone();
        let queue = self.queue.clone();
        let hwnd_raw = self.hwnd_raw.clone();

        thread::Builder::new()
            .name("altsearch-icons".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                loop {
                    let req = {
                        let (lock, cvar) = &*queue;
                        let mut guard = lock.lock().unwrap();
                        while guard.is_empty() {
                            guard = cvar.wait(guard).unwrap();
                        }
                        guard.pop_front().unwrap()
                    };

                    let bmp = extract_icon_for_request(&req).map(Arc::new);
                    {
                        let mut map = cache.lock().unwrap();
                        let mut ord = order.lock().unwrap();
                        if !map.contains_key(&req.cache_key) {
                            if ord.len() >= MAX_CACHED_ICONS {
                                if let Some(oldest) = ord.pop_front() {
                                    map.remove(&oldest);
                                }
                            }
                            ord.push_back(req.cache_key.clone());
                        }
                        map.insert(req.cache_key.clone(), bmp);
                    }
                    {
                        let mut inf = inflight.lock().unwrap();
                        inf.remove(&req.cache_key);
                    }

                    // Coalesce UI wakeup if queue still has items
                    let empty_now = queue.0.lock().unwrap().is_empty();
                    let raw = hwnd_raw.load(Ordering::Acquire);
                    if raw != 0 && (empty_now || queue.0.lock().unwrap().len() % 4 == 0) {
                        let _ = PostMessageW(
                            HWND(raw as *mut c_void),
                            WM_APP_ICON_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                #[allow(unreachable_code)]
                CoUninitialize();
            })
            .expect("failed to spawn icon worker");
    }
}

fn extract_icon_for_request(req: &IconRequest) -> Option<IconBitmap> {
    if req.is_virtual {
        if req.path.starts_with("ms-settings:") {
            let sys_cpl = "C:\\Windows\\System32\\control.exe";
            if let Some(bmp) = sh_get_icon(sys_cpl, false, false) {
                return Some(bmp);
            }
        } else {
            let sys_path = format!("C:\\Windows\\System32\\{}", req.path);
            if let Some(bmp) = sh_get_icon(&sys_path, false, false) {
                return Some(bmp);
            }
        }
        return sh_get_icon(".exe", false, true);
    }

    if req.is_dir {
        return sh_get_icon("folder", true, true);
    }

    if matches!(
        req.ext_hint.as_str(),
        "exe" | "lnk" | "ico" | "url" | "msc" | "cpl" | "appref-ms"
    ) {
        if let Some(bmp) = sh_get_icon(&req.path, false, false) {
            return Some(bmp);
        }
    }

    let ext_query = if req.ext_hint.is_empty() {
        "file".to_string()
    } else {
        format!(".{}", req.ext_hint)
    };
    sh_get_icon(&ext_query, false, true)
}

fn sh_get_icon(query: &str, is_dir: bool, use_attrs: bool) -> Option<IconBitmap> {
    let wide: Vec<u16> = query.encode_utf16().chain(Some(0)).collect();
    let mut shfi = SHFILEINFOW::default();
    let mut flags = SHGFI_ICON | SHGFI_LARGEICON;
    if use_attrs {
        flags |= SHGFI_USEFILEATTRIBUTES;
    }
    let attrs = if is_dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };

    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if res == 0 || shfi.hIcon.is_invalid() {
        return None;
    }

    let bmp = hicon_to_premul_bgra(shfi.hIcon);
    unsafe {
        let _ = DestroyIcon(shfi.hIcon);
    }
    bmp
}

fn hicon_to_premul_bgra(hicon: HICON) -> Option<IconBitmap> {
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(hicon, &mut info).is_err() {
            return None;
        }

        let cleanup = || {
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(info.hbmColor);
            }
            if !info.hbmMask.is_invalid() {
                let _ = DeleteObject(info.hbmMask);
            }
        };

        if info.hbmColor.is_invalid() {
            cleanup();
            return None;
        }

        let mut bm = BITMAP::default();
        if GetObjectW(
            info.hbmColor,
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut c_void),
        ) == 0
        {
            cleanup();
            return None;
        }

        let w = bm.bmWidth.max(1) as u32;
        let h = bm.bmHeight.max(1) as u32;
        if w > 256 || h > 256 {
            cleanup();
            return None;
        }

        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            cleanup();
            return None;
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc,
            info.hbmColor,
            0,
            h,
            Some(pixels.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            let _ = DeleteDC(hdc);
            cleanup();
            return None;
        }

        let has_alpha = pixels.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha && !info.hbmMask.is_invalid() {
            let mut mask_pixels = vec![0u8; (w * h * 4) as usize];
            let m_lines = GetDIBits(
                hdc,
                info.hbmMask,
                0,
                h,
                Some(mask_pixels.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if m_lines != 0 {
                for (px, mpx) in pixels.chunks_exact_mut(4).zip(mask_pixels.chunks_exact(4)) {
                    // Mask is white (255) for transparent, black (0) for opaque
                    px[3] = if mpx[0] > 128 { 0 } else { 255 };
                }
            } else {
                for px in pixels.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }

        let _ = DeleteDC(hdc);
        cleanup();

        // Premultiply RGB by A for Direct2D D2D1_ALPHA_MODE_PREMULTIPLIED
        for px in pixels.chunks_exact_mut(4) {
            let a = px[3] as u16;
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
                px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
                px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
            }
        }

        Some(IconBitmap {
            width: w,
            height: h,
            premul_bgra: pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hit(name: &str, full_path: &str, cat: Category) -> SearchHit {
        SearchHit {
            entry_idx: 0,
            name: name.to_string(),
            full_path: full_path.to_string(),
            parent_path: String::new(),
            launch_target: full_path.to_string(),
            category: cat,
            flags: EntryFlags(EntryFlags::NONE),
            score: 0,
            is_pinned: false,
            match_ranges: Vec::new(),
        }
    }

    #[test]
    fn lnk_and_url_use_full_path_extension_when_display_name_is_stripped() {
        let lnk_hit = make_hit(
            "Google Chrome",
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Google Chrome.lnk",
            Category::Apps,
        );
        assert_eq!(
            IconCache::key_for_hit(&lnk_hit),
            "__p__c:\\programdata\\microsoft\\windows\\start menu\\programs\\google chrome.lnk"
        );

        let url_hit = make_hit(
            "GitHub",
            "C:\\Users\\Test\\Desktop\\GitHub.url",
            Category::Apps,
        );
        assert!(IconCache::key_for_hit(&url_hit).starts_with("__p__"));

        let no_ext_hit = make_hit("README", "C:\\Proj\\README", Category::Files);
        assert_eq!(IconCache::key_for_hit(&no_ext_hit), "__file__");

        let pdf_hit = make_hit("Report.pdf", "C:\\Docs\\Report.pdf", Category::Documents);
        assert_eq!(IconCache::key_for_hit(&pdf_hit), "__e__.pdf");
    }
}
