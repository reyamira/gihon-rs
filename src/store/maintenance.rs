//! Accounting and removal of objects that no manifest or checkpoint names.
//!
//! Builds, imports and receives publish objects before the manifest that names
//! them, so they hold a shared lock on the store and accounting takes it
//! exclusively: a `flock` on the directory, or on Windows a lock file inside.
//! Only digest-named objects that verify and that no evidence references are
//! removed, and anything surprising fails the whole operation before the first
//! removal.

use std::collections::BTreeSet;
use std::fs::{self, DirEntry, File, TryLockError};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use super::transport::objects;
#[cfg(windows)]
use super::windows;
use super::{Store, check_digest, real_dir, regular, sync_dir, transfer};
use crate::{Manifest, digest};

/// What a store holds, before any removal.
#[derive(Debug, Default, Serialize)]
pub struct Usage {
    pub manifests: usize,
    pub checkpoints: usize,
    /// Digest-named objects, referenced or not.
    pub objects: usize,
    pub object_bytes: u64,
    /// Digests of verified objects that no manifest or checkpoint references.
    pub candidates: Vec<String>,
    pub candidate_bytes: u64,
    /// The candidates removed. Empty unless cleanup was applied.
    pub deleted: Vec<String>,
    /// Unrecognized entries, relative to the store root. Never removed.
    pub unknown: Vec<String>,
}

/// The entries of a real directory in name order, or none if it is absent.
fn list(dir: &Path) -> Result<Vec<DirEntry>> {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        metadata => ensure!(
            real_dir(&metadata?),
            "unsafe store directory {}",
            dir.display()
        ),
    }
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(DirEntry::file_name);
    Ok(entries)
}

/// Collect the objects named by every manifest in `kind`, for all projects.
/// Each file must still be exactly what its name says. Returns their number.
fn evidence(
    root: &Path,
    kind: &str,
    referenced: &mut BTreeSet<String>,
    unknown: &mut Vec<String>,
) -> Result<usize> {
    let mut count = 0;
    for entry in list(&root.join(kind))? {
        let file = entry.file_name();
        let name = file.to_string_lossy();
        let pin = name
            .strip_suffix(".json")
            .filter(|pin| check_digest(pin).is_ok());
        let Some(pin) = pin else {
            // Staging files of interrupted writes were never published.
            ensure!(
                name.starts_with(".tmp"),
                "unrecognized entry {kind}/{name}; cannot tell what it references"
            );
            unknown.push(format!("{kind}/{name}"));
            continue;
        };
        let damaged = || format!("damaged evidence {kind}/{name}");
        let mut bytes = Vec::new();
        regular(&entry.path())
            .and_then(|mut file| Ok(file.read_to_end(&mut bytes)?))
            .with_context(damaged)?;
        ensure!(digest(&bytes) == pin, "damaged evidence {kind}/{name}");
        let manifest: Manifest = serde_json::from_slice(&bytes).with_context(damaged)?;
        manifest.validate(&manifest.project).with_context(damaged)?;
        referenced.extend(objects(&manifest).into_iter().map(str::to_owned));
        count += 1;
    }
    Ok(count)
}

pub(crate) struct StoreGuard(File);

impl Drop for StoreGuard {
    fn drop(&mut self) {
        // A concurrent fork can retain a duplicate descriptor until exec.
        // Closing our copy alone would leave the store transiently busy.
        let _ = self.0.unlock();
    }
}

/// The handle that carries a writer's store lock.
#[cfg(unix)]
fn writer_lock(root: &Path) -> io::Result<File> {
    File::open(root)
}

#[cfg(windows)]
fn writer_lock(root: &Path) -> io::Result<File> {
    windows::open_lock(root, true)
}

/// The handle that cleanup locks exclusively.
#[cfg(unix)]
fn cleanup_lock(root: &Path) -> Result<Option<File>> {
    Ok(Some(File::open(root)?))
}

/// Never creates a lock file in a directory that holds anything but a store.
/// Cleanup refuses to apply there, so only an unlocked report remains.
#[cfg(windows)]
fn cleanup_lock(root: &Path) -> Result<Option<File>> {
    let only_store = list(root)?.iter().all(|entry| {
        let name = entry.file_name();
        [
            "objects",
            "manifests",
            "checkpoints",
            "local",
            "trees",
            windows::LOCK,
        ]
        .iter()
        .any(|known| name == *known)
    });
    match windows::open_lock(root, only_store) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        lock => Ok(Some(lock?)),
    }
}

impl Store {
    /// Hold the guard for the whole of a build, import or receive, so
    /// that cleanup cannot remove objects whose manifest is not yet published.
    /// Writers share the lock and wait for a running cleanup.
    pub(crate) fn writer_guard(&self) -> Result<StoreGuard> {
        #[cfg(windows)]
        windows::check_path(&self.root)?;
        fs::create_dir_all(&self.root)?;
        let lock = writer_lock(&self.root)?;
        lock.lock_shared()
            .with_context(|| format!("locking store {}", self.root.display()))?;
        Ok(StoreGuard(lock))
    }

