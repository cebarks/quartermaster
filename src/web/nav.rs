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
    #[allow(dead_code)] // ponytail: used in later tasks
    pub has_configs: bool,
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
            has_configs,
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
                    link("Setup", "/quma/setup", "setup"),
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
                    link("Notes", "/quma/notes", "notes"),
                ],
            },
        ];

        if self.has_configs && user.has_permission(Permission::ModsConfigEdit) {
            sections[0]
                .links
                .push(link("Configs", "/quma/configs", "configs"));
        }

        let mut manage = Vec::new();
        if user.has_permission(Permission::QueueManage) {
            manage.push(link("Queue", "/quma/mods#queue", "queue"));
        }
        if user.has_permission(Permission::UsersManage) {
            manage.push(link("Users & invites", "/quma/admin", "admin"));
        }
        if user.has_permission(Permission::ServerLogs) {
            manage.push(link("Logs", "/quma/logs", "logs"));
        }
        if user.has_permission(Permission::ServerMetrics) {
            manage.push(link("Metrics", "/quma/metrics", "metrics"));
        }
        if user.has_permission(Permission::SettingsManage) {
            manage.push(link("Settings", "/quma/settings", "settings"));
            manage.push(link("Backups", "/quma/admin/backups", "backups"));
        }
        if self.convoy_enabled && user.has_permission(Permission::ConvoyManage) {
            manage.push(link("Convoy", "/quma/convoy", "convoy"));
        }
        if self.svm_installed
            && (user.has_permission(Permission::SettingsManage)
                || user.has_permission(Permission::SvmEdit))
        {
            manage.push(link("SVM config", "/quma/svm", "svm"));
        }
        if self.fika_installed && user.has_permission(Permission::SettingsManage) {
            manage.push(link("Headless", "/quma/headless", "headless"));
        }
        if self.fika_installed && user.has_permission(Permission::SettingsManage) {
            manage.push(link("Fika config", "/quma/settings/fika", "fika_settings"));
        }
        if self.fika_installed && user.has_permission(Permission::ItemsGive) {
            manage.push(link("Give items", "/quma/give-items", "give_items"));
        }
        if !manage.is_empty() {
            sections.push(NavSection {
                label: "Manage server",
                links: manage,
            });
        }

        sections
    }
}
