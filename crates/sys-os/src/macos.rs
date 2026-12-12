//! Isolated Darwin `unsafe` syscall wrappers (`F_PREALLOCATE`, QoS, `sysctl`, `statfs`, Rosetta 2).

use std::ffi::CStr;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{PreallocOutcome, EIGHT_GIB};

/// Pre-allocates `len` bytes on APFS via `fcntl(F_PREALLOCATE)`.
pub(crate) fn preallocate_apfs(file: &File, len: u64) -> std::io::Result<PreallocOutcome> {
    let fd = file.as_raw_fd();
    let len_i64 = i64::try_from(len).unwrap_or(i64::MAX);
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATECONTIG,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: len_i64,
        fst_bytesalloc: 0,
    };

    // SAFETY: `fd` is an open file descriptor borrowed from `&File`, and `store` is a valid,
    // initialized `libc::fstore_t` passed by mutable reference to `fcntl(F_PREALLOCATE)`.
    let mut rc = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
    if rc == -1 {
        store.fst_flags = libc::F_ALLOCATEALL;
        // SAFETY: Same preconditions as above with `F_ALLOCATEALL` fallback.
        rc = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
    }
    if rc == -1 {
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if matches!(raw, libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL) {
            return Ok(PreallocOutcome::Unsupported);
        }
        return Err(err);
    }
    Ok(PreallocOutcome::Preallocated)
}

/// Disables unified buffer cache retention (`fcntl(F_NOCACHE, 1)`) for large sequential I/O.
pub(crate) fn set_file_nocache(file: &File) -> bool {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is an open file descriptor borrowed from `&File`, and `F_NOCACHE` takes a plain `c_int` flag (`1`).
    unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) != -1 }
}

/// Pins the current worker thread to Apple Silicon Performance cores (`QOS_CLASS_USER_INITIATED`).
pub(crate) fn set_pcore_qos() -> bool {
    // SAFETY: `pthread_set_qos_class_self_np` operates purely on the calling thread's
    // dispatch QoS metadata with a valid `qos_class_t` variant and relative priority 0.
    let rc = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
    };
    rc == 0
}

pub(crate) fn host_memory_bytes() -> u64 {
    sysctl_u64(c"hw.memsize").unwrap_or(EIGHT_GIB)
}

pub(crate) fn perf_core_count() -> usize {
    sysctl_u64(c"hw.perflevel0.physicalcpu")
        .or_else(|| sysctl_u64(c"hw.physicalcpu"))
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(4)
        })
}

pub(crate) fn is_apfs_path(path: &Path) -> bool {
    let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated string and `st` is writable `statfs` storage.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `statfs` succeeded and initialized `f_fstypename`.
    let st = unsafe { st.assume_init() };
    // SAFETY: `f_fstypename` is a NUL-terminated ASCII C string inside `statfs`.
    let fs_name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) };
    fs_name.to_str().is_ok_and(|s| s.eq_ignore_ascii_case("apfs"))
}

pub(crate) fn detect_macos_wine() -> Option<PathBuf> {
    let static_paths = [
        "/opt/homebrew/bin/wine",
        "/opt/homebrew/bin/wine64",
        "/usr/local/bin/wine",
        "/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/wine",
    ];
    for p in static_paths {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let whisky_wine = PathBuf::from(home)
            .join("Library/Application Support/com.isaacmarovitz.Whisky/Libraries/Wine/bin/wine");
        if whisky_wine.is_file() {
            return Some(whisky_wine);
        }
    }
    None
}

pub(crate) fn probe_rosetta2() -> bool {
    Command::new("arch")
        .args(["-x86_64", "/usr/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut val = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `name` is a static valid C string, and `val`/`len` provide properly aligned
    // output storage for `sysctlbyname`.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast::<libc::c_void>(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len == std::mem::size_of::<u64>() {
        return Some(val);
    }

    let mut val32 = 0u32;
    let mut len32 = std::mem::size_of::<u32>();
    // SAFETY: Same preconditions as above with `u32` buffer.
    let rc32 = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val32).cast::<libc::c_void>(),
            &raw mut len32,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc32 == 0 && len32 == std::mem::size_of::<u32>() {
        Some(u64::from(val32))
    } else {
        None
    }
}
