use super::*;
use crate::{
    db::Database, dirs::QumaDirs, headless::provisioning::inventory::Boot,
    server_transition::TransitionGuard,
};
use parking_lot::Mutex;
use std::{collections::BTreeSet, io::Write};

fn evidence_fact(dirs: &QumaDirs, path: &str, bytes: &[u8]) -> SourceFact {
    let destination = dirs.mod_overlay().join(path);
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::write(destination, bytes).unwrap();
    source_fact_from_file_at_layer(dirs, SourceLayer::ModOverlay, path).unwrap()
}

fn mod_metadata(id: i64, version: &str, files: Vec<MetadataFile>) -> MetadataOwner {
    MetadataOwner {
        kind: "mod".into(),
        id: Some(id),
        forge_id: None,
        forge_version_id: None,
        parent_mod_id: None,
        parent_forge_id: None,
        name: "MetadataMod".into(),
        slug: None,
        version: version.into(),
        disabled: false,
        source: Some("local".into()),
        source_url: None,
        guid: None,
        group_id: None,
        mod_version_constraint: None,
        files,
    }
}

#[test]
fn missing_upper_payload_cannot_promote_a_whiteouted_lower_source() {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(root.path().to_path_buf());
    let upper = dirs.runtime_upper();
    std::fs::create_dir_all(upper.join("BepInEx/plugins")).unwrap();
    std::fs::write(upper.join("BepInEx/plugins/.wh.retired.dll"), b"").unwrap();

    assert!(verify_effective_layer(
        &dirs,
        &SourceLayer::Installed,
        Path::new("BepInEx/plugins/retired.dll")
    )
    .is_err());
}

#[test]
fn missing_upper_payload_cannot_promote_a_lower_source_through_opaque_ancestor() {
    let root = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(root.path().to_path_buf());
    let upper = dirs.runtime_upper();
    std::fs::create_dir_all(upper.join("BepInEx/plugins")).unwrap();
    std::fs::write(upper.join("BepInEx/.wh..wh..opq"), b"").unwrap();

    assert!(verify_effective_layer(
        &dirs,
        &SourceLayer::Installed,
        Path::new("BepInEx/plugins/retired.dll")
    )
    .is_err());
}

#[test]
fn b1_source_exclusion_only_advances_headless_revision_not_queue_revision() {
    let db = Database::open_in_memory().unwrap();
    let before = db.headless_publication().unwrap();
    let mod_id = db
        .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
        .unwrap();
    let after_insert = db.headless_publication().unwrap();
    assert!(after_insert.stamp.revision > before.stamp.revision);

    let queue_before = db
        .conn()
        .query_row("SELECT count(*) FROM pending_operations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    db.save_groups_atomic(&[(
        "No Headless".into(),
        "no-headless".into(),
        "optional".into(),
        true,
        vec![mod_id],
    )])
    .unwrap();
    let after_exclusion = db.headless_publication().unwrap();
    assert!(after_exclusion.stamp.revision > after_insert.stamp.revision);
    let queue_after = db
        .conn()
        .query_row("SELECT count(*) FROM pending_operations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(queue_after, queue_before);
}

#[test]
fn b1_source_rejects_reappearance_of_retired_bytes() {
    let path = std::path::PathBuf::from("BepInEx/plugins/retired.dll");
    let prior = BTreeMap::from([(path.clone(), "a".repeat(64))]);
    let current = prior.clone();
    let sealed = prior.clone();
    assert!(compare_prior_locators(&prior, &current, &sealed).is_err());
}

fn certification_observation(boot: Boot) -> Observation {
    Observation {
        facts: Facts {
            owners: BTreeMap::new(),
            owner_metadata: BTreeMap::new(),
            groups: BTreeMap::new(),
            tracked: Vec::new(),
            dependencies: Vec::new(),
            history_interval: None,
            prior_owner_metadata: BTreeMap::new(),
            prior_owners: BTreeMap::new(),
            prior_tracked: BTreeMap::new(),
            previous: BTreeMap::new(),
            previous_roles: BTreeMap::new(),
            sealed_removals: BTreeMap::new(),
            retirement_evidence: Vec::new(),
        },
        layout: "SPT_Runtime".into(),
        spt_version: "4.1.6".into(),
        eft_version: "0.16.9-40743".into(),
        root_identities: Vec::new(),
        boot,
        loaded: BTreeMap::new(),
        declarations: Vec::new(),
        responses: [Vec::new(), Vec::new()],
        roles: BTreeMap::new(),
        availability: BTreeMap::new(),
        witnesses: Vec::new(),
        complete: true,
        missing_keys: Vec::new(),
        unavailable: Vec::new(),
        launch_eligible: true,
        inventory: crate::headless::provisioning::PreparationInventory {
            files: BTreeMap::new(),
            identity: "fixture".into(),
        },
        defaults: BTreeMap::new(),
    }
}

