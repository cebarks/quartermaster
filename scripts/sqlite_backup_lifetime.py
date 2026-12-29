#!/usr/bin/env python3
"""Model SQLite backup-peer lock loss using only fresh, private Linux fixtures.

This is not a backup/recovery tool or an exact Quartermaster binary test.
The wait budget cannot interrupt synchronous process creation.
"""

from contextlib import closing
from dataclasses import dataclass
import argparse
import json
import multiprocessing
import os
from pathlib import Path
import platform
import shutil
import sqlite3
import stat
import sys
import tempfile
import time


class FixtureError(RuntimeError):
    """Required evidence or fixture safety could not be established."""


class _UnreapedWorker(FixtureError):
    """Preserve the root because a worker may still hold it."""


def _identity(path):
    metadata = path.lstat()
    return metadata.st_dev, metadata.st_ino


@dataclass(frozen=True, init=False)
class FixtureContext:
    root: Path
    identities: tuple
    owner: int

    def __init__(self):
        root = Path(tempfile.mkdtemp(prefix="quma-sqlite-lifetime-"))
        try:
            for arm in ("control", "hazard"):
                (root / arm).mkdir(mode=0o700)
            object.__setattr__(self, "root", root)
            object.__setattr__(self, "identities", tuple(_identity(p) for p in
                               (root, root / "control", root / "hazard")))
            object.__setattr__(self, "owner", os.getpid())
        except BaseException:
            shutil.rmtree(root)
            raise

    def _directory(self, path, identity):
        metadata = path.lstat()
        if (not stat.S_ISDIR(metadata.st_mode)
                or (metadata.st_dev, metadata.st_ino) != identity
                or metadata.st_uid != os.geteuid() or metadata.st_mode & 0o077):
            raise FixtureError("fixture directory identity/ownership changed")

    def validated_arm(self, arm):
        if arm not in ("control", "hazard"):
            raise FixtureError("unknown fixture arm")
        parent = multiprocessing.parent_process()
        if self.owner != os.getpid() and (parent is None or parent.pid != self.owner):
            raise FixtureError("context is not owned by this supervisor")
        self._directory(self.root, self.identities[0])
        root = self.root / arm
        self._directory(root, self.identities[1 if arm == "control" else 2])
        for name in ("source.db", "backup.db"):
            for suffix in ("", "-wal", "-shm", "-journal"):
                path = root / (name + suffix)
                try:
                    metadata = path.lstat()
                except FileNotFoundError:
                    continue
                if (not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1
                        or metadata.st_uid != os.geteuid() or metadata.st_mode & 0o022):
                    raise FixtureError("unsafe fixed-name fixture entry")
        return root

    def cleanup(self):
        if self.owner != os.getpid():
            raise FixtureError("only the supervisor may remove a fixture")
        if not self.root.exists():
            return
        self._directory(self.root, self.identities[0])
        for index, arm in enumerate(("control", "hazard"), 1):
            self._directory(self.root / arm, self.identities[index])
        shutil.rmtree(self.root)


def _validated_root(context, arm):
    if type(context) is not FixtureContext:
        raise FixtureError("worker requires a fresh fixture context, not a path")
    return context.validated_arm(arm)


def _parse_fdinfo(records, pid, identity):
    locks = set()
    for line in records.splitlines():
        if not line.startswith("lock:"):
            continue
        fields = line.removeprefix("lock:").split()
        try:
            if not fields or not fields[0].endswith(":") or int(fields[0][:-1]) < 0:
                raise ValueError("invalid lock ordinal")
            blocked = len(fields) > 1 and fields[1] == "->"
            if blocked:
                fields.pop(1)
            if len(fields) != 8:
                raise ValueError("unknown lock record")
            if fields[1] in ("FLOCK", "OFDLCK", "LEASE"):
                continue
            if fields[1] != "POSIX" or fields[2] != "ADVISORY" or fields[3] not in ("READ", "WRITE"):
                raise ValueError("unknown lock record")
            owner = int(fields[4])
            major, minor, inode = fields[5].split(":")
            device = os.makedev(int(major, 16), int(minor, 16))
            inode = int(inode)
            start = int(fields[6])
            end = 2**64 - 1 if fields[7] == "EOF" else int(fields[7])
            if start < 0 or end < start:
                raise ValueError("invalid range")
        except (ValueError, OverflowError) as error:
            raise FixtureError("unparseable fdinfo lock evidence") from error
        if not blocked and owner == pid and (device, inode) == identity:
            locks.add((start, end))
    return frozenset(locks)


