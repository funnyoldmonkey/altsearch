//! Built-in natural-language / semantic search engine over the in-memory `ArenaIndex`.
//! Runs 100% locally in milliseconds using Rayon without external models or network calls.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use crate::frecency::SharedUsage;
use crate::index::ArenaIndex;
use crate::model::{extract_ext_lower, Category, EntryFlags, SearchResults};
use crate::search::{entry_frecency_bonus, finalize_scored_results, limit_per_category_for, ChunkAccum};

#[derive(Debug, Default)]
pub struct SemanticQuery {
    pub extensions: Vec<&'static str>,
    pub marker_files: Vec<&'static str>,
    pub lang_keywords: Vec<&'static str>,
    pub preferred_categories: Vec<Category>,
    pub synonym_groups: Vec<Vec<&'static str>>,
    pub content_terms: Vec<String>,
    pub location_terms: Vec<String>,
    pub drive_filter: Option<String>,
    pub wants_project_or_app: bool,
    pub wants_folder: bool,
    pub wants_settings: bool,
}

fn clean_token(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '`'
        )
    })
    .replace('/', "\\")
}

fn push_unique<T: PartialEq>(vec: &mut Vec<T>, val: T) {
    if !vec.contains(&val) {
        vec.push(val);
    }
}

fn push_all_unique(vec: &mut Vec<&'static str>, items: &[&'static str]) {
    for &item in items {
        push_unique(vec, item);
    }
}

