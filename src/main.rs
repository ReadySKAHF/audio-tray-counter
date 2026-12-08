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
    EndPaint, FillRect, GetDC, GetTextExtentPoint32W, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect,
    ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor, TextOutW, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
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
    GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    IsDialogMessageW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TrackPopupMenu, TranslateMessage, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW,
    HICON, HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST, ICONINFO, IDC_ARROW, MF_CHECKED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SM_CXSMICON, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNORMAL, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_LBUTTONDBLCLK, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCRBUTTONUP, WM_NULL, WM_PAINT,
    WM_RBUTTONUP, WM_SETFONT, WM_TIMER, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_DLGMODALFRAME, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE,
};

use watcher::{
    clean_display_path, deduplicate_folders, ProfileInput, ProfileSnapshot, SharedState,
    WatcherEngine,
};

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_UPDATE: u32 = WM_APP + 2;
const WM_APP_FOLDERS_PICKED: u32 = WM_APP + 3;
const IDT_COALESCE: usize = 1;

const ES_AUTOHSCROLL: u32 = 0x0080;
const EM_SETSEL: u32 = 0x00B1;
const BS_DEFPUSHBUTTON: u32 = 0x0001;
const BS_PUSHBUTTON: u32 = 0x0000;
const WM_NEXTDLGCTL: u32 = 0x0028;

#[derive(Clone)]
enum PickerTarget {
    CreateProfile(String),
    ReplaceProfileDirs(u64),
    AddProfileDirs(u64),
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
    row_height: i32,
    pad_left: i32,
    dot_size: i32,
    dot_gap: i32,
    name_gap: i32,
    pad_right: i32,
    radius: i32,
}

impl BarMetrics {
    fn for_size(size: BarSize, dpi: u32) -> Self {
        match size {
            BarSize::Small => Self {
                font_height: -((17 * dpi as i32 + 72) / 144),
                row_height: scale(23, dpi),
                pad_left: scale(8, dpi),
                dot_size: scale(5, dpi),
                dot_gap: scale(10, dpi),
                name_gap: scale(10, dpi),
                pad_right: scale(9, dpi),
                radius: scale(6, dpi),
            },
            BarSize::Medium => Self {
                font_height: -((20 * dpi as i32 + 72) / 144),
                row_height: scale(29, dpi),
                pad_left: scale(10, dpi),
                dot_size: scale(7, dpi),
                dot_gap: scale(13, dpi),
                name_gap: scale(12, dpi),
                pad_right: scale(11, dpi),
                radius: scale(8, dpi),
            },
            BarSize::Large => Self {
                font_height: -((26 * dpi as i32 + 72) / 144),
                row_height: scale(38, dpi),
                pad_left: scale(14, dpi),
                dot_size: scale(9, dpi),
                dot_gap: scale(17, dpi),
                name_gap: scale(16, dpi),
                pad_right: scale(15, dpi),
                radius: scale(10, dpi),
            },
        }
    }
}

#[derive(Clone)]
struct ProfileData {
    id: u64,
    name: String,
    dirs: Vec<PathBuf>,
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
    profiles: Vec<ProfileData>,
    show_bar: bool,
    always_on_top: bool,
    bar_size: BarSize,
    pos_x: Option<i32>,
    pos_y: Option<i32>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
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

    let mut next_id = 1u64;
    let mut cur_name: Option<String> = None;
    let mut cur_dirs: Vec<PathBuf> = Vec::new();
    let mut in_profile = false;
    let mut legacy_dirs: Vec<PathBuf> = Vec::new();

    let flush = |profiles: &mut Vec<ProfileData>,
                 next_id: &mut u64,
                 name: Option<String>,
                 dirs: Vec<PathBuf>| {
        let label = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Профиль {}", *next_id));
        profiles.push(ProfileData {
            id: *next_id,
            name: label,
            dirs: deduplicate_folders(dirs),
        });
        *next_id += 1;
    };

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "[profile]" {
            if in_profile {
                flush(
                    &mut cfg.profiles,
                    &mut next_id,
                    cur_name.take(),
                    std::mem::take(&mut cur_dirs),
                );
            }
            in_profile = true;
            cur_name = None;
            cur_dirs.clear();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if in_profile {
            match key {
                "name" if !val.is_empty() => cur_name = Some(val.to_string()),
                "dir" if !val.is_empty() => cur_dirs.push(PathBuf::from(val)),
                _ => {}
            }
        } else {
            match key {
                "dir" if !val.is_empty() => legacy_dirs.push(PathBuf::from(val)),
                "show_bar" => cfg.show_bar = val != "0",
                "always_on_top" => cfg.always_on_top = val != "0",
                "bar_size" => cfg.bar_size = BarSize::from_str(val),
                "pos_x" => cfg.pos_x = val.parse().ok(),
                "pos_y" => cfg.pos_y = val.parse().ok(),
                _ => {}
            }
        }
    }

    if in_profile {
        flush(&mut cfg.profiles, &mut next_id, cur_name, cur_dirs);
    } else if !legacy_dirs.is_empty() {
        flush(&mut cfg.profiles, &mut next_id, None, legacy_dirs);
    }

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
    for p in state.profiles.borrow().iter() {
        out.push_str("\n[profile]\n");
        out.push_str(&format!("name={}\n", p.name));
        for d in &p.dirs {
            out.push_str(&format!("dir={}\n", d.to_string_lossy()));
        }
    }
    let _ = std::fs::write(path, out);
}