#[test]
fn b1_source_digest_is_canonical_and_binds_full_server_boot() {
    let state = SourceState {
        stamp: Stamp {
            lineage: "lineage".into(),
            revision: 8,
        },
        active: None,
        active_kind: None,
        fence: None,
        pending_fika_id: Some("candidate-a".into()),
        activated_fika_id: Some("active-release".into()),
    };
    let boot = Boot {
        id: "server-id-a".into(),
        started_at: "same-time".into(),
    };
    let observation = certification_observation(boot.clone());
    let first = digest_observation(&state, &observation).unwrap();
    assert_eq!(first, digest_observation(&state, &observation).unwrap());
    let mut changed_boot = certification_observation(Boot {
        id: "server-id-b".into(),
        ..boot
    });
    assert_ne!(first, digest_observation(&state, &changed_boot).unwrap());
    changed_boot.facts.owners.insert(
        inventory::OwnerKey::Mod(7),
        inventory::OwnerFact {
            parent: None,
            enabled: true,
            group: Some(3),
            excluded: false,
        },
    );
    assert_ne!(first, digest_observation(&state, &changed_boot).unwrap());
    changed_boot
        .loaded
        .insert("Mod".into(), serde_json::json!({"z": 2, "a": 1}));
    assert_eq!(
        digest_observation(&state, &changed_boot).unwrap(),
        digest_observation(&state, &changed_boot).unwrap()
    );
    changed_boot.facts.owner_metadata.insert(
        inventory::OwnerKey::Mod(7),
        inventory::OwnerMetadata {
            forge_id: Some(4),
            forge_version_id: Some(9),
            name: "owner".into(),
            slug: None,
            version: "2".into(),
            installed_at: "fixed".into(),
            updated_at: None,
            source: Some("local".into()),
            source_url: None,
            guid: None,
            mod_version_constraint: None,
        },
    );
    let owner_digest = digest_observation(&state, &changed_boot).unwrap();
    changed_boot
        .facts
        .owner_metadata
        .get_mut(&inventory::OwnerKey::Mod(7))
        .unwrap()
        .version = "3".into();
    assert_ne!(
        owner_digest,
        digest_observation(&state, &changed_boot).unwrap()
    );
    let role_path = std::path::PathBuf::from("BepInEx/plugins/prior.dll");
    let mut prior_identity = certification_observation(Boot {
        id: "server-id-a".into(),
        started_at: "same-time".into(),
    });
    prior_identity
        .facts
        .previous
        .insert(role_path.clone(), "c".repeat(64));
    prior_identity
        .facts
        .previous_roles
        .insert(role_path.clone(), "plugin".into());
    let prior_digest = digest_observation(&state, &prior_identity).unwrap();
    prior_identity
        .facts
        .previous_roles
        .insert(role_path, "patcher".into());
    assert_ne!(
        prior_digest,
        digest_observation(&state, &prior_identity).unwrap()
    );
    let pending_only = SourceState {
        pending_fika_id: Some("candidate-b".into()),
        ..state.clone()
    };
    assert_eq!(
        first,
        digest_observation(&pending_only, &observation).unwrap()
    );
    assert!(same_certification_state(&state, &pending_only));
}

#[test]
fn b1_source_prior_allows_only_verified_replacement_or_interval_retirement() {
    let path = std::path::PathBuf::from("BepInEx/plugins/changed.dll");
    let prior = BTreeMap::from([(path.clone(), "a".repeat(64))]);
    let replacement = BTreeMap::from([(path.clone(), "b".repeat(64))]);
    assert!(compare_prior_locators_with_replacements(
        &prior,
        &replacement,
        &BTreeMap::new(),
        &replacement
    )
    .is_ok());
    assert!(compare_prior_locators_with_replacements(
        &prior,
        &replacement,
        &BTreeMap::new(),
        &BTreeMap::new()
    )
    .is_err());
    let absent = BTreeMap::new();
    assert!(compare_prior_locators(&prior, &absent, &prior).is_ok());
}

fn cert_witness(path: std::path::PathBuf, hash: &str) -> inventory::Witness {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("evidence");
    std::fs::write(&file, b"evidence").unwrap();
    let handle = std::fs::File::open(file).unwrap();
    inventory::Witness {
        source: path,
        layer: 1,
        identity: crate::spt::scoped::PublicationIdentity::from_file(&handle).unwrap(),
        sha256: hash.into(),
    }
}

#[test]
fn b1_source_retirement_and_replacement_proofs_are_bound_to_current_interval() {
    let path = std::path::PathBuf::from("BepInEx/plugins/retired.dll");
    let old_hash = "a".repeat(64);
    let new_hash = "b".repeat(64);
    let mut observation = certification_observation(Boot {
        id: "server".into(),
        started_at: "started".into(),
    });
    observation
        .facts
        .previous
        .insert(path.clone(), old_hash.clone());
    observation
        .facts
        .previous_roles
        .insert(path.clone(), "plugin".into());
    observation.facts.history_interval = Some(("lineage".into(), 2, 9));
    observation
        .facts
        .retirement_evidence
        .push(inventory::RetirementEvidence {
            lineage: "lineage".into(),
            path: path.to_string_lossy().into_owned(),
            sha256: old_hash.clone(),
            sealed_revision: 8,
            role: "plugin".into(),
            reason: "disabled".into(),
        });
    observation.facts.retirement_evidence[0].role = "unrelated-role".into();
    assert!(
        compare_prior_observation(&observation).is_err(),
        "unrelated retirement role authorized prior-locator loss"
    );
    observation
        .witnesses
        .push(cert_witness(path.clone(), &old_hash));
    assert!(
        compare_prior_observation(&observation).is_err(),
        "wrong-role retirement re-admitted stale prior bytes"
    );
    observation.witnesses.clear();
    observation.facts.retirement_evidence[0].role = "plugin".into();
    assert!(
        compare_prior_observation(&observation).is_ok(),
        "skipped-revision retirement was not accepted"
    );
    observation
        .witnesses
        .push(cert_witness(path.clone(), &old_hash));
    assert!(
        compare_prior_observation(&observation).is_err(),
        "stale retired bytes reappeared"
    );
    observation.witnesses.clear();
    observation.facts.retirement_evidence[0].sealed_revision = 2;
    assert!(
        compare_prior_observation(&observation).is_err(),
        "retirement outside prior/current interval was accepted"
    );
    observation.facts.retirement_evidence[0].sealed_revision = 8;
    observation
        .witnesses
        .push(cert_witness(path.clone(), &new_hash));
    assert!(
        compare_prior_observation(&observation).is_err(),
        "unregistered replacement was accepted"
    );
    observation.declarations.push(inventory::BundleFact {
        mod_path: "user/mods/Replaced".into(),
        key: "bundle.bin".into(),
        crc32: 1,
        size: 8,
        sha256: new_hash,
        source: path,
        layer: 1,
        contributors: BTreeSet::new(),
    });
    assert!(
        compare_prior_observation(&observation).is_ok(),
        "verified current declaration replacement was rejected"
    );
}

