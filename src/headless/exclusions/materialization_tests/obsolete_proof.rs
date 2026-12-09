use super::*;

#[test]
fn obsolete_hardlinked_verified_dll_refuses_start() {
    obsolete_unowned(
        "headless::exclusions::materialization_tests::obsolete_proof::obsolete_hardlinked_verified_dll_refuses_start",
        "diagnostic-publication-owned-v2-obsolete-hardlink",
        false,
    );
}

#[test]
fn obsolete_orphan_token_verified_dll_refuses_start() {
    obsolete_unowned(
        "headless::exclusions::materialization_tests::obsolete_proof::obsolete_orphan_token_verified_dll_refuses_start",
        "diagnostic-publication-owned-v2-obsolete-orphan-token",
        true,
    );
}

fn obsolete_unowned(name: &'static str, case: &'static str, orphan_token: bool) {
    test_support::run(name, case, move |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        let target = f.dirs.headless_upper(1).join(REL);
        write(&source, ONE);
        write(&target, ONE);
        let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
        prepare(&f, &spt, &guard).await;
        assert!(journal(&f.dirs)["materializations"]["files"][REL].is_null());
        let alias = f.dirs.root.join("operator-backup.dll");
        if orphan_token {
            let file = std::fs::File::open(&target).unwrap();
            let value = format!("v1:{}", "a".repeat(64));
            assert_eq!(
                unsafe {
                    libc::fsetxattr(
                        file.as_raw_fd(),
                        TOKEN.as_ptr(),
                        value.as_ptr().cast(),
                        value.len(),
                        libc::XATTR_CREATE,
                    )
                },
                0
            );
        } else {
            std::fs::hard_link(&target, &alias).unwrap();
        }
        std::fs::remove_file(source).unwrap();
        let before = std::fs::metadata(&target).unwrap();
        let token = xattr(&target, TOKEN);
        let receipt = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
        let journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 2).await;
        assert!(
            result.is_err(),
            "obsolete unowned DLL bypassed refusal: orphan_token={orphan_token}"
        );
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.nlink()),
            (before.dev(), before.ino(), before.nlink())
        );
        assert_eq!(std::fs::read(&target).unwrap(), ONE);
        assert_eq!(xattr(&target, TOKEN), token);
        assert_eq!(
            std::fs::read(state(&f.dirs, "preparation.json")).unwrap(),
            receipt
        );
        assert_eq!(
            std::fs::read(state(&f.dirs, "journal.json")).unwrap(),
            journal
        );
        if !orphan_token {
            let linked = std::fs::metadata(&alias).unwrap();
            assert_eq!((linked.dev(), linked.ino()), (before.dev(), before.ino()));
            assert_eq!(std::fs::read(alias).unwrap(), ONE);
        }
        preserved.assert_unchanged();
    });
}

#[test]
fn obsolete_genuine_owned_dll_retains_validated_ownership() {
    test_support::run(
        "headless::exclusions::materialization_tests::obsolete_proof::obsolete_genuine_owned_dll_retains_validated_ownership",
        "diagnostic-publication-owned-obsolete-genuine",
        |f| async move {
            let (http, spt) = test_support::empty_manifest_client().await;
            let preserved = Preserved::seed(&f.dirs);
            let source = f.dirs.mod_overlay().join(REL);
            write(&source, ONE);
            let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
            prepare(&f, &spt, &guard).await;
            assert_owned(&f.dirs, ONE);
            let old_journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
            let target = f.dirs.headless_upper(1).join(REL);
            let before = std::fs::metadata(&target).unwrap();
            let token = xattr(&target, TOKEN);
            std::fs::remove_file(source).unwrap();
            prepare(&f, &spt, &guard).await;
            assert_live_requests(&http, 2).await;
            assert_owned(&f.dirs, ONE);
            let after = std::fs::metadata(&target).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            assert_eq!(xattr(&target, TOKEN), token);
            assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), old_journal);
            preserved.assert_unchanged();
        },
    );
}
