use super::*;
use anyhow::{bail, Context, Result};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

fn safe_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("unsafe private path: {}", path.display());
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(meta) if !meta.file_type().is_file() => {
            bail!("private witness is not a regular file: {}", path.display())
        }
        Ok(_) => Ok(Some(sha256(path)?)),
    }
}

fn reject_loadable_files(root: &Path) -> Result<()> {
    for parent in ["BepInEx/plugins", "BepInEx/patchers"] {
        let dir = root.join(parent);
        reject_symlink_chain(root, Path::new(parent))?;
        if !dir.try_exists()? {
            continue;
        }
        let mut pending = vec![dir];
        while let Some(path) = pending.pop() {
            for item in fs::read_dir(path)? {
                let item = item?;
                ensure!(
                    item.file_type()?.is_dir(),
                    "unexpected loadable content: {}",
                    item.path().strip_prefix(root)?.display()
                );
                pending.push(item.path());
            }
        }
    }
    Ok(())
}

fn check_shadow(root: &Path, path: &Path) -> Result<()> {
    reject_opaque_ancestors(root, path)?;
    reject_symlink_chain(root, path)?;
    let target = root.join(path);
    let name = path
        .file_name()
        .context("missing member name")?
        .to_str()
        .context("non-UTF8 member")?;
    ensure!(
        !target.try_exists()? && !target.with_file_name(format!(".wh.{name}")).try_exists()?,
        "private upper shadows managed payload: {}",
        path.display()
    );
    Ok(())
}

/// Apply native client setup changes to an unmounted B1 private upper.
/// The clean base remains untouched; the DLSS stub is created only when the
/// base DLL exists, and Game.ini is copied up before its affinity setting is patched.
pub(crate) fn apply_client_setup(
    dirs: &QumaDirs,
    base: &Path,
    view: &mut View,
    physical_cores_only: bool,
) -> Result<()> {
    let root = upper(dirs, view.index);
    fs::create_dir_all(&root)?;

    let dll = Path::new("EscapeFromTarkov_Data/Plugins/x86_64/DLSSImporter.dll");
    safe_relative(dll)?;
    reject_symlink_chain(&root, dll)?;
    reject_symlink_chain(base, dll)?;
    let private_dll = root.join(dll);
    if !private_dll.try_exists()? && hash_file(&base.join(dll))?.is_some() {
        patch(dirs, view, dll, b"")?;
    }

    let ini = Path::new("SPT/user/sptSettings/Game.ini");
    safe_relative(ini)?;
    reject_symlink_chain(&root, ini)?;
    reject_symlink_chain(base, ini)?;
    let private_ini = root.join(ini);
    let source = if private_ini.try_exists()? {
        private_ini
    } else {
        base.join(ini)
    };
    if !source.try_exists()? {
        return Ok(());
    }
    let mut settings: serde_json::Value =
        serde_json::from_reader(std::io::BufReader::new(super::payload(&source)?))
            .context("failed to parse Game.ini as JSON")?;
    ensure!(settings.is_object(), "Game.ini must contain a JSON object");
    if settings["SetAffinityToLogicalCores"].as_bool() == Some(physical_cores_only) {
        return Ok(());
    }
    settings["SetAffinityToLogicalCores"] = serde_json::Value::Bool(physical_cores_only);
    let updated = serde_json::to_vec_pretty(&settings)?;
    patch(dirs, view, ini, &updated)
}