/// Parses a natural-language description (e.g. "A python app inside the projects folder.")
/// into structured constraints (file types, categories, project markers, synonyms, locations, and content terms).
pub fn parse_semantic_query(query: &str) -> SemanticQuery {
    let mut out = SemanticQuery::default();
    let lower = query.to_lowercase();
    let raw_tokens: Vec<String> = lower
        .split_whitespace()
        .map(clean_token)
        .filter(|s| !s.is_empty())
        .collect();

    if raw_tokens.is_empty() {
        return out;
    }

    let mut subject_tokens: Vec<String> = Vec::new();
    let mut loc_tokens: Vec<String> = Vec::new();
    let mut in_location = false;

    for tok in &raw_tokens {
        if matches!(
            tok.as_str(),
            "in" | "inside" | "within" | "under" | "from" | "on" | "at"
        ) {
            in_location = true;
            continue;
        }

        if in_location {
            if matches!(
                tok.as_str(),
                "named" | "called" | "with" | "about" | "for" | "that" | "which" | "having"
            ) {
                in_location = false;
                continue;
            }
            if matches!(tok.as_str(), "the" | "my" | "a" | "an" | "this" | "that") {
                continue;
            }
            if matches!(tok.as_str(), "drive" | "disk") {
                if let Some(prev) = loc_tokens.last() {
                    if prev.len() == 1 && prev.as_bytes()[0].is_ascii_alphabetic() {
                        let letter = loc_tokens.pop().unwrap();
                        out.drive_filter = Some(format!("{}:\\", letter));
                        continue;
                    }
                }
                continue;
            }
            if matches!(
                tok.as_str(),
                "folder" | "folders" | "directory" | "directories" | "dir" | "dirs" | "path"
            ) {
                continue;
            }

            if tok.contains('\\') {
                for seg in tok.split('\\').filter(|s| !s.is_empty()) {
                    if seg.len() == 2 && seg.as_bytes()[1] == b':' {
                        out.drive_filter = Some(format!("{}\\", seg));
                    } else {
                        push_unique(&mut loc_tokens, seg.to_string());
                    }
                }
            } else if tok.len() == 2 && tok.as_bytes()[1] == b':' {
                out.drive_filter = Some(format!("{}\\", tok));
            } else if tok.len() == 3 && tok.as_bytes()[1] == b':' && tok.as_bytes()[2] == b'\\' {
                out.drive_filter = Some(tok.clone());
            } else {
                push_unique(&mut loc_tokens, tok.clone());
            }
        } else {
            subject_tokens.push(tok.clone());
        }
    }

    out.location_terms = loc_tokens;

    let mut had_explicit_type_or_lang = false;
    for tok in &subject_tokens {
        // Explicit slash tokens in subject (e.g., "projects\foo") act as location/path constraints
        if tok.contains('\\') {
            for seg in tok.split('\\').filter(|s| !s.is_empty()) {
                if seg.len() == 2 && seg.as_bytes()[1] == b':' {
                    out.drive_filter = Some(format!("{}\\", seg));
                } else {
                    push_unique(&mut out.location_terms, seg.to_string());
                }
            }
            continue;
        }

        if matches!(
            tok.as_str(),
            "a" | "an"
                | "the"
                | "my"
                | "some"
                | "any"
                | "all"
                | "find"
                | "show"
                | "me"
                | "get"
                | "open"
                | "search"
                | "for"
                | "of"
                | "with"
                | "that"
                | "which"
                | "is"
                | "are"
                | "was"
                | "were"
                | "has"
                | "have"
                | "named"
                | "called"
                | "about"
                | "related"
                | "to"
                | "something"
                | "thing"
                | "things"
                | "stuff"
                | "file"
                | "files"
                | "item"
                | "items"
                | "please"
                | "i"
                | "want"
                | "need"
                | "looking"
                | "where"
        ) {
            continue;
        }

        let matched_concept = match tok.as_str() {
            // Programming languages & frameworks
            "python" | "py" | "django" | "flask" | "fastapi" | "jupyter" | "notebook" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["py", "pyw", "ipynb"]);
                push_all_unique(
                    &mut out.marker_files,
                    &[
                        "requirements.txt",
                        "pyproject.toml",
                        "setup.py",
                        "pipfile",
                        "manage.py",
                    ],
                );
                push_all_unique(&mut out.lang_keywords, &["python", "django", "flask", "fastapi"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "rust" | "cargo" | "rs" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["rs"]);
                push_all_unique(&mut out.marker_files, &["cargo.toml"]);
                push_all_unique(&mut out.lang_keywords, &["rust", "cargo"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "javascript" | "js" | "node" | "nodejs" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["js", "mjs", "cjs", "jsx"]);
                push_all_unique(&mut out.marker_files, &["package.json"]);
                push_all_unique(&mut out.lang_keywords, &["javascript", "node", "nodejs"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "typescript" | "ts" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["ts", "tsx"]);
                push_all_unique(&mut out.marker_files, &["tsconfig.json", "package.json"]);
                push_all_unique(&mut out.lang_keywords, &["typescript"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "react" | "next" | "nextjs" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["jsx", "tsx", "js", "ts"]);
                push_all_unique(&mut out.marker_files, &["package.json"]);
                push_all_unique(&mut out.lang_keywords, &["react", "nextjs"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "php" | "laravel" | "wordpress" | "xampp" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["php", "phtml"]);
                push_all_unique(&mut out.marker_files, &["composer.json", "artisan"]);
                push_all_unique(&mut out.lang_keywords, &["laravel", "wordpress", "xampp"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "web" | "website" | "webpage" | "html" | "css" => {
                had_explicit_type_or_lang = true;
                push_all_unique(
                    &mut out.extensions,
                    &["html", "htm", "css", "scss", "js", "ts", "php"],
                );
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "java" | "kotlin" | "android" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["java", "kt", "kts", "jar", "apk"]);
                push_all_unique(
                    &mut out.marker_files,
                    &["pom.xml", "build.gradle", "build.gradle.kts"],
                );
                push_all_unique(&mut out.lang_keywords, &["java", "kotlin", "android"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "cpp" | "c++" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["cpp", "cc", "cxx", "hpp", "h", "c"]);
                push_all_unique(&mut out.marker_files, &["cmakelists.txt"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "csharp" | "c#" | "dotnet" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["cs", "csproj", "sln"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "golang" | "go" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["go"]);
                push_all_unique(&mut out.marker_files, &["go.mod"]);
                push_all_unique(&mut out.lang_keywords, &["golang"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "sql" | "database" | "db" | "sqlite" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["sql", "sqlite", "sqlite3", "db", "accdb"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "code" | "source" | "programming" | "script" | "scripts" | "shell" | "bash"
            | "powershell" | "batch" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["ps1", "bat", "cmd", "sh", "py", "vbs"]);
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }
            "config" | "configuration" | "json" | "yaml" | "yml" | "toml" | "xml" | "env" => {
                had_explicit_type_or_lang = true;
                push_all_unique(
                    &mut out.extensions,
                    &["json", "yaml", "yml", "toml", "xml", "ini", "cfg", "conf", "env"],
                );
                push_unique(&mut out.preferred_categories, Category::Code);
                true
            }

            // Documents
            "pdf" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["pdf"]);
                push_unique(&mut out.preferred_categories, Category::Documents);
                true
            }
            "document" | "documents" | "doc" | "docs" | "word" | "paper" | "essay"
            | "report" | "notes" | "note" | "text" | "txt" | "markdown" | "ebook" | "book" => {
                had_explicit_type_or_lang = true;
                push_all_unique(
                    &mut out.extensions,
                    &["pdf", "doc", "docx", "txt", "md", "rtf", "odt"],
                );
                push_unique(&mut out.preferred_categories, Category::Documents);
                if matches!(tok.as_str(), "paper" | "essay" | "report" | "notes" | "note" | "ebook" | "book") {
                    false // keep descriptive nouns in content_terms as well!
                } else {
                    true
                }
            }
            "spreadsheet" | "spreadsheets" | "excel" | "sheet" | "sheets" | "csv" | "budget"
            | "invoice" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["xlsx", "xls", "csv", "ods", "xlsm"]);
                push_unique(&mut out.preferred_categories, Category::Documents);
                if matches!(tok.as_str(), "budget" | "invoice") {
                    false // keep "budget"/"invoice" so filename matching still works!
                } else {
                    true
                }
            }
            "presentation" | "presentations" | "slides" | "slide" | "powerpoint" | "ppt"
            | "deck" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["pptx", "ppt", "odp", "key"]);
                push_unique(&mut out.preferred_categories, Category::Documents);
                matches!(tok.as_str(), "presentation" | "presentations" | "powerpoint" | "ppt")
            }

            // Media & Archives
            "image" | "images" | "photo" | "photos" | "picture" | "pictures" | "pic" | "pics"
            | "screenshot" | "screenshots" | "wallpaper" | "wallpapers" | "icon" | "icons"
            | "logo" | "logos" | "png" | "jpg" | "jpeg" | "svg" | "gif" | "webp" | "psd" => {
                had_explicit_type_or_lang = true;
                push_all_unique(
                    &mut out.extensions,
                    &["png", "jpg", "jpeg", "webp", "gif", "bmp", "svg", "ico", "psd"],
                );
                push_unique(&mut out.preferred_categories, Category::Images);
                !matches!(
                    tok.as_str(),
                    "screenshot" | "screenshots" | "wallpaper" | "wallpapers" | "icon" | "icons" | "logo" | "logos"
                )
            }
            "video" | "videos" | "movie" | "movies" | "clip" | "clips" | "recording"
            | "recordings" | "film" | "mp4" | "mkv" | "mov" => {
                had_explicit_type_or_lang = true;
                push_all_unique(
                    &mut out.extensions,
                    &["mp4", "mkv", "avi", "mov", "wmv", "webm", "m4v"],
                );
                push_unique(&mut out.preferred_categories, Category::Videos);
                !matches!(tok.as_str(), "recording" | "recordings" | "movie" | "movies" | "clip" | "clips")
            }
            "audio" | "music" | "song" | "songs" | "sound" | "sounds" | "podcast" | "voice"
            | "mp3" | "wav" | "flac" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["mp3", "wav", "flac", "aac", "ogg", "m4a"]);
                push_unique(&mut out.preferred_categories, Category::Audio);
                !matches!(tok.as_str(), "music" | "podcast" | "voice" | "sound" | "sounds")
            }
            "archive" | "archives" | "zip" | "compressed" | "rar" | "7z" | "tar" | "backup" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["zip", "rar", "7z", "tar", "gz", "iso"]);
                push_unique(&mut out.preferred_categories, Category::Archives);
                tok.as_str() != "backup"
            }
            "installer" | "installers" | "setup" => {
                had_explicit_type_or_lang = true;
                push_all_unique(&mut out.extensions, &["msi", "exe", "msix"]);
                out.synonym_groups.push(vec!["setup", "install", "installer"]);
                true
            }

            // Apps, Projects, Folders, Settings
            "app" | "apps" | "application" | "applications" | "program" | "programs"
            | "software" | "tool" | "tools" | "project" | "projects" | "repo"
            | "repository" => {
                out.wants_project_or_app = true;
                true
            }
            "folder" | "folders" | "directory" | "directories" | "dir" | "dirs" => {
                out.wants_folder = true;
                push_unique(&mut out.preferred_categories, Category::Folders);
                true
            }
            "setting" | "settings" => {
                out.wants_settings = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                true
            }

            // Common app synonym concepts
            "browser" | "browsers" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups.push(vec![
                    "chrome", "edge", "firefox", "brave", "opera", "vivaldi", "arc", "browser",
                ]);
                true
            }
            "editor" | "ide" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups.push(vec![
                    "code",
                    "vscode",
                    "notepad++",
                    "sublime",
                    "cursor",
                    "antigravity",
                    "pycharm",
                    "vim",
                ]);
                true
            }
            "terminal" | "console" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups
                    .push(vec!["terminal", "powershell", "cmd", "wt", "bash"]);
                true
            }
            "chat" | "messaging" | "messenger" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups
                    .push(vec!["slack", "discord", "teams", "telegram", "whatsapp"]);
                true
            }
            "mail" | "email" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups.push(vec!["outlook", "thunderbird", "mail"]);
                true
            }
            "player" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups.push(vec!["vlc", "spotify", "media player"]);
                true
            }
            "calculator" | "calc" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups.push(vec!["calc", "calculator"]);
                true
            }
            "cloud" => {
                out.wants_project_or_app = true;
                push_unique(&mut out.preferred_categories, Category::Apps);
                out.synonym_groups
                    .push(vec!["google drive", "onedrive", "dropbox"]);
                true
            }
            _ => false,
        };

        if !matched_concept {
            push_unique(&mut out.content_terms, tok.clone());
        }
    }

    if out.wants_project_or_app && !had_explicit_type_or_lang {
        push_unique(&mut out.preferred_categories, Category::Apps);
    }

    out
}

