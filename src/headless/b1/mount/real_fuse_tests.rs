//! Real-FUSE B1 client tests: genuine fuse-overlayfs mounts through the
//! systemd user manager, proving the kernel copy-up, per-client isolation,
//! and immutable-lower guarantees that the synthetic projection models but
//! cannot demonstrate. Gated `#[ignore]` because CI has no FUSE permissions.

use super::*;
use crate::headless::b1::{token, upper, work, Generation, View};

fn write_at(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn read_at(root: &Path, relative: &str) -> Vec<u8> {
    std::fs::read(root.join(relative)).unwrap()
}

#[test]
#[ignore = "requires a systemd user manager with linger, fuse-overlayfs and fusermount3"]
fn b1_real_fuse_copy_up_isolation_and_immutable_lower() {
    if std::env::var_os("QUMA_B1_REAL_FUSE_CHILD").is_some() {
        real_copy_up_suite();
        return;
    }
    // Run in a child process so a leaked mount cannot poison the rest of
    // the suite; cleanup below is best-effort either way.
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "headless::b1::mount::real_fuse_tests::b1_real_fuse_copy_up_isolation_and_immutable_lower",
            "--nocapture",
        ])
        .env("QUMA_B1_REAL_FUSE_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success(), "real-FUSE child run failed: {status}");
}

fn real_copy_up_suite() {
    crate::overlay::check_prerequisites().expect("FUSE prerequisite blocker");
    let temp = tempfile::tempdir().unwrap();
    let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_owned());
    std::fs::create_dir_all(&dirs.headless_base).unwrap();
    write_at(&dirs.headless_base, "base.txt", b"base");
    for index in [1, 2] {
        std::fs::create_dir_all(dirs.headless_runtime(index)).unwrap();
        std::fs::create_dir_all(upper(&dirs, index)).unwrap();
        std::fs::create_dir_all(work(&dirs, index)).unwrap();
    }

    let generation = Generation {
        id: token(),
        key: "key".into(),
        lineage: "lineage".into(),
        revision: 1,
        certificate: "certificate".into(),
        files: Vec::new(),
        defaults: Vec::new(),
        launch_eligible: true,
        eft_version: "1.0.0".into(),
        layout: "b1".into(),
    };
    let generation_tree = tree(&dirs, &generation.id);
    write_at(
        &generation_tree,
        "BepInEx/plugins/TestMod/mod.dll",
        b"ORIGINAL",
    );

    let outcome = (|| -> Result<()> {
        let mut first = View::new(1);
        first.selected = Some(generation.selection());
        let mount_one = attach(&dirs, &dirs.headless_base, &first, &generation)?;
        first.mount = Some(mount_one.clone());
        save_view(&dirs, &first)?;

        let shared = "BepInEx/plugins/TestMod/mod.dll";
        assert_eq!(read_at(&mount_one.target, shared), b"ORIGINAL");
        assert_eq!(read_at(&mount_one.target, "base.txt"), b"base");

        // Kernel copy-up: a new file and an overwrite of lower content must
        // land in the client's own upper.
        write_at(&mount_one.target, "notes.txt", b"client1");
        assert_eq!(read_at(&upper(&dirs, 1), "notes.txt"), b"client1");
        write_at(&mount_one.target, shared, b"EDITED");
        assert_eq!(read_at(&upper(&dirs, 1), shared), b"EDITED");
        assert_eq!(
            read_at(&generation_tree, shared),
            b"ORIGINAL",
            "the shared generation lower was mutated"
        );

        // A second client on the same generation sees pristine content:
        // neither the new file nor the edit may cross over.
        let mut second = View::new(2);
        second.selected = Some(generation.selection());
        let mount_two = attach(&dirs, &dirs.headless_base, &second, &generation)?;
        second.mount = Some(mount_two.clone());
        save_view(&dirs, &second)?;
        assert_eq!(
            read_at(&mount_two.target, shared),
            b"ORIGINAL",
            "a client edit leaked into another client's view"
        );
        assert!(
            !mount_two.target.join("notes.txt").exists(),
            "a client file leaked into another client's view"
        );

        // The runtime proof binds the live mount connection: the recorded
        // identity verifies, and a forged mount id does not.
        verify(&dirs, &dirs.headless_base, &first, &mount_one)?;
        let mut tampered = mount_one.clone();
        tampered.mount_id += 1;
        assert!(
            verify(&dirs, &dirs.headless_base, &first, &tampered).is_err(),
            "a forged mount id must not verify against the live mount"
        );
        Ok(())
    })();

    // Best-effort detach from the durable views, whatever the outcome was.
    for index in [1, 2] {
        if let Ok(Some(view)) = read_view(&dirs, index) {
            if let Some(mount) = view.mount.clone() {
                let _ = detach(&dirs, &dirs.headless_base, &view, &mount);
            }
        }
    }
    outcome.expect("real-FUSE client guarantees");
    unmounted(&dirs, 1).expect("client 1 fully unmounted");
    unmounted(&dirs, 2).expect("client 2 fully unmounted");
    assert_eq!(
        read_at(&upper(&dirs, 1), "BepInEx/plugins/TestMod/mod.dll"),
        b"EDITED",
        "copy-up must survive in the durable upper after unmount"
    );
}

