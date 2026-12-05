// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

use crate::geometry::invalid;
use crate::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Temp file in the destination directory so publication is atomic.
pub(crate) struct StagedOutput {
    pub target: PathBuf,
    temporary: PathBuf,
}

impl StagedOutput {
    /// Canonical path for a new output. Publication also checks for races.
    pub fn new_target(out: &Path) -> Result<PathBuf> {
        let name = out
            .file_name()
            .ok_or_else(|| invalid("output needs a file name"))?;
        let parent = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let target = fs::canonicalize(parent)?.join(name);
        match fs::symlink_metadata(&target) {
            Ok(_) => Err(Error::Input {
                code: "OUTPUT_EXISTS",
                message: target.display().to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(target),
            Err(e) => Err(e.into()),
        }
    }

    pub fn stage(target: PathBuf) -> Result<(Self, File)> {
        let parent = target.parent().expect("canonical destination parent");
        for _ in 0..16 {
            let temporary = parent.join(format!(
                ".rustroad-{}-{}.tmp",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed),
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => return Ok((Self { target, temporary }, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(invalid("could not create a temporary output"))
    }

    pub fn replace(&self) -> Result<()> {
        fs::rename(&self.temporary, &self.target)?;
        Self::sync_parent(&self.target)
    }

    pub fn publish(&self) -> Result<()> {
        fs::hard_link(&self.temporary, &self.target)?;
        Ok(())
    }

    pub fn unpublish(&self) -> Result<()> {
        // A competing edit may have removed or replaced the published name.
        // Leave any such replacement alone.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source = fs::metadata(&self.temporary)?;
            let target = match fs::symlink_metadata(&self.target) {
                Ok(target) => target,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            if (source.dev(), source.ino()) != (target.dev(), target.ino()) {
                return Ok(());
            }
        }
        fs::remove_file(&self.target)?;
        Self::sync_parent(&self.target)
    }

    pub fn sync_parent(path: &Path) -> Result<()> {
        File::open(path.parent().expect("canonical destination parent"))?.sync_all()?;
        Ok(())
    }
}

impl Drop for StagedOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}
