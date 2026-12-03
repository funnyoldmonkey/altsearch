//! Hardware-accelerated Direct2D + DirectWrite + DirectComposition Fluent UI renderer.

use std::collections::HashMap;
use std::time::Instant;

use windows::core::{w, Interface, Result as WinResult, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory,
    ID2D1Factory1, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_LINE_JOIN_ROUND,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteInlineObject,
    IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_HIT_TEST_METRICS,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_RANGE, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

use crate::calc::CalcAnswer;
use crate::icons::{IconBitmap, IconCache};
use crate::model::{Category, EntryFlags, SearchHit, SearchResults};
use crate::scanner::ScanStatus;
use crate::theme::{Rgba, ThemePalette};

const SEARCH_BOX_Y: f32 = 16.0;
const SEARCH_BOX_H: f32 = 36.0;
const PILLS_Y: f32 = 62.0;
const PILLS_H: f32 = 30.0;
const LIST_TOP_Y: f32 = 102.0;
const FOOTER_H: f32 = 46.0;
const H_PAD: f32 = 20.0;

const CALC_ROW_H: f32 = 64.0;
const HEADER_ROW_H: f32 = 30.0;
const HIT_ROW_H: f32 = 54.0;
const SHOW_MORE_ROW_H: f32 = 34.0;

#[derive(Debug, Clone)]
pub enum DisplayRow {
    CalcResult(CalcAnswer),
    PinnedHeader {
        count: usize,
    },
    SectionHeader {
        category: Category,
        total_matches: usize,
    },
    Hit(SearchHit),
    ShowMore {
        category: Category,
        remaining: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    ThemeBtn,
    RescanBtn,
    QuitBtn,
    SearchBox,
    ClearBtn,
    SemanticBtn,
    CategoryPill(Option<Category>),
    ResultRow(usize),
    RowRevealBtn(usize),
    RowPropertiesBtn(usize),
    ShowMoreRow(Category),
    ScrollbarTrack,
    ScrollbarThumb,
    RenameBackdrop,
    RenameCard,
    RenameInput,
    RenameConfirmBtn,
    RenameCancelBtn,
}

#[derive(Debug, Clone)]
pub struct RenameState {
    pub full_path: String,
    pub parent_display: String,
    pub is_dir: bool,
    pub hidden_ext: Option<String>,
    pub text: String,
    pub caret_byte: usize,
    pub sel_anchor_byte: Option<usize>,
    pub error: Option<String>,
}

pub struct UiState {
    pub query: String,
    pub caret_byte: usize,
    pub sel_anchor_byte: Option<usize>,
    pub active_filter: Option<Category>,
    pub semantic_mode: bool,
    pub results: SearchResults,
    pub flat_rows: Vec<DisplayRow>,
    pub row_y_offsets: Vec<(f32, f32)>,
    pub content_height: f32,
    pub selected_row: Option<usize>,
    pub scroll_y: f32,
    pub target_scroll_y: f32,
    pub last_scroll_tick: Instant,
    pub scroll_animating: bool,
    pub max_scroll: f32,
    pub dragging_scrollbar: bool,
    pub drag_start_y: f32,
    pub drag_start_scroll: f32,
    pub hovered: Option<HitTarget>,
    pub caret_visible: bool,
    pub scan_status: ScanStatus,
    pub force_dark: Option<bool>,
    pub mica_supported: bool,
    pub toast: Option<(String, Instant)>,
    pub hit_regions: Vec<(D2D_RECT_F, HitTarget)>,
    pub search_text_rect: D2D_RECT_F,
    pub rename_text_rect: D2D_RECT_F,
    pub rename: Option<RenameState>,
    pub list_viewport: D2D_RECT_F,
}

impl UiState {
    pub fn new(scan_status: ScanStatus, mica_supported: bool) -> Self {
        Self {
            query: String::new(),
            caret_byte: 0,
            sel_anchor_byte: None,
            active_filter: None,
            semantic_mode: true,
            results: SearchResults::empty(0),
            flat_rows: Vec::new(),
            row_y_offsets: Vec::new(),
            content_height: 0.0,
            selected_row: None,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            last_scroll_tick: Instant::now(),
            scroll_animating: false,
            max_scroll: 0.0,
            dragging_scrollbar: false,
            drag_start_y: 0.0,
            drag_start_scroll: 0.0,
            hovered: None,
            caret_visible: true,
            scan_status,
            force_dark: None,
            mica_supported,
            toast: None,
            hit_regions: Vec::with_capacity(64),
            search_text_rect: D2D_RECT_F::default(),
            rename_text_rect: D2D_RECT_F::default(),
            rename: None,
            list_viewport: D2D_RECT_F::default(),
        }
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub fn rebuild_flat_rows(&mut self, keep_selection: bool) {
        self.flat_rows.clear();
        self.row_y_offsets.clear();

        if let Some(ref ans) = self.results.calc {
            self.flat_rows.push(DisplayRow::CalcResult(ans.clone()));
        }

        if self.results.filter.is_some() {
            for hit in &self.results.flat_hits {
                self.flat_rows.push(DisplayRow::Hit(hit.clone()));
            }
        } else {
            if !self.results.pinned_hits.is_empty() {
                self.flat_rows.push(DisplayRow::PinnedHeader {
                    count: self.results.pinned_hits.len(),
                });
                for hit in &self.results.pinned_hits {
                    self.flat_rows.push(DisplayRow::Hit(hit.clone()));
                }
            }
            for group in &self.results.groups {
                self.flat_rows.push(DisplayRow::SectionHeader {
                    category: group.category,
                    total_matches: group.total_matches,
                });
                for hit in &group.hits {
                    self.flat_rows.push(DisplayRow::Hit(hit.clone()));
                }
                if group.total_matches > group.hits.len() {
                    self.flat_rows.push(DisplayRow::ShowMore {
                        category: group.category,
                        remaining: group.total_matches - group.hits.len(),
                    });
                }
            }
        }

        let mut y = 0.0f32;
        for row in &self.flat_rows {
            let h = match row {
                DisplayRow::CalcResult(_) => CALC_ROW_H,
                DisplayRow::PinnedHeader { .. } | DisplayRow::SectionHeader { .. } => HEADER_ROW_H,
                DisplayRow::Hit(_) => HIT_ROW_H,
                DisplayRow::ShowMore { .. } => SHOW_MORE_ROW_H,
            };
            self.row_y_offsets.push((y, h));
            y += h;
        }
        self.content_height = y;

        let is_selectable =
            |r: &DisplayRow| matches!(r, DisplayRow::CalcResult(_) | DisplayRow::Hit(_));

        if !keep_selection {
            self.scroll_y = 0.0;
            self.target_scroll_y = 0.0;
            self.scroll_animating = false;
            self.selected_row = self.flat_rows.iter().position(is_selectable);
        } else if let Some(sel) = self.selected_row {
            if sel >= self.flat_rows.len()
                || matches!(
                    self.flat_rows.get(sel),
                    Some(DisplayRow::SectionHeader { .. } | DisplayRow::PinnedHeader { .. })
                        | None
                )
            {
                self.selected_row = self.flat_rows.iter().position(is_selectable);
            }
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .flat_rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r {
                DisplayRow::CalcResult(_) | DisplayRow::Hit(_) | DisplayRow::ShowMore { .. } => {
                    Some(i)
                }
                DisplayRow::SectionHeader { .. } | DisplayRow::PinnedHeader { .. } => None,
            })
            .collect();
        if selectable.is_empty() {
            self.selected_row = None;
            return;
        }

        let next_idx = match self.selected_row {
            Some(cur) => {
                let pos = selectable.iter().position(|&x| x == cur).unwrap_or(0) as isize;
                let clamped = (pos + delta).clamp(0, (selectable.len() - 1) as isize) as usize;
                selectable[clamped]
            }
            None => selectable[0],
        };
        self.selected_row = Some(next_idx);
        self.ensure_row_visible(next_idx);
    }

    pub fn ensure_row_visible(&mut self, row_idx: usize) {
        let Some(&(y, h)) = self.row_y_offsets.get(row_idx) else {
            return;
        };
        let view_h = (self.list_viewport.bottom - self.list_viewport.top).max(1.0);
        // Include preceding section header if first item in group
        let top_y = if row_idx > 0
            && matches!(
                self.flat_rows.get(row_idx - 1),
                Some(DisplayRow::SectionHeader { .. } | DisplayRow::PinnedHeader { .. })
            )
        {
            self.row_y_offsets[row_idx - 1].0
        } else {
            y
        };
        let mut next_target = self.target_scroll_y;
        if top_y < next_target {
            next_target = top_y;
        } else if y + h > next_target + view_h {
            next_target = (y + h - view_h).max(0.0);
        }
        self.target_scroll_y = next_target.clamp(0.0, self.max_scroll);
    }

    pub fn step_smooth_scroll(&mut self) -> bool {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_scroll_tick)
            .as_secs_f32()
            .clamp(0.001, 0.05);
        self.last_scroll_tick = now;

        self.target_scroll_y = self.target_scroll_y.clamp(0.0, self.max_scroll);
        let diff = self.target_scroll_y - self.scroll_y;
        if diff.abs() < 0.4 {
            self.scroll_y = self.target_scroll_y;
            self.scroll_animating = false;
            return false;
        }

        let alpha = 1.0 - (-26.0 * dt).exp();
        self.scroll_y = (self.scroll_y + diff * alpha).clamp(0.0, self.max_scroll);
        self.scroll_animating = true;
        true
    }

    pub fn selected_hit(&self) -> Option<&SearchHit> {
        let idx = self.selected_row?;
        match self.flat_rows.get(idx)? {
            DisplayRow::Hit(h) => Some(h),
            _ => None,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitTarget> {
        // Check in reverse paint order so overlaid buttons win over parent rows.
        for (rect, target) in self.hit_regions.iter().rev() {
            if x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom {
                return Some(*target);
            }
        }
        None
    }
}

pub struct Renderer {
    _d3d_device: ID3D11Device,
    _dxgi_device: IDXGIDevice,
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    d2d_ctx: ID2D1DeviceContext,
    swap_chain: IDXGISwapChain1,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
    dwrite: IDWriteFactory,
    target_bmp: Option<ID2D1Bitmap1>,
    round_stroke: ID2D1StrokeStyle,

    fmt_titlebar: IDWriteTextFormat,
    fmt_search: IDWriteTextFormat,
    fmt_pill: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_item_name: IDWriteTextFormat,
    fmt_item_path_italic: IDWriteTextFormat,
    fmt_badge: IDWriteTextFormat,
    fmt_footer: IDWriteTextFormat,
    fmt_center_msg: IDWriteTextFormat,

    icon_bitmaps: HashMap<String, ID2D1Bitmap1>,
    dpi: f32,
    width_px: u32,
    height_px: u32,
}

impl Renderer {
    pub fn new(hwnd: HWND, width_px: u32, height_px: u32, dpi: f32) -> WinResult<Self> {
        let d3d_device = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device.cast()?;
        let dxgi_adapter = unsafe { dxgi_device.GetAdapter()? };
        let dxgi_factory: IDXGIFactory2 = unsafe { dxgi_adapter.GetParent()? };

        let d2d_factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device)? };
        let d2d_ctx = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)? };
        unsafe {
            d2d_ctx.SetDpi(dpi, dpi);
        }

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width_px.max(1),
            Height: height_px.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };
        let swap_chain =
            unsafe { dxgi_factory.CreateSwapChainForComposition(&dxgi_device, &sc_desc, None)? };

        let dcomp_device: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi_device)? };
        let dcomp_target = unsafe { dcomp_device.CreateTargetForHwnd(hwnd, true)? };
        let dcomp_visual = unsafe { dcomp_device.CreateVisual()? };
        unsafe {
            dcomp_visual.SetContent(&swap_chain)?;
            dcomp_target.SetRoot(&dcomp_visual)?;
            dcomp_device.Commit()?;
        }

        let dwrite: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };

        let mut font_col: Option<IDWriteFontCollection> = None;
        let _ = unsafe { dwrite.GetSystemFontCollection(&mut font_col, false) };
        let font_ui = pick_font_family(font_col.as_ref(), &["Segoe UI Variable Text", "Segoe UI"]);
        let font_display =
            pick_font_family(font_col.as_ref(), &["Segoe UI Variable Display", "Segoe UI"]);

        let fmt_titlebar = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            12.5,
            false,
        )?;
        let fmt_search = create_text_format(
            &dwrite,
            &font_display,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            14.5,
            false,
        )?;
        let fmt_pill = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            11.5,
            false,
        )?;
        let fmt_section = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            11.0,
            false,
        )?;
        let fmt_item_name = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            13.5,
            true,
        )?;
        let fmt_item_path_italic = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_ITALIC,
            11.2,
            true,
        )?;
        let fmt_badge = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            11.0,
            false,
        )?;
        let fmt_footer = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            11.0,
            true,
        )?;
        let fmt_center_msg = create_text_format(
            &dwrite,
            &font_ui,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            13.5,
            false,
        )?;
        unsafe {
            let _ = fmt_center_msg.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        }

        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            ..Default::default()
        };
        let round_stroke =
            unsafe { ID2D1Factory::CreateStrokeStyle(&d2d_factory, &stroke_props, None)? };

        let mut renderer = Self {
            _d3d_device: d3d_device,
            _dxgi_device: dxgi_device,
            _d2d_factory: d2d_factory,
            _d2d_device: d2d_device,
            d2d_ctx,
            swap_chain,
            dcomp_device,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
            dwrite,
            target_bmp: None,
            round_stroke,
            fmt_titlebar,
            fmt_search,
            fmt_pill,
            fmt_section,
            fmt_item_name,
            fmt_item_path_italic,
            fmt_badge,
            fmt_footer,
            fmt_center_msg,
            icon_bitmaps: HashMap::with_capacity(256),
            dpi,
            width_px: width_px.max(1),
            height_px: height_px.max(1),
        };
        renderer.bind_target()?;
        Ok(renderer)
    }

    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi: f32) -> WinResult<()> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        if w == self.width_px && h == self.height_px && (dpi - self.dpi).abs() < 0.1 {
            return Ok(());
        }
        self.width_px = w;
        self.height_px = h;
        self.dpi = dpi;
        unsafe {
            self.d2d_ctx.SetTarget(None);
        }
        self.target_bmp = None;
        unsafe {
            self.swap_chain.ResizeBuffers(
                2,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            self.d2d_ctx.SetDpi(dpi, dpi);
        }
        self.bind_target()?;
        Ok(())
    }

    fn bind_target(&mut self) -> WinResult<()> {
        let surface: IDXGISurface = unsafe { self.swap_chain.GetBuffer(0)? };
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: self.dpi,
            dpiY: self.dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let bmp = unsafe { self.d2d_ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))? };
        unsafe {
            self.d2d_ctx.SetTarget(&bmp);
        }
        self.target_bmp = Some(bmp);
        Ok(())
    }

    fn hit_test_text_caret(
        &self,
        text: &str,
        r: D2D_RECT_F,
        fmt: &IDWriteTextFormat,
        x_dip: f32,
    ) -> usize {
        if text.is_empty() || x_dip <= r.left {
            return 0;
        }
        let max_w = (r.right - r.left).max(20.0);
        let max_h = (r.bottom - r.top).max(20.0);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = (unsafe { self.dwrite.CreateTextLayout(&wide, fmt, max_w, max_h) })
        else {
            return text.len();
        };

        let mut is_trailing = false.into();
        let mut is_inside = false.into();
        let mut metrics = DWRITE_HIT_TEST_METRICS::default();
        let rel_x = (x_dip - r.left).max(0.0);
        let rel_y = (max_h * 0.5).max(0.0);
        if unsafe {
            layout.HitTestPoint(rel_x, rel_y, &mut is_trailing, &mut is_inside, &mut metrics)
        }
        .is_ok()
        {
            let mut u16_pos = metrics.textPosition as usize;
            if is_trailing.as_bool() {
                u16_pos = u16_pos.saturating_add(metrics.length as usize);
            }
            return utf16_offset_to_utf8(text, u16_pos);
        }
        text.len()
    }

    /// Maps a click point inside the search input box to a UTF-8 byte index in `query`.
    pub fn hit_test_search_caret(&self, state: &UiState, x_dip: f32) -> usize {
        self.hit_test_text_caret(&state.query, state.search_text_rect, &self.fmt_search, x_dip)
    }

    /// Maps a click point inside the rename input box to a UTF-8 byte index in `rename.text`.
    pub fn hit_test_rename_caret(&self, state: &UiState, x_dip: f32) -> usize {
        let Some(ref ren) = state.rename else {
            return 0;
        };
        self.hit_test_text_caret(&ren.text, state.rename_text_rect, &self.fmt_item_name, x_dip)
    }

    pub fn render(
        &mut self,
        state: &mut UiState,
        palette: &ThemePalette,
        icons: &IconCache,
    ) -> WinResult<()> {
        let scale = self.dpi / 96.0;
        let w = self.width_px as f32 / scale;
        let h = self.height_px as f32 / scale;

        state.hit_regions.clear();

        let rt: ID2D1RenderTarget = self.d2d_ctx.cast()?;
        let brush = |c: Rgba| -> WinResult<ID2D1SolidColorBrush> {
            unsafe { rt.CreateSolidColorBrush(&c.to_d2d(), None) }
        };

        unsafe {
            self.d2d_ctx.BeginDraw();
            let clear = if state.mica_supported {
                let c = palette.backdrop_overlay;
                windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
                    r: c.r * c.a,
                    g: c.g * c.a,
                    b: c.b * c.a,
                    a: c.a,
                }
            } else {
                palette.solid_fallback_bg.to_d2d()
            };
            self.d2d_ctx.Clear(Some(&clear));
        }

        // 1. Top Search Bar (Start-Menu pill style)
        self.draw_search_bar(state, palette, w, &brush)?;

        // 2. Category Filter Pills
        self.draw_category_pills(state, palette, w, &brush)?;

        // 3. Results List (6px breathing room above footer)
        let list_bottom = (h - FOOTER_H - 6.0).max(LIST_TOP_Y + 40.0);
        state.list_viewport = rect(H_PAD, LIST_TOP_Y, w - H_PAD, list_bottom);
        let view_h = (state.list_viewport.bottom - state.list_viewport.top).max(1.0);
        state.max_scroll = (state.content_height - view_h).max(0.0);
        state.scroll_y = state.scroll_y.clamp(0.0, state.max_scroll);
        state.target_scroll_y = state.target_scroll_y.clamp(0.0, state.max_scroll);

        self.draw_results_list(state, palette, icons, &brush)?;

        // 4. Start-Menu-style Footer Bar
        self.draw_footer(state, palette, w, h, &brush)?;

        // 5. Optional Rename Modal Overlay (intercepts all clicks above list/pills/footer)
        if state.rename.is_some() {
            self.draw_rename_modal(state, palette, w, h, &brush)?;
        }

        // 6. Crisp 1px outer flyout border
        let frame_b = brush(palette.frame_border)?;
        unsafe {
            self.d2d_ctx.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rect(0.5, 0.5, w - 0.5, h - 0.5),
                    radiusX: 8.0,
                    radiusY: 8.0,
                },
                &frame_b,
                1.0,
                None,
            );
            self.d2d_ctx.EndDraw(None, None)?;
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            let _ = self.dcomp_device.Commit();
        }
        Ok(())
    }

    fn draw_search_bar(
        &self,
        state: &mut UiState,
        palette: &ThemePalette,
        w: f32,
        brush: &impl Fn(Rgba) -> WinResult<ID2D1SolidColorBrush>,
    ) -> WinResult<()> {
        let ctx = &self.d2d_ctx;
        let box_r = rect(H_PAD, SEARCH_BOX_Y, w - H_PAD, SEARCH_BOX_Y + SEARCH_BOX_H);
        state.hit_regions.push((box_r, HitTarget::SearchBox));

        let bg_b = brush(palette.surface_card)?;
        let border_b = brush(palette.surface_card_border)?;
        let text_b = brush(palette.text_primary)?;
        let muted_b = brush(palette.text_secondary)?;
        let placeholder_b = brush(palette.text_path_faded)?;
        let sel_b = brush(palette.accent.with_alpha(if palette.is_dark { 0.38 } else { 0.28 }))?;
        let accent_b = brush(palette.accent)?;
        let accent_soft_b = brush(palette.accent_soft)?;
        let accent_text_b = brush(palette.accent_text)?;
        let pill_bg_b = brush(palette.surface_pill)?;
        let hover_b = brush(palette.surface_pill_hover)?;

        unsafe {
            let radius = SEARCH_BOX_H * 0.5;
            let rr = D2D1_ROUNDED_RECT {
                rect: box_r,
                radiusX: radius,
                radiusY: radius,
            };
            ctx.FillRoundedRectangle(&rr, &bg_b);
            ctx.DrawRoundedRectangle(&rr, &border_b, 1.0, None);
        }

        // Magnifying glass vector inside pill search bar
        let cx = box_r.left + 21.0;
        let cy = (box_r.top + box_r.bottom) * 0.5 - 0.5;
        unsafe {
            ctx.DrawEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy },
                    radiusX: 5.5,
                    radiusY: 5.5,
                },
                &accent_b,
                1.6,
                None,
            );
            ctx.DrawLine(
                D2D_POINT_2F {
                    x: cx + 3.9,
                    y: cy + 3.9,
                },
                D2D_POINT_2F {
                    x: cx + 7.8,
                    y: cy + 7.8,
                },
                &accent_b,
                1.8,
                Some(&self.round_stroke),
            );
        }

        // Right-side Semantic toggle pill, latency/match badge, & Clear button
        let sem_label = "Semantic";
        let sem_tw = measure_text_width(&self.dwrite, sem_label, &self.fmt_badge);
        let sem_w = (sem_tw + 28.0).ceil();
        let sem_r = rect(
            box_r.right - 6.0 - sem_w,
            box_r.top + 6.0,
            box_r.right - 6.0,
            box_r.bottom - 6.0,
        );
        state.hit_regions.push((sem_r, HitTarget::SemanticBtn));

        let sem_hovered = state.hovered == Some(HitTarget::SemanticBtn);
        let sem_bg = if state.semantic_mode {
            &accent_soft_b
        } else if sem_hovered {
            &hover_b
        } else {
            &pill_bg_b
        };
        fill_rounded(ctx, sem_r, 12.0, sem_bg);
        if state.semantic_mode {
            let sem_border_b = brush(palette.accent.with_alpha(0.65))?;
            unsafe {
                ctx.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: sem_r,
                        radiusX: 12.0,
                        radiusY: 12.0,
                    },
                    &sem_border_b,
                    1.0,
                    None,
                );
            }
        }
        let sem_fg = if state.semantic_mode {
            &accent_text_b
        } else if sem_hovered {
            &text_b
        } else {
            &muted_b
        };
        draw_sparkle_icon(
            ctx,
            sem_r.left + 12.0,
            (sem_r.top + sem_r.bottom) * 0.5,
            if state.semantic_mode { &accent_b } else { sem_fg },
            &self.round_stroke,
        );
        draw_text_simple(
            ctx,
            sem_label,
            &self.fmt_badge,
            rect(sem_r.left + 20.0, sem_r.top, sem_r.right - 6.0, sem_r.bottom),
            sem_fg,
        );

        let mut right_limit = sem_r.left - 8.0;
        if !state.query.is_empty() {
            let clr_r = rect(right_limit - 24.0, box_r.top + 7.0, right_limit, box_r.bottom - 7.0);
            state.hit_regions.push((clr_r, HitTarget::ClearBtn));
            if state.hovered == Some(HitTarget::ClearBtn) {
                fill_rounded(ctx, clr_r, 6.0, &hover_b);
            }
            let xmid = (clr_r.left + clr_r.right) * 0.5;
            let ymid = (clr_r.top + clr_r.bottom) * 0.5;
            unsafe {
                ctx.DrawLine(
                    D2D_POINT_2F { x: xmid - 4.0, y: ymid - 4.0 },
                    D2D_POINT_2F { x: xmid + 4.0, y: ymid + 4.0 },
                    &muted_b,
                    1.4,
                    Some(&self.round_stroke),
                );
                ctx.DrawLine(
                    D2D_POINT_2F { x: xmid + 4.0, y: ymid - 4.0 },
                    D2D_POINT_2F { x: xmid - 4.0, y: ymid + 4.0 },
                    &muted_b,
                    1.4,
                    Some(&self.round_stroke),
                );
            }
            right_limit = clr_r.left - 8.0;

            let ms = state.results.elapsed_us as f32 / 1000.0;
            let stat = format!(
                "{} matches · {:.1} ms",
                format_thousands(state.results.total_matches),
                ms
            );
            let stat_w = measure_text_width(&self.dwrite, &stat, &self.fmt_badge);
            if right_limit - stat_w > box_r.left + 120.0 {
                draw_text_simple(
                    ctx,
                    &stat,
                    &self.fmt_badge,
                    rect(right_limit - stat_w, box_r.top, right_limit, box_r.bottom),
                    &muted_b,
                );
                right_limit -= stat_w + 10.0;
            }
        }

        let text_r = rect(box_r.left + 42.0, box_r.top, right_limit, box_r.bottom);
        state.search_text_rect = text_r;
        let max_w = (text_r.right - text_r.left).max(20.0);
        let max_h = (text_r.bottom - text_r.top).max(20.0);

        if state.query.is_empty() {
            let placeholder = if state.semantic_mode {
                "Search files, folders, apps, or describe what you need..."
            } else {
                "Search files, folders, apps, and settings..."
            };
            draw_text_simple(
                ctx,
                placeholder,
                &self.fmt_search,
                text_r,
                &placeholder_b,
            );
            if state.caret_visible {
                unsafe {
                    ctx.DrawLine(
                        D2D_POINT_2F {
                            x: text_r.left + 1.0,
                            y: text_r.top + 9.0,
                        },
                        D2D_POINT_2F {
                            x: text_r.left + 1.0,
                            y: text_r.bottom - 9.0,
                        },
                        &accent_b,
                        1.6,
                        None,
                    );
                }
            }
        } else {
            let wide: Vec<u16> = state.query.encode_utf16().collect();
            if let Ok(layout) =
                unsafe { self.dwrite.CreateTextLayout(&wide, &self.fmt_search, max_w, max_h) }
            {
                // Selection highlight
                if let Some(anchor) = state.sel_anchor_byte {
                    let lo = anchor.min(state.caret_byte);
                    let hi = anchor.max(state.caret_byte);
                    if lo < hi {
                        let start_u16 = state.query[..lo].encode_utf16().count() as u32;
                        let len_u16 = state.query[lo..hi].encode_utf16().count() as u32;
                        let mut metrics = [DWRITE_HIT_TEST_METRICS::default(); 8];
                        let mut actual = 0u32;
                        unsafe {
                            let _ = layout.HitTestTextRange(
                                start_u16,
                                len_u16,
                                text_r.left,
                                text_r.top,
                                Some(&mut metrics),
                                &mut actual,
                            );
                            for m in metrics.iter().take(actual as usize) {
                                ctx.FillRectangle(
                                    &rect(
                                        m.left,
                                        text_r.top + 8.0,
                                        m.left + m.width,
                                        text_r.bottom - 8.0,
                                    ),
                                    &sel_b,
                                );
                            }
                        }
                    }
                }

                unsafe {
                    ctx.DrawTextLayout(
                        D2D_POINT_2F {
                            x: text_r.left,
                            y: text_r.top,
                        },
                        &layout,
                        &text_b,
                        windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }

                // Caret
                if state.caret_visible {
                    let caret_u16 =
                        state.query[..state.caret_byte.min(state.query.len())].encode_utf16().count()
                            as u32;
                    let mut cx_pos = 0.0f32;
                    let mut cy_pos = 0.0f32;
                    let mut hm = DWRITE_HIT_TEST_METRICS::default();
                    if unsafe {
                        layout.HitTestTextPosition(
                            caret_u16,
                            false,
                            &mut cx_pos,
                            &mut cy_pos,
                            &mut hm,
                        )
                    }
                    .is_ok()
                    {
                        let x_line = (text_r.left + cx_pos).min(text_r.right - 1.0);
                        unsafe {
                            ctx.DrawLine(
                                D2D_POINT_2F {
                                    x: x_line,
                                    y: text_r.top + 9.0,
                                },
                                D2D_POINT_2F {
                                    x: x_line,
                                    y: text_r.bottom - 9.0,
                                },
                                &accent_b,
                                1.6,
                                None,
                            );
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn draw_category_pills(
        &self,
        state: &mut UiState,
        palette: &ThemePalette,
        w: f32,
        brush: &impl Fn(Rgba) -> WinResult<ID2D1SolidColorBrush>,
    ) -> WinResult<()> {
        let ctx = &self.d2d_ctx;
        let pill_bg = brush(palette.surface_pill)?;
        let pill_hover = brush(palette.surface_pill_hover)?;
        let pill_active = brush(palette.accent_soft)?;
        let active_border = brush(palette.accent.with_alpha(0.55))?;
        let text_b = brush(palette.text_primary)?;
        let muted_b = brush(palette.text_secondary)?;
        let accent_text_b = brush(palette.accent_text)?;

        let mut x = H_PAD;
        let max_x = w - H_PAD;

        let all_count = state.results.total_matches;
        let mut items: Vec<(Option<Category>, String)> = Vec::with_capacity(Category::COUNT + 1);
        items.push((None, format!("All ({})", format_compact_count(all_count))));
        for cat in Category::ALL {
            let cnt = state.results.category_counts[cat as usize];
            if cnt > 0 || state.active_filter == Some(cat) {
                items.push((
                    Some(cat),
                    format!("{} ({})", cat.label(), format_compact_count(cnt)),
                ));
            }
        }

        for (cat_opt, label) in items {
            let tw = measure_text_width(&self.dwrite, &label, &self.fmt_pill);
            let pw = (tw + 20.0).ceil();
            if x + pw > max_x {
                break;
            }
            let pr = rect(x, PILLS_Y, x + pw, PILLS_Y + PILLS_H);
            let target = HitTarget::CategoryPill(cat_opt);
            state.hit_regions.push((pr, target));

            let is_active = state.active_filter == cat_opt;
            let is_hovered = state.hovered == Some(target);

            let bg = if is_active {
                &pill_active
            } else if is_hovered {
                &pill_hover
            } else {
                &pill_bg
            };
            fill_rounded(ctx, pr, 14.0, bg);
            if is_active {
                unsafe {
                    ctx.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: pr,
                            radiusX: 14.0,
                            radiusY: 14.0,
                        },
                        &active_border,
                        1.0,
                        None,
                    );
                }
            }

            let tb = if is_active {
                &accent_text_b
            } else if is_hovered {
                &text_b
            } else {
                &muted_b
            };
            draw_text_centered(ctx, &label, &self.fmt_pill, pr, tb);
            x += pw + 6.0;
        }

        Ok(())
    }

    fn draw_results_list(
        &mut self,
        state: &mut UiState,
        palette: &ThemePalette,
        icons: &IconCache,
        brush: &impl Fn(Rgba) -> WinResult<ID2D1SolidColorBrush>,
    ) -> WinResult<()> {
        let ctx = &self.d2d_ctx;
        let vp = state.list_viewport;

        let text_b = brush(palette.text_primary)?;
        let muted_b = brush(palette.text_secondary)?;
        let path_faded_b = brush(palette.text_path_faded)?;
        let sec_hdr_b = brush(palette.text_section_header)?;
        let divider_b = brush(palette.divider)?;
        let row_hover_b = brush(palette.row_hover)?;
        let row_sel_b = brush(palette.row_selected)?;
        let row_sel_border_b = brush(palette.row_selected_border)?;
        let accent_b = brush(palette.accent)?;
        let btn_bg_b = brush(palette.surface_pill_hover)?;
        let badge_b = brush(palette.badge_bg)?;

        if state.flat_rows.is_empty() {
            let msg = if state.query.is_empty() {
                "Indexing your system..."
            } else if state.semantic_mode {
                "No matching items found for that description."
            } else {
                "No matching files, folders, or apps found."
            };
            draw_text_centered(ctx, msg, &self.fmt_center_msg, vp, &muted_b);
            return Ok(());
        }

        unsafe {
            ctx.PushAxisAlignedClip(
                &vp,
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        let scale = self.dpi / 96.0;
        let scroll_snapped = (state.scroll_y * scale).round() / scale;
        let has_scrollbar = state.max_scroll > 0.5;
        let content_right = if has_scrollbar { vp.right - 12.0 } else { vp.right };
        let view_h = vp.bottom - vp.top;

        for idx in 0..state.flat_rows.len() {
            let (rel_y, row_h) = state.row_y_offsets[idx];
            let top = vp.top + rel_y - scroll_snapped;
            let bottom = top + row_h;
            if bottom < vp.top || top > vp.bottom {
                continue;
            }

            let row = state.flat_rows[idx].clone();
            match row {
                DisplayRow::CalcResult(ans) => {
                    let row_r = rect(vp.left, top + 3.0, content_right, bottom - 3.0);
                    let is_selected = state.selected_row == Some(idx);
                    let is_hovered = state.hovered == Some(HitTarget::ResultRow(idx));
                    if let Some(hr) = clip_rect(row_r, vp) {
                        state.hit_regions.push((hr, HitTarget::ResultRow(idx)));
                    }

                    let card_bg = if is_selected || is_hovered {
                        brush(palette.accent_soft)?
                    } else {
                        brush(palette.surface_card)?
                    };
                    let card_border = brush(palette.accent.with_alpha(if is_selected { 0.72 } else { 0.42 }))?;
                    fill_rounded(ctx, row_r, 9.0, &card_bg);
                    unsafe {
                        ctx.DrawRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: row_r,
                                radiusX: 9.0,
                                radiusY: 9.0,
                            },
                            &card_border,
                            1.0,
                            None,
                        );
                    }
                    if is_selected {
                        let ind_r = rect(
                            row_r.left + 2.0,
                            row_r.top + 12.0,
                            row_r.left + 5.0,
                            row_r.bottom - 12.0,
                        );
                        fill_rounded(ctx, ind_r, 1.5, &accent_b);
                    }

                    // Left '=' badge icon
                    let icon_r = rect(
                        row_r.left + 14.0,
                        row_r.top + 15.0,
                        row_r.left + 42.0,
                        row_r.top + 43.0,
                    );
                    let badge_fill = brush(palette.accent_soft)?;
                    fill_rounded(ctx, icon_r, 7.0, &badge_fill);
                    let icx = (icon_r.left + icon_r.right) * 0.5;
                    let icy = (icon_r.top + icon_r.bottom) * 0.5;
                    unsafe {
                        ctx.DrawLine(
                            D2D_POINT_2F { x: icx - 6.0, y: icy - 2.6 },
                            D2D_POINT_2F { x: icx + 6.0, y: icy - 2.6 },
                            &accent_b,
                            1.8,
                            Some(&self.round_stroke),
                        );
                        ctx.DrawLine(
                            D2D_POINT_2F { x: icx - 6.0, y: icy + 2.6 },
                            D2D_POINT_2F { x: icx + 6.0, y: icy + 2.6 },
                            &accent_b,
                            1.8,
                            Some(&self.round_stroke),
                        );
                    }

                    // Right Copy pill
                    let copy_r = rect(
                        row_r.right - 66.0,
                        row_r.top + 17.0,
                        row_r.right - 12.0,
                        row_r.bottom - 17.0,
                    );
                    fill_rounded(ctx, copy_r, 5.0, if is_hovered { &btn_bg_b } else { &badge_b });
                    draw_text_centered(ctx, "Copy", &self.fmt_badge, copy_r, &muted_b);

                    let text_left = icon_r.right + 12.0;
                    let text_right = copy_r.left - 10.0;
                    draw_text_simple(
                        ctx,
                        &ans.display_value,
                        &self.fmt_search,
                        rect(text_left, row_r.top + 6.0, text_right, row_r.top + 31.0),
                        &text_b,
                    );
                    draw_text_simple(
                        ctx,
                        &ans.subtitle,
                        &self.fmt_item_path_italic,
                        rect(text_left, row_r.top + 32.0, text_right, row_r.bottom - 6.0),
                        &path_faded_b,
                    );
                }
                DisplayRow::PinnedHeader { count } => {
                    let hdr_txt = format!("PINNED  ·  {}", format_thousands(count));
                    let hdr_r = rect(vp.left + 6.0, top + 6.0, content_right - 6.0, bottom - 2.0);
                    draw_text_simple(ctx, &hdr_txt, &self.fmt_section, hdr_r, &sec_hdr_b);
                    let tw = measure_text_width(&self.dwrite, &hdr_txt, &self.fmt_section);
                    let line_x0 = (vp.left + 16.0 + tw).min(content_right - 10.0);
                    let line_y = (hdr_r.top + hdr_r.bottom) * 0.5 + 1.0;
                    if line_x0 + 16.0 < content_right {
                        unsafe {
                            ctx.DrawLine(
                                D2D_POINT_2F { x: line_x0, y: line_y },
                                D2D_POINT_2F {
                                    x: content_right - 6.0,
                                    y: line_y,
                                },
                                &divider_b,
                                1.0,
                                None,
                            );
                        }
                    }
                }
                DisplayRow::SectionHeader {
                    category,
                    total_matches,
                } => {
                    let hdr_txt = format!(
                        "{}  ·  {}",
                        category.label().to_uppercase(),
                        format_thousands(total_matches)
                    );
                    let hdr_r = rect(vp.left + 6.0, top + 6.0, content_right - 6.0, bottom - 2.0);
                    draw_text_simple(ctx, &hdr_txt, &self.fmt_section, hdr_r, &sec_hdr_b);
                    let tw = measure_text_width(&self.dwrite, &hdr_txt, &self.fmt_section);
                    let line_x0 = (vp.left + 16.0 + tw).min(content_right - 10.0);
                    let line_y = (hdr_r.top + hdr_r.bottom) * 0.5 + 1.0;
                    if line_x0 + 16.0 < content_right {
                        unsafe {
                            ctx.DrawLine(
                                D2D_POINT_2F { x: line_x0, y: line_y },
                                D2D_POINT_2F {
                                    x: content_right - 6.0,
                                    y: line_y,
                                },
                                &divider_b,
                                1.0,
                                None,
                            );
                        }
                    }
                }
                DisplayRow::Hit(hit) => {
                    let row_r = rect(vp.left, top + 2.0, content_right, bottom - 2.0);
                    let is_selected = state.selected_row == Some(idx);
                    let is_hovered = matches!(
                        state.hovered,
                        Some(HitTarget::ResultRow(i))
                            | Some(HitTarget::RowRevealBtn(i))
                            | Some(HitTarget::RowPropertiesBtn(i)) if i == idx
                    );

                    if let Some(hr) = clip_rect(row_r, vp) {
                        state.hit_regions.push((hr, HitTarget::ResultRow(idx)));
                    }

                    if is_selected {
                        fill_rounded(ctx, row_r, 8.0, &row_sel_b);
                        unsafe {
                            ctx.DrawRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: row_r,
                                    radiusX: 8.0,
                                    radiusY: 8.0,
                                },
                                &row_sel_border_b,
                                1.0,
                                None,
                            );
                            // Left Fluent accent indicator pill
                            let ind_r = rect(
                                row_r.left + 2.0,
                                row_r.top + 12.0,
                                row_r.left + 5.0,
                                row_r.bottom - 12.0,
                            );
                            ctx.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: ind_r,
                                    radiusX: 1.5,
                                    radiusY: 1.5,
                                },
                                &accent_b,
                            );
                        }
                    } else if is_hovered {
                        fill_rounded(ctx, row_r, 8.0, &row_hover_b);
                    }

                    // Icon (left side, 28x28)
                    let icon_r = rect(
                        row_r.left + 14.0,
                        row_r.top + 11.0,
                        row_r.left + 42.0,
                        row_r.top + 39.0,
                    );
                    let cache_key = IconCache::key_for_hit(&hit);
                    if let Some(d2d_bmp) = Self::ensure_icon_bitmap(
                        ctx,
                        &mut self.icon_bitmaps,
                        &cache_key,
                        &hit,
                        icons,
                    ) {
                        if let Ok(rt) = self.d2d_ctx.cast::<ID2D1RenderTarget>() {
                            unsafe {
                                rt.DrawBitmap(
                                    &d2d_bmp,
                                    Some(&icon_r),
                                    1.0,
                                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                    None,
                                );
                            }
                        }
                    } else {
                        draw_fallback_category_icon(
                            ctx,
                            icon_r,
                            hit.category,
                            &muted_b,
                            &accent_b,
                            &self.round_stroke,
                        );
                    }

                    if hit.is_pinned {
                        let pin_rim_b = brush(palette.solid_fallback_bg)?;
                        unsafe {
                            ctx.FillEllipse(
                                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                                    point: D2D_POINT_2F {
                                        x: icon_r.right - 2.0,
                                        y: icon_r.top + 2.0,
                                    },
                                    radiusX: 4.5,
                                    radiusY: 4.5,
                                },
                                &pin_rim_b,
                            );
                            ctx.FillEllipse(
                                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                                    point: D2D_POINT_2F {
                                        x: icon_r.right - 2.0,
                                        y: icon_r.top + 2.0,
                                    },
                                    radiusX: 3.0,
                                    radiusY: 3.0,
                                },
                                &accent_b,
                            );
                        }
                    }

                    // Right-side action buttons when hovered or selected
                    let mut text_right = row_r.right - 14.0;
                    let is_virtual = hit.flags.has(EntryFlags::IS_VIRTUAL_SETTING);
                    if is_selected || is_hovered {
                        let prop_w =
                            (measure_text_width(&self.dwrite, "Properties", &self.fmt_badge)
                                + 18.0)
                                .ceil()
                                .max(68.0);
                        let prop_r = rect(
                            row_r.right - 12.0 - prop_w,
                            row_r.top + 13.0,
                            row_r.right - 12.0,
                            row_r.bottom - 13.0,
                        );
                        if let Some(hr) = clip_rect(prop_r, vp) {
                            state
                                .hit_regions
                                .push((hr, HitTarget::RowPropertiesBtn(idx)));
                        }
                        let prop_bg = if state.hovered == Some(HitTarget::RowPropertiesBtn(idx)) {
                            &btn_bg_b
                        } else {
                            &badge_b
                        };
                        fill_rounded(ctx, prop_r, 5.0, prop_bg);
                        draw_text_centered(ctx, "Properties", &self.fmt_badge, prop_r, &muted_b);
                        text_right = prop_r.left - 10.0;

                        if !is_virtual {
                            let rev_w =
                                (measure_text_width(&self.dwrite, "Open Folder", &self.fmt_badge)
                                    + 18.0)
                                    .ceil()
                                    .max(78.0);
                            let rev_r = rect(
                                prop_r.left - 6.0 - rev_w,
                                row_r.top + 13.0,
                                prop_r.left - 6.0,
                                row_r.bottom - 13.0,
                            );
                            if let Some(hr) = clip_rect(rev_r, vp) {
                                state.hit_regions.push((hr, HitTarget::RowRevealBtn(idx)));
                            }
                            let rev_bg = if state.hovered == Some(HitTarget::RowRevealBtn(idx)) {
                                &btn_bg_b
                            } else {
                                &badge_b
                            };
                            fill_rounded(ctx, rev_r, 5.0, rev_bg);
                            draw_text_centered(
                                ctx,
                                "Open Folder",
                                &self.fmt_badge,
                                rev_r,
                                &muted_b,
                            );
                            text_right = rev_r.left - 10.0;
                        }
                    } else if state.active_filter.is_some() {
                        // Subtle category tag on far right in flat view
                        let tag = hit.category.label();
                        let tw = measure_text_width(&self.dwrite, tag, &self.fmt_badge);
                        let tag_r = rect(
                            row_r.right - tw - 22.0,
                            row_r.top + 15.0,
                            row_r.right - 12.0,
                            row_r.bottom - 15.0,
                        );
                        fill_rounded(ctx, tag_r, 5.0, &badge_b);
                        draw_text_centered(ctx, tag, &self.fmt_badge, tag_r, &muted_b);
                        text_right = tag_r.left - 10.0;
                    }

                    // Title (Item Name) with matched-range bold/accent emphasis
                    let text_left = icon_r.right + 12.0;
                    let title_r = rect(text_left, row_r.top + 5.0, text_right, row_r.top + 25.0);
                    self.draw_highlighted_title(
                        &hit.name,
                        &hit.match_ranges,
                        title_r,
                        &text_b,
                        &accent_b,
                    );

                    // Full path directly below in SMALL, ITALICIZED, FADED color!
                    let path_r = rect(text_left, row_r.top + 25.0, text_right, row_r.bottom - 4.0);
                    draw_text_simple(
                        ctx,
                        &hit.full_path,
                        &self.fmt_item_path_italic,
                        path_r,
                        &path_faded_b,
                    );
                }
                DisplayRow::ShowMore {
                    category,
                    remaining,
                } => {
                    let sm_r = rect(vp.left, top + 2.0, content_right, bottom - 2.0);
                    if let Some(hr) = clip_rect(sm_r, vp) {
                        state
                            .hit_regions
                            .push((hr, HitTarget::ShowMoreRow(category)));
                    }
                    let is_sel = state.selected_row == Some(idx);
                    let is_hov = state.hovered == Some(HitTarget::ShowMoreRow(category));
                    if is_sel {
                        fill_rounded(ctx, sm_r, 7.0, &row_sel_b);
                    } else if is_hov {
                        fill_rounded(ctx, sm_r, 7.0, &row_hover_b);
                    }
                    let label = format!(
                        "Show all {} more {} →",
                        format_thousands(remaining),
                        category.label()
                    );
                    draw_text_simple(
                        ctx,
                        &label,
                        &self.fmt_pill,
                        rect(sm_r.left + 54.0, sm_r.top, sm_r.right - 12.0, sm_r.bottom),
                        &accent_b,
                    );
                }
            }
        }

        unsafe {
            ctx.PopAxisAlignedClip();
        }

        // Scrollbar
        if has_scrollbar {
            let track_r = rect(vp.right - 8.0, vp.top + 4.0, vp.right - 2.0, vp.bottom - 4.0);
            state.hit_regions.push((track_r, HitTarget::ScrollbarTrack));

            let track_h = (track_r.bottom - track_r.top).max(20.0);
            let thumb_h = ((view_h / state.content_height) * track_h).clamp(28.0, track_h);
            let scroll_ratio = if state.max_scroll > 0.0 {
                state.scroll_y / state.max_scroll
            } else {
                0.0
            };
            let thumb_top = track_r.top + scroll_ratio * (track_h - thumb_h);
            let thumb_r = rect(track_r.left, thumb_top, track_r.right, thumb_top + thumb_h);
            state.hit_regions.push((thumb_r, HitTarget::ScrollbarThumb));

            let thumb_b = if state.dragging_scrollbar
                || matches!(state.hovered, Some(HitTarget::ScrollbarThumb))
            {
                brush(palette.scrollbar_thumb_hover)?
            } else {
                brush(palette.scrollbar_thumb)?
            };
            fill_rounded(ctx, thumb_r, 3.0, &thumb_b);
        }

        Ok(())
    }

    fn draw_highlighted_title(
        &self,
        name: &str,
        ranges: &[std::ops::Range<usize>],
        r: D2D_RECT_F,
        normal_brush: &ID2D1SolidColorBrush,
        accent_brush: &ID2D1SolidColorBrush,
    ) {
        let max_w = (r.right - r.left).max(16.0);
        let max_h = (r.bottom - r.top).max(16.0);
        let wide: Vec<u16> = name.encode_utf16().collect();
        let Ok(layout) = (unsafe {
            self.dwrite
                .CreateTextLayout(&wide, &self.fmt_item_name, max_w, max_h)
        }) else {
            return;
        };

        for byte_range in ranges {
            if byte_range.start < byte_range.end && byte_range.end <= name.len() {
                let start_u16 = name[..byte_range.start].encode_utf16().count() as u32;
                let len_u16 = name[byte_range.start..byte_range.end]
                    .encode_utf16()
                    .count() as u32;
                if len_u16 > 0 {
                    let tr = DWRITE_TEXT_RANGE {
                        startPosition: start_u16,
                        length: len_u16,
                    };
                    unsafe {
                        let _ = layout.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, tr);
                        let _ = layout.SetDrawingEffect(accent_brush, tr);
                    }
                }
            }
        }

        unsafe {
            self.d2d_ctx.DrawTextLayout(
                D2D_POINT_2F { x: r.left, y: r.top },
                &layout,
                normal_brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
    }

    fn draw_footer(
        &self,
        state: &mut UiState,
        palette: &ThemePalette,
        w: f32,
        h: f32,
        brush: &impl Fn(Rgba) -> WinResult<ID2D1SolidColorBrush>,
    ) -> WinResult<()> {
        let ctx = &self.d2d_ctx;
        let footer_bg_b = brush(palette.footer_bg)?;
        let divider_b = brush(palette.divider)?;
        let text_b = brush(palette.text_primary)?;
        let muted_b = brush(palette.text_secondary)?;
        let accent_b = brush(palette.accent_text)?;
        let hover_b = brush(palette.surface_pill_hover)?;
        let close_b = brush(palette.close_hover)?;
        let badge_b = brush(palette.badge_bg)?;

        let top = h - FOOTER_H;
        let mid_y = (top + h) * 0.5;

        unsafe {
            ctx.FillRectangle(&rect(0.0, top, w, h), &footer_bg_b);
            ctx.DrawLine(
                D2D_POINT_2F { x: 0.0, y: top },
                D2D_POINT_2F { x: w, y: top },
                &divider_b,
                1.0,
                None,
            );
        }

        // Left: Mini AltSearch emblem + name
        let icon_rect = rect(H_PAD, mid_y - 9.0, H_PAD + 18.0, mid_y + 9.0);
        let card_b = brush(Rgba::rgb8(34, 40, 50, 1.0))?;
        let rim_b = brush(Rgba::rgb8(210, 222, 236, 0.90))?;
        unsafe {
            ctx.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: icon_rect,
                    radiusX: 4.5,
                    radiusY: 4.5,
                },
                &card_b,
            );
            ctx.DrawEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: icon_rect.left + 8.0,
                        y: icon_rect.top + 8.0,
                    },
                    radiusX: 3.6,
                    radiusY: 3.6,
                },
                &rim_b,
                1.4,
                None,
            );
            ctx.DrawLine(
                D2D_POINT_2F {
                    x: icon_rect.left + 10.6,
                    y: icon_rect.top + 10.6,
                },
                D2D_POINT_2F {
                    x: icon_rect.left + 13.4,
                    y: icon_rect.top + 13.4,
                },
                &rim_b,
                1.5,
                Some(&self.round_stroke),
            );
        }
        draw_text_simple(
            ctx,
            "AltSearch",
            &self.fmt_titlebar,
            rect(icon_rect.right + 8.0, top, icon_rect.right + 84.0, h),
            &text_b,
        );

        // Right-side utility buttons: Quit (power icon), Theme, Rescan, NTFS Admin
        let mut cursor_x = w - H_PAD;

        let quit_r = rect(cursor_x - 30.0, mid_y - 14.0, cursor_x, mid_y + 14.0);
        state.hit_regions.push((quit_r, HitTarget::QuitBtn));
        if state.hovered == Some(HitTarget::QuitBtn) {
            fill_rounded(ctx, quit_r, 6.0, &close_b);
        }
        let quit_glyph_b = if state.hovered == Some(HitTarget::QuitBtn) {
            brush(Rgba::rgb8(255, 255, 255, 1.0))?
        } else {
            muted_b.clone()
        };
        draw_power_icon(ctx, quit_r, &quit_glyph_b, &self.round_stroke);
        cursor_x = quit_r.left - 6.0;

        let theme_r = rect(cursor_x - 30.0, mid_y - 14.0, cursor_x, mid_y + 14.0);
        state.hit_regions.push((theme_r, HitTarget::ThemeBtn));
        if state.hovered == Some(HitTarget::ThemeBtn) {
            fill_rounded(ctx, theme_r, 6.0, &hover_b);
        }
        draw_theme_icon(ctx, theme_r, palette.is_dark, &muted_b, &self.round_stroke);
        cursor_x = theme_r.left - 4.0;

        let rescan_r = rect(cursor_x - 30.0, mid_y - 14.0, cursor_x, mid_y + 14.0);
        state.hit_regions.push((rescan_r, HitTarget::RescanBtn));
        if state.hovered == Some(HitTarget::RescanBtn) {
            fill_rounded(ctx, rescan_r, 6.0, &hover_b);
        }
        draw_refresh_icon(ctx, rescan_r, &muted_b, &self.round_stroke);
        cursor_x = rescan_r.left - 8.0;

        let status_left = icon_rect.right + 86.0;
        let credit_text = "Built by Jall Fiel";
        let credit_w = measure_text_width(&self.dwrite, credit_text, &self.fmt_footer);
        let credit_right = rescan_r.left - 12.0;
        let credit_left = credit_right - credit_w;
        if credit_left > status_left + 120.0 {
            draw_text_simple(
                ctx,
                credit_text,
                &self.fmt_footer,
                rect(credit_left, top, credit_right + 2.0, h),
                &muted_b,
            );
            cursor_x = credit_left - 10.0;
        }

        // Toast, hover explanation, or index status pill on left next to AltSearch label
        let mut show_toast = None;
        if let Some((ref msg, when)) = state.toast {
            if when.elapsed().as_secs_f32() < 1.8 {
                show_toast = Some(msg.clone());
            } else {
                state.toast = None;
            }
        }

        let hover_hint = match state.hovered {
            Some(HitTarget::SemanticBtn) => Some("Semantic Search · find files by description"),
            Some(HitTarget::RescanBtn) => Some("Rescan all fixed drives"),
            Some(HitTarget::ThemeBtn) => Some("Switch Light / Dark theme"),
            Some(HitTarget::QuitBtn) => Some("Quit AltSearch"),
            _ => None,
        };

        let status_max_x = (cursor_x - 8.0).max(status_left);
        if let Some(toast_msg) = show_toast {
            if status_max_x > status_left + 40.0 {
                draw_text_simple(
                    ctx,
                    &toast_msg,
                    &self.fmt_footer,
                    rect(status_left, top, status_max_x, h),
                    &accent_b,
                );
            }
        } else if let Some(hint) = hover_hint {
            if status_max_x > status_left + 40.0 {
                draw_text_simple(
                    ctx,
                    hint,
                    &self.fmt_footer,
                    rect(status_left, top, status_max_x, h),
                    &muted_b,
                );
            }
        } else {
            let status_text = if state.scan_status.is_scanning {
                format!(
                    "Scanning · {}",
                    format_thousands(state.scan_status.indexed_items)
                )
            } else {
                format!(
                    "{} items · {}",
                    format_thousands(state.scan_status.indexed_items),
                    state.scan_status.phase_label
                )
            };
            let pill_w = measure_text_width(&self.dwrite, &status_text, &self.fmt_badge) + 18.0;
            let actual_w = pill_w.min(status_max_x - status_left);
            if actual_w > 48.0 {
                let st_r = rect(status_left, mid_y - 11.0, status_left + actual_w, mid_y + 11.0);
                fill_rounded(ctx, st_r, 11.0, &badge_b);
                if state.scan_status.is_scanning {
                    unsafe {
                        ctx.FillEllipse(
                            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                                point: D2D_POINT_2F {
                                    x: st_r.left + 10.0,
                                    y: mid_y,
                                },
                                radiusX: 3.0,
                                radiusY: 3.0,
                            },
                            &accent_b,
                        );
                    }
                    draw_text_simple(
                        ctx,
                        &status_text,
                        &self.fmt_badge,
                        rect(st_r.left + 17.0, st_r.top, st_r.right - 8.0, st_r.bottom),
                        &muted_b,
                    );
                } else {
                    draw_text_centered(ctx, &status_text, &self.fmt_badge, st_r, &muted_b);
                }
            }
        }
        Ok(())
    }

    fn draw_rename_modal(
        &self,
        state: &mut UiState,
        palette: &ThemePalette,
        w: f32,
        h: f32,
        brush: &impl Fn(Rgba) -> WinResult<ID2D1SolidColorBrush>,
    ) -> WinResult<()> {
        let Some(rename) = state.rename.clone() else {
            return Ok(());
        };

        let ctx = &self.d2d_ctx;
        let full_r = rect(0.0, 0.0, w, h);
        state.hit_regions.push((full_r, HitTarget::RenameBackdrop));

        let scrim_b = brush(Rgba::rgb8(0, 0, 0, if palette.is_dark { 0.48 } else { 0.24 }))?;
        fill_rounded(ctx, full_r, 8.0, &scrim_b);

        let card_w = (w - 140.0).clamp(360.0, 460.0);
        let card_h = 160.0;
        let card_x = (w - card_w) * 0.5;
        let card_y = (h - card_h) * 0.44;
        let card_r = rect(card_x, card_y, card_x + card_w, card_y + card_h);
        state.hit_regions.push((card_r, HitTarget::RenameCard));

        let card_bg_b = brush(palette.solid_fallback_bg)?;
        let card_border_b = brush(palette.surface_card_border)?;
        let input_bg_b = brush(palette.surface_card)?;
        let accent_b = brush(palette.accent)?;
        let accent_border_b = brush(palette.accent.with_alpha(0.75))?;
        let accent_soft_b = brush(palette.accent_soft)?;
        let sel_b = brush(palette.accent.with_alpha(if palette.is_dark { 0.38 } else { 0.28 }))?;
        let accent_hover_b = brush(palette.accent.with_alpha(if palette.is_dark { 0.34 } else { 0.22 }))?;
        let accent_text_b = brush(palette.accent_text)?;
        let text_b = brush(palette.text_primary)?;
        let muted_b = brush(palette.text_secondary)?;
        let path_faded_b = brush(palette.text_path_faded)?;
        let pill_b = brush(palette.surface_pill)?;
        let pill_hover_b = brush(palette.surface_pill_hover)?;
        let err_b = brush(if palette.is_dark {
            Rgba::rgb8(242, 116, 116, 1.0)
        } else {
            Rgba::rgb8(196, 43, 28, 1.0)
        })?;

        fill_rounded(ctx, card_r, 10.0, &card_bg_b);
        unsafe {
            ctx.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: card_r,
                    radiusX: 10.0,
                    radiusY: 10.0,
                },
                &card_border_b,
                1.0,
                None,
            );
        }

        let title = if rename.is_dir {
            "Rename Folder"
        } else if rename.hidden_ext.is_some() {
            "Rename Shortcut"
        } else {
            "Rename File"
        };
        draw_text_simple(
            ctx,
            title,
            &self.fmt_titlebar,
            rect(card_r.left + 20.0, card_r.top + 14.0, card_r.right - 20.0, card_r.top + 34.0),
            &text_b,
        );
        draw_text_simple(
            ctx,
            &rename.parent_display,
            &self.fmt_item_path_italic,
            rect(card_r.left + 20.0, card_r.top + 34.0, card_r.right - 20.0, card_r.top + 52.0),
            &path_faded_b,
        );

        let input_r = rect(
            card_r.left + 20.0,
            card_r.top + 60.0,
            card_r.right - 20.0,
            card_r.top + 94.0,
        );
        state.hit_regions.push((input_r, HitTarget::RenameInput));
        fill_rounded(ctx, input_r, 6.0, &input_bg_b);
        unsafe {
            ctx.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: input_r,
                    radiusX: 6.0,
                    radiusY: 6.0,
                },
                &accent_border_b,
                1.2,
                None,
            );
        }

        let text_r = rect(input_r.left + 10.0, input_r.top, input_r.right - 10.0, input_r.bottom);
        state.rename_text_rect = text_r;
        let max_w = (text_r.right - text_r.left).max(20.0);
        let max_h = (text_r.bottom - text_r.top).max(20.0);

        if rename.text.is_empty() {
            if state.caret_visible {
                unsafe {
                    ctx.DrawLine(
                        D2D_POINT_2F {
                            x: text_r.left + 1.0,
                            y: text_r.top + 8.0,
                        },
                        D2D_POINT_2F {
                            x: text_r.left + 1.0,
                            y: text_r.bottom - 8.0,
                        },
                        &accent_b,
                        1.5,
                        None,
                    );
                }
            }
        } else {
            let wide: Vec<u16> = rename.text.encode_utf16().collect();
            if let Ok(layout) =
                unsafe { self.dwrite.CreateTextLayout(&wide, &self.fmt_item_name, max_w, max_h) }
            {
                if let Some(anchor) = rename.sel_anchor_byte {
                    let lo = anchor.min(rename.caret_byte).min(rename.text.len());
                    let hi = anchor.max(rename.caret_byte).min(rename.text.len());
                    if lo < hi {
                        let start_u16 = rename.text[..lo].encode_utf16().count() as u32;
                        let len_u16 = rename.text[lo..hi].encode_utf16().count() as u32;
                        let mut metrics = [DWRITE_HIT_TEST_METRICS::default(); 8];
                        let mut actual = 0u32;
                        unsafe {
                            let _ = layout.HitTestTextRange(
                                start_u16,
                                len_u16,
                                text_r.left,
                                text_r.top,
                                Some(&mut metrics),
                                &mut actual,
                            );
                            for m in metrics.iter().take(actual as usize) {
                                ctx.FillRectangle(
                                    &rect(
                                        m.left,
                                        text_r.top + 7.0,
                                        m.left + m.width,
                                        text_r.bottom - 7.0,
                                    ),
                                    &sel_b,
                                );
                            }
                        }
                    }
                }

                unsafe {
                    ctx.DrawTextLayout(
                        D2D_POINT_2F {
                            x: text_r.left,
                            y: text_r.top,
                        },
                        &layout,
                        &text_b,
                        windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }

                if state.caret_visible {
                    let caret_u16 = rename.text[..rename.caret_byte.min(rename.text.len())]
                        .encode_utf16()
                        .count() as u32;
                    let mut cx_pos = 0.0f32;
                    let mut cy_pos = 0.0f32;
                    let mut hm = DWRITE_HIT_TEST_METRICS::default();
                    if unsafe {
                        layout.HitTestTextPosition(
                            caret_u16,
                            false,
                            &mut cx_pos,
                            &mut cy_pos,
                            &mut hm,
                        )
                    }
                    .is_ok()
                    {
                        let x_line = (text_r.left + cx_pos).min(text_r.right - 1.0);
                        unsafe {
                            ctx.DrawLine(
                                D2D_POINT_2F {
                                    x: x_line,
                                    y: text_r.top + 8.0,
                                },
                                D2D_POINT_2F {
                                    x: x_line,
                                    y: text_r.bottom - 8.0,
                                },
                                &accent_b,
                                1.5,
                                None,
                            );
                        }
                    }
                }
            }
        }

        if let Some(ref err) = rename.error {
            draw_text_simple(
                ctx,
                err,
                &self.fmt_footer,
                rect(
                    card_r.left + 20.0,
                    card_r.top + 97.0,
                    card_r.right - 20.0,
                    card_r.top + 114.0,
                ),
                &err_b,
            );
        }

        let confirm_r = rect(
            card_r.right - 20.0 - 76.0,
            card_r.bottom - 40.0,
            card_r.right - 20.0,
            card_r.bottom - 12.0,
        );
        let cancel_r = rect(
            confirm_r.left - 8.0 - 72.0,
            card_r.bottom - 40.0,
            confirm_r.left - 8.0,
            card_r.bottom - 12.0,
        );
        state
            .hit_regions
            .push((cancel_r, HitTarget::RenameCancelBtn));
        state
            .hit_regions
            .push((confirm_r, HitTarget::RenameConfirmBtn));

        let cancel_bg = if state.hovered == Some(HitTarget::RenameCancelBtn) {
            &pill_hover_b
        } else {
            &pill_b
        };
        let confirm_bg = if state.hovered == Some(HitTarget::RenameConfirmBtn) {
            &accent_hover_b
        } else {
            &accent_soft_b
        };

        fill_rounded(ctx, cancel_r, 6.0, cancel_bg);
        draw_text_centered(ctx, "Cancel", &self.fmt_pill, cancel_r, &muted_b);

        fill_rounded(ctx, confirm_r, 6.0, confirm_bg);
        unsafe {
            ctx.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: confirm_r,
                    radiusX: 6.0,
                    radiusY: 6.0,
                },
                &accent_border_b,
                1.0,
                None,
            );
        }
        draw_text_centered(ctx, "Rename", &self.fmt_pill, confirm_r, &accent_text_b);

        Ok(())
    }

    fn ensure_icon_bitmap(
        ctx: &ID2D1DeviceContext,
        icon_bitmaps: &mut HashMap<String, ID2D1Bitmap1>,
        key: &str,
        hit: &SearchHit,
        icons: &IconCache,
    ) -> Option<ID2D1Bitmap1> {
        if let Some(existing) = icon_bitmaps.get(key) {
            return Some(existing.clone());
        }
        let icon_bmp: std::sync::Arc<IconBitmap> = icons.get_or_request(hit)?;
        if icon_bitmaps.len() >= 512 {
            icon_bitmaps.clear();
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let d2d_bmp = unsafe {
            ctx.CreateBitmap(
                D2D_SIZE_U {
                    width: icon_bmp.width,
                    height: icon_bmp.height,
                },
                Some(icon_bmp.premul_bgra.as_ptr() as *const _),
                icon_bmp.width * 4,
                &props,
            )
        }
        .ok()?;
        icon_bitmaps.insert(key.to_string(), d2d_bmp.clone());
        Some(d2d_bmp)
    }
}

