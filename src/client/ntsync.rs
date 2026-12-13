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
//!
//! Absence of information is never treated as drift. Repair is destructive (the
//! container is recreated), so an unreadable or missing device list must never be able
//! to trigger it.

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

/// What the container's inspection payload says about its NTSync mapping.
enum Mapping<'a> {
    /// The payload carries no device list at all, so nothing is known.
    Unknown,
    /// The device list is present but empty. Rootless Podman reports `[]` for a container
    /// that genuinely has a device mapped and for one that has none, so this shape carries
    /// no information either way.
    Inconclusive,
    /// A populated device list is present and it has no NTSync entry.
    Absent,
    /// A device list is present and it has an NTSync entry.
    Present(&'a DeviceMapping),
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

fn ntsync_mapping(inspect: &ContainerInspectResponse) -> Mapping<'_> {
    let Some(devices) = inspect
        .host_config
        .as_ref()
        .and_then(|hc| hc.devices.as_ref())
    else {
        return Mapping::Unknown;
    };
    if devices.is_empty() {
        return Mapping::Inconclusive;
    }
    match devices
        .iter()
        .find(|device| device.path_in_container.as_deref() == Some(CONTAINER_PATH))
    {
        Some(mapping) => Mapping::Present(mapping),
        None => Mapping::Absent,
    }
}

/// Whether an existing container's NTSync mapping must be recreated.
///
/// `live` is the host's current NTSync identity. A `None` here means the host has no
/// NTSync device: an existing mapping is then left alone, because recreating would
/// silently drop the device and change client performance rather than repair it.
/// Callers report the missing device separately.
///
/// Every path that declines to act is logged, because a repair that silently does
/// nothing is indistinguishable from a repair that is not needed.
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
    match ntsync_mapping(inspect) {
        Mapping::Unknown => {
            tracing::debug!(
                "container inspection carried no device list; cannot verify {CONTAINER_PATH} mapping"
            );
            None
        }
        Mapping::Inconclusive => {
            tracing::debug!(
                "container inspection reported an empty device list, which does not distinguish a mapped {CONTAINER_PATH} from an unmapped one"
            );
            None
        }
        Mapping::Absent if !config_ntsync || live.is_none() => None,
        Mapping::Absent => Some(Drift::Missing),
        Mapping::Present(_) if !config_ntsync => Some(Drift::Unwanted),
        Mapping::Present(mapping) => {
            let Some(live) = live else {
                tracing::debug!(
                    "{CONTAINER_PATH} is mapped but the host provides no device to compare against; leaving the mapping in place"
                );
                return None;
            };
            let Some(host_path) = mapping.path_on_host.as_deref() else {
                tracing::debug!(
                    "{CONTAINER_PATH} mapping records no host path; nothing to prove stale"
                );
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
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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

    fn inspect_without_device_list() -> ContainerInspectResponse {
        serde_json::from_value(serde_json::json!({
            "Name": "/fika-headless-1",
            "HostConfig": { "Memory": 0 }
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

    /// Resolve only the device nodes a test can name, like a host after a reboot.
    fn resolver(path: &Path) -> Option<DeviceId> {
        match path.to_str()? {
            HOST_PATH => Some(NTSYNC),
            "/dev/nvme-fabrics" => Some(NVME_FABRICS),
            "/dev/ntsync-symlink" => Some(NTSYNC),
            _ => None,
        }
    }

    /// glibc's `makedev()`, the inverse of `DeviceId::from_rdev`.
    fn makedev(major: u64, minor: u64) -> u64 {
        ((major & 0xfff) << 8)
            | (minor & 0xff)
            | ((major & 0xffff_f000) << 32)
            | ((minor & 0xffff_ff00) << 12)
    }

    #[test]
    fn decodes_kernel_device_numbers() {
        // The reported pair: /dev/ntsync 10:263 and /dev/nvme-fabrics 10:264.
        assert_eq!(DeviceId::from_rdev(0x0010_0a07), NTSYNC);
        assert_eq!(DeviceId::from_rdev(0x0010_0a08), NVME_FABRICS);
    }

    #[test]
    fn device_id_round_trips_across_the_full_kernel_range() {
        for (major, minor) in [
            (1, 3),
            (10, 263),
            (10, 255),
            (10, 256),
            (4095, 0),
            (4096, 0),
            (0xffff_ffff, 0xff),
            (1, 0xffff_ff00),
            (0x0001_0a00, 0x1234_5600),
        ] {
            let id = DeviceId::from_rdev(makedev(major, minor));
            assert_eq!(
                (id.major, id.minor),
                (major as u32, minor as u32),
                "makedev/major/minor must round-trip for major {major} minor {minor}"
            );
        }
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
    fn different_path_resolving_to_the_live_device_is_not_drift() {
        // The point of comparing device identity instead of strings: a recorded path that
        // is not literally /dev/ntsync but is the same device must be accepted.
        let inspect = inspect_with(serde_json::json!([mapping(Some("/dev/ntsync-symlink"))]));
        assert_eq!(drift_with(&inspect, true, Some(NTSYNC), resolver), None);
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
        // Only a populated list that omits NTSync proves the runtime reports devices at all.
        let inspect = inspect_with(serde_json::json!([
            {"PathOnHost": "/dev/fuse", "PathInContainer": "/dev/fuse"}
        ]));
        assert_eq!(
            drift_with(&inspect, true, Some(NTSYNC), resolver),
            Some(Drift::Missing)
        );
    }

    #[test]
    fn empty_device_list_is_inconclusive_not_missing() {
        // Captured on rootless Podman 5.8.11: a container created with
        // `--device /dev/null:/dev/ntsync` and one created with no device both inspect as
        // `"Devices": []`, even though the first really does have the node inside it.
        // Treating that as a missing mapping would recreate healthy clients forever.
        let inspect = inspect_with(serde_json::json!([]));
        assert_eq!(drift_with(&inspect, true, Some(NTSYNC), resolver), None);
        assert_eq!(drift_with(&inspect, false, Some(NTSYNC), resolver), None);
    }

    #[test]
    fn absent_device_list_never_reports_drift() {
        // A payload without HostConfig.Devices proves nothing, and acting on it would
        // recreate every client on every convergence.
        let inspect = inspect_without_device_list();
        assert_eq!(drift_with(&inspect, true, Some(NTSYNC), resolver), None);
        assert_eq!(drift_with(&inspect, false, Some(NTSYNC), resolver), None);
    }

    #[test]
    fn absent_device_and_absent_mapping_agree() {
        let inspect = inspect_with(serde_json::json!([
            {"PathOnHost": "/dev/fuse", "PathInContainer": "/dev/fuse"}
        ]));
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
        let inspect = inspect_with(serde_json::json!([
            {"PathOnHost": "/dev/fuse", "PathInContainer": "/dev/fuse"}
        ]));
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
    fn non_device_paths_have_no_identity() {
        assert_eq!(DeviceId::of(Path::new("/nonexistent-device-node")), None);
        assert_eq!(
            DeviceId::of(Path::new("/")),
            None,
            "a directory is not a device node"
        );
    }
}