struct UiState {
    hwnd: Cell<HWND>,
    shared: Arc<SharedState>,
    engine: RefCell<Option<WatcherEngine>>,
    profiles: RefCell<Vec<ProfileData>>,
    next_profile_id: Cell<u64>,
    picked_slot: Arc<Mutex<Option<(PickerTarget, Vec<PathBuf>)>>>,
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

// --- Модальное окно ввода названия профиля ---
struct PromptState {
    h_edit: HWND,
    bg_brush: HBRUSH,
    done: bool,
    result: Option<String>,
}

thread_local! {
    static PROMPT_STATE: RefCell<Option<PromptState>> = const { RefCell::new(None) };
    static PROMPT_CLASS_REG: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn prompt_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CTLCOLORSTATIC => {
            let bg = PROMPT_STATE.with(|c| c.borrow().as_ref().map(|s| s.bg_brush));
            if let Some(br) = bg {
                SetBkMode(wparam as HDC, TRANSPARENT as i32);
                return br as LRESULT;
            }
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if id == 1 {
                let h_edit = PROMPT_STATE.with(|c| c.borrow().as_ref().map(|s| s.h_edit));
                if let Some(edit) = h_edit {
                    let len = GetWindowTextLengthW(edit);
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let actual = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32);
                    let text = String::from_utf16_lossy(&buf[..actual.max(0) as usize])
                        .trim()
                        .to_string();
                    if text.is_empty() {
                        SendMessageW(hwnd, WM_NEXTDLGCTL, edit as usize, 1);
                        return 0;
                    }
                    PROMPT_STATE.with(|c| {
                        if let Some(ref mut st) = *c.borrow_mut() {
                            st.result = Some(text);
                            st.done = true;
                        }
                    });
                    DestroyWindow(hwnd);
                }
                return 0;
            } else if id == 2 {
                PROMPT_STATE.with(|c| {
                    if let Some(ref mut st) = *c.borrow_mut() {
                        st.result = None;
                        st.done = true;
                    }
                });
                DestroyWindow(hwnd);
                return 0;
            }
        }
        WM_CLOSE => {
            PROMPT_STATE.with(|c| {
                if let Some(ref mut st) = *c.borrow_mut() {
                    st.result = None;
                    st.done = true;
                }
            });
            DestroyWindow(hwnd);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn prompt_profile_name(title: &str, default_name: &str, dpi: u32) -> Option<String> {
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = to_wide("AudioCounterPromptClass");
    let bg_brush = unsafe { CreateSolidBrush(rgb(245, 245, 247)) };

    let already_reg = PROMPT_CLASS_REG.with(|c| c.get());
    if !already_reg {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(prompt_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
            hbrBackground: bg_brush,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        unsafe {
            RegisterClassExW(&wc);
        }
        PROMPT_CLASS_REG.with(|c| c.set(true));
    }

    let win_w = scale(320, dpi);
    let win_h = scale(136, dpi);
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut c_void, 0);
    }
    let pos_x = work.left + (work.right - work.left - win_w) / 2;
    let pos_y = work.top + (work.bottom - work.top - win_h) / 2;

    let h_dlg = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_DLGMODALFRAME,
            class_name.as_ptr(),
            to_wide(title).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            pos_x,
            pos_y,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if h_dlg.is_null() {
        if !already_reg {
            unsafe { DeleteObject(bg_brush as HGDIOBJ); }
        }
        return None;
    }

    let font_h = -((9 * dpi as i32 + 36) / 72);
    let h_font = unsafe {
        CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH as u32) | (FF_DONTCARE as u32),
            to_wide("Segoe UI").as_ptr(),
        )
    };

    let pad = scale(14, dpi);
    let mut client = RECT {
        left: 0,
        top: 0,
        right: win_w,
        bottom: win_h,
    };
    unsafe {
        GetClientRect(h_dlg, &mut client);
    }
    let cw = client.right - client.left;

    let h_label = unsafe {
        CreateWindowExW(
            0,
            to_wide("STATIC").as_ptr(),
            to_wide("Название профиля:").as_ptr(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale(12, dpi),
            cw - pad * 2,
            scale(18, dpi),
            h_dlg,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    let h_edit = unsafe {
        CreateWindowExW(
            0,
            to_wide("EDIT").as_ptr(),
            to_wide(default_name).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL,
            pad,
            scale(33, dpi),
            cw - pad * 2,
            scale(24, dpi),
            h_dlg,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    let btn_w = scale(84, dpi);
    let btn_h = scale(26, dpi);
    let btn_y = scale(67, dpi);
    let h_ok = unsafe {
        CreateWindowExW(
            0,
            to_wide("BUTTON").as_ptr(),
            to_wide("ОК").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON,
            cw - pad - btn_w * 2 - scale(8, dpi),
            btn_y,
            btn_w,
            btn_h,
            h_dlg,
            1usize as _,
            hinstance,
            std::ptr::null(),
        )
    };
    let h_cancel = unsafe {
        CreateWindowExW(
            0,
            to_wide("BUTTON").as_ptr(),
            to_wide("Отмена").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            cw - pad - btn_w,
            btn_y,
            btn_w,
            btn_h,
            h_dlg,
            2usize as _,
            hinstance,
            std::ptr::null(),
        )
    };

    unsafe {
        for ctrl in [h_label, h_edit, h_ok, h_cancel] {
            SendMessageW(ctrl, WM_SETFONT, h_font as usize, 1);
        }
    }

    PROMPT_STATE.with(|c| {
        *c.borrow_mut() = Some(PromptState {
            h_edit,
            bg_brush,
            done: false,
            result: None,
        });
    });

    unsafe {
        ShowWindow(h_dlg, SW_SHOWNORMAL);
        SetForegroundWindow(h_dlg);
        SendMessageW(h_dlg, WM_NEXTDLGCTL, h_edit as usize, 1);
        SendMessageW(h_edit, EM_SETSEL, 0, -1);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let done = PROMPT_STATE.with(|c| c.borrow().as_ref().map(|s| s.done).unwrap_or(true));
        if done {
            break;
        }
        let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            if ret == 0 {
                unsafe {
                    PostQuitMessage(msg.wParam as i32);
                }
            }
            break;
        }
        if unsafe { IsDialogMessageW(h_dlg, &msg) } != 0 {
            continue;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let result = PROMPT_STATE.with(|c| c.borrow_mut().take().and_then(|s| s.result));
    unsafe {
        DeleteObject(h_font as HGDIOBJ);
        if already_reg {
            DeleteObject(bg_brush as HGDIOBJ);
        }
    }
    result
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

fn build_tooltip(snaps: &[ProfileSnapshot]) -> String {
    if snaps.is_empty() {
        return "Нет профилей — ПКМ → Создать профиль".to_string();
    }
    if snaps.len() == 1 {
        let s = &snaps[0];
        if s.folder_count == 0 {
            return format!("{}: нет папок", s.name);
        }
        if s.all_error {
            let code = if s.last_error_code != 0 {
                format!(" (код {})", s.last_error_code)
            } else {
                String::new()
            };
            return format!("{}: папка недоступна{code}", s.name);
        }
        let scan = if s.any_scanning { " [скан...]" } else { "" };
        return format!(
            "{}{scan}\nВойсов: {} | SMS: {}",
            s.name,
            format_count(s.voices_total),
            format_count(s.sms_total)
        );
    }

    let mut lines = Vec::new();
    for s in snaps.iter().take(4) {
        if s.all_error {
            lines.push(format!("{}: ошибка ({})", s.name, s.last_error_code));
        } else {
            lines.push(format!(
                "{}: В {} | S {}",
                s.name,
                format_count(s.voices_total),
                format_count(s.sms_total)
            ));
        }
    }
    if snaps.len() > 4 {
        lines.push(format!("...и ещё {}", snaps.len() - 4));
    }
    lines.join("\n")
}

fn sync_tray_icon(state: &UiState, add: bool, snaps: &[ProfileSnapshot]) {
    let hwnd = state.hwnd.get();
    if hwnd.is_null() {
        return;
    }
    let has_any_dirs = snaps.iter().any(|s| s.folder_count > 0);
    let all_error = has_any_dirs && snaps.iter().filter(|s| s.folder_count > 0).all(|s| s.all_error);
    let any_scanning = snaps.iter().any(|s| s.any_scanning);
    let any_error = snaps.iter().any(|s| s.any_error);
    let total_all: u64 = snaps.iter().map(|s| s.voices_total + s.sms_total).sum();

    let b_text = badge_text(total_all, has_any_dirs, all_error);
    let sm = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let key = format!("{b_text}:{}:{}:{sm}", any_scanning as u8, any_error as u8);

    let mut old_icon: HICON = std::ptr::null_mut();
    let mut current_icon = state.tray_hicon.get();
    if add || current_icon.is_null() || key != *state.last_badge_key.borrow() {
        let new_icon = create_badge_icon(&b_text, any_scanning, any_error);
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
    fill_tip(&mut nid.szTip, &build_tooltip(snaps));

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

fn row_right_segments(snap: &ProfileSnapshot, fl: HFONT, fv: HFONT) -> Vec<(String, HFONT, u32)> {
    if snap.folder_count == 0 {
        return vec![("(нет папок)".to_string(), fl, rgb(156, 163, 175))];
    }
    if snap.all_error {
        let msg = if snap.last_error_code != 0 {
            format!("Недоступно (код {})", snap.last_error_code)
        } else {
            "Папка недоступна".to_string()
        };
        return vec![(msg, fl, rgb(252, 165, 165))];
    }
    vec![
        ("Войсов: ".to_string(), fl, rgb(156, 163, 175)),
        (format_count(snap.voices_total), fv, rgb(249, 250, 251)),
        ("  |  ".to_string(), fl, rgb(82, 82, 91)),
        ("SMS: ".to_string(), fl, rgb(156, 163, 175)),
        (format_count(snap.sms_total), fv, rgb(249, 250, 251)),
    ]
}

fn measure_text_width(hdc: windows_sys::Win32::Graphics::Gdi::HDC, font: HFONT, text: &str) -> i32 {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut sz = SIZE { cx: 0, cy: 0 };
    unsafe {
        let old = SelectObject(hdc, font as HGDIOBJ);
        GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut sz);
        SelectObject(hdc, old);
    }
    sz.cx
}

/// Возвращает (total_w, total_h, max_name_w)
fn measure_window_layout(state: &UiState, snaps: &[ProfileSnapshot]) -> (i32, i32, i32) {
    let hwnd = state.hwnd.get();
    let m = BarMetrics::for_size(state.bar_size.get(), state.dpi.get());
    let fl = state.hfont_label.get();
    let fv = state.hfont_value.get();
    let hdc = unsafe { GetDC(hwnd) };

    if snaps.is_empty() {
        let text_w = if hdc.is_null() {
            160
        } else {
            measure_text_width(hdc, fl, "ПКМ → Создать профиль...")
        };
        if !hdc.is_null() {
            unsafe {
                ReleaseDC(hwnd, hdc);
            }
        }
        return (m.pad_left + m.dot_gap + text_w + m.pad_right, m.row_height, 0);
    }

    let mut max_name_w = 0i32;
    let mut max_right_w = 0i32;

    if !hdc.is_null() {
        for s in snaps {
            let nw = measure_text_width(hdc, fv, &s.name);
            if nw > max_name_w {
                max_name_w = nw;
            }
            let segs = row_right_segments(s, fl, fv);
            let rw: i32 = segs
                .iter()
                .map(|(txt, f, _)| measure_text_width(hdc, *f, txt))
                .sum();
            if rw > max_right_w {
                max_right_w = rw;
            }
        }
        unsafe {
            ReleaseDC(hwnd, hdc);
        }
    }

    let total_w = m.pad_left + m.dot_gap + max_name_w + m.name_gap + max_right_w + m.pad_right;
    let total_h = (snaps.len() as i32) * m.row_height;
    (total_w, total_h, max_name_w)
}

fn update_bar_geometry(state: &UiState, snaps: &[ProfileSnapshot]) {
    let hwnd = state.hwnd.get();
    if hwnd.is_null() || !state.show_bar.get() {
        return;
    }
    let (new_w, new_h, _) = measure_window_layout(state, snaps);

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
    let snaps = state.shared.snapshots();
    sync_tray_icon(state, false, &snaps);
    if state.show_bar.get() {
        update_bar_geometry(state, &snaps);
        unsafe {
            InvalidateRect(state.hwnd.get(), std::ptr::null(), 0);
        }
    }
}

fn sync_engine_profiles(state: &UiState) {
    let inputs: Vec<ProfileInput> = state
        .profiles
        .borrow()
        .iter()
        .map(|p| ProfileInput {
            id: p.id,
            name: p.name.clone(),
            dirs: p.dirs.clone(),
        })
        .collect();

    if let Some(ref mut eng) = *state.engine.borrow_mut() {
        let deduped_lists = eng.apply_profiles(inputs);
        let mut profs = state.profiles.borrow_mut();
        for (p, deduped) in profs.iter_mut().zip(deduped_lists.into_iter()) {
            p.dirs = deduped;
        }
    }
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
    let snaps = state.shared.snapshots();
    update_bar_geometry(state, &snaps);
    unsafe {
        InvalidateRect(state.hwnd.get(), std::ptr::null(), 0);
    }
    save_config(state);
}

fn start_folder_picker_thread(state: &Rc<UiState>, target: PickerTarget, start_dir: Option<PathBuf>) {
    let hwnd_raw = state.hwnd.get() as usize;
    let slot = Arc::clone(&state.picked_slot);
    let active = Arc::clone(&state.picking_active);

    std::thread::spawn(move || {
        let title = match &target {
            PickerTarget::CreateProfile(name) => {
                format!("Папки для профиля «{name}» (Ctrl/Shift для нескольких)")
            }
            PickerTarget::ReplaceProfileDirs(_) => {
                "Выберите папки профиля (Ctrl/Shift для нескольких)".to_string()
            }
            PickerTarget::AddProfileDirs(_) => {
                "Добавить папки в профиль (Ctrl/Shift для нескольких)".to_string()
            }
        };
        let mut dialog = rfd::FileDialog::new().set_title(&title);
        if let Some(ref d) = start_dir {
            if d.is_dir() {
                dialog = dialog.set_directory(d);
            }
        }
        let picked = dialog.pick_folders();
        active.store(false, Ordering::Release);

        if let Some(paths) = picked {
            if !paths.is_empty() {
                *slot.lock().unwrap() = Some((target, paths));
                unsafe {
                    PostMessageW(hwnd_raw as HWND, WM_APP_FOLDERS_PICKED, 0, 0);
                }
            }
        }
    });
}

fn create_profile_flow(state: &Rc<UiState>) {
    if state.picking_active.swap(true, Ordering::AcqRel) {
        return;
    }
    let default_name = format!("Профиль {}", state.profiles.borrow().len() + 1);
    let Some(name) = prompt_profile_name("Новый профиль", &default_name, state.dpi.get()) else {
        state.picking_active.store(false, Ordering::Release);
        return;
    };
    let start_dir = state
        .profiles
        .borrow()
        .last()
        .and_then(|p| p.dirs.last().cloned());
    start_folder_picker_thread(state, PickerTarget::CreateProfile(name), start_dir);
}

fn rename_profile_flow(state: &Rc<UiState>, profile_id: u64) {
    if state.picking_active.swap(true, Ordering::AcqRel) {
        return;
    }
    let current_name = state
        .profiles
        .borrow()
        .iter()
        .find(|p| p.id == profile_id)
        .map(|p| p.name.clone());
    let Some(cur) = current_name else {
        state.picking_active.store(false, Ordering::Release);
        return;
    };

    let res = prompt_profile_name("Переименовать профиль", &cur, state.dpi.get());
    state.picking_active.store(false, Ordering::Release);

    if let Some(new_name) = res {
        if let Some(p) = state
            .profiles
            .borrow_mut()
            .iter_mut()
            .find(|p| p.id == profile_id)
        {
            p.name = new_name.clone();
        }
        if let Some(ref eng) = *state.engine.borrow() {
            eng.rename_profile(profile_id, &new_name);
        }
        save_config(state);
        refresh_ui(state);
    }
}

fn pick_dirs_for_profile(state: &Rc<UiState>, profile_id: u64, replace: bool) {
    if state.picking_active.swap(true, Ordering::AcqRel) {
        return;
    }
    let start_dir = state
        .profiles
        .borrow()
        .iter()
        .find(|p| p.id == profile_id)
        .and_then(|p| p.dirs.last().cloned());
    let target = if replace {
        PickerTarget::ReplaceProfileDirs(profile_id)
    } else {
        PickerTarget::AddProfileDirs(profile_id)
    };
    start_folder_picker_thread(state, target, start_dir);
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

enum MenuAction {
    CreateProfile,
    RescanAll,
    ToggleBar,
    ToggleTopmost,
    SetSize(BarSize),
    Exit,
    RenameProfile(u64),
    ReplaceProfileDirs(u64),
    AddProfileDirs(u64),
    RescanProfile(u64),
    DeleteProfile(u64),
    OpenDir(PathBuf),
    RemoveProfileDir(u64, usize),
}

fn push_action(actions: &mut Vec<MenuAction>, act: MenuAction) -> usize {
    actions.push(act);
    actions.len()
}

unsafe fn populate_profile_submenu(
    sub: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    p: &ProfileData,
    actions: &mut Vec<MenuAction>,
) {
    let id_add = push_action(actions, MenuAction::AddProfileDirs(p.id));
    AppendMenuW(sub, MF_STRING, id_add, to_wide("Добавить папки...").as_ptr());

    let id_rep = push_action(actions, MenuAction::ReplaceProfileDirs(p.id));
    AppendMenuW(sub, MF_STRING, id_rep, to_wide("Выбрать папки заново...").as_ptr());

    let id_ren = push_action(actions, MenuAction::RenameProfile(p.id));
    AppendMenuW(sub, MF_STRING, id_ren, to_wide("Переименовать...").as_ptr());

    if !p.dirs.is_empty() {
        let rm_sub = CreatePopupMenu();
        if !rm_sub.is_null() {
            for (idx, d) in p.dirs.iter().enumerate() {
                let id = push_action(actions, MenuAction::RemoveProfileDir(p.id, idx));
                let label = format!("{}. {}", idx + 1, d.to_string_lossy());
                AppendMenuW(rm_sub, MF_STRING, id, to_wide(&label).as_ptr());
            }
            AppendMenuW(
                sub,
                MF_STRING | MF_POPUP,
                rm_sub as usize,
                to_wide(&format!("Убрать папку ({})", p.dirs.len())).as_ptr(),
            );
        }

        if p.dirs.len() == 1 {
            let id_open = push_action(actions, MenuAction::OpenDir(p.dirs[0].clone()));
            AppendMenuW(
                sub,
                MF_STRING,
                id_open,
                to_wide("Открыть в Проводнике").as_ptr(),
            );
        } else {
            let open_sub = CreatePopupMenu();
            if !open_sub.is_null() {
                for (idx, d) in p.dirs.iter().enumerate() {
                    let id = push_action(actions, MenuAction::OpenDir(d.clone()));
                    let label = format!("{}. {}", idx + 1, d.to_string_lossy());
                    AppendMenuW(open_sub, MF_STRING, id, to_wide(&label).as_ptr());
                }
                AppendMenuW(
                    sub,
                    MF_STRING | MF_POPUP,
                    open_sub as usize,
                    to_wide("Открыть в Проводнике").as_ptr(),
                );
            }
        }

        let id_rescan = push_action(actions, MenuAction::RescanProfile(p.id));
        AppendMenuW(sub, MF_STRING, id_rescan, to_wide("Пересканировать").as_ptr());
    }

    AppendMenuW(sub, MF_SEPARATOR, 0, std::ptr::null());
    let id_del = push_action(actions, MenuAction::DeleteProfile(p.id));
    AppendMenuW(sub, MF_STRING, id_del, to_wide("Удалить профиль").as_ptr());
}

fn row_at_cursor(state: &UiState) -> Option<usize> {
    let profs = state.profiles.borrow();
    if profs.is_empty() {
        return None;
    }
    let mut pt = POINT { x: 0, y: 0 };
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetCursorPos(&mut pt);
        GetWindowRect(state.hwnd.get(), &mut rc);
    }
    let m = BarMetrics::for_size(state.bar_size.get(), state.dpi.get());
    let rel_y = pt.y - rc.top;
    if rel_y < 0 || m.row_height <= 0 {
        return None;
    }
    let idx = (rel_y / m.row_height) as usize;
    if idx < profs.len() {
        Some(idx)
    } else {
        None
    }
}

fn show_context_menu(state: &Rc<UiState>, clicked_row: Option<usize>) {
    let hwnd = state.hwnd.get();
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
    }
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    let profs = state.profiles.borrow().clone();
    let mut actions: Vec<MenuAction> = Vec::new();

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
        if let Some(row_idx) = clicked_row {
            if let Some(p) = profs.get(row_idx) {
                let row_sub = CreatePopupMenu();
                if !row_sub.is_null() {
                    populate_profile_submenu(row_sub, p, &mut actions);
                    AppendMenuW(
                        menu,
                        MF_STRING | MF_POPUP,
                        row_sub as usize,
                        to_wide(&format!("Профиль «{}»", p.name)).as_ptr(),
                    );
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                }
            }
        }

        let id_create = push_action(&mut actions, MenuAction::CreateProfile);
        AppendMenuW(
            menu,
            MF_STRING,
            id_create,
            to_wide("Создать профиль...").as_ptr(),
        );

        if !profs.is_empty() {
            let all_sub = CreatePopupMenu();
            if !all_sub.is_null() {
                for p in &profs {
                    let p_sub = CreatePopupMenu();
                    if !p_sub.is_null() {
                        populate_profile_submenu(p_sub, p, &mut actions);
                        AppendMenuW(
                            all_sub,
                            MF_STRING | MF_POPUP,
                            p_sub as usize,
                            to_wide(&p.name).as_ptr(),
                        );
                    }
                }
                AppendMenuW(
                    menu,
                    MF_STRING | MF_POPUP,
                    all_sub as usize,
                    to_wide(&format!("Профили ({})", profs.len())).as_ptr(),
                );
            }

            let id_rescan_all = push_action(&mut actions, MenuAction::RescanAll);
            AppendMenuW(
                menu,
                MF_STRING,
                id_rescan_all,
                to_wide("Пересканировать всё").as_ptr(),
            );
        }

        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());

        let size_menu = CreatePopupMenu();
        if !size_menu.is_null() {
            let id_s = push_action(&mut actions, MenuAction::SetSize(BarSize::Small));
            let id_m = push_action(&mut actions, MenuAction::SetSize(BarSize::Medium));
            let id_l = push_action(&mut actions, MenuAction::SetSize(BarSize::Large));
            AppendMenuW(size_menu, size_flag(BarSize::Small), id_s, to_wide("Маленький").as_ptr());
            AppendMenuW(size_menu, size_flag(BarSize::Medium), id_m, to_wide("Средний").as_ptr());
            AppendMenuW(size_menu, size_flag(BarSize::Large), id_l, to_wide("Большой").as_ptr());
            AppendMenuW(
                menu,
                MF_STRING | MF_POPUP,
                size_menu as usize,
                to_wide("Размер окна").as_ptr(),
            );
        }

        let id_bar = push_action(&mut actions, MenuAction::ToggleBar);
        AppendMenuW(menu, bar_flag, id_bar, to_wide("Мини-панель на экране").as_ptr());

        let id_top = push_action(&mut actions, MenuAction::ToggleTopmost);
        AppendMenuW(menu, top_flag, id_top, to_wide("Поверх всех окон").as_ptr());

        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let id_exit = push_action(&mut actions, MenuAction::Exit);
        AppendMenuW(menu, MF_STRING, id_exit, to_wide("Выход").as_ptr());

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

        if cmd > 0 {
            if let Some(action) = actions.into_iter().nth((cmd - 1) as usize) {
                match action {
                    MenuAction::CreateProfile => create_profile_flow(state),
                    MenuAction::RescanAll => {
                        if let Some(ref eng) = *state.engine.borrow() {
                            eng.rescan_all();
                        }
                    }
                    MenuAction::ToggleBar => {
                        let next = !state.show_bar.get();
                        state.show_bar.set(next);
                        if next {
                            let snaps = state.shared.snapshots();
                            update_bar_geometry(state, &snaps);
                            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            InvalidateRect(hwnd, std::ptr::null(), 0);
                        } else {
                            ShowWindow(hwnd, SW_HIDE);
                        }
                        save_config(state);
                    }
                    MenuAction::ToggleTopmost => {
                        let next = !state.always_on_top.get();
                        state.always_on_top.set(next);
                        let z = if next { HWND_TOPMOST } else { HWND_NOTOPMOST };
                        SetWindowPos(hwnd, z, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                        save_config(state);
                    }
                    MenuAction::SetSize(sz) => set_bar_size(state, sz),
                    MenuAction::Exit => {
                        DestroyWindow(hwnd);
                    }
                    MenuAction::RenameProfile(pid) => rename_profile_flow(state, pid),
                    MenuAction::ReplaceProfileDirs(pid) => pick_dirs_for_profile(state, pid, true),
                    MenuAction::AddProfileDirs(pid) => pick_dirs_for_profile(state, pid, false),
                    MenuAction::RescanProfile(pid) => {
                        if let Some(ref eng) = *state.engine.borrow() {
                            eng.rescan_profile(pid);
                        }
                    }
                    MenuAction::DeleteProfile(pid) => {
                        let mut next = state.profiles.borrow().clone();
                        next.retain(|p| p.id != pid);
                        *state.profiles.borrow_mut() = next;
                        sync_engine_profiles(state);
                    }
                    MenuAction::OpenDir(dir) => open_in_explorer(hwnd, &dir),
                    MenuAction::RemoveProfileDir(pid, dir_idx) => {
                        let mut next = state.profiles.borrow().clone();
                        if let Some(p) = next.iter_mut().find(|p| p.id == pid) {
                            if dir_idx < p.dirs.len() {
                                p.dirs.remove(dir_idx);
                            }
                        }
                        *state.profiles.borrow_mut() = next;
                        sync_engine_profiles(state);
                    }
                }
            }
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

    let snaps = state.shared.snapshots();
    let m = BarMetrics::for_size(state.bar_size.get(), state.dpi.get());
    let fl = state.hfont_label.get();
    let fv = state.hfont_value.get();

    let mem_dc = unsafe { CreateCompatibleDC(hdc) };
    let mem_bmp = unsafe { CreateCompatibleBitmap(hdc, w, h) };
    let old_bmp = unsafe { SelectObject(mem_dc, mem_bmp as HGDIOBJ) };

    let bg_brush = unsafe { CreateSolidBrush(rgb(24, 24, 28)) };
    let sep_brush = unsafe { CreateSolidBrush(rgb(48, 48, 56)) };
    let border_pen = unsafe { CreatePen(PS_SOLID as i32, 1, rgb(58, 58, 68)) };

    unsafe {
        FillRect(mem_dc, &rc, bg_brush);
        let old_pen = SelectObject(mem_dc, border_pen as HGDIOBJ);
        let old_br = SelectObject(mem_dc, bg_brush as HGDIOBJ);
        RoundRect(mem_dc, 0, 0, w, h, m.radius, m.radius);
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_br);
        SetBkMode(mem_dc, TRANSPARENT as i32);
    }

    if snaps.is_empty() {
        let dot_brush = unsafe { CreateSolidBrush(rgb(156, 163, 175)) };
        let dot_pen = unsafe { CreatePen(PS_SOLID as i32, 1, rgb(156, 163, 175)) };
        let dot_x = m.pad_left;
        let dot_y = (m.row_height - m.dot_size) / 2;
        unsafe {
            let op = SelectObject(mem_dc, dot_pen as HGDIOBJ);
            let ob = SelectObject(mem_dc, dot_brush as HGDIOBJ);
            Ellipse(mem_dc, dot_x, dot_y, dot_x + m.dot_size, dot_y + m.dot_size);
            SelectObject(mem_dc, op);
            SelectObject(mem_dc, ob);
            DeleteObject(dot_brush as HGDIOBJ);
            DeleteObject(dot_pen as HGDIOBJ);
        }

        let wide: Vec<u16> = "ПКМ → Создать профиль...".encode_utf16().collect();
        let mut sz = SIZE { cx: 0, cy: 0 };
        unsafe {
            let of = SelectObject(mem_dc, fl as HGDIOBJ);
            GetTextExtentPoint32W(mem_dc, wide.as_ptr(), wide.len() as i32, &mut sz);
            SetTextColor(mem_dc, rgb(229, 231, 235));
            TextOutW(
                mem_dc,
                dot_x + m.dot_gap,
                (m.row_height - sz.cy) / 2,
                wide.as_ptr(),
                wide.len() as i32,
            );
            SelectObject(mem_dc, of);
        }
    } else {
        let max_name_w: i32 = snaps
            .iter()
            .map(|s| measure_text_width(mem_dc, fv, &s.name))
            .max()
            .unwrap_or(0);
        let name_x = m.pad_left + m.dot_gap;
        let stats_x = name_x + max_name_w + m.name_gap;

        for (idx, s) in snaps.iter().enumerate() {
            let row_top = (idx as i32) * m.row_height;

            if idx > 0 {
                let sep_rc = RECT {
                    left: m.pad_left,
                    top: row_top,
                    right: w - m.pad_right,
                    bottom: row_top + 1,
                };
                unsafe {
                    FillRect(mem_dc, &sep_rc, sep_brush);
                }
            }

            let dot_col = if s.any_error {
                rgb(248, 113, 113)
            } else if s.any_scanning {
                rgb(96, 165, 250)
            } else if s.folder_count > 0 {
                rgb(52, 211, 153)
            } else {
                rgb(156, 163, 175)
            };
            let dot_x = m.pad_left;
            let dot_y = row_top + (m.row_height - m.dot_size) / 2;
            let dot_brush = unsafe { CreateSolidBrush(dot_col) };
            let dot_pen = unsafe { CreatePen(PS_SOLID as i32, 1, dot_col) };
            unsafe {
                let op = SelectObject(mem_dc, dot_pen as HGDIOBJ);
                let ob = SelectObject(mem_dc, dot_brush as HGDIOBJ);
                Ellipse(mem_dc, dot_x, dot_y, dot_x + m.dot_size, dot_y + m.dot_size);
                SelectObject(mem_dc, op);
                SelectObject(mem_dc, ob);
                DeleteObject(dot_brush as HGDIOBJ);
                DeleteObject(dot_pen as HGDIOBJ);
            }

            // Название профиля
            let name_wide: Vec<u16> = s.name.encode_utf16().collect();
            let mut n_sz = SIZE { cx: 0, cy: 0 };
            unsafe {
                let of = SelectObject(mem_dc, fv as HGDIOBJ);
                GetTextExtentPoint32W(mem_dc, name_wide.as_ptr(), name_wide.len() as i32, &mut n_sz);
                SetTextColor(mem_dc, rgb(228, 228, 231));
                TextOutW(
                    mem_dc,
                    name_x,
                    row_top + (m.row_height - n_sz.cy) / 2,
                    name_wide.as_ptr(),
                    name_wide.len() as i32,
                );
                SelectObject(mem_dc, of);
            }

            // Войсов: X | SMS: Y
            let segs = row_right_segments(s, fl, fv);
            let mut cur_x = stats_x;
            let mut sz = SIZE { cx: 0, cy: 0 };
            for (text, font, col) in &segs {
                let wide: Vec<u16> = text.encode_utf16().collect();
                unsafe {
                    let old_f = SelectObject(mem_dc, *font as HGDIOBJ);
                    GetTextExtentPoint32W(mem_dc, wide.as_ptr(), wide.len() as i32, &mut sz);
                    SetTextColor(mem_dc, *col);
                    TextOutW(
                        mem_dc,
                        cur_x,
                        row_top + (m.row_height - sz.cy) / 2,
                        wide.as_ptr(),
                        wide.len() as i32,
                    );
                    SelectObject(mem_dc, old_f);
                }
                cur_x += sz.cx;
            }
        }
    }

    unsafe {
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp as HGDIOBJ);
        DeleteDC(mem_dc);
        DeleteObject(bg_brush as HGDIOBJ);
        DeleteObject(sep_brush as HGDIOBJ);
        DeleteObject(border_pen as HGDIOBJ);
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
        let snaps = state.shared.snapshots();
        sync_tray_icon(&state, true, &snaps);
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
            let row = row_at_cursor(&state);
            show_context_menu(&state, row);
            0
        }
        WM_LBUTTONDBLCLK | WM_NCLBUTTONDBLCLK => {
            if let Some(row) = row_at_cursor(&state) {
                let pid = state.profiles.borrow().get(row).map(|p| p.id);
                if let Some(id) = pid {
                    pick_dirs_for_profile(&state, id, false);
                }
            } else {
                create_profile_flow(&state);
            }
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
                let snaps = state.shared.snapshots();
                update_bar_geometry(&state, &snaps);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_APP_TRAY => {
            match lparam as u32 {
                WM_RBUTTONUP => show_context_menu(&state, None),
                WM_LBUTTONDBLCLK => create_profile_flow(&state),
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
            if let Some((target, picked)) = state.picked_slot.lock().unwrap().take() {
                match target {
                    PickerTarget::CreateProfile(name) => {
                        let id = state.next_profile_id.get();
                        state.next_profile_id.set(id + 1);
                        state.profiles.borrow_mut().push(ProfileData {
                            id,
                            name,
                            dirs: picked,
                        });
                        sync_engine_profiles(&state);
                    }
                    PickerTarget::ReplaceProfileDirs(pid) => {
                        if let Some(p) = state
                            .profiles
                            .borrow_mut()
                            .iter_mut()
                            .find(|p| p.id == pid)
                        {
                            p.dirs = picked;
                        }
                        sync_engine_profiles(&state);
                    }
                    PickerTarget::AddProfileDirs(pid) => {
                        if let Some(p) = state
                            .profiles
                            .borrow_mut()
                            .iter_mut()
                            .find(|p| p.id == pid)
                        {
                            p.dirs.extend(picked);
                        }
                        sync_engine_profiles(&state);
                    }
                }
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
        let id = cfg.profiles.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        cfg.profiles = vec![ProfileData {
            id,
            name: "Профиль 1".to_string(),
            dirs: deduplicate_folders(cli_dirs),
        }];
    }

    let next_id = cfg.profiles.iter().map(|p| p.id).max().unwrap_or(0) + 1;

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
        profiles: RefCell::new(cfg.profiles.clone()),
        next_profile_id: Cell::new(next_id),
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
            240,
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

    let initial_inputs: Vec<ProfileInput> = cfg
        .profiles
        .iter()
        .map(|p| ProfileInput {
            id: p.id,
            name: p.name.clone(),
            dirs: p.dirs.clone(),
        })
        .collect();
    let initial_empty = cfg.profiles.is_empty();
    *state.engine.borrow_mut() = Some(WatcherEngine::new(Arc::clone(&shared), initial_inputs));

    let snaps = shared.snapshots();
    let (w, h, _) = measure_window_layout(&state, &snaps);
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

    sync_tray_icon(&state, true, &snaps);

    if initial_empty {
        create_profile_flow(&state);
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