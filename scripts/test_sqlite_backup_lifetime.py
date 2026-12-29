"""Exercise only self-created SQLite fixtures, including supervised failure paths."""

from contextlib import closing
import copy
import json
import multiprocessing
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
from urllib.parse import unquote, urlsplit

import sqlite_backup_lifetime as repro

SCRIPT = Path(__file__).with_name("sqlite_backup_lifetime.py")


class Commands:
    def __init__(self, *commands):
        self.commands = iter(commands)

    def send(self, message):
        pass

    def recv(self):
        command = next(self.commands)
        if isinstance(command, Exception):
            raise command
        return command


def blocked_peer(context, arm, pipe):
    threading.Event().wait()


def exited_peer(context, arm, pipe):
    raise SystemExit(9)


def passing_pair():
    held = {"main": True, "shm": True}
    control = dict(before=held.copy(), before_peer_close=held.copy(),
                   after_peer_close=held.copy(), sidecars_unchanged=True,
                   source_open_before_peer_close=True)
    hazard = dict(before=held.copy(), before_peer_close={"main": False, "shm": False},
                  source_open_before_peer_close=True,
                  unlink={"wal": "not_observed", "shm": "not_observed"},
                  deleted_descriptors=0)
    return control, hazard


def published_backup():
    document = Path(__file__).parents[1] / "docs" / "sqlite-recovery.md"
    code = document.read_text().split("```python\n", 1)[1].split("```", 1)[0]
    namespace = {}
    exec(compile(code, str(document), "exec"), namespace)
    return namespace["backup_before_restart"]


def fault_case(mode):
    roots, removed = [], []
    mkdtemp, rmtree = repro.tempfile.mkdtemp, repro.shutil.rmtree

    def allocate(*args, **kwargs):
        root = mkdtemp(*args, **kwargs)
        roots.append(Path(root))
        return root

    def remove(*args, **kwargs):
        assert not multiprocessing.active_children(), "cleanup preceded reaping"
        removed.append(args[0])
        return rmtree(*args, **kwargs)

    repro._peer_worker = blocked_peer if mode == "blocked" else exited_peer
    with mock.patch.object(repro.tempfile, "mkdtemp", allocate), \
         mock.patch.object(repro.shutil, "rmtree", remove):
        try:
            repro.run_fixture(timeout_seconds=0.8)
        except repro.FixtureError:
            pass
        else:
            raise AssertionError("worker fault produced success")
    assert roots and removed and all(not root.exists() for root in roots)
    assert not multiprocessing.active_children()
    print(json.dumps({"failed_closed": True, "reaped_before_cleanup": True}))


