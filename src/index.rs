//! Compact flat-arena index for whole-system files, folders, apps, and Windows settings.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::model::{
    classify_entry, extract_ext_lower, is_noisy_dir_name_lower, Category, DirNode, Entry,
    EntryFlags,
};

const CACHE_MAGIC: &[u8; 8] = b"ALTSRCH1";
const CACHE_VERSION: u32 = 1;

/// Compact in-memory snapshot of the entire indexed filesystem + Windows settings.
#[derive(Clone)]
pub struct ArenaIndex {
    pub dirs: Vec<DirNode>,
    pub dir_names: Vec<u8>,
    pub entries: Vec<Entry>,
    pub names_orig: Vec<u8>,
    pub names_lower: Vec<u8>,
    pub launch_targets: Vec<String>,
    pub is_complete: bool,
    pub is_ntfs_turbo: bool,
    pub drives: Vec<String>,
    pub category_totals: [usize; Category::COUNT],
}

impl ArenaIndex {
    pub fn new() -> Self {
        Self {
            dirs: Vec::new(),
            dir_names: Vec::new(),
            entries: Vec::new(),
            names_orig: Vec::new(),
            names_lower: Vec::new(),
            launch_targets: Vec::new(),
            is_complete: false,
            is_ntfs_turbo: false,
            drives: Vec::new(),
            category_totals: [0; Category::COUNT],
        }
    }

    pub fn with_capacity(est_dirs: usize, est_entries: usize) -> Self {
        Self {
            dirs: Vec::with_capacity(est_dirs),
            dir_names: Vec::with_capacity(est_dirs * 14),
            entries: Vec::with_capacity(est_entries),
            names_orig: Vec::with_capacity(est_entries * 22),
            names_lower: Vec::with_capacity(est_entries * 22),
            launch_targets: Vec::with_capacity(64),
            is_complete: false,
            is_ntfs_turbo: false,
            drives: Vec::new(),
            category_totals: [0; Category::COUNT],
        }
    }