fn create_d3d11_device() -> WinResult<ID3D11Device> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let hw = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    };
    if hw.is_ok() {
        if let Some(d) = device {
            return Ok(d);
        }
    }
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    Ok(device.unwrap())
}

fn pick_font_family(col: Option<&IDWriteFontCollection>, candidates: &[&str]) -> String {
    if let Some(col) = col {
        for &name in candidates {
            let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            let mut idx = 0u32;
            let mut exists = false.into();
            if unsafe { col.FindFamilyName(PCWSTR(wide.as_ptr()), &mut idx, &mut exists) }
                .is_ok()
                && exists.as_bool()
            {
                return name.to_string();
            }
        }
    }
    "Segoe UI".to_string()
}

fn create_text_format(
    dwrite: &IDWriteFactory,
    family: &str,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    style: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_STYLE,
    size: f32,
    ellipsis_trim: bool,
) -> WinResult<IDWriteTextFormat> {
    let family_w: Vec<u16> = family.encode_utf16().chain(Some(0)).collect();
    let fmt = unsafe {
        dwrite.CreateTextFormat(
            PCWSTR(family_w.as_ptr()),
            None,
            weight,
            style,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?
    };
    unsafe {
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        if ellipsis_trim {
            let sign: IDWriteInlineObject = dwrite.CreateEllipsisTrimmingSign(&fmt)?;
            let trim = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            fmt.SetTrimming(&trim, Some(&sign))?;
        }
    }
    Ok(fmt)
}

fn measure_text_width(dwrite: &IDWriteFactory, text: &str, fmt: &IDWriteTextFormat) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let Ok(layout) = (unsafe { dwrite.CreateTextLayout(&wide, fmt, 2000.0, 40.0) }) else {
        return text.len() as f32 * 6.5;
    };
    let mut metrics = Default::default();
    if unsafe { layout.GetMetrics(&mut metrics) }.is_ok() {
        metrics.widthIncludingTrailingWhitespace
    } else {
        text.len() as f32 * 6.5
    }
}

