use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct QumaDirs {
    pub root: PathBuf,
    pub spt_server: PathBuf,
    pub headless_base: PathBuf,
    pub overlays: PathBuf,
    legacy: bool,
}

impl QumaDirs {
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            spt_server: root.join("spt-server"),
            headless_base: root.join("headless"),
            overlays: root.join("overlays"),
            root,
            legacy: false,
        }
    }

    pub fn from_legacy(spt_dir: PathBuf) -> Self {
        Self {
            spt_server: spt_dir.clone(),
            headless_base: PathBuf::new(),
            overlays: PathBuf::new(),
            root: spt_dir,
            legacy: true,
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.legacy
    }

    pub fn detect(explicit: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        // 1. Explicit path
        if let Some(p) = explicit {
            return Self::classify_and_build(p);
        }

        // 2. QUMA_DIR env var (new)
        if let Ok(env_val) = std::env::var("QUMA_DIR") {
            let env_path = PathBuf::from(&env_val);
            return Self::classify_and_build(&env_path)
                .with_context(|| format!("QUMA_DIR={env_val} is not a valid quma directory"));
        }

        // 3. QUMA_SPT_DIR env var (deprecated)
        if let Ok(env_val) = std::env::var("QUMA_SPT_DIR") {
            tracing::warn!("QUMA_SPT_DIR is deprecated, use QUMA_DIR instead");
            let env_path = PathBuf::from(&env_val);
            crate::spt::detect::validate_spt_dir(&env_path)
                .with_context(|| format!("QUMA_SPT_DIR={env_val} is not a valid SPT directory"))?;
            return Ok(Self::from_legacy(env_path));
        }

        // 4. Walk up from cwd
        let start = match cwd {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir().context("failed to determine current directory")?,
        };

        let mut candidate = Some(start.as_path());
        while let Some(dir) = candidate {
            if let Ok(dirs) = Self::classify_and_build(dir) {
                return Ok(dirs);
            }
            candidate = dir.parent();
        }

        anyhow::bail!("Quartermaster directory not found — run `quma setup` or pass --quma-dir")
    }

    fn classify_and_build(path: &Path) -> Result<Self> {
        // New layout: quartermaster.toml or .db at root, spt-server/ subdir with SPT markers
        let has_config = path.join("quartermaster.toml").exists();
        let has_db = path.join("quartermaster.db").exists();
        let spt_subdir = path.join("spt-server");

        if (has_config || has_db) && spt_subdir.exists() {
            crate::spt::layout::detect_layout(&spt_subdir)?;
            if crate::spt::detect::validate_spt_dir(&spt_subdir).is_ok() {
                return Ok(Self::from_root(path.to_path_buf()));
            }
            // spt-server/ exists but isn't valid yet (fresh setup before first run)
            if has_config || has_db {
                return Ok(Self::from_root(path.to_path_buf()));
            }
        }

        // Legacy layout: SPT markers at root level
        if crate::spt::detect::validate_spt_dir(path).is_ok() {
            tracing::warn!(
                "Detected legacy directory layout. Run `quma migrate` to update to the new layout."
            );
            return Ok(Self::from_legacy(path.to_path_buf()));
        }

        anyhow::bail!("not a valid quma or SPT directory: {}", path.display())
    }

    // -- Quma data paths --

    pub fn db_path(&self) -> PathBuf {
        self.root.join("quartermaster.db")
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("quartermaster.toml")
    }

    pub fn staging_dir(&self) -> PathBuf {
        if self.legacy {
            self.root.join("quartermaster/.staging")
        } else {
            self.root.join(".staging")
        }
    }

    pub fn headless_policy_publication_dir(&self) -> PathBuf {
        self.root.join("headless-policy/publication")
    }

    #[allow(dead_code)] // Convoy v2 mounts only in the ephemeral service for now.
    pub fn convoy_store_dir(&self) -> PathBuf {
        self.staging_dir().with_file_name(".convoy-objects")
    }

    pub fn disabled_dir(&self) -> PathBuf {
        if self.legacy {
            self.root.join("quartermaster/disabled")
        } else {
            self.root.join("disabled")
        }
    }

    pub fn config_history_dir(&self) -> PathBuf {
        if self.legacy {
            self.root.join("quartermaster/config-history")
        } else {
            self.root.join("config-history")
        }
    }

    pub fn queue_dir(&self) -> PathBuf {
        if self.legacy {
            self.root.join(".quartermaster/queued")
        } else {
            self.root.join("queued")
        }
    }

    #[allow(dead_code)] // ponytail: used once cache module migrates
    pub fn cache_dir(&self) -> PathBuf {
        if self.legacy {
            self.root.join("quartermaster-cache")
        } else {
            self.root.join("cache")
        }
    }

    #[allow(dead_code)] // ponytail: used once file logging migrates
    pub fn log_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn tls_cert(&self) -> PathBuf {
        self.root.join("quma-cert.pem")
    }

    pub fn tls_key(&self) -> PathBuf {
        self.root.join("quma-key.pem")
    }

    pub fn backup_dir(&self, relative: &str) -> PathBuf {
        // In legacy mode, if the relative path is just "backups" (the new default),
        // use "quartermaster/backups" (the old default) instead
        if self.legacy && relative == "backups" {
            self.root.join("quartermaster/backups")
        } else {
            self.root.join(relative)
        }
    }

    // -- SPT server paths --

    pub fn mod_file_path(&self, rel: &str) -> PathBuf {
        if self.legacy {
            self.spt_server.join(rel)
        } else {
            self.mod_overlay().join(rel)
        }
    }

    /// Resolve a mod-relative path by searching overlay layers in priority order.
    ///
    /// Mirrors overlayfs resolution: runtime upper (copy-up'd files the server
    /// modified) → mod overlay (quma-installed) → spt_server base. Returns the
    /// first existing path, or falls back to mod_overlay for new/missing files.
    pub fn resolve_mod_file(&self, rel: &str) -> PathBuf {
        if self.legacy {
            return self.spt_server.join(rel);
        }

        let runtime = self.runtime_upper().join(rel);
        if runtime.exists() {
            return runtime;
        }

        let overlay = self.mod_overlay().join(rel);
        if overlay.exists() {
            return overlay;
        }

        let base = self.spt_server.join(rel);
        if base.exists() {
            return base;
        }

        // Default to mod overlay for error messages / new file creation
        overlay
    }

    pub fn server_runtime_dir(&self) -> Result<PathBuf> {
        crate::spt::layout::runtime_dir(&self.spt_server)
    }

    pub fn server_mods_dir(&self) -> Result<PathBuf> {
        Ok(self.server_runtime_dir()?.join("user/mods"))
    }

    pub fn server_mod_relative_path(&self, suffix: &str) -> Result<String> {
        Ok(crate::spt::layout::detect_layout(&self.spt_server)?
            .mod_path(&format!("SPT_Runtime/user/mods/{suffix}")))
    }

    pub fn client_mods_dir(&self) -> PathBuf {
        self.spt_server.join("BepInEx/plugins")
    }

    /// Writable profile target; use ProfileReader for the visible read union.
    #[allow(dead_code)] // Public library API; internal restoration uses the scoped writer.
    pub fn profiles_dir(&self) -> Result<PathBuf> {
        self.profile_write_dir(!self.legacy && self.spt_overlay().is_mounted()?)
    }

    pub(crate) fn profile_write_root(&self) -> Result<PathBuf> {
        Ok(self.profile_root_for_mount(!self.legacy && self.spt_overlay().is_mounted()?))
    }

    fn profile_root_for_mount(&self, mounted: bool) -> PathBuf {
        if self.legacy {
            self.spt_server.clone()
        } else if mounted {
            self.spt_runtime()
        } else {
            self.runtime_upper()
        }
    }

    fn profile_write_dir(&self, mounted: bool) -> Result<PathBuf> {
        let base = self.server_runtime_dir()?.join("user/profiles");
        Ok(self
            .profile_root_for_mount(mounted)
            .join(base.strip_prefix(&self.spt_server)?))
    }

    #[allow(dead_code)] // ponytail: used once spt/detect migrates
    pub fn core_json(&self) -> Result<PathBuf> {
        Ok(self
            .server_runtime_dir()?
            .join("SPT_Data/configs/core.json"))
    }

    #[allow(dead_code)] // ponytail: used once server_detect migrates fully
    pub fn http_json(&self) -> Result<PathBuf> {
        Ok(self
            .server_runtime_dir()?
            .join("SPT_Data/configs/http.json"))
    }

    #[allow(dead_code)] // ponytail: callers currently use fika::config::fika_config_path
    pub fn fika_config(&self) -> Result<PathBuf> {
        self.fika_config_for_mount(!self.legacy && self.spt_overlay().is_mounted()?)
    }

    fn fika_config_for_mount(&self, mounted: bool) -> Result<PathBuf> {
        let relative = self.server_mod_relative_path("fika-server/assets/configs/fika.jsonc")?;
        if !self.legacy && mounted {
            return Ok(self.spt_runtime().join(relative));
        }
        Ok(self.resolve_mod_file(&relative))
    }

    // -- Overlay paths --

    pub fn mod_overlay(&self) -> PathBuf {
        if self.legacy {
            self.spt_server.clone()
        } else {
            self.overlays.join("mod")
        }
    }

    #[allow(dead_code)]
    pub fn runtime_overlay(&self) -> PathBuf {
        self.overlays.join("runtime")
    }

    pub fn runtime_upper(&self) -> PathBuf {
        self.overlays.join("runtime/upper")
    }

    pub fn runtime_work(&self) -> PathBuf {
        self.overlays.join("runtime/work")
    }

    pub fn headless_overlay(&self, index: u32) -> PathBuf {
        self.overlays.join(format!("headless/client-{index}"))
    }

    pub fn headless_upper(&self, index: u32) -> PathBuf {
        self.overlays.join(format!("headless/client-{index}/upper"))
    }

    pub fn headless_work(&self, index: u32) -> PathBuf {
        self.overlays.join(format!("headless/client-{index}/work"))
    }

    #[allow(dead_code)]
    pub fn headless_wine_prefix(&self, index: u32) -> PathBuf {
        self.overlays
            .join(format!("headless/client-{index}/wine-prefix"))
    }

    // -- Runtime merge points --

    pub fn spt_runtime(&self) -> PathBuf {
        self.root.join("runtimes/spt-server")
    }

    pub fn headless_runtime(&self, index: u32) -> PathBuf {
        self.root.join(format!("runtimes/headless/client-{index}"))
    }

    // -- OverlayMount constructors --

    pub fn spt_overlay(&self) -> crate::overlay::OverlayMount {
        crate::overlay::OverlayMount {
            lower_dirs: vec![self.spt_server.clone(), self.mod_overlay()],
            upper_dir: self.runtime_upper(),
            work_dir: self.runtime_work(),
            merged_dir: self.spt_runtime(),
        }
    }

    pub fn headless_overlay_mount(&self, index: u32) -> crate::overlay::OverlayMount {
        crate::overlay::OverlayMount {
            lower_dirs: vec![self.headless_base.clone(), self.mod_overlay()],
            upper_dir: self.headless_upper(index),
            work_dir: self.headless_work(index),
            merged_dir: self.headless_runtime(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn from_root_derives_all_paths() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(dirs.root, PathBuf::from("/opt/quma"));
        assert_eq!(dirs.spt_server, PathBuf::from("/opt/quma/spt-server"));
        assert_eq!(dirs.headless_base, PathBuf::from("/opt/quma/headless"));
        assert_eq!(dirs.overlays, PathBuf::from("/opt/quma/overlays"));
    }

    #[test]
    fn data_paths_at_root() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(dirs.db_path(), PathBuf::from("/opt/quma/quartermaster.db"));
        assert_eq!(
            dirs.config_path(),
            PathBuf::from("/opt/quma/quartermaster.toml")
        );
        assert_eq!(dirs.staging_dir(), PathBuf::from("/opt/quma/.staging"));
        assert_eq!(dirs.disabled_dir(), PathBuf::from("/opt/quma/disabled"));
        assert_eq!(
            dirs.config_history_dir(),
            PathBuf::from("/opt/quma/config-history")
        );
        assert_eq!(dirs.queue_dir(), PathBuf::from("/opt/quma/queued"));
        assert_eq!(dirs.cache_dir(), PathBuf::from("/opt/quma/cache"));
        assert_eq!(dirs.log_dir(), PathBuf::from("/opt/quma/logs"));
        assert_eq!(dirs.tls_cert(), PathBuf::from("/opt/quma/quma-cert.pem"));
        assert_eq!(dirs.tls_key(), PathBuf::from("/opt/quma/quma-key.pem"));
    }

    #[test]
    fn spt_server_paths() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(
            dirs.server_mods_dir().unwrap(),
            PathBuf::from("/opt/quma/spt-server/SPT_Runtime/user/mods")
        );
        assert_eq!(
            dirs.client_mods_dir(),
            PathBuf::from("/opt/quma/spt-server/BepInEx/plugins")
        );
        assert_eq!(
            dirs.profiles_dir().unwrap(),
            PathBuf::from("/opt/quma/overlays/runtime/upper/SPT_Runtime/user/profiles")
        );
        assert_eq!(
            dirs.mod_file_path("SPT/user/mods/test"),
            PathBuf::from("/opt/quma/overlays/mod/SPT/user/mods/test")
        );
    }

    #[test]
    fn current_runtime_paths_and_fresh_default() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        assert_eq!(
            dirs.server_mods_dir().unwrap(),
            dirs.spt_server.join("SPT_Runtime/user/mods")
        );
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime")).unwrap();
        assert_eq!(
            dirs.profiles_dir().unwrap(),
            dirs.runtime_upper().join("SPT_Runtime/user/profiles")
        );
        assert_eq!(
            dirs.core_json().unwrap(),
            dirs.spt_server
                .join("SPT_Runtime/SPT_Data/configs/core.json")
        );
        assert_eq!(
            dirs.http_json().unwrap(),
            dirs.spt_server
                .join("SPT_Runtime/SPT_Data/configs/http.json")
        );
        let config_path = dirs
            .mod_overlay()
            .join("SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "{}").unwrap();
        assert_eq!(dirs.fika_config().unwrap(), config_path);
    }

    #[test]
    fn review_two_unmounted_stale_fika_config_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = "SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc";
        for root in [dirs.spt_runtime(), dirs.runtime_upper()] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        assert_eq!(
            dirs.fika_config().unwrap(),
            dirs.runtime_upper().join(relative)
        );
    }

    #[test]
    fn live_fika_config_uses_merged_view_not_backing_upper() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = "SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc";
        for root in [dirs.spt_runtime(), dirs.runtime_upper(), dirs.mod_overlay()] {
            let config = root.join(relative);
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(config, "{}").unwrap();
        }
        assert_eq!(
            dirs.fika_config_for_mount(true).unwrap(),
            dirs.spt_runtime().join(relative)
        );
        std::fs::remove_file(dirs.spt_runtime().join(relative)).unwrap();
        assert_eq!(
            dirs.fika_config().unwrap(),
            dirs.runtime_upper().join(relative)
        );
    }

    #[test]
    fn review_regression_unmounted_profile_write_target_is_not_immutable_base() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime/user/profiles")).unwrap();
        assert_eq!(
            dirs.profiles_dir().unwrap(),
            dirs.runtime_upper().join("SPT_Runtime/user/profiles")
        );
    }

    #[test]
    fn review_regression_stale_merged_directory_is_not_a_write_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = "SPT_Runtime/user/profiles";
        std::fs::create_dir_all(dirs.spt_server.join(relative)).unwrap();
        std::fs::create_dir_all(dirs.spt_runtime().join(relative)).unwrap();
        assert_eq!(
            dirs.profiles_dir().unwrap(),
            dirs.runtime_upper().join(relative)
        );
    }

    #[test]
    fn profile_write_targets_follow_mount_state_not_directory_presence() {
        for runtime in ["SPT_Runtime", "SPT"] {
            let tmp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
            std::fs::create_dir_all(dirs.spt_server.join(runtime)).unwrap();
            let relative = format!("{runtime}/user/profiles");
            let merged = dirs.spt_runtime().join(&relative);
            let upper = dirs.runtime_upper().join(&relative);
            std::fs::create_dir_all(&merged).unwrap();
            std::fs::create_dir_all(&upper).unwrap();
            assert_eq!(dirs.profile_write_dir(true).unwrap(), merged);
            assert_eq!(dirs.profiles_dir().unwrap(), upper);
            std::fs::remove_dir(&merged).unwrap();
            assert_eq!(dirs.profiles_dir().unwrap(), upper);
            std::fs::remove_dir(&upper).unwrap();
            assert_eq!(
                dirs.profiles_dir().unwrap(),
                dirs.runtime_upper().join(relative)
            );
        }
    }

    #[test]
    fn mounted_profile_write_target_does_not_require_an_existing_profile_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        let relative = "SPT_Runtime/user/profiles";
        assert_eq!(
            dirs.profile_write_dir(true).unwrap(),
            dirs.spt_runtime().join(relative)
        );
        assert!(!dirs.spt_runtime().join(relative).exists());
    }

    #[test]
    fn overlay_paths() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(dirs.mod_overlay(), PathBuf::from("/opt/quma/overlays/mod"));
        assert_eq!(
            dirs.runtime_upper(),
            PathBuf::from("/opt/quma/overlays/runtime/upper")
        );
        assert_eq!(
            dirs.headless_overlay(1),
            PathBuf::from("/opt/quma/overlays/headless/client-1")
        );
        assert_eq!(
            dirs.headless_upper(2),
            PathBuf::from("/opt/quma/overlays/headless/client-2/upper")
        );
        assert_eq!(
            dirs.headless_wine_prefix(1),
            PathBuf::from("/opt/quma/overlays/headless/client-1/wine-prefix")
        );
    }

    #[test]
    fn runtime_merge_points() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(
            dirs.spt_runtime(),
            PathBuf::from("/opt/quma/runtimes/spt-server")
        );
        assert_eq!(
            dirs.headless_runtime(1),
            PathBuf::from("/opt/quma/runtimes/headless/client-1")
        );
    }

    #[test]
    fn mod_file_path_routes_to_overlay() {
        let dirs = QumaDirs::from_root(PathBuf::from("/opt/quma"));
        assert_eq!(
            dirs.mod_file_path("SPT/user/mods/TestMod/package.json"),
            PathBuf::from("/opt/quma/overlays/mod/SPT/user/mods/TestMod/package.json")
        );
    }

    #[test]
    fn mod_file_path_legacy_routes_to_spt_server() {
        let dirs = QumaDirs::from_legacy(PathBuf::from("/home/user/spt-server"));
        assert_eq!(
            dirs.mod_file_path("SPT/user/mods/TestMod/package.json"),
            PathBuf::from("/home/user/spt-server/SPT/user/mods/TestMod/package.json")
        );
    }

    #[test]
    fn legacy_mode_points_spt_server_at_root() {
        let dirs = QumaDirs::from_legacy(PathBuf::from("/home/user/spt-server"));
        assert_eq!(dirs.root, PathBuf::from("/home/user/spt-server"));
        assert_eq!(dirs.spt_server, PathBuf::from("/home/user/spt-server"));
        assert!(dirs.headless_base.as_os_str().is_empty());
        assert!(dirs.overlays.as_os_str().is_empty());
        assert_eq!(
            dirs.db_path(),
            PathBuf::from("/home/user/spt-server/quartermaster.db")
        );
        assert_eq!(
            dirs.server_mods_dir().unwrap(),
            PathBuf::from("/home/user/spt-server/SPT_Runtime/user/mods")
        );
    }

    #[test]
    fn nested_quma_detection_rejects_ambiguous_runtime_markers() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("quartermaster.toml"), "").unwrap();
        for runtime in ["SPT_Runtime", "SPT"] {
            let path = tmp.path().join("spt-server").join(runtime);
            std::fs::create_dir_all(path.join("SPT_Data/configs")).unwrap();
            std::fs::create_dir_all(path.join("user/mods")).unwrap();
            std::fs::write(path.join("SPT.Server.deps.json"), "{}").unwrap();
            std::fs::write(path.join("SPT_Data/configs/core.json"), "{}").unwrap();
        }
        assert!(QumaDirs::detect(Some(tmp.path()), None).is_err());
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        assert!(dirs.server_runtime_dir().is_err());
        assert!(dirs.server_mods_dir().is_err());
        assert!(dirs.profiles_dir().is_err());
        assert!(dirs.core_json().is_err());
        assert!(dirs.http_json().is_err());
        assert!(dirs.fika_config().is_err());
        assert!(dirs.server_mod_relative_path("fika-server").is_err());
    }

    #[test]
    fn legacy_data_paths_match_old_layout() {
        let dirs = QumaDirs::from_legacy(PathBuf::from("/home/user/spt-server"));
        assert_eq!(
            dirs.staging_dir(),
            PathBuf::from("/home/user/spt-server/quartermaster/.staging")
        );
        assert_eq!(
            dirs.disabled_dir(),
            PathBuf::from("/home/user/spt-server/quartermaster/disabled")
        );
        assert_eq!(
            dirs.config_history_dir(),
            PathBuf::from("/home/user/spt-server/quartermaster/config-history")
        );
        assert_eq!(
            dirs.queue_dir(),
            PathBuf::from("/home/user/spt-server/.quartermaster/queued")
        );
        assert_eq!(
            dirs.cache_dir(),
            PathBuf::from("/home/user/spt-server/quartermaster-cache")
        );
        assert_eq!(
            dirs.backup_dir("backups"),
            PathBuf::from("/home/user/spt-server/quartermaster/backups")
        );
        assert_eq!(
            dirs.backup_dir("quartermaster/backups"),
            PathBuf::from("/home/user/spt-server/quartermaster/backups")
        );
    }

    #[test]
    fn validate_spt_dir_works_with_spt_server_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());
        std::fs::create_dir_all(dirs.spt_server.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(dirs.spt_server.join("SPT/user/mods")).unwrap();
        std::fs::write(dirs.spt_server.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(dirs.spt_server.join("SPT/SPT_Data/configs/core.json"), "{}").unwrap();

        assert!(crate::spt::detect::validate_spt_dir(&dirs.spt_server).is_ok());
    }

    #[test]
    fn detect_new_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("quartermaster.toml"), "").unwrap();
        let spt = root.join("spt-server");
        std::fs::create_dir_all(spt.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(spt.join("SPT/user/mods")).unwrap();
        std::fs::write(spt.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(spt.join("SPT/SPT_Data/configs/core.json"), "{}").unwrap();

        let dirs = QumaDirs::detect(Some(root), None).unwrap();
        assert!(!dirs.is_legacy());
        assert_eq!(dirs.spt_server, spt);
    }

    #[test]
    fn detect_legacy_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(root.join("SPT/user/mods")).unwrap();
        std::fs::write(root.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(root.join("SPT/SPT_Data/configs/core.json"), "{}").unwrap();

        let dirs = QumaDirs::detect(Some(root), None).unwrap();
        assert!(dirs.is_legacy());
        assert_eq!(dirs.spt_server, root.to_path_buf());
    }

    #[test]
    fn detect_env_var_quma_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("quartermaster.toml"), "").unwrap();
        let spt = root.join("spt-server");
        std::fs::create_dir_all(spt.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(spt.join("SPT/user/mods")).unwrap();
        std::fs::write(spt.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(spt.join("SPT/SPT_Data/configs/core.json"), "{}").unwrap();

        temp_env::with_vars(
            [
                ("QUMA_DIR", Some(root.to_str().unwrap())),
                ("QUMA_SPT_DIR", None),
            ],
            || {
                let dirs = QumaDirs::detect(None, None).unwrap();
                assert!(!dirs.is_legacy());
                assert_eq!(dirs.root, root.to_path_buf());
            },
        );
    }

    #[test]
    fn resolve_mod_file_prefers_runtime_upper() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_path_buf());

        let rel = "SPT/user/mods/fika-server/assets/configs/fika.jsonc";

        // No file anywhere → falls back to mod overlay path
        assert_eq!(dirs.resolve_mod_file(rel), dirs.mod_overlay().join(rel));

        // File in spt_server only
        let base_path = dirs.spt_server.join(rel);
        std::fs::create_dir_all(base_path.parent().unwrap()).unwrap();
        std::fs::write(&base_path, "base").unwrap();
        assert_eq!(dirs.resolve_mod_file(rel), base_path);

        // File in mod overlay (shadows spt_server)
        let overlay_path = dirs.mod_overlay().join(rel);
        std::fs::create_dir_all(overlay_path.parent().unwrap()).unwrap();
        std::fs::write(&overlay_path, "overlay").unwrap();
        assert_eq!(dirs.resolve_mod_file(rel), overlay_path);

        // File in runtime upper (shadows both)
        let runtime_path = dirs.runtime_upper().join(rel);
        std::fs::create_dir_all(runtime_path.parent().unwrap()).unwrap();
        std::fs::write(&runtime_path, "runtime").unwrap();
        assert_eq!(dirs.resolve_mod_file(rel), runtime_path);
    }

    #[test]
    fn resolve_mod_file_legacy_always_spt_server() {
        let dirs = QumaDirs::from_legacy(PathBuf::from("/home/user/spt-server"));
        assert_eq!(
            dirs.resolve_mod_file("SPT/user/mods/test/config.json"),
            PathBuf::from("/home/user/spt-server/SPT/user/mods/test/config.json")
        );
    }

    #[test]
    fn detect_deprecated_env_var() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::create_dir_all(root.join("SPT/user/mods")).unwrap();
        std::fs::write(root.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::write(root.join("SPT/SPT_Data/configs/core.json"), "{}").unwrap();

        temp_env::with_vars(
            [
                ("QUMA_SPT_DIR", Some(root.to_str().unwrap())),
                ("QUMA_DIR", None),
            ],
            || {
                let dirs = QumaDirs::detect(None, None).unwrap();
                assert!(dirs.is_legacy());
            },
        );
    }
}