    #[inline]
    pub fn item_count(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn entry_name<'a>(&'a self, entry: &Entry) -> &'a str {
        let start = entry.name_off as usize;
        let end = start + entry.name_len as usize;
        // Safety: only valid UTF-8 strings are pushed into `names_orig`.
        unsafe { std::str::from_utf8_unchecked(&self.names_orig[start..end]) }
    }

    #[inline]
    pub fn entry_name_lower<'a>(&'a self, entry: &Entry) -> &'a str {
        let start = entry.lower_off as usize;
        let end = start + entry.lower_len as usize;
        unsafe { std::str::from_utf8_unchecked(&self.names_lower[start..end]) }
    }

    #[inline]
    pub fn dir_name<'a>(&'a self, dir_id: u32) -> &'a str {
        let node = &self.dirs[dir_id as usize];
        let start = node.name_off as usize;
        let end = start + node.name_len as usize;
        unsafe { std::str::from_utf8_unchecked(&self.dir_names[start..end]) }
    }

    /// Adds a directory node under `parent` (`u32::MAX` for drive root like `"C:"`).
    pub fn add_dir(&mut self, parent: u32, name: &str, flags: EntryFlags) -> u32 {
        let id = self.dirs.len() as u32;
        let name_off = self.dir_names.len() as u32;
        let truncated = truncate_to_u16_utf8(name);
        self.dir_names.extend_from_slice(truncated.as_bytes());
        self.dirs.push(DirNode {
            parent,
            name_off,
            name_len: truncated.len() as u16,
            flags,
        });
        id
    }

    /// Adds an indexed entry (file, folder, app, or virtual Windows setting).
    pub fn add_entry(
        &mut self,
        parent_dir: u32,
        name: &str,
        category: Category,
        flags: EntryFlags,
        launch_target: Option<&str>,
    ) {
        let truncated = truncate_to_u16_utf8(name);
        if truncated.is_empty() {
            return;
        }
        let lower = truncated.to_lowercase();
        let lower_trunc = truncate_to_u16_utf8(&lower);

        let name_off = self.names_orig.len() as u32;
        self.names_orig.extend_from_slice(truncated.as_bytes());

        let lower_off = self.names_lower.len() as u32;
        self.names_lower.extend_from_slice(lower_trunc.as_bytes());

        let target_idx = if let Some(t) = launch_target {
            let idx = self.launch_targets.len() as u32;
            self.launch_targets.push(t.to_string());
            idx
        } else {
            u32::MAX
        };

        self.entries.push(Entry {
            parent_dir,
            name_off,
            lower_off,
            name_len: truncated.len() as u16,
            lower_len: lower_trunc.len() as u16,
            category,
            flags,
            target_idx,
        });
        self.category_totals[category as usize] += 1;
    }

    /// Reconstructs the directory path for `dir_id` into `buf` (without trailing backslash unless drive root).
    pub fn reconstruct_dir_path(&self, dir_id: u32, buf: &mut String) {
        buf.clear();
        if dir_id == u32::MAX || (dir_id as usize) >= self.dirs.len() {
            return;
        }
        // Collect chain from leaf up to root (max depth bounded to avoid corruption loops).
        let mut chain: [u32; 96] = [0; 96];
        let mut depth = 0usize;
        let mut cur = dir_id;
        while cur != u32::MAX && (cur as usize) < self.dirs.len() && depth < chain.len() {
            chain[depth] = cur;
            depth += 1;
            cur = self.dirs[cur as usize].parent;
        }

        for i in (0..depth).rev() {
            let seg = self.dir_name(chain[i]);
            if !buf.is_empty() {
                if self.dirs[chain[i] as usize].flags.has(EntryFlags::IS_VIRTUAL_SETTING)
                    || (i + 1 < depth
                        && self.dirs[chain[i + 1] as usize]
                            .flags
                            .has(EntryFlags::IS_VIRTUAL_SETTING))
                {
                    buf.push_str(" › ");
                } else if !buf.ends_with('\\') {
                    buf.push('\\');
                }
            }
            buf.push_str(seg);
        }
        // Ensure bare drive root like "C:" renders as "C:\"
        if buf.len() == 2 && buf.as_bytes()[1] == b':' {
            buf.push('\\');
        }
    }

    /// Returns `(full_path, parent_path, launch_target)` for an entry.
    pub fn resolve_paths(&self, entry: &Entry) -> (String, String, String) {
        let name = self.entry_name(entry);
        let mut parent_path = String::with_capacity(96);
        self.reconstruct_dir_path(entry.parent_dir, &mut parent_path);

        let full_path = if entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
            if parent_path.is_empty() {
                name.to_string()
            } else {
                format!("{} › {}", parent_path, name)
            }
        } else if parent_path.is_empty() {
            name.to_string()
        } else if parent_path.ends_with('\\') {
            format!("{}{}", parent_path, name)
        } else {
            format!("{}\\{}", parent_path, name)
        };

        let launch_target = if entry.target_idx != u32::MAX
            && (entry.target_idx as usize) < self.launch_targets.len()
        {
            self.launch_targets[entry.target_idx as usize].clone()
        } else {
            full_path.clone()
        };

        (full_path, parent_path, launch_target)
    }

    /// Appends built-in Windows 11 Settings & System Tools so they appear alongside apps/files.
    pub fn add_builtin_windows_settings(&mut self) {
        let vflag = EntryFlags(EntryFlags::IS_VIRTUAL_SETTING);
        let root = self.add_dir(u32::MAX, "Windows Settings", vflag);
        let sys = self.add_dir(root, "System", vflag);
        let net = self.add_dir(root, "Network & Devices", vflag);
        let pers = self.add_dir(root, "Personalization & Apps", vflag);
        let tools = self.add_dir(root, "System Tools", vflag);

        let items: &[(u32, &str, &str)] = &[
            (sys, "Display Settings", "ms-settings:display"),
            (sys, "Sound Settings", "ms-settings:sound"),
            (sys, "Notifications Settings", "ms-settings:notifications"),
            (sys, "Power & Battery Settings", "ms-settings:powersleep"),
            (sys, "Storage Settings", "ms-settings:storagesense"),
            (sys, "Multitasking Settings", "ms-settings:multitasking"),
            (sys, "System About & Specs", "ms-settings:about"),
            (sys, "Windows Update", "ms-settings:windowsupdate"),
            (sys, "Privacy & Security", "ms-settings:privacy"),
            (sys, "Windows Security", "ms-settings:windowsdefender"),
            (net, "Bluetooth & Devices", "ms-settings:bluetooth"),
            (net, "Wi-Fi Settings", "ms-settings:network-wifi"),
            (net, "Network & Internet Settings", "ms-settings:network-status"),
            (net, "Ethernet Settings", "ms-settings:network-ethernet"),
            (net, "Printers & Scanners", "ms-settings:printers"),
            (net, "Mouse & Touchpad Settings", "ms-settings:mousetouchpad"),
            (pers, "Installed Apps", "ms-settings:appsfeatures"),
            (pers, "Default Apps", "ms-settings:defaultapps"),
            (pers, "Startup Apps", "ms-settings:startupapps"),
            (pers, "Personalization & Colors", "ms-settings:personalization"),
            (pers, "Taskbar Settings", "ms-settings:taskbar"),
            (pers, "Accounts Settings", "ms-settings:yourinfo"),
            (pers, "Time & Language", "ms-settings:dateandtime"),
            (tools, "Task Manager", "taskmgr.exe"),
            (tools, "Device Manager", "devmgmt.msc"),
            (tools, "Control Panel", "control.exe"),
            (tools, "Disk Management", "diskmgmt.msc"),
            (tools, "Services", "services.msc"),
            (tools, "Registry Editor", "regedit.exe"),
            (tools, "System Properties & Environment Variables", "sysdm.cpl"),
            (tools, "Command Prompt", "cmd.exe"),
            (tools, "Windows PowerShell", "powershell.exe"),
            (tools, "Resource Monitor", "resmon.exe"),
            (tools, "Performance Monitor", "perfmon.exe"),
        ];

        for &(parent, name, target) in items {
            self.add_entry(
                parent,
                name,
                Category::Apps,
                EntryFlags(EntryFlags::IS_VIRTUAL_SETTING | EntryFlags::IS_START_MENU),
                Some(target),
            );
        }
    }

    /// Recomputes `category_totals` from scratch (e.g. after mutations).
    pub fn recompute_totals(&mut self) {
        self.category_totals = [0; Category::COUNT];
        for e in &self.entries {
            if e.name_len > 0 {
                self.category_totals[e.category as usize] += 1;
            }
        }
    }

    /// Applies a batch of live filesystem changes `(is_delete, is_dir, full_path)` to the index.
    pub fn apply_fs_changes(&mut self, changes: &[(bool, bool, String)]) {
        if changes.is_empty() {
            return;
        }

        // Build fast dir path -> dir_id map once for the batch.
        let mut dir_map: HashMap<String, u32> = HashMap::with_capacity(self.dirs.len().min(65536));
        let mut path_buf = String::with_capacity(128);
        for id in 0..self.dirs.len() {
            if self.dirs[id].flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
                continue;
            }
            self.reconstruct_dir_path(id as u32, &mut path_buf);
            dir_map.insert(path_buf.to_lowercase(), id as u32);
        }

        // Collect parent_dir + lowercase name keys to remove or deduplicate.
        let mut removed_keys: HashMap<(u32, String), ()> = HashMap::new();
        let mut to_add: Vec<(u32, String, bool, EntryFlags)> = Vec::new();

        for (is_delete, is_dir, full_path) in changes {
            let clean = full_path.trim_end_matches('\\');
            let Some(pos) = clean.rfind('\\') else {
                continue;
            };
            let parent_str = if pos == 2 && clean.as_bytes().get(1) == Some(&b':') {
                &clean[..3] // "C:\"
            } else {
                &clean[..pos]
            };
            let name = &clean[pos + 1..];
            if name.is_empty() {
                continue;
            }

            if *is_delete {
                if let Some(&pdir) = dir_map.get(&parent_str.to_lowercase()) {
                    removed_keys.insert((pdir, name.to_lowercase()), ());
                }
            } else {
                let pdir = ensure_dir_chain(self, &mut dir_map, parent_str);
                let name_lower = name.to_lowercase();
                // Mark any existing entry with same (parent_dir, name_lower) replaced
                removed_keys.insert((pdir, name_lower), ());
                let parent_flags = if (pdir as usize) < self.dirs.len() {
                    self.dirs[pdir as usize].flags
                } else {
                    EntryFlags(EntryFlags::NONE)
                };
                let mut eflags = if *is_dir {
                    EntryFlags::IS_DIR
                } else {
                    EntryFlags::NONE
                };
                if parent_flags.has(EntryFlags::IS_USER_SPACE) {
                    eflags |= EntryFlags::IS_USER_SPACE;
                }
                if parent_flags.has(EntryFlags::IS_START_MENU) {
                    eflags |= EntryFlags::IS_START_MENU;
                }
                if parent_flags.has(EntryFlags::IS_NOISY_PATH) {
                    eflags |= EntryFlags::IS_NOISY_PATH;
                }
                to_add.push((pdir, name.to_string(), *is_dir, EntryFlags(eflags)));
            }
        }

        if !removed_keys.is_empty() {
            for entry in &mut self.entries {
                if entry.name_len == 0 {
                    continue;
                }
                let start = entry.lower_off as usize;
                let end = start + entry.lower_len as usize;
                let lower = unsafe { std::str::from_utf8_unchecked(&self.names_lower[start..end]) };
                if removed_keys.contains_key(&(entry.parent_dir, lower.to_string())) {
                    entry.name_len = 0;
                    entry.lower_len = 0;
                }
            }
        }

        for (pdir, name, is_dir, flags) in to_add {
            let lower = name.to_lowercase();
            let ext = extract_ext_lower(&lower);
            let cat = classify_entry(is_dir, ext, flags.has(EntryFlags::IS_START_MENU));
            self.add_entry(pdir, &name, cat, flags, None);
        }

        self.recompute_totals();
    }

    /// Saves the index snapshot to `%LOCALAPPDATA%\AltSearch\index.bin`.
    pub fn save_cache(&self) -> std::io::Result<()> {
        let Some(path) = cache_file_path() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("bin.tmp");
        {
            let file = File::create(&tmp_path)?;
            let mut w = BufWriter::with_capacity(256 * 1024, file);
            self.write_cache_to(&mut w)?;
            w.flush()?;
        }
        let _ = fs::remove_file(&path);
        fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    /// Writes the binary cache format to any `Write` sink.
    pub fn write_cache_to(&self, w: &mut impl Write) -> std::io::Result<()> {
        w.write_all(CACHE_MAGIC)?;
        write_u32(w, CACHE_VERSION)?;
        write_u8(w, u8::from(self.is_ntfs_turbo))?;
        write_u32(w, self.drives.len() as u32)?;
        for d in &self.drives {
            write_str(w, d)?;
        }

        write_u32(w, self.dirs.len() as u32)?;
        for d in &self.dirs {
            write_u32(w, d.parent)?;
            write_u32(w, d.name_off)?;
            write_u16(w, d.name_len)?;
            write_u8(w, d.flags.0)?;
        }

        write_u32(w, self.dir_names.len() as u32)?;
        w.write_all(&self.dir_names)?;

        write_u32(w, self.entries.len() as u32)?;
        for e in &self.entries {
            write_u32(w, e.parent_dir)?;
            write_u32(w, e.name_off)?;
            write_u32(w, e.lower_off)?;
            write_u16(w, e.name_len)?;
            write_u16(w, e.lower_len)?;
            write_u8(w, e.category as u8)?;
            write_u8(w, e.flags.0)?;
            write_u32(w, e.target_idx)?;
        }

        write_u32(w, self.names_orig.len() as u32)?;
        w.write_all(&self.names_orig)?;

        write_u32(w, self.names_lower.len() as u32)?;
        w.write_all(&self.names_lower)?;

        write_u32(w, self.launch_targets.len() as u32)?;
        for t in &self.launch_targets {
            write_str(w, t)?;
        }
        Ok(())
    }

    /// Loads the cached index from `%LOCALAPPDATA%\AltSearch\index.bin`, if valid.
    pub fn load_cache() -> Option<Self> {
        let path = cache_file_path()?;
        let bytes = fs::read(&path).ok()?;
        Self::deserialize_cache(&bytes)
    }

    /// Decodes a binary cache buffer produced by `write_cache_to`.
    pub fn deserialize_cache(bytes: &[u8]) -> Option<Self> {
        let mut r = ByteCursor::new(bytes);

        let magic = r.read_slice(8)?;
        if magic != CACHE_MAGIC {
            return None;
        }
        let version = r.read_u32()?;
        if version != CACHE_VERSION {
            return None;
        }

        let is_ntfs_turbo = r.read_u8()? != 0;
        let drive_count = r.read_u32()? as usize;
        if drive_count > 64 {
            return None;
        }
        let mut drives = Vec::with_capacity(drive_count);
        for _ in 0..drive_count {
            drives.push(r.read_str()?);
        }

        let dir_count = r.read_u32()? as usize;
        if r.remaining() < dir_count.saturating_mul(11) {
            return None;
        }
        let mut dirs = Vec::with_capacity(dir_count);
        for _ in 0..dir_count {
            dirs.push(DirNode {
                parent: r.read_u32()?,
                name_off: r.read_u32()?,
                name_len: r.read_u16()?,
                flags: EntryFlags(r.read_u8()?),
            });
        }

        let dir_names_len = r.read_u32()? as usize;
        let dir_names_slice = r.read_slice(dir_names_len)?;
        if std::str::from_utf8(dir_names_slice).is_err() {
            return None;
        }
        let dir_names = dir_names_slice.to_vec();

        let entry_count = r.read_u32()? as usize;
        if r.remaining() < entry_count.saturating_mul(22) {
            return None;
        }
        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            entries.push(Entry {
                parent_dir: r.read_u32()?,
                name_off: r.read_u32()?,
                lower_off: r.read_u32()?,
                name_len: r.read_u16()?,
                lower_len: r.read_u16()?,
                category: Category::from_u8(r.read_u8()?),
                flags: EntryFlags(r.read_u8()?),
                target_idx: r.read_u32()?,
            });
        }

        let orig_len = r.read_u32()? as usize;
        let orig_slice = r.read_slice(orig_len)?;
        if std::str::from_utf8(orig_slice).is_err() {
            return None;
        }
        let names_orig = orig_slice.to_vec();

        let lower_len = r.read_u32()? as usize;
        let lower_slice = r.read_slice(lower_len)?;
        if std::str::from_utf8(lower_slice).is_err() {
            return None;
        }
        let names_lower = lower_slice.to_vec();

        let targets_len = r.read_u32()? as usize;
        if r.remaining() < targets_len.saturating_mul(4) {
            return None;
        }
        let mut launch_targets = Vec::with_capacity(targets_len);
        for _ in 0..targets_len {
            launch_targets.push(r.read_str()?);
        }

        let mut idx = Self {
            dirs,
            dir_names,
            entries,
            names_orig,
            names_lower,
            launch_targets,
            is_complete: true,
            is_ntfs_turbo,
            drives,
            category_totals: [0; Category::COUNT],
        };
        idx.recompute_totals();
        Some(idx)
    }
}

