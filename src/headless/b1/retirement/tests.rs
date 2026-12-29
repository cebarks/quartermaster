use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

fn entry(path: &str, source: &str, role: &str) -> Entry {
    Entry {
        path: PathBuf::from(path),
        role: role.into(),
        sha256: "a".repeat(64),
        size: 7,
        source: PathBuf::from(source),
        layer: 1,
    }
}

fn generation(files: Vec<Entry>) -> Generation {
    Generation {
        id: "a".repeat(32),
        key: "payload".into(),
        lineage: "lineage".into(),
        revision: 8,
        certificate: "certificate".into(),
        files,
        defaults: vec![],
        launch_eligible: true,
        eft_version: "eft".into(),
        layout: "SPT_Runtime".into(),
    }
}

#[test]
fn only_previously_certified_untracked_plugin_sources_are_units() {
    let gen = generation(vec![
        entry(
            "BepInEx/plugins/new.dll",
            "SPT/user/mods/u/BepInEx/plugins/new.dll",
            "plugin",
        ),
        entry(
            "BepInEx/plugins/managed.dll",
            "SPT/user/mods/m/BepInEx/plugins/managed.dll",
            "plugin",
        ),
        entry(
            "EscapeFromTarkov_Data/Managed/a.dll",
            "SPT/user/mods/d/Managed/a.dll",
            "managed",
        ),
        entry(
            "BepInEx/patchers/p.dll",
            "SPT/user/mods/p/BepInEx/patchers/p.dll",
            "patcher",
        ),
    ]);
    let prior = BTreeMap::from([
        (
            PathBuf::from("SPT/user/mods/u/BepInEx/plugins/new.dll"),
            "a".repeat(64),
        ),
        (
            PathBuf::from("SPT/user/mods/m/BepInEx/plugins/managed.dll"),
            "a".repeat(64),
        ),
        (
            PathBuf::from("SPT/user/mods/p/BepInEx/patchers/p.dll"),
            "a".repeat(64),
        ),
    ]);
    let roles = BTreeMap::from([
        (
            PathBuf::from("SPT/user/mods/u/BepInEx/plugins/new.dll"),
            "plugin".to_owned(),
        ),
        (
            PathBuf::from("SPT/user/mods/m/BepInEx/plugins/managed.dll"),
            "plugin".to_owned(),
        ),
        (
            PathBuf::from("SPT/user/mods/p/BepInEx/patchers/p.dll"),
            "patcher".to_owned(),
        ),
    ]);
    let tracked = BTreeSet::from([PathBuf::from("BepInEx/plugins/managed.dll")]);

    let units = certified_untracked_units(&gen, &prior, &roles, &tracked).unwrap();
    assert_eq!(units.len(), 2);
    assert!(units
        .iter()
        .flat_map(|unit| &unit.entries)
        .all(|e| e.role != "managed"));
    assert!(!units
        .iter()
        .flat_map(|unit| &unit.entries)
        .any(|e| e.path.ends_with("managed.dll")));
}

#[test]
fn changed_or_untracked_since_certification_sources_never_receive_unit_ids() {
    let gen = generation(vec![
        entry(
            "BepInEx/plugins/no-prior.dll",
            "SPT/user/mods/x/no-prior.dll",
            "plugin",
        ),
        entry(
            "BepInEx/plugins/changed.dll",
            "SPT/user/mods/x/changed.dll",
            "plugin",
        ),
        entry(
            "BepInEx/plugins/bundle.dll",
            "SPT/user/mods/x/bundle.dll",
            "bundle",
        ),
    ]);
    let prior = BTreeMap::from([(PathBuf::from("SPT/user/mods/x/changed.dll"), "b".repeat(64))]);
    let roles = BTreeMap::from([
        (
            PathBuf::from("SPT/user/mods/x/changed.dll"),
            "plugin".to_owned(),
        ),
        (
            PathBuf::from("SPT/user/mods/x/bundle.dll"),
            "bundle".to_owned(),
        ),
    ]);
    assert!(
        certified_untracked_units(&gen, &prior, &roles, &BTreeSet::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn source_mutation_review_is_stale_after_evidence_changes() {
    let gen = generation(vec![entry(
        "BepInEx/plugins/a.dll",
        "SPT/user/mods/a/a.dll",
        "plugin",
    )]);
    let mut prior = BTreeMap::from([(PathBuf::from("SPT/user/mods/a/a.dll"), "a".repeat(64))]);
    let roles = BTreeMap::from([(PathBuf::from("SPT/user/mods/a/a.dll"), "plugin".to_owned())]);
    let before = certified_untracked_units(&gen, &prior, &roles, &BTreeSet::new()).unwrap();
    prior.insert(PathBuf::from("SPT/user/mods/a/a.dll"), "b".repeat(64));
    let after = certified_untracked_units(&gen, &prior, &roles, &BTreeSet::new()).unwrap();
    assert!(before.len() == 1 && after.is_empty());
}