#[test]
#[ignore = "requires fuse-overlayfs and fusermount3"]
fn b1_real_fuse_refuses_foreign_backing_without_unmounting_it() {
    if std::env::var_os("QUMA_B1_REAL_FUSE_CHILD").is_some() {
        foreign_backing_suite();
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "headless::b1::mount::real_fuse_tests::b1_real_fuse_refuses_foreign_backing_without_unmounting_it",
            "--nocapture",
        ])
        .env("QUMA_B1_REAL_FUSE_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success(), "real-FUSE child run failed: {status}");
}

fn foreign_backing_suite() {
    crate::overlay::check_prerequisites().expect("FUSE prerequisite blocker");
    let temp = tempfile::tempdir().unwrap();
    let dirs = crate::dirs::QumaDirs::from_root(temp.path().to_owned());
    std::fs::create_dir_all(&dirs.headless_base).unwrap();
    std::fs::create_dir_all(dirs.headless_runtime(1)).unwrap();
    std::fs::create_dir_all(upper(&dirs, 1)).unwrap();
    std::fs::create_dir_all(work(&dirs, 1)).unwrap();
    let generation = Generation {
        id: token(),
        key: "key".into(),
        lineage: "lineage".into(),
        revision: 1,
        certificate: "certificate".into(),
        files: Vec::new(),
        defaults: Vec::new(),
        launch_eligible: true,
        eft_version: "1.0.0".into(),
        layout: "b1".into(),
    };
    std::fs::create_dir_all(tree(&dirs, &generation.id)).unwrap();
    let mut view = View::new(1);
    view.selected = Some(generation.selection());

    // Park a foreign fuse-overlayfs at the mount target, outside any
    // custody quma holds.
    let target = dirs.headless_runtime(1);
    let mut foreign = std::process::Command::new("fuse-overlayfs")
        .args([
            "-f",
            "-o",
            &format!(
                "lowerdir={},upperdir={},workdir={}",
                dirs.headless_base.display(),
                upper(&dirs, 1).display(),
                work(&dirs, 1).display()
            ),
        ])
        .arg(&target)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !super::mountinfo_contains(&std::fs::read("/proc/self/mountinfo").unwrap(), &target) {
        assert!(
            std::time::Instant::now() < deadline,
            "foreign mount never appeared"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let outcome = attach(&dirs, &dirs.headless_base, &view, &generation)
        .err()
        .expect("attaching over a foreign backing must be refused");
    assert!(outcome.to_string().contains("already mounted"), "{outcome}");
    assert!(
        super::mountinfo_contains(&std::fs::read("/proc/self/mountinfo").unwrap(), &target),
        "refusal must not unmount the foreign backing"
    );

    std::process::Command::new("fusermount3")
        .args(["-u"])
        .arg(&target)
        .status()
        .unwrap();
    let _ = foreign.kill();
    let _ = foreign.wait();
}
