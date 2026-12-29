use std::fs::File;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use cap_std::fs::{Dir, OpenOptions};

#[cfg(test)]
thread_local! {
    pub(crate) static PAYLOAD_OPEN_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static AFTER_METADATA_WHITEOUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Metadata evidence excludes access time, which readable opens may update.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PublicationIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl PublicationIdentity {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    pub(crate) fn from_file(file: &File) -> Result<Self> {
        Ok(Self::from_metadata(&file.metadata()?))
    }

    /// A rename changes ctime but must retain the original inode and payload metadata.
    pub(crate) fn matches_after_rename(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.size == other.size
            && self.mtime == other.mtime
    }

    pub(crate) fn update_sha256(&self, hasher: &mut sha2::Sha256) {
        use sha2::Digest;
        for value in [self.dev, self.ino, self.size] {
            hasher.update(value.to_le_bytes());
        }
        for value in [self.mtime.0, self.mtime.1, self.ctime.0, self.ctime.1] {
            hasher.update(value.to_le_bytes());
        }
    }

    pub(crate) fn same_object(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

/// An explicitly selected root. All subsequent I/O uses its directory handle.
pub(crate) struct ScopedDir {
    path: PathBuf,
    dir: Dir,
}

pub(crate) fn relative_path(name: &str) -> Result<PathBuf> {
    let name = name.replace('\\', "/");
    if name.contains('\0') || name.as_bytes().get(1) == Some(&b':') {
        bail!("unsafe filesystem path: {name:?}");
    }
    let path = PathBuf::from(name);
    validate_relative(&path)?;
    Ok(path)
}

fn validate_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("unsafe relative filesystem path: {}", path.display());
    }
    Ok(())
}

impl ScopedDir {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        Self::bind(path, dir)
    }

    fn bind(path: &Path, dir: Dir) -> Result<Self> {
        let scope = Self {
            path: path.canonicalize()?,
            dir,
        };
        scope.verify_identity()?;
        Ok(scope)
    }

    pub(crate) fn identity(&self) -> Result<PublicationIdentity> {
        self.verify_identity()?;
        Ok(PublicationIdentity::from_metadata(&std::fs::metadata(
            &self.path,
        )?))
    }

    pub(crate) fn verify_identity(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as CapMetadataExt;
            use std::os::unix::fs::MetadataExt as StdMetadataExt;
            let handle = self.dir.dir_metadata()?;
            let named = std::fs::metadata(&self.path)?;
            if handle.dev() != named.dev() || handle.ino() != named.ino() {
                bail!("filesystem scope directory was replaced");
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            bail!("filesystem scope identity verification requires Unix");
        }
    }

    /// Resolve existing aliases, including absolute links contained in the root.
    /// This is not the security boundary: cap-std confines the subsequent I/O.
    pub(crate) fn resolve(&self, path: &Path) -> Result<PathBuf> {
        validate_relative(path)?;
        self.verify_identity()?;
        let mut probe = self.path.join(path);
        let mut missing = Vec::new();
        let mut links = 0;
        let canonical = loop {
            match std::fs::symlink_metadata(&probe) {
                Ok(metadata) => match probe.canonicalize() {
                    Ok(canonical) => break canonical,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && metadata.file_type().is_symlink() =>
                    {
                        links += 1;
                        if links > 40 {
                            bail!("too many symbolic links");
                        }
                        let target = std::fs::read_link(&probe)?;
                        probe = if target.is_absolute() {
                            target
                        } else {
                            probe
                                .parent()
                                .context("symlink has no parent")?
                                .join(target)
                        };
                    }
                    Err(e) => return Err(e.into()),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(
                        probe
                            .file_name()
                            .context("missing path has no filename")?
                            .to_owned(),
                    );
                    if !probe.pop() {
                        return Err(e.into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        };
        self.verify_identity()?;
        let mut relative = canonical
            .strip_prefix(&self.path)
            .context("filesystem path escapes permitted root")?
            .to_path_buf();
        for part in missing.into_iter().rev() {
            relative.push(part);
        }
        Ok(relative)
    }

    pub(crate) fn child(&self, path: &Path) -> Result<Self> {
        let relative = self.resolve(path)?;
        let dir = self.dir.open_dir(&relative)?;
        let child = Self::bind(&self.path.join(relative), dir)?;
        self.verify_identity()?;
        if !child.path.starts_with(&self.path) {
            bail!("filesystem child directory escapes permitted root");
        }
        Ok(child)
    }

    /// After a missing read, distinguish absent entries from overlay shadows.
    /// Inspect each ancestor without following links, using bound directory handles.
    pub(crate) fn blocks_lower_layer(&self, path: &Path) -> Result<bool> {
        validate_relative(path)?;
        self.verify_identity()?;
        let mut dir = self.dir.try_clone()?;
        for component in path.components() {
            if directory_is_opaque(&dir)? {
                return Ok(true);
            }
            let name = component.as_os_str();
            let mut whiteout = std::ffi::OsString::from(".wh.");
            whiteout.push(name);
            match dir.symlink_metadata(&whiteout) {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            match dir.symlink_metadata(name) {
                Ok(metadata) if metadata.is_dir() => dir = dir.open_dir(name)?,
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(true)
    }

    pub(crate) fn require_unaliased_directories(&self, path: &Path) -> Result<()> {
        validate_relative(path)?;
        self.verify_identity()?;
        let mut directory = self.dir.try_clone()?;
        for component in path.components() {
            let name = component.as_os_str();
            match directory.symlink_metadata(name) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    bail!("directory aliases are unsupported for this filesystem view");
                }
                Ok(metadata) if metadata.is_dir() => directory = directory.open_dir(name)?,
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        self.verify_identity()
    }

    /// Return visible directory entries and whether this layer hides lower directories.
    pub(crate) fn overlay_directory(&self, path: &Path) -> Result<(Vec<std::ffi::OsString>, bool)> {
        validate_relative(path)?;
        self.verify_identity()?;
        let mut dir = self.dir.try_clone()?;
        let mut opaque = false;
        for component in path.components() {
            opaque |= directory_is_opaque(&dir)?;
            let name = component.as_os_str();
            let mut whiteout = std::ffi::OsString::from(".wh.");
            whiteout.push(name);
            match dir.symlink_metadata(&whiteout) {
                Ok(_) => return Ok((Vec::new(), true)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            match dir.symlink_metadata(name) {
                Ok(meta) if meta.is_dir() => dir = dir.open_dir(name)?,
                Ok(_) => return Ok((Vec::new(), true)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok((Vec::new(), opaque))
                }
                Err(e) => return Err(e.into()),
            }
        }
        opaque |= directory_is_opaque(&dir)?;
        let names = dir
            .entries()?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<Result<_>>()?;
        self.verify_identity()?;
        Ok((names, opaque))
    }

    #[allow(dead_code)] // Convoy v2 mounts only in the ephemeral service for now.
    pub(crate) fn entry_type(&self, path: &Path) -> Result<Option<cap_std::fs::FileType>> {
        validate_relative(path)?;
        self.verify_identity()?;
        match self.dir.symlink_metadata(path) {
            Ok(m) => Ok(Some(m.file_type())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_native_whiteout(&self, path: &Path) -> Result<bool> {
        use cap_std::fs::MetadataExt;
        validate_relative(path)?;
        self.verify_identity()?;
        let metadata = self.dir.symlink_metadata(path)?;
        self.verify_identity()?;
        Ok(is_kernel_whiteout(metadata.mode(), metadata.rdev()))
    }

    pub(crate) fn file_names(&self, path: &Path) -> Result<Vec<std::ffi::OsString>> {
        self.verify_identity()?;
        let dir = if path.as_os_str().is_empty() {
            self.dir.try_clone()?
        } else {
            self.child(path)?.dir
        };
        let names = dir
            .entries()?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<Result<_>>()?;
        self.verify_identity()?;
        Ok(names)
    }

    pub(crate) fn sync_all(&self) -> Result<()> {
        self.verify_identity()?;
        self.dir.open(".")?.sync_all()?;
        self.verify_identity()
    }

    pub(crate) fn sync_tree(&self) -> Result<()> {
        self.verify_identity()?;
        for entry in self.dir.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                self.child(Path::new(&name))?.sync_tree()?;
            } else {
                self.dir.open(&name)?.sync_all()?;
            }
        }
        self.sync_all()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn rename_noreplace(&self, from: &Path, to: &Path) -> Result<()> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        validate_relative(from)?;
        validate_relative(to)?;
        self.verify_identity()?;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: names are NUL-free and both dirfd references are held by this scope.
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                self.dir.as_raw_fd(),
                from.as_ptr(),
                self.dir.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        self.verify_identity()
    }

    /// Classify an overlay entry using a metadata-only descriptor, never a readable payload handle.
    #[cfg(target_os = "linux")]
    pub(crate) fn overlay_file_metadata(&self, path: &Path) -> Result<Option<PublicationIdentity>> {
        use cap_std::fs::OpenOptionsExt;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;

        let relative = self.resolve(path)?;
        if relative != path {
            bail!("opened file is outside the allowed namespace");
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW);
        let file = self.dir.open_with(&relative, &options)?.into_std();
        let metadata = file.metadata()?;
        let identity = PublicationIdentity::from_file(&file)?;
        if is_kernel_whiteout(metadata.mode(), metadata.rdev()) {
            self.verify_publication_identity(path, &file, &identity)?;
            return Ok(None);
        }
        if !metadata.is_file() || self.opened_relative_path(&file)? != path {
            bail!("source is not an exact regular file");
        }
        if identity.size == 0 {
            let proc_path = std::ffi::CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            for attr in [
                c"trusted.overlay.whiteout",
                c"user.overlay.whiteout",
                c"user.fuseoverlayfs.whiteout",
            ] {
                // SAFETY: live O_PATH descriptor and NUL-terminated strings; null buffer only probes presence.
                let size = unsafe {
                    libc::getxattr(proc_path.as_ptr(), attr.as_ptr(), std::ptr::null_mut(), 0)
                };
                if size >= 0 {
                    #[cfg(test)]
                    AFTER_METADATA_WHITEOUT.with(|hook| {
                        if let Some(hook) = hook.borrow_mut().take() {
                            hook();
                        }
                    });
                    self.verify_publication_identity(path, &file, &identity)?;
                    return Ok(None);
                }
                let error = std::io::Error::last_os_error();
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENODATA | libc::ENOTSUP | libc::EPERM)
                ) {
                    return Err(error.into());
                }
            }
        }
        self.verify_publication_identity(path, &file, &identity)?;
        Ok(Some(identity))
    }

    #[cfg(target_os = "linux")]
    fn verify_publication_identity(
        &self,
        path: &Path,
        file: &File,
        expected: &PublicationIdentity,
    ) -> Result<()> {
        self.verify_identity()?;
        if PublicationIdentity::from_file(file)? != *expected
            || self.opened_relative_path(file)? != path
        {
            bail!("published source changed during metadata classification");
        }
        Ok(())
    }

    pub(crate) fn read_overlay_file(&self, path: &Path) -> Result<Option<File>> {
        #[cfg(target_os = "linux")]
        {
            use cap_std::fs::MetadataExt;
            let metadata = self.dir.symlink_metadata(self.resolve(path)?)?;
            if is_kernel_whiteout(metadata.mode(), metadata.rdev()) {
                return Ok(None);
            }
        }
        let file = self.read_file(path)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // Native regular-file whiteouts must be empty; restored data is visible.
            if file.metadata()?.len() != 0 {
                return Ok(Some(file));
            }
            for attr in [
                c"trusted.overlay.whiteout",
                c"user.overlay.whiteout",
                c"user.fuseoverlayfs.whiteout",
            ] {
                // SAFETY: live fd/C name; a null zero-length buffer probes attribute presence.
                let size = unsafe {
                    libc::fgetxattr(file.as_raw_fd(), attr.as_ptr(), std::ptr::null_mut(), 0)
                };
                if size >= 0 {
                    return Ok(None);
                }
                let error = std::io::Error::last_os_error();
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENODATA | libc::ENOTSUP | libc::EPERM)
                ) {
                    return Err(error.into());
                }
            }
        }
        Ok(Some(file))
    }

    pub(crate) fn read_file(&self, path: &Path) -> Result<File> {
        let relative = self.resolve(path)?;
        self.read_file_resolved(&relative)
    }

    pub(crate) fn read_file_no_alias(&self, path: &Path) -> Result<File> {
        use std::os::unix::fs::MetadataExt;

        validate_relative(path)?;
        self.verify_identity()?;
        let protected = self.protected_database_files()?;
        let mut directory = self.dir.try_clone()?;
        let components: Vec<_> = path.components().collect();
        for component in &components[..components.len() - 1] {
            let name = component.as_os_str();
            let metadata = directory.symlink_metadata(name)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!("source ancestor is not an exact directory");
            }
            directory = directory.open_dir(name)?;
        }

        let metadata = std::fs::symlink_metadata(self.path.join(path))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.nlink() != 1 {
            bail!("source is not an unaliased exact regular file");
        }
        let identity = PublicationIdentity::from_metadata(&metadata);
        if protected
            .iter()
            .any(|(_, protected)| identity.same_object(protected))
        {
            bail!("source aliases a protected SQLite file");
        }

        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        #[cfg(test)]
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(count.get() + 1));
        let file = self.dir.open_with(path, &options)?.into_std();
        let opened = file.metadata()?;
        if !opened.is_file()
            || opened.nlink() != 1
            || PublicationIdentity::from_metadata(&opened) != identity
            || self.opened_relative_path(&file)? != path
        {
            bail!("opened file is not the exact unaliased regular file");
        }
        if protected != self.protected_database_files()? {
            bail!("protected SQLite namespace changed while opening source");
        }
        self.verify_identity()?;
        Ok(file)
    }

    /// Snapshot the installation database and any existing WAL sidecars using metadata only.
    /// A scope under the installation inherits protection from its nearest database ancestor.
    fn protected_database_files(&self) -> Result<Vec<(PathBuf, PublicationIdentity)>> {
        use std::ffi::OsStr;
        use std::os::unix::fs::MetadataExt;

        for ancestor in self.path.ancestors() {
            let main = ancestor.join("quartermaster.db");
            let mut shm = main.as_os_str().to_owned();
            shm.push(OsStr::new("-shm"));
            let mut wal = main.as_os_str().to_owned();
            wal.push(OsStr::new("-wal"));
            let mut protected = Vec::new();
            for path in [main.clone(), PathBuf::from(shm), PathBuf::from(wal)] {
                match std::fs::symlink_metadata(&path) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink()
                            || !metadata.is_file()
                            || metadata.nlink() != 1
                        {
                            bail!("protected SQLite path is not an unaliased regular file");
                        }
                        protected.push((path, PublicationIdentity::from_metadata(&metadata)));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if !protected.is_empty() {
                return Ok(protected);
            }
        }
        Ok(Vec::new())
    }

    fn read_file_resolved(&self, relative: &Path) -> Result<File> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        #[cfg(test)]
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(count.get() + 1));
        let file = self.dir.open_with(relative, &options)?;
        if !file.metadata()?.is_file() {
            bail!("source is not a regular file");
        }
        Ok(file.into_std())
    }

    /// Runtime directory names/aliases must remain stable during classification.
    /// Capability confinement does not depend on this namespace prerequisite.
    pub(crate) fn read_client_overlay_file(&self, path: &Path) -> Result<Option<File>> {
        #[cfg(target_os = "linux")]
        {
            let Some(file) = self.read_overlay_file(path)? else {
                return Ok(None);
            };
            // Classify the opened descriptor, not a pathname checked before opening.
            // The data stream remains on this capability-opened file handle.
            let relative = self.opened_relative_path(&file)?;
            for runtime in ["SPT_Runtime", "SPT"] {
                if relative.starts_with(self.resolve(Path::new(runtime))?) {
                    bail!("client source targets a server runtime tree");
                }
            }
            self.verify_identity()?;
            Ok(Some(file))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            bail!("opened client-source classification requires Linux");
        }
    }

    pub(crate) fn opened_relative_path(&self, file: &File) -> Result<PathBuf> {
        use std::os::fd::AsRawFd;
        self.verify_identity()?;
        let opened = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        Ok(opened
            .strip_prefix(&self.path)
            .context("opened source is outside the bound installation")?
            .to_owned())
    }

    pub(crate) fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.dir.create_dir_all(self.resolve(path)?)?;
        self.verify_identity()
    }

    pub(crate) fn create_dir(&self, path: &Path) -> Result<()> {
        self.dir.create_dir(self.resolve(path)?)?;
        self.verify_identity()
    }

    pub(crate) fn ensure_private_dir(&self, path: &Path) -> Result<()> {
        use cap_std::fs::DirBuilderExt;
        let relative = self.resolve(path)?;
        let mut builder = cap_std::fs::DirBuilder::new();
        builder.mode(0o700);
        match self.dir.create_dir_with(&relative, &builder) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        let metadata = self.dir.symlink_metadata(&relative)?;
        use cap_std::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        anyhow::ensure!(
            metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "unsupported private directory ownership/permissions"
        );
        self.verify_identity()
    }

    pub(crate) fn create_file(&self, path: &Path) -> Result<File> {
        let relative = self.resolve(path)?;
        if let Some(parent) = relative.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.dir.create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = self.dir.open_with(relative, &options)?;
        if !file.metadata()?.is_file() {
            bail!("destination is not a regular file");
        }
        file.set_len(0)?;
        Ok(file.into_std())
    }

    pub(crate) fn create_new_file(&self, path: &Path) -> Result<File> {
        let relative = self.resolve(path)?;
        if let Some(parent) = relative.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.dir.create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        Ok(self.dir.open_with(relative, &options)?.into_std())
    }

    pub(crate) fn create_private_file(&self, path: &Path) -> Result<File> {
        use cap_std::fs::OpenOptionsExt;
        validate_relative(path)?;
        self.verify_identity()?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        Ok(self.dir.open_with(path, &options)?.into_std())
    }

    pub(crate) fn entry_metadata(&self, path: &Path) -> Result<cap_std::fs::Metadata> {
        validate_relative(path)?;
        self.verify_identity()?;
        Ok(self.dir.symlink_metadata(path)?)
    }

    pub(crate) fn create_directory(&self, path: &Path) -> Result<()> {
        validate_relative(path)?;
        self.verify_identity()?;
        Ok(self.dir.create_dir(path)?)
    }

    pub(crate) fn remove_empty_directory(&self, path: &Path) -> Result<()> {
        validate_relative(path)?;
        self.verify_identity()?;
        Ok(self.dir.remove_dir(path)?)
    }

    pub(crate) fn remove_restore_workspace(&self, path: &Path) -> Result<()> {
        validate_relative(path)?;
        self.verify_identity()?;
        Ok(self.dir.remove_dir_all(path)?)
    }

    /// Rename directory entries, never the target of a final symlink.
    pub(crate) fn rename_entry(&self, from: &Path, to: &Path) -> Result<()> {
        validate_relative(from)?;
        validate_relative(to)?;
        self.verify_identity()?;
        Ok(self.dir.rename(from, &self.dir, to)?)
    }

    pub(crate) fn sync_directory(&self, path: &Path) -> Result<()> {
        self.verify_identity()?;
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            validate_relative(path)?;
            path
        };
        Ok(self.dir.open(path)?.into_std().sync_all()?)
    }

    /// Publish a fully synced temporary file without replacing an unowned target.
    pub(crate) fn publish_new_file(&self, temporary: &Path, target: &Path) -> Result<()> {
        validate_relative(temporary)?;
        validate_relative(target)?;
        self.verify_identity()?;
        let parent = target.parent().context("target has no parent")?;
        self.require_unaliased_directories(parent)?;
        self.dir.hard_link(temporary, &self.dir, target)?;
        self.dir.open_dir(parent)?.open(".")?.sync_all()?;
        self.dir.remove_file(temporary)?;
        self.verify_identity()
    }

    /// Atomic receipt replacement; never overwrite a nonregular state entry.
    pub(crate) fn replace_or_publish_file(&self, temporary: &Path, target: &Path) -> Result<()> {
        validate_relative(temporary)?;
        validate_relative(target)?;
        if self.entry_type(target)?.is_some_and(|kind| !kind.is_file()) {
            bail!("receipt path is not a regular file");
        }
        self.verify_identity()?;
        self.dir.rename(temporary, &self.dir, target)?;
        let parent = target.parent().context("receipt has no parent")?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        self.dir.open_dir(parent)?.open(".")?.sync_all()?;
        self.verify_identity()
    }

    pub(crate) fn remove_file(&self, path: &Path) -> Result<()> {
        validate_relative(path)?;
        let parent = path.parent().context("file has no parent")?;
        let parent = if parent.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            self.resolve(parent)?
        };
        let name = path.file_name().context("file has no name")?;
        self.dir.remove_file(parent.join(name))?;
        Ok(())
    }

    pub(crate) fn replace_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let original = self.read_file(path)?;
        self.publish_file(path, bytes, &original, false)
    }

    pub(crate) fn duplicate_file(&self, source: &Path, target: &Path) -> Result<()> {
        use std::io::Read;
        let mut original = self.read_file(source)?;
        let mut bytes = Vec::new();
        original.read_to_end(&mut bytes)?;
        self.publish_file(target, &bytes, &original, true)
    }

    fn publish_file(
        &self,
        path: &Path,
        bytes: &[u8],
        original: &File,
        no_clobber: bool,
    ) -> Result<()> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let target = if no_clobber {
            validate_relative(path)?;
            let parent = path.parent().context("destination has no parent")?;
            let parent = if parent.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                self.resolve(parent)?
            };
            parent.join(path.file_name().context("destination has no name")?)
        } else {
            self.resolve(path)?
        };
        let metadata = original.metadata()?;
        // SAFETY: both file descriptors and the static C string remain valid for each call.
        let size = unsafe {
            libc::fgetxattr(
                original.as_raw_fd(),
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        let acl = if size >= 0 {
            let size = usize::try_from(size)?;
            if size > 65536 {
                bail!("file ACL is unexpectedly large");
            }
            let mut value = vec![0u8; size];
            // SAFETY: `value` has exactly `size` writable bytes.
            let actual = unsafe {
                libc::fgetxattr(
                    original.as_raw_fd(),
                    c"system.posix_acl_access".as_ptr(),
                    value.as_mut_ptr().cast(),
                    size,
                )
            };
            if actual < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if usize::try_from(actual)? != size {
                bail!("file ACL changed while reading it");
            }
            Some(value)
        } else {
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                return Err(error.into());
            }
            None
        };
        let parent = target.parent().context("destination has no parent")?;
        let temp = parent.join(format!(
            ".quma-svm-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        use cap_std::fs::OpenOptionsExt;
        options.write(true).create_new(true).mode(0o600);
        let mut file = self.dir.open_with(&temp, &options)?;
        let result = (|| -> Result<()> {
            let fresh = file.metadata()?;
            use cap_std::fs::MetadataExt as CapMetadataExt;
            if !no_clobber && (fresh.uid() != metadata.uid() || fresh.gid() != metadata.gid()) {
                // SAFETY: the temporary file descriptor is live and owned by this scope.
                if unsafe { libc::fchown(file.as_raw_fd(), metadata.uid(), metadata.gid()) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            // Write while mode 0600 masks any inherited default ACL entries.
            file.write_all(bytes)?;
            // Clear inherited ACL before restoring wider permissions.
            // SAFETY: the temporary descriptor and C string are live.
            if unsafe { libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr()) }
                != 0
            {
                let error = std::io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                    return Err(error.into());
                }
            }
            if let Some(acl) = &acl {
                // Setting the ACL atomically restores its corresponding permission bits;
                // chmod first could transiently expose a masked group entry.
                // SAFETY: the descriptor and ACL buffer are valid.
                if unsafe {
                    libc::fsetxattr(
                        file.as_raw_fd(),
                        c"system.posix_acl_access".as_ptr(),
                        acl.as_ptr().cast(),
                        acl.len(),
                        0,
                    )
                } != 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            // SAFETY: the temporary file descriptor is live. For an ACL this
            // only restores the same mode bits (plus any special bits).
            if unsafe { libc::fchmod(file.as_raw_fd(), metadata.mode() & 0o7777) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            file.sync_all()?;
            self.verify_identity()?;
            if no_clobber {
                self.dir.hard_link(&temp, &self.dir, &target)?;
                self.dir.remove_file(&temp)?;
            } else {
                self.dir.rename(&temp, &self.dir, &target)?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = self.dir.remove_file(&temp);
        }
        result
    }
}

#[cfg(target_os = "linux")]
fn is_kernel_whiteout(mode: u32, device: u64) -> bool {
    mode & libc::S_IFMT == libc::S_IFCHR && device == 0
}

fn directory_is_opaque(dir: &Dir) -> Result<bool> {
    match dir.symlink_metadata(".wh..wh..opq") {
        Ok(_) => return Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let directory = dir.open(".")?;
        for attr in [
            c"trusted.overlay.opaque",
            c"user.overlay.opaque",
            c"user.fuseoverlayfs.opaque",
        ] {
            let mut value = [0u8; 16];
            // SAFETY: the live directory fd, C string and writable buffer are valid for this call.
            let size = unsafe {
                libc::fgetxattr(
                    directory.as_raw_fd(),
                    attr.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if size > 0 && value[0] == b'y' {
                return Ok(true);
            }
            if size < 0 {
                let error = std::io::Error::last_os_error();
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENODATA | libc::ENOTSUP | libc::EPERM)
                ) {
                    return Err(error.into());
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn native_whiteout_is_only_a_zero_device_character_node() {
        assert!(is_kernel_whiteout(libc::S_IFCHR | 0o600, 0));
        assert!(!is_kernel_whiteout(libc::S_IFREG | 0o600, 0));
        assert!(!is_kernel_whiteout(libc::S_IFCHR | 0o600, 259));
    }

    #[test]
    fn rejects_unsafe_names() {
        for name in [
            "",
            "/absolute",
            "../parent",
            "a/../b",
            "a\\..\\b",
            "C:\\file",
            "\\\\host\\share",
            "nul\0file",
        ] {
            assert!(relative_path(name).is_err(), "{name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_alias_read_rejects_database_names_before_payload_open() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("quartermaster.db"),
            b"synthetic inert bytes",
        )
        .unwrap();
        let scope = ScopedDir::open(root.path()).unwrap();
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));

        assert!(scope
            .read_file_no_alias(Path::new("quartermaster.db"))
            .is_err());
        PAYLOAD_OPEN_ATTEMPTS.with(|count| assert_eq!(count.get(), 0));
    }

    #[cfg(unix)]
    #[test]
    fn no_alias_read_rejects_non_utf8_database_sidecar_before_payload_open() {
        use std::os::unix::ffi::OsStrExt;

        let parent = tempfile::tempdir().unwrap();
        let root = parent
            .path()
            .join(std::ffi::OsStr::from_bytes(b"non-utf8-\xff"));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("quartermaster.db"), b"synthetic inert database").unwrap();
        std::fs::write(root.join("quartermaster.db-shm"), b"synthetic inert shm").unwrap();

        let scope = ScopedDir::open(&root).unwrap();
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));

        assert!(scope
            .read_file_no_alias(Path::new("quartermaster.db-shm"))
            .is_err());
        PAYLOAD_OPEN_ATTEMPTS.with(|count| assert_eq!(count.get(), 0));
    }

    #[cfg(unix)]
    #[test]
    fn no_alias_read_preserves_unrelated_nested_files_and_rejects_hardlinks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/config.json"), b"valid").unwrap();
        std::fs::write(
            root.path().join("quartermaster.db"),
            b"synthetic inert bytes",
        )
        .unwrap();
        std::fs::hard_link(
            root.path().join("quartermaster.db"),
            root.path().join("nested/alias.bin"),
        )
        .unwrap();
        let scope = ScopedDir::open(root.path()).unwrap();
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));

        assert!(scope
            .read_file_no_alias(Path::new("nested/alias.bin"))
            .is_err());
        PAYLOAD_OPEN_ATTEMPTS.with(|count| assert_eq!(count.get(), 0));

        let unrelated = tempfile::tempdir().unwrap();
        std::fs::create_dir(unrelated.path().join("nested")).unwrap();
        std::fs::write(unrelated.path().join("nested/config.json"), b"valid").unwrap();
        let unrelated_scope = ScopedDir::open(unrelated.path()).unwrap();
        assert_eq!(
            unrelated_scope
                .read_file_no_alias(Path::new("nested/config.json"))
                .unwrap()
                .metadata()
                .unwrap()
                .len(),
            5
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_substitution_during_binding_is_rejected() {
        let parent = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let captured = Dir::open_ambient_dir(&root, cap_std::ambient_authority()).unwrap();
        std::fs::rename(&root, parent.path().join("original")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root).unwrap();
        assert!(ScopedDir::bind(&root, captured).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn substituted_root_path_is_rejected() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let scope = ScopedDir::open(&root).unwrap();
        std::fs::rename(&root, parent.path().join("original")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"replacement").unwrap();
        assert!(scope.resolve(Path::new("file")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn changed_alias_cannot_escape_after_resolution() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("inside")).unwrap();
        std::fs::write(root.path().join("inside/file"), b"allowed").unwrap();
        std::fs::write(outside.path().join("file"), b"secret").unwrap();
        let scope = ScopedDir::open(root.path()).unwrap();
        let relative = scope.resolve(Path::new("inside/file")).unwrap();
        std::fs::remove_file(root.path().join("inside/file")).unwrap();
        std::fs::remove_dir(root.path().join("inside")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("inside")).unwrap();
        assert!(scope.dir.open(&relative).is_err());
        let mut options = OpenOptions::new();
        options.write(true).create(true);
        assert!(scope.dir.open_with(&relative, &options).is_err());
        assert_eq!(
            std::fs::read(outside.path().join("file")).unwrap(),
            b"secret"
        );
    }
}
