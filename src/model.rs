//! Core data structures, category classification, and search result models.

use std::ops::Range;

/// Categories shown in the filter strip and grouped search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Category {
    Apps = 0,
    Folders = 1,
    Documents = 2,
    Code = 3,
    Images = 4,
    Videos = 5,
    Audio = 6,
    Archives = 7,
    Files = 8,
}

impl Category {
    pub const COUNT: usize = 9;

    pub const ALL: [Category; Self::COUNT] = [
        Category::Apps,
        Category::Folders,
        Category::Documents,
        Category::Code,
        Category::Images,
        Category::Videos,
        Category::Audio,
        Category::Archives,
        Category::Files,
    ];

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Category::Apps,
            1 => Category::Folders,
            2 => Category::Documents,
            3 => Category::Code,
            4 => Category::Images,
            5 => Category::Videos,
            6 => Category::Audio,
            7 => Category::Archives,
            _ => Category::Files,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Category::Apps => "Apps",
            Category::Folders => "Folders",
            Category::Documents => "Documents",
            Category::Code => "Code",
            Category::Images => "Images",
            Category::Videos => "Videos",
            Category::Audio => "Audio",
            Category::Archives => "Archives",
            Category::Files => "Files",
        }
    }

    /// Priority weight used when ordering categories in the grouped "All" view.
    pub fn display_priority(self) -> i32 {
        match self {
            Category::Apps => 0,
            Category::Folders => 1,
            Category::Documents => 2,
            Category::Code => 3,
            Category::Images => 4,
            Category::Videos => 5,
            Category::Audio => 6,
            Category::Archives => 7,
            Category::Files => 8,
        }
    }
}

/// Bitflags for fast entry metadata checks without string scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryFlags(pub u8);

impl EntryFlags {
    pub const NONE: u8 = 0;
    pub const IS_DIR: u8 = 1 << 0;
    pub const IS_HIDDEN: u8 = 1 << 1;
    pub const IS_SYSTEM: u8 = 1 << 2;
    pub const IS_USER_SPACE: u8 = 1 << 3;
    pub const IS_START_MENU: u8 = 1 << 4;
    pub const IS_VIRTUAL_SETTING: u8 = 1 << 5;
    pub const IS_NOISY_PATH: u8 = 1 << 6;

    #[inline]
    pub fn has(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }
}

/// A directory node in the flat parent-ID tree.
#[derive(Debug, Clone, Copy)]
pub struct DirNode {
    /// `u32::MAX` means a root (e.g., `C:`, `D:`, or virtual `Settings`).
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: EntryFlags,
}

/// Compact indexed item (file, folder, app, or Windows setting).
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub parent_dir: u32,
    pub name_off: u32,
    pub lower_off: u32,
    pub name_len: u16,
    pub lower_len: u16,
    pub category: Category,
    pub flags: EntryFlags,
    /// Optional index into `ArenaIndex::launch_targets` for virtual settings.
    pub target_idx: u32,
}

/// A single matched item ready for UI display.
#[derive(Debug, Clone)]
pub struct SearchHit {
    #[allow(dead_code)]
    pub entry_idx: usize,
    pub name: String,
    pub full_path: String,
    #[allow(dead_code)]
    pub parent_path: String,
    /// Target passed to ShellExecute (usually `full_path`, or `ms-settings:...` for virtual items).
    pub launch_target: String,
    pub category: Category,
    pub flags: EntryFlags,
    pub score: i32,
    pub is_pinned: bool,
    /// Byte ranges within `name` that matched the query (for subtle highlight).
    pub match_ranges: Vec<Range<usize>>,
}

/// A categorized group in the default "All" view.
#[derive(Debug, Clone)]
pub struct CategoryGroup {
    pub category: Category,
    pub total_matches: usize,
    pub hits: Vec<SearchHit>,
}

/// Complete result set produced by `SearchEngine` for the UI.
#[derive(Debug, Clone)]
pub struct SearchResults {
    #[allow(dead_code)]
    pub generation: u64,
    pub query: String,
    pub filter: Option<Category>,
    pub elapsed_us: u64,
    pub total_matches: usize,
    pub category_counts: [usize; Category::COUNT],
    pub calc: Option<crate::calc::CalcAnswer>,
    pub pinned_hits: Vec<SearchHit>,
    /// Populated when `filter.is_none()`.
    pub groups: Vec<CategoryGroup>,
    /// Populated when `filter.is_some()`.
    pub flat_hits: Vec<SearchHit>,
}

impl SearchResults {
    pub fn empty(generation: u64) -> Self {
        Self {
            generation,
            query: String::new(),
            filter: None,
            elapsed_us: 0,
            total_matches: 0,
            category_counts: [0; Category::COUNT],
            calc: None,
            pinned_hits: Vec::new(),
            groups: Vec::new(),
            flat_hits: Vec::new(),
        }
    }
}

