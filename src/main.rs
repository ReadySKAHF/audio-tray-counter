#![windows_subsystem = "windows"]

mod scanner;
mod watcher;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, Ellipse,
    EndPaint, FillRect, GetDC, GetTextExtentPoint32W, HFONT, HGDIOBJ, InvalidateRect, ReleaseDC,
    RoundRect, SelectObject, SetBkMode, SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowRect, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW, HICON, HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST, ICONINFO, IDC_ARROW,
    MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SM_CXSMICON,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETWORKAREA,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNORMAL, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_APP, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_LBUTTONDBLCLK, WM_NCHITTEST,
    WM_NCLBUTTONDBLCLK, WM_NCRBUTTONUP, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use watcher::{clean_display_path, deduplicate_folders, SharedState, WatcherEngine};

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_UPDATE: u32 = WM_APP + 2;
const WM_APP_FOLDERS_PICKED: u32 = WM_APP + 3;
const IDT_COALESCE: usize = 1;

const IDM_PICK_FOLDERS: i32 = 1001;
const IDM_ADD_FOLDERS: i32 = 1002;
const IDM_RESCAN: i32 = 1003;
const IDM_TOGGLE_BAR: i32 = 1004;
const IDM_TOGGLE_TOPMOST: i32 = 1005;
const IDM_EXIT: i32 = 1006;
const IDM_CLEAR_ALL: i32 = 1007;

const IDM_SIZE_SMALL: i32 = 1010;
const IDM_SIZE_MEDIUM: i32 = 1011;
const IDM_SIZE_LARGE: i32 = 1012;

const IDM_OPEN_BASE: i32 = 2000;
const IDM_REMOVE_BASE: i32 = 4000;

#[derive(Copy, Clone)]
enum PickerMode {
    Replace,
    Add,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum BarSize {
    Small,
    Medium,
    Large,
}

impl BarSize {
    fn as_str(self) -> &'static str {
        match self {
            BarSize::Small => "small",
            BarSize::Medium => "medium",
            BarSize::Large => "large",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "small" => BarSize::Small,
            "large" => BarSize::Large,
            _ => BarSize::Medium,
        }
    }
}

struct BarMetrics {
    font_height: i32,
    height: i32,
    pad_left: i32,
    dot_size: i32,
    dot_gap: i32,
    pad_right: i32,
    radius: i32,
}

impl BarMetrics {
    fn for_size(size: BarSize, dpi: u32) -> Self {
        match size {
            BarSize::Small => Self {
                font_height: -((17 * dpi as i32 + 72) / 144),
                height: scale(23, dpi),
                pad_left: scale(8, dpi),
                dot_size: scale(5, dpi),
                dot_gap: scale(10, dpi),
                pad_right: scale(9, dpi),
                radius: scale(6, dpi),
            },
            BarSize::Medium => Self {
                font_height: -((20 * dpi as i32 + 72) / 144),
                height: scale(30, dpi),
                pad_left: scale(10, dpi),
                dot_size: scale(7, dpi),
                dot_gap: scale(13, dpi),
                pad_right: scale(11, dpi),
                radius: scale(8, dpi),
            },
            BarSize::Large => Self {
                font_height: -((26 * dpi as i32 + 72) / 144),
                height: scale(40, dpi),
                pad_left: scale(14, dpi),
                dot_size: scale(9, dpi),
                dot_gap: scale(17, dpi),
                pad_right: scale(15, dpi),
                radius: scale(10, dpi),
            },
        }
    }
}

#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[inline]
const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[inline]
fn scale(px: i32, dpi: u32) -> i32 {
    ((px * dpi as i32) + 48) / 96
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn to_wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(' ');
        }
        out.push(b as char);
    }
    out
}

fn badge_text(total: u64, has_dirs: bool, all_error: bool) -> String {
    if !has_dirs {
        "?".to_string()
    } else if all_error {
        "!".to_string()
    } else if total <= 999 {
        total.to_string()
    } else if total < 10_000 {
        format!("{}.{}k", total / 1000, (total % 1000) / 100)
    } else if total < 1_000_000 {
        format!("{}k", total / 1000)
    } else if total < 10_000_000 {
        format!("{}.{}M", total / 1_000_000, (total % 1_000_000) / 100_000)
    } else {
        format!("{}M", total / 1_000_000)
    }
}

struct AppConfig {
    dirs: Vec<PathBuf>,
    show_bar: bool,
    always_on_top: bool,
    bar_size: BarSize,
    pos_x: Option<i32>,
    pos_y: Option<i32>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dirs: Vec::new(),
            show_bar: true,
            always_on_top: true,
            bar_size: BarSize::Medium,
            pos_x: None,
            pos_y: None,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("AudioTrayCounter").join("config.ini"))
}

