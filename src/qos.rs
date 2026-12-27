use std::fs::File;

pub const DEFAULT_GENTLE_CONCURRENCY: usize = 2;
pub const DEFAULT_MEMORY_BUDGET_MB: usize = 256;
pub const MIN_MEMORY_BUDGET_MB: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineTier {
    Low,
    Mid,
    High,
    Workstation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosLevel {
    ThrottledBackground,
    GentleUtility,
    Foreground,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardwareSpec {
    pub logical_cores: usize,
    pub total_memory_mb: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceBudget {
    pub tier: MachineTier,
    pub concurrency: usize,
    pub memory_budget_mb: usize,
    pub qos: QosLevel,
}

#[cfg(target_os = "macos")]
fn detect_total_memory_mb() -> usize {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *const std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let mut mem_bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    // SAFETY: Standard read-only sysctlbyname query for macOS physical RAM size.
    let rc = unsafe {
        sysctlbyname(
            name.as_ptr(),
            (&mut mem_bytes as *mut u64).cast(),
            &mut size,
            std::ptr::null(),
            0,
        )
    };
    if rc == 0 && mem_bytes > 0 {
        (mem_bytes / (1024 * 1024)) as usize
    } else {
        8_192
    }
}

#[cfg(target_os = "linux")]
fn detect_total_memory_mb() -> usize {
    if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:")
                && let Some(kb_str) = rest.split_whitespace().next()
                && let Ok(kb) = kb_str.parse::<u64>()
                && kb > 0
            {
                return (kb / 1024) as usize;
            }
        }
    }
    8_192
}

#[cfg(windows)]
fn detect_total_memory_mb() -> usize {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: Properly sized MEMORYSTATUSEX struct passed to Win32 GlobalMemoryStatusEx.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok != 0 && status.ull_total_phys > 0 {
        (status.ull_total_phys / (1024 * 1024)) as usize
    } else {
        8_192
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_total_memory_mb() -> usize {
    8_192
}

pub fn detect_hardware_spec() -> HardwareSpec {
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(DEFAULT_GENTLE_CONCURRENCY);
    HardwareSpec {
        logical_cores: logical_cores.max(1),
        total_memory_mb: detect_total_memory_mb(),
    }
}

pub fn classify_tier(spec: HardwareSpec) -> MachineTier {
    if spec.logical_cores <= 4 || spec.total_memory_mb <= 10_240 {
        MachineTier::Low
    } else if spec.logical_cores <= 8 || spec.total_memory_mb <= 20_480 {
        MachineTier::Mid
    } else if spec.logical_cores <= 14 || spec.total_memory_mb <= 40_960 {
        MachineTier::High
    } else {
        MachineTier::Workstation
    }
}

pub fn allocate_resources(spec: HardwareSpec, foreground: bool) -> ResourceBudget {
    let tier = classify_tier(spec);
    let cores = spec.logical_cores.max(1);
    let (concurrency, memory_budget_mb, bg_qos) = match tier {
        MachineTier::Low => {
            let bg_conc = if cores <= 2 || spec.total_memory_mb <= 4_096 {
                1
            } else {
                2
            };
            let fg_conc = if cores <= 2 {
                cores.min(2)
            } else {
                cores.clamp(1, 4)
            };
            let mem_mb = if spec.total_memory_mb <= 4_096 {
                32
            } else if spec.total_memory_mb <= 8_192 {
                64
            } else {
                128
            };
            (
                if foreground { fg_conc } else { bg_conc },
                mem_mb,
                QosLevel::ThrottledBackground,
            )
        }
        MachineTier::Mid => (
            if foreground {
                (cores * 3 / 4).clamp(4, 6).min(cores)
            } else {
                (cores / 2).clamp(2, 4)
            },
            256,
            QosLevel::ThrottledBackground,
        ),
        MachineTier::High => (
            if foreground {
                (cores * 3 / 4).clamp(6, 10).min(cores)
            } else {
                4
            },
            512,
            QosLevel::GentleUtility,
        ),
        MachineTier::Workstation => (
            if foreground {
                (cores * 3 / 4).clamp(8, 16).min(cores)
            } else {
                4
            },
            if spec.total_memory_mb >= 61_440 {
                1024
            } else {
                768
            },
            QosLevel::GentleUtility,
        ),
    };
    ResourceBudget {
        tier,
        concurrency: concurrency.max(1),
        memory_budget_mb,
        qos: if foreground {
            QosLevel::Foreground
        } else {
            bg_qos
        },
    }
}

pub fn effective_concurrency(requested: usize) -> usize {
    effective_concurrency_for(requested, false)
}

pub fn effective_concurrency_for(requested: usize, foreground: bool) -> usize {
    if requested == 0 {
        allocate_resources(detect_hardware_spec(), foreground).concurrency
    } else {
        requested
    }
}

pub fn effective_memory_budget_mb(requested: usize) -> usize {
    if requested == 0 {
        allocate_resources(detect_hardware_spec(), false).memory_budget_mb
    } else {
        requested.max(MIN_MEMORY_BUDGET_MB)
    }
}

pub fn memory_budget_bytes(budget_mb: usize) -> usize {
    budget_mb
        .max(MIN_MEMORY_BUDGET_MB)
        .saturating_mul(1024 * 1024)
}

#[cfg(target_os = "macos")]
pub fn apply_qos(level: QosLevel) {
    const PRIO_PROCESS: i32 = 0;
    const PRIO_DARWIN_PROCESS: i32 = 4;
    const PRIO_DARWIN_BG: i32 = 0x1000;
    const IOPOL_TYPE_DISK: i32 = 0;
    const IOPOL_SCOPE_PROCESS: i32 = 0;
    const IOPOL_UTILITY: i32 = 2;

    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    }

    match level {
        QosLevel::ThrottledBackground => {
            // SAFETY: Process-wide macOS E-core background QoS and utility disk I/O policy syscalls.
            unsafe {
                let _ = setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG);
                let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY);
            }
        }
        QosLevel::GentleUtility => {
            // SAFETY: Process-wide macOS nice +10 and utility disk I/O policy syscalls.
            unsafe {
                let _ = setpriority(PRIO_PROCESS, 0, 10);
                let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY);
            }
        }
        QosLevel::Foreground => {}
    }
}

