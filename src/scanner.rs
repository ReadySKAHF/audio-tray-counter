use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExInfoStandard, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FileKind {
    None,
    Pcm,
    Wav,
    Txt,
}

#[inline]
pub fn classify_ext_utf16(name: &[u16]) -> FileKind {
    let len = name.len();
    if len < 5 {
        return FileKind::None;
    }
    let prev = name[len - 5];
    if prev == b'\\' as u16 || prev == b'/' as u16 {
        return FileKind::None;
    }
    if name[len - 4] != b'.' as u16 {
        return FileKind::None;
    }
    let c1 = name[len - 3] | 0x20;
    let c2 = name[len - 2] | 0x20;
    let c3 = name[len - 1] | 0x20;
    if c1 == b'p' as u16 && c2 == b'c' as u16 && c3 == b'm' as u16 {
        FileKind::Pcm
    } else if c1 == b'w' as u16 && c2 == b'a' as u16 && c3 == b'v' as u16 {
        FileKind::Wav
    } else if c1 == b't' as u16 && c2 == b'x' as u16 && c3 == b't' as u16 {
        FileKind::Txt
    } else {
        FileKind::None
    }
}

#[inline]
pub fn fix_slashes(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s.contains('/') {
        PathBuf::from(s.replace('/', "\\"))
    } else {
        p.to_path_buf()
    }
}

unsafe fn open_find_first(pattern: *const u16, find_data: *mut WIN32_FIND_DATAW) -> HANDLE {
    let h = FindFirstFileExW(
        pattern,
        FindExInfoBasic,
        find_data as *mut c_void,
        FindExSearchNameMatch,
        std::ptr::null(),
        FIND_FIRST_EX_LARGE_FETCH,
    );
    if h != INVALID_HANDLE_VALUE {
        return h;
    }
    let err = GetLastError();
    if err == ERROR_INVALID_PARAMETER || err == ERROR_NOT_SUPPORTED {
        return FindFirstFileExW(
            pattern,
            FindExInfoStandard,
            find_data as *mut c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            0,
        );
    }
    INVALID_HANDLE_VALUE
}

/// Проверяет, доступна ли папка для чтения через FindFirstFileExW (работает и для SMB/NAS).
pub fn can_access_dir(scan_root_wide: &[u16]) -> bool {
    if scan_root_wide.is_empty() {
        return false;
    }
    let mut pattern = Vec::with_capacity(scan_root_wide.len() + 3);
    pattern.extend_from_slice(scan_root_wide);
    pattern.push(b'\\' as u16);
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let h = unsafe { open_find_first(pattern.as_ptr(), &mut data) };
    if h != INVALID_HANDLE_VALUE {
        unsafe {
            FindClose(h);
        }
        return true;
    }
    let err = unsafe { GetLastError() };
    err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES
}

/// Возвращает (display_canonical_path, watch_wide_null_terminated, scan_root_wide_no_trailing_slash)
pub fn normalize_paths(path: &Path) -> Option<(PathBuf, Vec<u16>, Vec<u16>)> {
    let fixed = fix_slashes(path);
    let canon = std::fs::canonicalize(&fixed).unwrap_or(fixed);

    let mut watch_wide: Vec<u16> = canon.as_os_str().encode_wide().collect();
    let mut scan_root_wide = watch_wide.clone();
    while scan_root_wide.last() == Some(&(b'\\' as u16)) {
        scan_root_wide.pop();
    }
    watch_wide.push(0);

    if !canon.is_dir() && !can_access_dir(&scan_root_wide) {
        return None;
    }
    Some((canon, watch_wide, scan_root_wide))
}

#[inline]
fn is_dot_or_dotdot(c: &[u16; 260]) -> bool {
    c[0] == b'.' as u16 && (c[1] == 0 || (c[1] == b'.' as u16 && c[2] == 0))
}

#[inline]
fn cfilename_slice(c: &[u16; 260]) -> &[u16] {
    let mut len = 0;
    while len < c.len() && c[len] != 0 {
        len += 1;
    }
    &c[..len]
}

struct FindGuard(HANDLE);
impl Drop for FindGuard {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe {
                FindClose(self.0);
            }
        }
    }
}

pub fn is_dir_empty(scan_root_wide: &[u16], rel_dir_utf16: &[u16]) -> bool {
    if rel_dir_utf16.is_empty() {
        return false;
    }
    let mut pattern = Vec::with_capacity(scan_root_wide.len() + rel_dir_utf16.len() + 4);
    pattern.extend_from_slice(scan_root_wide);
    pattern.push(b'\\' as u16);
    pattern.extend_from_slice(rel_dir_utf16);
    if pattern.last() != Some(&(b'\\' as u16)) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return true;
    }
    let _guard = FindGuard(handle);
    loop {
        if !is_dot_or_dotdot(&data.cFileName) {
            return false;
        }
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    true
}