fn load_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    let Some(path) = config_path() else {
        return cfg;
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return cfg;
    };
    for line in content.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "dir" if !v.trim().is_empty() => cfg.dirs.push(PathBuf::from(v.trim())),
            "show_bar" => cfg.show_bar = v.trim() != "0",
            "always_on_top" => cfg.always_on_top = v.trim() != "0",
            "bar_size" => cfg.bar_size = BarSize::from_str(v.trim()),
            "pos_x" => cfg.pos_x = v.trim().parse().ok(),
            "pos_y" => cfg.pos_y = v.trim().parse().ok(),
            _ => {}
        }
    }
    cfg.dirs = deduplicate_folders(cfg.dirs);
    cfg
}

fn save_config(state: &UiState) {
    let Some(path) = config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = format!(
        "show_bar={}\nalways_on_top={}\nbar_size={}\n",
        u8::from(state.show_bar.get()),
        u8::from(state.always_on_top.get()),
        state.bar_size.get().as_str(),
    );
    if state.user_moved.get() {
        if let Some((x, y)) = state.saved_pos.get() {
            out.push_str(&format!("pos_x={x}\npos_y={y}\n"));
        }
    }
    for d in state.dirs.borrow().iter() {
        out.push_str(&format!("dir={}\n", d.to_string_lossy()));
    }
    let _ = std::fs::write(path, out);
}

struct UiState {
    hwnd: Cell<HWND>,
    shared: Arc<SharedState>,
    engine: RefCell<Option<WatcherEngine>>,
    dirs: RefCell<Vec<PathBuf>>,
    picked_slot: Arc<Mutex<Option<(PickerMode, Vec<PathBuf>)>>>,
    picking_active: Arc<AtomicBool>,
    show_bar: Cell<bool>,
    always_on_top: Cell<bool>,
    bar_size: Cell<BarSize>,
    user_moved: Cell<bool>,
    saved_pos: Cell<Option<(i32, i32)>>,
    dpi: Cell<u32>,
    hfont_label: Cell<HFONT>,
    hfont_value: Cell<HFONT>,
    tray_hicon: Cell<HICON>,
    last_badge_key: RefCell<String>,
    last_paint_time: Cell<Option<Instant>>,
    timer_active: Cell<bool>,
    wm_taskbar_created: u32,
}

thread_local! {
    static UI_STATE: RefCell<Option<Rc<UiState>>> = const { RefCell::new(None) };
}

fn get_ui_state() -> Option<Rc<UiState>> {
    UI_STATE.with(|cell| cell.borrow().as_ref().cloned())
}

fn create_fonts_for_dpi(dpi: u32, size: BarSize) -> (HFONT, HFONT) {
    let height = BarMetrics::for_size(size, dpi).font_height;
    let face = to_wide("Segoe UI");
    let make = |weight: i32| unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH as u32) | (FF_DONTCARE as u32),
            face.as_ptr(),
        )
    };
    (make(FW_NORMAL as i32), make(FW_SEMIBOLD as i32))
}

fn replace_fonts(state: &UiState, dpi: u32) {
    let old_l = state.hfont_label.get();
    let old_v = state.hfont_value.get();
    let (new_l, new_v) = create_fonts_for_dpi(dpi, state.bar_size.get());
    state.hfont_label.set(new_l);
    state.hfont_value.set(new_v);
    state.dpi.set(dpi);
    unsafe {
        if !old_l.is_null() {
            DeleteObject(old_l as HGDIOBJ);
        }
        if !old_v.is_null() {
            DeleteObject(old_v as HGDIOBJ);
        }
    }
}

fn glyph_3x5(ch: char) -> (u8, [u8; 5]) {
    match ch {
        '0' => (3, [0b111, 0b101, 0b101, 0b101, 0b111]),
        '1' => (3, [0b010, 0b110, 0b010, 0b010, 0b111]),
        '2' => (3, [0b111, 0b001, 0b111, 0b100, 0b111]),
        '3' => (3, [0b111, 0b001, 0b111, 0b001, 0b111]),
        '4' => (3, [0b101, 0b101, 0b111, 0b001, 0b001]),
        '5' => (3, [0b111, 0b100, 0b111, 0b001, 0b111]),
        '6' => (3, [0b111, 0b100, 0b111, 0b101, 0b111]),
        '7' => (3, [0b111, 0b001, 0b001, 0b010, 0b010]),
        '8' => (3, [0b111, 0b101, 0b111, 0b101, 0b111]),
        '9' => (3, [0b111, 0b101, 0b111, 0b001, 0b111]),
        'k' => (3, [0b101, 0b101, 0b110, 0b101, 0b101]),
        'M' => (3, [0b101, 0b111, 0b111, 0b101, 0b101]),
        '?' => (3, [0b111, 0b001, 0b010, 0b000, 0b010]),
        '!' => (1, [0b1, 0b1, 0b1, 0b0, 0b1]),
        '.' => (1, [0b0, 0b0, 0b0, 0b0, 0b1]),
        _ => (3, [0b000, 0b000, 0b111, 0b000, 0b000]),
    }
}