fn draw_text_simple(
    ctx: &ID2D1DeviceContext,
    text: &str,
    fmt: &IDWriteTextFormat,
    r: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        ctx.DrawText(
            &wide,
            fmt,
            &r,
            brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn draw_text_centered(
    ctx: &ID2D1DeviceContext,
    text: &str,
    fmt: &IDWriteTextFormat,
    r: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    unsafe {
        let prev = fmt.GetTextAlignment();
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        draw_text_simple(ctx, text, fmt, r, brush);
        let _ = fmt.SetTextAlignment(prev);
        let _ = DWRITE_TEXT_ALIGNMENT_TRAILING;
    }
}

fn fill_rounded(
    ctx: &ID2D1DeviceContext,
    r: D2D_RECT_F,
    radius: f32,
    brush: &ID2D1SolidColorBrush,
) {
    unsafe {
        ctx.FillRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            },
            brush,
        );
    }
}

fn draw_theme_icon(
    ctx: &ID2D1DeviceContext,
    r: D2D_RECT_F,
    is_dark: bool,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
) {
    let cx = (r.left + r.right) * 0.5;
    let cy = (r.top + r.bottom) * 0.5;
    unsafe {
        if is_dark {
            // Sun icon (switch to light)
            ctx.DrawEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy },
                    radiusX: 3.5,
                    radiusY: 3.5,
                },
                brush,
                1.3,
                None,
            );
            for i in 0..4 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let dx = ang.cos() * 6.2;
                let dy = ang.sin() * 6.2;
                ctx.DrawLine(
                    D2D_POINT_2F { x: cx - dx, y: cy - dy },
                    D2D_POINT_2F { x: cx + dx, y: cy + dy },
                    brush,
                    1.1,
                    Some(stroke),
                );
            }
        } else {
            // Crescent moon icon (switch to dark)
            ctx.DrawEllipse(
                &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy },
                    radiusX: 5.2,
                    radiusY: 5.2,
                },
                brush,
                1.4,
                None,
            );
        }
    }
}

