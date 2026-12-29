#!/usr/bin/env python3
"""Compare two private JSON reports. See docs/headless-immutable-generations.md."""
import json
import re
import sys
from pathlib import Path, PurePosixPath


def unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate field")
    return fields


def load(path):
    with Path(path).open(encoding="utf-8") as stream:
        report = json.load(stream, object_pairs_hook=unique_fields)
    if not isinstance(report, dict):
        raise ValueError("invalid report")
    for key in ("host_id", "socket", "graphroot", "runroot"):
        value = report.get(key)
        if not isinstance(value, str) or not value or value != value.strip():
            raise ValueError("invalid identity")
    uid = report.get("uid")
    if type(uid) is not int or not 0 < uid < 2**32 - 1:
        raise ValueError("expected rootless UID")
    ids = report.get("managed_ids")
    if not isinstance(ids, list) or not ids or not all(
        isinstance(item, str) and re.fullmatch(r"[0-9a-f]{64}", item) for item in ids
    ) or len(set(ids)) != len(ids):
        raise ValueError("invalid inventory")
    if report.get("local_inspect_ok") is not True:
        raise ValueError("unverified local inspection")
    return report


def absolute(value):
    path = PurePosixPath(value)
    if path.anchor != "/" or ".." in path.parts:
        raise ValueError("ambiguous path")
    return path


def isolated(left, right):
    if set(left["managed_ids"]) & set(right["managed_ids"]):
        return False
    for local, remote in ((left, right), (right, left)):
        if local.get("peer_inspect") != dict.fromkeys(remote["managed_ids"], "not_found"):
            return False
    if left["host_id"] != right["host_id"]:
        return True
    if left["uid"] == right["uid"]:
        return False
    if absolute(left["socket"].removeprefix("unix://")) == absolute(right["socket"].removeprefix("unix://")):
        return False
    for key in ("graphroot", "runroot"):
        a = absolute(left[key])
        for other in ("graphroot", "runroot"):
            b = absolute(right[other])
            if a.is_relative_to(b) or b.is_relative_to(a):
                return False
    return True


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("expected two private isolation reports")
    try:
        verified = isolated(load(sys.argv[1]), load(sys.argv[2]))
    except (OSError, ValueError):
        sys.exit("invalid or incomplete isolation evidence")
    if not verified:
        sys.exit("isolation not established")
    print("isolation reports agree")