fn ensure_dir_chain(
    index: &mut ArenaIndex,
    dir_map: &mut HashMap<String, u32>,
    full_dir: &str,
) -> u32 {
    let key = full_dir.to_lowercase();
    if let Some(&id) = dir_map.get(&key) {
        return id;
    }

    let trimmed = full_dir.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        let id = index.add_dir(u32::MAX, trimmed, EntryFlags(EntryFlags::IS_DIR));
        dir_map.insert(format!("{}\\", trimmed).to_lowercase(), id);
        dir_map.insert(trimmed.to_lowercase(), id);
        return id;
    }

    let Some(pos) = trimmed.rfind('\\') else {
        return u32::MAX;
    };
    let parent_str = if pos == 2 && trimmed.as_bytes().get(1) == Some(&b':') {
        &trimmed[..3]
    } else {
        &trimmed[..pos]
    };
    let seg = &trimmed[pos + 1..];
    let parent_id = ensure_dir_chain(index, dir_map, parent_str);
    let pflags = if (parent_id as usize) < index.dirs.len() {
        index.dirs[parent_id as usize].flags.0
    } else {
        0
    };
    let mut flags = pflags | EntryFlags::IS_DIR;
    if is_noisy_dir_name_lower(&seg.to_lowercase()) {
        flags |= EntryFlags::IS_NOISY_PATH;
    }
    let id = index.add_dir(parent_id, seg, EntryFlags(flags));
    dir_map.insert(key, id);
    id
}