/// Capture lower facts for every managed path before private content is changed.
pub(crate) fn preflight(
    dirs: &QumaDirs,
    base: &Path,
    view: &View,
    generation: &Generation,
) -> Result<BTreeMap<PathBuf, Option<String>>> {
    let upper = upper(dirs, view.index);
    reject_loadable_files(&upper)?;
    reject_loadable_files(base)?;
    let mut witnesses = view.baseline.clone();
    for (path, expected) in &view.baseline {
        safe_relative(path)?;
        check_shadow(&upper, path)?;
        reject_symlink_chain(base, path)?;
        ensure!(
            &hash_file(&base.join(path))? == expected,
            "clean game baseline changed at {}",
            path.display()
        );
    }
    for entry in &generation.files {
        safe_relative(&entry.path)?;
        check_shadow(&upper, &entry.path)?;
        reject_symlink_chain(base, &entry.path)?;
        let base_fact = hash_file(&base.join(&entry.path))?;
        ensure!(
            base_fact.is_none() || entry.role == "managed",
            "unexpected fallback at {}",
            entry.path.display()
        );
        ensure!(
            sha256(&tree(dirs, &generation.id).join(&entry.path))? == entry.sha256,
            "generation differs at {}",
            entry.path.display()
        );
        witnesses.insert(entry.path.clone(), base_fact);
    }
    for entry in &generation.defaults {
        safe_relative(&entry.path)?;
        reject_symlink_chain(&upper, &entry.path)?;
        reject_symlink_chain(base, &entry.path)?;
        hash_file(&upper.join(&entry.path))?;
        hash_file(&base.join(&entry.path))?;
    }
    Ok(witnesses)
}

/// Create writable configuration parents and seed only absent defaults.
pub(crate) fn prepare(
    dirs: &QumaDirs,
    _base: &Path,
    view: &mut View,
    generation: &Generation,
) -> Result<()> {
    let root = upper(dirs, view.index);
    let baseline = preflight(dirs, _base, view, generation)?;
    for path in [
        PathBuf::from("BepInEx/config"),
        Path::new(&generation.layout).join("user"),
    ] {
        relative(&path)?;
        reject_symlink_chain(&root, &path)?;
        ensure_parent(&root.join(path))?;
    }
    for entry in &generation.defaults {
        safe_relative(&entry.path)?;
        let source = source_path(dirs, entry)?;
        if sha256(&source)? != entry.sha256 {
            bail!("default source changed: {}", entry.path.display());
        }
        let destination = root.join(&entry.path);
        let Some(parent) = destination.parent() else {
            bail!("default has no parent")
        };
        fs::create_dir_all(parent)?;
        match fs::symlink_metadata(&destination) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if hash_file(&_base.join(&entry.path))?.is_some() {
            continue;
        }
        copy_new_synced(&source, &destination, &entry.sha256)?;
    }
    view.baseline = baseline;
    Ok(())
}

/// Verify the effective merged payload and reject private shadows or opacity above it.
pub(crate) fn verify(
    dirs: &QumaDirs,
    base: &Path,
    view: &View,
    generation: &Generation,
) -> Result<()> {
    let upper_root = upper(dirs, view.index);
    let tree_root = tree(dirs, &generation.id);
    for entry in &generation.files {
        safe_relative(&entry.path)?;
        if entry.role == "default" {
            continue;
        }
        let upper_path = upper_root.join(&entry.path);
        if fs::symlink_metadata(&upper_path).is_ok() {
            bail!(
                "private upper shadows published path: {}",
                entry.path.display()
            );
        }
        let path = tree_root.join(&entry.path);
        if hash_file(&path)?.as_deref() != Some(entry.sha256.as_str()) {
            bail!("generation payload differs: {}", entry.path.display());
        }
        check_shadow(&upper_root, &entry.path)?;
        let merged = dirs.headless_runtime(view.index).join(&entry.path);
        ensure!(
            hash_file(&merged)?.as_ref() == Some(&entry.sha256),
            "merged payload differs at {}",
            entry.path.display()
        );
    }
    for (path, expected) in &view.baseline {
        check_shadow(&upper_root, path)?;
        let actual = hash_file(&base.join(path))?;
        if generation
            .files
            .binary_search_by(|e| e.path.cmp(path))
            .is_err()
        {
            ensure!(
                &hash_file(&dirs.headless_runtime(view.index).join(path))? == expected,
                "retired path remains visible: {}",
                path.display()
            );
        }
        if &actual != expected {
            bail!("clean game baseline changed at {}", path.display());
        }
    }
    Ok(())
}