class SqliteBackupLifetimeTests(unittest.TestCase):
    def context(self):
        context = repro.FixtureContext()
        self.addCleanup(context.cleanup)
        return context

    def invoke(self, *args, env=None):
        return subprocess.run([sys.executable, str(SCRIPT), *args], env=env,
                              text=True, capture_output=True, timeout=30)

    def test_real_paired_run(self):
        report = repro.run_fixture()
        self.assertEqual(report["required_checks"], "passed")
        for stage in ["before", "before_peer_close", "after_peer_close"]:
            self.assertEqual(report["control"][stage], {"main": True, "shm": True})
        self.assertTrue(report["control"]["sidecars_unchanged"])
        self.assertEqual(report["hazard"]["before"], {"main": True, "shm": True})
        self.assertEqual(report["hazard"]["before_peer_close"], {"main": False, "shm": False})
        self.assertTrue(report["control"]["source_open_before_peer_close"])
        self.assertTrue(report["hazard"]["source_open_before_peer_close"])
        self.assertIn("python_version", report)
        self.assertIn("sqlite_version", report)

    def test_hazard_measured_before_peer_close(self):
        events = []
        exchange, snapshot, observe = repro._exchange, repro._snapshot, repro._observe_sidecars

        def exchanged(*args, **kwargs):
            result = exchange(*args, **kwargs)
            if kwargs.get("command"):
                events.append(kwargs["command"])
            return result

        def observed_locks(*args):
            result = snapshot(*args)
            events.append("absent" if result == {"main": False, "shm": False} else "held")
            return result

        def sidecars(pid, *args):
            os.kill(pid, 0)
            events.append("sidecars")
            return observe(pid, *args)

        with mock.patch.object(repro, "_exchange", exchanged), \
             mock.patch.object(repro, "_snapshot", observed_locks), \
             mock.patch.object(repro, "_observe_sidecars", sidecars):
            repro._run_arm(self.context(), "hazard", True, time.monotonic() + 20)
        wanted = ["held", "CLOSE_RAW", "PROVE_SOURCE_OPEN", "absent", "CLOSE", "sidecars"]
        indices = [events.index(item) for item in wanted]
        self.assertEqual(indices, sorted(indices), events)

    def test_premature_source_close_is_rejected(self):
        with mock.patch.object(repro, "_peer_worker", prematurely_closed_peer):
            with self.assertRaises(repro.FixtureError):
                repro._run_arm(self.context(), "hazard", True, time.monotonic() + 10)
        control, hazard = passing_pair()
        hazard["source_open_before_peer_close"] = False
        with self.assertRaises(repro.FixtureError):
            repro._validate_pair(control, hazard)

    def test_unlink_is_optional(self):
        control, hazard = passing_pair()
        self.assertIsNone(repro._validate_pair(control, hazard))
        self.assertNotIn("unlink reproduced", json.dumps(hazard))

    def test_control_failure_is_required(self):
        for field in ["after_peer_close", "sidecars_unchanged"]:
            control, hazard = passing_pair()
            control[field] = {"main": False, "shm": True} if field == "after_peer_close" else False
            with self.assertRaises(repro.FixtureError):
                repro._validate_pair(control, hazard)

    def test_hazard_lock_loss_is_required(self):
        for name in ["main", "shm"]:
            control, hazard = passing_pair()
            hazard["before_peer_close"][name] = True
            with self.assertRaises(repro.FixtureError):
                repro._validate_pair(control, hazard)

    def test_fdinfo_identity_and_ranges(self):
        identity = (os.makedev(8, 0x101), 456)
        record = "lock: 3: POSIX ADVISORY READ 123 08:101:456 1073741826 1073742335\n"
        self.assertEqual(repro._parse_fdinfo(record, 123, identity),
                         frozenset({(1073741826, 1073742335)}))
        self.assertEqual(repro._parse_fdinfo(record, 124, identity), frozenset())
        self.assertEqual(repro._parse_fdinfo(record, 123, (identity[0], 457)), frozenset())
        eof = "lock: 2: POSIX ADVISORY WRITE 123 08:101:456 0 EOF\n"
        self.assertEqual(repro._parse_fdinfo(eof, 123, identity), frozenset({(0, 2**64 - 1)}))
        blocked = "lock: 2: -> POSIX ADVISORY WRITE 123 08:101:456 0 EOF\n"
        self.assertEqual(repro._parse_fdinfo(blocked, 123, identity), frozenset())

    def test_malformed_lock_record_is_inconclusive(self):
        for record in ["lock: 1: POSIX ADVISORY READ ???\n",
                       "lock: 1: POSIX ADVISORY READ 123 00:01:bad_inode 0 EOF\n"]:
            with self.subTest(record=record), self.assertRaises(repro.FixtureError):
                repro._parse_fdinfo(record, 123, (1, 2))

    def test_ambiguous_lock_records_cannot_certify_absence(self):
        pid = os.getpid()
        for record in [f"lock: POSIX ADVISORY READ {pid} 00:01:2 1073741826 1073742335\n",
                       f"lock: 1: POSIX ADVISORY READ {pid} 00:01:2 1073741826 ->\n",
                       f"lock: 1: UNKNOWN ADVISORY READ {pid} 00:01:2 0 EOF\n",
                       f"lock: oops POSIX ADVISORY READ {pid} 00:01:2 0 EOF\n"]:
            with self.subTest(record=record), mock.patch.object(repro, "_inode_records", return_value=[record]):
                with self.assertRaises(repro.FixtureError):
                    repro._snapshot(pid, (1, 2), (1, 3))

    def test_known_non_posix_lock_is_not_counted(self):
        record = "lock: 1: FLOCK ADVISORY READ 123 00:01:2 0 EOF\n"
        self.assertEqual(repro._parse_fdinfo(record, 123, (1, 2)), frozenset())

    def test_partial_lock_is_not_absence(self):
        def records(pid, identity):
            end = 1073742334 if identity == (1, 2) else 128
            start = 1073741826 if identity == (1, 2) else 128
            return [f"lock: 1: POSIX ADVISORY READ {pid} 00:01:{identity[1]} {start} {end}\n"]
        with mock.patch.object(repro, "_inode_records", records):
            with self.assertRaises(repro.FixtureError):
                repro._snapshot(os.getpid(), (1, 2), (1, 3))

    def test_unreadable_fdinfo_is_inconclusive(self):
        with mock.patch.object(repro, "_inode_records", side_effect=PermissionError("denied")):
            with self.assertRaises(repro.FixtureError):
                repro._snapshot(os.getpid(), (1, 2), (1, 3))

    def test_missing_descriptor_is_inconclusive(self):
        with self.assertRaises(repro.FixtureError):
            repro._snapshot(os.getpid(), (0, 0), (0, 1))

    def test_workers_reject_external_root(self):
        with tempfile.TemporaryDirectory() as sentinel:
            for worker in [repro._peer_worker, repro._holder_worker]:
                with mock.patch.object(repro.sqlite3, "connect", side_effect=AssertionError("opened")):
                    with self.assertRaises(repro.FixtureError):
                        worker(sentinel, "control", Commands())
                self.assertEqual(list(Path(sentinel).iterdir()), [])
            with self.assertRaises(TypeError):
                repro.FixtureContext(sentinel)

    def test_workers_reject_changed_context_identity(self):
        context = self.context()
        with tempfile.TemporaryDirectory() as sentinel:
            changed = copy.copy(context)
            object.__setattr__(changed, "root", Path(sentinel))
            for worker in [repro._peer_worker, repro._holder_worker]:
                with self.assertRaises(repro.FixtureError):
                    worker(changed, "control", Commands())
            arm = context.validated_arm("control")
            (arm / "source.db").symlink_to(Path(sentinel) / "sentinel.db")
            with self.assertRaises(repro.FixtureError):
                context.validated_arm("control")
            (arm / "source.db").unlink()
            self.assertEqual(list(Path(sentinel).iterdir()), [])

    def test_replaced_arm_and_unsafe_mode_are_rejected(self):
        context = self.context()
        arm = context.validated_arm("control")
        saved = arm.with_name("saved-control")
        arm.rename(saved)
        arm.mkdir(mode=0o700)
        try:
            for worker in [repro._peer_worker, repro._holder_worker]:
                with self.assertRaises(repro.FixtureError):
                    worker(context, "control", Commands())
        finally:
            arm.rmdir()
            saved.rename(arm)
        arm.chmod(0o755)
        try:
            with self.assertRaises(repro.FixtureError):
                context.validated_arm("control")
        finally:
            arm.chmod(0o700)
        database = arm / "source.db"
        database.touch(mode=0o600)
        database.chmod(0o666)
        try:
            with self.assertRaises(repro.FixtureError):
                context.validated_arm("control")
        finally:
            database.unlink()
        with self.assertRaises(repro.FixtureError):
            context.validated_arm("unrecognized")

    def test_fixed_database_opens_stay_in_validated_root(self):
        context = self.context()
        arm = context.validated_arm("control")
        native_connect, native_open = sqlite3.connect, os.open
        sqlite_paths, raw_paths = [], []

        def connect(path, *args, **kwargs):
            candidate = Path(unquote(urlsplit(path).path)) if kwargs.get("uri") else Path(path)
            self.assertEqual(candidate.parent, arm)
            self.assertIn(candidate.name, ("source.db", "backup.db"))
            sqlite_paths.append(candidate)
            return native_connect(path, *args, **kwargs)

        def raw_open(path, *args, **kwargs):
            self.assertEqual(Path(path).parent, arm)
            self.assertIn(Path(path).name, ("source.db", "source.db-wal", "source.db-shm"))
            raw_paths.append(Path(path))
            return native_open(path, *args, **kwargs)

        with mock.patch.object(repro.sqlite3, "connect", connect), mock.patch.object(repro.os, "open", raw_open):
            repro._peer_worker(context, "control", Commands("CLOSE"))
            repro._holder_worker(context, "control", Commands("STOP"))
        self.assertEqual(len(sqlite_paths), 4)
        self.assertEqual(len(raw_paths), 3)

    def test_sidecar_observation_error_is_not_optional_absence(self):
        with mock.patch.object(repro, "_observe_sidecars", side_effect=PermissionError("denied")):
            with self.assertRaises(repro.FixtureError):
                repro.run_fixture()

    def test_cli_rejects_external_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            sentinel = Path(directory) / "sentinel.db"
            sentinel.write_bytes(b"never open this fixture")
            for args in [[str(sentinel)], ["--database", str(sentinel)], ["--worker", str(sentinel)]]:
                result = self.invoke(*args)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn('"required_checks": "passed"', result.stdout)
                self.assertEqual(sentinel.read_bytes(), b"never open this fixture")

    def test_quma_environment_does_not_select_database(self):
        with tempfile.TemporaryDirectory() as directory:
            sentinel = Path(directory) / "quartermaster.db"
            sentinel.write_bytes(b"untouched")
            env = dict(os.environ, QUMA_DIR=directory, QUMA_SPT_DIR=directory)
            result = self.invoke(env=env)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout)["required_checks"], "passed")
            self.assertEqual(sentinel.read_bytes(), b"untouched")
            self.assertEqual(list(Path(directory).iterdir()), [sentinel])

    def test_connection_with_does_not_close(self):
        with sqlite3.connect(":memory:") as source, sqlite3.connect(":memory:") as target:
            source.backup(target)
        try:
            self.assertEqual(source.execute("SELECT 1").fetchone(), (1,))
            self.assertEqual(target.execute("SELECT 1").fetchone(), (1,))
        finally:
            source.close()
            target.close()

    def test_explicit_closing_closes_both_before_restart_boundary(self):
        for failure in [False, True]:
            try:
                with closing(sqlite3.connect(":memory:")) as source, \
                     closing(sqlite3.connect(":memory:")) as target:
                    source.backup(target)
                    if failure:
                        raise RuntimeError("injected backup error")
            except RuntimeError:
                pass
            for connection in [source, target]:
                with self.assertRaises(sqlite3.ProgrammingError):
                    connection.execute("SELECT 1")

    def test_published_backup_rejects_missing_source(self):
        with tempfile.TemporaryDirectory() as root:
            source, destination = Path(root) / "missing.db", Path(root) / "backup.db"
            with self.assertRaises(sqlite3.OperationalError):
                published_backup()(source, destination)
            self.assertFalse(source.exists())
            self.assertFalse(destination.exists())

    def test_published_backup_escapes_existing_source(self):
        with tempfile.TemporaryDirectory() as root:
            source, destination = Path(root) / "source #?%.db", Path(root) / "backup.db"
            with closing(sqlite3.connect(source)) as seed:
                seed.execute("CREATE TABLE example(value INTEGER)")
                seed.execute("INSERT INTO example VALUES(42)")
                seed.commit()
            published_backup()(source, destination)
            with closing(sqlite3.connect(destination)) as backup:
                self.assertEqual(backup.execute("SELECT value FROM example").fetchone(), (42,))
            self.assertEqual({path.name for path in Path(root).iterdir()}, {source.name, destination.name})

    def peer_failure(self, fail_open):
        connections = []
        native_connect = sqlite3.connect

        class FailingBackup(sqlite3.Connection):
            def backup(self, *args, **kwargs):
                raise RuntimeError("backup failed")

        def connect(path, *args, **kwargs):
            if Path(path).name == "backup.db" and fail_open:
                raise OSError("destination open failed")
            if not fail_open and Path(path).name == "source.db":
                kwargs["factory"] = FailingBackup
            connection = native_connect(path, *args, **kwargs)
            connections.append(connection)
            return connection

        with mock.patch.object(repro.sqlite3, "connect", connect):
            with self.assertRaises((OSError, RuntimeError)):
                repro._peer_worker(self.context(), "control", Commands("CLOSE"))
        self.assertEqual(len(connections), 1 if fail_open else 2)
        for connection in connections:
            with self.assertRaises(sqlite3.ProgrammingError):
                connection.execute("SELECT 1")

    def test_destination_open_failure_closes_source(self):
        self.peer_failure(True)

    def test_backup_failure_closes_both(self):
        self.peer_failure(False)

    def test_holder_cleanup_closes_sqlite_before_raw(self):
        for command in ["STOP", RuntimeError("injected holder failure")]:
            context = self.context()
            path = context.validated_arm("control") / "source.db"
            with closing(sqlite3.connect(path)) as seed:
                seed.execute("PRAGMA journal_mode=WAL").fetchone()
                seed.execute("CREATE TABLE probe(id INTEGER)")
                seed.commit()
            events = []
            native_connect, native_close = sqlite3.connect, os.close

            class Tracked(sqlite3.Connection):
                def close(self):
                    events.append("sqlite")
                    return super().close()

            def connect(*args, **kwargs):
                return native_connect(*args, factory=Tracked, **kwargs)

            def close(fd):
                events.append("raw")
                return native_close(fd)

            with mock.patch.object(repro.sqlite3, "connect", connect), mock.patch.object(repro.os, "close", close):
                try:
                    repro._holder_worker(context, "control", Commands(command))
                except RuntimeError:
                    if not isinstance(command, RuntimeError):
                        raise
            self.assertEqual(events[:2], ["sqlite", "sqlite"])
            self.assertEqual(events[2:], ["raw", "raw", "raw"])

    def test_incomplete_teardown_preserves_root(self):
        roots = []
        allocate = tempfile.mkdtemp

        def tracked_root(*args, **kwargs):
            root = allocate(*args, **kwargs)
            roots.append(Path(root))
            return root

        try:
            with mock.patch.object(repro.tempfile, "mkdtemp", tracked_root), \
                 mock.patch.object(repro, "_reap", side_effect=OSError("teardown interrupted")), \
                 mock.patch.object(repro.FixtureContext, "cleanup", autospec=True) as cleanup:
                with self.assertRaises(repro.FixtureError):
                    repro.run_fixture()
                cleanup.assert_not_called()
            self.assertTrue(roots[0].exists())
        finally:
            self.assertFalse(multiprocessing.active_children())
            for root in roots:
                repro.shutil.rmtree(root)

    def test_blocked_backup_times_out_and_reaps(self):
        self.run_fault("blocked")

    def test_worker_exit_fails_and_cleans(self):
        self.run_fault("exit")

    def run_fault(self, mode):
        child = subprocess.Popen([sys.executable, str(Path(__file__)), "--fault-case", mode],
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 text=True, start_new_session=True)
        try:
            stdout, stderr = child.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.communicate()
            self.fail("independent outer watchdog expired")
        self.assertEqual(child.returncode, 0, stderr)
        self.assertTrue(json.loads(stdout)["reaped_before_cleanup"])


def prematurely_closed_peer(context, arm, pipe):
    root = context.validated_arm(arm)
    with closing(sqlite3.connect(root / "source.db")) as source:
        source.execute("PRAGMA journal_mode=WAL").fetchone()
        source.execute("CREATE TABLE probe(id INTEGER)")
        source.commit()
        with closing(sqlite3.connect(root / "backup.db")) as target:
            source.backup(target)
    pipe.send("BACKUP_READY")
    while pipe.recv() != "CLOSE":
        pipe.send("SOURCE_OPEN")
    pipe.send("SOURCE_CLOSED")


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--fault-case":
        fault_case(sys.argv[2])
    else:
        unittest.main()
