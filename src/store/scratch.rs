//! Dependency copies are private to one producer. They need verification and
//! independent writable inodes, not the durable publication used by recover.

use std::fs::{self, File};
use std::io;
use std::path::Path;

use anyhow::{Result, ensure};

use super::{Artifact, Store, regular, transfer};

impl Store {
    pub(crate) fn materialize(&self, artifact: &Artifact, output: &Path) -> Result<()> {
        if artifact.outputs.is_empty() {
            return self.scratch_file(&artifact.digest, output);
        }
        fs::create_dir(output)?;
        for (name, digest) in &artifact.outputs {
            self.scratch_file(digest, &output.join(name))?;
        }
        Ok(())
    }

    fn scratch_file(&self, digest: &str, path: &Path) -> Result<()> {
        let source = regular(&self.object(digest))?;
        let destination = File::create_new(path)?;
        let actual = if clone_file(&destination, &source)? {
            // Verify the snapshot, not the source before or after cloning.
            transfer(destination, io::sink())?
        } else {
            transfer(source, destination)?
        };
        ensure!(actual == digest, "artifact digest mismatch");
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn clone_file(destination: &File, source: &File) -> io::Result<bool> {
    use rustix::io::Errno;
    match rustix::fs::ioctl_ficlone(destination, source) {
        Ok(()) => Ok(true),
        Err(Errno::XDEV | Errno::OPNOTSUPP | Errno::NOTTY | Errno::INVAL | Errno::NOSYS) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn clone_file(_: &File, _: &File) -> io::Result<bool> {
    Ok(false)
}