fn reject_opaque_ancestors(root: &Path, relative: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    let parts: Vec<_> = relative.components().collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        current.push(part.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => bail!("symlink in private ancestor"),
            Ok(meta) if !meta.is_dir() => bail!("private ancestor is not a directory"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
            _ => {}
        }
        if opaque(&current)? {
            bail!(
                "opaque private directory obscures managed content: {}",
                current.display()
            );
        }
        if let Some(name) = part.as_os_str().to_str() {
            let marker = current.parent().unwrap_or(root).join(format!(".wh.{name}"));
            if marker.exists() {
                bail!("whiteout obscures managed content: {}", relative.display());
            }
        }
    }
    Ok(())
}

fn opaque(path: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    for name in ["user.fuseoverlayfs.opaque", "trusted.overlay.opaque"] {
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let name = std::ffi::CString::new(name)?;
        let mut value = [0u8; 8];
        let size = unsafe {
            libc::getxattr(
                cpath.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if size >= 0 && value.first() == Some(&b'y') {
            return Ok(true);
        }
        if size < 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(
                error.raw_os_error(),
                Some(libc::ENODATA) | Some(libc::ENOTSUP)
            ) {
                return Err(error.into());
            }
        }
    }
    Ok(path.join(".wh..wh..opq").exists())
}

/// Apply a private atomic patch, recording enough intent to refuse a changed target.
pub(crate) fn patch(dirs: &QumaDirs, view: &mut View, relative: &Path, bytes: &[u8]) -> Result<()> {
    safe_relative(relative)?;
    let target = upper(dirs, view.index).join(relative);
    let parent = target.parent().context("patch target has no parent")?;
    fs::create_dir_all(parent)?;
    reject_symlink_chain(&upper(dirs, view.index), relative)?;
    let before = file_state(&target)?;
    let digest = digest(bytes);
    let nonce = token();
    let stage = parent.join(format!(".quma-patch-{nonce}"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stage)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    sync_dir(parent)?;
    let state = serde_json::json!({"nonce":nonce,"path":relative,"before":before,"after":digest,"stage":stage.file_name().unwrap_or_default()});
    view.private["patch_intent"] = state;
    // Persist intent before replacing the named object.
    save_view(dirs, view)?;
    if file_state(&target)? != before {
        bail!(
            "private patch target changed before atomic replacement: {}",
            relative.display()
        );
    }
    if before.is_null() {
        rename_noreplace(&stage, &target)?;
    } else {
        rename_exchange(&stage, &target)?;
        sync_dir(parent)?;
        if file_state(&stage)? != before {
            bail!("displaced private patch object differs from recorded original");
        }
    }
    sync_dir(parent)?;
    if sha256(&target)? != digest {
        bail!("installed private patch failed verification");
    }
    view.private["patch_intent"]["phase"] = serde_json::Value::String("verified".into());
    save_view(dirs, view)?;
    if !before.is_null() {
        fs::remove_file(&stage)?;
        sync_dir(parent)?;
    }
    view.private["patch_intent"] = serde_json::Value::Null;
    save_view(dirs, view)
}

fn file_state(path: &Path) -> Result<serde_json::Value> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Value::Null),
        Err(error) => Err(error.into()),
        Ok(meta) if !meta.file_type().is_file() || meta.nlink() != 1 => {
            bail!("patch target must be a single-link regular file")
        }
        Ok(meta) => Ok(
            serde_json::json!({"dev":meta.dev(),"ino":meta.ino(),"size":meta.len(),"sha256":sha256(path)?}),
        ),
    }
}

fn copy_new_synced(source: &Path, destination: &Path, expected: &str) -> Result<()> {
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    if sha256(destination)? != expected {
        bail!("seed bytes changed while copying");
    }
    sync_dir(destination.parent().context("seed has no parent")?)
}

