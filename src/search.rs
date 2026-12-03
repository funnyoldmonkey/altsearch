//! Instant multi-threaded search engine with keystroke coalescing,
//! generation-token cancellation, smart ranking, and category grouping.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::c_void;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use memchr::memmem;
use rayon::prelude::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::calc::{CalcAnswer, SharedRates};
use crate::frecency::SharedUsage;
use crate::index::{ArenaIndex, SharedIndex};
use crate::model::{Category, CategoryGroup, Entry, EntryFlags, SearchHit, SearchResults};

pub const WM_APP_SEARCH_READY: u32 = 0x8000 + 103;

const MAX_HITS_PER_GROUP_MULTI: usize = 6;
const MAX_HITS_PER_GROUP_FEW: usize = 12;
const MAX_HITS_SINGLE_CATEGORY: usize = 250;

#[derive(Clone)]
struct SearchRequest {
    generation: u64,
    query: String,
    filter: Option<Category>,
    semantic: bool,
}

pub struct SearchEngine {
    shared_index: SharedIndex,
    usage: SharedUsage,
    rates: SharedRates,
    latest_gen: Arc<AtomicU64>,
    pending_req: Arc<(Mutex<Option<SearchRequest>>, Condvar)>,
    latest_results: Arc<Mutex<SearchResults>>,
    hwnd_raw: Arc<AtomicUsize>,
}

impl SearchEngine {
    pub fn new(shared_index: SharedIndex, usage: SharedUsage, rates: SharedRates) -> Self {
        let engine = Self {
            shared_index,
            usage,
            rates,
            latest_gen: Arc::new(AtomicU64::new(0)),
            pending_req: Arc::new((Mutex::new(None), Condvar::new())),
            latest_results: Arc::new(Mutex::new(SearchResults::empty(0))),
            hwnd_raw: Arc::new(AtomicUsize::new(0)),
        };
        engine.spawn_worker();
        engine
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd_raw.store(hwnd.0 as usize, Ordering::Release);
    }

    pub fn latest_results(&self) -> SearchResults {
        self.latest_results.lock().unwrap().clone()
    }

    /// Queues an instant search for the latest query & category filter.
    /// Any in-flight older search is immediately cancelled via `latest_gen`.
    pub fn request_search(&self, query: String, filter: Option<Category>, semantic: bool) -> u64 {
        let gen = self.latest_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let (lock, cvar) = &*self.pending_req;
        {
            let mut guard = lock.lock().unwrap();
            *guard = Some(SearchRequest {
                generation: gen,
                query,
                filter,
                semantic,
            });
        }
        cvar.notify_one();
        gen
    }

    fn spawn_worker(&self) {
        let shared = self.shared_index.clone();
        let usage = self.usage.clone();
        let rates = self.rates.clone();
        let latest_gen = self.latest_gen.clone();
        let pending_req = self.pending_req.clone();
        let latest_results = self.latest_results.clone();
        let hwnd_raw = self.hwnd_raw.clone();

        thread::Builder::new()
            .name("altsearch-searcher".into())
            .spawn(move || loop {
                let req = {
                    let (lock, cvar) = &*pending_req;
                    let mut guard = lock.lock().unwrap();
                    while guard.is_none() {
                        guard = cvar.wait(guard).unwrap();
                    }
                    guard.take().unwrap()
                };

                let raw = hwnd_raw.load(Ordering::Acquire);
                let hwnd_opt = if raw != 0 {
                    Some(HWND(raw as *mut c_void))
                } else {
                    None
                };

                let snap = shared.snapshot();
                if let Some(res) = execute_search(
                    &snap,
                    &req.query,
                    req.filter,
                    req.semantic,
                    &usage,
                    &rates,
                    hwnd_opt,
                    req.generation,
                    Some(&latest_gen),
                ) {
                    {
                        let mut out = latest_results.lock().unwrap();
                        *out = res;
                    }
                    let raw = hwnd_raw.load(Ordering::Acquire);
                    if raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                HWND(raw as *mut c_void),
                                WM_APP_SEARCH_READY,
                                WPARAM(req.generation as usize),
                                LPARAM(0),
                            );
                        }
                    }
                }
            })
            .expect("failed to spawn search worker thread");
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ScoredIdx {
    pub(crate) score: i32,
    pub(crate) entry_idx: usize,
}

impl Ord for ScoredIdx {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.entry_idx.cmp(&self.entry_idx))
    }
}