#[cfg(target_os = "linux")]
pub fn apply_qos(level: QosLevel) {
    const PRIO_PROCESS: i32 = 0;
    const IOPRIO_WHO_PROCESS: i64 = 1;
    const IOPRIO_CLASS_BE: i64 = 2;
    const IOPRIO_CLASS_IDLE: i64 = 3;
    const IOPRIO_CLASS_SHIFT: i64 = 13;

    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        fn syscall(num: i64, ...) -> i64;
    }

    let (nice_val, ioprio_val) = match level {
        QosLevel::ThrottledBackground => (19, IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT),
        QosLevel::GentleUtility => (10, (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 6),
        QosLevel::Foreground => return,
    };

    // SAFETY: Process-wide Linux nice and I/O priority syscalls for current process.
    unsafe {
        let _ = setpriority(PRIO_PROCESS, 0, nice_val);
        #[cfg(target_arch = "x86_64")]
        {
            const SYS_IOPRIO_SET: i64 = 251;
            let _ = syscall(SYS_IOPRIO_SET, IOPRIO_WHO_PROCESS, 0i64, ioprio_val);
        }
        #[cfg(target_arch = "aarch64")]
        {
            const SYS_IOPRIO_SET: i64 = 30;
            let _ = syscall(SYS_IOPRIO_SET, IOPRIO_WHO_PROCESS, 0i64, ioprio_val);
        }
    }
}

