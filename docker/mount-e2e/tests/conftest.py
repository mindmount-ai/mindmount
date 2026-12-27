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
# The server's Prometheus listener, reached over the compose network only (no published port).
METRICS = os.environ["MINDMOUNT_METRICS_URL"]
TOXIPROXY = os.environ["TOXIPROXY_URL"]
TENANT = "default"
MOUNT_A = "/share/a/fs"
MOUNT_B = "/share/b/fs"
MOUNT_RO = "/share/ro/fs"
# Mounts the server folder /rooted, so a server path outside it is outside the mount root.
# It also runs with --no-exec.
MOUNT_ROOTED = "/share/rooted/fs"
# The NFS backend (`--backend nfs`), with the benchmark's rejected names (../mount-bench/mount.toml).
MOUNT_NFS = "/share/nfs/fs"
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


def node_id(path):
    return json.loads(api("GET", f"/v1/stat?path={path}")[1])["node_id"]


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


# Bounds the status read, so a status read stuck in a mount fails the test instead of hanging it.
STATUS_DEADLINE_SECONDS = 30
_status_folders = {}


def status_text(mount):
    """The mount's status file, read relative to its status folder opened once beforehand.

    A workaround, not a promise: a path walk from the mount root blocks about 30 s while the
    server hangs, because the root's getattr goes to the server (also on main; issue draft,
    not opened: root getattr blocks on a hung server). Through the handle, the walk never
    reaches the root."""
    if mount not in _status_folders:
        _status_folders[mount] = os.open(f"{mount}/.mindmount", os.O_RDONLY | os.O_DIRECTORY)
    folder = _status_folders[mount]
    try:
        done = subprocess.run(["cat", "status"], preexec_fn=lambda: os.fchdir(folder),
                              pass_fds=(folder,), capture_output=True, text=True,
                              timeout=STATUS_DEADLINE_SECONDS)
    except subprocess.TimeoutExpired:
        raise TimeoutError(f"reading {mount}'s status passed {STATUS_DEADLINE_SECONDS} s") from None
    assert (done.returncode, done.stderr) == (0, ""), done.stderr
    return done.stdout


def status_value(mount, label):
    """The value of the `label: value` line of the mount's status file."""
    text = status_text(mount)
    prefix = f"{label}:"
    line = next((line for line in text.splitlines() if line.startswith(prefix)), None)
    assert line is not None, f"no {label!r} line in the status:\n{text}"
    return line[len(prefix):].strip()


def answers_trusted_by_feed(mount):
    """Answers the mount used past the 1 s rule because its change feed kept them valid."""
    return int(status_value(mount, "answers trusted by feed"))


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


# One Prometheus text sample: the name, its labels (if any) and its value.
_METRIC_SAMPLE = re.compile(r"^(\w+)(?:\{([^}]*)\})?\s+(\S+)")
_METRIC_LABEL = re.compile(r'(\w+)="([^"]*)"')


def server_metric(name, labels=None):
    """The sum of the server's `name` samples whose labels include `labels`. A metric not
    recorded yet is absent from /metrics, which reads as 0."""
    with urllib.request.urlopen(METRICS, timeout=10) as response:
        text = response.read().decode()
    total = 0.0
    for line in text.splitlines():
        sample = _METRIC_SAMPLE.match(line)
        if not sample or sample.group(1) != name:
            continue
        have = dict(_METRIC_LABEL.findall(sample.group(2) or ""))
        if all(have.get(key) == value for key, value in (labels or {}).items()):
            total += float(sample.group(3))
    return total


def cache_bytes(mount):
    """The bytes the mount's content cache holds, from its status file."""
    with open(f"{mount}/.mindmount/status") as status:
        line = next(line for line in status.read().splitlines() if line.startswith("cache_bytes:"))
    return int(line.split()[1].split("/")[0])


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