def _inode_records(pid, identity):
    records = []
    for descriptor in (Path("/proc") / str(pid) / "fd").iterdir():
        try:
            metadata = descriptor.stat()
        except FileNotFoundError:
            continue
        if (metadata.st_dev, metadata.st_ino) == identity:
            info = Path("/proc") / str(pid) / "fdinfo" / descriptor.name
            records.append(info.read_text())
    if not records:
        raise FixtureError("no matching live descriptor: lock evidence is inconclusive")
    return records


def _snapshot(pid, main, shm):
    result = {}
    try:
        for name, identity, start, end in (("main", main, 1073741826, 1073742335),
                                           ("shm", shm, 128, 128)):
            locks = set()
            for records in _inode_records(pid, identity):
                locks.update(_parse_fdinfo(records, pid, identity))
            held = any(low <= start and high >= end for low, high in locks)
            if not held and any(low <= end and high >= start for low, high in locks):
                raise FixtureError("partial lock coverage is not verified absence")
            result[name] = held
    except OSError as error:
        raise FixtureError("unreadable inode-local lock evidence") from error
    return result


def _peer_worker(context, arm, pipe):
    root = _validated_root(context, arm)
    source = sqlite3.connect(root / "source.db")
    try:
        source.execute("PRAGMA journal_mode=WAL").fetchone()
        source.execute("CREATE TABLE probe(id INTEGER PRIMARY KEY)")
        source.execute("INSERT INTO probe VALUES(1)")
        source.commit()
        with source:
            with closing(sqlite3.connect(root / "backup.db")) as target:
                source.backup(target)
        pipe.send("BACKUP_READY")
        while True:
            command = pipe.recv()
            if command == "CLOSE":
                break
            if command != "PROVE_SOURCE_OPEN" or source.execute("SELECT 1").fetchone() != (1,):
                raise FixtureError("peer source-liveness protocol failed")
            pipe.send("SOURCE_OPEN")
    finally:
        source.close()
    pipe.send("SOURCE_CLOSED")


def _holder_worker(context, arm, pipe):
    root = _validated_root(context, arm)
    writer = reader = None
    raw = []
    try:
        writer = sqlite3.connect(root / "source.db")
        reader = sqlite3.connect((root / "source.db").as_uri() + "?mode=ro", uri=True)
        for connection in (writer, reader):
            cursor = connection.execute("PRAGMA schema_version")
            cursor.fetchone()
            cursor.close()
        for suffix in ("", "-wal", "-shm"):
            raw.append(os.open(root / ("source.db" + suffix), os.O_RDONLY | os.O_NOFOLLOW))
        pipe.send("HOLDER_READY")
        while True:
            command = pipe.recv()
            if command == "STOP":
                break
            if command == "CLOSE_RAW":
                while raw:
                    os.close(raw.pop())
            elif command != "RETAIN_RAW":
                raise FixtureError("unknown holder command")
            pipe.send("INTERVENTION_DONE")
    finally:
        try:
            if reader is not None:
                reader.close()
        finally:
            try:
                if writer is not None:
                    writer.close()
            finally:
                while raw:
                    os.close(raw.pop())
    pipe.send("STOPPED")


def _exchange(pipe, worker, deadline, expected, *, command=None):
    if command is not None:
        pipe.send(command)
    remaining = deadline - time.monotonic()
    if remaining <= 0 or not pipe.poll(remaining):
        raise FixtureError("fixture deadline expired")
    try:
        message = pipe.recv()
    except (EOFError, ConnectionError) as error:
        raise FixtureError("worker exited before expected evidence") from error
    if message != expected:
        raise FixtureError("unexpected worker response")
    return message


def _observe_sidecars(pid, paths, identities):
    unlink, unchanged = {}, True
    for name, path, identity in zip(("wal", "shm"), paths, identities):
        try:
            current = _identity(path)
        except FileNotFoundError:
            unlink[name], unchanged = "observed", False
        else:
            if current != identity:
                raise FixtureError("unexpected sidecar replacement")
            unlink[name] = "not_observed"
    deleted = 0
    for descriptor in (Path("/proc") / str(pid) / "fd").iterdir():
        metadata = descriptor.stat()
        if (metadata.st_dev, metadata.st_ino) in identities and metadata.st_nlink == 0:
            deleted += 1
    return dict(unlink=unlink, deleted_descriptors=deleted, unchanged=unchanged)