#[test]
fn b1_source_group_change_alone_does_not_authorize_replacement() {
    let path = std::path::PathBuf::from("BepInEx/plugins/registered.dll");
    let owner = inventory::OwnerKey::Mod(9);
    let tracked = inventory::TrackedFact {
        id: 11,
        path: path.to_string_lossy().into_owned(),
        owner,
        hash: Some("0".repeat(32)),
        size: Some(1),
        pending: false,
        source: "local".into(),
    };
    let mut observation = certification_observation(Boot {
        id: "server".into(),
        started_at: "started".into(),
    });
    observation
        .facts
        .previous
        .insert(path.clone(), "a".repeat(64));
    observation
        .facts
        .previous_roles
        .insert(path.clone(), "plugin".into());
    observation.facts.history_interval = Some(("lineage".into(), 1, 3));
    observation.facts.prior_owners.insert(
        owner,
        inventory::OwnerFact {
            parent: None,
            enabled: true,
            group: Some(1),
            excluded: false,
        },
    );
    observation.facts.owners.insert(
        owner,
        inventory::OwnerFact {
            parent: None,
            enabled: true,
            group: Some(2),
            excluded: false,
        },
    );
    observation
        .facts
        .prior_tracked
        .insert(path.clone(), tracked.clone());
    observation.facts.tracked.push(tracked);
    observation
        .witnesses
        .push(cert_witness(path, &"b".repeat(64)));
    assert!(compare_prior_observation(&observation).is_err());
}

#[test]
fn b1_source_boot_fences_require_distinct_full_boot_or_ready_start() {
    let previous = Boot {
        id: "container-a".into(),
        started_at: "same-start".into(),
    };
    let state = SourceState {
        stamp: Stamp {
            lineage: "lineage".into(),
            revision: 4,
        },
        active: None,
        active_kind: None,
        fence: Some(BootFence::Previous(previous.clone())),
        pending_fika_id: None,
        activated_fika_id: None,
    };
    assert!(assess_observation(&state, &certification_observation(previous.clone())).is_err());
    let different_id = Boot {
        id: "container-b".into(),
        ..previous
    };
    assert!(assess_observation(&state, &certification_observation(different_id)).is_ok());
    let stopped = SourceState {
        fence: Some(BootFence::Stopped),
        ..state
    };
    assert!(assess_observation(
        &stopped,
        &certification_observation(Boot {
            id: String::new(),
            started_at: String::new()
        })
    )
    .is_err());
    assert!(assess_observation(
        &stopped,
        &certification_observation(Boot {
            id: "ready-container".into(),
            started_at: "ready-start".into()
        })
    )
    .is_ok());
}

#[test]
fn b1_source_prior_certification_rejects_lineage_change_and_rollback() {
    let db = Database::open_in_memory().unwrap();
    let shared = Mutex::new(db);
    let state = shared.lock().headless_publication().unwrap();
    let prior = PriorCertification {
        stamp: Stamp {
            lineage: "different-lineage".into(),
            revision: 0,
        },
        locators: BTreeMap::new(),
        locator_roles: BTreeMap::new(),
        owners: BTreeMap::new(),
        owner_metadata: BTreeMap::new(),
        tracked: BTreeMap::new(),
    };
    assert!(certification_snapshot(&shared, Some(&prior))
        .unwrap_err()
        .to_string()
        .contains("lineage changed"));
    let rolled_back = PriorCertification {
        stamp: Stamp {
            lineage: state.stamp.lineage.clone(),
            revision: state.stamp.revision + 1,
        },
        ..prior
    };
    assert!(certification_snapshot(&shared, Some(&rolled_back))
        .unwrap_err()
        .to_string()
        .contains("rolled back"));
}

#[test]
fn b1_source_fence_survives_policy_only_revision_and_clears_conditionally() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let boot = Boot {
        id: "a".repeat(64),
        started_at: "2026-12-13T10:00:00Z".into(),
    };
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "write-fence",
            None,
            vec![evidence_fact(&dirs, "BepInEx/plugins/fence.txt", b"fence")],
            Some(BootFence::Previous(boot.clone())),
        ),
    )
    .unwrap();
    let state = db.headless_publication().unwrap();
    assert_eq!(state.fence, Some(BootFence::Previous(boot.clone())));
    assert!(!db
        .clear_boot_fence(&state.stamp, state.fence.as_ref().unwrap())
        .unwrap());

    write.seal(&db, &transition).unwrap();
    let sealed = db.headless_publication().unwrap();
    assert_eq!(sealed.active, None);
    assert_eq!(sealed.fence, Some(BootFence::Previous(boot.clone())));
    db.insert_mod(None, None, "policy", None, "1", "local", None, None)
        .unwrap();
    assert_eq!(db.headless_publication().unwrap().fence, sealed.fence);
    assert!(!db
        .clear_boot_fence(&sealed.stamp, sealed.fence.as_ref().unwrap())
        .unwrap());
    let after_policy = db.headless_publication().unwrap();
    assert!(db
        .clear_boot_fence(&after_policy.stamp, after_policy.fence.as_ref().unwrap())
        .unwrap());
    assert_eq!(db.headless_publication().unwrap().fence, None);
}

#[test]
fn b1_source_crash_reopen_keeps_intent_dirty_until_seal() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db_path = dirs.db_path();
    let id;
    {
        let db = Database::open(&db_path).unwrap();
        let intent = WriteIntent::new(
            "write-crash",
            None,
            vec![evidence_fact(&dirs, "BepInEx/plugins/crash.txt", b"crash")],
            None,
        );
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        let write = PublicationWrite::begin(&dirs, &db, &transition, intent).unwrap();
        id = write.id().to_owned();
        assert_eq!(
            publication_paths(&dirs, &id).root,
            dirs.headless_policy_publication_dir()
        );
        assert!(!dirs.staging_dir().join("headless-publication").exists());
        assert!(db.publication_intent(&id).unwrap().is_some());
        assert_eq!(
            db.headless_publication().unwrap().active.as_deref(),
            Some("write-crash")
        );
        std::mem::forget(write);
    }
    let db = Database::open(&db_path).unwrap();
    assert!(db.publication_intent(&id).unwrap().is_some());
    assert_eq!(
        db.headless_publication().unwrap().active.as_deref(),
        Some("write-crash")
    );
}

