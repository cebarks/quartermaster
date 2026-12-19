use super::*;

#[test]
fn synthetic_backend_projects_generation_base_then_private_upper_only_when_enabled() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_owned());
    let generation = token();
    let tree = tree(&dirs, &generation);
    let base = dirs.headless_base.clone();
    let upper = upper(&dirs, 1);
    let target = dirs.headless_runtime(1);
    for (root, contents) in [
        (&tree, b"generation".as_slice()),
        (&base, b"base"),
        (&upper, b"private"),
    ] {
        fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();
        fs::write(root.join("BepInEx/plugins/probe.dll"), contents).unwrap();
    }
    fs::create_dir_all(&work(&dirs, 1)).unwrap();
    fs::create_dir_all(&target).unwrap();
    let mut view = View::new(1);
    let selection = Selection {
        id: generation.clone(),
        certificate: "cert".into(),
        lineage: "lineage".into(),
        revision: 1,
    };
    view.pending = Some(selection);
    let projected = Generation {
        id: generation,
        key: "key".into(),
        lineage: "lineage".into(),
        revision: 1,
        certificate: "cert".into(),
        files: vec![],
        defaults: vec![],
        launch_eligible: true,
        eft_version: "eft".into(),
        layout: "SPT_Runtime".into(),
    };
    assert!(
        !synthetic::enabled(&dirs),
        "synthetic backend must be explicit opt-in"
    );
    enable_synthetic(&dirs).unwrap();
    let mount = attach(&dirs, &base, &view, &projected).unwrap();
    assert_eq!(
        fs::read(target.join("BepInEx/plugins/probe.dll")).unwrap(),
        b"private"
    );
    verify(&dirs, &base, &view, &mount).unwrap();
    detach(&dirs, &base, &view, &mount).unwrap();
    unmounted(&dirs, 1).unwrap();
    disable_synthetic(&dirs);
}

#[test]
fn b1_mount_generation_precedes_clean_game_in_lower_argument() {
    let generation = Path::new("/srv/quma/gen/tree");
    let game = Path::new("/srv/quma/headless");

    assert_eq!(
        ordered_lowerdir(generation, game).unwrap(),
        "/srv/quma/gen/tree:/srv/quma/headless"
    );
}

#[test]
fn b1_mount_unsupported_overlay_path_separators_are_rejected() {
    for path in ["/tmp/a:b", "/tmp/a,b", "/tmp/a\\b"] {
        assert!(
            validate_option_path(Path::new(path)).is_err(),
            "accepted {path}"
        );
    }
}

#[test]
fn b1_mount_container_must_see_same_fuse_root() {
    let runtime = tempfile::tempdir().unwrap();
    let hidden = tempfile::tempdir().unwrap();
    let table = b"41 25 0:39 / /opt/tarkov rw - fuse.fuse-overlayfs quma rw\n";
    verify_bound_root(table, runtime.path(), runtime.path()).unwrap();
    assert!(verify_bound_root(table, runtime.path(), hidden.path()).is_err());
    assert!(verify_bound_root(b"", runtime.path(), runtime.path()).is_err());
}

#[test]
fn b1_mount_actual_runtime_path_preserves_hyphens() {
    let dirs = QumaDirs::from_root("/srv/quma-test".into());
    let path = dirs.headless_runtime(1);
    let row = format!(
        "41 25 0:39 / {} rw,nosuid shared:1 - fuse.fuse-overlayfs quma rw\n",
        path.display()
    );
    assert_eq!(find_fuse_mount_id(row.as_bytes(), &path).unwrap(), 41);
}

#[test]
fn b1_mount_mountinfo_requires_fuse_overlay_and_exact_decoded_target() {
    let table = b"41 25 0:39 / /srv/quma/client\\040one rw,nosuid - fuse.fuse-overlayfs quma rw\n";

    assert!(mountinfo_contains(table, Path::new("/srv/quma/client one")));
    assert!(!mountinfo_contains(table, Path::new("/srv/quma/client")));
    assert!(!mountinfo_contains(
        b"41 25 0:39 / /srv/quma/client\\040one rw - ext4 /dev/sda rw\n",
        Path::new("/srv/quma/client one")
    ));
}

#[test]
fn b1_mount_malformed_mountinfo_escape_is_not_mount_evidence() {
    assert!(!mountinfo_contains(
        b"41 25 0:39 / /srv/quma/client\\09x rw - fuse.fuse-overlayfs quma rw\n",
        Path::new("/srv/quma/client\tx")
    ));
}

#[test]
fn b1_review_mount_absence_rejects_any_filesystem_at_or_below_target() {
    let target = Path::new("/srv/quma/client");
    let root = "1 0 8:1 / / rw - ext4 /dev/sda rw\n";
    require_no_mounts(root.as_bytes(), target).unwrap();
    require_no_mounts(
        format!("{root}2 1 0:2 / /srv/quma/client-two rw - tmpfs tmpfs rw\n").as_bytes(),
        target,
    )
    .unwrap();
    for row in [
        "2 1 0:2 / /srv/quma/client rw - fuse.fuse-overlayfs quma rw\n",
        "2 1 8:1 / /srv/quma/client rw - ext4 /dev/sda rw\n",
        "2 1 0:2 / /srv/quma/client/nested rw - tmpfs tmpfs rw\n",
    ] {
        assert!(require_no_mounts(format!("{root}{row}").as_bytes(), target).is_err());
    }
    assert!(require_no_mounts(
        b"2 1 8:1 / /srv/quma/client\\040one rw - ext4 /dev/sda rw\n",
        Path::new("/srv/quma/client one"),
    )
    .is_err());
}

#[test]
fn b1_review_mount_absence_rejects_missing_or_malformed_evidence() {
    for table in [
        b"".as_slice(),
        b"\n",
        b"truncated mountinfo\n",
        b"1 0 8:1 / / rw -\n",
        b"1 0 8:1 / / rw - ext4\n",
        b"bad-id 0 8:1 / / rw - ext4 /dev/sda rw\n",
        b"1 0 8:1 / /srv/quma/client\\09x rw - ext4 /dev/sda rw\n",
    ] {
        assert!(require_no_mounts(table, Path::new("/srv/quma/client")).is_err());
    }
}

#[test]
fn b1_mount_process_start_identity_uses_proc_stat_field_22() {
    let stat =
        "42 (fuse-overlayfs (worker)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 9191 20";

    assert_eq!(proc_start_time(stat).unwrap(), 9191);
    assert!(proc_start_time("42 (truncated) S 1 2").is_err());
}
