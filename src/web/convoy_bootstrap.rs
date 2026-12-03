use std::io::{Cursor, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use zip::{write::SimpleFileOptions, ZipWriter};

use crate::{db::mods::InstalledFile, dirs::QumaDirs, spt::layered::LayeredFiles};

pub const CONVOY_BOOTSTRAP_FILES: [&str; 2] = [
    "BepInEx/plugins/Convoy/Convoy.dll",
    "BepInEx/plugins/Convoy/System.IO.Hashing.dll",
];

/// Build only the exact tracked Convoy payload, never a partial archive.
pub(crate) fn build_convoy_bootstrap(dirs: &QumaDirs, files: &[InstalledFile]) -> Result<Vec<u8>> {
    for path in CONVOY_BOOTSTRAP_FILES {
        if !files.iter().any(|file| file.file_path == path) {
            bail!("required Convoy bootstrap file is not tracked: {path}");
        }
    }
    let layers = LayeredFiles::open(dirs)?;
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for path in CONVOY_BOOTSTRAP_FILES {
        let (_, mut file) = layers
            .read_exact_source(Path::new(path), true)?
            .with_context(|| format!("required Convoy bootstrap file is missing: {path}"))?;
        if !file.metadata()?.is_file() {
            bail!("Convoy bootstrap payload is not a regular file: {path}");
        }
        zip.start_file(path, options)?;
        if std::io::copy(&mut file, &mut zip)? == 0 {
            bail!("Convoy bootstrap payload is empty: {path}");
        }
    }
    zip.flush()?;
    Ok(zip.finish()?.into_inner())
}