#[test]
fn b1_source_writer_matrix_rejects_outdated_predecessor_without_effects() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let first = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "write-a",
            None,
            vec![evidence_fact(&dirs, "BepInEx/plugins/a.txt", b"a")],
            None,
        ),
    )
    .unwrap();
    let first_stamp = first.seal(&db, &transition).unwrap();
    assert_eq!(first_stamp.revision, 1);

    let stale = WriteIntent::new(
        "write-stale",
        Some(Stamp {
            lineage: first_stamp.lineage.clone(),
            revision: 0,
        }),
        vec![evidence_fact(&dirs, "BepInEx/plugins/stale.txt", b"stale")],
        None,
    );
    let error = PublicationWrite::begin(&dirs, &db, &transition, stale).unwrap_err();
    assert!(error.to_string().contains("predecessor"));
    assert_eq!(db.headless_publication().unwrap().stamp, first_stamp);
}

#[test]
fn b1_source_revision_tracks_rehash_identity_changes_but_not_noops_or_queue_logs() {
    let db = Database::open_in_memory().unwrap();
    let mod_id = db
        .insert_mod(None, None, "Rehash", None, "1", "local", None, None)
        .unwrap();
    let first_file = db
        .insert_file(mod_id, "BepInEx/plugins/a.dll", None, Some(1))
        .unwrap();
    let second_file = db
        .insert_file(mod_id, "BepInEx/plugins/b.dll", None, Some(1))
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO pending_file_rehashes(file_id) VALUES (?1)",
            [first_file],
        )
        .unwrap();
    let before_noop = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute(
            "UPDATE pending_file_rehashes SET file_id = file_id WHERE file_id = ?1",
            [first_file],
        )
        .unwrap();
    assert_eq!(
        db.headless_publication().unwrap().stamp.revision,
        before_noop
    );
    db.conn()
        .execute(
            "UPDATE pending_file_rehashes SET file_id = ?1 WHERE file_id = ?2",
            rusqlite::params![second_file, first_file],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().stamp.revision > before_noop);
    let before_queue = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute("INSERT INTO pending_operations (action, forge_mod_id, mod_name) VALUES ('install', 99, 'queue')", [])
        .unwrap();
    assert_eq!(
        db.headless_publication().unwrap().stamp.revision,
        before_queue
    );
}

#[test]
fn b1_source_fence_requires_exact_stamp_and_fence() {
    let db = Database::open_in_memory().unwrap();
    let state = db.headless_publication().unwrap();
    let wrong = Stamp {
        lineage: state.stamp.lineage.clone(),
        revision: state.stamp.revision + 1,
    };
    let fence = BootFence::Stopped;
    assert!(!db.clear_boot_fence(&wrong, &fence).unwrap());
    assert_eq!(db.headless_publication().unwrap().fence, None);
}

#[test]
fn b1_source_seal_records_retirement_after_intermediate_metadata_revision() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let old = evidence_fact(&dirs, "BepInEx/plugins/retired.txt", b"old");
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "retire-after-metadata",
            None,
            vec![source_fact_absent("BepInEx/plugins/retired.txt")],
            None,
        )
        .with_before(vec![old.clone()])
        .with_metadata(MetadataEvidence::new(
            MetadataState::Unrelated,
            MetadataState::Unrelated,
        ))
        .with_retirements(vec![RetirementWitness {
            source_path: old.path.clone(),
            prior_sha256: old.sha256.clone().unwrap(),
            role: "plugin".into(),
            reason: "test retirement".into(),
        }]),
    )
    .unwrap();
    std::fs::remove_file(dirs.resolve_mod_file("BepInEx/plugins/retired.txt")).unwrap();
    db.insert_mod(None, None, "metadata-bump", None, "1", "local", None, None)
        .unwrap();
    let stamp = write.seal(&db, &transition).unwrap();
    assert!(stamp.revision >= 2);
    assert_eq!(db.headless_publication().unwrap().active, None);
    let retirement: (String, String, i64) = db
        .conn()
        .query_row(
            "SELECT source_path, prior_sha256, sealed_revision FROM headless_retirements",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(retirement.0, old.path);
    assert_eq!(retirement.1, old.sha256.unwrap());
    assert_eq!(retirement.2, stamp.revision);
}

#[test]
fn b1_source_seal_rejects_effective_layer_drift_even_when_lower_bytes_match() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let relative = "BepInEx/plugins/layered.txt";
    let overlay = dirs.mod_overlay().join(relative);
    let disabled = dirs.disabled_dir().join(relative);
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::create_dir_all(disabled.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"same").unwrap();
    std::fs::write(&disabled, b"same").unwrap();
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "layered-drift",
            None,
            vec![source_fact_from_bytes_at_layer(
                relative,
                SourceLayer::ModOverlay,
                b"same",
            )],
            None,
        )
        .with_before(vec![source_fact_from_file_at_layer(
            &dirs,
            SourceLayer::ModOverlay,
            relative,
        )
        .unwrap()]),
    )
    .unwrap();
    std::fs::write(&overlay, b"changed").unwrap();
    let error = write.seal(&db, &transition).unwrap_err();
    assert!(error.to_string().contains("digest") || error.to_string().contains("layer"));
    assert!(db.publication_intent("layered-drift").unwrap().is_some());
    assert_eq!(
        db.headless_publication().unwrap().active.as_deref(),
        Some("layered-drift")
    );
}