pub fn cache_file_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("AltSearch").join("index.bin"))
}

#[inline]
fn truncate_to_u16_utf8(s: &str) -> &str {
    if s.len() <= u16::MAX as usize {
        return s;
    }
    let mut end = u16::MAX as usize;
    while !s.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    &s[..end]
}

fn write_u8(w: &mut impl Write, v: u8) -> std::io::Result<()> {
    w.write_all(&[v])
}
fn write_u16(w: &mut impl Write, v: u16) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_u32(w: &mut impl Write, v: u32) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_str(w: &mut impl Write, s: &str) -> std::io::Result<()> {
    let b = s.as_bytes();
    write_u32(w, b.len() as u32)?;
    w.write_all(b)
}

struct ByteCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    fn read_slice(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Some(s)
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        let s = self.read_slice(2)?;
        Some(u16::from_le_bytes([s[0], s[1]]))
    }

    #[inline]
    fn read_u32(&mut self) -> Option<u32> {
        let s = self.read_slice(4)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    #[inline]
    fn read_str(&mut self) -> Option<String> {
        let len = self.read_u32()? as usize;
        if len > 65536 {
            return None;
        }
        let s = self.read_slice(len)?;
        std::str::from_utf8(s).ok().map(str::to_string)
    }
}

/// Lock-free-for-readers shared handle to the latest `ArenaIndex` snapshot.
#[derive(Clone)]
pub struct SharedIndex {
    inner: Arc<RwLock<Arc<ArenaIndex>>>,
}

