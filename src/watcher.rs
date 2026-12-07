use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE, HWND, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileAttributesW, ReadDirectoryChangesExW, ReadDirectoryChangesW,
    ReadDirectoryNotifyExtendedInformation, FILE_ACTION_ADDED, FILE_ACTION_REMOVED,
    FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_EXTENDED_INFORMATION, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::scanner::{
    can_access_dir, classify_ext_utf16, fix_slashes, is_dir_empty, normalize_paths, parallel_scan,
    FileKind,
};

pub struct FolderStatus {
    pub pcm: AtomicU64,
    pub wav: AtomicU64,
    pub txt: AtomicU64,
    pub scanning: AtomicBool,
    pub error: AtomicBool,
    pub last_err: AtomicU32,
}

impl FolderStatus {
    fn new() -> Self {
        Self {
            pcm: AtomicU64::new(0),
            wav: AtomicU64::new(0),
            txt: AtomicU64::new(0),
            scanning: AtomicBool::new(false),
            error: AtomicBool::new(false),
            last_err: AtomicU32::new(0),
        }
    }
}

pub struct TotalsSnapshot {
    pub voices_total: u64,
    pub sms_total: u64,
    pub folder_count: usize,
    pub any_scanning: bool,
    pub any_error: bool,
    pub all_error: bool,
    pub error_count: usize,
    pub last_error_code: u32,
}

pub struct SharedState {
    folders: RwLock<Vec<Arc<FolderStatus>>>,
    ui_notify_pending: AtomicBool,
    hwnd_raw: AtomicUsize,
    wm_update: u32,
}

impl SharedState {
    pub fn new(wm_update: u32) -> Self {
        Self {
            folders: RwLock::new(Vec::new()),
            ui_notify_pending: AtomicBool::new(false),
            hwnd_raw: AtomicUsize::new(0),
            wm_update,
        }
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd_raw.store(hwnd as usize, Ordering::Release);
    }

    pub fn clear_hwnd(&self) {
        self.hwnd_raw.store(0, Ordering::Release);
    }

    pub fn clear_notify_pending(&self) {
        self.ui_notify_pending.store(false, Ordering::Release);
    }

    pub fn notify_ui(&self) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 && !self.ui_notify_pending.swap(true, Ordering::AcqRel) {
            unsafe {
                PostMessageW(raw as HWND, self.wm_update, 0, 0);
            }
        }
    }

    fn set_folders(&self, list: Vec<Arc<FolderStatus>>) {
        *self.folders.write().unwrap() = list;
    }

    pub fn snapshot(&self) -> TotalsSnapshot {
        let guard = self.folders.read().unwrap();
        let folder_count = guard.len();
        let mut voices_total = 0u64;
        let mut sms_total = 0u64;
        let mut any_scanning = false;
        let mut error_count = 0usize;
        let mut last_error_code = 0u32;

        for f in guard.iter() {
            voices_total += f.pcm.load(Ordering::Acquire) + f.wav.load(Ordering::Acquire);
            sms_total += f.txt.load(Ordering::Acquire);
            if f.scanning.load(Ordering::Acquire) {
                any_scanning = true;
            }
            if f.error.load(Ordering::Acquire) {
                error_count += 1;
                let code = f.last_err.load(Ordering::Acquire);
                if last_error_code == 0 && code != 0 {
                    last_error_code = code;
                }
            }
        }

        TotalsSnapshot {
            voices_total,
            sms_total,
            folder_count,
            any_scanning,
            any_error: error_count > 0,
            all_error: folder_count > 0 && error_count == folder_count,
            error_count,
            last_error_code,
        }
    }
}

pub fn clean_display_path(p: &Path) -> PathBuf {
    let fixed = fix_slashes(p);
    let resolved = std::fs::canonicalize(&fixed).unwrap_or(fixed);
    let s = resolved.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        resolved
    }
}

fn canonical_key(p: &Path) -> PathBuf {
    let display = clean_display_path(p);
    let mut s = display.to_string_lossy().to_lowercase();
    while s.len() > 3 && (s.ends_with('\\') || s.ends_with('/')) {
        s.pop();
    }
    PathBuf::from(s)
}

