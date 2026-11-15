"""Helpers for the real-mount suite. Runs inside the runner container only."""
import json
import os
import re
import subprocess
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


# Folder prefetch and walk snapshots answer from a listing up to 1 s old, so a name created
# elsewhere shows within that time (mount spec "Freshness across mounts").
LISTING_WINDOW_SECONDS = 1.1


def wait_until_visible(path, mounts=(MOUNT_A, MOUNT_B)):
    """Waits until `path` (a server path) exists on the mounts: at once when no stale listing
    answers for it, at most LISTING_WINDOW_SECONDS when one does. A path that never shows is left
    to the test's own check."""
    for mount in mounts:
        try:
            wait_until(lambda: os.path.exists(f"{mount}{path}"), timeout=LISTING_WINDOW_SECONDS + 0.4)
        except AssertionError:
            pass


def put(path, content, wait=True):
    data = content if isinstance(content, bytes) else content.encode()
    answer = api("PUT", f"/v1/files{path}", data)
    if wait:
        wait_until_visible(path)
    return answer


def get(path):
    return api("GET", f"/v1/files{path}")[1]


# The server's cap on items per batch (`BATCH_MAX_ITEMS`).
BATCH_MAX_ITEMS = 1000


def multipart(parts):
    """A multipart/form-data body of (name, content type, bytes) parts, and its content type."""
    boundary = uuid.uuid4().hex
    body = b""
    for name, content_type, data in parts:
        body += (f"--{boundary}\r\ncontent-disposition: form-data; name=\"{name}\"\r\n"
                 f"content-type: {content_type}\r\n\r\n").encode() + data + b"\r\n"
    return body + f"--{boundary}--\r\n".encode(), f"multipart/form-data; boundary={boundary}"


def batch_put(files):
    """Writes (path, content) pairs through POST /v1/batch, BATCH_MAX_ITEMS per request; every
    put must succeed."""
    for start in range(0, len(files), BATCH_MAX_ITEMS):
        chunk = files[start:start + BATCH_MAX_ITEMS]
        items = [{"op": "put", "path": path, "body": str(i)} for i, (path, _) in enumerate(chunk)]
        parts = [("items", "application/json", json.dumps({"items": items}).encode())]
        parts += [(str(i), "application/octet-stream",
                   content if isinstance(content, bytes) else content.encode())
                  for i, (_, content) in enumerate(chunk)]
        body, content_type = multipart(parts)
        _, answer = api("POST", "/v1/batch", body, {"content-type": content_type})
        failed = [item for item in json.loads(answer)["items"] if item["status"] not in (200, 201)]
        assert not failed, failed[:3]
    wait_until_visible(files[-1][0])


# A file only for `sync_mount`: any descriptor's fsync sends the mount's queue, a read-only one too.
SYNC_MARKER = "/e2e-sync-marker"
_marker_saved = False


def sync_mount(mount):
    """Sends everything the mount has queued (saves and deletes) and waits for the answer,
    as `sync <file>` does. A close returns before its save, so a test that reads the writes
    through the API or another mount calls this first."""
    global _marker_saved
    if not _marker_saved:
        put(SYNC_MARKER, "")
        _marker_saved = True
    fd = os.open(f"{mount}{SYNC_MARKER}", os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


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


def run_bounded(seconds, argv):
    """Runs a command that touches the mount and fails the test if it passes `seconds`.

    The call runs in a child process that is killed at the deadline: an alarm in the test
    process cannot interrupt a syscall stuck in a FUSE request, a timeout on a child can."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=seconds)
    except subprocess.TimeoutExpired:
        raise TimeoutError(f"{argv[0]} passed its {seconds} s deadline") from None
    assert (done.returncode, done.stderr) == (0, ""), f"{argv}: {done.stderr}"
    return done.stdout


def wait_until(check, timeout=5.0, interval=0.02):
    started = time.monotonic()
    while time.monotonic() - started < timeout:
        if check():
            return time.monotonic() - started
        time.sleep(interval)
    raise AssertionError("condition not met in time")