#[inline]
fn path_has_segment(path_lower: &str, seg: &str) -> bool {
    if path_lower == seg {
        return true;
    }
    let bytes = path_lower.as_bytes();
    let sb = seg.as_bytes();
    let slen = sb.len();
    if bytes.len() < slen {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = path_lower[start..].find(seg) {
        let abs = start + pos;
        let left_ok = abs == 0 || matches!(bytes[abs - 1], b'\\' | b'/' | b' ' | b'>');
        let right_idx = abs + slen;
        let right_ok = right_idx == bytes.len()
            || matches!(bytes[right_idx], b'\\' | b'/' | b' ' | b'>');
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

#[inline]
fn is_noisy_dir_path(path_lower: &str) -> bool {
    path_has_segment(path_lower, ".venv")
        || path_has_segment(path_lower, "venv")
        || path_has_segment(path_lower, "__pycache__")
        || path_has_segment(path_lower, "site-packages")
        || path_has_segment(path_lower, "node_modules")
        || path_has_segment(path_lower, ".git")
        || path_has_segment(path_lower, ".pytest_cache")
        || path_has_segment(path_lower, ".mypy_cache")
        || path_has_segment(path_lower, "target")
}

#[inline]
fn singular_variant(term: &str) -> Option<&str> {
    if term.len() > 4 && term.ends_with("ies") {
        None
    } else if term.len() > 3 && term.ends_with('s') {
        Some(&term[..term.len() - 1])
    } else {
        None
    }
}

#[inline]
fn term_matches_haystack(haystack: &str, term: &str) -> bool {
    if haystack.contains(term) {
        return true;
    }
    if let Some(sing) = singular_variant(term) {
        return haystack.contains(sing);
    }
    false
}

#[inline]
fn has_word_token(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wb = word.as_bytes();
    if bytes.len() < wb.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + wb.len();
        let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

#[inline]
fn synonym_matches_name(name_lower: &str, syn: &str) -> bool {
    if syn.len() <= 4 {
        has_word_token(name_lower, syn)
    } else {
        name_lower.contains(syn)
    }
}

/// Executes a natural-language semantic search over `index`.
pub fn execute_semantic_search(
    index: &ArenaIndex,
    query: &str,
    filter: Option<Category>,
    usage: &SharedUsage,
    generation: u64,
    cancel_gen: Option<&AtomicU64>,
) -> Option<SearchResults> {
    let t0 = Instant::now();
    let parsed = parse_semantic_query(query);

    let has_location = !parsed.location_terms.is_empty() || parsed.drive_filter.is_some();
    let mut dir_meta: Vec<(u16, bool)> = Vec::with_capacity(index.dirs.len());
    let mut dir_buf = String::with_capacity(160);

    for dir_id in 0..index.dirs.len() {
        let dnode = &index.dirs[dir_id];
        index.reconstruct_dir_path(dir_id as u32, &mut dir_buf);
        let lower = dir_buf.to_lowercase();
        let is_noisy = dnode.flags.has(EntryFlags::IS_NOISY_PATH) || is_noisy_dir_path(&lower);

        let loc_score = if !has_location {
            1u16
        } else {
            let mut ok = true;
            let mut score = 0u16;

            if let Some(ref drv) = parsed.drive_filter {
                if lower.starts_with(drv.as_str()) {
                    score = score.saturating_add(80);
                } else {
                    ok = false;
                }
            }

            if ok {
                for loc in &parsed.location_terms {
                    let sing = singular_variant(loc);
                    if path_has_segment(&lower, loc)
                        || sing.is_some_and(|s| path_has_segment(&lower, s))
                    {
                        score = score.saturating_add(220);
                    } else if term_matches_haystack(&lower, loc) {
                        score = score.saturating_add(110);
                    } else {
                        ok = false;
                        break;
                    }
                }
            }

            if ok {
                score.max(1)
            } else {
                0
            }
        };

        dir_meta.push((loc_score, is_noisy));
    }

    // Pre-pass: identify project root directories that contain matching language files / markers.
    let mut project_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    if parsed.wants_project_or_app
        && (!parsed.extensions.is_empty() || !parsed.marker_files.is_empty())
    {
        let mut raw_proj_dirs: HashSet<u32> = HashSet::new();
        for entry in &index.entries {
            if entry.name_len == 0
                || entry.parent_dir == u32::MAX
                || entry.flags.has(EntryFlags::IS_DIR)
                || entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING)
            {
                continue;
            }
            let pid = entry.parent_dir as usize;
            let Some(&(loc_sc, is_noisy)) = dir_meta.get(pid) else {
                continue;
            };
            if loc_sc == 0 || is_noisy {
                continue;
            }
            let nl = index.entry_name_lower(entry);
            let ext = extract_ext_lower(nl);
            let is_match = parsed.marker_files.contains(&nl) || parsed.extensions.contains(&ext);
            if is_match {
                raw_proj_dirs.insert(entry.parent_dir);
                // If inside e.g. my_app\src, also promote my_app itself.
                let dir_nm = index.dir_name(entry.parent_dir).to_lowercase();
                if matches!(
                    dir_nm.as_str(),
                    "src" | "app" | "backend" | "frontend" | "scripts" | "lib"
                ) {
                    let grand = index.dirs[pid].parent;
                    if grand != u32::MAX && dir_meta.get(grand as usize).is_some_and(|m| m.0 > 0) {
                        raw_proj_dirs.insert(grand);
                    }
                }
            }
        }

        for &did in &raw_proj_dirs {
            let parent = index.dirs[did as usize].parent;
            if parent != u32::MAX {
                project_by_parent.entry(parent).or_default().push(did);
            }
        }
    }

    let limit_per_cat = limit_per_category_for(filter);
    const CHUNK_SIZE: usize = 8192;
    let total_entries = index.entries.len();
    let num_chunks = (total_entries + CHUNK_SIZE - 1) / CHUNK_SIZE;

    let merged = (0..num_chunks)
        .into_par_iter()
        .map_init(
            || String::with_capacity(160),
            |path_buf, chunk_idx| {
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
                    if let Some(mut sc) = score_semantic_entry(
                        index,
                        entry,
                        &parsed,
                        &dir_meta,
                        &project_by_parent,
                        has_location,
                        path_buf,
                    ) {
                        sc += entry_frecency_bonus(index, entry, usage);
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

    let mut highlight_terms: Vec<&str> = Vec::new();
    for t in &parsed.content_terms {
        highlight_terms.push(t.as_str());
    }
    for k in &parsed.lang_keywords {
        highlight_terms.push(*k);
    }
    for grp in &parsed.synonym_groups {
        for s in grp {
            highlight_terms.push(*s);
        }
    }

    Some(finalize_scored_results(
        index,
        merged,
        query,
        filter,
        &highlight_terms,
        usage,
        None,
        generation,
        t0.elapsed().as_micros() as u64,
    ))
}

#[allow(clippy::too_many_arguments)]
fn score_semantic_entry(
    index: &ArenaIndex,
    entry: &crate::model::Entry,
    parsed: &SemanticQuery,
    dir_meta: &[(u16, bool)],
    project_by_parent: &HashMap<u32, Vec<u32>>,
    has_location: bool,
    path_buf: &mut String,
) -> Option<i32> {
    let is_virtual = entry.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
    let is_dir = entry.flags.has(EntryFlags::IS_DIR);

    let (loc_score, is_noisy_dir) = if entry.parent_dir == u32::MAX {
        if has_location {
            return None;
        }
        (0u16, false)
    } else if let Some(&(ls, noisy)) = dir_meta.get(entry.parent_dir as usize) {
        if has_location && ls == 0 {
            return None;
        }
        (ls, noisy)
    } else if has_location {
        return None;
    } else {
        (0u16, false)
    };

    let name_lower = index.entry_name_lower(entry);
    let ext = if is_dir || is_virtual {
        ""
    } else {
        extract_ext_lower(name_lower)
    };

    let ext_match = !ext.is_empty() && parsed.extensions.contains(&ext);
    let marker_match = !is_dir && !is_virtual && parsed.marker_files.contains(&name_lower);
    let cat_match = parsed.preferred_categories.contains(&entry.category);

    let is_detected_project_folder = if is_dir && !is_noisy_dir {
        project_by_parent
            .get(&entry.parent_dir)
            .is_some_and(|children| {
                let raw_entry_name = index.entry_name(entry);
                children.iter().any(|&did| {
                    let dn = index.dir_name(did);
                    dn == raw_entry_name || dn.eq_ignore_ascii_case(raw_entry_name)
                })
            })
    } else {
        false
    };

    let app_type_match = parsed.wants_project_or_app
        && !parsed.preferred_categories.is_empty()
        && parsed.extensions.is_empty()
        && entry.category == Category::Apps;

    let mut lang_kw_match = false;
    for &kw in &parsed.lang_keywords {
        if name_lower.contains(kw) {
            lang_kw_match = true;
            break;
        }
    }

    let mut synonym_match = false;
    for grp in &parsed.synonym_groups {
        if grp.iter().any(|&syn| synonym_matches_name(name_lower, syn)) {
            synonym_match = true;
            break;
        }
    }

    let has_content_terms = !parsed.content_terms.is_empty();
    let mut name_term_hits = 0usize;
    let mut path_term_hits = 0usize;
    let mut exact_name_bonus = 0i32;

    if has_content_terms {
        for term in &parsed.content_terms {
            if term_matches_haystack(name_lower, term) {
                name_term_hits += 1;
                if name_lower == term.as_str() {
                    exact_name_bonus += 200;
                } else if name_lower.starts_with(term.as_str()) {
                    exact_name_bonus += 90;
                }
            }
        }
        if name_term_hits < parsed.content_terms.len() {
            if entry.parent_dir != u32::MAX {
                index.reconstruct_dir_path(entry.parent_dir, path_buf);
                let path_lower = path_buf.to_lowercase();
                for term in &parsed.content_terms {
                    if !term_matches_haystack(name_lower, term)
                        && term_matches_haystack(&path_lower, term)
                    {
                        path_term_hits += 1;
                    }
                }
            }
        }
    }

    let total_term_hits = name_term_hits + path_term_hits;
    let has_type_constraint = !parsed.extensions.is_empty()
        || !parsed.marker_files.is_empty()
        || parsed.wants_folder
        || parsed.wants_settings
        || (parsed.wants_project_or_app && parsed.preferred_categories.contains(&Category::Apps));
    let has_synonym = !parsed.synonym_groups.is_empty();

    let satisfied = if has_content_terms {
        if has_type_constraint {
            let type_ok = ext_match
                || marker_match
                || is_detected_project_folder
                || cat_match
                || (parsed.wants_settings && is_virtual)
                || (parsed.wants_folder && is_dir)
                || lang_kw_match;
            type_ok && (total_term_hits > 0 || synonym_match)
        } else {
            total_term_hits == parsed.content_terms.len()
                || (name_term_hits > 0 && (name_term_hits + path_term_hits) >= parsed.content_terms.len())
                || synonym_match
        }
    } else if has_synonym {
        synonym_match
    } else if has_type_constraint {
        ext_match
            || marker_match
            || is_detected_project_folder
            || lang_kw_match
            || app_type_match
            || (parsed.wants_folder && is_dir && (!parsed.wants_project_or_app || has_location))
            || (parsed.wants_settings && is_virtual)
            || (parsed.extensions.is_empty() && cat_match)
    } else if has_location {
        true
    } else {
        false
    };

    if !satisfied {
        return None;
    }

    let mut score = 0i32;

    if has_location {
        score += loc_score as i32;
    }
    if ext_match {
        score += 420;
        if parsed.wants_project_or_app
            && matches!(
                name_lower,
                "app.py"
                    | "main.py"
                    | "run.py"
                    | "manage.py"
                    | "server.py"
                    | "__main__.py"
                    | "index.js"
                    | "index.ts"
                    | "server.js"
                    | "app.js"
                    | "index.php"
                    | "main.rs"
                    | "main.go"
                    | "program.cs"
            )
        {
            score += 170;
        }
    }
    if is_detected_project_folder {
        score += 520;
    }
    if marker_match {
        score += 310;
    }
    if lang_kw_match {
        score += 320;
    }
    if synonym_match {
        score += 400;
    }
    if cat_match {
        score += 140;
    }
    if parsed.wants_settings && is_virtual {
        score += 260;
    }
    if parsed.wants_folder && is_dir {
        score += 220;
    }

    score += (name_term_hits as i32) * 340 + (path_term_hits as i32) * 140 + exact_name_bonus;

    if entry.flags.has(EntryFlags::IS_START_MENU) {
        score += 160;
    }
    if entry.flags.has(EntryFlags::IS_USER_SPACE) {
        score += 80;
    }
    if entry.flags.has(EntryFlags::IS_HIDDEN) {
        score -= 120;
    }
    if entry.flags.has(EntryFlags::IS_SYSTEM) {
        score -= 140;
    }
    if is_noisy_dir || entry.flags.has(EntryFlags::IS_NOISY_PATH) {
        score -= 520;
    }

    if score <= 0 && !has_content_terms {
        return None;
    }

    Some(score.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_finds_python_app_inside_projects_and_ranks_above_venv() {
        let mut idx = ArenaIndex::with_capacity(16, 16);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let projects = idx.add_dir(
            c,
            "Projects",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let my_bot = idx.add_dir(
            projects,
            "my_bot",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let venv = idx.add_dir(
            my_bot,
            ".venv",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_NOISY_PATH),
        );
        let site_pkgs = idx.add_dir(
            venv,
            "site-packages",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_NOISY_PATH),
        );
        let downloads = idx.add_dir(
            c,
            "Downloads",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );

        idx.add_entry(
            projects,
            "my_bot",
            Category::Folders,
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            my_bot,
            "app.py",
            Category::Code,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            my_bot,
            "requirements.txt",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            site_pkgs,
            "helper.py",
            Category::Code,
            EntryFlags(EntryFlags::IS_NOISY_PATH),
            None,
        );
        idx.add_entry(
            downloads,
            "other_script.py",
            Category::Code,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );

        let usage = SharedUsage::empty();
        let res = execute_semantic_search(
            &idx,
            "A python app inside the projects folder.",
            None,
            &usage,
            1,
            None,
        )
        .unwrap();

        let all_paths: Vec<String> = res
            .groups
            .iter()
            .flat_map(|g| g.hits.iter().map(|h| h.full_path.clone()))
            .collect();

        assert!(all_paths.contains(&"C:\\Projects\\my_bot\\app.py".to_string()));
        assert!(all_paths.contains(&"C:\\Projects\\my_bot".to_string()));
        assert!(!all_paths.contains(&"C:\\Downloads\\other_script.py".to_string()));

        let code_group = res
            .groups
            .iter()
            .find(|g| g.category == Category::Code)
            .expect("Code group should exist");
        assert_eq!(code_group.hits[0].full_path, "C:\\Projects\\my_bot\\app.py");
    }

    #[test]
    fn semantic_handles_docs_browsers_rust_projects_and_settings() {
        let mut idx = ArenaIndex::with_capacity(16, 16);
        let c = idx.add_dir(u32::MAX, "C:", EntryFlags(EntryFlags::IS_DIR));
        let docs = idx.add_dir(
            c,
            "Documents",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let downloads = idx.add_dir(
            c,
            "Downloads",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let start = idx.add_dir(
            c,
            "Programs",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_START_MENU),
        );
        let projects = idx.add_dir(
            c,
            "Projects",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );
        let altsearch = idx.add_dir(
            projects,
            "altsearch",
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
        );

        idx.add_entry(
            docs,
            "Jall_Resume.pdf",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            downloads,
            "Resume.pdf",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            downloads,
            "budget_2026.xlsx",
            Category::Documents,
            EntryFlags(EntryFlags::IS_USER_SPACE),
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
            projects,
            "altsearch",
            Category::Folders,
            EntryFlags(EntryFlags::IS_DIR | EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_entry(
            altsearch,
            "Cargo.toml",
            Category::Code,
            EntryFlags(EntryFlags::IS_USER_SPACE),
            None,
        );
        idx.add_builtin_windows_settings();

        let usage = SharedUsage::empty();

        let pdf_res =
            execute_semantic_search(&idx, "resume pdf in documents", None, &usage, 1, None)
                .unwrap();
        assert_eq!(pdf_res.total_matches, 1);
        assert_eq!(
            pdf_res.groups[0].hits[0].full_path,
            "C:\\Documents\\Jall_Resume.pdf"
        );

        let xls_res =
            execute_semantic_search(&idx, "excel budget in downloads", None, &usage, 2, None)
                .unwrap();
        assert_eq!(
            xls_res.groups[0].hits[0].full_path,
            "C:\\Downloads\\budget_2026.xlsx"
        );

        let browser_res =
            execute_semantic_search(&idx, "browser app", None, &usage, 3, None).unwrap();
        assert_eq!(browser_res.groups[0].hits[0].name, "Google Chrome");

        let rust_res = execute_semantic_search(
            &idx,
            "rust project inside projects",
            None,
            &usage,
            4,
            None,
        )
        .unwrap();
        let rust_paths: Vec<&str> = rust_res
            .groups
            .iter()
            .flat_map(|g| g.hits.iter().map(|h| h.full_path.as_str()))
            .collect();
        assert!(rust_paths.contains(&"C:\\Projects\\altsearch"));

        let bt_res =
            execute_semantic_search(&idx, "bluetooth settings", None, &usage, 5, None).unwrap();
        assert!(bt_res.groups[0].hits[0].name.contains("Bluetooth"));
    }
}