fn create_badge_icon(text: &str, scanning: bool, error: bool) -> HICON {
    let sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let scale_factor: usize = if sm >= 24 { 2 } else { 1 };
    let size = 16 * scale_factor;

    let mut logical = [0u32; 16 * 16];
    let border_col = if error {
        argb(255, 248, 113, 113)
    } else if scanning {
        argb(255, 96, 165, 250)
    } else {
        argb(255, 52, 211, 153)
    };
    let bg_col = argb(255, 24, 24, 30);
    let fg_col = argb(255, 248, 250, 252);

    for y in 0..16usize {
        for x in 0..16usize {
            let corner = (x == 0 || x == 15) && (y == 0 || y == 15);
            if corner {
                continue;
            }
            let is_border = x == 0 || x == 15 || y == 0 || y == 15;
            logical[y * 16 + x] = if is_border { border_col } else { bg_col };
        }
    }

    let chars: Vec<(u8, [u8; 5])> = text.chars().map(glyph_3x5).collect();
    if !chars.is_empty() {
        let total_w: i32 =
            chars.iter().map(|(w, _)| *w as i32).sum::<i32>() + (chars.len() as i32 - 1);
        let mut cur_x = ((16 - total_w) / 2).max(1);
        let start_y = 6i32;

        for (w, rows) in chars {
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..w {
                    if (bits & (1 << (w - 1 - rx))) != 0 {
                        let px = cur_x + rx as i32;
                        let py = start_y + ry as i32;
                        if (1..15).contains(&px) && (1..15).contains(&py) {
                            logical[(py as usize) * 16 + (px as usize)] = fg_col;
                        }
                    }
                }
            }
            cur_x += w as i32 + 1;
        }
    }

    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size as i32,
        biHeight: -(size as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };

    let screen_dc = unsafe { GetDC(std::ptr::null_mut()) };
    let mut bits_ptr: *mut c_void = std::ptr::null_mut();
    let hbm_color = unsafe {
        CreateDIBSection(
            screen_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            std::ptr::null_mut(),
            0,
        )
    };
    unsafe {
        ReleaseDC(std::ptr::null_mut(), screen_dc);
    }

    if hbm_color.is_null() || bits_ptr.is_null() {
        if !hbm_color.is_null() {
            unsafe { DeleteObject(hbm_color as HGDIOBJ) };
        }
        return std::ptr::null_mut();
    }

    let pixels = unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u32, size * size) };
    for y in 0..size {
        let ly = y / scale_factor;
        for x in 0..size {
            let lx = x / scale_factor;
            pixels[y * size + x] = logical[ly * 16 + lx];
        }
    }

    let mask_bits = [0u8; 128];
    let hbm_mask = unsafe {
        CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            mask_bits.as_ptr() as *const c_void,
        )
    };

    let icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let hicon = unsafe { CreateIconIndirect(&icon_info) };

    unsafe {
        if !hbm_mask.is_null() {
            DeleteObject(hbm_mask as HGDIOBJ);
        }
        DeleteObject(hbm_color as HGDIOBJ);
    }
    hicon
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    buf.fill(0);
    let mut i = 0;
    for u in text.encode_utf16() {
        if i >= 127 {
            break;
        }
        buf[i] = u;
        i += 1;
    }
    buf[i] = 0;
}

fn build_tooltip(state: &UiState) -> String {
    let snap = state.shared.snapshot();
    let dirs = state.dirs.borrow();
    if dirs.is_empty() {
        return "Выберите папки (.pcm / .wav / .txt)".to_string();
    }
    if snap.all_error {
        let code = if snap.last_error_code != 0 {
            format!(" (код {})", snap.last_error_code)
        } else {
            String::new()
        };
        return if dirs.len() == 1 {
            format!("Папка недоступна{code}:\n{}", dirs[0].to_string_lossy())
        } else {
            format!("Все папки недоступны ({}){code}", dirs.len())
        };
    }

    let scan_tag = if snap.any_scanning { " [скан...]" } else { "" };
    let err_tag = if snap.any_error {
        format!(" (! недоступно: {})", snap.error_count)
    } else {
        String::new()
    };

    if dirs.len() == 1 {
        format!(
            "Войсов: {} | SMS: {}{scan_tag}{err_tag}\n{}",
            format_count(snap.voices_total),
            format_count(snap.sms_total),
            dirs[0].to_string_lossy()
        )
    } else {
        let names: Vec<String> = dirs
            .iter()
            .take(4)
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned())
            })
            .collect();
        let more = if dirs.len() > 4 {
            format!(" и ещё {}", dirs.len() - 4)
        } else {
            String::new()
        };
        format!(
            "Войсов: {} | SMS: {}{scan_tag}{err_tag}\nПапок ({}): {}{more}",
            format_count(snap.voices_total),
            format_count(snap.sms_total),
            dirs.len(),
            names.join(", ")
        )
    }
}

