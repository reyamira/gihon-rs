//! V1 wire layout: magic, one canonical selected manifest, then each distinct
//! object in ascending SHA-256 order. Frames start with a big-endian u64 byte
//! count. There are no archive paths, timestamps, platform modes or trust flags.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tempfile::NamedTempFile;

use super::{Store, check_digest, parent_of, publish_staged, regular, sync_dir, transfer};
use crate::{Manifest, digest};

const MAGIC: &[u8; 8] = b"GIHON\0\0\x01";
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

/// The pin and metadata of the selected closure, not the original build.
#[derive(Debug, Serialize)]
pub struct Transfer {
    pub digest: String,
    pub manifest: Manifest,
}

fn select(mut manifest: Manifest, products: &[String]) -> Result<Manifest> {
    ensure!(!products.is_empty(), "select at least one product");
    let mut pending: Vec<_> = products.iter().collect();
    let mut selected = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if selected.insert(name.clone()) {
            let artifact = manifest
                .artifacts
                .get(name)
                .with_context(|| format!("unknown product {name}"))?;
            pending.extend(artifact.dependencies.keys());
        }
    }
    manifest.artifacts.retain(|name, _| selected.contains(name));
    Ok(manifest)
}

pub(super) fn objects(manifest: &Manifest) -> BTreeSet<&str> {
    let mut digests = BTreeSet::new();
    for artifact in manifest.artifacts.values() {
        if artifact.outputs.is_empty() {
            digests.insert(artifact.digest.as_str());
        } else {
            digests.extend(artifact.outputs.values().map(String::as_str));
        }
    }
    digests
}

fn length(source: &mut File) -> Result<u64> {
    let mut bytes = [0; 8];
    source.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

impl Store {
    /// Export from a trusted original manifest. The bundle discloses metadata
    /// and bytes for the selected products and their dependencies only. Send
    /// the returned digest through an independent trusted channel. The original
    /// pin does not authenticate a smaller manifest on its own.
    pub fn export(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        output: &Path,
    ) -> Result<Transfer> {
        self.export_record(self.manifest(project, pin)?, products, output)
    }

    /// Move only completed work to another runner. The subset pin does not
    /// prove the entire execution plan completed.
    pub fn export_checkpoint(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        output: &Path,
    ) -> Result<Transfer> {
        self.export_record(self.checkpoint(project, pin)?, products, output)
    }

    fn export_record(
        &self,
        record: Manifest,
        products: &[String],
        output: &Path,
    ) -> Result<Transfer> {
        let manifest = select(record, products)?;
        let bytes = serde_json::to_vec(&manifest)?;
        ensure!(
            bytes.len() as u64 <= MAX_MANIFEST,
            "bundle manifest too large"
        );
        #[cfg(windows)]
        super::check_path(output)?;
        let parent = parent_of(output);
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(MAGIC)?;
        file.write_all(&(bytes.len() as u64).to_be_bytes())?;
        file.write_all(&bytes)?;
        for hash in objects(&manifest) {
            let source = regular(&self.object(hash))?;
            file.write_all(&source.metadata()?.len().to_be_bytes())?;
            ensure!(
                transfer(source, &mut file)? == hash,
                "corrupt source object {hash}"
            );
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(output)?;
        sync_dir(parent)?;
        Ok(Transfer {
            digest: digest(&bytes),
            manifest,
        })
    }

    /// Verify against the independently trusted **export** digest. Publish the
    /// manifest last, after every object has passed verification. No checkout,
    /// producer or network access is required. Repeated receipt is idempotent.
    pub fn receive(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        input: &Path,
    ) -> Result<Transfer> {
        self.receive_checked(project, pin, products, input, false, |_| Ok(()))
    }

    /// Receive into the checkpoint namespace for strict `--resume` validation.
    pub fn receive_checkpoint(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        input: &Path,
    ) -> Result<Transfer> {
        self.receive_checked(project, pin, products, input, true, |_| Ok(()))
    }

    pub(crate) fn receive_checked(
        &self,
        project: &str,
        pin: &str,
        products: &[String],
        input: &Path,
        checkpoint: bool,
        check: impl FnOnce(&Manifest) -> Result<()>,
    ) -> Result<Transfer> {
        check_digest(pin)?;
        let mut source = regular(input)?;
        let mut magic = [0; 8];
        source.read_exact(&mut magic)?;
        ensure!(&magic == MAGIC, "unsupported bundle format");
        let size = length(&mut source)?;
        ensure!(size <= MAX_MANIFEST, "bundle manifest too large");
        let mut bytes = Vec::new();
        Read::by_ref(&mut source)
            .take(size)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == size && digest(&bytes) == pin,
            "bundle manifest digest mismatch"
        );
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        manifest.validate(project)?;
        let manifest = select(manifest, products)?;
        ensure!(
            serde_json::to_vec(&manifest)? == bytes,
            "unexpected products or noncanonical manifest"
        );
        check(&manifest)?;

        // No untrusted file names enter the store. Close staged files as we go
        // so the number of members is not limited by open file descriptors.
        let _guard = self.writer_guard()?;
        let dir = self.directory("objects")?;
        let mut staged = Vec::new();
        for hash in objects(&manifest) {
            let size = length(&mut source)?;
            let mut frame = Read::by_ref(&mut source).take(size);
            let mut file = NamedTempFile::new_in(&dir)?;
            let actual = transfer(&mut frame, &mut file)?;
            ensure!(
                frame.limit() == 0 && actual == hash,
                "invalid bundle object {hash}"
            );
            file.as_file().sync_all()?;
            staged.push((hash, file.into_temp_path()));
        }
        ensure!(source.read(&mut [0])? == 0, "trailing bundle data");
        for (hash, file) in staged {
            publish_staged(file, &self.object(hash), hash)?;
        }
        sync_dir(&dir)?;
        let digest = if checkpoint {
            self.save_checkpoint(&manifest)?
        } else {
            self.save_manifest(&manifest)?
        };
        Ok(Transfer { digest, manifest })
    }
}
