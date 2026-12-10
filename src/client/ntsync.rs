//! Reconciliation of the NTSync device mapping on already-created containers.
//!
//! Podman persists a container's device mappings when the container is created and
//! never refreshes them afterwards. The character device behind `/dev/ntsync` is
//! allocated dynamically, so a reboot (or a kernel update that changes module load
//! order) can leave an existing container bound to an unrelated device node that
//! happens to hold the recorded host path. Wine then opens the wrong device and the
//! headless client exits during startup, which is invisible from the host apart from
//! a crash loop.
//!
//! Comparison is by kernel device identity (`st_rdev`) rather than by path string, so
//! a recorded path that resolves to the same device is accepted and a recorded path
//! that resolves elsewhere is treated as stale.

use bollard::models::{ContainerInspectResponse, DeviceMapping};
use std::fmt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

/// Host path of the NTSync character device.
pub const HOST_PATH: &str = "/dev/ntsync";

/// Path NTSync is exposed at inside a headless container.
pub const CONTAINER_PATH: &str = "/dev/ntsync";

/// Kernel identity of a device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceId {
    pub major: u32,
    pub minor: u32,
}

impl DeviceId {
    /// Decode a kernel `dev_t` using glibc's `major()`/`minor()` layout.
    pub fn from_rdev(rdev: u64) -> Self {
        Self {
            major: ((((rdev >> 8) & 0xfff) | ((rdev >> 32) & 0xffff_f000)) & 0xffff_ffff) as u32,
            minor: (((rdev & 0xff) | ((rdev >> 12) & 0xffff_ff00)) & 0xffff_ffff) as u32,
        }
    }

    /// Identity of the device node at `path`, or `None` when it is missing or is not a
    /// device node at all.
    pub fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let kind = meta.file_type();
        if !kind.is_char_device() && !kind.is_block_device() {
            return None;
        }
        Some(Self::from_rdev(meta.rdev()))
    }

    /// Live host NTSync identity, if the host provides one.
    pub fn live_ntsync() -> Option<Self> {
        Self::of(Path::new(HOST_PATH))
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "major {}, minor {}", self.major, self.minor)
    }
}

/// Why an existing container's NTSync mapping no longer matches what we want.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drift {
    /// The container has no NTSync mapping, but the host now provides the device.
    Missing,
    /// The container records a host path that is not the live NTSync device.
    Stale { host_path: String, reason: String },
    /// The container maps NTSync, but configuration no longer asks for it.
    Unwanted,
}

impl fmt::Display for Drift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Drift::Missing => write!(f, "no {CONTAINER_PATH} device mapping"),
            Drift::Stale { host_path, reason } => {
                write!(f, "{CONTAINER_PATH} maps {host_path} ({reason})")
            }
            Drift::Unwanted => write!(f, "{CONTAINER_PATH} mapped while NTSync is disabled"),
        }
    }
}

/// The container's NTSync device mapping, if it has one.
fn ntsync_mapping(inspect: &ContainerInspectResponse) -> Option<&DeviceMapping> {
    inspect
        .host_config
        .as_ref()
        .and_then(|hc| hc.devices.as_ref())?
        .iter()
        .find(|device| device.path_in_container.as_deref() == Some(CONTAINER_PATH))
}

/// Whether an existing container's NTSync mapping must be recreated.
///
/// `live` is the host's current NTSync identity. A `None` here means the host has no
/// NTSync device: an existing mapping is then left alone, because recreating would
/// silently drop the device and change client performance rather than repair it.
/// Callers report the missing device separately.
pub fn drift(
    inspect: &ContainerInspectResponse,
    config_ntsync: bool,
    live: Option<DeviceId>,
) -> Option<Drift> {
    drift_with(inspect, config_ntsync, live, DeviceId::of)
}

