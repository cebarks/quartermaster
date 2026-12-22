use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;

use anyhow::{bail, Result};

use crate::dirs::QumaDirs;

use super::scoped::{PublicationIdentity, ScopedDir};

#[cfg(test)]
thread_local! {
    static AFTER_METADATA_CANDIDATES: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Scoped reads from the installation's overlay view, without mounting it.
pub(crate) struct LayeredFiles {
    scopes: Vec<(usize, ScopedDir)>,
    missing_roots: Vec<std::path::PathBuf>,
    installation: std::path::PathBuf,
    namespace_roots: Vec<std::path::PathBuf>,
    runtime: super::layout::RuntimeLayout,
}

impl LayeredFiles {
    /// Readable visibility oracle retained for metadata-classification parity tests.
    #[cfg(test)]
    pub(crate) fn visible_files(&self, root: &Path) -> Result<Vec<std::path::PathBuf>> {
        let mut candidates = BTreeSet::new();
        for (_, scope) in &self.scopes {
            collect_candidates(scope, root, &mut candidates)?;
        }
        let mut files = Vec::new();
        for path in candidates {
            match self.read_exact_source(&path, true) {
                Ok(Some(_)) => files.push(path),
                Ok(None) => {}
                Err(e)
                    if e.to_string()
                        .contains("file is deleted in an installation layer") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(files)
    }

    /// Discover visible client paths without obtaining readable payload handles.
    #[cfg(target_os = "linux")]
    pub(crate) fn visible_metadata_files(
        &self,
        root: &Path,
    ) -> Result<BTreeMap<std::path::PathBuf, (usize, PublicationIdentity)>> {
        let mut candidates = BTreeSet::new();
        let mut contributed = Vec::new();
        for (_, scope) in &self.scopes {
            let mut paths = BTreeSet::new();
            collect_candidates(scope, root, &mut paths)?;
            candidates.extend(paths.iter().cloned());
            contributed.push((scope, paths));
        }
        #[cfg(test)]
        AFTER_METADATA_CANDIDATES.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let mut files = BTreeMap::new();
        for path in candidates {
            for (layer, scope) in &self.scopes {
                match scope.overlay_file_metadata(&path) {
                    Ok(Some(identity)) => {
                        files.insert(path.clone(), (*layer, identity));
                        break;
                    }
                    Ok(None) => break,
                    Err(e) if is_not_found(&e) || is_not_directory(&e) => {
                        if scope.blocks_lower_layer(&path)? {
                            break;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        for (scope, paths) in contributed {
            for path in paths {
                if !scope.entry_type(&path)?.is_some_and(|kind| kind.is_file()) {
                    bail!("published namespace changed after candidate collection");
                }
            }
        }
        Ok(files)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn visible_metadata_files(
        &self,
        _: &Path,
    ) -> Result<BTreeMap<std::path::PathBuf, (usize, PublicationIdentity)>> {
        bail!("metadata-only publication discovery requires Linux")
    }

    pub(crate) fn runtime_layout(&self) -> super::layout::RuntimeLayout {
        self.runtime
    }

    pub(crate) fn root_identities(&self) -> Result<Vec<(usize, Option<PublicationIdentity>)>> {
        let mut roots = Vec::with_capacity(self.namespace_roots.len());
        for (slot, path) in self.namespace_roots.iter().enumerate() {
            let identity =
                if let Some((_, scope)) = self.scopes.iter().find(|(layer, _)| *layer == slot) {
                    Some(scope.identity()?)
                } else {
                    anyhow::ensure!(
                        self.missing_roots.contains(path),
                        "layer root identity is unclassified"
                    );
                    None
                };
            roots.push((slot, identity));
        }
        Ok(roots)
    }

    /// Inspect only fixed publication prefixes, never sweep unrelated game trees.
    /// Root listings obtain names only; retained scoped identities fence the
    /// ambient directory names before and after. Payload opens stay confined.
    pub(crate) fn validate_publication_namespace(&self) -> Result<()> {
        fn spelling(
            names: impl IntoIterator<Item = std::ffi::OsString>,
            expected: &[&str],
        ) -> Result<()> {
            for name in names {
                if let Some(name) = name.to_str() {
                    for canonical in expected {
                        if name.eq_ignore_ascii_case(canonical) && name != *canonical {
                            bail!("aliased publication namespace");
                        }
                    }
                }
            }
            Ok(())
        }
        self.verify_identity()?;
        for root in &self.namespace_roots {
            let entries = match std::fs::read_dir(root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let names = entries
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<std::io::Result<Vec<_>>>()?;
            spelling(
                names,
                &["BepInEx", "EscapeFromTarkov_Data", "SPT", "SPT_Runtime"],
            )?;
        }
        let runtime = self.runtime.directory();
        for (_, scope) in &self.scopes {
            for (prefix, expected) in [
                ("BepInEx".to_owned(), &["plugins", "patchers", "config"][..]),
                ("EscapeFromTarkov_Data".to_owned(), &["Managed"][..]),
                (runtime.to_owned(), &["user"][..]),
                (format!("{runtime}/user"), &["mods"][..]),
            ] {
                scope.require_unaliased_directories(Path::new(&prefix))?;
                match scope.file_names(Path::new(&prefix)) {
                    Ok(names) => spelling(names, expected)?,
                    Err(e) if is_not_found(&e) => (),
                    Err(e) => return Err(e),
                }
            }
        }
        self.verify_identity()
    }

    /// Every immediate declaration candidate, including lower declarations hidden
    /// by masks. A hidden expected declaration must not become a proven empty set.
    pub(crate) fn declaration_candidates(&self) -> Result<BTreeSet<std::path::PathBuf>> {
        let root = Path::new(self.runtime.directory()).join("user/mods");
        let mut candidates = BTreeSet::new();
        for (_, scope) in &self.scopes {
            let names = match scope.file_names(&root) {
                Ok(names) => names,
                Err(e) if is_not_found(&e) => continue,
                Err(e) => return Err(e),
            };
            for name in names {
                if name.as_encoded_bytes().starts_with(b".wh.") {
                    continue;
                }
                let directory = root.join(name);
                let kind = scope
                    .entry_type(&directory)?
                    .ok_or_else(|| anyhow::anyhow!("server mod namespace changed"))?;
                if kind.is_symlink() {
                    bail!("aliased server mod directory");
                }
                if !kind.is_dir() {
                    continue;
                }
                let entries = scope.file_names(&directory)?;
                for entry in entries {
                    let name = entry
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("non-UTF8 declaration name"))?;
                    if name.eq_ignore_ascii_case("bundles.json")
                        || name.eq_ignore_ascii_case(".wh.bundles.json")
                    {
                        if name != "bundles.json" && name != ".wh.bundles.json" {
                            bail!("aliased bundle declaration");
                        }
                        candidates.insert(directory.join("bundles.json"));
                    }
                }
            }
        }
        Ok(candidates)
    }

    pub(crate) fn open(dirs: &QumaDirs) -> Result<Self> {
        let roots = if dirs.is_legacy() {
            vec![dirs.spt_server.clone()]
        } else {
            vec![
                dirs.runtime_upper(),
                dirs.mod_overlay(),
                dirs.spt_server.clone(),
            ]
        };
        let namespace_roots = roots.clone();
        let mut scopes = Vec::new();
        let mut missing_roots = Vec::new();
        for (layer, root) in roots.into_iter().enumerate() {
            match ScopedDir::open(&root) {
                Ok(scope) => scopes.push((layer, scope)),
                Err(e) if is_not_found(&e) => match std::fs::symlink_metadata(&root) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing_roots.push(root);
                    }
                    Ok(_) => bail!("installation layer root is present but cannot be opened"),
                    Err(error) => return Err(error.into()),
                },
                Err(e) => return Err(e),
            }
        }
        Ok(Self {
            scopes,
            missing_roots,
            installation: dirs.spt_server.clone(),
            namespace_roots,
            runtime: super::layout::detect_layout(&dirs.spt_server)?,
        })
    }

    /// Recheck retained directories and absent candidates without reopening
    /// source bytes or changing layer precedence.
    pub(crate) fn verify_identity(&self) -> Result<()> {
        if super::layout::detect_layout(&self.installation)? != self.runtime {
            bail!("installation runtime layout changed during observation");
        }
        for (_, scope) in &self.scopes {
            scope.verify_identity()?;
        }
        for root in &self.missing_roots {
            match std::fs::symlink_metadata(root) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => bail!("installation layer appeared during preparation"),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn read(&self, relative: &Path, client_only: bool) -> Result<File> {
        self.read_inner(relative, client_only, None)?
            .map(|(_, file)| file)
            .ok_or_else(|| anyhow::anyhow!("file does not exist in any installation layer"))
    }

    #[allow(dead_code)] // Convoy v2 mounts only in the ephemeral service for now.
    pub(crate) fn read_filtered(
        &self,
        relative: &Path,
        accept: &dyn Fn(&Path) -> bool,
    ) -> Result<File> {
        self.read_inner(relative, true, Some(accept))?
            .map(|(_, file)| file)
            .ok_or_else(|| anyhow::anyhow!("file does not exist in any installation layer"))
    }

    /// Returns the exact logical layer and file, or absence from all layers.
    pub(crate) fn read_exact_source(
        &self,
        relative: &Path,
        client_only: bool,
    ) -> Result<Option<(usize, File)>> {
        self.read_inner(relative, client_only, Some(&|opened| opened == relative))
    }

    fn read_inner(
        &self,
        relative: &Path,
        client_only: bool,
        accept: Option<&dyn Fn(&Path) -> bool>,
    ) -> Result<Option<(usize, File)>> {
        for (layer, scope) in &self.scopes {
            let result = if client_only {
                scope.read_client_overlay_file(relative)
            } else {
                scope.read_overlay_file(relative)
            };
            match result {
                Ok(Some(file)) => {
                    if let Some(accept) = accept {
                        if !accept(&scope.opened_relative_path(&file)?) {
                            bail!("opened file is outside the allowed namespace");
                        }
                    }
                    return Ok(Some((*layer, file)));
                }
                Ok(None) => bail!("file is deleted in an installation layer"),
                Err(e) if is_not_found(&e) => {
                    if scope.blocks_lower_layer(relative)? {
                        bail!("file is deleted in an installation layer");
                    }
                    continue;
                }
                Err(e) if is_not_directory(&e) => {
                    if scope.blocks_lower_layer(relative)? {
                        bail!("file is deleted in an installation layer");
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }
}

fn collect_candidates(
    scope: &ScopedDir,
    root: &Path,
    candidates: &mut BTreeSet<std::path::PathBuf>,
) -> Result<()> {
    let (names, _) = scope.overlay_directory(root)?;
    for name in names {
        if name.to_string_lossy().starts_with(".wh.") {
            continue;
        }
        let child = root.join(name);
        match scope.entry_type(&child)? {
            Some(kind) if kind.is_dir() => collect_candidates(scope, &child, candidates)?,
            Some(kind) if kind.is_file() => {
                candidates.insert(child);
            }
            #[cfg(target_os = "linux")]
            Some(_) if scope.is_native_whiteout(&child)? => (),
            Some(_) => bail!("unsupported published entry: {}", child.display()),
            None => bail!("published namespace changed during candidate classification"),
        }
    }
    Ok(())
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(target_os = "linux")]
fn is_not_directory(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.raw_os_error() == Some(libc::ENOTDIR))
}

#[cfg(not(target_os = "linux"))]
fn is_not_directory(_: &anyhow::Error) -> bool {
    false
}

#[cfg(all(test, target_os = "linux"))]
mod native_whiteout_tests {
    use super::*;
    use anyhow::{ensure, Context};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    // The caller owns a private temporary tree. This creates only a 0:0
    // character node at a fixed basename relative to its open parent fd.
    // The node is inspected through metadata only; it is never opened or read.
    fn zero_device_whiteout(parent: &Path, name: &std::ffi::CStr) -> Result<()> {
        let directory = File::open(parent)?;
        // SAFETY: directory remains open throughout mknodat; name is a
        // NUL-terminated constant without separators; mode is S_IFCHR and
        // dev_t is zero. No device is opened, mounted, or accessed.
        let result = unsafe {
            libc::mknodat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::S_IFCHR | 0o600,
                0,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("mknodat 0:0 in {}", parent.display()));
        }
        let metadata = std::fs::symlink_metadata(parent.join(name.to_str()?))?;
        ensure!(
            metadata.mode() & libc::S_IFMT == libc::S_IFCHR && metadata.rdev() == 0,
            "native fixture is not a 0:0 character node"
        );
        Ok(())
    }

    fn with_preserved_failure(test: impl FnOnce(&Path) -> Result<()>) {
        let temp = tempfile::Builder::new()
            .prefix("quma-native-whiteout-")
            .tempdir()
            .expect("private fixture root");
        // Catch only to retain the fixture; never recover from or continue after a panic.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(temp.path())));
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let root = temp.keep();
                let receipt = root.join("FAILURE.txt");
                let receipt_result = std::fs::write(&receipt, format!("{error:#}\n"));
                panic!(
                    "native whiteout fixture/behavior failed: {error:#}; retained root and on-disk metadata: {}; receipt {}: {receipt_result:?}",
                    root.display(),
                    receipt.display()
                );
            }
            Err(payload) => {
                let root = temp.keep();
                let receipt = root.join("FAILURE.txt");
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic payload");
                let receipt_result = std::fs::write(&receipt, format!("panic: {message}\n"));
                eprintln!(
                    "native whiteout panic: retained root and on-disk metadata: {}; receipt {}: {receipt_result:?}",
                    root.display(),
                    receipt.display()
                );
                std::panic::resume_unwind(payload);
            }
        }
    }

    fn layers(lower: &Path, upper: &Path) -> Result<LayeredFiles> {
        Ok(LayeredFiles {
            scopes: vec![(0, ScopedDir::open(upper)?), (1, ScopedDir::open(lower)?)],
            missing_roots: Vec::new(),
            installation: lower.to_owned(),
            namespace_roots: vec![upper.to_owned(), lower.to_owned()],
            runtime: super::super::layout::detect_layout(lower)?,
        })
    }

    #[test]
    fn metadata_discovery_refuses_disappearing_contributed_candidate() {
        with_preserved_failure(|root| {
            let lower = root.join("lower");
            let upper = root.join("upper");
            let relative = Path::new("BepInEx/plugins");
            std::fs::create_dir_all(lower.join(relative))?;
            std::fs::create_dir_all(&upper)?;
            let file = lower.join(relative).join("disappearing.dll");
            std::fs::write(&file, b"publication")?;
            AFTER_METADATA_CANDIDATES.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    std::fs::remove_file(file).unwrap();
                }))
            });
            let error = layers(&lower, &upper)?
                .visible_metadata_files(relative)
                .unwrap_err();
            ensure!(
                format!("{error:#}").contains("namespace changed"),
                "{error:#}"
            );
            Ok(())
        });
    }

    #[test]
    fn metadata_whiteout_marker_change_during_classification_is_refused() {
        with_preserved_failure(|root| {
            let path = root.join("hidden.dll");
            std::fs::write(&path, b"")?;
            let file = File::open(&path)?;
            // SAFETY: live fixture descriptor, constant attribute and one-byte value.
            ensure!(
                unsafe {
                    libc::fsetxattr(
                        file.as_raw_fd(),
                        c"user.overlay.whiteout".as_ptr(),
                        b"y".as_ptr().cast(),
                        1,
                        0,
                    )
                } == 0
            );
            let scope = ScopedDir::open(root)?;
            super::super::scoped::AFTER_METADATA_WHITEOUT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    // SAFETY: the captured fixture descriptor remains live.
                    assert_eq!(
                        unsafe {
                            libc::fremovexattr(file.as_raw_fd(), c"user.overlay.whiteout".as_ptr())
                        },
                        0
                    );
                }))
            });
            let error = scope
                .overlay_file_metadata(Path::new("hidden.dll"))
                .expect_err("changed whiteout marker must be refused");
            ensure!(
                format!("{error:#}").contains("changed during metadata classification"),
                "{error:#}"
            );
            Ok(())
        });
    }

    #[test]
    fn metadata_discovery_matches_readable_visibility_for_xattr_whiteouts() {
        with_preserved_failure(|root| {
            let lower = root.join("lower");
            let upper = root.join("upper");
            let relative = Path::new("BepInEx/plugins");
            for base in [&lower, &upper] {
                std::fs::create_dir_all(base.join(relative))?;
            }
            for name in ["hidden.dll", "fuse-hidden.dll", "marked-live.dll"] {
                std::fs::write(lower.join(relative).join(name), b"lower")?;
            }
            for (name, attr, bytes) in [
                ("hidden.dll", c"user.overlay.whiteout", b"".as_slice()),
                (
                    "fuse-hidden.dll",
                    c"user.fuseoverlayfs.whiteout",
                    b"".as_slice(),
                ),
                (
                    "marked-live.dll",
                    c"user.overlay.whiteout",
                    b"live".as_slice(),
                ),
            ] {
                let path = upper.join(relative).join(name);
                std::fs::write(&path, bytes)?;
                let file = File::open(&path)?;
                // SAFETY: the live fixture descriptor and static C attribute are valid.
                let result = unsafe {
                    libc::fsetxattr(file.as_raw_fd(), attr.as_ptr(), b"y".as_ptr().cast(), 1, 0)
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            let view = layers(&lower, &upper)?;
            let metadata = view.visible_metadata_files(relative)?;
            let readable = view.visible_files(relative)?;
            let paths: Vec<_> = metadata.keys().cloned().collect();
            ensure!(
                paths == vec![relative.join("marked-live.dll")],
                "metadata={metadata:?}"
            );
            ensure!(
                paths == readable,
                "metadata={metadata:?} readable={readable:?}"
            );
            Ok(())
        });
    }

    #[test]
    fn native_zero_whiteout_hides_lower_plugin_but_keeps_live_files() {
        with_preserved_failure(|root| {
            let lower = root.join("lower");
            let upper = root.join("upper");
            let relative = Path::new("BepInEx/plugins");
            for base in [&lower, &upper] {
                std::fs::create_dir_all(base.join(relative))?;
            }
            std::fs::write(lower.join(relative).join("Deleted.dll"), b"lower secret")?;
            std::fs::write(lower.join(relative).join("Live.dll"), b"live")?;
            zero_device_whiteout(&upper.join(relative), c"Deleted.dll")?;
            let view = layers(&lower, &upper)?;
            let metadata: Vec<_> = view.visible_metadata_files(relative)?.into_keys().collect();
            let visible = view.visible_files(relative)?;
            ensure!(
                metadata == visible,
                "metadata/readable native whiteout mismatch"
            );
            ensure!(
                visible == vec![relative.join("Live.dll")],
                "unexpected visible files: {visible:?}"
            );
            Ok(())
        });
    }

    #[test]
    fn native_zero_whiteout_directory_ancestor_hides_lower_child_without_enotdir() {
        with_preserved_failure(|root| {
            let lower = root.join("lower");
            let upper = root.join("upper");
            let relative = Path::new("BepInEx/plugins");
            std::fs::create_dir_all(lower.join(relative).join("Deleted"))?;
            std::fs::create_dir_all(upper.join(relative))?;
            std::fs::write(
                lower.join(relative).join("Deleted/Child.dll"),
                b"lower secret",
            )?;
            std::fs::write(lower.join(relative).join("Live.dll"), b"live")?;
            zero_device_whiteout(&upper.join(relative), c"Deleted")?;
            let view = layers(&lower, &upper)?;
            let metadata: Vec<_> = view.visible_metadata_files(relative)?.into_keys().collect();
            let visible = view.visible_files(relative)?;
            ensure!(
                metadata == visible,
                "metadata/readable native ancestor mismatch"
            );
            ensure!(
                visible == vec![relative.join("Live.dll")],
                "unexpected visible files: {visible:?}"
            );
            Ok(())
        });
    }
}