#[test]
fn b1_source_tampered_receipt_row_and_stage_remain_dirty() {
    let cases = ["receipt", "row", "stage"];
    for case in cases {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let db = Database::open(&dirs.db_path()).unwrap();
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        let write = PublicationWrite::begin(
            &dirs,
            &db,
            &transition,
            WriteIntent::new(
                format!("tamper-{case}"),
                None,
                vec![evidence_fact(
                    &dirs,
                    "BepInEx/plugins/tamper.txt",
                    b"tamper",
                )],
                None,
            ),
        )
        .unwrap();
        let write_id = write.id().to_owned();
        let paths = publication_paths(&dirs, &write_id);
        match case {
            "receipt" => std::fs::OpenOptions::new()
                .append(true)
                .open(paths.stage.join("intent.json"))
                .unwrap()
                .write_all(b"tampered")
                .unwrap(),
            "row" => {
                db.conn()
                    .execute(
                        "UPDATE headless_publication_intents SET target_id = 'different' WHERE id = ?1",
                        [&write_id],
                    )
                    .unwrap();
            }
            "stage" => {
                std::fs::rename(&paths.stage, paths.root.join("foreign.stage")).unwrap();
                std::fs::create_dir(&paths.stage).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            write.seal(&db, &transition).is_err(),
            "tampered {case} was sealed"
        );
        assert!(
            paths.stage.exists(),
            "tampered {case} moved or removed its stage"
        );
        assert!(
            !paths.final_path.exists(),
            "tampered {case} promoted a final object"
        );
        if case == "stage" {
            assert!(paths.root.join("foreign.stage").exists());
        }
        assert!(
            db.conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM headless_publication_intents WHERE id = ?1)",
                    [&write_id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                != 0
        );
    }
}

#[test]
fn b1_source_metadata_tamper_with_matching_bytes_stays_dirty_before_promotion() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/metadata.txt";
    let fact = evidence_fact(&dirs, path, b"same");
    let mod_id = db
        .insert_mod(None, None, "MetadataMod", None, "1", "local", None, None)
        .unwrap();
    db.insert_file(mod_id, path, Some("hash"), Some(4)).unwrap();
    let file = MetadataFile {
        path: path.into(),
        hash: Some("hash".into()),
        size: Some(4),
        source: "archive".into(),
    };
    let before = mod_metadata(mod_id, "1", vec![file.clone()]);
    let after = mod_metadata(mod_id, "2", vec![file]);
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("metadata-tamper", None, vec![fact], None).with_metadata(
            MetadataEvidence::new(
                MetadataState::Present(before),
                MetadataState::Present(after),
            ),
        ),
    )
    .unwrap();
    let write_id = write.id().to_owned();
    db.conn()
        .execute(
            "UPDATE installed_mods SET version = 'tampered' WHERE id = ?1",
            [mod_id],
        )
        .unwrap();
    assert!(write.seal(&db, &transition).is_err());
    let paths = publication_paths(&dirs, &write_id);
    assert!(paths.stage.exists());
    assert!(!paths.final_path.exists());
    assert!(db.publication_intent(&write_id).unwrap().is_some());
}

#[test]
fn b1_source_missing_final_metadata_change_cannot_seal_or_promote() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/missing-final.txt";
    let fact = evidence_fact(&dirs, path, b"same");
    let mod_id = db
        .insert_mod(None, None, "MetadataMod", None, "1", "local", None, None)
        .unwrap();
    db.insert_file(mod_id, path, Some("hash"), Some(4)).unwrap();
    let file = MetadataFile {
        path: path.into(),
        hash: Some("hash".into()),
        size: Some(4),
        source: "archive".into(),
    };
    let owner = mod_metadata(mod_id, "1", vec![file]);
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("metadata-missing", None, vec![fact], None).with_metadata(
            MetadataEvidence::new(
                MetadataState::Present(owner.clone()),
                MetadataState::Present({
                    let mut target = owner;
                    target.version = "2".into();
                    target
                }),
            ),
        ),
    )
    .unwrap();
    let write_id = write.id().to_owned();
    assert!(write.seal(&db, &transition).is_err());
    let paths = publication_paths(&dirs, &write_id);
    assert!(paths.stage.exists());
    assert!(!paths.final_path.exists());
}

#[test]
fn b1_source_legitimate_mixed_metadata_change_seals_exact_target() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/mixed.txt";
    let fact = evidence_fact(&dirs, path, b"same");
    let mod_id = db
        .insert_mod(None, None, "MetadataMod", None, "1", "local", None, None)
        .unwrap();
    db.insert_file(mod_id, path, Some("hash"), Some(4)).unwrap();
    let file = MetadataFile {
        path: path.into(),
        hash: Some("hash".into()),
        size: Some(4),
        source: "archive".into(),
    };
    let before = mod_metadata(mod_id, "1", vec![file.clone()]);
    let mut after = before.clone();
    after.version = "2".into();
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("metadata-mixed", None, vec![fact], None).with_metadata(
            MetadataEvidence::new(
                MetadataState::Present(before),
                MetadataState::Present(after),
            ),
        ),
    )
    .unwrap();
    db.conn()
        .execute(
            "UPDATE installed_mods SET version = '2' WHERE id = ?1",
            [mod_id],
        )
        .unwrap();
    write.seal(&db, &transition).unwrap();
    assert_eq!(db.headless_publication().unwrap().active, None);
}

#[test]
fn b1_source_reopened_metadata_intent_remains_dirty_until_exact_target_exists() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db_path = dirs.db_path();
    let write_id;
    let mod_id;
    {
        let db = Database::open(&db_path).unwrap();
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        mod_id = db
            .insert_mod(None, None, "MetadataMod", None, "1", "local", None, None)
            .unwrap();
        let owner = mod_metadata(mod_id, "1", Vec::new());
        let write = PublicationWrite::begin(
            &dirs,
            &db,
            &transition,
            WriteIntent::new(
                "metadata-reopen",
                None,
                vec![evidence_fact(&dirs, "BepInEx/plugins/reopen.txt", b"same")],
                None,
            )
            .with_metadata(MetadataEvidence::new(
                MetadataState::Present(owner.clone()),
                MetadataState::Present(owner),
            )),
        )
        .unwrap();
        write_id = write.id().to_owned();
        std::mem::forget(write);
    }
    let db = Database::open(&db_path).unwrap();
    assert!(db.publication_intent(&write_id).unwrap().is_some());
    assert_eq!(
        db.headless_publication().unwrap().active.as_deref(),
        Some(write_id.as_str())
    );
    db.conn()
        .execute(
            "UPDATE installed_mods SET version = 'tampered' WHERE id = ?1",
            [mod_id],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().active.is_some());
}

