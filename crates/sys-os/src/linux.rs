//! Isolated Linux `unsafe` syscall wrappers (`posix_fallocate`, `/proc/meminfo`, `statfs`, Proton/Lutris).

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crate::{InstallCommands, PreallocOutcome, EIGHT_GIB};

/// Pre-allocates `len` bytes on Linux filesystems via `posix_fallocate`.
pub(crate) fn preallocate_linux(file: &File, len: u64) -> std::io::Result<PreallocOutcome> {
    let fd = file.as_raw_fd();
    let len_off = libc::off_t::try_from(len).unwrap_or(libc::off_t::MAX);
    // SAFETY: `fd` is an open file descriptor borrowed from `&File`, offset `0`, length `len_off >= 0`.
    let rc = unsafe { libc::posix_fallocate(fd, 0, len_off) };
    if rc == 0 {
        return Ok(PreallocOutcome::Preallocated);
    }
    if matches!(rc, libc::EOPNOTSUPP | libc::EINVAL) {
        return Ok(PreallocOutcome::Unsupported);
    }
    Err(std::io::Error::from_raw_os_error(rc))
}

/// Hints the kernel page cache to drop sequential pages (`POSIX_FADV_DONTNEED`).
pub(crate) fn advise_file_dontneed(file: &File, offset: u64, len: u64) -> bool {
    let fd = file.as_raw_fd();
    let off = libc::off_t::try_from(offset).unwrap_or(0);
    let len_off = libc::off_t::try_from(len).unwrap_or(0);
    // SAFETY: `fd` is an open file descriptor borrowed from `&File`, and `POSIX_FADV_DONTNEED` is an advisory hint.
    unsafe { libc::posix_fadvise(fd, off, len_off, libc::POSIX_FADV_DONTNEED) == 0 }
}

pub(crate) fn host_memory_bytes() -> u64 {
    let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") else {
        return EIGHT_GIB;
    };
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kib_str) = rest.split_whitespace().next() {
                if let Ok(kib) = kib_str.parse::<u64>() {
                    return kib.saturating_mul(1024);
                }
            }
        }
    }
    EIGHT_GIB
}

pub(crate) fn is_fast_prealloc_fs(path: &Path) -> bool {
    let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated string and `st` is writable `libc::statfs`.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `statfs` succeeded and initialized `f_type`.
    let st = unsafe { st.assume_init() };
    // EXT4_SUPER_MAGIC = 0xEF53, BTRFS_SUPER_MAGIC = 0x9123683E, XFS_SUPER_MAGIC = 0x58465342
    matches!(st.f_type as u64, 0xEF53 | 0x9123_683E | 0x5846_5342)
}

pub(crate) fn detect_linux_wine() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        // Check Lutris Wine runners.
        let lutris_dir = home_path.join(".local/share/lutris/runners/wine");
        if let Some(found) = scan_wine_subdirs(&lutris_dir, "bin/wine") {
            return Some(found);
        }
        // Check Steam Proton custom compatibility tools.
        let compat_dir = home_path.join(".steam/root/compatibilitytools.d");
        if let Some(found) = scan_wine_subdirs(&compat_dir, "files/bin/wine") {
            return Some(found);
        }
        // Check Steam official Proton installs.
        let steam_common = home_path.join(".steam/steam/steamapps/common");
        if let Some(found) = scan_wine_subdirs(&steam_common, "files/bin/wine") {
            return Some(found);
        }
    }
    None
}

fn scan_wine_subdirs(base: &Path, rel_wine: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(base).ok()?;
    for entry in rd.flatten() {
        let candidate = entry.path().join(rel_wine);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn linux_install_hints() -> InstallCommands {
    let os_release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let lower = os_release.to_ascii_lowercase();
    if lower.contains("fedora") || lower.contains("rhel") {
        InstallCommands {
            innoextract: "sudo dnf install -y innoextract".to_owned(),
            wine: "sudo dnf install -y wine".to_owned(),
            combined: "sudo dnf install -y innoextract wine".to_owned(),
        }
    } else if lower.contains("arch") {
        InstallCommands {
            innoextract: "sudo pacman -S --needed innoextract".to_owned(),
            wine: "sudo pacman -S --needed wine".to_owned(),
            combined: "sudo pacman -S --needed innoextract wine".to_owned(),
        }
    } else {
        InstallCommands {
            innoextract: "sudo apt-get update && sudo apt-get install -y innoextract".to_owned(),
            wine: "sudo apt-get install -y wine64".to_owned(),
            combined: "sudo apt-get update && sudo apt-get install -y innoextract wine64"
                .to_owned(),
        }
    }
}
