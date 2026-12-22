use crate::headless::{
    b1::{generation::payload_key_for, Entry, Generation},
    provisioning::inventory::{OwnerFact, OwnerKey},
    publication::{PriorCertification, Stamp},
};
use std::collections::BTreeMap;

#[test]
fn b1_payload_key_ignores_source_locator_and_certificate_changes() {
    let mut generation = Generation {
        id: "a".repeat(32),
        key: String::new(),
        lineage: "lineage".into(),
        revision: 1,
        certificate: "one".into(),
        files: vec![Entry {
            path: "BepInEx/plugins/mod.dll".into(),
            role: "plugin".into(),
            sha256: "digest".into(),
            size: 4,
            source: "source/A.dll".into(),
            layer: 1,
        }],
        defaults: vec![],
        launch_eligible: false,
        eft_version: "eft".into(),
        layout: "SPT_Runtime".into(),
    };
    let key = payload_key_for(&generation);
    generation.files[0].source = "different/source.dll".into();
    generation.files[0].layer = 2;
    generation.certificate = "two".into();
    generation.revision += 1;
    assert_eq!(payload_key_for(&generation), key);

    generation.files[0].sha256 = "changed".into();
    assert_ne!(payload_key_for(&generation), key);
}

#[test]
fn b1_prior_persists_non_string_owner_keys() {
    let prior = PriorCertification {
        stamp: Stamp {
            lineage: "lineage".into(),
            revision: 7,
        },
        locators: BTreeMap::new(),
        locator_roles: BTreeMap::new(),
        owners: BTreeMap::from([
            (
                OwnerKey::Mod(11),
                OwnerFact {
                    parent: None,
                    enabled: true,
                    group: None,
                    excluded: false,
                },
            ),
            (
                OwnerKey::Addon(12),
                OwnerFact {
                    parent: Some(OwnerKey::Mod(11)),
                    enabled: true,
                    group: None,
                    excluded: false,
                },
            ),
        ]),
        owner_metadata: BTreeMap::new(),
        tracked: BTreeMap::new(),
    };

    let encoded = serde_json::to_vec(&prior).expect("prior should have a stable JSON form");
    let reopened: PriorCertification = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(reopened, prior);
}