/// `drift` with the host-path resolver injected, so the decision is testable without
/// a real NTSync device.
pub fn drift_with(
    inspect: &ContainerInspectResponse,
    config_ntsync: bool,
    live: Option<DeviceId>,
    resolve: impl Fn(&Path) -> Option<DeviceId>,
) -> Option<Drift> {
    let mapping = ntsync_mapping(inspect);

    if !config_ntsync {
        // Config turned NTSync off; the mapping is no longer wanted. The host device
        // is irrelevant here, since dropping the mapping cannot make things worse.
        return mapping.map(|_| Drift::Unwanted);
    }

    let live = live?;

    let Some(mapping) = mapping else {
        return Some(Drift::Missing);
    };

    let Some(host_path) = mapping.path_on_host.as_deref() else {
        // Podman records a host path for every device it creates. Without one there is
        // nothing to prove stale, so leave the container alone rather than churn it.
        return None;
    };

    match resolve(Path::new(host_path)) {
        Some(id) if id == live => None,
        Some(id) => Some(Drift::Stale {
            host_path: host_path.to_string(),
            reason: format!("host device is {id}, expected {live}"),
        }),
        None => Some(Drift::Stale {
            host_path: host_path.to_string(),
            reason: "host path is missing or is not a device node".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NTSYNC: DeviceId = DeviceId {
        major: 10,
        minor: 263,
    };
    const NVME_FABRICS: DeviceId = DeviceId {
        major: 10,
        minor: 264,
    };

    fn inspect_with(devices: serde_json::Value) -> ContainerInspectResponse {
        serde_json::from_value(serde_json::json!({
            "Name": "/fika-headless-1",
            "HostConfig": { "Devices": devices }
        }))
        .unwrap()
    }

    fn mapping(host: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "PathOnHost": host,
            "PathInContainer": CONTAINER_PATH,
            "CgroupPermissions": "rwm",
        })
    }

    /// Resolve only the two device nodes a test can name, like a host after a reboot.
    fn resolver(path: &Path) -> Option<DeviceId> {
        match path.to_str()? {
            HOST_PATH => Some(NTSYNC),
            "/dev/nvme-fabrics" => Some(NVME_FABRICS),
            _ => None,
        }
    }

    #[test]
    fn decodes_kernel_device_numbers() {
        // makedev(10, 263) and makedev(10, 264) as the kernel packs them into dev_t.
        assert_eq!(DeviceId::from_rdev(0x0010_0a07), NTSYNC);
        assert_eq!(DeviceId::from_rdev(0x0010_0a08), NVME_FABRICS);
    }

    #[test]
    fn correct_mapping_is_not_drift() {
        let inspect = inspect_with(serde_json::json!([mapping(Some(HOST_PATH))]));
        assert_eq!(
            drift_with(&inspect, true, Some(NTSYNC), resolver),
            None,
            "a mapping that resolves to the live device is healthy"
        );
    }

    #[test]
    fn mapping_recorded_before_reboot_is_stale() {
        // The reported failure: Podman persisted /dev/nvme-fabrics as the host device.
        let inspect = inspect_with(serde_json::json!([mapping(Some("/dev/nvme-fabrics"))]));
        let drift = drift_with(&inspect, true, Some(NTSYNC), resolver);
        assert_eq!(
            drift,
            Some(Drift::Stale {
                host_path: "/dev/nvme-fabrics".to_string(),
                reason: "host device is major 10, minor 264, expected major 10, minor 263"
                    .to_string(),
            })
        );
        assert!(drift.unwrap().to_string().contains("/dev/nvme-fabrics"));
    }

    #[test]
    fn missing_mapping_is_drift_when_host_provides_device() {
        let inspect = inspect_with(serde_json::json!([]));
        assert_eq!(
            drift_with(&inspect, true, Some(NTSYNC), resolver),
            Some(Drift::Missing)
        );
    }

    #[test]
    fn absent_device_and_absent_mapping_agree() {
        let inspect = inspect_with(serde_json::json!([]));
        assert_eq!(drift_with(&inspect, true, None, resolver), None);
    }

    #[test]
    fn host_device_gone_does_not_drop_existing_mapping() {
        // Recreating here would silently remove NTSync instead of repairing it.
        let inspect = inspect_with(serde_json::json!([mapping(Some(HOST_PATH))]));
        assert_eq!(drift_with(&inspect, true, None, resolver), None);
    }

    #[test]
    fn recorded_path_that_vanished_is_stale() {
        let inspect = inspect_with(serde_json::json!([mapping(Some("/dev/removed"))]));
        assert_eq!(
            drift_with(&inspect, true, Some(NTSYNC), resolver),
            Some(Drift::Stale {
                host_path: "/dev/removed".to_string(),
                reason: "host path is missing or is not a device node".to_string(),
            })
        );
    }

    #[test]
    fn unrecorded_host_path_is_left_alone() {
        let inspect = inspect_with(serde_json::json!([mapping(None)]));
        assert_eq!(drift_with(&inspect, true, Some(NTSYNC), resolver), None);
    }

    #[test]
    fn disabled_config_reclaims_existing_mapping() {
        let inspect = inspect_with(serde_json::json!([mapping(Some(HOST_PATH))]));
        assert_eq!(
            drift_with(&inspect, false, Some(NTSYNC), resolver),
            Some(Drift::Unwanted)
        );
    }

    #[test]
    fn disabled_config_without_mapping_is_clean() {
        let inspect = inspect_with(serde_json::json!([]));
        assert_eq!(drift_with(&inspect, false, Some(NTSYNC), resolver), None);
    }

    #[test]
    fn other_device_mappings_are_ignored() {
        let inspect = inspect_with(serde_json::json!([
            {"PathOnHost": "/dev/fuse", "PathInContainer": "/dev/fuse"}
        ]));
        assert_eq!(
            drift_with(&inspect, true, Some(NTSYNC), resolver),
            Some(Drift::Missing)
        );
    }

    #[test]
    fn live_ntsync_reads_a_real_device_node() {
        // /dev/null is a character device on every supported host; the numbers vary.
        let id = DeviceId::of(Path::new("/dev/null"));
        assert!(
            id.is_some(),
            "/dev/null should resolve to a device identity"
        );
        assert_eq!(DeviceId::of(Path::new("/nonexistent-device-node")), None);
    }
}