struct ScanContext<'a> {
    pcm: AtomicU64,
    wav: AtomicU64,
    txt: AtomicU64,
    cancel: &'a AtomicBool,
    progress_cb: &'a (dyn Fn(u64, u64, u64) + Sync),
    last_notify_ms: AtomicU64,
    start_instant: Instant,
}

fn run_worker<'scope, 'ctx>(
    initial_dirs: Vec<Vec<u16>>,
    s: &rayon::Scope<'scope>,
    ctx: &'ctx ScanContext<'ctx>,
) where
    'ctx: 'scope,
{
    let mut stack = initial_dirs;
    let mut search_buf: Vec<u16> = Vec::with_capacity(512);
    let mut subdirs: Vec<Vec<u16>> = Vec::with_capacity(32);
    let mut find_data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };

    while let Some(dir) = stack.pop() {
        if ctx.cancel.load(Ordering::Relaxed) {
            return;
        }

        search_buf.clear();
        search_buf.extend_from_slice(&dir);
        search_buf.push(b'\\' as u16);
        search_buf.push(b'*' as u16);
        search_buf.push(0);

        let handle = unsafe { open_find_first(search_buf.as_ptr(), &mut find_data) };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }

        let mut dir_pcm: u64 = 0;
        let mut dir_wav: u64 = 0;
        let mut dir_txt: u64 = 0;
        subdirs.clear();

        {
            let _guard = FindGuard(handle);
            loop {
                if !is_dot_or_dotdot(&find_data.cFileName) {
                    let attrs = find_data.dwFileAttributes;
                    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                    if is_dir {
                        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                            let name = cfilename_slice(&find_data.cFileName);
                            let mut child = Vec::with_capacity(dir.len() + 1 + name.len());
                            child.extend_from_slice(&dir);
                            child.push(b'\\' as u16);
                            child.extend_from_slice(name);
                            subdirs.push(child);
                        }
                    } else {
                        let name = cfilename_slice(&find_data.cFileName);
                        match classify_ext_utf16(name) {
                            FileKind::Pcm => dir_pcm += 1,
                            FileKind::Wav => dir_wav += 1,
                            FileKind::Txt => dir_txt += 1,
                            FileKind::None => {}
                        }
                    }
                }

                if unsafe { FindNextFileW(handle, &mut find_data) } == 0 {
                    break;
                }
            }
        }

        if dir_pcm > 0 {
            ctx.pcm.fetch_add(dir_pcm, Ordering::Relaxed);
        }
        if dir_wav > 0 {
            ctx.wav.fetch_add(dir_wav, Ordering::Relaxed);
        }
        if dir_txt > 0 {
            ctx.txt.fetch_add(dir_txt, Ordering::Relaxed);
        }

        if dir_pcm > 0 || dir_wav > 0 || dir_txt > 0 {
            let now_ms = ctx.start_instant.elapsed().as_millis() as u64;
            let prev = ctx.last_notify_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(prev) >= 45
                && ctx
                    .last_notify_ms
                    .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                (ctx.progress_cb)(
                    ctx.pcm.load(Ordering::Relaxed),
                    ctx.wav.load(Ordering::Relaxed),
                    ctx.txt.load(Ordering::Relaxed),
                );
            }
        }

        if let Some(first) = subdirs.pop() {
            stack.push(first);
            if !subdirs.is_empty() {
                let chunk_size = if subdirs.len() > 64 { 8 } else { 1 };
                while !subdirs.is_empty() {
                    let take = subdirs.len().min(chunk_size);
                    let start = subdirs.len() - take;
                    let batch: Vec<Vec<u16>> = subdirs.drain(start..).collect();
                    s.spawn(move |s| run_worker(batch, s, ctx));
                }
            }
        }
    }
}

pub fn parallel_scan<F>(
    pool: &rayon::ThreadPool,
    scan_root_wide: &[u16],
    cancel: &AtomicBool,
    progress_cb: F,
) -> Option<(u64, u64, u64)>
where
    F: Fn(u64, u64, u64) + Sync,
{
    let ctx = ScanContext {
        pcm: AtomicU64::new(0),
        wav: AtomicU64::new(0),
        txt: AtomicU64::new(0),
        cancel,
        progress_cb: &progress_cb,
        last_notify_ms: AtomicU64::new(0),
        start_instant: Instant::now(),
    };

    let root = scan_root_wide.to_vec();
    pool.scope(|s| {
        run_worker(vec![root], s, &ctx);
    });

    if cancel.load(Ordering::Relaxed) {
        None
    } else {
        Some((
            ctx.pcm.load(Ordering::Relaxed),
            ctx.wav.load(Ordering::Relaxed),
            ctx.txt.load(Ordering::Relaxed),
        ))
    }
}