#[test]
fn b1_source_revision_matrix_covers_reparenting_availability_and_exclusion() {
    let db = Database::open_in_memory().unwrap();
    let first = db
        .insert_mod(None, None, "First", None, "1", "local", None, None)
        .unwrap();
    let second = db
        .insert_mod(None, None, "Second", None, "1", "local", None, None)
        .unwrap();
    let addon = db
        .insert_addon(10, first, 11, "Addon", None, "1", None)
        .unwrap();
    let before_reparent = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute(
            "UPDATE installed_addons SET parent_mod_id = ?1 WHERE id = ?2",
            rusqlite::params![second, addon],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().stamp.revision > before_reparent);

    let file_id = db
        .insert_file(second, "BepInEx/plugins/matrix.dll", Some("hash"), Some(4))
        .unwrap();
    let before_noop = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute(
            "UPDATE installed_files SET file_size = file_size, file_hash = file_hash, source = source WHERE id = ?1",
            [file_id],
        )
        .unwrap();
    assert_eq!(
        db.headless_publication().unwrap().stamp.revision,
        before_noop
    );
    db.conn()
        .execute(
            "UPDATE installed_files SET file_size = 5 WHERE id = ?1",
            [file_id],
        )
        .unwrap();
    let before_exclusion = db.headless_publication().unwrap().stamp.revision;
    let group_id = db
        .insert_group("Matrix", "matrix", "optional", false)
        .unwrap();
    db.conn()
        .execute(
            "UPDATE installed_mods SET group_id = ?1 WHERE id = ?2",
            rusqlite::params![group_id, second],
        )
        .unwrap();
    db.conn()
        .execute(
            "UPDATE mod_groups SET exclude_headless = exclude_headless WHERE id = ?1",
            [group_id],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().stamp.revision > before_exclusion);
    let before_toggle = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute(
            "UPDATE mod_groups SET exclude_headless = 1 WHERE id = ?1",
            [group_id],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().stamp.revision > before_toggle);
}

#[test]
fn b1_source_orphaned_active_state_is_rejected_on_reopen_and_begin() {
    let db = Database::open_in_memory().unwrap();
    db.conn()
        .execute(
            "UPDATE headless_publication SET active_id = 'orphan', active_kind = 'source' WHERE id = 1",
            [],
        )
        .unwrap();
    assert!(db.headless_publication().is_err());
}

#[test]
fn b1_source_revision_tracks_legacy_evidence_changes_but_not_noops() {
    let db = Database::open_in_memory().unwrap();
    let mod_id = db
        .insert_mod(None, None, "Evidence", None, "1", "local", None, None)
        .unwrap();
    let file_id = db
        .insert_file(
            mod_id,
            "BepInEx/plugins/evidence.dll",
            Some("hash"),
            Some(4),
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO legacy_file_hashes(file_id, algorithm, hash) VALUES (?1, 'sha256', 'old')",
            [file_id],
        )
        .unwrap();
    let before = db.headless_publication().unwrap().stamp.revision;
    db.conn()
        .execute(
            "UPDATE legacy_file_hashes SET hash = hash WHERE file_id = ?1",
            [file_id],
        )
        .unwrap();
    assert_eq!(db.headless_publication().unwrap().stamp.revision, before);
    db.conn()
        .execute(
            "UPDATE legacy_file_hashes SET hash = 'new' WHERE file_id = ?1",
            [file_id],
        )
        .unwrap();
    assert!(db.headless_publication().unwrap().stamp.revision > before);
}

#[test]
fn b1_review_install_stage_rejects_unsafe_references_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let stage = crate::ops::staging_tempdir(&dirs).unwrap();
    std::fs::write(stage.path().join("keep.txt"), b"owned staging evidence").unwrap();
    let reference = InstallStage::capture(&dirs, stage.path()).unwrap();
    let before = db.headless_publication().unwrap();
    for name in [
        "../foreign",
        "/foreign",
        "nested/foreign",
        "nested\\foreign",
        ".",
        "..",
    ] {
        let mut intent = WriteIntent::new(
            "b1-review-unsafe-stage",
            None,
            vec![source_fact_from_bytes_at_layer(
                "BepInEx/plugins/new.dll",
                SourceLayer::ModOverlay,
                b"new",
            )],
            None,
        );
        let mut unsafe_reference = reference.clone();
        unsafe_reference.name = name.into();
        intent.install_stage = Some(unsafe_reference);
        assert!(PublicationWrite::begin(&dirs, &db, &transition, intent).is_err());
        assert_eq!(db.headless_publication().unwrap(), before);
        assert_eq!(
            std::fs::read(stage.path().join("keep.txt")).unwrap(),
            b"owned staging evidence"
        );
    }
}

#[test]
fn b1_review_install_stage_refuses_writable_ancestors_and_nonprivate_payload_root() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let stage = crate::ops::staging_tempdir(&dirs).unwrap();
    std::fs::write(stage.path().join("keep.txt"), b"owned evidence").unwrap();
    let reference = InstallStage::capture(&dirs, stage.path()).unwrap();
    for (path, mode) in [
        (dirs.root.clone(), 0o770),
        (dirs.staging_dir(), 0o770),
        (stage.path().to_path_buf(), 0o755),
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(reference.verify(&dirs).is_err());
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            std::fs::read(stage.path().join("keep.txt")).unwrap(),
            b"owned evidence"
        );
    }
    reference.verify(&dirs).unwrap();
}