impl SharedIndex {
    pub fn new(initial: ArenaIndex) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Arc::new(initial))),
        }
    }

    #[inline]
    pub fn snapshot(&self) -> Arc<ArenaIndex> {
        self.inner.read().unwrap().clone()
    }

    pub fn publish(&self, next: ArenaIndex) {
        let mut guard = self.inner.write().unwrap();
        *guard = Arc::new(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_path_reconstruction_and_cache() {
        let mut idx = ArenaIndex::with_capacity(8, 8);
        idx.drives.push("C:\\".to_string());
        let c_root = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let users = idx.add_dir(c_root, "Users", EntryFlags(EntryFlags::IS_DIR));
        let docs = idx.add_dir(
            users,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        idx.add_entry(
            docs,
            "Report 2026.pdf",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            c_root,
            "Projects",
            Category::Folders,
            EntryFlags(EntryFlags::IS_DIR),
            None,
        );
        idx.add_builtin_windows_settings();

        let (full, parent, target) = idx.resolve_paths(&idx.entries[0]);
        assert_eq!(full, "C:\\Users\\Documents\\Report 2026.pdf");
        assert_eq!(parent, "C:\\Users\\Documents");
        assert_eq!(target, full);

        let (full_dir, parent_dir, _) = idx.resolve_paths(&idx.entries[1]);
        assert_eq!(full_dir, "C:\\Projects");
        assert_eq!(parent_dir, "C:\\");
        assert!(idx.entries.len() > 20);
    }

    #[test]
    fn cache_roundtrip_serialize_and_deserialize() {
        let mut idx = ArenaIndex::with_capacity(8, 8);
        idx.is_ntfs_turbo = true;
        idx.drives.push("C:\\".to_string());
        let c_root = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let docs = idx.add_dir(
            c_root,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        idx.add_entry(
            docs,
            "Report 2026.pdf",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_builtin_windows_settings();

        let mut buf = Vec::new();
        idx.write_cache_to(&mut buf).expect("serialize failed");
        let decoded = ArenaIndex::deserialize_cache(&buf).expect("deserialize failed");

        assert_eq!(decoded.drives, idx.drives);
        assert_eq!(decoded.is_ntfs_turbo, idx.is_ntfs_turbo);
        assert_eq!(decoded.dirs.len(), idx.dirs.len());
        assert_eq!(decoded.entries.len(), idx.entries.len());
        assert_eq!(decoded.category_totals, idx.category_totals);
        let (full, parent, target) = decoded.resolve_paths(&decoded.entries[0]);
        assert_eq!(full, "C:\\Documents\\Report 2026.pdf");
        assert_eq!(parent, "C:\\Documents");
        assert_eq!(target, full);
    }
}