fn draw_refresh_icon(
    ctx: &ID2D1DeviceContext,
    r: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
) {
    let cx = (r.left + r.right) * 0.5;
    let cy = (r.top + r.bottom) * 0.5;
    unsafe {
        ctx.DrawEllipse(
            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: 5.0,
                radiusY: 5.0,
            },
            brush,
            1.3,
            None,
        );
        ctx.DrawLine(
            D2D_POINT_2F { x: cx + 2.5, y: cy - 5.2 },
            D2D_POINT_2F { x: cx + 5.5, y: cy - 2.2 },
            brush,
            1.4,
            Some(stroke),
        );
    }
}

fn draw_power_icon(
    ctx: &ID2D1DeviceContext,
    r: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
) {
    let cx = (r.left + r.right) * 0.5;
    let cy = (r.top + r.bottom) * 0.5 + 0.5;
    unsafe {
        ctx.DrawEllipse(
            &windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: 5.0,
                radiusY: 5.0,
            },
            brush,
            1.4,
            None,
        );
        ctx.DrawLine(
            D2D_POINT_2F { x: cx, y: cy - 6.5 },
            D2D_POINT_2F { x: cx, y: cy - 1.5 },
            brush,
            1.6,
            Some(stroke),
        );
    }
}

fn draw_fallback_category_icon(
    ctx: &ID2D1DeviceContext,
    r: D2D_RECT_F,
    cat: Category,
    brush: &ID2D1SolidColorBrush,
    accent: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
) {
    unsafe {
        match cat {
            Category::Folders => {
                let body = rect(r.left + 2.0, r.top + 6.0, r.right - 2.0, r.bottom - 4.0);
                let tab = rect(r.left + 2.0, r.top + 3.0, r.left + 13.0, r.top + 8.0);
                ctx.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: tab,
                        radiusX: 2.0,
                        radiusY: 2.0,
                    },
                    accent,
                );
                ctx.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: body,
                        radiusX: 3.0,
                        radiusY: 3.0,
                    },
                    accent,
                    1.5,
                    None,
                );
            }
            Category::Apps => {
                let rr = rect(r.left + 4.0, r.top + 4.0, r.right - 4.0, r.bottom - 4.0);
                ctx.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: rr,
                        radiusX: 4.5,
                        radiusY: 4.5,
                    },
                    accent,
                    1.5,
                    None,
                );
                let cx = (r.left + r.right) * 0.5;
                let cy = (r.top + r.bottom) * 0.5;
                ctx.DrawLine(
                    D2D_POINT_2F { x: cx - 3.0, y: cy },
                    D2D_POINT_2F { x: cx + 3.0, y: cy },
                    accent,
                    1.4,
                    Some(stroke),
                );
            }
            _ => {
                let doc = rect(r.left + 5.0, r.top + 3.0, r.right - 5.0, r.bottom - 3.0);
                ctx.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: doc,
                        radiusX: 2.5,
                        radiusY: 2.5,
                    },
                    brush,
                    1.4,
                    None,
                );
                ctx.DrawLine(
                    D2D_POINT_2F {
                        x: doc.left + 4.0,
                        y: doc.top + 8.0,
                    },
                    D2D_POINT_2F {
                        x: doc.right - 4.0,
                        y: doc.top + 8.0,
                    },
                    brush,
                    1.2,
                    Some(stroke),
                );
                ctx.DrawLine(
                    D2D_POINT_2F {
                        x: doc.left + 4.0,
                        y: doc.top + 13.0,
                    },
                    D2D_POINT_2F {
                        x: doc.right - 6.0,
                        y: doc.top + 13.0,
                    },
                    brush,
                    1.2,
                    Some(stroke),
                );
            }
        }
    }
}