#[test]
fn b1_review_install_stage_replacement_or_alias_cannot_seal_exact_target() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for alias in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let db = Database::open(&dirs.db_path()).unwrap();
        let transition = TransitionGuard::try_acquire(&dirs).unwrap();
        let stage = crate::ops::staging_tempdir(&dirs).unwrap();
        std::fs::write(stage.path().join("keep.txt"), b"original evidence").unwrap();
        let reference = InstallStage::capture(&dirs, stage.path()).unwrap();
        let mut intent = WriteIntent::new(
            "b1-review-conflicting-stage",
            None,
            vec![source_fact_from_bytes_at_layer(
                "BepInEx/plugins/new.dll",
                SourceLayer::ModOverlay,
                b"new",
            )],
            None,
        );
        intent.install_stage = Some(reference);
        let write = PublicationWrite::begin(&dirs, &db, &transition, intent).unwrap();
        evidence_fact(&dirs, "BepInEx/plugins/new.dll", b"new");
        let paths = publication_paths(&dirs, write.id());
        let receipt_before = std::fs::read(paths.stage.join("intent.json")).unwrap();
        let state_before = db.headless_publication().unwrap();
        let stage = stage.keep();
        let original = stage.with_extension("original");
        std::fs::rename(&stage, &original).unwrap();
        if alias {
            symlink(&original, &stage).unwrap();
        } else {
            std::fs::create_dir(&stage).unwrap();
            std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(stage.join("foreign.txt"), b"replacement evidence").unwrap();
        }
        let db = Mutex::new(db);

        let error = verify_publication(&dirs, &db, &transition, write.id()).unwrap_err();

        assert!(
            error.to_string().contains("identity changed") || error.to_string().contains("aliases")
        );
        assert_eq!(db.lock().headless_publication().unwrap(), state_before);
        assert_eq!(
            std::fs::read(original.join("keep.txt")).unwrap(),
            b"original evidence"
        );
        assert_eq!(
            std::fs::read(paths.stage.join("intent.json")).unwrap(),
            receipt_before
        );
        assert!(!paths.final_path.exists());
        if !alias {
            assert_eq!(
                std::fs::read(stage.join("foreign.txt")).unwrap(),
                b"replacement evidence"
            );
        }
    }
}

#[test]
fn b1_review_sealed_publication_does_not_adopt_a_reused_install_stage_name() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let stage = crate::ops::staging_tempdir(&dirs).unwrap();
    let stage_path = stage.path().to_path_buf();
    let mut intent = WriteIntent::new(
        "b1-review-sealed-stage",
        None,
        vec![evidence_fact(
            &dirs,
            "BepInEx/plugins/sealed.dll",
            b"sealed bytes",
        )],
        None,
    );
    intent.install_stage = Some(InstallStage::capture(&dirs, stage.path()).unwrap());
    let write = PublicationWrite::begin(&dirs, &db, &transition, intent).unwrap();
    let write_id = write.id().to_owned();
    write.seal(&db, &transition).unwrap();
    stage.close().unwrap();
    std::fs::create_dir(&stage_path).unwrap();
    std::fs::write(stage_path.join("foreign.txt"), b"new owner's evidence").unwrap();
    let record = db.publication_intent(&write_id).unwrap().unwrap();

    verify_intent_evidence(&dirs, &record).unwrap();

    assert!(db.headless_publication().unwrap().active.is_none());
    assert_eq!(
        std::fs::read(stage_path.join("foreign.txt")).unwrap(),
        b"new owner's evidence"
    );
}

#[test]
fn b1_review_legacy_receipts_require_exact_evidence_without_guessing_install_stage() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/legacy.dll";
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "b1-review-legacy-stage",
            None,
            vec![source_fact_from_bytes_at_layer(
                path,
                SourceLayer::ModOverlay,
                b"complete",
            )],
            None,
        ),
    )
    .unwrap();
    let paths = publication_paths(&dirs, write.id());
    let receipt = std::fs::read(paths.stage.join("intent.json")).unwrap();
    let old_format: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    assert!(old_format.get("install_stage").is_none());
    let before = db.headless_publication().unwrap();
    let db = Mutex::new(db);

    let error = verify_publication(&dirs, &db, &transition, write.id()).unwrap_err();
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(write.id()));
    assert!(diagnostic.contains("no authenticated location"));
    assert!(diagnostic.contains("do not guess or adopt"));
    assert!(diagnostic.contains("verify-publication"));
    assert!(!diagnostic.contains(dirs.staging_dir().to_str().unwrap()));
    assert_eq!(db.lock().headless_publication().unwrap(), before);
    assert_eq!(
        std::fs::read(paths.stage.join("intent.json")).unwrap(),
        receipt
    );

    evidence_fact(&dirs, path, b"complete");
    verify_publication(&dirs, &db, &transition, write.id()).unwrap();
    assert!(db.lock().headless_publication().unwrap().active.is_none());
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join(path)).unwrap(),
        b"complete"
    );
}

#[test]
fn b1_review_mixed_startup_evidence_remains_blocked_without_repair() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let first = "BepInEx/plugins/Interrupted/first.dll";
    let second = "BepInEx/plugins/Interrupted/second.dll";
    let before = vec![
        evidence_fact(&dirs, first, b"old first"),
        evidence_fact(&dirs, second, b"old second"),
    ];
    let affected = vec![
        source_fact_from_bytes_at_layer(first, SourceLayer::ModOverlay, b"new first"),
        source_fact_from_bytes_at_layer(second, SourceLayer::ModOverlay, b"new second"),
    ];
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("b1-review-mixed-startup", None, affected, None).with_before(before),
    )
    .unwrap();
    let paths = publication_paths(&dirs, write.id());
    let receipt_before = std::fs::read(paths.stage.join("intent.json")).unwrap();
    let write_id = write.id().to_owned();
    let stage = crate::ops::staging_tempdir(&dirs).unwrap();
    std::fs::create_dir_all(stage.path().join("BepInEx/plugins/Interrupted")).unwrap();
    std::fs::write(stage.path().join(second), b"new second").unwrap();
    std::fs::write(dirs.mod_overlay().join(first), b"new first").unwrap();
    drop(write);
    drop(transition);
    drop(db);

    let db = Mutex::new(Database::open(&dirs.db_path()).unwrap());
    let state_before = db.lock().headless_publication().unwrap();
    let dirty_before = db.lock().certification_dirty_reason().unwrap();
    assert!(dirty_before.is_some());
    let intent_before = db.lock().publication_intent(&write_id).unwrap().unwrap();
    let guard = TransitionGuard::try_acquire(&dirs).unwrap();
    let ready = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(crate::server_transition::test_prepare_stopped(
            guard,
            &dirs,
            false,
            false,
            false,
            |_| anyhow::bail!("synthetic recovery must not unmount anything"),
        ))
        .unwrap();

    recover_write(&dirs, &db, &ready, &write_id)
        .expect_err("mixed evidence must never be guessed into ExactOld or ExactNew");

    assert_eq!(db.lock().headless_publication().unwrap(), state_before);
    assert_eq!(
        db.lock().certification_dirty_reason().unwrap(),
        dirty_before
    );
    let intent_after = db.lock().publication_intent(&write_id).unwrap().unwrap();
    assert!(same_publication_intent(&intent_before, &intent_after));
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join(first)).unwrap(),
        b"new first"
    );
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join(second)).unwrap(),
        b"old second"
    );
    assert_eq!(
        std::fs::read(stage.path().join(second)).unwrap(),
        b"new second"
    );
    assert_eq!(
        std::fs::read(paths.stage.join("intent.json")).unwrap(),
        receipt_before
    );
    assert!(!paths.final_path.exists());
}