fn sync_tray_icon(state: &UiState, add: bool) {
    let hwnd = state.hwnd.get();
    if hwnd.is_null() {
        return;
    }
    let snap = state.shared.snapshot();
    let total_all = snap.voices_total + snap.sms_total;
    let b_text = badge_text(total_all, snap.folder_count > 0, snap.all_error);
    let sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let key = format!(
        "{b_text}:{}:{}:{sm}",
        snap.any_scanning as u8, snap.any_error as u8
    );

    let mut old_icon: HICON = std::ptr::null_mut();
    let mut current_icon = state.tray_hicon.get();
    if add || current_icon.is_null() || key != *state.last_badge_key.borrow() {
        let new_icon = create_badge_icon(&b_text, snap.any_scanning, snap.any_error);
        if !new_icon.is_null() {
            old_icon = current_icon;
            current_icon = new_icon;
            state.tray_hicon.set(new_icon);
            *state.last_badge_key.borrow_mut() = key;
        }
    }

    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = if add {
        NIF_MESSAGE | NIF_ICON | NIF_TIP
    } else {
        NIF_ICON | NIF_TIP
    };
    nid.uCallbackMessage = WM_APP_TRAY;
    nid.hIcon = current_icon;
    fill_tip(&mut nid.szTip, &build_tooltip(state));

    unsafe {
        Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);
        if !old_icon.is_null() {
            DestroyIcon(old_icon);
        }
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn build_segments(state: &UiState) -> Vec<(String, HFONT, u32)> {
    let fl = state.hfont_label.get();
    let fv = state.hfont_value.get();
    let snap = state.shared.snapshot();

    if snap.folder_count == 0 {
        return vec![("Выберите папки...".to_string(), fl, rgb(229, 231, 235))];
    }
    if snap.all_error {
        let msg = if snap.folder_count == 1 {
            "Папка недоступна"
        } else {
            "Папки недоступны"
        };
        return vec![(msg.to_string(), fl, rgb(252, 165, 165))];
    }
    vec![
        ("Войсов: ".to_string(), fl, rgb(156, 163, 175)),
        (format_count(snap.voices_total), fv, rgb(249, 250, 251)),
        ("  |  ".to_string(), fl, rgb(82, 82, 91)),
        ("SMS: ".to_string(), fl, rgb(156, 163, 175)),
        (format_count(snap.sms_total), fv, rgb(249, 250, 251)),
    ]
}

fn measure_bar_size(state: &UiState, segments: &[(String, HFONT, u32)]) -> (i32, i32) {
    let hwnd = state.hwnd.get();
    let m = BarMetrics::for_size(state.bar_size.get(), state.dpi.get());
    let hdc = unsafe { GetDC(hwnd) };
    let mut text_w = 0i32;

    if !hdc.is_null() {
        let mut sz = SIZE { cx: 0, cy: 0 };
        for (text, font, _) in segments {
            let wide: Vec<u16> = text.encode_utf16().collect();
            let old = unsafe { SelectObject(hdc, *font as HGDIOBJ) };
            unsafe {
                GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut sz);
                SelectObject(hdc, old);
            }
            text_w += sz.cx;
        }
        unsafe {
            ReleaseDC(hwnd, hdc);
        }
    }

    let w = m.pad_left + m.dot_gap + text_w + m.pad_right;
    (w, m.height)
}

