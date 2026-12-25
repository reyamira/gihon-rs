use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};

use crate::{Artifact, Manifest, digest, identity};

mod delivery;
mod maintenance;
mod scratch;
mod transport;
#[cfg(unix)]
mod trees;
#[cfg(windows)]
mod windows;

pub use delivery::Delivery;
pub use maintenance::Usage;
pub use transport::Transfer;
#[cfg(windows)]
pub(crate) use windows::check_path;
#[cfg(windows)]
use windows::regular;

/// A local content-addressed store. There is deliberately no mutable index
/// mapping branches, jobs or the latest attempt to a trusted manifest.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

pub(crate) fn check_digest(value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "expected a lowercase SHA-256 digest"
    );
    Ok(())
}

/// Accept only flat names from the POSIX portable set that stay distinct on a
/// case-insensitive filesystem. No names means a single-file output.
pub(crate) fn validate_outputs(names: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        ensure!(
            !name.is_empty()
                && name.len() <= 255
                && !name.starts_with('-')
                // Also excludes "." and "..".
                && !name.ends_with('.')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            "unsafe output name {name:?}"
        );
        ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "duplicate output name {name:?}"
        );
        #[cfg(windows)]
        ensure!(!windows::device_name(name), "unsafe output name {name:?}");
    }
    Ok(())
}

/// A directory itself, never a link or, on Windows, another reparse point.
fn real_dir(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    if windows::is_reparse(metadata) {
        return false;
    }
    metadata.is_dir()
}

#[cfg(unix)]
fn regular(path: &Path) -> Result<File> {
    ensure!(
        path.symlink_metadata()
            .with_context(|| format!("inspecting {}", path.display()))?
            .is_file(),
        "expected a regular file at {}",
        path.display()
    );
    Ok(File::open(path)?)
}

/// Hash the same stream that reaches the destination, not a prior read of a
/// pathname that could change between verification and use.
fn transfer(mut source: impl Read, mut destination: impl Write) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buffer[..n]);
        destination.write_all(&buffer[..n])?;
    }
}

pub(crate) fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Persist the entries of a directory, not only the files they name.
#[cfg(unix)]
pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing directory {}", path.display()))
}

/// Windows cannot flush a directory. NTFS journals name changes, so a crash
/// does not tear them, but it can lose the newest ones. File bytes are flushed
/// before publication, and readers verify digests.
#[cfg(windows)]
pub(crate) fn sync_dir(_: &Path) -> Result<()> {
    Ok(())
}

/// The caller syncs the directory once it has published everything.
fn publish(file: NamedTempFile, path: &Path, expected: &str) -> Result<()> {
    file.as_file().sync_all()?;
    publish_staged(file.into_temp_path(), path, expected)
}

fn publish_staged(file: tempfile::TempPath, path: &Path, expected: &str) -> Result<()> {
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
            let actual = transfer(regular(path)?, io::sink())?;
            ensure!(actual == expected, "corrupt existing object {expected}");
            Ok(())
        }
        Err(e) => Err(e.error.into()),
    }
}