#[test]
fn b1_verify_refuses_final_target_while_stale_old_only_path_remains() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let old = evidence_fact(&dirs, "BepInEx/plugins/old-only.txt", b"old");
    let target = source_fact_from_bytes_at_layer(
        "BepInEx/plugins/new-only.txt",
        SourceLayer::ModOverlay,
        b"new",
    );
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("verify-stale-old-path", None, vec![target], None)
            .with_before(vec![old.clone()]),
    )
    .unwrap();
    std::fs::write(
        dirs.mod_overlay().join("BepInEx/plugins/new-only.txt"),
        b"new",
    )
    .unwrap();
    let write_id = write.id().to_owned();
    let db = Mutex::new(db);

    assert!(verify_publication(&dirs, &db, &transition, &write_id).is_err());
    assert_eq!(
        db.lock().headless_publication().unwrap().active.as_deref(),
        Some(write_id.as_str())
    );
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join("BepInEx/plugins/old-only.txt")).unwrap(),
        b"old"
    );
    assert_eq!(
        std::fs::read(dirs.mod_overlay().join("BepInEx/plugins/new-only.txt")).unwrap(),
        b"new"
    );
}

#[test]
fn b1_verify_seals_exact_final_state_with_target_retirement() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/verified.txt";
    let old = evidence_fact(&dirs, path, b"old");
    let target = source_fact_from_bytes_at_layer(path, SourceLayer::ModOverlay, b"new");
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new("verify-restored-final", None, vec![target], None)
            .with_before(vec![old.clone()])
            .with_retirements(vec![RetirementWitness {
                source_path: old.path.clone(),
                prior_sha256: old.sha256.clone().unwrap(),
                role: "plugin".into(),
                reason: "verified replacement".into(),
            }]),
    )
    .unwrap();
    std::fs::write(dirs.mod_overlay().join(path), b"new").unwrap();
    let write_id = write.id().to_owned();

    verify_publication(&dirs, &Mutex::new(db), &transition, &write_id).unwrap();

    assert_eq!(
        std::fs::read(dirs.mod_overlay().join(path)).unwrap(),
        b"new"
    );
}

#[test]
fn b1_verify_seals_exact_restored_old_state_without_target_retirement() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let old = evidence_fact(&dirs, "BepInEx/plugins/old.txt", b"old");
    let retirement = RetirementWitness {
        source_path: old.path.clone(),
        prior_sha256: old.sha256.clone().unwrap(),
        role: "plugin".into(),
        reason: "target replacement".into(),
    };
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "verify-restored-old",
            None,
            vec![source_fact_from_bytes_at_layer(
                "BepInEx/plugins/new.txt",
                SourceLayer::ModOverlay,
                b"new",
            )],
            None,
        )
        .with_before(vec![old])
        .with_retirements(vec![retirement]),
    )
    .unwrap();
    let stage = publication_paths(&dirs, write.id()).stage;
    let db = Mutex::new(db);

    let stamp = verify_publication(&dirs, &db, &transition, write.id()).unwrap();

    assert!(stamp.revision > 0);
    assert_eq!(db.lock().headless_publication().unwrap().active, None);
    assert_eq!(
        db.lock()
            .conn()
            .query_row("SELECT count(*) FROM headless_retirements", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0,
        "old-state recovery must not apply target retirement witnesses"
    );
    assert!(
        stage.exists(),
        "verification must not move or clean receipt evidence"
    );
    assert!(!dirs.staging_dir().join("headless-publication").exists());
}

#[test]
fn b1_verify_cli_is_read_only_for_an_unresolved_write() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let db = Database::open(&dirs.db_path()).unwrap();
    let transition = TransitionGuard::try_acquire(&dirs).unwrap();
    let path = "BepInEx/plugins/verify.txt";
    let write = PublicationWrite::begin(
        &dirs,
        &db,
        &transition,
        WriteIntent::new(
            "verify-only",
            None,
            vec![source_fact_from_bytes_at_layer(
                path,
                SourceLayer::ModOverlay,
                b"complete target bytes",
            )],
            None,
        ),
    )
    .unwrap();
    let target = dirs.mod_overlay().join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, b"partial").unwrap();
    let before = db.headless_publication().unwrap();
    let dirty_before = db.certification_dirty_reason().unwrap();
    assert!(
        dirty_before.is_some(),
        "active write must remain uncertified"
    );
    let paths = publication_paths(&dirs, write.id());
    let stage_before = std::fs::read(paths.stage.join("intent.json")).unwrap();
    let publication_dir = dirs.headless_policy_publication_dir();
    let entries_before: BTreeSet<_> = std::fs::read_dir(&publication_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let write_id = write.id().to_owned();

    let error = verify_publication(&dirs, &Mutex::new(db), &transition, &write_id).unwrap_err();

    assert!(error.to_string().contains("unresolved") || error.to_string().contains("evidence"));
    let db = Database::open(&dirs.db_path()).unwrap();
    assert_eq!(db.headless_publication().unwrap(), before);
    assert_eq!(db.certification_dirty_reason().unwrap(), dirty_before);
    assert!(db.publication_intent(&write_id).unwrap().is_some());
    assert_eq!(std::fs::read(&target).unwrap(), b"partial");
    assert_eq!(
        std::fs::read(paths.stage.join("intent.json")).unwrap(),
        stage_before
    );
    assert!(
        paths.stage.exists(),
        "unresolved receipt must not be cleaned up"
    );
    assert!(
        !paths.final_path.exists(),
        "unresolved receipt must not be renamed"
    );
    let entries_after: BTreeSet<_> = std::fs::read_dir(&publication_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        entries_after, entries_before,
        "publication directory changed"
    );
}