fn update_bar_geometry(state: &UiState) {
    let hwnd = state.hwnd.get();
    if hwnd.is_null() || !state.show_bar.get() {
        return;
    }
    let segments = build_segments(state);
    let (new_w, new_h) = measure_bar_size(state, &segments);

    let mut cur = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetWindowRect(hwnd, &mut cur);
    }
    if (cur.right - cur.left) != new_w || (cur.bottom - cur.top) != new_h {
        let (x, y, flags) = if state.user_moved.get() {
            (0, 0, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)
        } else {
            (
                cur.right - new_w,
                cur.bottom - new_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        unsafe {
            SetWindowPos(hwnd, std::ptr::null_mut(), x, y, new_w, new_h, flags);
        }
    }
}

fn refresh_ui(state: &UiState) {
    sync_tray_icon(state, false);
    if state.show_bar.get() {
        update_bar_geometry(state);
        unsafe {
            InvalidateRect(state.hwnd.get(), std::ptr::null(), 0);
        }
    }
}

fn apply_directories(state: &UiState, new_dirs: Vec<PathBuf>) {
    let actual = if let Some(ref mut eng) = *state.engine.borrow_mut() {
        eng.set_directories(new_dirs)
    } else {
        deduplicate_folders(new_dirs)
    };
    *state.dirs.borrow_mut() = actual;
    save_config(state);
    refresh_ui(state);
}

fn set_bar_size(state: &UiState, new_size: BarSize) {
    state.bar_size.set(new_size);
    replace_fonts(state, state.dpi.get());
    if !state.show_bar.get() {
        state.show_bar.set(true);
        unsafe {
            ShowWindow(state.hwnd.get(), SW_SHOWNOACTIVATE);
        }
    }
    update_bar_geometry(state);
    unsafe {
        InvalidateRect(state.hwnd.get(), std::ptr::null(), 0);
    }
    save_config(state);
}

fn open_folder_picker(state: &Rc<UiState>, mode: PickerMode) {
    if state.picking_active.swap(true, Ordering::AcqRel) {
        return;
    }
    let hwnd_raw = state.hwnd.get() as usize;
    let start_dir = state.dirs.borrow().last().cloned();
    let slot = Arc::clone(&state.picked_slot);
    let active = Arc::clone(&state.picking_active);

    std::thread::spawn(move || {
        let title = match mode {
            PickerMode::Replace => "Выберите одну или несколько папок (Ctrl/Shift)",
            PickerMode::Add => "Добавить папки (Ctrl/Shift для нескольких)",
        };
        let mut dialog = rfd::FileDialog::new().set_title(title);
        if let Some(ref d) = start_dir {
            if d.is_dir() {
                dialog = dialog.set_directory(d);
            }
        }
        let picked = dialog.pick_folders();
        active.store(false, Ordering::Release);

        if let Some(paths) = picked {
            if !paths.is_empty() {
                *slot.lock().unwrap() = Some((mode, paths));
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_APP_FOLDERS_PICKED, 0, 0);
                }
            }
        }
    });
}