pub fn deduplicate_folders(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    struct Entry {
        key: PathBuf,
        display: PathBuf,
    }
    let mut kept: Vec<Entry> = Vec::new();
    for raw in dirs {
        let display = clean_display_path(&raw);
        let key = canonical_key(&display);
        if kept.iter().any(|e| key.starts_with(&e.key)) {
            continue;
        }
        kept.retain(|e| !e.key.starts_with(&key));
        kept.push(Entry { key, display });
    }
    kept.into_iter().map(|e| e.display).collect()
}

struct FolderWorker {
    key: PathBuf,
    status: Arc<FolderStatus>,
    wake_event: usize,
    stop_flag: Arc<AtomicBool>,
    force_rescan: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FolderWorker {
    fn spawn(
        display_path: PathBuf,
        key: PathBuf,
        shared: Arc<SharedState>,
        pool: Arc<rayon::ThreadPool>,
    ) -> Self {
        let status = Arc::new(FolderStatus::new());
        let wake_event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        let wake_usize = wake_event as usize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_rescan = Arc::new(AtomicBool::new(false));

        let t_shared = Arc::clone(&shared);
        let t_status = Arc::clone(&status);
        let t_pool = Arc::clone(&pool);
        let t_stop = Arc::clone(&stop_flag);
        let t_rescan = Arc::clone(&force_rescan);

        let thread = std::thread::Builder::new()
            .name("audio-folder-watcher".to_string())
            .spawn(move || {
                folder_watcher_thread(
                    display_path,
                    t_status,
                    t_shared,
                    t_pool,
                    wake_usize as HANDLE,
                    t_stop,
                    t_rescan,
                );
            })
            .expect("failed to spawn folder watcher thread");

        Self {
            key,
            status,
            wake_event: wake_usize,
            stop_flag,
            force_rescan,
            thread: Some(thread),
        }
    }
}

impl Drop for FolderWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        unsafe {
            SetEvent(self.wake_event as HANDLE);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        unsafe {
            CloseHandle(self.wake_event as HANDLE);
        }
    }
}

pub struct WatcherEngine {
    shared: Arc<SharedState>,
    pool: Arc<rayon::ThreadPool>,
    workers: Vec<FolderWorker>,
}

impl WatcherEngine {
    pub fn new(shared: Arc<SharedState>, initial_dirs: Vec<PathBuf>) -> Self {
        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 12))
            .unwrap_or(4);
        let pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .build()
                .expect("failed to create rayon thread pool"),
        );

        let mut engine = Self {
            shared,
            pool,
            workers: Vec::new(),
        };
        engine.set_directories(initial_dirs);
        engine
    }

    pub fn set_directories(&mut self, dirs: Vec<PathBuf>) -> Vec<PathBuf> {
        let deduped = deduplicate_folders(dirs);
        let target_keys: Vec<(PathBuf, PathBuf)> = deduped
            .iter()
            .map(|d| (canonical_key(d), d.clone()))
            .collect();

        self.workers
            .retain(|w| target_keys.iter().any(|(k, _)| k == &w.key));

        for (key, display) in target_keys {
            if !self.workers.iter().any(|w| w.key == key) {
                let worker = FolderWorker::spawn(
                    display,
                    key,
                    Arc::clone(&self.shared),
                    Arc::clone(&self.pool),
                );
                self.workers.push(worker);
            }
        }

        let statuses: Vec<Arc<FolderStatus>> =
            self.workers.iter().map(|w| Arc::clone(&w.status)).collect();
        self.shared.set_folders(statuses);
        self.shared.notify_ui();
        deduped
    }

    pub fn rescan_all(&self) {
        for w in &self.workers {
            w.force_rescan.store(true, Ordering::Release);
            unsafe {
                SetEvent(w.wake_event as HANDLE);
            }
        }
    }
}