impl PartialOrd for ScoredIdx {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub(crate) struct ChunkAccum {
    pub(crate) counts: [usize; Category::COUNT],
    pub(crate) heaps: [BinaryHeap<Reverse<ScoredIdx>>; Category::COUNT],
    pub(crate) limit_per_cat: usize,
}

impl ChunkAccum {
    pub(crate) fn new(limit_per_cat: usize) -> Self {
        Self {
            counts: [0; Category::COUNT],
            heaps: std::array::from_fn(|_| BinaryHeap::with_capacity(limit_per_cat + 1)),
            limit_per_cat,
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, cat: Category, score: i32, entry_idx: usize, track_hits: bool) {
        let ci = cat as usize;
        self.counts[ci] += 1;
        if !track_hits || self.limit_per_cat == 0 {
            return;
        }
        let item = Reverse(ScoredIdx { score, entry_idx });
        let heap = &mut self.heaps[ci];
        if heap.len() < self.limit_per_cat {
            heap.push(item);
        } else if let Some(top) = heap.peek() {
            if item.0 > top.0 {
                heap.pop();
                heap.push(item);
            }
        }
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        for (ci, other_heap) in other.heaps.into_iter().enumerate() {
            self.counts[ci] += other.counts[ci];
            for item in other_heap.into_iter() {
                if self.heaps[ci].len() < self.limit_per_cat {
                    self.heaps[ci].push(item);
                } else if let Some(top) = self.heaps[ci].peek() {
                    if item.0 > top.0 {
                        self.heaps[ci].pop();
                        self.heaps[ci].push(item);
                    }
                }
            }
        }
        self
    }
}

/// Executes a search over `index`. Returns `None` if cancelled by a newer `latest_gen`.
#[allow(clippy::too_many_arguments)]
pub fn execute_search(
    index: &ArenaIndex,
    query: &str,
    filter: Option<Category>,
    semantic: bool,
    usage: &SharedUsage,
    rates: &SharedRates,
    hwnd_for_refresh: Option<HWND>,
    generation: u64,
    cancel_gen: Option<&AtomicU64>,
) -> Option<SearchResults> {
    let t0 = Instant::now();
    let trimmed = query.trim();

    if trimmed.is_empty() {
        return Some(build_quick_access_results(
            index,
            filter,
            usage,
            generation,
            t0.elapsed().as_micros() as u64,
        ));
    }

    let calc_ans = if filter.is_none() {
        crate::calc::evaluate(trimmed, rates, hwnd_for_refresh)
    } else {
        None
    };

    let q_lower = trimmed.to_lowercase().replace('/', "\\");
    let tokens: Vec<&str> = q_lower.split_whitespace().collect();
    if tokens.is_empty() {
        return Some(build_quick_access_results(
            index,
            filter,
            usage,
            generation,
            t0.elapsed().as_micros() as u64,
        ));
    }

    let path_mode = q_lower.contains('\\');
    if semantic && tokens.len() >= 2 && !path_mode {
        let mut sem_res = crate::semantic::execute_semantic_search(
            index,
            query,
            filter,
            usage,
            generation,
            cancel_gen,
        )?;
        if sem_res.total_matches > 0 || calc_ans.is_some() {
            sem_res.calc = calc_ans;
            return Some(sem_res);
        }
    }
    let single_token = if tokens.len() == 1 && !path_mode {
        Some(tokens[0])
    } else {
        None
    };

    let limit_per_cat = match filter {
        Some(_) => MAX_HITS_SINGLE_CATEGORY,
        None => MAX_HITS_PER_GROUP_FEW,
    };

    const CHUNK_SIZE: usize = 8192;
    let total_entries = index.entries.len();
    let num_chunks = (total_entries + CHUNK_SIZE - 1) / CHUNK_SIZE;

    let mut merged = (0..num_chunks)
        .into_par_iter()
        .map_init(
            || (String::with_capacity(160), single_token.map(|t| memmem::Finder::new(t.as_bytes()))),
            |(path_buf, finder), chunk_idx| {
                let mut acc = ChunkAccum::new(limit_per_cat);
                if let Some(gen_ref) = cancel_gen {
                    if gen_ref.load(Ordering::Relaxed) != generation {
                        return acc;
                    }
                }

                let start = chunk_idx * CHUNK_SIZE;
                let end = (start + CHUNK_SIZE).min(total_entries);

                for idx in start..end {
                    let entry = &index.entries[idx];
                    if entry.name_len == 0 {
                        continue;
                    }

                    let name_lower = index.entry_name_lower(entry);
                    let score = if let Some(ref fnd) = finder {
                        let Some(pos) = fnd.find(name_lower.as_bytes()) else {
                            continue;
                        };
                        score_single_token(index, entry, name_lower, tokens[0], pos, usage)
                    } else {
                        score_multi_or_path(
                            index,
                            entry,
                            name_lower,
                            &tokens,
                            path_mode,
                            path_buf,
                            usage,
                        )
                    };

                    if let Some(sc) = score {
                        let track = filter.map_or(true, |f| f == entry.category);
                        acc.push(entry.category, sc, idx, track);
                    }
                }
                acc
            },
        )
        .reduce(|| ChunkAccum::new(limit_per_cat), |a, b| a.merge(b));

    if let Some(gen_ref) = cancel_gen {
        if gen_ref.load(Ordering::Relaxed) != generation {
            return None;
        }
    }

    let total_literal: usize = merged.counts.iter().sum();
    if semantic && tokens.len() == 1 && !path_mode && total_literal == 0 {
        let mut sem_res = crate::semantic::execute_semantic_search(
            index,
            query,
            filter,
            usage,
            generation,
            cancel_gen,
        )?;
        if sem_res.total_matches > 0 || calc_ans.is_some() {
            sem_res.calc = calc_ans;
            return Some(sem_res);
        }
    }

    // Typo-tolerant fuzzy fallback when exact literal/semantic matches are sparse or zero.
    if !path_mode && calc_ans.is_none() {
        let should_fuzzy = if tokens.len() == 1 {
            tokens[0].len() >= 3 && total_literal < 3
        } else {
            total_literal == 0 && tokens.iter().any(|t| t.len() >= 3)
        };
        if should_fuzzy {
            let mut skip_ids = HashSet::new();
            for heap in &merged.heaps {
                for item in heap.iter() {
                    skip_ids.insert(item.0.entry_idx);
                }
            }
            let fuzzy_acc = execute_fuzzy_search(
                index,
                &tokens,
                filter,
                usage,
                generation,
                cancel_gen,
                &skip_ids,
            )?;
            merged = merged.merge(fuzzy_acc);
        }
    }

    Some(finalize_scored_results(
        index,
        merged,
        query,
        filter,
        &tokens,
        usage,
        calc_ans,
        generation,
        t0.elapsed().as_micros() as u64,
    ))
}

pub(crate) fn limit_per_category_for(filter: Option<Category>) -> usize {
    match filter {
        Some(_) => MAX_HITS_SINGLE_CATEGORY,
        None => MAX_HITS_PER_GROUP_FEW,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_scored_results(
    index: &ArenaIndex,
    merged: ChunkAccum,
    query: &str,
    filter: Option<Category>,
    highlight_tokens: &[&str],
    usage: &SharedUsage,
    calc: Option<CalcAnswer>,
    generation: u64,
    elapsed_us: u64,
) -> SearchResults {
    let total_matches: usize = merged.counts.iter().sum();

    if let Some(cat) = filter {
        let mut items: Vec<ScoredIdx> = merged.heaps[cat as usize]
            .iter()
            .map(|r| r.0)
            .collect();
        items.sort_by(|a, b| b.cmp(a));
        let flat_hits = items
            .into_iter()
            .map(|s| build_hit(index, s.entry_idx, s.score, highlight_tokens, usage))
            .collect();

        return SearchResults {
            generation,
            query: query.to_string(),
            filter,
            elapsed_us,
            total_matches,
            category_counts: merged.counts,
            calc,
            pinned_hits: Vec::new(),
            groups: Vec::new(),
            flat_hits,
        };
    }

    let non_empty_cats = merged.counts.iter().filter(|&&c| c > 0).count();
    let per_group_cap = if non_empty_cats <= 2 {
        MAX_HITS_PER_GROUP_FEW
    } else {
        MAX_HITS_PER_GROUP_MULTI
    };

    let mut groups = Vec::with_capacity(non_empty_cats);
    for cat in Category::ALL {
        let ci = cat as usize;
        let count = merged.counts[ci];
        if count == 0 {
            continue;
        }
        let mut items: Vec<ScoredIdx> = merged.heaps[ci].iter().map(|r| r.0).collect();
        items.sort_by(|a, b| b.cmp(a));
        items.truncate(per_group_cap);
        let hits = items
            .into_iter()
            .map(|s| build_hit(index, s.entry_idx, s.score, highlight_tokens, usage))
            .collect();
        groups.push(CategoryGroup {
            category: cat,
            total_matches: count,
            hits,
        });
    }

    // Order groups by highest match quality while respecting natural category priority on ties.
    groups.sort_by(|a, b| {
        let a_top = a.hits.first().map_or(i32::MIN, |h| h.score)
            - a.category.display_priority() * 18;
        let b_top = b.hits.first().map_or(i32::MIN, |h| h.score)
            - b.category.display_priority() * 18;
        b_top
            .cmp(&a_top)
            .then_with(|| a.category.display_priority().cmp(&b.category.display_priority()))
    });

    SearchResults {
        generation,
        query: query.to_string(),
        filter: None,
        elapsed_us,
        total_matches,
        category_counts: merged.counts,
        calc,
        pinned_hits: Vec::new(),
        groups,
        flat_hits: Vec::new(),
    }
}

/// Instant "Quick Access" results shown when the search box is empty.
fn build_quick_access_results(
    index: &ArenaIndex,
    filter: Option<Category>,
    usage: &SharedUsage,
    generation: u64,
    elapsed_us: u64,
) -> SearchResults {
    let pinned_keys = if filter.is_none() {
        usage.pinned_keys()
    } else {
        Vec::new()
    };
    let mut pinned_pos: HashMap<&str, usize> = HashMap::with_capacity(pinned_keys.len());
    for (i, k) in pinned_keys.iter().enumerate() {
        pinned_pos.insert(k.as_str(), i);
    }

    let mut counts = [0usize; Category::COUNT];
    let mut pinned_found: Vec<(usize, usize, SearchHit)> = Vec::new();
    let mut pinned_entry_ids: HashSet<usize> = HashSet::new();

    let mut frecency_apps: Vec<(i32, usize)> = Vec::new();
    let mut frecency_folders: Vec<(i32, usize)> = Vec::new();
    let mut fallback_apps: Vec<usize> = Vec::new();
    let mut fallback_settings: Vec<usize> = Vec::new();
    let mut fallback_folders: Vec<usize> = Vec::new();
    let mut other_hits: Vec<SearchHit> = Vec::new();

    for (idx, entry) in index.entries.iter().enumerate() {
        if entry.name_len == 0 {
            continue;
        }
        if let Some(f) = filter {
            if entry.category != f {
                continue;
            }
            if entry.flags.has(EntryFlags::IS_HIDDEN) || entry.flags.has(EntryFlags::IS_SYSTEM) {
                continue;
            }
            if other_hits.len() < 40
                && (entry.flags.has(EntryFlags::IS_USER_SPACE)
                    || entry.flags.has(EntryFlags::IS_START_MENU)
                    || entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING))
            {
                counts[entry.category as usize] += 1;
                let mut h = build_hit(index, idx, 400, &[], usage);
                h.score += entry_frecency_bonus(index, entry, usage);
                other_hits.push(h);
            } else if other_hits.len() >= 40 {
                break;
            }
            continue;
        }

        let is_virtual = entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
        let nl = index.entry_name_lower(entry);
        let is_hot = usage.might_match_name(nl, is_virtual);
        let mut is_pinned_item = false;

        if is_hot {
            let (full, _, target) = index.resolve_paths(entry);
            let key = SharedUsage::key_for_item(&full, &target, is_virtual);
            if let Some(&pos) = pinned_pos.get(key.as_str()) {
                let mut hit = build_hit(index, idx, 1200, &[], usage);
                hit.is_pinned = true;
                pinned_found.push((pos, idx, hit));
                pinned_entry_ids.insert(idx);
                is_pinned_item = true;
            } else if !entry.flags.has(EntryFlags::IS_HIDDEN)
                && !entry.flags.has(EntryFlags::IS_SYSTEM)
            {
                let bonus = usage.bonus_for_key(&key);
                if bonus > 0 {
                    if entry.category == Category::Apps {
                        let base = if entry.flags.has(EntryFlags::IS_START_MENU) {
                            520
                        } else {
                            480
                        };
                        frecency_apps.push((base + bonus, idx));
                    } else if entry.category == Category::Folders {
                        frecency_folders.push((450 + bonus, idx));
                    }
                }
            }
        }

        if is_pinned_item
            || entry.flags.has(EntryFlags::IS_HIDDEN)
            || entry.flags.has(EntryFlags::IS_SYSTEM)
        {
            continue;
        }

        if entry.category == Category::Apps {
            if is_virtual {
                if fallback_settings.len() < 2 {
                    fallback_settings.push(idx);
                }
            } else if entry.flags.has(EntryFlags::IS_START_MENU)
                && fallback_apps.len() < 6
                && !nl.contains("uninstall")
                && !nl.contains("readme")
            {
                fallback_apps.push(idx);
            }
        } else if entry.category == Category::Folders
            && fallback_folders.len() < 6
            && (entry.flags.has(EntryFlags::IS_USER_SPACE)
                || (entry.parent_dir != u32::MAX
                    && index.dirs[entry.parent_dir as usize].parent == u32::MAX))
        {
            fallback_folders.push(idx);
        }
    }

    if let Some(cat) = filter {
        if other_hits.is_empty() {
            for (idx, entry) in index.entries.iter().enumerate() {
                if entry.name_len > 0 && entry.category == cat {
                    counts[cat as usize] += 1;
                    other_hits.push(build_hit(index, idx, 300, &[], usage));
                    if other_hits.len() >= 40 {
                        break;
                    }
                }
            }
        } else {
            other_hits.sort_by(|a, b| b.score.cmp(&a.score));
        }
        return SearchResults {
            generation,
            query: String::new(),
            filter,
            elapsed_us,
            total_matches: index.category_totals[cat as usize],
            category_counts: index.category_totals,
            calc: None,
            pinned_hits: Vec::new(),
            groups: Vec::new(),
            flat_hits: other_hits,
        };
    }

    pinned_found.sort_by_key(|(pos, _, _)| *pos);
    let pinned_hits: Vec<SearchHit> = pinned_found.into_iter().map(|(_, _, h)| h).collect();

    frecency_apps.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen_apps: HashSet<usize> = pinned_entry_ids.clone();
    let mut apps_hits = Vec::new();
    for (sc, idx) in frecency_apps {
        if apps_hits.len() >= 6 {
            break;
        }
        if seen_apps.insert(idx) {
            apps_hits.push(build_hit(index, idx, sc, &[], usage));
        }
    }
    for idx in fallback_apps {
        if apps_hits.len() >= 6 {
            break;
        }
        if seen_apps.insert(idx) {
            apps_hits.push(build_hit(index, idx, 520, &[], usage));
        }
    }
    for idx in fallback_settings {
        if apps_hits.len() >= 8 {
            break;
        }
        if seen_apps.insert(idx) {
            apps_hits.push(build_hit(index, idx, 460, &[], usage));
        }
    }

    frecency_folders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen_folders: HashSet<usize> = pinned_entry_ids;
    let mut folder_hits = Vec::new();
    for (sc, idx) in frecency_folders {
        if folder_hits.len() >= 6 {
            break;
        }
        if seen_folders.insert(idx) {
            folder_hits.push(build_hit(index, idx, sc, &[], usage));
        }
    }
    for idx in fallback_folders {
        if folder_hits.len() >= 6 {
            break;
        }
        if seen_folders.insert(idx) {
            folder_hits.push(build_hit(index, idx, 450, &[], usage));
        }
    }

    let mut groups = Vec::new();
    if !apps_hits.is_empty() {
        groups.push(CategoryGroup {
            category: Category::Apps,
            total_matches: index.category_totals[Category::Apps as usize],
            hits: apps_hits,
        });
    }
    if !folder_hits.is_empty() {
        groups.push(CategoryGroup {
            category: Category::Folders,
            total_matches: index.category_totals[Category::Folders as usize],
            hits: folder_hits,
        });
    }

    SearchResults {
        generation,
        query: String::new(),
        filter: None,
        elapsed_us,
        total_matches: index.item_count(),
        category_counts: index.category_totals,
        calc: None,
        pinned_hits,
        groups,
        flat_hits: Vec::new(),
    }
}

#[inline]
pub(crate) fn entry_frecency_bonus(
    index: &ArenaIndex,
    entry: &Entry,
    usage: &SharedUsage,
) -> i32 {
    let is_virtual = entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
    let nl = index.entry_name_lower(entry);
    if !usage.might_match_name(nl, is_virtual) {
        return 0;
    }
    let (full, _, target) = index.resolve_paths(entry);
    let key = SharedUsage::key_for_item(&full, &target, is_virtual);
    usage.bonus_for_key(&key)
}

#[inline]
fn score_single_token(
    index: &ArenaIndex,
    entry: &Entry,
    name_lower: &str,
    token: &str,
    pos: usize,
    usage: &SharedUsage,
) -> Option<i32> {
    let mut score = if name_lower == token {
        1050
    } else if pos == 0 {
        700
    } else if is_word_boundary(name_lower.as_bytes(), pos) {
        460
    } else {
        240
    };

    score += 64 - (name_lower.len().min(64) as i32);
    score += location_and_category_bias(entry);
    score += entry_frecency_bonus(index, entry, usage);
    Some(score)
}

fn score_multi_or_path(
    index: &ArenaIndex,
    entry: &Entry,
    name_lower: &str,
    tokens: &[&str],
    path_mode: bool,
    path_buf: &mut String,
    usage: &SharedUsage,
) -> Option<i32> {
    // Fast path: check if all tokens exist in filename itself (unless explicit path slash given)
    if !path_mode {
        let mut all_in_name = true;
        let mut first_pos = usize::MAX;
        for &tok in tokens {
            if let Some(p) = name_lower.find(tok) {
                if p < first_pos {
                    first_pos = p;
                }
            } else {
                all_in_name = false;
                break;
            }
        }
        if all_in_name {
            let mut score = if first_pos == 0 { 660 } else { 360 };
            score += 64 - (name_lower.len().min(64) as i32);
            score += location_and_category_bias(entry);
            score += entry_frecency_bonus(index, entry, usage);
            return Some(score);
        }
    }

    // Check if the last token (or any token) matches the filename; only reconstruct path if plausible.
    let last_tok = tokens[tokens.len() - 1];
    let has_last_in_name = !last_tok.contains('\\') && name_lower.contains(last_tok);
    if !path_mode && !has_last_in_name {
        // Also allow matching if first token is in filename and rest are in parent path
        if !name_lower.contains(tokens[0]) {
            return None;
        }
    }

    index.reconstruct_dir_path(entry.parent_dir, path_buf);
    if !path_buf.ends_with('\\') && !path_buf.is_empty() {
        path_buf.push('\\');
    }
    path_buf.push_str(name_lower);
    let full_lower = path_buf.to_lowercase();

    for &tok in tokens {
        if !full_lower.contains(tok) {
            return None;
        }
    }

    let mut score = if has_last_in_name { 320 } else { 150 };
    score += 48 - (name_lower.len().min(48) as i32);
    score += location_and_category_bias(entry);
    score += entry_frecency_bonus(index, entry, usage);
    Some(score)
}

#[inline]
fn is_word_boundary(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    matches!(bytes[pos - 1], b' ' | b'_' | b'-' | b'.' | b'\\' | b'/')
}

#[inline]
fn location_and_category_bias(entry: &Entry) -> i32 {
    let mut bonus = 0i32;
    if entry.flags.has(EntryFlags::IS_START_MENU) {
        bonus += 220;
    }
    if entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING) {
        bonus += 160;
    }
    if entry.flags.has(EntryFlags::IS_USER_SPACE) {
        bonus += 130;
    }
    match entry.category {
        Category::Apps => bonus += 110,
        Category::Folders => bonus += 90,
        Category::Documents => bonus += 40,
        Category::Code => bonus += 30,
        _ => {}
    }
    if entry.flags.has(EntryFlags::IS_HIDDEN) {
        bonus -= 110;
    }
    if entry.flags.has(EntryFlags::IS_SYSTEM) {
        bonus -= 130;
    }
    if entry.flags.has(EntryFlags::IS_NOISY_PATH) {
        bonus -= 180;
    }
    bonus
}

fn display_name_for_entry(raw_name: &str, is_dir: bool) -> String {
    if !is_dir {
        let lower = raw_name.to_lowercase();
        for ext in [".lnk", ".url", ".appref-ms"] {
            if lower.ends_with(ext) && raw_name.len() > ext.len() {
                return raw_name[..raw_name.len() - ext.len()].to_string();
            }
        }
    }
    raw_name.to_string()
}

fn build_hit(
    index: &ArenaIndex,
    entry_idx: usize,
    score: i32,
    tokens: &[&str],
    usage: &SharedUsage,
) -> SearchHit {
    let entry = &index.entries[entry_idx];
    let raw_name = index.entry_name(entry);
    let is_dir = entry.flags.has(EntryFlags::IS_DIR);
    let is_virtual = entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
    let name = display_name_for_entry(raw_name, is_dir);
    let (full_path, parent_path, launch_target) = index.resolve_paths(entry);
    let match_ranges = compute_match_ranges(&name, is_dir, tokens);
    let key = SharedUsage::key_for_item(&full_path, &launch_target, is_virtual);
    let is_pinned = usage.is_pinned(&key);

    SearchHit {
        entry_idx,
        name,
        full_path,
        parent_path,
        launch_target,
        category: entry.category,
        flags: entry.flags,
        score,
        is_pinned,
        match_ranges,
    }
}

#[inline]
fn fuzzy_max_dist(len: usize) -> u8 {
    match len {
        0..=2 => 0,
        3..=4 => 1,
        5..=9 => 2,
        _ => 3,
    }
}

#[inline]
fn ascii_char_mask(bytes: &[u8]) -> u32 {
    let mut mask = 0u32;
    for &b in bytes {
        if b.is_ascii_lowercase() {
            mask |= 1u32 << (b - b'a');
        } else if b.is_ascii_digit() {
            mask |= 1u32 << (26 + ((b - b'0') % 6));
        }
    }
    mask
}

/// Stack-allocated bounded Optimal String Alignment (Damerau-Levenshtein) distance.
/// Handles substitutions, insertions, deletions, and adjacent transpositions.
fn damerau_levenshtein_bounded(a: &[u8], b: &[u8], max_dist: u8) -> Option<u8> {
    let alen = a.len();
    let blen = b.len();
    if alen.abs_diff(blen) > max_dist as usize || alen >= 63 || blen >= 63 {
        return None;
    }
    if alen == 0 {
        return (blen <= max_dist as usize).then_some(blen as u8);
    }
    if blen == 0 {
        return (alen <= max_dist as usize).then_some(alen as u8);
    }

    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];

