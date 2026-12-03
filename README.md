<div align="center">

<img src="assets/hero-banner.jpg" alt="AltSearch — Instant Native Windows 11 Search Built in Rust" width="100%" />

# AltSearch

**The ultra-fast, native Windows 11 system-wide search flyout — built 100% in Rust.**

[![Built with Rust](https://img.shields.io/badge/Built%20with-Rust-DEA584?style=for-the-badge&logo=rust&logoColor=000000)](#why-rust--native-win32)
[![Orchestrator](https://img.shields.io/badge/Antigravity%20Orchestrator-Gemini%204%20Neon%20High-4285F4?style=for-the-badge&logo=google&logoColor=white)](#built-with-antigravity-orchestrator-gemini-4-neon-high)
[![Platform](https://img.shields.io/badge/Windows%2011%20%2F%2010-Native%20Win32%20%2B%20Direct2D-0078D4?style=for-the-badge&logo=windows11&logoColor=white)](#features)
[![Binary Size](https://img.shields.io/badge/Single%20Executable-~1.0%20MB-10B981?style=for-the-badge)](#quick-start--download)
[![License: MIT](https://img.shields.io/badge/License-MIT-F59E0B?style=for-the-badge)](LICENSE)

[**Download `AltSearch.exe`**](AltSearch.exe) · [**Why It's Faster**](#-speed-comparison-altsearch-vs-windows-search) · [**Features**](#-features) · [**Under the Hood**](#-under-the-hood-backend-engineering) · [**Build `.exe` from Source**](#-build-exe-from-source) · [**Shortcuts**](#-keyboard-shortcuts)

</div>

---

## 🦀 Why Rust + Native Win32?

Most modern desktop launchers bundle a Chromium browser (Electron / WebView2 / Tauri), ship 50–150+ MB of runtime bloat, and burn hundreds of megabytes of RAM just to render a search box.

**AltSearch is different. It is written from scratch in pure native Rust (`edition = "2021"`, `opt-level = 3`, `lto = "fat"`).**

- **No Electron. No WebView2. No Tauri. No .NET. No external DLLs.**
- Renders directly through hardware-accelerated **Direct2D, DirectWrite, DirectComposition, and Windows 11 DWM Acrylic/Mica** (`DWMSBT_TRANSIENTWINDOW`).
- Scans hundreds of thousands of files across every fixed drive in parallel using **SIMD byte search (`memchr::memmem`)** and **Rayon data parallelism** over a flat memory arena.
- Compiles into a **single portable `~1.0 MB` native binary ([`AltSearch.exe`](AltSearch.exe) — `1,044,480` bytes)** with its application icon and Per-Monitor DPI v2 manifest compiled straight into a COFF `.rsrc` section in pure Rust ([`build.rs`](build.rs)).

---

## ✦ Built with Antigravity Orchestrator (Gemini 4 Neon High)

> [!NOTE]
> **Engineering Highlight:** **AltSearch** was designed, architected, optimized, and iterated end-to-end by **Jall Fiel** using **Antigravity Orchestrator (`Gemini 4 Neon High`)** — from the zero-allocation arena index and NTFS MFT USN scanner to the DirectComposition Fluent renderer, offline semantic + Damerau-Levenshtein fuzzy search engines, inline calculator/currency converter, and pure-Rust COFF resource compiler.

---

## ⚡ Speed Comparison: AltSearch vs. Windows Search

Built-in Windows 11 Search combines web/Bing requests, multi-process WebView UI, and selective folder indexing, typically taking **300–1,500+ ms** (or several seconds for unindexed paths) while missing files outside library folders.

AltSearch keeps a compressed memory-friendly arena of **your entire system** warm in RAM, making queries roughly **60× to 300×+ faster** (~1–5 ms per keystroke across 200,000+ entries in release builds):

<div align="center">
  <img src="assets/architecture-benchmark.jpg" alt="AltSearch Pure Rust vs Windows 11 Search Comparison" width="100%" />
</div>

| Metric | **AltSearch (Rust + Direct2D)** | **Default Windows 11 Search** |
| :--- | :--- | :--- |
| **Query Latency (200k+ files)** | **~1–5 ms** (in-memory SIMD + multi-core Rayon; release test suite builds & searches two 200k arenas in ~0.09s total) | **300–1,500+ ms** (often slower when querying Bing or unindexed paths) |
| **Speedup** | **~60× – 300×+ faster** | Baseline |
| **File Coverage** | **All fixed drives** (`C:\`, `D:\`, ...) + **Windows Settings (`ms-settings:`)** + Start Menu + `.lnk` targets | Limited to Windows Search Indexing locations unless expanded manually |
| **Executable Footprint** | **1 single `.exe` (~1.0 MB)** — zero installer, zero runtime dependencies | Multi-process OS shell + WebView + cloud telemetry background services |
| **Typo & Natural Queries** | **Offline Semantic** + **Damerau-Levenshtein Fuzzy** built-in | Literal keyword matching (heavy reliance on web suggestions) |
| **Math & Currencies** | **Instant inline evaluation + unit & 40+ currency conversion** | Often opens Edge / Bing web results |
| **Privacy** | **100% local index & zero telemetry** (optional WinHTTP FX rate fetch only) | Telemetry & cloud search suggestions enabled by default |

---

## ✨ Features

<div align="center">
  <img src="assets/showcase-features.jpg" alt="AltSearch Feature Showcase: Offline Semantic Search, Inline Math & Live FX, Fuzzy Typo Tolerance" width="100%" />
</div>

### 1. Whole-System Search Across 9 Smart Categories
Searches every fixed drive on your PC alongside **Windows Settings (`ms-settings:` deep links)**, cleanly organized into interactive filter pills:
- **`Apps`** · **`Folders`** · **`Documents`** · **`Code`** · **`Images`** · **`Videos`** · **`Audio`** · **`Archives`** · **`Files`**
- **Path-aware search:** Type `projects\altsearch` to match folder paths directly, even deep inside directory trees.
- **True `.lnk` & `.url` icons:** Extracts real target application icons for Start Menu & Desktop shortcuts instead of generic blank page icons.

### 2. Offline Semantic Search (`✦ Semantic` — ON by Default)
Describe what you are looking for in plain English — **100% locally, offline, with zero LLM API calls or GPU overhead**:
- Examples:
  - `"A python app inside the projects folder"` → surfaces `app.py` inside `Projects/` ahead of virtual environment noise
  - `"browser"` → surfaces `Google Chrome` / `Edge` / `Firefox` even when `"browser"` isn't in the filename
  - `"wifi settings"`, `"dark mode"`, `"startup apps"` → opens matching Windows Settings pages directly
- **Smart 1-Word Guard:** Single-word typing (`go`, `vs`, `calc`) stays instant literal search first, falling back seamlessly to semantic concepts only when needed. Click `✦ Semantic` inside the search bar anytime to toggle.

### 3. Fuzzy Typo Tolerance
Mistyped something at full typing speed? AltSearch catches it automatically without slowing down exact matches:
- Fixes **adjacent transpositions** (`chorme` → `Google Chrome`, `pyhton` → `python_tool.py`), **omissions** (`notpad` → `Notepad++`, `documnts` → `Documents`), **insertions** (`chroome`), **substitutions**, **unspaced names** (`altserch` → `AltSearch`), and **multi-word typos** (`gogle chorme` → `Google Chrome`).
- Automatically highlights the fuzzy-matched word right in the result title.

### 4. Inline Calculator, Unit Converter & Live Currency Exchange
No need to open Calculator or a browser tab — just type an expression into AltSearch and press **`Enter`** (or click the answer card) to copy and return straight to your app:
- **Math:** `+`, `-`, `*`, `/`, `^`, `%` percentages (`2500 * 0.1`, `15% of 1200`), parentheses, `sqrt()`, `abs()`, `sin()`, `cos()`, `tan()`, `log()`, `ln()`, `pi`, `e`
- **Units (8 categories):** Length, Weight/Mass, Temperature (`c` / `f` / `k`), Data/Storage (`gb` to `mb`), Speed, Area, Volume, Time
- **40+ Live Currencies:** e.g. `100 usd to php`, `50 eur in jpy` — fetched asynchronously via native Windows `WinHTTP` HTTPS (`open.er-api.com` / `api.frankfurter.app`), cached locally in `%LOCALAPPDATA%\AltSearch\rates.txt`, with automatic offline fallback rates when disconnected.

### 5. Frecency Ranking & Pinned Favorites
- **Frecency Engine:** Learns what you actually open using launch counts + exponential time-decay weighting so your everyday apps and folders float naturally to the top.
- **Pinned Favorites:** Pin any app, folder, file, or Windows Setting to a dedicated **`PINNED`** section at the top via **Properties → `Pin to Top`**. Renaming a pinned item automatically migrates its pin and usage history to the new path.

### 6. Seamless Windows Key Replacement & Auto-Hide Taskbar Support
- **Solo `LWin` / `RWin` Interception:** Pressing and releasing the Windows key opens AltSearch instantly while suppressing the native Start Menu (`0xE8` key-mask technique). All native combos like **`Win+E`**, **`Win+R`**, **`Win+Shift+S`**, **`Win+V`**, and **`Win+Tab`** pass straight through untouched!
- **`Alt + Space` Fallback:** Always available alongside the Windows key.
- **Auto-Hide Taskbar Peek:** If you use Windows 11's auto-hide taskbar, tapping the **Windows key** cleanly reveals your taskbar along with AltSearch (without resizing or reflowing any open windows) and lets it slide back down when you close AltSearch via `Esc` or `Win`.

### 7. Native Fluent Acrylic UI & Power Actions
- **Action Buttons on Every Row:** **`Open Folder`** (reveals and selects the item in File Explorer) and **`Properties`** (compact dropdown menu — no redundant right-click clutter).
- **Rich `Properties` Menu:**
  - `Open` · `Pin to Top` / `Unpin from Top`
  - **`Open with...`** (opens native Windows `SHOpenWithDialog` on a background STA thread)
  - **`Run as Administrator`** (eligible apps, installers, `.lnk` targets, `.bat`/`.cmd`/`.ps1` scripts via UAC `runas`)
  - **`Rename`** (clean inline Fluent Rename modal with extension protection and safe guards against renaming system/virtual items)
  - `Copy Full Path` · `Copy Name` · Native Windows `Properties` dialog
- **Polished Text Editing:** Full mouse click, click-drag selection, `Shift+Click`, double-click word selection, triple-click select-all, `Ctrl+A/C/V/X`, `Ctrl+Left/Right/Backspace` in both Search and Rename boxes.
- **Automatic Dark/Light Theme + Windows Accent Sync** (with instant top-bar theme toggle `☀`/`☾`) and automatic **Windows Startup** registration (`Run` + `StartupApproved`) so pressing `Win` right after boot already works instantaneously.

---

## 🛠 Under the Hood (Backend Engineering)

A look at the systems running silently behind the scenes in Rust so AltSearch feels instantaneous:

1. **Dual-Tier Whole-System Indexer ([`scanner.rs`](src/scanner.rs)):**
   - **NTFS MFT / USN Fast Path:** When running elevated, reads fixed NTFS volumes directly via **`FSCTL_QUERY_USN_JOURNAL`** + **`FSCTL_ENUM_USN_DATA`**, rebuilding parent-child directory trees directly from File Reference Numbers (FRNs) without recursive folder walks.
   - **Parallel Win32 Traversal Fallback:** On standard user sessions (no admin required), runs a multi-threaded work-queue traversal using `FindFirstFileExW` with `FindExInfoBasic` and `FIND_FIRST_EX_LARGE_FETCH`, skipping noisy `WinSxS`/`node_modules`/`.git` bloat appropriately while marking priority directories first.
2. **Flat Cache-Friendly Memory Arena ([`index.rs`](src/index.rs)):**
   - Zero-per-file `PathBuf` heap allocations during search. Names, pre-lowercased names, and directory nodes are packed into contiguous UTF-8 byte slabs with compact `u32` parent links (`ArenaIndex`).
   - Binary disk cache (`%LOCALAPPDATA%\AltSearch\index.bin`) deserialized via single-pass `ByteCursor` bulk slices (`O(1)` per slab), plus a **350 ms deferred background refresh** so opening AltSearch is never blocked by disk rescans.
3. **Real-Time Filesystem Watcher ([`scanner.rs`](src/scanner.rs)):**
   - Monitors fixed drives live with **`ReadDirectoryChangesW`** (`FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME`), batching renames, additions, and deletions incrementally into fresh `Arc<ArenaIndex>` snapshots without locking out active searches.
4. **Generation-Token Keystroke Coalescing ([`search.rs`](src/search.rs)):**
   - Every keystroke increments an **`AtomicU64` generation token**. Worker chunks check `cancel_gen` during Rayon scans — older in-flight searches abort immediately when you keep typing, eliminating typing lag.
5. **Zero-Allocation Fuzzy Bitmask Filter + Stack DP ([`search.rs`](src/search.rs)):**
   - Exact searches run `memchr::memmem` SIMD scanning. When typos occur, each candidate filename is rejected in nanoseconds via a **32-bit ASCII character bitmask lower bound** (`(q_mask & !name_mask).count_ones() > max_dist`), and survivors run a **3-row stack-allocated `[u8; 64]` Damerau-Levenshtein (OSA)** automaton with early row-minimum abort.
6. **Hardware-Accelerated GPU UI Pipeline ([`renderer.rs`](src/renderer.rs), [`window.rs`](src/window.rs)):**
   - Built directly on **DXGI SwapChain + Direct3D 11 + Direct2D 1.1 + DirectComposition + DirectWrite**, using `WS_EX_NOREDIRECTIONBITMAP` for tear-free, glass-crisp transparency, smooth lerp scrolling, viewport-clipped hit-testing (`clip_rect`), and Per-Monitor DPI v2 scaling.
   - **Auto-Hide Taskbar Synchronization:** Temporarily binds `GWLP_HWNDPARENT` to the active monitor's taskbar (`Shell_TrayWnd` / `Shell_SecondaryTrayWnd`) with `SendMessageTimeoutW` + settle-window bounce guard (`is_taskbar_focus_bounce`) so Explorer's taskbar reveal never triggers an accidental `WM_ACTIVATE(WA_INACTIVE)` dismiss.
7. **Asynchronous COM Shell Icon Pipeline ([`icons.rs`](src/icons.rs)):**
   - Dedicated STA background worker extracts shell icons via `SHGetFileInfoW`, converts DIBs into premultiplied BGRA bitmaps, caches up to **1,024 icons** in memory, and refreshes UI rows via `WM_APP_ICON_READY` without stalling the UI thread.
8. **Pure-Rust COFF Resource Compiler ([`build.rs`](build.rs)):**
   - Generates a valid AMD64 COFF `.rsrc` object file (`RT_ICON`, `RT_GROUP_ICON`, `RT_MANIFEST`) directly in Rust — **no Windows SDK `rc.exe` or `windres.exe` needed** to compile the app icon and manifest.
9. **Single-Instance & UIPI Cross-Integrity Guard ([`main.rs`](src/main.rs), [`window.rs`](src/window.rs)):**
   - Enforces a single background resident via `Local\AltSearch_SingleInstance_Mutex`, allows non-admin toggles to reach elevated instances via `ChangeWindowMessageFilterEx(WM_APP_TOGGLE_FLYOUT, MSGFLT_ALLOW)`, and supports clean `--relaunch` handoff.

---

## 📦 Quick Start & Download

### Option 1 — Run Immediately (No Install Required)
1. Download or grab [`AltSearch.exe`](AltSearch.exe) straight from this repository (`~1.04 MB`, standalone portable executable).
2. Double-click **`AltSearch.exe`**.
   - On launch, AltSearch indexes your drives in the background, opens immediately, and registers itself in Windows Startup (`--background`) so it stays ready whenever you press the **Windows key** or **`Alt + Space`**.
   - Click the **`⏻`** button in the bottom-left footer anytime to shut it down completely.

> **Local Storage Only (Zero Telemetry):**
> AltSearch stores only three local files inside `%LOCALAPPDATA%\AltSearch\`:
> - `index.bin` — fast binary filesystem snapshot cache
> - `usage.txt` — your local frecency launch counts & pinned items
> - `rates.txt` — cached exchange rates (refreshed asynchronously via WinHTTP when querying currencies)

<div align="center">
  <img src="assets/altsearch_preview.png" alt="AltSearch Fluent App Icon" width="420" />
</div>

---

## 🔨 Build `.exe` from Source

AltSearch compiles cleanly on standard Windows without needing external resource tools (`rc.exe` is not required thanks to [`build.rs`](build.rs)).

### Prerequisites
- **OS:** Windows 10 or Windows 11 (x64)
- **Toolchain:** [Rust (`rustup` + `cargo`)](https://rustup.rs/) with either the `stable-x86_64-pc-windows-msvc` or `stable-x86_64-pc-windows-gnu` toolchain

### Build Steps
```powershell
# 1. Clone the repository
git clone https://github.com/funnyoldmonkey/altsearch.git
cd altsearch

# 2. Run the full unit test suite (20 tests, including 200k-entry speed benchmarks)
cargo test

# 3. Compile the optimized single-binary release executable (~1.04 MB)
cargo build --release

# 4. Run the automated GUI & search smoke test (exits 0 on pass)
.\target\release\AltSearch.exe --smoke-test

# 5. Copy your standalone executable wherever you want (or update root AltSearch.exe)
Copy-Item .\target\release\AltSearch.exe .\AltSearch.exe -Force
```

> **Release Optimization Profile (`Cargo.toml`):**
> `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`, producing a single dependency-free `AltSearch.exe`.

---

## ⌨️ Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| **`Win`** (tap) / **`Alt + Space`** | Toggle AltSearch flyout |
| **`Type anything`** | Instant literal, semantic, fuzzy, path, math, unit, or currency search |
| **`↑`** / **`↓`** / **`PgUp`** / **`PgDn`** | Navigate results |
| **`Tab`** / **`Shift + Tab`** | Cycle category filter pills forward / backward |
| **`Enter`** | Open selected item (or copy Calculator / Conversion answer & hide) |
| **`Ctrl + Enter`** | Reveal selected item in File Explorer (`Open Folder`) |
| **`Ctrl + C`** | Copy selected item's full path (or selected text when text is highlighted) |
| **`Ctrl + A` / `X` / `V`** | Select all / Cut / Paste in Search or Rename input |
| **`Ctrl + Left` / `Right` / `Backspace`** | Word-by-word navigation and deletion |
| **`Esc`** | Cancel Rename → Clear query/filter → Hide AltSearch |

---

## 📁 Project Architecture

```text
altsearch/
├── AltSearch.exe              # Ready-to-run standalone Windows x64 binary (~1.04 MB)
├── Cargo.toml / Cargo.lock    # Dependencies (windows 0.58, memchr, rayon) & release profile
├── build.rs                   # Pure-Rust COFF .rsrc compiler (icon + Per-Monitor DPI v2 manifest)
├── assets/                    # App icon + README showcase graphics
├── scripts/generate_icon.py   # Multi-resolution Fluent icon generator
└── src/
    ├── main.rs                # Entry point, single-instance mutex, --background / --smoke-test
    ├── window.rs              # Win32 flyout, DWM Acrylic/Mica, auto-hide taskbar peek, input handling
    ├── win_hook.rs            # WH_KEYBOARD_LL solo Win-key hook + 0xE8 Start Menu suppression
    ├── renderer.rs            # Direct2D + DirectWrite + DirectComposition hardware renderer
    ├── theme.rs               # Windows Light/Dark detection & system accent palette sync
    ├── scanner.rs             # NTFS MFT/USN + parallel FindFirstFileExW + ReadDirectoryChangesW watcher
    ├── index.rs               # Contiguous flat ArenaIndex + binary ByteCursor disk cache
    ├── search.rs              # SIMD literal + keystroke coalescing + Damerau-Levenshtein fuzzy engine
    ├── semantic.rs            # Offline natural-language & Windows Settings semantic matcher
    ├── calc.rs                # Inline math evaluator, 8 unit categories, 40+ WinHTTP currencies
    ├── frecency.rs            # Persistent exponential time-decay ranking & Pinned Favorites
    ├── icons.rs               # Async STA COM SHGetFileInfoW icon extractor & 1024-entry cache
    ├── actions.rs             # Open, Run as Admin, Open With, Open Folder, Fluent Rename, Startup
    └── model.rs               # Entry flags, 9 smart categories, and hit models
```

---

## 🤝 Contributing

Contributions, bug reports, performance benchmarks, and feature ideas are welcome!
1. Fork the repository
2. Create your feature branch (`git checkout -b feat/my-improvement`)
3. Run `cargo test` and `.\target\release\AltSearch.exe --smoke-test`
4. Open a Pull Request

---

## 📄 License & Credits

- Released under the **[MIT License](LICENSE)** — free to use, modify, and redistribute.
- Built by **Jall Fiel**
- Architected & developed with **Antigravity Orchestrator (`Gemini 4 Neon High`)**