/// Rename a complete staging directory to the new path `output`.
fn publish_dir(staging: TempDir, output: &Path) -> Result<()> {
    // A plain rename would replace an existing empty directory.
    #[cfg(unix)]
    let renamed = renameat_with(CWD, staging.path(), CWD, output, RenameFlags::NOREPLACE);
    #[cfg(windows)]
    let renamed = windows::rename_noreplace(staging.path(), output);
    renamed.with_context(|| format!("creating {}", output.display()))?;
    // Renamed away, so there is nothing left to clean up.
    let _ = staging.keep();
    Ok(())
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn directory(&self, name: &str) -> Result<PathBuf> {
        let dir = self.root.join(name);
        #[cfg(windows)]
        windows::check_path(&dir)?;
        fs::create_dir_all(&dir)?;
        ensure!(
            real_dir(&dir.symlink_metadata()?),
            "invalid store directory"
        );
        sync_dir(&self.root)?;
        sync_dir(parent_of(&self.root))?;
        Ok(dir)
    }

    fn object(&self, digest: &str) -> PathBuf {
        self.root.join("objects").join(digest)
    }

    fn copy_object(&self, digest: &str, destination: impl Write) -> Result<()> {
        let actual = transfer(regular(&self.object(digest))?, destination)?;
        ensure!(actual == digest, "artifact digest mismatch");
        Ok(())
    }

    /// Store one file, or with `names` a directory holding exactly those
    /// regular files. Returns the artifact digest and the member digests,
    /// which are empty for a single file.
    pub(crate) fn save_outputs(
        &self,
        path: &Path,
        names: &[String],
        expected: Option<&str>,
    ) -> Result<(String, BTreeMap<String, String>)> {
        validate_outputs(names)?;
        let objects = self.directory("objects")?;
        let mut outputs = BTreeMap::new();
        let mut staged = Vec::new();
        let mut stage = |source: &Path| -> Result<String> {
            let mut file = NamedTempFile::new_in(&objects)?;
            let hash = transfer(regular(source)?, &mut file)?;
            file.as_file().sync_all()?;
            staged.push((hash.clone(), file.into_temp_path()));
            Ok(hash)
        };
        let digest = if names.is_empty() {
            stage(path)?
        } else {
            ensure!(
                real_dir(
                    &path
                        .symlink_metadata()
                        .with_context(|| format!("inspecting {}", path.display()))?
                ),
                "expected an output directory at {}",
                path.display()
            );
            for entry in fs::read_dir(path)? {
                let found = entry?.file_name();
                ensure!(
                    found
                        .to_str()
                        .is_some_and(|found| names.iter().any(|name| name == found)),
                    "undeclared output {found:?}"
                );
            }
            for name in names {
                outputs.insert(name.clone(), stage(&path.join(name))?);
            }
            identity(&outputs)?
        };
        if let Some(expected) = expected {
            ensure!(
                digest == expected,
                "output digest mismatch: expected {expected}, got {digest}"
            );
        }
        for (hash, file) in staged {
            publish_staged(file, &objects.join(&hash), &hash)?;
        }
        sync_dir(&objects)?;
        Ok((digest, outputs))
    }

    /// Key consumers by the exact dependencies they used. An explicit base
    /// can supply different bytes or an import for the same input key.
    pub(crate) fn remember(&self, artifact: &Artifact) -> Result<()> {
        let dir = self.directory("local")?;
        let mut file = NamedTempFile::new_in(&dir)?;
        file.write_all(&serde_json::to_vec(artifact)?)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(identity((&artifact.key, &artifact.dependencies))?))?;
        sync_dir(&dir)
    }

    pub(crate) fn local_artifact(
        &self,
        key: &str,
        dependencies: &BTreeMap<&String, &String>,
    ) -> Result<Option<Artifact>> {
        let dir = self.root.join("local");
        #[cfg(windows)]
        windows::check_path(&dir)?;
        match dir.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            metadata => ensure!(real_dir(&metadata?), "unsafe local history directory"),
        }
        let path = dir.join(identity((key, dependencies))?);
        if let Err(e) = path.symlink_metadata() {
            if e.kind() == ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(e.into());
        }
        let artifact: Artifact = serde_json::from_reader(io::BufReader::new(regular(&path)?))?;
        ensure!(
            !artifact.imported && artifact.key == key,
            "invalid local record"
        );
        Ok(Some(artifact))
    }

    pub(crate) fn save_manifest(&self, manifest: &Manifest) -> Result<String> {
        self.write_manifest("manifests", manifest)
    }

    pub(crate) fn save_checkpoint(&self, manifest: &Manifest) -> Result<String> {
        self.write_manifest("checkpoints", manifest)
    }

    fn write_manifest(&self, kind: &str, manifest: &Manifest) -> Result<String> {
        let dir = self.directory(kind)?;
        let bytes = serde_json::to_vec(manifest)?;
        let pin = digest(&bytes);
        let mut file = NamedTempFile::new_in(&dir)?;
        file.write_all(&bytes)?;
        publish(file, &dir.join(format!("{pin}.json")), &pin)?;
        sync_dir(&dir)?;
        Ok(pin)
    }

    /// `pin` must be an independently trusted digest of the exact manifest.
    pub fn manifest(&self, project: &str, pin: &str) -> Result<Manifest> {
        self.read_manifest("manifests", project, pin)
    }

    pub(crate) fn checkpoint(&self, project: &str, pin: &str) -> Result<Manifest> {
        self.read_manifest("checkpoints", project, pin)
    }

    /// A caller-trusted pin of either a manifest or a checkpoint. Only an absent
    /// manifest falls back, so a damaged one is never replaced by a checkpoint.
    pub(crate) fn manifest_or_checkpoint(&self, project: &str, pin: &str) -> Result<Manifest> {
        check_digest(pin)?;
        match self
            .root
            .join("manifests")
            .join(format!("{pin}.json"))
            .symlink_metadata()
        {
            Err(e) if e.kind() == ErrorKind::NotFound => self.checkpoint(project, pin),
            _ => self.manifest(project, pin),
        }
    }

    fn read_manifest(&self, kind: &str, project: &str, pin: &str) -> Result<Manifest> {
        check_digest(pin)?;
        let path = self.root.join(kind).join(format!("{pin}.json"));
        let mut bytes = Vec::new();
        regular(&path)
            .with_context(|| format!("opening manifest {pin}"))?
            .read_to_end(&mut bytes)?;
        ensure!(digest(&bytes) == pin, "manifest digest mismatch");
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        manifest.validate(project)?;
        Ok(manifest)
    }

    /// Missing bytes are `false`; present bytes that do not verify are errors.
    pub(crate) fn available(&self, artifact: &Artifact) -> Result<bool> {
        let present = |digest: &str| -> Result<bool> {
            if let Err(e) = self.object(digest).symlink_metadata() {
                if e.kind() == ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(e.into());
            }
            self.copy_object(digest, io::sink())?;
            Ok(true)
        };
        if artifact.outputs.is_empty() {
            return present(&artifact.digest);
        }
        for member in artifact.outputs.values() {
            if !present(member)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Create `output` as a new file or group directory. It appears complete
    /// and verified, or not at all, and never replaces an existing path.
    pub(crate) fn extract(&self, artifact: &Artifact, output: &Path) -> Result<()> {
        #[cfg(windows)]
        windows::check_path(output)?;
        let parent = parent_of(output);
        let creating = || format!("creating {}", output.display());
        if artifact.outputs.is_empty() {
            let mut file = NamedTempFile::new_in(parent)?;
            self.copy_object(&artifact.digest, &mut file)?;
            file.as_file().sync_all()?;
            file.persist_noclobber(output).with_context(creating)?;
            sync_dir(parent)
        } else {
            self.extract_files(&artifact.outputs, output)
        }
    }

    /// Names have already passed `validate_outputs`. Verify each stream as
    /// it is written, then make all files visible with one no-replace rename.
    fn extract_files<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a String, &'a String)>,
        output: &Path,
    ) -> Result<()> {
        let parent = parent_of(output);
        let staging = tempfile::tempdir_in(parent)?;
        for (name, member) in files {
            let mut file = File::create_new(staging.path().join(name))?;
            self.copy_object(member, &mut file)?;
            file.sync_all()?;
        }
        sync_dir(staging.path())?;
        publish_dir(staging, output)?;
        sync_dir(parent)
    }

    /// Verify and extract bytes to a **new** file, or a new directory for a
    /// group. No checkout, producer, signer or release authorization is
    /// involved.
    pub fn recover(
        &self,
        project: &str,
        pin: &str,
        product: &str,
        output: impl AsRef<Path>,
    ) -> Result<Artifact> {
        let mut manifest = self.manifest(project, pin)?;
        let artifact = manifest
            .artifacts
            .remove(product)
            .with_context(|| format!("manifest has no product {product}"))?;
        self.extract(&artifact, output.as_ref())?;
        Ok(artifact)
    }

    /// Recover several products into one **new** directory, each as a file or
    /// group directory under its product name. The directory appears with all
    /// of them verified, or not at all.
    pub fn recover_many(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        output: impl AsRef<Path>,
    ) -> Result<BTreeMap<String, Artifact>> {
        ensure!(!products.is_empty(), "select at least one product");
        let mut manifest = self.manifest(project, pin)?;
        let mut artifacts = BTreeMap::new();
        for name in products {
            // Identifiers are lowercase flat names, so they cannot escape the
            // directory or collide with each other on any filesystem.
            ensure!(crate::identifier(name), "invalid product name {name:?}");
            ensure!(!artifacts.contains_key(name), "duplicate product {name}");
            let artifact = manifest
                .artifacts
                .remove(name)
                .with_context(|| format!("manifest has no product {name}"))?;
            artifacts.insert(name.clone(), artifact);
        }
        let output = output.as_ref();
        #[cfg(windows)]
        windows::check_path(output)?;
        let parent = parent_of(output);
        let staging = tempfile::tempdir_in(parent)?;
        for (name, artifact) in &artifacts {
            self.extract(artifact, &staging.path().join(name))?;
        }
        publish_dir(staging, output)?;
        sync_dir(parent)?;
        Ok(artifacts)
    }
}