#[inline]
const fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

fn draw_sparkle_icon(
    ctx: &ID2D1DeviceContext,
    cx: f32,
    cy: f32,
    brush: &ID2D1SolidColorBrush,
    stroke: &ID2D1StrokeStyle,
) {
    unsafe {
        ctx.DrawLine(
            D2D_POINT_2F { x: cx, y: cy - 4.5 },
            D2D_POINT_2F { x: cx, y: cy + 4.5 },
            brush,
            1.4,
            Some(stroke),
        );
        ctx.DrawLine(
            D2D_POINT_2F { x: cx - 4.5, y: cy },
            D2D_POINT_2F { x: cx + 4.5, y: cy },
            brush,
            1.4,
            Some(stroke),
        );
        ctx.DrawLine(
            D2D_POINT_2F {
                x: cx - 2.3,
                y: cy - 2.3,
            },
            D2D_POINT_2F {
                x: cx + 2.3,
                y: cy + 2.3,
            },
            brush,
            1.1,
            Some(stroke),
        );
        ctx.DrawLine(
            D2D_POINT_2F {
                x: cx + 2.3,
                y: cy - 2.3,
            },
            D2D_POINT_2F {
                x: cx - 2.3,
                y: cy + 2.3,
            },
            brush,
            1.1,
            Some(stroke),
        );
    }
}

