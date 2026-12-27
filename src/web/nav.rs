use crate::db::rbac::Permission;
use crate::web::auth::SessionUser;
use crate::web::state::AppState;

/// An authorized destination rendered in the signed-in navigation sidebar.
pub struct NavLink {
    pub label: &'static str,
    pub href: String,
    pub current: bool,
}

/// A named sidebar group containing only destinations the current user can open.
pub struct NavSection {
    pub label: &'static str,
    pub links: Vec<NavLink>,
}

/// Shared nav bar context — bundles the feature-detection booleans that every
/// full-page template needs for rendering the navigation sidebar.
pub struct NavContext {
    pub fika_installed: bool,
    pub convoy_enabled: bool,
    pub svm_installed: bool,
    pub svm_readable: bool,
    pub has_configs: bool,
    pub headless_configured: bool,
}

impl NavContext {
    /// Build a `NavContext` from the current `AppState`.
    pub fn from_state(state: &AppState) -> Self {
        let convoy_enabled = state.config().convoy.as_ref().is_some_and(|c| c.enabled);
        let has_configs = state
            .config_mgmt
            .discover_configs(&state.db.lock())
            .map(|c| !c.is_empty())
            .unwrap_or(false);
        Self {
            fika_installed: state.fika_installed,
            convoy_enabled,
            svm_installed: state.is_svm_installed(),
            svm_readable: state
                .svm
                .read()
                .as_ref()
                .is_some_and(|svm| !svm.active_preset_name().is_empty()),
            has_configs,
            headless_configured: state.fika_installed && state.config().headless.is_some(),
        }
    }

    /// Build the signed-in sidebar from route-specific permissions and feature flags.
    pub fn sections(&self, user: &SessionUser, active: &str) -> Vec<NavSection> {
        let link = |label: &'static str, href: &str, route: &str| NavLink {
            label,
            href: href.to_string(),
            current: active == route,
        };

        let mut sections = vec![
            NavSection {
                label: "Workspace",
                links: vec![
                    link("Overview", "/quma/", "dashboard"),
                    link("Mods", "/quma/mods", "mods"),
                ],
            },
            NavSection {
                label: "Play",
                links: vec![
                    link(
                        "My profile",
                        &format!("/quma/profiles/{}", user.username),
                        "profile",
                    ),
                    link("Raid stats", "/quma/stats", "stats"),
                    link("Player setup", "/quma/setup", "setup"),
                    link("Notes", "/quma/notes", "notes"),
                ],
            },
        ];

        if user.has_permission(Permission::QueueManage) {
            sections[0]
                .links
                .push(link("Staged changes", "/quma/mods?tab=staged", "queue"));
        }

        let mut server = Vec::new();
        if user.has_permission(Permission::ServerControl) {
            server.push(link("Runtime controls", "/quma/#server-status", "server"));
        }
        if user.has_permission(Permission::ServerLogs) {
            server.push(link("Logs", "/quma/logs", "logs"));
        }
        if user.has_permission(Permission::ServerMetrics) {
            server.push(link("Metrics", "/quma/metrics", "metrics"));
        }
        if self.headless_configured && user.has_permission(Permission::SettingsManage) {
            server.push(link("Headless", "/quma/headless", "headless"));
        }
        if user.has_permission(Permission::SettingsManage) {
            server.push(link("Backups", "/quma/admin/backups", "backups"));
        }

        let mut configuration = Vec::new();
        if self.has_configs {
            configuration.push(link("Mod configs", "/quma/configs", "configs"));
        }
        if self.fika_installed && user.has_permission(Permission::SettingsManage) {
            configuration.push(link("Fika config", "/quma/settings/fika", "fika_settings"));
        }
        if self.svm_installed && user.has_permission(Permission::SvmEdit) {
            configuration.push(link("SVM config", "/quma/svm", "svm"));
        } else if self.svm_readable {
            configuration.push(link("SVM config", "/quma/svm/view", "svm"));
        }
        if self.convoy_enabled && user.has_permission(Permission::ConvoyManage) {
            configuration.push(link("Convoy", "/quma/convoy", "convoy"));
        }

        let mut users = Vec::new();
        if user.has_permission(Permission::UsersManage) {
            users.push(link("Users & invites", "/quma/admin", "admin"));
        }
        if self.fika_installed && user.has_permission(Permission::ItemsGive) {
            users.push(link("Give items", "/quma/give-items", "give_items"));
        }
        let settings = if user.has_permission(Permission::SettingsManage) {
            vec![link("Settings", "/quma/settings", "settings")]
        } else {
            Vec::new()
        };
        for (label, links) in [
            ("Server", server),
            ("Configuration", configuration),
            ("Users & invites", users),
            ("Settings", settings),
        ] {
            if !links.is_empty() {
                sections.push(NavSection { label, links });
            }
        }

        sections
    }
}