unsafe fn issue_watch(
    dir_handle: HANDLE,
    buf_ptr: *mut c_void,
    buf_len: u32,
    overlapped: *mut OVERLAPPED,
    use_ex: &mut bool,
) -> bool {
    ResetEvent((*overlapped).hEvent);
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
    if *use_ex {
        let ok = ReadDirectoryChangesExW(
            dir_handle,
            buf_ptr,
            buf_len,
            1,
            filter,
            std::ptr::null_mut(),
            overlapped,
            None,
            ReadDirectoryNotifyExtendedInformation,
        );
        if ok != 0 || GetLastError() == ERROR_IO_PENDING {
            return true;
        }
        // Любая ошибка ReadDirectoryChangesExW (частый случай на SMB/NAS) -> пробуем ReadDirectoryChangesW
        *use_ex = false;
        ResetEvent((*overlapped).hEvent);
    }

    let ok = ReadDirectoryChangesW(
        dir_handle,
        buf_ptr,
        buf_len,
        1,
        filter,
        std::ptr::null_mut(),
        overlapped,
        None,
    );
    ok != 0 || GetLastError() == ERROR_IO_PENDING
}

fn get_attrs_rel(scan_root_wide: &[u16], rel_utf16: &[u16]) -> Option<(bool, bool)> {
    let mut full = Vec::with_capacity(scan_root_wide.len() + 1 + rel_utf16.len() + 1);
    full.extend_from_slice(scan_root_wide);
    full.push(b'\\' as u16);
    full.extend_from_slice(rel_utf16);
    full.push(0);
    let attrs = unsafe { GetFileAttributesW(full.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        None
    } else {
        Some((
            (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
            (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_fs_event(
    action: u32,
    name_u16: &[u16],
    known_dir_flags: Option<(bool, bool)>,
    scan_root_wide: &[u16],
    pcm: &mut u64,
    wav: &mut u64,
    txt: &mut u64,
    saw_any_event: &mut bool,
    need_dir_rescan: &mut bool,
) {
    *saw_any_event = true;
    match action {
        FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => {
            let dir_flags = match known_dir_flags {
                Some(v) => Some(v),
                None => get_attrs_rel(scan_root_wide, name_u16),
            };
            if let Some((is_dir, is_reparse)) = dir_flags {
                if is_dir {
                    if !is_reparse && !is_dir_empty(scan_root_wide, name_u16) {
                        *need_dir_rescan = true;
                    }
                    return;
                }
            }
            match classify_ext_utf16(name_u16) {
                FileKind::Pcm => *pcm += 1,
                FileKind::Wav => *wav += 1,
                FileKind::Txt => *txt += 1,
                FileKind::None => {}
            }
        }
        FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
            if let Some((is_dir, is_reparse)) = known_dir_flags {
                if is_dir {
                    if !is_reparse {
                        *need_dir_rescan = true;
                    }
                    return;
                }
                match classify_ext_utf16(name_u16) {
                    FileKind::Pcm => *pcm = pcm.saturating_sub(1),
                    FileKind::Wav => *wav = wav.saturating_sub(1),
                    FileKind::Txt => *txt = txt.saturating_sub(1),
                    FileKind::None => {}
                }
            } else {
                match classify_ext_utf16(name_u16) {
                    FileKind::Pcm => *pcm = pcm.saturating_sub(1),
                    FileKind::Wav => *wav = wav.saturating_sub(1),
                    FileKind::Txt => *txt = txt.saturating_sub(1),
                    FileKind::None => {
                        *need_dir_rescan = true;
                    }
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn process_notify_buffer(
    buf_bytes: &[u8],
    use_ex: bool,
    scan_root_wide: &[u16],
    pcm: &mut u64,
    wav: &mut u64,
    txt: &mut u64,
    saw_any_event: &mut bool,
    need_dir_rescan: &mut bool,
) {
    let len = buf_bytes.len();
    let base = buf_bytes.as_ptr();
    let mut scratch_u16: Vec<u16> = Vec::new();
    let mut offset = 0usize;

    let ex_header_size = {
        let m = MaybeUninit::<FILE_NOTIFY_EXTENDED_INFORMATION>::uninit();
        let p = m.as_ptr();
        unsafe { (std::ptr::addr_of!((*p).FileName) as usize) - (p as usize) }
    };
    let basic_header_size = {
        let m = MaybeUninit::<FILE_NOTIFY_INFORMATION>::uninit();
        let p = m.as_ptr();
        unsafe { (std::ptr::addr_of!((*p).FileName) as usize) - (p as usize) }
    };

    loop {
        if use_ex {
            if offset + ex_header_size > len {
                break;
            }
            let ptr = unsafe { base.add(offset) } as *const FILE_NOTIFY_EXTENDED_INFORMATION;
            let next_offset =
                unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).NextEntryOffset)) };
            let action = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).Action)) };
            let attrs =
                unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).FileAttributes)) };
            let name_bytes =
                unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).FileNameLength)) }
                    as usize;
            let name_ptr = unsafe { std::ptr::addr_of!((*ptr).FileName) } as *const u16;
            let name_off = (name_ptr as usize) - (base as usize);

            if name_bytes >= 2 && name_off + name_bytes <= len {
                let count = name_bytes / 2;
                let name_u16 = read_u16_slice(name_ptr, count, &mut scratch_u16);
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
                handle_fs_event(
                    action,
                    name_u16,
                    Some((is_dir, is_reparse)),
                    scan_root_wide,
                    pcm,
                    wav,
                    txt,
                    saw_any_event,
                    need_dir_rescan,
                );
            }

            if next_offset == 0 {
                break;
            }
            let step = next_offset as usize;
            if offset.saturating_add(step) <= offset {
                break;
            }
            offset += step;
        } else {
            if offset + basic_header_size > len {
                break;
            }
            let ptr = unsafe { base.add(offset) } as *const FILE_NOTIFY_INFORMATION;
            let next_offset =
                unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).NextEntryOffset)) };
            let action = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).Action)) };
            let name_bytes =
                unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ptr).FileNameLength)) }
                    as usize;
            let name_ptr = unsafe { std::ptr::addr_of!((*ptr).FileName) } as *const u16;
            let name_off = (name_ptr as usize) - (base as usize);

            if name_bytes >= 2 && name_off + name_bytes <= len {
                let count = name_bytes / 2;
                let name_u16 = read_u16_slice(name_ptr, count, &mut scratch_u16);
                handle_fs_event(
                    action,
                    name_u16,
                    None,
                    scan_root_wide,
                    pcm,
                    wav,
                    txt,
                    saw_any_event,
                    need_dir_rescan,
                );
            }

            if next_offset == 0 {
                break;
            }
            let step = next_offset as usize;
            if offset.saturating_add(step) <= offset {
                break;
            }
            offset += step;
        }
    }
}

