use std::fs::File;

pub const DEFAULT_GENTLE_CONCURRENCY: usize = 2;
pub const DEFAULT_MEMORY_BUDGET_MB: usize = 256;
pub const MIN_MEMORY_BUDGET_MB: usize = 16;

pub fn effective_concurrency(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_GENTLE_CONCURRENCY
    } else {
        requested
    }
}

pub fn memory_budget_bytes(budget_mb: usize) -> usize {
    budget_mb
        .max(MIN_MEMORY_BUDGET_MB)
        .saturating_mul(1024 * 1024)
}

#[cfg(target_os = "macos")]
pub fn apply_background_qos() {
    const PRIO_DARWIN_PROCESS: i32 = 4;
    const PRIO_DARWIN_BG: i32 = 0x1000;
    const IOPOL_TYPE_DISK: i32 = 0;
    const IOPOL_SCOPE_PROCESS: i32 = 0;
    const IOPOL_UTILITY: i32 = 2;

    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    }

    // SAFETY: Process-wide macOS E-core background QoS and utility disk I/O policy syscalls.
    unsafe {
        let _ = setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG);
        let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY);
    }
}

#[cfg(target_os = "linux")]
pub fn apply_background_qos() {
    const PRIO_PROCESS: i32 = 0;
    const IOPRIO_WHO_PROCESS: i64 = 1;
    const IOPRIO_CLASS_IDLE: i64 = 3;
    const IOPRIO_CLASS_SHIFT: i64 = 13;

    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        fn syscall(num: i64, ...) -> i64;
    }

    // SAFETY: Process-wide Linux nice and idle I/O priority syscalls for current process.
    unsafe {
        let _ = setpriority(PRIO_PROCESS, 0, 19);
        #[cfg(target_arch = "x86_64")]
        {
            const SYS_IOPRIO_SET: i64 = 251;
            let _ = syscall(
                SYS_IOPRIO_SET,
                IOPRIO_WHO_PROCESS,
                0i64,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            );
        }
        #[cfg(target_arch = "aarch64")]
        {
            const SYS_IOPRIO_SET: i64 = 30;
            let _ = syscall(
                SYS_IOPRIO_SET,
                IOPRIO_WHO_PROCESS,
                0i64,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            );
        }
    }
}

#[cfg(windows)]
pub fn apply_background_qos() {
    const PROCESS_MODE_BACKGROUND_BEGIN: u32 = 0x0010_0000;
    const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;

    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetPriorityClass(process: *mut std::ffi::c_void, priority_class: u32) -> i32;
    }

    // SAFETY: Standard Win32 calls on the pseudo-handle for the current process.
    unsafe {
        let current = GetCurrentProcess();
        if SetPriorityClass(current, PROCESS_MODE_BACKGROUND_BEGIN) == 0 {
            let _ = SetPriorityClass(current, IDLE_PRIORITY_CLASS);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn apply_background_qos() {}

#[cfg(target_os = "macos")]
pub fn mark_file_nocache(file: &File) {
    use std::os::unix::io::AsRawFd;
    const F_NOCACHE: i32 = 48;

    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    // SAFETY: F_NOCACHE is a standard macOS fcntl flag on a valid open file descriptor.
    unsafe {
        let _ = fcntl(file.as_raw_fd(), F_NOCACHE, 1i32);
    }
}

#[cfg(target_os = "linux")]
pub fn mark_file_nocache(file: &File) {
    use std::os::unix::io::AsRawFd;
    const POSIX_FADV_SEQUENTIAL: i32 = 2;

    unsafe extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }

    // SAFETY: posix_fadvise is an advisory hint on a valid open file descriptor.
    unsafe {
        let _ = posix_fadvise(file.as_raw_fd(), 0, 0, POSIX_FADV_SEQUENTIAL);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn mark_file_nocache(_file: &File) {}

#[cfg(unix)]
pub fn advise_mmap_dontneed(ptr: *const u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    const MADV_DONTNEED: i32 = 4;

    unsafe extern "C" {
        fn madvise(addr: *mut std::ffi::c_void, len: usize, advice: i32) -> i32;
    }

    // SAFETY: Read-only mmap region hint; kernel only drops clean file-backed pages.
    unsafe {
        let _ = madvise(ptr as *mut std::ffi::c_void, len, MADV_DONTNEED);
    }
}

#[cfg(not(unix))]
pub fn advise_mmap_dontneed(_ptr: *const u8, _len: usize) {}

#[cfg(target_os = "macos")]
pub fn release_allocator_memory() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: Passing a null zone asks macOS libmalloc to purge empty pages across all zones.
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn release_allocator_memory() {}

#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: Signal 0 only checks process existence without delivering a signal.
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(windows)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: Standard Win32 process handle lifecycle with immediate CloseHandle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
pub fn is_pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn concurrency_defaults_conservatively_when_zero() {
        assert_eq!(effective_concurrency(0), DEFAULT_GENTLE_CONCURRENCY);
        assert_eq!(effective_concurrency(1), 1);
        assert_eq!(effective_concurrency(4), 4);
    }

    #[test]
    fn memory_budget_enforces_minimum_floor() {
        assert_eq!(memory_budget_bytes(0), MIN_MEMORY_BUDGET_MB * 1024 * 1024);
        assert_eq!(memory_budget_bytes(4), MIN_MEMORY_BUDGET_MB * 1024 * 1024);
        assert_eq!(memory_budget_bytes(256), 256 * 1024 * 1024);
    }

    #[test]
    fn file_nocache_and_allocator_relief_run_safely() {
        let tmp = NamedTempFile::new().unwrap();
        mark_file_nocache(tmp.as_file());
        release_allocator_memory();
    }
}
