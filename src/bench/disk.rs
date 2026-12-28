//! Disk benchmark (part of mode 4): sequential write and read of a fixed
//! amount of data without the OS cache.
//!
//! On Windows the file is opened with `FILE_FLAG_NO_BUFFERING` and all
//! buffers and chunk sizes are sector-aligned, so the OS cache is bypassed.
//! On Linux the file is opened with `O_DIRECT` and an aligned buffer is used
//! for both writing and reading. If `O_DIRECT` is unavailable (for example on
//! `tmpfs`), the benchmark falls back to buffered I/O and reports a warning.
//!
//! The temporary file is guarded by RAII: it is removed after the bench and
//! after cancellation (`Esc`), and a stale file from a previous run is
//! removed before the bench starts.
//!
//! Score = MiB per second: `bytes / (1024 * 1024) / elapsed_secs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::DISK_BENCH_BYTES;
use windows_impl::SECTOR_SIZE;

/// I/O chunk size; a multiple of the sector size, required by
/// `FILE_FLAG_NO_BUFFERING`.
pub const CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// Which phase of the disk benchmark is starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskStage {
    Write,
    Read,
}

/// Callback notified when a disk phase starts.
pub type DiskStageReporter<'a> = dyn Fn(DiskStage) + Send + 'a;

/// Result of one disk phase.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiskPhaseResult {
    pub elapsed: Duration,
    pub bytes: u64,
    /// MiB per second.
    pub score: f64,
}

/// Result of the whole disk benchmark.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskBenchResult {
    pub write: Option<DiskPhaseResult>,
    pub read: Option<DiskPhaseResult>,
    /// `true` when the bench was interrupted by the user.
    pub stopped: bool,
    /// Non-fatal issues, e.g. failure to remove the temporary file.
    pub warnings: Vec<String>,
}