fn open_in_explorer(hwnd: HWND, dir: &Path) {
    let w_op = to_wide("open");
    let w_path = to_wide_path(dir);
    unsafe {
        ShellExecuteW(
            hwnd,
            w_op.as_ptr(),
            w_path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn show_context_menu(state: &Rc<UiState>) {
    let hwnd = state.hwnd.get();
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
    }
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    let dirs = state.dirs.borrow().clone();
    let bar_flag = MF_STRING | if state.show_bar.get() { MF_CHECKED } else { MF_UNCHECKED };
    let top_flag = MF_STRING
        | if state.always_on_top.get() {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let cur_size = state.bar_size.get();
    let size_flag = |target: BarSize| {
        MF_STRING | if cur_size == target { MF_CHECKED } else { MF_UNCHECKED }
    };

    unsafe {
        AppendMenuW(
            menu,
            MF_STRING,
            IDM_PICK_FOLDERS as usize,
            to_wide("Выбрать папки...").as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING,
            IDM_ADD_FOLDERS as usize,
            to_wide("Добавить папки...").as_ptr(),
        );

        if !dirs.is_empty() {
            let remove_menu = CreatePopupMenu();
            if !remove_menu.is_null() {
                for (idx, p) in dirs.iter().take(50).enumerate() {
                    let label = format!("{}. {}", idx + 1, p.to_string_lossy());
                    AppendMenuW(
                        remove_menu,
                        MF_STRING,
                        (IDM_REMOVE_BASE + idx as i32) as usize,
                        to_wide(&label).as_ptr(),
                    );
                }
                if dirs.len() > 1 {
                    AppendMenuW(remove_menu, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(
                        remove_menu,
                        MF_STRING,
                        IDM_CLEAR_ALL as usize,
                        to_wide("Очистить все папки").as_ptr(),
                    );
                }
                let title = format!("Убрать папку ({})", dirs.len());
                AppendMenuW(
                    menu,
                    MF_STRING | MF_POPUP,
                    remove_menu as usize,
                    to_wide(&title).as_ptr(),
                );
            }

            if dirs.len() == 1 {
                AppendMenuW(
                    menu,
                    MF_STRING,
                    IDM_OPEN_BASE as usize,
                    to_wide("Открыть в Проводнике").as_ptr(),
                );
            } else {
                let open_menu = CreatePopupMenu();
                if !open_menu.is_null() {
                    for (idx, p) in dirs.iter().take(50).enumerate() {
                        let label = format!("{}. {}", idx + 1, p.to_string_lossy());
                        AppendMenuW(
                            open_menu,
                            MF_STRING,
                            (IDM_OPEN_BASE + idx as i32) as usize,
                            to_wide(&label).as_ptr(),
                        );
                    }
                    AppendMenuW(
                        menu,
                        MF_STRING | MF_POPUP,
                        open_menu as usize,
                        to_wide("Открыть в Проводнике").as_ptr(),
                    );
                }
            }

            AppendMenuW(
                menu,
                MF_STRING,
                IDM_RESCAN as usize,
                to_wide("Пересканировать всё").as_ptr(),
            );
        }

        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());

        let size_menu = CreatePopupMenu();
        if !size_menu.is_null() {
            AppendMenuW(
                size_menu,
                size_flag(BarSize::Small),
                IDM_SIZE_SMALL as usize,
                to_wide("Маленький").as_ptr(),
            );
            AppendMenuW(
                size_menu,
                size_flag(BarSize::Medium),
                IDM_SIZE_MEDIUM as usize,
                to_wide("Средний").as_ptr(),
            );
            AppendMenuW(
                size_menu,
                size_flag(BarSize::Large),
                IDM_SIZE_LARGE as usize,
                to_wide("Большой").as_ptr(),
            );
            AppendMenuW(
                menu,
                MF_STRING | MF_POPUP,
                size_menu as usize,
                to_wide("Размер окна").as_ptr(),
            );
        }

        AppendMenuW(
            menu,
            bar_flag,
            IDM_TOGGLE_BAR as usize,
            to_wide("Мини-панель на экране").as_ptr(),
        );
        AppendMenuW(
            menu,
            top_flag,
            IDM_TOGGLE_TOPMOST as usize,
            to_wide("Поверх всех окон").as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, IDM_EXIT as usize, to_wide("Выход").as_ptr());

        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);

        if cmd == IDM_PICK_FOLDERS {
            open_folder_picker(state, PickerMode::Replace);
        } else if cmd == IDM_ADD_FOLDERS {
            open_folder_picker(state, PickerMode::Add);
        } else if cmd == IDM_CLEAR_ALL {
            apply_directories(state, Vec::new());
        } else if (IDM_OPEN_BASE..IDM_OPEN_BASE + 1000).contains(&cmd) {
            let idx = (cmd - IDM_OPEN_BASE) as usize;
            if let Some(p) = dirs.get(idx) {
                open_in_explorer(hwnd, p);
            }
        } else if (IDM_REMOVE_BASE..IDM_REMOVE_BASE + 1000).contains(&cmd) {
            let idx = (cmd - IDM_REMOVE_BASE) as usize;
            if idx < dirs.len() {
                let mut next = dirs;
                next.remove(idx);
                apply_directories(state, next);
            }
        } else if cmd == IDM_RESCAN {
            if let Some(ref eng) = *state.engine.borrow() {
                eng.rescan_all();
            }
        } else if cmd == IDM_SIZE_SMALL {
            set_bar_size(state, BarSize::Small);
        } else if cmd == IDM_SIZE_MEDIUM {
            set_bar_size(state, BarSize::Medium);
        } else if cmd == IDM_SIZE_LARGE {
            set_bar_size(state, BarSize::Large);
        } else if cmd == IDM_TOGGLE_BAR {
            let next = !state.show_bar.get();
            state.show_bar.set(next);
            if next {
                update_bar_geometry(state);
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            } else {
                ShowWindow(hwnd, SW_HIDE);
            }
            save_config(state);
        } else if cmd == IDM_TOGGLE_TOPMOST {
            let next = !state.always_on_top.get();
            state.always_on_top.set(next);
            let z = if next { HWND_TOPMOST } else { HWND_NOTOPMOST };
            SetWindowPos(hwnd, z, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            save_config(state);
        } else if cmd == IDM_EXIT {
            DestroyWindow(hwnd);
        }
    }
}

fn paint_bar(hwnd: HWND, state: &UiState) {
    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_null() {
        return;
    }

    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut rc);
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 0 || h <= 0 {
        unsafe {
            EndPaint(hwnd, &ps);
        }
        return;
    }

    let m = BarMetrics::for_size(state.bar_size.get(), state.dpi.get());
    let mem_dc = unsafe { CreateCompatibleDC(hdc) };
    let mem_bmp = unsafe { CreateCompatibleBitmap(hdc, w, h) };
    let old_bmp = unsafe { SelectObject(mem_dc, mem_bmp as HGDIOBJ) };

    let bg_brush = unsafe { CreateSolidBrush(rgb(24, 24, 28)) };
    let border_pen = unsafe { CreatePen(PS_SOLID as i32, 1, rgb(58, 58, 68)) };
    unsafe {
        FillRect(mem_dc, &rc, bg_brush);
        let old_pen = SelectObject(mem_dc, border_pen as HGDIOBJ);
        let old_br = SelectObject(mem_dc, bg_brush as HGDIOBJ);
        RoundRect(mem_dc, 0, 0, w, h, m.radius, m.radius);
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_br);
    }

    let snap = state.shared.snapshot();
    let dot_col = if snap.any_error {
        rgb(248, 113, 113)
    } else if snap.any_scanning {
        rgb(96, 165, 250)
    } else if snap.folder_count > 0 {
        rgb(52, 211, 153)
    } else {
        rgb(156, 163, 175)
    };
    let dot_x = m.pad_left;
    let dot_y = (h - m.dot_size) / 2;
    let dot_brush = unsafe { CreateSolidBrush(dot_col) };
    let dot_pen = unsafe { CreatePen(PS_SOLID as i32, 1, dot_col) };
    unsafe {
        let old_pen = SelectObject(mem_dc, dot_pen as HGDIOBJ);
        let old_br = SelectObject(mem_dc, dot_brush as HGDIOBJ);
        Ellipse(mem_dc, dot_x, dot_y, dot_x + m.dot_size, dot_y + m.dot_size);
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_br);
    }

    unsafe {
        SetBkMode(mem_dc, TRANSPARENT as i32);
    }
    let segments = build_segments(state);
    let mut cur_x = dot_x + m.dot_gap;
    let mut sz = SIZE { cx: 0, cy: 0 };

    for (text, font, col) in &segments {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let old_f = SelectObject(mem_dc, *font as HGDIOBJ);
            GetTextExtentPoint32W(mem_dc, wide.as_ptr(), wide.len() as i32, &mut sz);
            let y = (h - sz.cy) / 2;
            SetTextColor(mem_dc, *col);
            TextOutW(mem_dc, cur_x, y, wide.as_ptr(), wide.len() as i32);
            SelectObject(mem_dc, old_f);
        }
        cur_x += sz.cx;
    }

    unsafe {
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp as HGDIOBJ);
        DeleteDC(mem_dc);
        DeleteObject(bg_brush as HGDIOBJ);
        DeleteObject(border_pen as HGDIOBJ);
        DeleteObject(dot_brush as HGDIOBJ);
        DeleteObject(dot_pen as HGDIOBJ);
        EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state) = get_ui_state() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };

    if state.wm_taskbar_created != 0 && msg == state.wm_taskbar_created {
        sync_tray_icon(&state, true);
        return 0;
    }

    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_bar(hwnd, &state);
            0
        }
        WM_NCHITTEST => HTCAPTION as LRESULT,
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            show_context_menu(&state);
            0
        }
        WM_LBUTTONDBLCLK | WM_NCLBUTTONDBLCLK => {
            let mode = if state.dirs.borrow().is_empty() {
                PickerMode::Replace
            } else {
                PickerMode::Add
            };
            open_folder_picker(&state, mode);
            0
        }
        WM_EXITSIZEMOVE => {
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetWindowRect(hwnd, &mut rc);
            state.user_moved.set(true);
            state.saved_pos.set(Some((rc.left, rc.top)));
            save_config(&state);
            0
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xFFFF) as u32;
            if new_dpi > 0 && new_dpi != state.dpi.get() {
                replace_fonts(&state, new_dpi);
                update_bar_geometry(&state);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_APP_TRAY => {
            match lparam as u32 {
                WM_RBUTTONUP => show_context_menu(&state),
                WM_LBUTTONDBLCLK => open_folder_picker(&state, PickerMode::Replace),
                _ => {}
            }
            0
        }
        WM_APP_UPDATE => {
            state.shared.clear_notify_pending();
            let now = Instant::now();
            let too_soon = state
                .last_paint_time
                .get()
                .map(|t| now.duration_since(t) < Duration::from_millis(45))
                .unwrap_or(false);
            if too_soon {
                if !state.timer_active.get() {
                    state.timer_active.set(true);
                    SetTimer(hwnd, IDT_COALESCE, 45, None);
                }
            } else {
                state.last_paint_time.set(Some(now));
                refresh_ui(&state);
            }
            0
        }
        WM_TIMER => {
            if wparam == IDT_COALESCE {
                KillTimer(hwnd, IDT_COALESCE);
                state.timer_active.set(false);
                state.last_paint_time.set(Some(Instant::now()));
                refresh_ui(&state);
            }
            0
        }
        WM_APP_FOLDERS_PICKED => {
            if let Some((mode, picked)) = state.picked_slot.lock().unwrap().take() {
                let next_dirs = match mode {
                    PickerMode::Replace => picked,
                    PickerMode::Add => {
                        let mut combined = state.dirs.borrow().clone();
                        combined.extend(picked);
                        combined
                    }
                };
                apply_directories(&state, next_dirs);
            }
            0
        }
        WM_DESTROY => {
            if state.timer_active.get() {
                KillTimer(hwnd, IDT_COALESCE);
                state.timer_active.set(false);
            }
            state.shared.clear_hwnd();
            *state.engine.borrow_mut() = None;
            remove_tray_icon(hwnd);

            let icon = state.tray_hicon.get();
            if !icon.is_null() {
                DestroyIcon(icon);
                state.tray_hicon.set(std::ptr::null_mut());
            }
            let fl = state.hfont_label.get();
            if !fl.is_null() {
                DeleteObject(fl as HGDIOBJ);
                state.hfont_label.set(std::ptr::null_mut());
            }
            let fv = state.hfont_value.get();
            if !fv.is_null() {
                DeleteObject(fv as HGDIOBJ);
                state.hfont_value.set(std::ptr::null_mut());
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn is_on_virtual_screen(x: i32, y: i32) -> bool {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        x >= vx && x < vx + vw - 30 && y >= vy && y < vy + vh - 20
    }
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let mut cfg = load_config();
    let cli_dirs: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(|a| clean_display_path(&PathBuf::from(a)))
        .filter(|p| scanner::normalize_paths(p).is_some())
        .collect();
    if !cli_dirs.is_empty() {
        cfg.dirs = deduplicate_folders(cli_dirs);
    }

    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = to_wide("AudioTrayCounterBarClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let wm_taskbar_created = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };
    let shared = Arc::new(SharedState::new(WM_APP_UPDATE));
    let (fl, fv) = create_fonts_for_dpi(96, cfg.bar_size);

    let saved_pos = match (cfg.pos_x, cfg.pos_y) {
        (Some(x), Some(y)) if is_on_virtual_screen(x, y) => Some((x, y)),
        _ => None,
    };

    let state = Rc::new(UiState {
        hwnd: Cell::new(std::ptr::null_mut()),
        shared: Arc::clone(&shared),
        engine: RefCell::new(None),
        dirs: RefCell::new(cfg.dirs.clone()),
        picked_slot: Arc::new(Mutex::new(None)),
        picking_active: Arc::new(AtomicBool::new(false)),
        show_bar: Cell::new(cfg.show_bar),
        always_on_top: Cell::new(cfg.always_on_top),
        bar_size: Cell::new(cfg.bar_size),
        user_moved: Cell::new(saved_pos.is_some()),
        saved_pos: Cell::new(saved_pos),
        dpi: Cell::new(96),
        hfont_label: Cell::new(fl),
        hfont_value: Cell::new(fv),
        tray_hicon: Cell::new(std::ptr::null_mut()),
        last_badge_key: RefCell::new(String::new()),
        last_paint_time: Cell::new(None),
        timer_active: Cell::new(false),
        wm_taskbar_created,
    });

    UI_STATE.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&state));
    });

    let ex_style = WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE
        | if cfg.always_on_top { WS_EX_TOPMOST } else { 0 };
    let title = to_wide("Audio Counter");
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            220,
            30,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    state.hwnd.set(hwnd);
    shared.set_hwnd(hwnd);

    let dpi = unsafe {
        let d = GetDpiForWindow(hwnd);
        if d == 0 { 96 } else { d }
    };
    if dpi != 96 {
        replace_fonts(&state, dpi);
    }

    unsafe {
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &pref as *const _ as *const c_void,
            std::mem::size_of_val(&pref) as u32,
        );
    }

    let segments = build_segments(&state);
    let (w, h) = measure_bar_size(&state, &segments);
    let (init_x, init_y) = if let Some((sx, sy)) = saved_pos {
        (sx, sy)
    } else {
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut c_void, 0);
        }
        (
            work.right - w - scale(12, dpi),
            work.bottom - h - scale(10, dpi),
        )
    };

    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            init_x,
            init_y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if cfg.show_bar {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }

    sync_tray_icon(&state, true);
    let initial_empty = cfg.dirs.is_empty();
    *state.engine.borrow_mut() = Some(WatcherEngine::new(Arc::clone(&shared), cfg.dirs));

    if initial_empty {
        open_folder_picker(&state, PickerMode::Replace);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    UI_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}