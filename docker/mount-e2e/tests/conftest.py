"""Helpers for the real-mount suite. Runs inside the runner container only."""
import json
import os
import re
import time
import urllib.request
import uuid

import pytest

API = os.environ["MINDMOUNT_URL"]
TOXIPROXY = os.environ["TOXIPROXY_URL"]
TENANT = "default"
MOUNT_A = "/share/a/fs"
MOUNT_B = "/share/b/fs"
MOUNT_RO = "/share/ro/fs"
# Mounts the server folder /rooted, so a server path outside it is outside the mount root.
MOUNT_ROOTED = "/share/rooted/fs"
# Names, attributes and metadata records are trusted this long (spec "Freshness").
FRESHNESS_SECONDS = 1.0
PAST_FRESHNESS_SECONDS = FRESHNESS_SECONDS + 0.1


def api(method, route, body=None, headers=None):
    data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
    request = urllib.request.Request(f"{API}{route}", data=data, method=method)
    request.add_header("x-mindmount-tenant", TENANT)
    if body is not None and not isinstance(body, bytes):
        request.add_header("content-type", "application/json")
    for key, value in (headers or {}).items():
        request.add_header(key, value)
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.status, response.read()


def put(path, content):
    data = content if isinstance(content, bytes) else content.encode()
    return api("PUT", f"/v1/files{path}", data)


def get(path):
    return api("GET", f"/v1/files{path}")[1]


def write_batch(items):
    for start in range(0, len(items), 1000):
        api("POST", "/v1/write-batch", {"items": items[start:start + 1000]})


def request_counts(status_text):
    """The request counters from the text of a mount's status file."""
    line = next(line for line in status_text.splitlines() if line.startswith("requests:"))
    return {kind: int(count) for kind, count in re.findall(r"(\w+)=(\d+)", line)}


def requests_of(mount):
    """The mount's request counters from its status file."""
    with open(f"{mount}/.mindmount/status") as status:
        return request_counts(status.read())


def editor_save(path, content="v2"):
    """Editor-style save: write a temp file next to the target, then rename it over."""
    with open(f"{path}.tmp", "w") as temp:
        temp.write(content)
        temp.flush()
        os.fsync(temp.fileno())
    os.rename(f"{path}.tmp", path)


def delta(before, after):
    return {k: after[k] - before.get(k, 0) for k in after}


def errors_of(mount):
    with open(f"{mount}/.mindmount/errors") as errors:
        return errors.read()


def toxiproxy(method, route, body=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"{TOXIPROXY}{route}", data=data, method=method)
    request.add_header("content-type", "application/json")
    with urllib.request.urlopen(request, timeout=10) as response:
        return response.read()


@pytest.fixture
def folder():
    """A fresh server folder per test, so tests never share names."""
    return f"/e2e-{uuid.uuid4().hex[:12]}"


def wait_until(check, timeout=5.0, interval=0.02):
    started = time.monotonic()
    while time.monotonic() - started < timeout:
        if check():
            return time.monotonic() - started
        time.sleep(interval)
    raise AssertionError("condition not met in time")