/// Owns the temporary file path and guarantees removal.
struct TempFileGuard {
    path: PathBuf,
    removed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            removed: false,
        }
    }

    /// Removes the file immediately, returning a warning on failure.
    fn remove_now(&mut self) -> Option<String> {
        self.removed = true;
        match fs::remove_file(&self.path) {
            Ok(()) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => Some(format!(
                "не удалось удалить временный файл {}: {error}",
                self.path.display()
            )),
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.removed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A byte buffer whose first byte is aligned to [`SECTOR_SIZE`], built in
/// safe Rust. The first aligned offset inside the allocation is computed
/// from its address; see [`AlignedBuffer::as_slice`].
struct AlignedBuffer {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl AlignedBuffer {
    fn new(len: usize, fill: u8) -> Self {
        let storage = vec![fill; len + SECTOR_SIZE];
        let address = storage.as_ptr() as usize;
        let offset = (SECTOR_SIZE - (address % SECTOR_SIZE)) % SECTOR_SIZE;
        Self {
            storage,
            offset,
            len,
        }
    }

    /// The aligned view used for all I/O. Never reallocates, so the address
    /// stays stable for the lifetime of the buffer.
    fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        let start = self.offset;
        let end = start + self.len;
        &mut self.storage[start..end]
    }
}

fn score(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    bytes as f64 / (1024.0 * 1024.0) / secs
}

/// Default path of the disk benchmark temporary file. On Linux and other
/// non-Windows systems it is placed in the current working directory instead
/// of `/tmp` (which is often a memory-backed `tmpfs`).
pub(crate) fn default_disk_bench_path() -> PathBuf {
    let file_name = format!("stressdeck-disk-bench-{}.tmp", std::process::id());
    #[cfg(windows)]
    {
        std::env::temp_dir().join(file_name)
    }
    #[cfg(not(windows))]
    {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(file_name)
    }
}

/// Runs the disk benchmark on the default path with the standard fixed size,
/// notifying `report` when each phase starts.
pub fn run_disk_bench_with(
    stop: &Arc<AtomicBool>,
    report: &DiskStageReporter<'_>,
) -> DiskBenchResult {
    let path = default_disk_bench_path();
    run_disk_bench_at(&path, DISK_BENCH_BYTES, stop, report)
}

/// Runs the disk benchmark at `path` for `total_bytes` bytes (must be a
/// non-zero multiple of [`CHUNK_SIZE`]). Internal entry point also used by
/// tests with a smaller size.
fn run_disk_bench_at(
    path: &Path,
    total_bytes: u64,
    stop: &Arc<AtomicBool>,
    report: &DiskStageReporter<'_>,
) -> DiskBenchResult {
    let mut warnings = Vec::new();
    if total_bytes == 0 || !total_bytes.is_multiple_of(CHUNK_SIZE) {
        warnings.push(format!(
            "объём дискового бенчмарка должен быть кратен {CHUNK_SIZE} байт"
        ));
        return DiskBenchResult {
            write: None,
            read: None,
            stopped: false,
            warnings,
        };
    }

    // Remove a stale file from a previous crashed run.
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warnings.push(format!(
            "не удалось удалить старый временный файл {}: {error}",
            path.display()
        )),
    }

    let mut guard = TempFileGuard::new(path.to_path_buf());
    let progress = Arc::new(AtomicU64::new(0));
    let direct_io = match windows_impl::probe_direct_io(path) {
        Ok(()) => true,
        Err(warning) => {
            warnings.push(warning);
            false
        }
    };

    let write_result = if stop.load(Ordering::Relaxed) {
        None
    } else {
        report(DiskStage::Write);
        match write_phase(path, total_bytes, stop, &progress, direct_io) {
            Ok(phase) => Some(phase),
            Err(message) => {
                warnings.push(format!("фаза записи: {message}"));
                None
            }
        }
    };
    let read_result = if stop.load(Ordering::Relaxed) || write_result.is_none() {
        None
    } else {
        report(DiskStage::Read);
        match read_phase(path, total_bytes, stop, &progress, direct_io) {
            Ok(phase) => Some(phase),
            Err(message) => {
                warnings.push(format!("фаза чтения: {message}"));
                None
            }
        }
    };

    let stopped = stop.load(Ordering::Relaxed)
        || write_result.as_ref().is_some_and(|phase| phase.stopped)
        || read_result.as_ref().is_some_and(|phase| phase.stopped);
    if let Some(warning) = guard.remove_now() {
        warnings.push(warning);
    }

    DiskBenchResult {
        write: write_result.map(|phase| phase.result),
        read: read_result.map(|phase| phase.result),
        stopped,
        warnings,
    }
}

/// A phase that finished; `stopped` marks an interrupted phase.
struct PhaseOutcome {
    result: DiskPhaseResult,
    stopped: bool,
}

fn write_phase(
    path: &Path,
    total_bytes: u64,
    stop: &Arc<AtomicBool>,
    progress: &Arc<AtomicU64>,
    direct_io: bool,
) -> Result<PhaseOutcome, String> {
    progress.store(0, Ordering::Relaxed);
    let buffer = AlignedBuffer::new(CHUNK_SIZE as usize, 0xA5);
    let started = Instant::now();
    let (bytes, interrupted) = windows_impl::write_file(
        path,
        buffer.as_slice(),
        total_bytes,
        stop,
        progress,
        direct_io,
    )?;
    let elapsed = started.elapsed();
    Ok(PhaseOutcome {
        result: DiskPhaseResult {
            elapsed,
            bytes,
            score: score(bytes, elapsed),
        },
        stopped: interrupted,
    })
}

fn read_phase(
    path: &Path,
    total_bytes: u64,
    stop: &Arc<AtomicBool>,
    progress: &Arc<AtomicU64>,
    direct_io: bool,
) -> Result<PhaseOutcome, String> {
    progress.store(0, Ordering::Relaxed);
    let mut buffer = AlignedBuffer::new(CHUNK_SIZE as usize, 0);
    let started = Instant::now();
    let (bytes, interrupted) = windows_impl::read_file(
        path,
        buffer.as_mut_slice(),
        total_bytes,
        stop,
        progress,
        direct_io,
    )?;
    let elapsed = started.elapsed();
    Ok(PhaseOutcome {
        result: DiskPhaseResult {
            elapsed,
            bytes,
            score: score(bytes, elapsed),
        },
        stopped: interrupted,
    })
}

#[cfg(windows)]
mod windows_impl {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_CREATION_DISPOSITION, FILE_FLAG_NO_BUFFERING,
        FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers,
        OPEN_EXISTING, ReadFile, WriteFile,
    };

    /// Sector alignment used for buffers, chunk sizes and file offsets.
    pub const SECTOR_SIZE: usize = 4096;

    /// Windows always opens the file with `FILE_FLAG_NO_BUFFERING`, so no
    /// additional probe is needed.
    pub fn probe_direct_io(_path: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Closes the handle exactly once, including on error paths.
    struct FileHandle(HANDLE);

    impl Drop for FileHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` was created by `CreateFileW` and is passed to
            // `CloseHandle` exactly once, here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn to_wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open(
        path: &Path,
        access: u32,
        creation: FILE_CREATION_DISPOSITION,
    ) -> Result<FileHandle, String> {
        let wide = to_wide(path);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 path; the security
        // attributes pointer is null (default security); the returned handle
        // is checked against `INVALID_HANDLE_VALUE` right after the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                creation,
                FILE_FLAG_NO_BUFFERING as FILE_FLAGS_AND_ATTRIBUTES,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: `GetLastError` has no preconditions; it only reads the
            // calling thread's last-error code.
            let code = unsafe { GetLastError() };
            return Err(format!(
                "CreateFileW «{}» не удался, код {code}",
                path.display()
            ));
        }
        Ok(FileHandle(handle))
    }

    /// Sequentially writes `total_bytes` (repeating `buffer`) in
    /// sector-aligned chunks, checking `stop` between chunks, then flushes
    /// the file. Returns `(bytes done, interrupted)` or an error message.
    pub fn write_file(
        path: &Path,
        buffer: &[u8],
        total_bytes: u64,
        stop: &Arc<AtomicBool>,
        progress: &Arc<AtomicU64>,
        _direct_io: bool,
    ) -> Result<(u64, bool), String> {
        let handle = open(path, GENERIC_WRITE, CREATE_ALWAYS)?;
        let mut written_total = 0_u64;
        while written_total < total_bytes {
            if stop.load(Ordering::Relaxed) {
                return Ok((written_total, true));
            }
            let to_write = buffer.len() as u32;
            let mut written = 0_u32;
            // SAFETY: `handle.0` is a valid file handle; `buffer` points to
            // `buffer.len()` readable, sector-aligned bytes; `written` is a
            // valid out-pointer; the overlapped pointer is null (synchronous
            // mode).
            let ok = unsafe {
                WriteFile(
                    handle.0,
                    buffer.as_ptr(),
                    to_write,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                // SAFETY: `GetLastError` has no preconditions; it only reads
                // the calling thread's last-error code.
                let code = unsafe { GetLastError() };
                return Err(format!("WriteFile не удался, код {code}"));
            }
            if written != to_write {
                return Err("WriteFile записал не весь буфер".to_string());
            }
            written_total += u64::from(written);
            progress.fetch_add(u64::from(written), Ordering::Relaxed);
        }
        // SAFETY: `handle.0` is a valid file handle opened for writing.
        let flushed = unsafe { FlushFileBuffers(handle.0) };
        if flushed == 0 {
            // SAFETY: `GetLastError` only reads the calling thread's state.
            let code = unsafe { GetLastError() };
            return Err(format!("FlushFileBuffers не удался, код {code}"));
        }
        Ok((written_total, false))
    }

    /// Sequentially reads `total_bytes` into `buffer` in sector-aligned
    /// chunks, checking `stop` between chunks. Returns `(bytes done,
    /// interrupted)` or an error message.
    pub fn read_file(
        path: &Path,
        buffer: &mut [u8],
        total_bytes: u64,
        stop: &Arc<AtomicBool>,
        progress: &Arc<AtomicU64>,
        _direct_io: bool,
    ) -> Result<(u64, bool), String> {
        let handle = open(path, GENERIC_READ, OPEN_EXISTING)?;
        let mut read_total = 0_u64;
        while read_total < total_bytes {
            if stop.load(Ordering::Relaxed) {
                return Ok((read_total, true));
            }
            let to_read = buffer.len() as u32;
            let mut read = 0_u32;
            // SAFETY: `handle.0` is a valid file handle; `buffer` points to
            // `buffer.len()` writable, sector-aligned bytes; `read` is a
            // valid out-pointer; the overlapped pointer is null (synchronous
            // mode).
            let ok = unsafe {
                ReadFile(
                    handle.0,
                    buffer.as_mut_ptr(),
                    to_read,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                // SAFETY: `GetLastError` has no preconditions; it only reads
                // the calling thread's last-error code.
                let code = unsafe { GetLastError() };
                return Err(format!("ReadFile не удался, код {code}"));
            }
            if read != to_read {
                return Err("ReadFile вернул не весь буфер".to_string());
            }
            read_total += u64::from(read);
            progress.fetch_add(u64::from(read), Ordering::Relaxed);
            std::hint::black_box(buffer[0]);
        }
        Ok((read_total, false))
    }
}

#[cfg(not(windows))]
mod windows_impl {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[cfg(target_os = "linux")]
    use std::ffi::CString;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::OpenOptionsExt;

    /// Alignment used for buffers, chunk sizes and file offsets.
    pub const SECTOR_SIZE: usize = 4096;

    #[cfg(target_os = "linux")]
    fn is_tmpfs(dir: &Path) -> bool {
        let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string, `stat` is a
        // valid, properly aligned out-parameter initialized with zeroes, and
        // `statfs` only writes into it. The return value is checked.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the duration of the call.
        let result = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
        result == 0 && stat.f_type == libc::TMPFS_MAGIC
    }

    #[cfg(target_os = "linux")]
    fn is_direct_unsupported(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(code) if code == libc::EINVAL || code == libc::EOPNOTSUPP
        )
    }

    #[cfg(target_os = "linux")]
    pub fn probe_direct_io(path: &Path) -> Result<(), String> {
        let dir = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        if is_tmpfs(dir) {
            return Err(
                "O_DIRECT недоступен: файл на tmpfs, чтение и запись пойдут через кэш ОС"
                    .to_string(),
            );
        }
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_DIRECT);
        match options.open(path) {
            Ok(file) => {
                drop(file);
                Ok(())
            }
            Err(error) if is_direct_unsupported(&error) => Err(format!(
                "O_DIRECT не поддерживается файловой системой ({error}), чтение и запись пойдут через кэш ОС"
            )),
            // Other errors (permissions, missing directory) will be reported
            // by the actual write/read phase.
            Err(_) => Ok(()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn probe_direct_io(_path: &Path) -> Result<(), String> {
        Err("O_DIRECT недоступен на этой ОС, чтение и запись пойдут через кэш ОС".to_string())
    }

    fn open_for_write(path: &Path, direct_io: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(target_os = "linux")]
        if direct_io {
            options.custom_flags(libc::O_DIRECT);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = direct_io;
        options.open(path)
    }

    fn open_for_read(path: &Path, direct_io: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        if direct_io {
            options.custom_flags(libc::O_DIRECT);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = direct_io;
        options.open(path)
    }

    pub fn write_file(
        path: &Path,
        buffer: &[u8],
        total_bytes: u64,
        stop: &Arc<AtomicBool>,
        progress: &Arc<AtomicU64>,
        direct_io: bool,
    ) -> Result<(u64, bool), String> {
        let mut file = open_for_write(path, direct_io)
            .map_err(|error| format!("не удалось создать файл: {error}"))?;
        let mut written_total = 0_u64;
        while written_total < total_bytes {
            if stop.load(Ordering::Relaxed) {
                return Ok((written_total, true));
            }
            let to_write = buffer.len() as u64;
            file.write_all(buffer)
                .map_err(|error| format!("не удалось записать: {error}"))?;
            written_total += to_write;
            progress.fetch_add(to_write, Ordering::Relaxed);
        }
        file.sync_all()
            .map_err(|error| format!("не удалось синхронизировать файл: {error}"))?;
        Ok((written_total, false))
    }

    pub fn read_file(
        path: &Path,
        buffer: &mut [u8],
        total_bytes: u64,
        stop: &Arc<AtomicBool>,
        progress: &Arc<AtomicU64>,
        direct_io: bool,
    ) -> Result<(u64, bool), String> {
        let mut file = open_for_read(path, direct_io)
            .map_err(|error| format!("не удалось открыть файл: {error}"))?;
        let mut read_total = 0_u64;
        while read_total < total_bytes {
            if stop.load(Ordering::Relaxed) {
                return Ok((read_total, true));
            }
            let mut read_now = 0_usize;
            while read_now < buffer.len() {
                match file.read(&mut buffer[read_now..]) {
                    Ok(0) => return Err("файл закончился раньше ожидаемого".to_string()),
                    Ok(count) => read_now += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(format!("не удалось прочитать: {error}")),
                }
            }
            read_total += buffer.len() as u64;
            progress.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        }
        Ok((read_total, false))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let default = default_disk_bench_path();
        let dir = default
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        dir.join(format!("stressdeck-test-{name}-{}.tmp", std::process::id()))
    }

    fn assert_only_direct_warnings(result: &DiskBenchResult) {
        assert!(
            result
                .warnings
                .iter()
                .all(|warning| warning.contains("O_DIRECT")),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn aligned_buffer_starts_at_sector_boundary() {
        let buffer = AlignedBuffer::new(SECTOR_SIZE * 4, 1);
        let view = buffer.as_slice();
        assert_eq!(view.len(), SECTOR_SIZE * 4);
        let address = view.as_ptr() as usize;
        assert_eq!(address % SECTOR_SIZE, 0);
        assert!(view.iter().all(|&byte| byte == 1));
    }

    #[test]
    fn aligned_buffer_mut_slice_stays_aligned() {
        let mut buffer = AlignedBuffer::new(SECTOR_SIZE * 2, 0);
        let view = buffer.as_mut_slice();
        assert_eq!(view.as_ptr() as usize % SECTOR_SIZE, 0);
        view[0] = 7;
        assert_eq!(buffer.as_slice()[0], 7);
    }

    #[test]
    fn disk_bench_writes_reads_and_removes_temp_file() {
        let path = temp_path("full");
        let stop = Arc::new(AtomicBool::new(false));
        let stages = Mutex::new(Vec::new());
        let result = run_disk_bench_at(&path, 8 * 1024 * 1024, &stop, &|stage| {
            if let Ok(mut guard) = stages.lock() {
                guard.push(stage);
            }
        });
        let stages = stages.lock().map(|guard| guard.clone()).unwrap_or_default();

        assert!(!result.stopped);
        assert_only_direct_warnings(&result);
        assert_eq!(stages, vec![DiskStage::Write, DiskStage::Read]);
        let write = result.write.expect("фаза записи должна завершиться");
        let read = result.read.expect("фаза чтения должна завершиться");
        assert_eq!(write.bytes, 8 * 1024 * 1024);
        assert_eq!(read.bytes, 8 * 1024 * 1024);
        assert!(write.score > 0.0);
        assert!(read.score > 0.0);
        assert!(
            !path.exists(),
            "временный файл {} должен быть удалён",
            path.display()
        );
    }

    #[test]
    fn disk_bench_removes_temp_file_after_stop() {
        let path = temp_path("stopped");
        let stop = Arc::new(AtomicBool::new(true));
        let result = run_disk_bench_at(&path, 64 * 1024 * 1024, &stop, &|_| {});

        assert!(result.stopped);
        assert!(result.write.is_none());
        assert!(result.read.is_none());
        assert!(
            !path.exists(),
            "временный файл {} должен удаляться и после Esc",
            path.display()
        );
    }

    #[test]
    fn disk_bench_stopped_mid_write_removes_temp_file() {
        let path = temp_path("mid-write");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1));
            stop_thread.store(true, Ordering::Relaxed);
        });
        let result = run_disk_bench_at(&path, DISK_BENCH_BYTES, &stop, &|_| {});
        handle.join().expect("поток остановки должен завершиться");

        assert!(
            result.stopped,
            "остановка во время записи должна быть учтена"
        );
        assert!(
            result.read.is_none(),
            "после остановки чтение не запускается"
        );
        assert!(
            !path.exists(),
            "временный файл {} должен удаляться при остановке во время записи",
            path.display()
        );
    }

    #[test]
    fn disk_bench_removes_stale_file_from_previous_run() {
        let path = temp_path("stale");
        fs::write(&path, b"leftover").expect("старый файл должен создаваться");
        let stop = Arc::new(AtomicBool::new(false));
        let result = run_disk_bench_at(&path, 4 * 1024 * 1024, &stop, &|_| {});

        assert!(!result.stopped);
        assert!(result.write.is_some());
        assert!(!path.exists());
        assert_only_direct_warnings(&result);
    }

    #[test]
    fn disk_bench_rejects_invalid_size_without_creating_file() {
        let path = temp_path("bad-size");
        let stop = Arc::new(AtomicBool::new(false));
        let result = run_disk_bench_at(&path, 1000, &stop, &|_| {});
        assert!(result.write.is_none());
        assert!(result.read.is_none());
        assert!(!result.warnings.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn score_formula_is_mib_per_second() {
        assert_eq!(score(2 * 1024 * 1024, Duration::from_secs(1)), 2.0);
        assert_eq!(score(0, Duration::from_secs(1)), 0.0);
        assert_eq!(score(1024, Duration::ZERO), 0.0);
    }

    #[test]
    fn standard_disk_size_is_a_multiple_of_chunk() {
        assert!(DISK_BENCH_BYTES.is_multiple_of(CHUNK_SIZE));
    }

    #[cfg(not(windows))]
    #[test]
    fn default_disk_bench_path_is_not_in_temp_dir() {
        let path = default_disk_bench_path();
        assert!(
            !path.starts_with(std::env::temp_dir()),
            "путь по умолчанию {} не должен быть в {}",
            path.display(),
            std::env::temp_dir().display()
        );
        if let Ok(cwd) = std::env::current_dir() {
            assert_eq!(path.parent(), Some(cwd.as_path()));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tmpfs_path_warns_about_direct_io_and_falls_back_to_buffered() {
        let shm = Path::new("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        let path = shm.join(format!("stressdeck-test-tmpfs-{}.tmp", std::process::id()));
        let stop = Arc::new(AtomicBool::new(false));
        let result = run_disk_bench_at(&path, CHUNK_SIZE, &stop, &|_| {});

        assert!(!result.stopped);
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("O_DIRECT") && warning.contains("tmpfs")),
            "{:?}",
            result.warnings
        );
        assert!(result.write.is_some());
        assert!(result.read.is_some());
        assert!(!path.exists());
    }
}