#[inline]
fn read_u16_slice<'a>(ptr: *const u16, count: usize, scratch: &'a mut Vec<u16>) -> &'a [u16] {
    if (ptr as usize) % std::mem::align_of::<u16>() == 0 {
        unsafe { std::slice::from_raw_parts(ptr, count) }
    } else {
        scratch.clear();
        scratch.reserve(count);
        for i in 0..count {
            scratch.push(unsafe { std::ptr::read_unaligned(ptr.add(i)) });
        }
        scratch.as_slice()
    }
}

/// Фоллбэк для сетевых дисков/NAS, где ReadDirectoryChangesW не поддерживается сервером.
fn run_polling_loop(
    scan_root_wide: &[u16],
    status: &Arc<FolderStatus>,
    shared: &Arc<SharedState>,
    pool: &Arc<rayon::ThreadPool>,
    wake_event: HANDLE,
    stop_flag: &Arc<AtomicBool>,
    force_rescan: &Arc<AtomicBool>,
) {
    let mut has_baseline = false;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        if !can_access_dir(scan_root_wide) {
            status.error.store(true, Ordering::Release);
            status.last_err.store(unsafe { GetLastError() }, Ordering::Release);
            status.scanning.store(false, Ordering::Release);
            shared.notify_ui();
            break;
        }

        let manual = force_rescan.swap(false, Ordering::AcqRel);
        if !has_baseline || manual {
            status.scanning.store(true, Ordering::Release);
            shared.notify_ui();
        }
        status.error.store(false, Ordering::Release);
        status.last_err.store(0, Ordering::Release);

        let show_live = !has_baseline;
        let res = parallel_scan(pool, scan_root_wide, stop_flag, |p, w, t| {
            if show_live && !stop_flag.load(Ordering::Relaxed) {
                status.pcm.store(p, Ordering::Release);
                status.wav.store(w, Ordering::Release);
                status.txt.store(t, Ordering::Release);
                shared.notify_ui();
            }
        });

        if let Some((sp, sw, st)) = res {
            has_baseline = true;
            status.pcm.store(sp, Ordering::Release);
            status.wav.store(sw, Ordering::Release);
            status.txt.store(st, Ordering::Release);
            status.scanning.store(false, Ordering::Release);
            shared.notify_ui();
        } else {
            break;
        }

        unsafe {
            WaitForMultipleObjects(1, &wake_event, 0, 2500);
        }
    }
}

