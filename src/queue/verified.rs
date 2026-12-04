//! Verified private archive ownership and persisted completion evidence.
use super::review::ReviewItem;
use crate::{
    db::Database,
    dirs::QumaDirs,
    spt::{mods::ExtractedFile, scoped::ScopedDir},
};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

pub(super) struct VerifiedArchive {
    _private: tempfile::TempDir,
    pub path: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Evidence {
    files: Vec<ExtractedFile>,
    obsolete: Vec<String>,
    #[serde(default)]
    pub installed_id: Option<i64>,
}

impl VerifiedArchive {
    pub fn capture(dirs: &QumaDirs, item: &ReviewItem) -> Result<Self> {
        let artifact = item
            .artifact
            .as_ref()
            .context("missing artifact identity")?;
        let mut source = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&artifact.path)?;
        if !source.metadata()?.is_file() {
            bail!("artifact is not a regular file");
        }
        let private = tempfile::Builder::new()
            .prefix(".quma-reviewed-")
            .tempdir_in(&dirs.root)?;
        let extension = std::path::Path::new(&artifact.path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("archive");
        let path = private.path().join(format!("archive.{extension}"));
        let mut target = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut buffer = [0u8; 65536];
        loop {
            let n = source.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if i64::try_from(size)
                .ok()
                .is_none_or(|size| size > artifact.size)
            {
                bail!("artifact length changed");
            }
            hash.update(&buffer[..n]);
            target.write_all(&buffer[..n])?;
        }
        if i64::try_from(size).ok() != Some(artifact.size)
            || format!("{:x}", hash.finalize()) != artifact.sha256
        {
            bail!("artifact SHA256 or length changed");
        }
        target.sync_all()?;
        Ok(Self {
            _private: private,
            path,
        })
    }

    pub fn evidence(&self, dirs: &QumaDirs, db: &Database, item: &ReviewItem) -> Result<Evidence> {
        let extraction = tempfile::Builder::new()
            .prefix(".quma-review-manifest-")
            .tempdir_in(&dirs.root)?;
        let files = crate::spt::mods::extract_mod_for_layout(
            &self.path,
            extraction.path(),
            crate::spt::layout::detect_layout(&dirs.spt_server)?,
        )?;
        if files.is_empty() {
            bail!("archive contains no installable files");
        }
        let old = if let Some(installed) = &item.installed {
            if item.item_type == "addon" {
                db.get_files_for_addon(installed.local_id)?
            } else {
                db.get_files_for_mod(installed.local_id)?
            }
        } else {
            Vec::new()
        };
        let paths: std::collections::BTreeSet<_> =
            files.iter().map(|file| file.path.as_str()).collect();
        let obsolete = old
            .into_iter()
            .filter(|f| !paths.contains(f.file_path.as_str()))
            .map(|f| f.file_path)
            .collect();
        Ok(Evidence {
            files,
            obsolete,
            installed_id: None,
        })
    }
}

impl Evidence {
    pub fn prove(&self, db: &Database, dirs: &QumaDirs, item: &ReviewItem) -> Result<()> {
        let (id, version_id, version, disabled, source, source_url) = if item.item_type == "addon" {
            let addon = db
                .get_addon_by_forge_id(item.forge_addon_id.context("missing addon identity")?)?
                .context("installed addon missing")?;
            let expected_parent = item
                .related_installed
                .values()
                .flatten()
                .find(|parent| {
                    Some(parent.local_id) == item.installed.as_ref().and_then(|i| i.parent_mod_id)
                })
                .or_else(|| item.related_installed.values().flatten().next())
                .context("addon parent identity missing")?;
            if addon.parent_mod_id != expected_parent.local_id {
                bail!("addon parent changed");
            }
            (
                addon.id,
                Some(addon.forge_version_id),
                addon.version,
                addon.disabled,
                "forge".to_owned(),
                None,
            )
        } else {
            let parent = if let Some(forge) = item.forge_mod_id { db.get_mod_by_forge_id(forge)? }
                else { db.get_mod(self.installed_id.context("non-Forge installation identity was not recorded; manual reconciliation required")?)? }
                .context("installed subject missing")?;
            if parent.forge_mod_id != item.forge_mod_id {
                bail!("installed Forge identity changed");
            }
            (
                parent.id,
                parent.forge_version_id,
                parent.version,
                parent.disabled,
                parent.source,
                parent.source_url,
            )
        };
        let expected_url = item
            .installed
            .as_ref()
            .map_or(&item.source_url, |old| &old.source_url);
        if source != item.source
            || (item.item_type == "mod" && &source_url != expected_url)
            || version_id != item.target_version_id
            || version != item.target_version.as_deref().unwrap_or("unknown")
        {
            bail!("installed target mismatch");
        }
        if let Some(old) = &item.installed {
            if id != old.local_id || disabled != old.disabled {
                bail!("installed local identity changed");
            }
        } else if disabled {
            bail!("installed subject disabled unexpectedly");
        }
        if self.files.is_empty() {
            bail!("empty file evidence cannot prove completion");
        }
        let root = if disabled {
            dirs.disabled_dir()
        } else {
            dirs.mod_overlay()
        };
        let scope = ScopedDir::open(&root)?;
        let records = if item.item_type == "addon" {
            db.get_files_for_addon(id)?
        } else {
            db.get_files_for_mod(id)?
        };
        let recorded: std::collections::HashMap<_, _> = records
            .iter()
            .map(|record| (record.file_path.as_str(), record))
            .collect();
        if records.len() != self.files.len() || recorded.len() != self.files.len() {
            bail!("installed file manifest differs from intention");
        }
        for file in &self.files {
            if !recorded.get(file.path.as_str()).is_some_and(|record| {
                record.file_hash.as_ref() == Some(&file.hash)
                    && record.file_size == i64::try_from(file.size).ok()
            }) {
                bail!("installed file record differs from intention");
            }
            let opened = scope.read_file(std::path::Path::new(&file.path))?;
            if opened.metadata()?.len() != file.size
                || crate::spt::mods::compute_reader_hash(opened)? != file.hash
            {
                bail!("installed file bytes do not match frozen intention");
            }
        }
        for path in &self.obsolete {
            if scope.entry_type(std::path::Path::new(path))?.is_some() {
                bail!("obsolete installed file still present");
            }
        }
        Ok(())
    }
}
