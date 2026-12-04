//! Capture the resolved tree per parent, never flatten it into one root closure.
use super::review::Prerequisite;
use crate::forge::models::DependencyNode;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;

type Pins = BTreeMap<i64, Vec<Prerequisite>>;

#[cfg(test)]
mod tests {
    #[test]
    fn dependency_pins_reject_conflicting_root() {
        let root = serde_json::from_value(serde_json::json!({"id":42,"name":"Root","latest_compatible_version":{"id":420,"version":"1.0"},"dependencies":[],"conflict":true})).unwrap();
        assert!(super::capture(42, 420, &[root]).is_err());
    }
}

pub(super) fn capture(root: i64, version: i64, nodes: &[DependencyNode]) -> Result<Pins> {
    let roots: Vec<_> = nodes.iter().filter(|node| node.id == root).collect();
    let direct = if let [node] = roots.as_slice() {
        if node.conflict
            || nodes.len() != 1
            || node.latest_compatible_version.as_ref().map(|v| v.id) != Some(version)
        {
            bail!("dependency response disagrees with the requested root/version");
        }
        node.dependencies.as_slice()
    } else if roots.is_empty() {
        nodes
    } else {
        bail!("ambiguous dependency root");
    };
    let mut versions = BTreeMap::from([(root, version)]);
    let mut pins = BTreeMap::new();
    visit(root, direct, &mut versions, &mut pins)?;
    Ok(pins)
}

fn visit(
    parent: i64,
    nodes: &[DependencyNode],
    versions: &mut BTreeMap<i64, i64>,
    pins: &mut Pins,
) -> Result<()> {
    let mut direct = Vec::new();
    for node in nodes {
        if node.conflict {
            bail!(
                "conflicting dependency {}; no authoritative reviewed set",
                node.name
            );
        }
        let version = node
            .latest_compatible_version
            .as_ref()
            .context("dependency has no compatible pinned version")?
            .id;
        if versions
            .insert(node.id, version)
            .is_some_and(|old| old != version)
        {
            bail!("conflicting version pins for dependency {}", node.id);
        }
        direct.push(Prerequisite {
            forge_mod_id: node.id,
            version_id: version,
        });
        visit(node.id, &node.dependencies, versions, pins)?;
    }
    direct.sort();
    direct.dedup();
    if pins
        .insert(parent, direct.clone())
        .is_some_and(|old| old != direct)
    {
        bail!("conflicting outbound dependency evidence for {parent}");
    }
    Ok(())
}

pub(super) fn metadata(raw: &str, parent: i64, pins: &Pins) -> Result<String> {
    let mut metadata: serde_json::Value = serde_json::from_str(raw)?;
    metadata
        .as_object_mut()
        .context("metadata must be an object")?
        .insert(
            "dependencies".into(),
            serde_json::to_value(
                pins.get(&parent)
                    .context("missing parent dependency evidence")?,
            )?,
        );
    Ok(serde_json::to_string(&metadata)?)
}