/// Extracts the lowercase ASCII extension (without leading dot) if one exists.
#[inline]
pub fn extract_ext_lower<'a>(name_lower: &'a str) -> &'a str {
    if let Some(dot) = name_lower.rfind('.') {
        if dot > 0 && dot + 1 < name_lower.len() {
            return &name_lower[dot + 1..];
        }
    }
    ""
}

/// Classifies an indexed item into its UI category.
#[inline]
pub fn classify_entry(is_dir: bool, ext_lower: &str, in_start_menu: bool) -> Category {
    if is_dir {
        return Category::Folders;
    }

    if in_start_menu && matches!(ext_lower, "lnk" | "url" | "appref-ms" | "exe") {
        return Category::Apps;
    }

    match ext_lower {
        // Apps / Executables / Shortcuts
        "exe" | "msi" | "msix" | "appx" | "lnk" | "appref-ms" | "cpl" | "msc" | "scr"
        | "bat" | "cmd" | "ps1" | "vbs" | "com" => Category::Apps,

        // Documents & Office & Notes
        "pdf" | "doc" | "docx" | "docm" | "odt" | "rtf" | "txt" | "md" | "markdown"
        | "xls" | "xlsx" | "xlsm" | "ods" | "csv" | "tsv" | "ppt" | "pptx" | "odp"
        | "epub" | "mobi" | "azw3" | "djvu" | "tex" | "log" | "pages" | "numbers"
        | "key" => Category::Documents,

        // Source Code & Config & Web
        "rs" | "py" | "pyw" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "c" | "h"
        | "cpp" | "hpp" | "cc" | "cxx" | "cs" | "go" | "java" | "kt" | "kts" | "swift"
        | "rb" | "php" | "lua" | "zig" | "nim" | "dart" | "scala" | "hs" | "ex" | "exs"
        | "erl" | "clj" | "r" | "jl" | "sql" | "html" | "htm" | "css" | "scss" | "sass"
        | "less" | "vue" | "svelte" | "astro" | "json" | "jsonc" | "yaml" | "yml"
        | "toml" | "xml" | "ini" | "cfg" | "conf" | "env" | "sh" | "bash" | "zsh"
        | "fish" | "gradle" | "cmake" | "sln" | "csproj" | "vcxproj" | "proto"
        | "graphql" | "gql" | "prisma" | "dockerfile" => Category::Code,

        // Images & Vector / Design
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "icns" | "svg"
        | "tif" | "tiff" | "heic" | "heif" | "avif" | "raw" | "cr2" | "nef" | "arw"
        | "dng" | "psd" | "ai" | "eps" | "fig" | "xd" | "sketch" | "tga" | "exr" => {
            Category::Images
        }

        // Videos
        "mp4" | "mkv" | "mov" | "avi" | "wmv" | "flv" | "webm" | "m4v" | "mpg"
        | "mpeg" | "3gp" | "m2ts" | "vob" | "ogv" => Category::Videos,

        // Audio
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "aiff"
        | "alac" | "mid" | "midi" => Category::Audio,

        // Archives & Disk Images
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4"
        | "cab" | "iso" | "img" | "vhd" | "vhdx" | "dmg" => Category::Archives,

        _ => Category::Files,
    }
}

/// Checks if a path segment indicates a noisy system/build cache folder that should be
/// gently de-boosted in ranking (while still remaining searchable).
#[inline]
pub fn is_noisy_dir_name_lower(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "winsxs"
            | "$recycle.bin"
            | "system volume information"
            | "node_modules"
            | ".git"
            | "__pycache__"
            | "servicing"
            | "softwaredistribution"
            | "assembly"
            | "installer"
            | "prefetch"
            | "temp"
            | "tmp"
            | "cache"
            | "caches"
            | "code cache"
            | "gpucache"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_nine_categories() {
        assert_eq!(classify_entry(false, "exe", false), Category::Apps);
        assert_eq!(classify_entry(false, "lnk", true), Category::Apps);
        assert_eq!(classify_entry(true, "", false), Category::Folders);
        assert_eq!(classify_entry(true, "git", false), Category::Folders);
        assert_eq!(classify_entry(false, "pdf", false), Category::Documents);
        assert_eq!(classify_entry(false, "rs", false), Category::Code);
        assert_eq!(classify_entry(false, "png", false), Category::Images);
        assert_eq!(classify_entry(false, "mp4", false), Category::Videos);
        assert_eq!(classify_entry(false, "flac", false), Category::Audio);
        assert_eq!(classify_entry(false, "7z", false), Category::Archives);
        assert_eq!(classify_entry(false, "dat", false), Category::Files);
        assert_eq!(classify_entry(false, "", false), Category::Files);
    }
}
