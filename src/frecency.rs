//! Persistent usage frecency and pinned favorites store (`%LOCALAPPDATA%\AltSearch\usage.txt`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub struct UsageStats {
    pub count: u32,
    pub last_unix_secs: u64,
}

#[derive(Debug, Clone)]
struct UsageStore {
    pinned: Vec<String>,
    pinned_set: HashSet<String>,
    counts: HashMap<String, UsageStats>,
    hot_basenames: HashSet<String>,
    has_virtual: bool,
    persist_to_disk: bool,
}

impl UsageStore {
    fn new(persist_to_disk: bool) -> Self {
        Self {
            pinned: Vec::new(),
            pinned_set: HashSet::new(),
            counts: HashMap::new(),
            hot_basenames: HashSet::new(),
            has_virtual: false,
            persist_to_disk,
        }
    }

    fn rebuild_hot_index(&mut self) {
        self.hot_basenames.clear();
        self.has_virtual = false;
        for key in self.pinned.iter().chain(self.counts.keys()) {
            Self::index_key(&mut self.hot_basenames, &mut self.has_virtual, key);
        }
    }

    fn index_key(hot: &mut HashSet<String>, has_virtual: &mut bool, key: &str) {
        if key.starts_with("ms-settings:") || !key.contains('\\') {
            *has_virtual = true;
        }
        let base = key.rsplit('\\').next().unwrap_or(key);
        if !base.is_empty() {
            hot.insert(base.to_string());
        }
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        for p in &self.pinned {
            out.push_str("PIN|");
            out.push_str(p);
            out.push('\n');
        }
        for (k, st) in &self.counts {
            out.push_str("USE|");
            out.push_str(&st.count.to_string());
            out.push('|');
            out.push_str(&st.last_unix_secs.to_string());
            out.push('|');
            out.push_str(k);
            out.push('\n');
        }
        out
    }

    fn parse_into(&mut self, text: &str) {
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(key) = line.strip_prefix("PIN|") {
                let k = key.to_lowercase();
                if !k.is_empty() && self.pinned_set.insert(k.clone()) {
                    self.pinned.push(k);
                }
            } else if let Some(rest) = line.strip_prefix("USE|") {
                let mut parts = rest.splitn(3, '|');
                if let (Some(c_str), Some(t_str), Some(key)) =
                    (parts.next(), parts.next(), parts.next())
                {
                    if let (Ok(count), Ok(last_unix_secs)) =
                        (c_str.parse::<u32>(), t_str.parse::<u64>())
                    {
                        let k = key.to_lowercase();
                        if !k.is_empty() && count > 0 {
                            self.counts.insert(
                                k,
                                UsageStats {
                                    count,
                                    last_unix_secs,
                                },
                            );
                        }
                    }
                }
            }
        }
        self.rebuild_hot_index();
    }

    fn save(&self) {
        if !self.persist_to_disk {
            return;
        }
        let Some(path) = usage_file_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("txt.tmp");
        if fs::write(&tmp, self.serialize()).is_ok() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&tmp, &path);
        }
    }
}

#[derive(Clone)]
pub struct SharedUsage {
    inner: Arc<RwLock<UsageStore>>,
}