fn folder_watcher_thread(
    dir_path: PathBuf,
    status: Arc<FolderStatus>,
    shared: Arc<SharedState>,
    pool: Arc<rayon::ThreadPool>,
    wake_event: HANDLE,
    stop_flag: Arc<AtomicBool>,
    force_rescan: Arc<AtomicBool>,
) {
    let completed_scan: Arc<Mutex<Option<(u64, u64, u64, u64)>>> = Arc::new(Mutex::new(None));
    let mut current_scan_id: u64 = 0;
    let mut scan_cancel = Arc::new(AtomicBool::new(false));
    // 32 КБ безопасно для SMB и быстро для локальных дисков
    let mut buf: Vec<u64> = vec![0u64; 32768 / 8];
    let wake_usize = wake_event as usize;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        let Some((_canon, watch_wide, scan_root_wide)) = normalize_paths(&dir_path) else {
            let err = unsafe { GetLastError() };
            status.error.store(true, Ordering::Release);
            status.last_err.store(err, Ordering::Release);
            status.scanning.store(false, Ordering::Release);
            shared.notify_ui();
            unsafe {
                WaitForMultipleObjects(1, &wake_event, 0, 2000);
            }
            continue;
        };

        let dir_handle = unsafe {
            CreateFileW(
                watch_wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if dir_handle == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            if can_access_dir(&scan_root_wide) {
                run_polling_loop(
                    &scan_root_wide,
                    &status,
                    &shared,
                    &pool,
                    wake_event,
                    &stop_flag,
                    &force_rescan,
                );
            } else {
                status.error.store(true, Ordering::Release);
                status.last_err.store(err, Ordering::Release);
                status.scanning.store(false, Ordering::Release);
                shared.notify_ui();
                unsafe {
                    WaitForMultipleObjects(1, &wake_event, 0, 2000);
                }
            }
            continue;
        }

        let dir_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if dir_event.is_null() {
            unsafe {
                CloseHandle(dir_handle);
            }
            run_polling_loop(
                &scan_root_wide,
                &status,
                &shared,
                &pool,
                wake_event,
                &stop_flag,
                &force_rescan,
            );
            continue;
        }

        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = dir_event;
        let mut use_ex = true;
        let buf_len_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;

        let armed = unsafe {
            issue_watch(
                dir_handle,
                buf.as_mut_ptr() as *mut c_void,
                buf_len_bytes,
                &mut overlapped,
                &mut use_ex,
            )
        };
        if !armed {
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(dir_event);
                CloseHandle(dir_handle);
            }
            if can_access_dir(&scan_root_wide) {
                run_polling_loop(
                    &scan_root_wide,
                    &status,
                    &shared,
                    &pool,
                    wake_event,
                    &stop_flag,
                    &force_rescan,
                );
            } else {
                status.error.store(true, Ordering::Release);
                status.last_err.store(err, Ordering::Release);
                shared.notify_ui();
                unsafe {
                    WaitForMultipleObjects(1, &wake_event, 0, 2000);
                }
            }
            continue;
        }

        status.error.store(false, Ordering::Release);
        status.last_err.store(0, Ordering::Release);

        let mut pcm: u64 = 0;
        let mut wav: u64 = 0;
        let mut txt: u64 = 0;
        let mut has_baseline = false;
        let mut scan_in_flight = false;
        let mut events_during_scan = false;
        let mut debounce_deadline: Option<Instant> = None;
        let mut debounce_cap: Option<Instant> = None;
        let mut watch_pending = true;
        let mut received_any_notify = false;
        let mut fallback_to_polling = false;

        let launch_scan = |current_scan_id: &mut u64,
                           scan_cancel: &mut Arc<AtomicBool>,
                           scan_in_flight: &mut bool,
                           events_during_scan: &mut bool,
                           debounce_deadline: &mut Option<Instant>,
                           debounce_cap: &mut Option<Instant>,
                           show_live_progress: bool| {
            scan_cancel.store(true, Ordering::Release);
            *scan_cancel = Arc::new(AtomicBool::new(false));
            *current_scan_id += 1;
            let scan_id = *current_scan_id;
            *scan_in_flight = true;
            *events_during_scan = false;
            *debounce_deadline = None;
            *debounce_cap = None;

            status.scanning.store(true, Ordering::Release);
            shared.notify_ui();

            let t_pool = Arc::clone(&pool);
            let t_root = scan_root_wide.clone();
            let t_cancel = Arc::clone(scan_cancel);
            let t_status = Arc::clone(&status);
            let t_shared = Arc::clone(&shared);
            let t_completed = Arc::clone(&completed_scan);
            let t_pool_inner = Arc::clone(&t_pool);

            t_pool.spawn(move || {
                let res = parallel_scan(&t_pool_inner, &t_root, &t_cancel, |p, w, t| {
                    if show_live_progress && !t_cancel.load(Ordering::Relaxed) {
                        t_status.pcm.store(p, Ordering::Release);
                        t_status.wav.store(w, Ordering::Release);
                        t_status.txt.store(t, Ordering::Release);
                        t_shared.notify_ui();
                    }
                });
                if let Some((sp, sw, st)) = res {
                    *t_completed.lock().unwrap() = Some((scan_id, sp, sw, st));
                    unsafe {
                        SetEvent(wake_usize as HANDLE);
                    }
                }
            });
        };

        launch_scan(
            &mut current_scan_id,
            &mut scan_cancel,
            &mut scan_in_flight,
            &mut events_during_scan,
            &mut debounce_deadline,
            &mut debounce_cap,
            true,
        );

        loop {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }

            if force_rescan.swap(false, Ordering::AcqRel) {
                launch_scan(
                    &mut current_scan_id,
                    &mut scan_cancel,
                    &mut scan_in_flight,
                    &mut events_during_scan,
                    &mut debounce_deadline,
                    &mut debounce_cap,
                    !has_baseline,
                );
            }

            if let Some((done_id, sp, sw, st)) = completed_scan.lock().unwrap().take() {
                if done_id == current_scan_id {
                    scan_in_flight = false;
                    has_baseline = true;
                    pcm = sp;
                    wav = sw;
                    txt = st;
                    status.pcm.store(pcm, Ordering::Release);
                    status.wav.store(wav, Ordering::Release);
                    status.txt.store(txt, Ordering::Release);
                    status.scanning.store(false, Ordering::Release);
                    shared.notify_ui();

                    if events_during_scan && debounce_deadline.is_none() {
                        let now = Instant::now();
                        debounce_cap.get_or_insert(now + Duration::from_millis(1200));
                        debounce_deadline = Some(now + Duration::from_millis(250));
                    }
                }
            }

            if let Some(deadline) = debounce_deadline {
                if Instant::now() >= deadline && !scan_in_flight {
                    launch_scan(
                        &mut current_scan_id,
                        &mut scan_cancel,
                        &mut scan_in_flight,
                        &mut events_during_scan,
                        &mut debounce_deadline,
                        &mut debounce_cap,
                        !has_baseline,
                    );
                }
            }

            let timeout_ms = match debounce_deadline {
                Some(dl) if !scan_in_flight => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    (rem.as_millis() as u32).max(1)
                }
                _ => INFINITE,
            };

            let handles = [dir_event, wake_event];
            let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };

            if wait_res == WAIT_OBJECT_0 {
                let mut bytes_returned: u32 = 0;
                let ok = unsafe { GetOverlappedResult(dir_handle, &overlapped, &mut bytes_returned, 0) };
                watch_pending = false;

                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    // Если SMB сервер асинхронно отверг ReadDirectoryChangesExW — пробуем ReadDirectoryChangesW
                    if !received_any_notify && use_ex {
                        use_ex = false;
                        let rearmed = unsafe {
                            issue_watch(
                                dir_handle,
                                buf.as_mut_ptr() as *mut c_void,
                                buf_len_bytes,
                                &mut overlapped,
                                &mut use_ex,
                            )
                        };
                        if rearmed {
                            watch_pending = true;
                            continue;
                        }
                    }
                    if can_access_dir(&scan_root_wide) {
                        fallback_to_polling = true;
                    } else {
                        status.error.store(true, Ordering::Release);
                        status.last_err.store(err, Ordering::Release);
                        shared.notify_ui();
                    }
                    break;
                }

                received_any_notify = true;

                if bytes_returned == 0 {
                    if scan_in_flight {
                        events_during_scan = true;
                    }
                    let now = Instant::now();
                    let cap = *debounce_cap.get_or_insert(now + Duration::from_millis(1000));
                    debounce_deadline = Some((now + Duration::from_millis(180)).min(cap));
                } else {
                    let byte_len = (bytes_returned as usize).min(buf.len() * 8);
                    let byte_slice =
                        unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, byte_len) };
                    let mut saw_any_event = false;
                    let mut need_dir_rescan = false;

                    process_notify_buffer(
                        byte_slice,
                        use_ex,
                        &scan_root_wide,
                        &mut pcm,
                        &mut wav,
                        &mut txt,
                        &mut saw_any_event,
                        &mut need_dir_rescan,
                    );

                    if saw_any_event && scan_in_flight {
                        events_during_scan = true;
                    }
                    if need_dir_rescan {
                        let now = Instant::now();
                        let cap = *debounce_cap.get_or_insert(now + Duration::from_millis(1000));
                        debounce_deadline = Some((now + Duration::from_millis(180)).min(cap));
                    }
                    if has_baseline && saw_any_event {
                        status.pcm.store(pcm, Ordering::Release);
                        status.wav.store(wav, Ordering::Release);
                        status.txt.store(txt, Ordering::Release);
                        shared.notify_ui();
                    }
                }

                let rearmed = unsafe {
                    issue_watch(
                        dir_handle,
                        buf.as_mut_ptr() as *mut c_void,
                        buf_len_bytes,
                        &mut overlapped,
                        &mut use_ex,
                    )
                };
                if !rearmed {
                    let err = unsafe { GetLastError() };
                    if can_access_dir(&scan_root_wide) {
                        fallback_to_polling = true;
                    } else {
                        status.error.store(true, Ordering::Release);
                        status.last_err.store(err, Ordering::Release);
                        shared.notify_ui();
                    }
                    break;
                }
                watch_pending = true;
            } else if wait_res == WAIT_OBJECT_0 + 1 || wait_res == WAIT_TIMEOUT {
                continue;
            } else {
                break;
            }
        }

        scan_cancel.store(true, Ordering::Release);
        if watch_pending {
            unsafe {
                CancelIoEx(dir_handle, &overlapped);
                let mut dummy = 0u32;
                GetOverlappedResult(dir_handle, &overlapped, &mut dummy, 1);
            }
        }
        unsafe {
            CloseHandle(dir_event);
            CloseHandle(dir_handle);
        }

        if fallback_to_polling && !stop_flag.load(Ordering::Acquire) {
            run_polling_loop(
                &scan_root_wide,
                &status,
                &shared,
                &pool,
                wake_event,
                &stop_flag,
                &force_rescan,
            );
        } else if !stop_flag.load(Ordering::Acquire) && status.error.load(Ordering::Acquire) {
            unsafe {
                WaitForMultipleObjects(1, &wake_event, 0, 2000);
            }
        }
    }
}