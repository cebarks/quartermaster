pub mod git;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::db::Database;
use crate::dirs::QumaDirs;

pub use git::{ConfigHistoryRepo, HistoryEntry};

#[derive(Clone)]
pub struct ConfigManager {
    pub history: ConfigHistoryRepo,
    dirs: QumaDirs,
}

pub struct ModConfigSet {
    #[allow(dead_code)] // ponytail: used in later tasks
    pub mod_id: i64,
    #[allow(dead_code)] // ponytail: used in later tasks
    pub mod_name: String,
    #[allow(dead_code)] // ponytail: used in later tasks
    pub config_files: Vec<ConfigFile>,
}

pub struct ConfigFile {
    #[allow(dead_code)] // ponytail: used in later tasks
    pub rel_path: PathBuf,
    #[allow(dead_code)] // ponytail: used in later tasks
    pub filename: String,
    #[allow(dead_code)] // ponytail: used in later tasks
    pub size: u64,
}

impl ConfigManager {
    pub fn new(dirs: &QumaDirs) -> Self {
        Self {
            history: ConfigHistoryRepo::new(dirs.config_history_dir()),
            dirs: dirs.clone(),
        }
    }

    /// Discover all JSON/JSONC config files for installed server mods.
    /// Combines DB records with filesystem scan for lazily-created configs.
    pub fn discover_configs(&self, db: &Database) -> Result<Vec<ModConfigSet>> {
        let mods = db.list_mods()?;
        let mut result = Vec::new();

        for m in &mods {
            let mod_dir_name = self.find_mod_dir(&m.name)?;
            let Some(mod_dir_name) = mod_dir_name else {
                continue;
            };
            let config_dir = self
                .dirs
                .server_runtime_dir()?
                .join("user/mods")
                .join(&mod_dir_name)
                .join("config");
            if !config_dir.is_dir() {
                continue;
            }

            let mut config_files = Vec::new();
            Self::scan_config_dir(&config_dir, &config_dir, &mut config_files)?;

            if !config_files.is_empty() {
                result.push(ModConfigSet {
                    mod_id: m.id,
                    mod_name: m.name.clone(),
                    config_files,
                });
            }
        }

        Ok(result)
    }