def _reap(workers):
    alive = []
    for worker in workers:
        if worker.is_alive():
            worker.terminate()
        worker.join(2)
        if worker.is_alive():
            worker.kill()
            worker.join(2)
        if worker.is_alive():
            alive.append(worker)
    if alive:
        raise _UnreapedWorker("worker could not be reaped; preserving fixture root")


def _run_arm(context, arm, hazard, deadline):
    root = _validated_root(context, arm)
    workers, pipes = [], []
    spawn = multiprocessing.get_context("spawn")

    def start(target, name):
        parent, child = spawn.Pipe()
        pipes.append(parent)
        worker = spawn.Process(target=target, args=(context, arm, child), name=name)
        try:
            worker.start()
            workers.append(worker)
        finally:
            child.close()
        return parent, worker

    try:
        peer_pipe, peer = start(_peer_worker, "sqlite-backup-peer")
        _exchange(peer_pipe, peer, deadline, "BACKUP_READY")
        holder_pipe, holder = start(_holder_worker, "sqlite-holder")
        _exchange(holder_pipe, holder, deadline, "HOLDER_READY")
        main = _identity(root / "source.db")
        paths = [root / "source.db-wal", root / "source.db-shm"]
        identities = [_identity(path) for path in paths]
        before = _snapshot(holder.pid, main, identities[1])
        if before != {"main": True, "shm": True}:
            raise FixtureError("holder baseline locks were not established")
        _exchange(holder_pipe, holder, deadline, "INTERVENTION_DONE",
                  command="CLOSE_RAW" if hazard else "RETAIN_RAW")
        _exchange(peer_pipe, peer, deadline, "SOURCE_OPEN", command="PROVE_SOURCE_OPEN")
        _inode_records(peer.pid, main)
        before_close = _snapshot(holder.pid, main, identities[1])
        _exchange(peer_pipe, peer, deadline, "SOURCE_CLOSED", command="CLOSE")
        peer.join(max(0, deadline - time.monotonic()))
        if peer.exitcode != 0:
            raise FixtureError("backup peer failed to exit cleanly")
        result = dict(before=before, before_peer_close=before_close,
                      source_open_before_peer_close=True)
        if not hazard:
            result["after_peer_close"] = _snapshot(holder.pid, main, identities[1])
        observed = _observe_sidecars(holder.pid, paths, identities)
        if hazard:
            result.update(unlink=observed["unlink"], deleted_descriptors=observed["deleted_descriptors"])
        else:
            result["sidecars_unchanged"] = observed["unchanged"]
        _exchange(holder_pipe, holder, deadline, "STOPPED", command="STOP")
        holder.join(max(0, deadline - time.monotonic()))
        if holder.exitcode != 0:
            raise FixtureError("holder failed to exit cleanly")
        return result
    finally:
        try:
            try:
                _reap(workers)
            finally:
                for pipe in pipes:
                    pipe.close()
        except BaseException as error:
            raise _UnreapedWorker("incomplete teardown; preserving fixture root") from error


def _validate_pair(control, hazard):
    held = {"main": True, "shm": True}
    if (any(control.get(stage) != held for stage in ("before", "before_peer_close", "after_peer_close"))
            or control.get("sidecars_unchanged") is not True
            or any(arm.get("source_open_before_peer_close") is not True for arm in (control, hazard))
            or hazard.get("before") != held
            or hazard.get("before_peer_close") != {"main": False, "shm": False}):
        raise FixtureError("required control/lock-loss evidence failed")


def run_fixture(timeout_seconds=20.0):
    """Budget readiness/backup/IPC waits, not synchronous Process.start itself.

    Elapsed launch time consumes the budget once start returns. External
    supervision is required for a strict command-wide process-creation bound.
    """
    deadline = time.monotonic() + timeout_seconds
    if sys.platform != "linux" or not Path("/proc/self/fdinfo").is_dir():
        raise FixtureError("Linux with readable inode-local procfs evidence is required")
    context = FixtureContext()
    safe_cleanup = True
    try:
        control = _run_arm(context, "control", False, deadline)
        hazard = _run_arm(context, "hazard", True, deadline)
        _validate_pair(control, hazard)
        return dict(python_version=platform.python_version(), sqlite_version=sqlite3.sqlite_version,
                    control=control, hazard=hazard, required_checks="passed")
    except _UnreapedWorker:
        safe_cleanup = False
        raise
    except (OSError, sqlite3.Error, EOFError) as error:
        raise FixtureError("fixture failed before evidence was complete") from error
    finally:
        if safe_cleanup:
            context.cleanup()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args(argv)
    try:
        result = run_fixture()
    except FixtureError as error:
        print(f"SQLite fixture failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