fn reject_symlink_chain(root: &Path, relative: &Path) -> Result<()> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component.as_os_str());
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => bail!("symlink in private patch path"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
            _ => {}
        }
    }
    Ok(())
}

fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn rename_exchange(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn merged_verification_reads_effective_view_and_rejects_retired_shadows() {
        let tmp = tempdir().unwrap();
        let d = QumaDirs::from_root(tmp.path().to_owned());
        let mut view = View::new(1);
        let path = PathBuf::from("BepInEx/plugins/test.dll");
        let mut g = Generation {
            id: token(),
            key: token(),
            lineage: token(),
            revision: 1,
            certificate: token(),
            launch_eligible: true,
            eft_version: "1".into(),
            layout: "nested".into(),
            defaults: vec![],
            files: vec![Entry {
                source: path.clone(),
                path: path.clone(),
                layer: 1,
                size: 4,
                sha256: digest(b"good"),
                role: "plugin".into(),
            }],
        };
        for root in [
            tree(&d, &g.id),
            d.headless_runtime(1),
            upper(&d, 1),
            d.headless_base.clone(),
        ] {
            fs::create_dir_all(root.join(path.parent().unwrap())).unwrap();
        }
        fs::write(tree(&d, &g.id).join(&path), b"good").unwrap();
        view.baseline = preflight(&d, &d.headless_base, &view, &g).unwrap();
        let merged = d.headless_runtime(1).join(&path);
        fs::write(&merged, b"bad").unwrap();
        assert!(verify(&d, &d.headless_base, &view, &g).is_err());
        fs::write(&merged, b"good").unwrap();
        verify(&d, &d.headless_base, &view, &g).unwrap();
        g.files.clear();
        fs::write(upper(&d, 1).join(&path), b"copy-up").unwrap();
        assert!(preflight(&d, &d.headless_base, &view, &g).is_err());
    }

    #[test]
    fn client_setup_changes_private_upper_and_preserves_clean_base() {
        let tmp = tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        let base = tmp.path().join("base");
        let dll = Path::new("EscapeFromTarkov_Data/Plugins/x86_64/DLSSImporter.dll");
        let ini = Path::new("SPT/user/sptSettings/Game.ini");
        fs::create_dir_all(base.join(dll.parent().unwrap())).unwrap();
        fs::create_dir_all(base.join(ini.parent().unwrap())).unwrap();
        fs::write(base.join(dll), b"real gpu dll").unwrap();
        let original_ini = br#"{"SetAffinityToLogicalCores":false,"Other":7}"#;
        fs::write(base.join(ini), original_ini).unwrap();
        let mut view = View::new(1);

        apply_client_setup(&dirs, &base, &mut view, true).unwrap();

        let root = upper(&dirs, 1);
        assert_eq!(fs::read(root.join(dll)).unwrap(), b"");
        let patched: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(ini)).unwrap()).unwrap();
        assert_eq!(patched["SetAffinityToLogicalCores"], true);
        assert_eq!(patched["Other"], 7);
        assert_eq!(fs::read(base.join(dll)).unwrap(), b"real gpu dll");
        assert_eq!(fs::read(base.join(ini)).unwrap(), original_ini);
    }

    #[test]
    fn b1_private_rejects_path_traversal_without_touching_file() {
        let root = tempdir().unwrap();
        let sentinel = root.path().join("sentinel");
        fs::write(&sentinel, b"keep me").unwrap();
        assert!(safe_relative(Path::new("../sentinel")).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep me");
    }

    #[test]
    fn b1_private_patch_exchange_preserves_exact_original_until_verified() {
        let root = tempdir().unwrap();
        let old = root.path().join("old");
        let new = root.path().join("new");
        fs::write(&old, b"original settings").unwrap();
        fs::write(&new, b"complete replacement").unwrap();
        let before = file_state(&old).unwrap();
        rename_exchange(&new, &old).unwrap();
        assert_eq!(file_state(&new).unwrap(), before);
        assert_eq!(fs::read(&old).unwrap(), b"complete replacement");
    }
}