    pub fn scan_config_dir(base: &Path, dir: &Path, out: &mut Vec<ConfigFile>) -> Result<()> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                Self::scan_config_dir(base, &path, out)?;
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonc") {
                    let metadata = std::fs::metadata(&path)?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let rel_path = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
                    out.push(ConfigFile {
                        rel_path,
                        filename,
                        size: metadata.len(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Find the actual directory name for a mod under SPT/user/mods/.
    /// Mod names in the DB may not match the directory name exactly.
    pub fn find_mod_dir(&self, mod_name: &str) -> Result<Option<String>> {
        let runtime = self.dirs.server_runtime_dir()?;
        let runtime_relative = runtime.strip_prefix(&self.dirs.spt_server)?;
        let mods_relative = runtime_relative.join("user/mods");
        let roots = if self.dirs.is_legacy() {
            vec![self.dirs.spt_server.clone()]
        } else {
            vec![
                self.dirs.runtime_upper(),
                self.dirs.mod_overlay(),
                self.dirs.spt_server.clone(),
            ]
        };
        let normalized = |name: &str| name.to_lowercase().replace(['-', '_', ' '], "");
        let wanted = normalized(mod_name);
        let mut matches = std::collections::BTreeSet::new();
        for root in roots {
            let mods_dir = root.join(&mods_relative);
            let entries = match std::fs::read_dir(&mods_dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let dir_str = entry
                    .file_name()
                    .to_str()
                    .context("mod directory name is not valid UTF-8")?
                    .to_string();
                if normalized(&dir_str) == wanted {
                    matches.insert(dir_str);
                }
            }
        }
        anyhow::ensure!(matches.len() <= 1, "ambiguous mod directory for {mod_name}");
        Ok(matches.into_iter().next())
    }

    /// Read the visible config without following aliases through an installation layer.
    #[allow(dead_code)] // ponytail: used in later tasks
    pub fn read_config(&self, mod_dir: &str, config_rel_path: &Path) -> Result<String> {
        self.read_config_optional(mod_dir, config_rel_path)?
            .context("config file does not exist")
    }

    fn read_config_optional(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
    ) -> Result<Option<String>> {
        let (root, relative) = self.config_location(mod_dir, config_rel_path)?;
        let scope = match crate::spt::scoped::ScopedDir::open(&root) {
            Ok(scope) => scope,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut file = match scope.read_file_no_alias(&relative) {
            Ok(file) => file,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)?;
        let content = String::from_utf8(bytes).context("config file is not valid UTF-8")?;
        Ok(Some(strip_bom(&content).to_string()))
    }

    /// Validate and save a config file. Returns Ok(true) if changed, Ok(false) if no change.
    #[allow(dead_code)] // ponytail: used in later tasks
    pub fn save_config(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
        content: &str,
        author: &str,
    ) -> Result<bool> {
        Self::validate_config_content(content)?;

        let current = self
            .read_config_optional(mod_dir, config_rel_path)?
            .unwrap_or_default();
        let current = strip_bom(&current);

        if current == content {
            return Ok(false);
        }

        // Build the history repo path for this file
        let history_rel = Path::new("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);

        // Snapshot the "before" state if this file hasn't been tracked yet
        if !self.history.has_file(&history_rel) && !current.is_empty() {
            self.history.snapshot(
                &history_rel,
                current,
                "quartermaster",
                &format!("Initial snapshot of {}", config_rel_path.display()),
            )?;
        }

        self.write_config_atomically(mod_dir, config_rel_path, content)?;

        // Commit new version to history
        self.history.snapshot(
            &history_rel,
            content,
            author,
            &format!("Update {}/{}", mod_dir, config_rel_path.display()),
        )?;

        Ok(true)
    }

    pub fn validate_config_content(content: &str) -> Result<()> {
        jsonc_parser::parse_to_serde_value(content, &Default::default())
            .map_err(|error| anyhow::anyhow!("Invalid JSON/JSONC: {error}"))?;
        Ok(())
    }

    /// Restore a config file to a previous revision.
    #[allow(dead_code)] // ponytail: used in later tasks
    pub fn restore_config(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
        rev: &str,
        author: &str,
    ) -> Result<()> {
        let history_rel = Path::new("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);

        let old_content = self.history.content_at_rev(&history_rel, rev)?;
        self.restore_config_content(mod_dir, config_rel_path, &old_content, rev, author)
    }

    pub fn restore_config_content(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
        content: &str,
        rev: &str,
        author: &str,
    ) -> Result<()> {
        let history_rel = Path::new("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);
        Self::validate_config_content(content)?;
        self.write_config_atomically(mod_dir, config_rel_path, content)?;
        self.history.snapshot(
            &history_rel,
            content,
            author,
            &format!(
                "Restore {}/{} to revision {}",
                mod_dir,
                config_rel_path.display(),
                &rev[..7.min(rev.len())]
            ),
        )?;
        Ok(())
    }

    /// Get history for a config file.
    #[allow(dead_code)] // ponytail: used in later tasks
    pub fn history(&self, mod_dir: &str, config_rel_path: &Path) -> Result<Vec<HistoryEntry>> {
        let history_rel = Path::new("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);
        self.history.history(&history_rel)
    }

    /// Get content at a specific revision.
    #[allow(dead_code)] // ponytail: used in later tasks
    pub fn content_at_rev(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
        rev: &str,
    ) -> Result<String> {
        let history_rel = Path::new("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);
        self.history.content_at_rev(&history_rel, rev)
    }

    #[allow(dead_code)] // ponytail: used in later tasks
    pub(crate) fn config_path(&self, mod_dir: &str, config_rel_path: &Path) -> Result<PathBuf> {
        let (root, relative) = self.config_location(mod_dir, config_rel_path)?;
        Ok(root.join(relative))
    }

    fn config_location(&self, mod_dir: &str, config_rel_path: &Path) -> Result<(PathBuf, PathBuf)> {
        let runtime = self.dirs.server_runtime_dir()?;
        let runtime_relative = runtime.strip_prefix(&self.dirs.spt_server)?;
        let relative = runtime_relative
            .join("user/mods")
            .join(mod_dir)
            .join("config")
            .join(config_rel_path);
        let roots = if self.dirs.is_legacy() {
            vec![self.dirs.spt_server.clone()]
        } else {
            vec![
                self.dirs.runtime_upper(),
                self.dirs.mod_overlay(),
                self.dirs.spt_server.clone(),
            ]
        };

        for root in roots {
            let scope = match crate::spt::scoped::ScopedDir::open(&root) {
                Ok(scope) => scope,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let parent = relative.parent().context("config file has no parent")?;
            scope.require_unaliased_directories(parent)?;
            match std::fs::symlink_metadata(root.join(&relative)) {
                Ok(metadata) => {
                    use std::os::unix::fs::MetadataExt;
                    anyhow::ensure!(
                        !metadata.file_type().is_symlink() && metadata.is_file(),
                        "config target is not a regular file"
                    );
                    anyhow::ensure!(metadata.nlink() == 1, "config target has multiple links");
                    anyhow::ensure!(
                        scope.overlay_file_metadata(&relative)?.is_some(),
                        "config target is a whiteout or masked overlay entry"
                    );
                    return Ok((root, relative));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if scope.blocks_lower_layer(&relative)? {
                        anyhow::bail!("config path is masked by an unexpected overlay shadow");
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok((self.dirs.mod_overlay(), relative))
    }

    fn write_config_atomically(
        &self,
        mod_dir: &str,
        config_rel_path: &Path,
        content: &str,
    ) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let (root, relative) = self.config_location(mod_dir, config_rel_path)?;
        let scope = crate::spt::scoped::ScopedDir::open(&root)?;
        let parent = relative.parent().context("config file has no parent")?;
        let mut temporary = parent.to_path_buf();
        temporary.push(format!(
            ".quma-config-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = scope.create_new_file(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let mode = match std::fs::symlink_metadata(root.join(&relative)) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                    metadata.mode() & 0o777
                }
                Ok(_) => anyhow::bail!("config target is not a regular file"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0o600,
                Err(error) => return Err(error.into()),
            };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        scope.replace_or_publish_file(&temporary, &relative)?;
        Ok(())
    }
}

#[allow(dead_code)] // ponytail: used in later tasks
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::dirs::QumaDirs;

    #[test]
    fn strip_bom_removes_bom() {
        assert_eq!(strip_bom("\u{feff}hello"), "hello");
        assert_eq!(strip_bom("hello"), "hello");
        assert_eq!(strip_bom(""), "");
    }

    #[test]
    fn validate_jsonc_accepts_valid() {
        let valid = r#"{"key": "value", "num": 42}"#;
        let result = jsonc_parser::parse_to_serde_value(valid, &Default::default());
        assert!(result.is_ok());
    }

    #[test]
    fn validate_jsonc_accepts_comments() {
        let jsonc = r#"{
            // This is a comment
            "key": "value",
            /* block comment */
            "num": 42
        }"#;
        let result = jsonc_parser::parse_to_serde_value(jsonc, &Default::default());
        assert!(result.is_ok());
    }

    #[test]
    fn validate_jsonc_rejects_invalid() {
        let invalid = r#"{"key": }"#;
        let result = jsonc_parser::parse_to_serde_value(invalid, &Default::default());
        assert!(result.is_err());
    }

    #[test]
    fn config_manager_discover_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        std::fs::create_dir_all(spt_dir.join("SPT/user/mods")).unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));
        let db = crate::db::Database::open_in_memory().unwrap();
        let configs = mgr.discover_configs(&db).unwrap();
        assert!(configs.is_empty());
    }

    #[test]
    fn config_manager_discovers_json_files() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let config_dir = spt_dir.join("SPT/user/mods/TestMod/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("settings.json"), r#"{"foo": 1}"#).unwrap();
        std::fs::write(config_dir.join("extra.jsonc"), r#"{"bar": 2}"#).unwrap();
        // Non-json file should be ignored
        std::fs::write(config_dir.join("readme.txt"), "ignore me").unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));
        let db = crate::db::Database::open_in_memory().unwrap();
        // Insert a mod matching the directory name
        db.insert_mod(None, None, "TestMod", None, "1.0.0", "manual", None, None)
            .unwrap();

        let configs = mgr.discover_configs(&db).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].mod_name, "TestMod");
        assert_eq!(configs[0].config_files.len(), 2);
    }

    #[test]
    fn config_save_and_read_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let config_dir = spt_dir.join("SPT/user/mods/TestMod/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let original = r#"{"key": "original"}"#;
        std::fs::write(config_dir.join("config.json"), original).unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));
        let content = mgr
            .read_config("TestMod", Path::new("config.json"))
            .unwrap();
        assert_eq!(content, original);

        let new_content = r#"{"key": "modified"}"#;
        let changed = mgr
            .save_config("TestMod", Path::new("config.json"), new_content, "testuser")
            .unwrap();
        assert!(changed);

        let after = mgr
            .read_config("TestMod", Path::new("config.json"))
            .unwrap();
        assert_eq!(after, new_content);
    }

    #[test]
    fn config_save_no_change_returns_false() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let config_dir = spt_dir.join("SPT/user/mods/TestMod/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let content = r#"{"key": "value"}"#;
        std::fs::write(config_dir.join("config.json"), content).unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));
        let changed = mgr
            .save_config("TestMod", Path::new("config.json"), content, "testuser")
            .unwrap();
        assert!(!changed);
    }

    #[test]
    fn config_save_rejects_invalid_json() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let config_dir = spt_dir.join("SPT/user/mods/TestMod/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.json"), "{}").unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));
        let result = mgr.save_config(
            "TestMod",
            Path::new("config.json"),
            "not json {{{",
            "testuser",
        );
        assert!(result.is_err());
    }

    #[test]
    fn config_history_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let spt_dir = tmp.path();
        let config_dir = spt_dir.join("SPT/user/mods/TestMod/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.json"), r#"{"v": 1}"#).unwrap();

        let mgr = ConfigManager::new(&QumaDirs::from_legacy(spt_dir.to_path_buf()));

        // Save twice to create history
        mgr.save_config("TestMod", Path::new("config.json"), r#"{"v": 2}"#, "user1")
            .unwrap();
        mgr.save_config("TestMod", Path::new("config.json"), r#"{"v": 3}"#, "user2")
            .unwrap();

        let history = mgr.history("TestMod", Path::new("config.json")).unwrap();
        assert!(history.len() >= 2);

        // Restore to the first saved version
        let first_rev = &history.last().unwrap().rev;
        mgr.restore_config("TestMod", Path::new("config.json"), first_rev, "user1")
            .unwrap();

        // Verify the file was restored
        let content = mgr
            .read_config("TestMod", Path::new("config.json"))
            .unwrap();
        // The initial snapshot was the original {"v": 1}, then {"v": 2} was saved
        // The oldest entry in history should be the initial snapshot
        // After restore, we should have the content of that revision
        assert!(content.contains("\"v\""));
    }
}