    for j in 0..=blen {
        prev1[j] = j as u8;
    }

    for i in 1..=alen {
        curr[0] = i as u8;
        let mut row_min = curr[0];
        let ai = a[i - 1];
        for j in 1..=blen {
            let bj = b[j - 1];
            let cost = u8::from(ai != bj);
            let mut best = (prev1[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if i >= 2 && j >= 2 && ai == b[j - 2] && a[i - 2] == bj {
                best = best.min(prev2[j - 2] + 1);
            }
            curr[j] = best;
            if best < row_min {
                row_min = best;
            }
        }
        if row_min > max_dist {
            return None;
        }
        prev2[..=blen].copy_from_slice(&prev1[..=blen]);
        prev1[..=blen].copy_from_slice(&curr[..=blen]);
    }

    let res = prev1[blen];
    (res <= max_dist).then_some(res)
}

#[inline]
fn strip_extension_for_fuzzy(name_lower: &str, is_dir: bool) -> &str {
    if !is_dir {
        if let Some(dot) = name_lower.rfind('.') {
            let ext_len = name_lower.len() - dot - 1;
            if dot > 0 && (1..=10).contains(&ext_len) {
                return &name_lower[..dot];
            }
        }
    }
    name_lower
}

/// Fuzzy-matches a single lowercase token against a filename/stem.
/// Returns `(dist, same_first_char, at_start_of_name, highlight_range_in_name_lower)`.
fn fuzzy_match_token_in_name(
    name_lower: &str,
    is_dir: bool,
    token: &str,
    q_mask: u32,
    max_dist: u8,
) -> Option<(u8, bool, bool, Range<usize>)> {
    if token.len() < 3 || !token.is_ascii() {
        let pos = name_lower.find(token)?;
        return Some((0, true, pos == 0, pos..pos + token.len()));
    }

    let q_bytes = token.as_bytes();
    let name_bytes = name_lower.as_bytes();
    let name_mask = ascii_char_mask(name_bytes);
    if (q_mask & !name_mask).count_ones() > max_dist as u32 {
        return None;
    }

    let stem = strip_extension_for_fuzzy(name_lower, is_dir);
    if let Some(pos) = stem.find(token) {
        return Some((0, true, pos == 0, pos..pos + token.len()));
    }
    if stem.len() != name_lower.len() {
        if let Some(pos) = name_lower.find(token) {
            return Some((0, true, pos == 0, pos..pos + token.len()));
        }
    }

    let stem_bytes = stem.as_bytes();
    let mut best: Option<(u8, bool, bool, Range<usize>)> = None;

    let mut idx = 0usize;
    let mut word_count = 0usize;
    while idx < stem_bytes.len() {
        while idx < stem_bytes.len() && !stem_bytes[idx].is_ascii_alphanumeric() {
            idx += 1;
        }
        if idx >= stem_bytes.len() {
            break;
        }
        let w_start = idx;
        while idx < stem_bytes.len() && stem_bytes[idx].is_ascii_alphanumeric() {
            idx += 1;
        }
        let w_end = idx;
        let word = &stem_bytes[w_start..w_end];
        word_count += 1;
        if word.len() < 2 {
            continue;
        }

        let same_first = word[0] == q_bytes[0];
        let at_start = w_start == 0;

        if let Some(d) = damerau_levenshtein_bounded(q_bytes, word, max_dist) {
            update_best_fuzzy(&mut best, (d, same_first, at_start, w_start..w_end));
        }

        if q_bytes.len() >= 4 && word.len() > q_bytes.len() + max_dist as usize {
            let pref_max = max_dist.min(1);
            for pref_len in [q_bytes.len(), q_bytes.len() + 1] {
                if pref_len <= word.len() {
                    if let Some(d) = damerau_levenshtein_bounded(q_bytes, &word[..pref_len], pref_max)
                    {
                        update_best_fuzzy(
                            &mut best,
                            (d, same_first, at_start, w_start..w_start + pref_len),
                        );
                    }
                }
            }
        }
    }

    // Also match queries typed without spaces/separators (e.g. "googlechrome" or "altserch").
    if word_count >= 2 && best.as_ref().map_or(true, |b| b.0 > 0) && stem_bytes.len() < 64 {
        let mut compact = [0u8; 64];
        let mut clen = 0usize;
        let mut first_span_start = usize::MAX;
        let mut last_span_end = 0usize;
        for (i, &b) in stem_bytes.iter().enumerate() {
            if b.is_ascii_alphanumeric() {
                if first_span_start == usize::MAX {
                    first_span_start = i;
                }
                last_span_end = i + 1;
                if clen < compact.len() {
                    compact[clen] = b;
                    clen += 1;
                }
            }
        }
        if clen >= 3 && clen.abs_diff(q_bytes.len()) <= max_dist as usize {
            if let Some(d) = damerau_levenshtein_bounded(q_bytes, &compact[..clen], max_dist) {
                let same_first = compact[0] == q_bytes[0];
                update_best_fuzzy(
                    &mut best,
                    (
                        d,
                        same_first,
                        first_span_start == 0,
                        first_span_start..last_span_end,
                    ),
                );
            }
        }
    }

    best
}

#[inline]
fn update_best_fuzzy(
    best: &mut Option<(u8, bool, bool, Range<usize>)>,
    cand: (u8, bool, bool, Range<usize>),
) {
    let replace = match best {
        None => true,
        Some(prev) => {
            (cand.0 < prev.0)
                || (cand.0 == prev.0 && (cand.1 > prev.1 || (cand.1 == prev.1 && cand.2 > prev.2)))
        }
    };
    if replace {
        *best = Some(cand);
    }
}

#[inline]
fn fuzzy_distance_base_score(dist: u8, same_first: bool, at_start: bool) -> i32 {
    let base = match dist {
        0 => 420,
        1 => 260,
        2 => 110,
        _ => 20,
    };
    base + if same_first { 70 } else { 0 } + if at_start { 50 } else { 0 }
}

fn execute_fuzzy_search(
    index: &ArenaIndex,
    tokens: &[&str],
    filter: Option<Category>,
    usage: &SharedUsage,
    generation: u64,
    cancel_gen: Option<&AtomicU64>,
    skip_indices: &HashSet<usize>,
) -> Option<ChunkAccum> {
    let token_specs: Vec<(&str, u32, u8)> = tokens
        .iter()
        .map(|&t| (t, ascii_char_mask(t.as_bytes()), fuzzy_max_dist(t.len())))
        .collect();
    let limit_per_cat = limit_per_category_for(filter);
    const CHUNK_SIZE: usize = 8192;
    let total_entries = index.entries.len();
    let num_chunks = (total_entries + CHUNK_SIZE - 1) / CHUNK_SIZE;

    let merged = (0..num_chunks)
        .into_par_iter()
        .map(|chunk_idx| {
            let mut acc = ChunkAccum::new(limit_per_cat);
            if let Some(gen_ref) = cancel_gen {
                if gen_ref.load(Ordering::Relaxed) != generation {
                    return acc;
                }
            }

            let start = chunk_idx * CHUNK_SIZE;
            let end = (start + CHUNK_SIZE).min(total_entries);

            for idx in start..end {
                if !skip_indices.is_empty() && skip_indices.contains(&idx) {
                    continue;
                }
                let entry = &index.entries[idx];
                if entry.name_len == 0 {
                    continue;
                }

                let name_lower = index.entry_name_lower(entry);
                let is_dir = entry.flags.has(EntryFlags::IS_DIR);

                let mut total_tok_score = 0i32;
                let mut matched_all = true;
                for &(tok, q_mask, max_dist) in &token_specs {
                    let Some((dist, same_first, at_start, _)) =
                        fuzzy_match_token_in_name(name_lower, is_dir, tok, q_mask, max_dist)
                    else {
                        matched_all = false;
                        break;
                    };
                    total_tok_score += fuzzy_distance_base_score(dist, same_first, at_start);
                }

                if !matched_all {
                    continue;
                }

                let avg_tok_score = total_tok_score / (token_specs.len() as i32);
                let score = avg_tok_score
                    + (32 - (name_lower.len().min(32) as i32))
                    + location_and_category_bias(entry)
                    + entry_frecency_bonus(index, entry, usage);

                let track = filter.map_or(true, |f| f == entry.category);
                acc.push(entry.category, score, idx, track);
            }
            acc
        })
        .reduce(|| ChunkAccum::new(limit_per_cat), |a, b| a.merge(b));

    if let Some(gen_ref) = cancel_gen {
        if gen_ref.load(Ordering::Relaxed) != generation {
            return None;
        }
    }

    Some(merged)
}

/// Computes non-overlapping character-safe UTF-8 byte ranges in `name` for UI highlight.
fn compute_match_ranges(name: &str, is_dir: bool, tokens: &[&str]) -> Vec<Range<usize>> {
    if tokens.is_empty() || name.is_empty() {
        return Vec::new();
    }
    let lower = name.to_lowercase();
    // Only apply direct byte-offset mapping when lowercasing preserved UTF-8 length,
    // otherwise safely skip highlight ranges to avoid slicing mid-codepoint.
    if lower.len() != name.len() {
        return Vec::new();
    }

    let mut ranges: Vec<Range<usize>> = Vec::new();
    for &tok in tokens {
        if tok.is_empty() || tok.contains('\\') {
            continue;
        }
        if let Some(pos) = lower.find(tok) {
            let end = pos + tok.len();
            if name.is_char_boundary(pos) && name.is_char_boundary(end) {
                ranges.push(pos..end);
            }
        } else if tok.len() >= 3 && tok.is_ascii() && name.is_ascii() {
            if let Some((_, _, _, r)) = fuzzy_match_token_in_name(
                &lower,
                is_dir,
                tok,
                ascii_char_mask(tok.as_bytes()),
                fuzzy_max_dist(tok.len()),
            ) {
                if name.is_char_boundary(r.start) && name.is_char_boundary(r.end) {
                    ranges.push(r);
                }
            }
        }
    }
    ranges.sort_by_key(|r| r.start);
    // Merge overlapping ranges
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        if let Some(last) = merged.last_mut() {
            if r.start <= last.end {
                last.end = last.end.max(r.end);
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_ranking_and_200k_speed() {
        let mut idx = ArenaIndex::with_capacity(1024, 200_100);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let docs = idx.add_dir(
            c,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let proj = idx.add_dir(c, "Projects", EntryFlags(EntryFlags::IS_DIR));
        idx.add_entry(
            proj,
            "AltSearch",
            Category::Folders,
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            docs,
            "AltSearch_Notes.md",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            c,
            "AltSearch.exe",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );

        for i in 0..200_000 {
            let name = format!("sample_item_{}.txt", i);
            idx.add_entry(c, &name, Category::Documents, EntryFlags(EntryFlags::NONE), None);
        }

        let usage = SharedUsage::empty();
        let rates = SharedRates::new(false);

        let res = execute_search(&idx, "altsearch", None, false, &usage, &rates, None, 1, None).unwrap();
        assert_eq!(res.total_matches, 3);
        assert!(res.groups.len() == 3);
        // Should execute 200k search well under 50 ms even in debug/test mode
        assert!(res.elapsed_us < 100_000);

        let path_res = execute_search(&idx, "projects\\altsearch", None, false, &usage, &rates, None, 2, None).unwrap();
        assert_eq!(path_res.total_matches, 1);
        assert_eq!(path_res.groups[0].hits[0].full_path, "C:\\Projects\\AltSearch");

        assert_eq!(display_name_for_entry("Google Chrome.lnk", false), "Google Chrome");
        assert_eq!(display_name_for_entry("MyApp.URL", false), "MyApp");
        assert_eq!(display_name_for_entry("Folder.lnk", true), "Folder.lnk");
    }

    #[test]
    fn default_semantic_guards_single_word_and_handles_descriptions() {
        let mut idx = ArenaIndex::with_capacity(16, 16);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let start = idx.add_dir(
            c,
            "Programs",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_START_MENU),
        );
        let proj = idx.add_dir(
            c,
            "Projects",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let my_bot = idx.add_dir(
            proj,
            "my_bot",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );

        idx.add_entry(
            start,
            "AltSearch.exe",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );
        idx.add_entry(
            start,
            "Google Chrome.lnk",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );
        idx.add_entry(
            my_bot,
            "app.py",
            Category::Code,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );

        let usage = SharedUsage::empty();
        let rates = SharedRates::new(false);

        // Single-letter/short typing stays instant literal ("a" matches AltSearch, "go" matches Google Chrome)
        let a_res = execute_search(&idx, "a", None, true, &usage, &rates, None, 1, None).unwrap();
        assert!(a_res.total_matches >= 1);

        let go_res = execute_search(&idx, "go", None, true, &usage, &rates, None, 2, None).unwrap();
        assert_eq!(go_res.groups[0].hits[0].name, "Google Chrome");

        // Standalone semantic concept falls back cleanly when literal match is 0
        let browser_res = execute_search(&idx, "browser", None, true, &usage, &rates, None, 3, None).unwrap();
        assert_eq!(browser_res.groups[0].hits[0].name, "Google Chrome");

        // Natural-language description runs Semantic directly
        let desc_res = execute_search(
            &idx,
            "A python app inside the projects folder.",
            None,
            true,
            &usage,
            &rates,
            None,
            4,
            None,
        )
        .unwrap();
        assert_eq!(desc_res.groups[0].hits[0].full_path, "C:\\Projects\\my_bot\\app.py");

        // Inline calculator + conversion integration
        let calc_res = execute_search(&idx, "2500 * 0.1", None, true, &usage, &rates, None, 5, None).unwrap();
        assert_eq!(calc_res.calc.as_ref().unwrap().copy_value, "250");
    }

    #[test]
    fn frecency_and_pins_float_preferred_items_to_top() {
        let mut idx = ArenaIndex::with_capacity(8, 8);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let start = idx.add_dir(
            c,
            "Programs",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_START_MENU),
        );
        let docs = idx.add_dir(
            c,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        idx.add_entry(start, "AppAlpha.lnk", Category::Apps, EntryFlags(EntryFlags::IS_START_MENU), None);
        idx.add_entry(start, "AppZeta.lnk", Category::Apps, EntryFlags(EntryFlags::IS_START_MENU), None);
        idx.add_entry(docs, "Notes.txt", Category::Documents, EntryFlags(EntryFlags::IS_USER_SPACE), None);

        let usage = SharedUsage::empty();
        let rates = SharedRates::new(false);
        let zeta_key = "c:\\programs\\appzeta.lnk";
        let notes_key = "c:\\documents\\notes.txt";
        usage.record_launch(zeta_key);
        usage.record_launch(zeta_key);
        usage.toggle_pin(notes_key);

        let qa = execute_search(&idx, "", None, true, &usage, &rates, None, 1, None).unwrap();
        assert_eq!(qa.pinned_hits.len(), 1);
        assert_eq!(qa.pinned_hits[0].name, "Notes.txt");
        assert!(qa.pinned_hits[0].is_pinned);
        assert_eq!(qa.groups[0].hits[0].name, "AppZeta");

        let q = execute_search(&idx, "app", None, true, &usage, &rates, None, 2, None).unwrap();
        assert_eq!(q.groups[0].hits[0].name, "AppZeta");
    }

    #[test]
    fn fuzzy_typo_tolerance_and_speed() {
        let mut idx = ArenaIndex::with_capacity(64, 200_100);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let start = idx.add_dir(
            c,
            "Programs",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_START_MENU),
        );
        let docs = idx.add_dir(
            c,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let proj = idx.add_dir(
            c,
            "Projects",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );

        idx.add_entry(
            start,
            "Google Chrome.lnk",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );
        idx.add_entry(
            start,
            "Notepad++.lnk",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );
        idx.add_entry(
            start,
            "AltSearch.exe",
            Category::Apps,
            EntryFlags(EntryFlags::IS_START_MENU),
            None,
        );
        idx.add_entry(
            proj,
            "python_tool.py",
            Category::Code,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            c,
            "Documents",
            Category::Folders,
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            docs,
            "documentation_guide.md",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );

        for i in 0..200_000 {
            let name = format!("filler_item_{}.txt", i);
            idx.add_entry(c, &name, Category::Documents, EntryFlags(EntryFlags::NONE), None);
        }

        let usage = SharedUsage::empty();
        let rates = SharedRates::new(false);

        let chrome = execute_search(&idx, "chorme", None, true, &usage, &rates, None, 1, None).unwrap();
        assert_eq!(chrome.groups[0].hits[0].name, "Google Chrome");
        assert!(!chrome.groups[0].hits[0].match_ranges.is_empty());
        let r = &chrome.groups[0].hits[0].match_ranges[0];
        assert_eq!(&chrome.groups[0].hits[0].name[r.clone()], "Chrome");
        assert!(chrome.elapsed_us < 200_000);

        let notepad = execute_search(&idx, "notpad", None, true, &usage, &rates, None, 2, None).unwrap();
        assert_eq!(notepad.groups[0].hits[0].name, "Notepad++");

        let alt = execute_search(&idx, "altserch", None, true, &usage, &rates, None, 3, None).unwrap();
        assert_eq!(alt.groups[0].hits[0].name, "AltSearch.exe");

        let py = execute_search(&idx, "pyhton", None, true, &usage, &rates, None, 4, None).unwrap();
        assert_eq!(py.groups[0].hits[0].name, "python_tool.py");

        let docs_res = execute_search(&idx, "documnts", None, true, &usage, &rates, None, 5, None).unwrap();
        assert_eq!(docs_res.groups[0].hits[0].name, "Documents");

        let multi_sem = execute_search(&idx, "gogle chorme", None, true, &usage, &rates, None, 6, None).unwrap();
        assert_eq!(multi_sem.groups[0].hits[0].name, "Google Chrome");

        let multi_lit = execute_search(&idx, "gogle chorme", None, false, &usage, &rates, None, 7, None).unwrap();
        assert_eq!(multi_lit.groups[0].hits[0].name, "Google Chrome");
    }
}