impl SharedUsage {
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(RwLock::new(UsageStore::new(false))),
        }
    }

    pub fn load() -> Self {
        let mut store = UsageStore::new(true);
        if let Some(path) = usage_file_path() {
            if let Ok(content) = fs::read_to_string(path) {
                store.parse_into(&content);
            }
        }
        Self {
            inner: Arc::new(RwLock::new(store)),
        }
    }

    #[inline]
    pub fn key_for_item(full_path: &str, launch_target: &str, is_virtual: bool) -> String {
        if is_virtual {
            launch_target.to_lowercase()
        } else {
            full_path.to_lowercase()
        }
    }

    #[inline]
    pub fn might_match_name(&self, name_lower: &str, is_virtual: bool) -> bool {
        let guard = self.inner.read().unwrap();
        if is_virtual {
            return guard.has_virtual;
        }
        guard.hot_basenames.contains(name_lower)
    }

    pub fn is_pinned(&self, key: &str) -> bool {
        let guard = self.inner.read().unwrap();
        guard.pinned_set.contains(key)
    }

    pub fn pinned_keys(&self) -> Vec<String> {
        let guard = self.inner.read().unwrap();
        guard.pinned.clone()
    }

    pub fn bonus_for_key(&self, key: &str) -> i32 {
        let now = now_unix_secs();
        let guard = self.inner.read().unwrap();
        Self::compute_bonus(&guard, key, now)
    }

    fn compute_bonus(store: &UsageStore, key: &str, now_unix: u64) -> i32 {
        let mut bonus = if store.pinned_set.contains(key) {
            650
        } else {
            0
        };

        if let Some(st) = store.counts.get(key) {
            let age = now_unix.saturating_sub(st.last_unix_secs);
            let recency_mult = if age < 4 * 3600 {
                4.0f32
            } else if age < 24 * 3600 {
                3.0
            } else if age < 7 * 86400 {
                2.0
            } else if age < 30 * 86400 {
                1.2
            } else {
                0.7
            };
            let frecency = ((st.count as f32).ln_1p() * 140.0 * recency_mult).round() as i32;
            bonus += frecency.clamp(0, 520);
        }

        bonus
    }

    pub fn record_launch(&self, key: &str) {
        if key.is_empty() {
            return;
        }
        let k = key.to_lowercase();
        let now = now_unix_secs();
        let mut guard = self.inner.write().unwrap();
        let entry = guard.counts.entry(k.clone()).or_insert(UsageStats {
            count: 0,
            last_unix_secs: now,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_unix_secs = now;
        let UsageStore {
            ref mut hot_basenames,
            ref mut has_virtual,
            ..
        } = *guard;
        UsageStore::index_key(hot_basenames, has_virtual, &k);
        guard.save();
    }

    pub fn toggle_pin(&self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        let k = key.to_lowercase();
        let mut guard = self.inner.write().unwrap();
        let now_pinned = if guard.pinned_set.remove(&k) {
            guard.pinned.retain(|x| x != &k);
            guard.rebuild_hot_index();
            false
        } else {
            guard.pinned_set.insert(k.clone());
            guard.pinned.push(k.clone());
            let UsageStore {
                ref mut hot_basenames,
                ref mut has_virtual,
                ..
            } = *guard;
            UsageStore::index_key(hot_basenames, has_virtual, &k);
            true
        };
        guard.save();
        now_pinned
    }

    pub fn migrate_path(&self, old_path: &str, new_path: &str) {
        let old_k = old_path.to_lowercase();
        let new_k = new_path.to_lowercase();
        if old_k == new_k {
            return;
        }
        let mut guard = self.inner.write().unwrap();
        let mut changed = false;

        if guard.pinned_set.remove(&old_k) {
            guard.pinned_set.insert(new_k.clone());
            for item in &mut guard.pinned {
                if *item == old_k {
                    *item = new_k.clone();
                }
            }
            changed = true;
        }
        if let Some(st) = guard.counts.remove(&old_k) {
            guard.counts.insert(new_k, st);
            changed = true;
        }

        if changed {
            guard.rebuild_hot_index();
            guard.save();
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn usage_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let mut p = PathBuf::from(base);
    p.push("AltSearch");
    p.push("usage.txt");
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frecency_pin_migrate_and_roundtrip() {
        let usage = SharedUsage::empty();
        let chrome = SharedUsage::key_for_item(
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Google Chrome.lnk",
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Google Chrome.lnk",
            false,
        );
        let code = SharedUsage::key_for_item(
            "C:\\Users\\Test\\Desktop\\Report.pdf",
            "C:\\Users\\Test\\Desktop\\Report.pdf",
            false,
        );

        assert!(!usage.might_match_name("google chrome.lnk", false));
        usage.record_launch(&chrome);
        usage.record_launch(&chrome);
        usage.record_launch(&chrome);
        assert!(usage.might_match_name("google chrome.lnk", false));
        assert!(usage.bonus_for_key(&chrome) > usage.bonus_for_key(&code));

        assert!(usage.toggle_pin(&code));
        assert!(usage.is_pinned(&code));
        assert_eq!(usage.pinned_keys(), vec![code.clone()]);
        assert!(usage.bonus_for_key(&code) >= 650);

        let moved_report = "C:\\Users\\Test\\Desktop\\Final_Report.pdf";
        usage.migrate_path("C:\\Users\\Test\\Desktop\\Report.pdf", moved_report);
        assert!(!usage.is_pinned(&code));
        assert!(usage.is_pinned(&moved_report.to_lowercase()));

        // Serialize / parse roundtrip
        let serialized = usage.inner.read().unwrap().serialize();
        let mut parsed = UsageStore::new(false);
        parsed.parse_into(&serialized);
        assert!(parsed.pinned_set.contains(&moved_report.to_lowercase()));
        assert_eq!(parsed.counts.get(&chrome).map(|s| s.count), Some(3));

        assert!(!usage.toggle_pin(&moved_report.to_lowercase()));
        assert!(!usage.is_pinned(&moved_report.to_lowercase()));
    }
}
