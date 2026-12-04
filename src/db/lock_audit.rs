use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockKind {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessLock {
    kind: LockKind,
    start: u64,
    end: u64,
}

pub(crate) fn locks_held_on(path: &Path) -> Vec<ProcessLock> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let Ok(descriptors) = std::fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    let mut locks = Vec::new();
    for descriptor in descriptors.flatten() {
        let Ok(current) = std::fs::metadata(descriptor.path()) else {
            continue;
        };
        if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
            continue;
        }
        // The global /proc/locks iteration can omit held locks under unrelated
        // churn. Read inode-local records without opening the database inode.
        let info = Path::new("/proc/self/fdinfo").join(descriptor.file_name());
        if let Ok(records) = std::fs::read_to_string(info) {
            locks.extend(parse_locks(
                &records,
                std::process::id(),
                metadata.dev(),
                metadata.ino(),
            ));
        }
    }
    locks
}

pub(crate) fn holds_sqlite_locks(path: &Path) -> bool {
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    has_sqlite_locks(&locks_held_on(path), &locks_held_on(Path::new(&shm)))
}

fn has_sqlite_locks(main: &[ProcessLock], shm: &[ProcessLock]) -> bool {
    let covers = |locks: &[ProcessLock], start, end| {
        locks.iter().any(|lock| {
            matches!(lock.kind, LockKind::Read | LockKind::Write)
                && lock.start <= start
                && lock.end >= end
        })
    };
    covers(main, 1_073_741_826, 1_073_742_335) && covers(shm, 128, 128)
}

fn parse_locks(records: &str, pid: u32, dev: u64, ino: u64) -> Vec<ProcessLock> {
    records
        .lines()
        .filter_map(|line| {
            let line = line.strip_prefix("lock:").unwrap_or(line);
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() != 8
                || fields[1] != "POSIX"
                || fields[2] != "ADVISORY"
                || fields[4].parse::<u32>().ok()? != pid
            {
                return None;
            }
            let mut identity = fields[5].split(':');
            let major = u32::from_str_radix(identity.next()?, 16).ok()?;
            let minor = u32::from_str_radix(identity.next()?, 16).ok()?;
            let inode = identity.next()?.parse::<u64>().ok()?;
            if identity.next().is_some()
                || major != libc::major(dev)
                || minor != libc::minor(dev)
                || inode != ino
            {
                return None;
            }
            let kind = match fields[3] {
                "READ" => LockKind::Read,
                "WRITE" => LockKind::Write,
                _ => return None,
            };
            let start = fields[6].parse().ok()?;
            let end = if fields[7] == "EOF" {
                u64::MAX
            } else {
                fields[7].parse().ok()?
            };
            (start <= end).then_some(ProcessLock { kind, start, end })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reports_main_and_shm_for_live_wal_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        let db = crate::db::Database::open(&path).unwrap();
        db.conn()
            .execute_batch("CREATE TABLE audit_probe(v); INSERT INTO audit_probe VALUES(1);")
            .unwrap();
        let shm = dir.path().join("audit.db-shm");
        assert!(!locks_held_on(&path).is_empty());
        assert!(!locks_held_on(&shm).is_empty());
        assert!(holds_sqlite_locks(&path));
        drop(db);
        assert!(locks_held_on(&path).is_empty());
        assert!(!holds_sqlite_locks(&path));
        assert!(locks_held_on(&dir.path().join("absent.db")).is_empty());
    }

    #[test]
    fn parses_fdinfo_lock_records_without_metadata_noise() {
        let records = "pos:\t0\nflags:\t02100002\nmnt_id:\t32\nino:\t123\n\
            lock:\t1: POSIX ADVISORY READ 345 103:05:123 1073741826 1073742335\n";
        assert_eq!(
            parse_locks(records, 345, libc::makedev(0x103, 0x05), 123),
            vec![ProcessLock {
                kind: LockKind::Read,
                start: 1_073_741_826,
                end: 1_073_742_335,
            }]
        );
    }

    #[test]
    fn parses_only_active_matching_posix_locks() {
        let records = "1: POSIX ADVISORY READ 345 103:05:123 1073741826 1073742335\n\
            2: POSIX ADVISORY WRITE 345 103:05:123 128 EOF\n\
            3: POSIX ADVISORY READ 999 103:05:123 0 EOF\n\
            4: POSIX ADVISORY READ 345 103:05:124 0 EOF\n\
            5: POSIX ADVISORY READ 345 103:06:123 0 EOF\n\
            6: FLOCK ADVISORY READ 345 103:05:123 0 EOF\n\
            7: -> POSIX ADVISORY READ 345 103:05:123 0 EOF\n\
            8: POSIX ADVISORY UNKNOWN 345 103:05:123 0 EOF\n\
            9: POSIX ADVISORY READ 345 103:05:123 20 10\n\
            malformed\n";
        assert_eq!(
            parse_locks(records, 345, libc::makedev(0x103, 0x05), 123),
            vec![
                ProcessLock {
                    kind: LockKind::Read,
                    start: 1_073_741_826,
                    end: 1_073_742_335
                },
                ProcessLock {
                    kind: LockKind::Write,
                    start: 128,
                    end: u64::MAX
                },
            ]
        );
    }

    #[test]
    fn requires_main_and_shm_ranges_on_separate_inodes() {
        let main = [ProcessLock {
            kind: LockKind::Read,
            start: 1_073_741_826,
            end: 1_073_742_335,
        }];
        let shm = [ProcessLock {
            kind: LockKind::Read,
            start: 128,
            end: 128,
        }];
        assert!(has_sqlite_locks(&main, &shm));
        assert!(!has_sqlite_locks(&main, &[]));
        assert!(!has_sqlite_locks(&[], &shm));
        assert!(!has_sqlite_locks(&shm, &main));
        let short_main = [ProcessLock {
            kind: LockKind::Read,
            start: 1_073_741_826,
            end: 1_073_742_334,
        }];
        let wrong_shm = [ProcessLock {
            kind: LockKind::Read,
            start: 127,
            end: 127,
        }];
        assert!(!has_sqlite_locks(&short_main, &shm));
        assert!(!has_sqlite_locks(&main, &wrong_shm));
        let exclusive = [ProcessLock {
            kind: LockKind::Write,
            start: 0,
            end: u64::MAX,
        }];
        assert!(has_sqlite_locks(&exclusive, &exclusive));
    }
}