#[inline]
fn clip_rect(r: D2D_RECT_F, bounds: D2D_RECT_F) -> Option<D2D_RECT_F> {
    let left = r.left.max(bounds.left);
    let top = r.top.max(bounds.top);
    let right = r.right.min(bounds.right);
    let bottom = r.bottom.min(bounds.bottom);
    if right > left && bottom > top {
        Some(rect(left, top, right, bottom))
    } else {
        None
    }
}

fn utf16_offset_to_utf8(s: &str, u16_target: usize) -> usize {
    let mut u16_count = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if u16_count >= u16_target {
            return byte_idx;
        }
        u16_count += ch.len_utf16();
    }
    s.len()
}

pub fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn format_compact_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}k", n / 1000)
    } else {
        format_thousands(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_rect_prevents_list_overlap_with_pills_or_footer() {
        let vp = rect(20.0, 102.0, 680.0, 608.0);

        // Row partially scrolled above list_viewport into the top category pills zone (y=62..92)
        let top_partial = rect(20.0, 80.0, 668.0, 130.0);
        let clipped_top = clip_rect(top_partial, vp).expect("top partial should intersect");
        assert_eq!(clipped_top.top, 102.0);
        assert_eq!(clipped_top.bottom, 130.0);

        // Row partially scrolled below list_viewport into the bottom footer zone (y=614..660)
        let bot_partial = rect(20.0, 585.0, 668.0, 635.0);
        let clipped_bot = clip_rect(bot_partial, vp).expect("bot partial should intersect");
        assert_eq!(clipped_bot.top, 585.0);
        assert_eq!(clipped_bot.bottom, 608.0);

        // Row completely outside viewport returns None
        assert!(clip_rect(rect(20.0, 50.0, 668.0, 100.0), vp).is_none());
        assert!(clip_rect(rect(20.0, 610.0, 668.0, 650.0), vp).is_none());
    }
}
