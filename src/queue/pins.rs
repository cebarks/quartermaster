//! Capture the resolved tree per parent, never flatten it into one root closure.
use super::review::Prerequisite;
use crate::forge::models::DependencyNode;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;

pub(super) type Pins = BTreeMap<i64, Vec<Prerequisite>>;

/// An add-on response is a forest of mods, never a node in the mod ID namespace.
/// Keep each mod's outgoing pins and a shallow node list, including installed nodes.
pub(super) fn capture_forest(nodes: &[DependencyNode]) -> Result<(Pins, Vec<DependencyNode>)> {
    let mut pins = Pins::new();
    let mut flat = BTreeMap::new();
    for node in nodes {
        let version = node
            .latest_compatible_version
            .as_ref()
            .context("missing selected dependency version")?;
        for (id, edges) in capture(node.id, version.id, std::slice::from_ref(node))? {
            if pins
                .insert(id, edges.clone())
                .is_some_and(|old| old != edges)
            {
                bail!("conflicting nested dependency graph for {id}");
            }
        }
        flatten(node, &mut flat)?;
    }
    Ok((pins, flat.into_values().collect()))
}

fn flatten(node: &DependencyNode, flat: &mut BTreeMap<i64, DependencyNode>) -> Result<()> {
    let version = node
        .latest_compatible_version
        .as_ref()
        .context("missing selected dependency version")?;
    anyhow::ensure!(
        !version.version.is_empty(),
        "missing selected dependency version label"
    );
    if let Some(old) = flat.get(&node.id) {
        let old = old
            .latest_compatible_version
            .as_ref()
            .context("missing prior version")?;
        anyhow::ensure!(
            old.id == version.id && old.version == version.version,
            "conflicting dependency version or label"
        );
    } else {
        flat.insert(
            node.id,
            DependencyNode {
                id: node.id,
                guid: node.guid.clone(),
                name: node.name.clone(),
                slug: node.slug.clone(),
                latest_compatible_version: node.latest_compatible_version.clone(),
                dependencies: vec![],
                conflict: node.conflict,
            },
        );
    }
    for child in &node.dependencies {
        flatten(child, flat)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dependency_pins_reject_conflicting_root() {
        let root = serde_json::from_value(serde_json::json!({"id":42,"name":"Root","latest_compatible_version":{"id":420,"version":"1.0"},"dependencies":[],"conflict":true})).unwrap();
        assert!(super::capture(42, 420, &[root]).is_err());
    }
}

pub(crate) fn capture(root: i64, version: i64, nodes: &[DependencyNode]) -> Result<Pins> {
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
    let mut labels = BTreeMap::new();
    for node in direct {
        flatten(node, &mut labels)?;
    }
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

pub(crate) fn metadata(raw: &str, parent: i64, pins: &Pins) -> Result<String> {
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
    // Eligibility and exclusion need the transitive footprint even when an
    // intermediate is installed; completion still publishes only direct edges.
    metadata["dependency_footprint"] = serde_json::to_value(footprint(parent, pins)?)?;
    Ok(serde_json::to_string(&metadata)?)
}

pub(crate) fn required(metadata: &serde_json::Value) -> Option<&serde_json::Value> {
    metadata
        .get("dependency_footprint")
        .or_else(|| metadata.get("dependencies"))
}

fn footprint(parent: i64, pins: &Pins) -> Result<Vec<Prerequisite>> {
    let mut pending = vec![parent];
    let mut required = BTreeMap::new();
    while let Some(id) = pending.pop() {
        for pin in pins
            .get(&id)
            .context("missing nested dependency evidence")?
        {
            anyhow::ensure!(pin.forge_mod_id != parent, "cyclic dependency evidence");
            if required.insert(pin.forge_mod_id, pin.clone()).is_none() {
                pending.push(pin.forge_mod_id);
            }
        }
    }
    Ok(required.into_values().collect())
}
