"""Mount A reaches the server through toxiproxy; these tests break that path."""
import errno
import json
import os
import signal
import subprocess
import time

import pytest

from conftest import (MOUNT_A, PAST_FRESHNESS_SECONDS, get, put, run_bounded, sync_mount,
                      toxiproxy)

LATENCY_MS = 300
# Batches slow enough that closed files wait in the queue behind the one in flight.
SLOW_BATCH_LATENCY_MS = 200
FILES_HELD = 60
HELD_DEADLINE_SECONDS = 50

def remove_all_toxics():
    for toxic in json.loads(toxiproxy("GET", "/proxies/mindmount/toxics")):
        toxiproxy("DELETE", f"/proxies/mindmount/toxics/{toxic['name']}")


@pytest.fixture
def proxy():
    yield
    toxiproxy("POST", "/proxies/mindmount", {"enabled": True})
    remove_all_toxics()


def test_latency_slows_requests_but_does_not_break_them(folder, proxy):
    put(f"{folder}/f", "x")
    toxiproxy("POST", "/proxies/mindmount/toxics",
              {"name": "slow", "type": "latency", "attributes": {"latency": LATENCY_MS}})
    started = time.monotonic()
    assert open(f"{MOUNT_A}{folder}/f").read() == "x"
    with open(f"{MOUNT_A}{folder}/g", "w") as g:
        g.write("y")
    assert time.monotonic() - started >= LATENCY_MS / 1000
    remove_all_toxics()
    assert open(f"{MOUNT_A}{folder}/g").read() == "y"


def test_a_stopped_server_fails_fast_and_the_mount_recovers(folder, proxy):
    put(f"{folder}/f", "x")
    toxiproxy("POST", "/proxies/mindmount", {"enabled": False})
    started = time.monotonic()
    with pytest.raises(OSError) as raised:
        os.stat(f"{MOUNT_A}{folder}/not-cached")
    assert raised.value.errno == errno.EIO
    assert time.monotonic() - started < 5  # three quick connection refusals with backoff
    assert "reachable: no" in open(f"{MOUNT_A}/.mindmount/status").read()
    toxiproxy("POST", "/proxies/mindmount", {"enabled": True})
    time.sleep(PAST_FRESHNESS_SECONDS)
    assert open(f"{MOUNT_A}{folder}/f").read() == "x"
    assert "reachable: yes" in open(f"{MOUNT_A}/.mindmount/status").read()


def test_the_status_file_stays_readable_while_the_server_is_down(folder, proxy):
    status = f"{MOUNT_A}/.mindmount/status"
    assert "reachable:" in open(status).read()
    toxiproxy("POST", "/proxies/mindmount", {"enabled": False})
    with pytest.raises(OSError):
        os.stat(f"{MOUNT_A}{folder}/not-cached")
    # Past the kernel's attribute and entry TTL, so the path to the status file is
    # looked up again.
    time.sleep(PAST_FRESHNESS_SECONDS)
    assert "reachable: no" in open(status).read()


def test_a_hung_server_times_out_and_ctrl_c_ends_at_the_timeout(folder, proxy):
    put(f"{folder}/f", "x")
    try:
        toxiproxy("POST", "/proxies/mindmount/toxics", {"name": "hang", "type": "timeout", "attributes": {"timeout": 0}})
        started = time.monotonic()
        with pytest.raises(OSError) as raised:
            os.stat(f"{MOUNT_A}{folder}/hung")
        took = time.monotonic() - started
        assert raised.value.errno == errno.ETIMEDOUT
        assert took < 40, took  # 3 attempts × 10 s + backoff
        # fuser 0.18 ignores FUSE_INTERRUPT: SIGINT ends the reader at the request timeout.
        reader = subprocess.Popen(["cat", f"{MOUNT_A}{folder}/hung2"])
        time.sleep(0.5)
        reader.send_signal(signal.SIGINT)
        assert reader.wait(timeout=45) != 0
    finally:
        remove_all_toxics()
    time.sleep(PAST_FRESHNESS_SECONDS)
    assert open(f"{MOUNT_A}{folder}/f").read() == "x"


def test_files_held_by_a_slow_queue_read_and_change_from_memory(folder, proxy):
    """With a slow server, many closed files are written, read back, and one of them changed
    through the mount; every call ends within its deadline and the server ends with the
    changed and the unchanged content. It does not show where a file was held while it was
    read (the memory holding itself is covered by the core tests)."""
    notes = f"{MOUNT_A}{folder}/notes"
    run_bounded(HELD_DEADLINE_SECONDS, ["mkdir", "-p", notes])
    # The file calls run in a child process, so a call stuck in the mount is killed at the deadline.
    script = f"""
import sys
notes, count = sys.argv[1], int(sys.argv[2])
for i in range(count):
    with open(f"{{notes}}/note-{{i:03}}.md", "w") as note:
        note.write(f"note {{i}}\\n")
for i in range(count):
    assert open(f"{{notes}}/note-{{i:03}}.md").read() == f"note {{i}}\\n", i
with open(f"{{notes}}/note-000.md", "r+") as note:
    note.write("NOTE 0, longer\\n")
"""
    try:
        toxiproxy("POST", "/proxies/mindmount/toxics",
                  {"name": "slow", "type": "latency",
                   "attributes": {"latency": SLOW_BATCH_LATENCY_MS}})
        run_bounded(HELD_DEADLINE_SECONDS, ["python3", "-c", script, notes, str(FILES_HELD)])
    finally:
        remove_all_toxics()
    sync_mount(MOUNT_A)
    assert get(f"{folder}/notes/note-000.md") == b"NOTE 0, longer\n"
    for i in (1, FILES_HELD // 2, FILES_HELD - 1):
        assert get(f"{folder}/notes/note-{i:03}.md") == f"note {i}\n".encode()
