//! Windows resolves some names to devices or data streams, follows reparse
//! points and cannot lock or flush a directory.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_TYPE_DISK, GetFileType, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

/// The store lock, a file in the root because directories cannot be locked.
pub(super) const LOCK: &str = "lock";

/// A device in every directory, with any extension.
pub(super) fn device_name(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return true;
    }
    match stem.split_at_checked(3) {
        Some((port, unit))
            if port.eq_ignore_ascii_case("COM") || port.eq_ignore_ascii_case("LPT") =>
        {
            let mut unit = unit.chars();
            matches!(unit.next(), Some('0'..='9' | '¹' | '²' | '³')) && unit.next().is_none()
        }
        _ => false,
    }
}

/// Reject a path that names a device or data stream, or that Windows would
/// silently rewrite to another name.
pub(crate) fn check_path(path: &Path) -> Result<()> {
    let safe = path.components().all(|component| match component {
        Component::Prefix(prefix) => !matches!(prefix.kind(), Prefix::DeviceNS(_)),
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            !name.contains([':', '\0']) && !name.ends_with(['.', ' ']) && !device_name(&name)
        }
        _ => true,
    });
    ensure!(safe, "unsafe Windows path {}", path.display());
    Ok(())
}

pub(super) fn is_reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Open an existing regular file itself, never a device, pipe or reparse point.
/// The opened handle is checked, so the path cannot change in between.
pub(super) fn regular(path: &Path) -> Result<File> {
    check_path(path)?;
    let inspecting = || format!("inspecting {}", path.display());
    let file = OpenOptions::new()
        .read(true)
        // Backup semantics open directories too, to report them as such.
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .with_context(inspecting)?;
    // SAFETY: `file` owns the handle for the whole call.
    let on_disk = unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK;
    let plain = on_disk && {
        let metadata = file.metadata().with_context(inspecting)?;
        metadata.is_file() && !is_reparse(&metadata)
    };
    ensure!(plain, "expected a regular file at {}", path.display());
    Ok(file)
}

/// Open the lock file of the store at `root`, creating it only if `create`.
pub(super) fn open_lock(root: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(LOCK))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(io::Error::other("store lock is not a regular file"));
    }
    Ok(file)
}

/// Rename without replacing anything, returning once the move is on disk.
/// `fs::rename` would replace an existing file.
pub(super) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain([0]).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_stream_and_rewritten_names_are_unsafe() {
        for unsafe_path in [
            "NUL",
            r"out\con.tar.gz",
            r"out\Com1 .log",
            r"out\lpt²",
            r"out\file:stream",
            r"out\trailing.",
            r"out\trailing ",
            r"\\.\pipe\name",
        ] {
            assert!(check_path(Path::new(unsafe_path)).is_err(), "{unsafe_path}");
        }
        for safe_path in [
            r"C:\dir\.gihon",
            r"\\?\C:\dir\null",
            r"..\com10\console.log",
        ] {
            assert!(check_path(Path::new(safe_path)).is_ok(), "{safe_path}");
        }
    }
}