    /// The same report as a dry-run [`Store::cleanup`].
    pub fn usage(&self) -> Result<Usage> {
        self.cleanup(false)
    }

    /// Report, and with `apply` remove, the objects that nothing references.
    /// Manifests and checkpoints of all projects protect their objects and are
    /// never removed. Without `apply` nothing in the store changes, except that
    /// Windows may add the empty lock file.
    ///
    /// Fails without waiting while a writer or another cleanup holds the store,
    /// and on damaged evidence, missing or corrupt objects and unsafe entries.
    /// Applying also requires a root holding only the store's directories, with
    /// at least one manifest or checkpoint, so other paths are never touched.
    pub fn cleanup(&self, apply: bool) -> Result<Usage> {
        self.cleanup_protected(apply, &[], &[])
    }

    /// Also require these independently recorded pins to exist. This catches
    /// missing evidence before any of its objects can be mistaken for orphans.
    pub fn cleanup_protected(
        &self,
        apply: bool,
        manifests: &[String],
        checkpoints: &[String],
    ) -> Result<Usage> {
        // A trailing slash would make the next check follow a symlinked root.
        let root: PathBuf = self.root.components().collect();
        ensure!(
            real_dir(
                &root
                    .symlink_metadata()
                    .with_context(|| format!("inspecting store {}", root.display()))?
            ),
            "store root {} is not a real directory",
            root.display()
        );
        let lock = cleanup_lock(&root)?;
        if let Some(lock) = &lock {
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => bail!("store {} is busy", root.display()),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        let _guard = lock.map(StoreGuard);

        let mut usage = Usage::default();
        for entry in list(&root)? {
            let name = entry.file_name();
            #[cfg(windows)]
            if name == windows::LOCK {
                ensure!(entry.file_type()?.is_file(), "unsafe store lock");
                continue;
            }
            if name == "trees" || name == "local" {
                ensure!(entry.file_type()?.is_dir(), "unsafe store subdirectory");
                continue;
            }
            if name != "objects" && name != "manifests" && name != "checkpoints" {
                // This may be somebody's directory, or a newer kind of store.
                ensure!(
                    !apply,
                    "unrecognized entry {name:?} in {}; not removing anything",
                    root.display()
                );
                usage.unknown.push(name.to_string_lossy().into_owned());
            }
        }
        for (kind, pins) in [("manifests", manifests), ("checkpoints", checkpoints)] {
            for pin in pins {
                check_digest(pin)?;
                ensure!(
                    root.join(kind)
                        .join(format!("{pin}.json"))
                        .symlink_metadata()?
                        .is_file(),
                    "missing required {kind} pin {pin}"
                );
            }
        }
        let mut referenced = BTreeSet::new();
        usage.manifests = evidence(&root, "manifests", &mut referenced, &mut usage.unknown)?;
        usage.checkpoints = evidence(&root, "checkpoints", &mut referenced, &mut usage.unknown)?;

        let dir = root.join("objects");
        for entry in list(&dir)? {
            let file = entry.file_name();
            let name = file.to_string_lossy();
            if check_digest(&name).is_err() {
                usage.unknown.push(format!("objects/{name}"));
                continue;
            }
            // Does not follow symlinks.
            let metadata = entry.metadata()?;
            ensure!(metadata.is_file(), "object {name} is not a regular file");
            usage.objects += 1;
            usage.object_bytes += metadata.len();
            // Referenced bytes are verified where they are used.
            if !referenced.remove(&*name) {
                ensure!(
                    transfer(regular(&entry.path())?, io::sink())? == *name,
                    "corrupt unreferenced object {name}"
                );
                usage.candidate_bytes += metadata.len();
                usage.candidates.push(name.into_owned());
            }
        }
        // Only references without an object remain.
        if let Some(missing) = referenced.first() {
            bail!("missing object {missing}");
        }

        if apply {
            ensure!(
                usage.manifests + usage.checkpoints > 0,
                "no manifest or checkpoint in {}; not removing anything",
                root.display()
            );
            for name in &usage.candidates {
                fs::remove_file(dir.join(name))
                    .with_context(|| format!("removing object {name}"))?;
            }
            if !usage.candidates.is_empty() {
                sync_dir(&dir)?;
            }
            usage.deleted.clone_from(&usage.candidates);
        }
        Ok(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_writer_releases_lock_even_with_an_inherited_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let guard = store.writer_guard().unwrap();
        let _inherited = guard.0.try_clone().unwrap();
        assert!(store.usage().is_err());
        drop(guard);
        assert_eq!(store.usage().unwrap().objects, 0);
    }
}