#[cfg(windows)]
pub fn apply_qos(level: QosLevel) {
    const PROCESS_MODE_BACKGROUND_BEGIN: u32 = 0x0010_0000;
    const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetPriorityClass(process: *mut std::ffi::c_void, priority_class: u32) -> i32;
    }

    // SAFETY: Standard Win32 calls on the pseudo-handle for the current process.
    unsafe {
        let current = GetCurrentProcess();
        match level {
            QosLevel::ThrottledBackground => {
                if SetPriorityClass(current, PROCESS_MODE_BACKGROUND_BEGIN) == 0 {
                    let _ = SetPriorityClass(current, IDLE_PRIORITY_CLASS);
                }
            }
            QosLevel::GentleUtility => {
                let _ = SetPriorityClass(current, BELOW_NORMAL_PRIORITY_CLASS);
            }
            QosLevel::Foreground => {}
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn apply_qos(_level: QosLevel) {}

pub fn apply_background_qos() {
    apply_qos(allocate_resources(detect_hardware_spec(), false).qos);
}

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
    fn concurrency_defaults_adaptively_when_zero_and_respects_override() {
        let auto = effective_concurrency(0);
        assert!(auto >= 1);
        assert_eq!(effective_concurrency(1), 1);
        assert_eq!(effective_concurrency(4), 4);
    }

    #[test]
    fn hardware_detection_and_tiered_resource_allocation_scale_with_machine_spec() {
        let host = detect_hardware_spec();
        assert!(host.logical_cores >= 1);
        assert!(host.total_memory_mb >= 512);

        let low_2c = allocate_resources(HardwareSpec { logical_cores: 2, total_memory_mb: 8_192 }, false);
        assert_eq!(low_2c.tier, MachineTier::Low);
        assert_eq!(low_2c.concurrency, 1);
        assert_eq!(low_2c.memory_budget_mb, 64);
        assert_eq!(low_2c.qos, QosLevel::ThrottledBackground);

        let low_4gb = allocate_resources(HardwareSpec { logical_cores: 4, total_memory_mb: 4_096 }, false);
        assert_eq!(low_4gb.tier, MachineTier::Low);
        assert_eq!(low_4gb.concurrency, 1);
        assert_eq!(low_4gb.memory_budget_mb, 32);

        let low = allocate_resources(HardwareSpec { logical_cores: 4, total_memory_mb: 8_192 }, false);
        assert_eq!(low.tier, MachineTier::Low);
        assert_eq!(low.concurrency, 2);
        assert_eq!(low.memory_budget_mb, 64);
        assert_eq!(low.qos, QosLevel::ThrottledBackground);

        let m1_8gb = allocate_resources(HardwareSpec { logical_cores: 8, total_memory_mb: 8_192 }, false);
        assert_eq!(m1_8gb.tier, MachineTier::Low);
        assert_eq!(m1_8gb.concurrency, 2);
        assert_eq!(m1_8gb.memory_budget_mb, 64);

        let low_16gb = allocate_resources(HardwareSpec { logical_cores: 4, total_memory_mb: 16_384 }, false);
        assert_eq!(low_16gb.tier, MachineTier::Low);
        assert_eq!(low_16gb.concurrency, 2);
        assert_eq!(low_16gb.memory_budget_mb, 128);

        let mid = allocate_resources(HardwareSpec { logical_cores: 8, total_memory_mb: 16_384 }, false);
        assert_eq!(mid.tier, MachineTier::Mid);
        assert_eq!(mid.concurrency, 4);
        assert_eq!(mid.memory_budget_mb, 256);
        assert_eq!(mid.qos, QosLevel::ThrottledBackground);

        let high = allocate_resources(HardwareSpec { logical_cores: 12, total_memory_mb: 32_768 }, false);
        assert_eq!(high.tier, MachineTier::High);
        assert_eq!(high.concurrency, 4);
        assert_eq!(high.memory_budget_mb, 512);
        assert_eq!(high.qos, QosLevel::GentleUtility);

        let ws16 = allocate_resources(HardwareSpec { logical_cores: 16, total_memory_mb: 65_536 }, false);
        assert_eq!(ws16.tier, MachineTier::Workstation);
        assert_eq!(ws16.concurrency, 4);
        assert_eq!(ws16.memory_budget_mb, 1024);
        assert_eq!(ws16.qos, QosLevel::GentleUtility);

        let ws32 = allocate_resources(HardwareSpec { logical_cores: 32, total_memory_mb: 131_072 }, false);
        assert_eq!(ws32.tier, MachineTier::Workstation);
        assert_eq!(ws32.concurrency, 4);
        assert_eq!(ws32.memory_budget_mb, 1024);

        let ws16_fg = allocate_resources(HardwareSpec { logical_cores: 16, total_memory_mb: 65_536 }, true);
        assert_eq!(ws16_fg.concurrency, 12);
        assert_eq!(ws16_fg.qos, QosLevel::Foreground);

        assert!(effective_memory_budget_mb(0) >= 32);
        assert_eq!(effective_memory_budget_mb(64), 64);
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
