import errno
import json
import mmap
import os
import subprocess
import threading
import time
import urllib.request
import uuid

import pytest

from conftest import (API, MOUNT_A, MOUNT_B, PAST_FRESHNESS_SECONDS, errors_of, get, put,
                      requests_of, run_bounded, sync_mount, toxiproxy, wait_until)

MIB = 1024 * 1024
# The mount's negative_ttl (1 s) with room for a loaded box.
NEW_FOLDER_SHOWS_SECONDS = 2


def assert_fsync_and_close_are_estale(fd):
    """A close only queues a small save, so the fsync sends it and reports the conflict.
    The handle's buffer is lost then, and its close fails the same way (spec "Lost saves")."""
    try:
        with pytest.raises(OSError) as raised:
            os.fsync(fd)
        assert raised.value.errno == errno.ESTALE
    finally:
        with pytest.raises(OSError) as raised:
            os.close(fd)
        assert raised.value.errno == errno.ESTALE


def test_changes_from_one_mount_reach_the_other_within_a_second(folder):
    put(f"{folder}/f", "old")
    assert open(f"{MOUNT_B}{folder}/f").read() == "old"
    with open(f"{MOUNT_A}{folder}/f", "w") as f:
        f.write("new content")
    took = wait_until(lambda: open(f"{MOUNT_B}{folder}/f").read() == "new content", timeout=3)
    assert took <= 1.5
    with open(f"{MOUNT_A}{folder}/created", "w") as f:
        f.write("x")
    assert wait_until(lambda: "created" in os.listdir(f"{MOUNT_B}{folder}"), timeout=1) < 0.5


def test_readers_never_see_a_torn_file(folder):
    old, new = "short\n", "a much longer replacement line\n" * 50
    put(f"{folder}/f", old)
    seen, stop = set(), threading.Event()

    def reader():
        while not stop.is_set():
            seen.add(open(f"{MOUNT_B}{folder}/f").read())

    thread = threading.Thread(target=reader)
    thread.start()
    for _ in range(10):
        put(f"{folder}/f", new, wait=False)
        put(f"{folder}/f", old, wait=False)
    stop.set()
    thread.join()
    assert seen <= {old, new}, f"torn reads: {seen - {old, new}}"


def test_a_lost_save_is_estale_logged_and_its_buffer_discarded(folder):
    put(f"{folder}/f", "v1")
    assert open(f"{MOUNT_B}{folder}/f").read() == "v1"
    with open(f"{MOUNT_A}{folder}/f", "w") as f:
        f.write("v2 from mount a")
    sync_mount(MOUNT_A)
    wait_until(lambda: get(f"{folder}/f") == b"v2 from mount a")
    time.sleep(PAST_FRESHNESS_SECONDS)
    fd = os.open(f"{MOUNT_B}{folder}/f", os.O_WRONLY | os.O_TRUNC)
    os.write(fd, b"b's edit of v1")
    assert_fsync_and_close_are_estale(fd)
    assert get(f"{folder}/f") == b"v2 from mount a"
    assert f"{folder}/f" in errors_of(MOUNT_B)
    # The rejected buffer is gone: the mount shows the server's version again.
    assert open(f"{MOUNT_B}{folder}/f").read() == "v2 from mount a"


def test_a_refused_edit_fails_close(folder):
    """The close of an edit of a server version waits for its batch: a save another mount
    made first is reported by close() itself (spec "When uploads happen")."""
    put(f"{folder}/f", "v1")
    f = open(f"{MOUNT_A}{folder}/f", "r+")
    try:
        assert f.read() == "v1"
        with open(f"{MOUNT_B}{folder}/f", "w") as g:
            g.write("theirs")
        f.seek(0)
        f.write("mine")
    finally:
        with pytest.raises(OSError) as raised:
            f.close()
    assert raised.value.errno == errno.ESTALE
    assert f"save {folder}/f ESTALE" in errors_of(MOUNT_A)
    assert get(f"{folder}/f") == b"theirs"


def test_a_remote_save_between_chunk_reads_is_an_error_not_mixed_bytes(folder):
    put(f"{folder}/big.bin", b"a" * (20 * MIB))
    with open(f"{MOUNT_B}{folder}/big.bin", "rb") as f:
        assert f.read(MIB) == b"a" * MIB
        put(f"{folder}/big.bin", b"b" * (20 * MIB))
        f.seek(15 * MIB)
        with pytest.raises(OSError) as raised:
            f.read(MIB)
        # The mount answers ESTALE, but a buffered read goes through the kernel's page
        # cache, which reports any failed page read as EIO (Linux 7.0, measured).
        assert raised.value.errno in (errno.ESTALE, errno.EIO)
    assert f"{folder}/big.bin ESTALE" in errors_of(MOUNT_B)


def test_a_remote_save_between_direct_chunk_reads_is_estale(folder):
    put(f"{folder}/big.bin", b"a" * (20 * MIB))
    chunk = mmap.mmap(-1, MIB)  # O_DIRECT needs an aligned buffer
    fd = os.open(f"{MOUNT_B}{folder}/big.bin", os.O_RDONLY | os.O_DIRECT)
    try:
        assert os.preadv(fd, [chunk], 0) == MIB
        put(f"{folder}/big.bin", b"b" * (20 * MIB))
        with pytest.raises(OSError) as raised:
            os.preadv(fd, [chunk], 15 * MIB)
        assert raised.value.errno == errno.ESTALE
    finally:
        os.close(fd)


def test_a_read_write_open_saves_over_the_version_it_loaded(folder):
    put(f"{folder}/f", "v1-old")
    path = f"{MOUNT_A}{folder}/f"
    assert open(path).read() == "v1-old"
    put(f"{folder}/f", "v2-new")
    time.sleep(PAST_FRESHNESS_SECONDS)
    with open(path, "r+") as f:
        assert f.read() == "v2-new"
        f.seek(0)
        f.write("V")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/f") == b"V2-new"


def test_a_write_only_partial_overwrite_after_an_unseen_remote_change_is_estale(folder):
    put(f"{folder}/f", "v1-old")
    path = f"{MOUNT_A}{folder}/f"
    assert open(path).read() == "v1-old"
    put(f"{folder}/f", "v2-new")
    time.sleep(PAST_FRESHNESS_SECONDS)
    fd = os.open(path, os.O_WRONLY)
    os.pwrite(fd, b"XY", 1)
    assert_fsync_and_close_are_estale(fd)
    assert get(f"{folder}/f") == b"v2-new"
    assert f"{folder}/f" in errors_of(MOUNT_A)


def test_a_rename_onto_a_name_another_mount_created_meanwhile_is_estale(folder):
    put(f"{folder}/src", "mine")
    directory = f"{MOUNT_A}{folder}"
    assert open(f"{directory}/src").read() == "mine"
    # A plain create lives only in this mount until its first upload.
    pending = os.open(f"{directory}/dst", os.O_CREAT | os.O_WRONLY)
    try:
        with open(f"{MOUNT_B}{folder}/dst", "w") as theirs:
            theirs.write("theirs")
        sync_mount(MOUNT_B)
        with pytest.raises(OSError) as raised:
            os.rename(f"{directory}/src", f"{directory}/dst")
        assert raised.value.errno == errno.ESTALE
    finally:
        try:
            os.close(pending)
        except OSError:
            pass
    assert get(f"{folder}/dst") == b"theirs"
    assert get(f"{folder}/src") == b"mine"


def test_a_local_folder_shows_another_mounts_files_once_one_is_looked_up(folder):
    put(f"{folder}/.keep", "")
    os.mkdir(f"{MOUNT_A}{folder}/d")
    os.mkdir(f"{MOUNT_B}{folder}/d")
    with open(f"{MOUNT_B}{folder}/d/f", "w") as f:
        f.write("x")
    sync_mount(MOUNT_B)
    wait_until(lambda: get(f"{folder}/d/f") == b"x")
    # Mount A made `d` itself, so for a moment it answers "not found" in it without asking
    # (spec "New folders answer not found locally"): another mount's file shows within 1 s.
    wait_until(lambda: os.path.exists(f"{MOUNT_A}{folder}/d/f"), timeout=NEW_FOLDER_SHOWS_SECONDS)
    assert open(f"{MOUNT_A}{folder}/d/f").read() == "x"
    assert os.listdir(f"{MOUNT_A}{folder}/d") == ["f"]
    with pytest.raises(OSError) as raised:
        os.rmdir(f"{MOUNT_A}{folder}/d")
    assert raised.value.errno == errno.ENOTEMPTY


# A kernel call that never returns fails the test at this deadline instead of hanging it.
PROBE_DEADLINE_SECONDS = 10
# A name another mount creates shows within 1 s (spec "Freshness across mounts"), with room
# for a loaded box.
PREFETCHED_NAME_SHOWS_SECONDS = 3


def shows_on(mount, path):
    """Whether the name exists on the mount, asked through a bounded child process."""
    return run_bounded(PROBE_DEADLINE_SECONDS, ["sh", "-c", f"if test -e {mount}{path}; then echo yes; fi"]) == "yes\n"


def test_a_name_created_elsewhere_shows_within_a_second_in_a_prefetched_folder(folder):
    put(f"{folder}/existing", "x")
    # Two misses within 1 s: the second lists the folder, so a third name is asked of it.
    before = requests_of(MOUNT_A)
    assert not shows_on(MOUNT_A, f"{folder}/absent-1")
    assert not shows_on(MOUNT_A, f"{folder}/absent-2")
    listed = requests_of(MOUNT_A)["list"] - before["list"]
    assert listed == 1, "the second miss lists the folder"
    with open(f"{MOUNT_B}{folder}/late", "w") as late:
        late.write("x")
    sync_mount(MOUNT_B)
    took = wait_until(lambda: shows_on(MOUNT_A, f"{folder}/late"), timeout=PREFETCHED_NAME_SHOWS_SECONDS)
    assert took <= NEW_FOLDER_SHOWS_SECONDS, took


# The unlink must reach mount A while its kernel still trusts the name (1 s), or the kernel
# looks it up again and the mount asks the server for the new version first.
UNLINK_ATTEMPTS = 5
UNLINK_WINDOW_SECONDS = 0.7


def test_rm_of_a_file_rewritten_elsewhere_shows_it_again(folder):
    path = f"{MOUNT_A}{folder}/f"
    for attempt in range(UNLINK_ATTEMPTS):
        put(f"{folder}/f", "original")
        time.sleep(PAST_FRESHNESS_SECONDS)
        started = time.monotonic()
        os.listdir(f"{MOUNT_A}{folder}")
        os.stat(path)
        with open(f"{MOUNT_B}{folder}/f", "w") as rewritten:
            rewritten.write(f"rewritten on b {attempt}")
        sync_mount(MOUNT_B)
        run_bounded(PROBE_DEADLINE_SECONDS, ["rm", path])
        if time.monotonic() - started > UNLINK_WINDOW_SECONDS:
            continue
        sync_mount(MOUNT_A)
        wait_until(lambda: "f" in os.listdir(f"{MOUNT_A}{folder}"), timeout=PREFETCHED_NAME_SHOWS_SECONDS)
        assert open(path).read() == f"rewritten on b {attempt}"
        assert f"{folder}/f" in errors_of(MOUNT_A)
        return
    pytest.fail("the rm never ran inside the kernel's trust of the name")



# ---- The change feed (spec 2026-11-16-change-feed, "Done when"). Mount A reaches the server
# through toxiproxy; mount B goes straight to it.

# "No answer older than 1 s", with 0.1 s for a loaded box.
HAND_OFF_SECONDS = 1.1
# A hand-off after a short wait, and after a folder stayed quiet for a minute.
SHORT_QUIET_SECONDS = 3
LONG_QUIET_SECONDS = 60
# Bounds on the child processes, so a call stuck in a mount fails the test instead of hanging it.
POLL_DEADLINE_SECONDS = 30
SCRIPT_DEADLINE_SECONDS = 90
COUNTER_DEADLINE_SECONDS = 300
STOP_DEADLINE_SECONDS = 60
# The counter runs this long before and after a disruption; the reader runs on after the
# writer stops, so the last value has time to arrive.
STEADY_SECONDS = 3
SETTLE_SECONDS = 2
# Read-then-write rounds handed between the mounts.
HAND_OFF_ROUNDS = 10
# The control loop waits up to 60 s for the server to exit; its drain alone is 5 s.
SERVER_CONTROL_SECONDS = 90
SERVER_STARTS_SECONDS = 60
# The mount's reconnect backoff tops out at 30 s.
FEED_CONNECTS_SECONDS = 60
# Longer than the mount's 10 s silence limit, so the cut is noticed while it lasts.
CUT_SECONDS = 12
CONTROL = "/control"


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
                              timeout=POLL_DEADLINE_SECONDS)
    except subprocess.TimeoutExpired:
        raise TimeoutError(f"reading {mount}'s status passed {POLL_DEADLINE_SECONDS} s") from None
    assert (done.returncode, done.stderr) == (0, ""), done.stderr
    return done.stdout


def status_value(mount, label):
    """The value of the `label: value` line of the mount's status file."""
    text = status_text(mount)
    prefix = f"{label}:"
    line = next((line for line in text.splitlines() if line.startswith(prefix)), None)
    assert line is not None, f"no {label!r} line in the status:\n{text}"
    return line[len(prefix):].strip()


def trusted_by_feed():
    return int(status_value(MOUNT_A, "answers trusted by feed"))


def wait_for_feed_connected(timeout=FEED_CONNECTS_SECONDS):
    """Seconds until mount A's feed shows `connected`."""
    started = time.time()
    while time.time() - started < timeout:
        if status_value(MOUNT_A, "feed") == "connected":
            return time.time() - started
        time.sleep(0.05)
    pytest.fail(f"mount A's feed not connected after {timeout} s: "
                f"feed: {status_value(MOUNT_A, 'feed')}")


def assert_feed_in_use(trusted_before, trusted_after):
    """Mount A's feed is connected, and the measured window had answers the feed kept past
    the 1 s rule (`trusted_after` is read right after it): without that, these tests would
    pass on the 1 s rule alone."""
    assert trusted_after > trusted_before, "no answer of the measured window was trusted by feed"
    wait_for_feed_connected()


SAVE_SCRIPT = """
import sys, time
sys.path.insert(0, "/tests")
from feed_counter import save
save(sys.argv[1], sys.argv[2])
print(time.time())
"""


def save_on(path, content):
    """Saves through a mount with an fsync, so the server has it; returns when that was."""
    return float(run_bounded(POLL_DEADLINE_SECONDS, ["python3", "-c", SAVE_SCRIPT, path, content]))


def stop_child(child, deadline):
    try:
        return child.communicate(timeout=deadline)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()


def hand_off_seconds(folder, quiet_seconds):
    """Mount A polls for `done` like a waiting agent; mount B saves it after `quiet_seconds`.
    Returns how long after B's save A's loop saw the file."""
    put(f"{folder}/.keep", "")
    poll = subprocess.Popen(
        ["sh", "-c", 'cd "$1" && while [ ! -f done ]; do sleep 0.02; done; date +%s.%N',
         "poll", f"{MOUNT_A}{folder}"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        time.sleep(quiet_seconds)
        assert poll.poll() is None, "the polling loop ended before the hand-off"
        saved = save_on(f"{MOUNT_B}{folder}/done", "done")
    finally:
        out, err = stop_child(poll, POLL_DEADLINE_SECONDS)
    assert poll.returncode == 0, err
    return float(out) - saved


def test_a_polling_loop_sees_the_other_mounts_file_within_1s(folder):
    trusted_before = trusted_by_feed()
    took = hand_off_seconds(folder, SHORT_QUIET_SECONDS)
    trusted_after = trusted_by_feed()
    print(f"\npolling loop: seen {took:.3f} s after the save, "
          f"{trusted_after - trusted_before} answers trusted by feed")
    assert took <= HAND_OFF_SECONDS, took
    assert_feed_in_use(trusted_before, trusted_after)


def test_a_folder_quiet_for_60s_shows_a_change_within_1s(folder):
    trusted_before = trusted_by_feed()
    took = hand_off_seconds(folder, LONG_QUIET_SECONDS)
    trusted_after = trusted_by_feed()
    print(f"\nquiet folder: seen {took:.3f} s after the save, "
          f"{trusted_after - trusted_before} answers trusted by feed")
    assert took <= HAND_OFF_SECONDS, took
    assert_feed_in_use(trusted_before, trusted_after)


# One side of a read-then-write hand-off: wait until `f` holds the other side's turn, then
# read it and write this side's turn over it. Prints `seen <round> <time>` and
# `written <round> <time>`.
HAND_OFF_SCRIPT = r"""
cd "$1"; me=$2; other=$3; rounds=$4; first_round_offset=$5; deadline=$((SECONDS + $6))
for i in $(seq 1 "$rounds"); do
  want="$((i - first_round_offset)) $other"
  while [ "$(cat f 2>/dev/null)" != "$want" ]; do
    [ "$SECONDS" -lt "$deadline" ] || { echo "waited too long for '$want'" >&2; exit 1; }
    sleep 0.02
  done
  echo "seen $i $(date +%s.%N)"
  turn=$(cut -d' ' -f1 f)
  echo "$((turn + first_round_offset)) $me" > f
  echo "written $i $(date +%s.%N)"
done
"""


def hand_off_log(out):
    """{(kind, round): time} from a hand-off script's output."""
    return {(kind, int(round_)): float(at)
            for kind, round_, at in (line.split() for line in out.splitlines())}


def refused_saves(mount, folder):
    return [line for line in errors_of(mount).splitlines() if folder in line]


def test_a_read_then_write_script_has_no_refused_save(folder):
    """B and A take turns on one file. Each writes only after it has read the other's turn,
    so a refused save would mean it wrote over a version it should no longer have shown."""
    put(f"{folder}/.keep", "")
    put(f"{folder}/f", "0 a\n")
    trusted_before = trusted_by_feed()

    def side(mount, me, other, offset):
        return subprocess.Popen(
            ["bash", "-c", HAND_OFF_SCRIPT, "hand-off", f"{mount}{folder}", me, other,
             str(HAND_OFF_ROUNDS), str(offset), str(SCRIPT_DEADLINE_SECONDS)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    # B starts each round after A's previous turn (round 0 is the file put above).
    b, a = side(MOUNT_B, "b", "a", 1), side(MOUNT_A, "a", "b", 0)
    b_out, b_err = stop_child(b, SCRIPT_DEADLINE_SECONDS + 10)
    a_out, a_err = stop_child(a, SCRIPT_DEADLINE_SECONDS + 10)
    trusted_after = trusted_by_feed()
    assert (b.returncode, a.returncode) == (0, 0), (b_err, a_err)
    b_log, a_log = hand_off_log(b_out), hand_off_log(a_out)
    a_lags = [a_log["seen", i] - b_log["written", i] for i in range(1, HAND_OFF_ROUNDS + 1)]
    b_lags = [b_log["seen", i + 1] - a_log["written", i] for i in range(1, HAND_OFF_ROUNDS)]
    print(f"\nread-then-write: max lag A {max(a_lags):.3f} s, B {max(b_lags):.3f} s, "
          f"{trusted_after - trusted_before} answers trusted by feed")
    assert refused_saves(MOUNT_A, folder) == []
    assert refused_saves(MOUNT_B, folder) == []
    assert get(f"{folder}/f") == f"{HAND_OFF_ROUNDS} a\n".encode()
    assert max(a_lags) <= HAND_OFF_SECONDS, a_lags
    assert max(b_lags) <= HAND_OFF_SECONDS, b_lags
    assert_feed_in_use(trusted_before, trusted_after)


def server_control(action):
    """Asks run.sh's control loop to `sigterm`, `sigkill` or `start` the server, and waits for
    its answer. A stop answers once the server has exited."""
    name = f"{action}-{uuid.uuid4().hex[:12]}"
    with open(f"{CONTROL}/.{name}.writing", "w") as request:
        request.write(action)
    os.rename(f"{CONTROL}/.{name}.writing", f"{CONTROL}/{name}.request")
    done = f"{CONTROL}/{name}.done"
    started = time.time()
    while not os.path.exists(done):
        if time.time() - started > SERVER_CONTROL_SECONDS:
            pytest.fail(f"no answer to {action} in {SERVER_CONTROL_SECONDS} s (is run.sh's control loop running?)")
        time.sleep(0.1)
    with open(done) as answer:
        result = answer.read().strip()
    os.remove(done)
    assert result.startswith("ok"), f"{action}: {result}"
    return result


def wait_for_server():
    """Seconds until the server answers /health."""
    started = time.time()
    while time.time() - started < SERVER_STARTS_SECONDS:
        try:
            with urllib.request.urlopen(f"{API}/health", timeout=2) as response:
                if response.status == 200:
                    return time.time() - started
        except OSError:
            pass
        time.sleep(0.1)
    pytest.fail(f"the server did not answer /health within {SERVER_STARTS_SECONDS} s")


def read_log(path):
    with open(path) as log:
        return [json.loads(line) for line in log]


def staleness(seen, asked, saved_at):
    """How long before `asked` a value above `seen` had been saved (0 when none had)."""
    later = saved_at.get(seen + 1)
    return max(0.0, asked - later) if later is not None else 0.0


def analyse_counter(write_log, read_log_):
    """Checks the counter run and returns its numbers: every saved value arrived on mount A,
    in order, and no answer of A lagged B's latest save by more than HAND_OFF_SECONDS."""
    saves = [entry for entry in write_log if "saved" in entry]
    saved_at = {entry["n"]: entry["saved"] for entry in saves}
    value_saved_at = {entry["n"]: entry["value_saved"] for entry in saves}
    last = len(saves)
    assert sorted(saved_at) == list(range(1, last + 1)), "the writer skipped a value"
    reads = [entry for entry in read_log_ if "n" in entry]
    listings = [entry for entry in read_log_ if "values" in entry]
    assert reads and listings, "mount A answered no read"
    lags = [staleness(entry["n"], entry["asked"], saved_at) for entry in reads]
    listing_lags = []
    for listing in listings:
        values = listing["values"]
        top = max(values, default=0)
        missing = sorted(set(range(1, top + 1)) - set(values))
        assert not missing, f"mount A listed up to {top} without {missing[:10]}"
        listing_lags.append(staleness(top, listing["asked"], value_saved_at))
    worst = max(range(len(lags)), key=lags.__getitem__)
    report = {
        "values": last,
        "reads": len(reads),
        "read_errors": sum("error" in entry for entry in read_log_),
        "listing_errors": sum("listing_error" in entry for entry in read_log_),
        "write_errors": sum("error" in entry for entry in write_log),
        "max_lag": round(lags[worst], 3),
        "max_listing_lag": round(max(listing_lags), 3),
    }
    assert lags[worst] <= HAND_OFF_SECONDS, (report, reads[worst])
    assert max(listing_lags) <= HAND_OFF_SECONDS, report
    assert reads[-1]["n"] == last, ("the last value never arrived", reads[-1], last)
    assert listings[-1]["values"] == list(range(1, last + 1)), "the last listing lacks values"
    return report


def run_counter(folder, disrupt):
    """Mount B saves a counter every 100 ms while mount A reads it in a loop; `disrupt()`
    runs in between, after STEADY_SECONDS of normal running and before as many again."""
    put(f"{folder}/.keep", "")
    base = f"/tmp/{folder.strip('/')}"
    logs = {"write": f"{base}-write.log", "read": f"{base}-read.log"}
    stops = {"write": f"{base}-write.stop", "read": f"{base}-read.stop"}
    mounts = {"write": MOUNT_B, "read": MOUNT_A}
    children = {
        mode: subprocess.Popen(["python3", "/tests/feed_counter.py", mode,
                                f"{mounts[mode]}{folder}", logs[mode], stops[mode],
                                str(COUNTER_DEADLINE_SECONDS)])
        for mode in ("write", "read")
    }
    try:
        time.sleep(STEADY_SECONDS)
        disrupt()
        time.sleep(STEADY_SECONDS)
        for mode in ("write", "read"):
            open(stops[mode], "w").close()
            children[mode].wait(timeout=STOP_DEADLINE_SECONDS)
            if mode == "write":
                time.sleep(SETTLE_SECONDS)
    finally:
        for child in children.values():
            if child.poll() is None:
                child.kill()
                child.wait()
    report = analyse_counter(read_log(logs["write"]), read_log(logs["read"]))
    report["trusted_by_feed"] = trusted_by_feed()
    return report


def restart_server(signal_action):
    """Stops the server with `signal_action`, starts it again, and returns the timings."""
    times = {}
    started = time.time()
    times["stop"] = server_control(signal_action)
    times["down_after_s"] = round(time.time() - started, 3)
    server_control("start")
    times["serving_after_start_s"] = round(wait_for_server(), 3)
    times["feed_reconnect_s"] = round(wait_for_feed_connected(), 3)
    return times


# The drain window is measured on the 1 s rule (the feed is down while the server drains), so a
# lag near 1.1 s there is machine load, not a feed bug.
def test_a_drained_server_loses_no_change(folder):
    wait_for_feed_connected()
    trusted_before = trusted_by_feed()
    times = {}
    report = run_counter(folder, lambda: times.update(restart_server("sigterm")))
    print(f"\ndrain: {times} {report}")
    assert times["stop"] == "ok exit=0", "a drained server exits cleanly"
    assert_feed_in_use(trusted_before, report["trusted_by_feed"])


def test_a_killed_server_loses_no_change(folder):
    wait_for_feed_connected()
    trusted_before = trusted_by_feed()
    times = {}
    report = run_counter(folder, lambda: times.update(restart_server("sigkill")))
    print(f"\nkill: {times} {report}")
    assert times["stop"] == "ok exit=137", "SIGKILL ends the server at once"
    assert_feed_in_use(trusted_before, report["trusted_by_feed"])


CUT_TOXICS = [{"name": f"cut-{stream}", "type": "timeout", "stream": stream,
               "attributes": {"timeout": 0}} for stream in ("upstream", "downstream")]


def remove_cut():
    present = {toxic["name"] for toxic in json.loads(toxiproxy("GET", "/proxies/mindmount/toxics"))}
    for toxic in CUT_TOXICS:
        if toxic["name"] in present:
            toxiproxy("DELETE", f"/proxies/mindmount/toxics/{toxic['name']}")


def test_a_cut_connection_loses_no_change(folder):
    """A `timeout` toxic with no timeout stops every byte between mount A and the server and
    never closes the connection: a network cut, which the mount notices only by silence."""
    wait_for_feed_connected()
    trusted_before = trusted_by_feed()
    times = {}

    def cut():
        try:
            for toxic in CUT_TOXICS:
                toxiproxy("POST", "/proxies/mindmount/toxics", toxic)
            time.sleep(CUT_SECONDS)
            times["feed_at_cut_end"] = status_value(MOUNT_A, "feed")
            times["feed_lines_at_cut_end"] = [line for line in status_text(MOUNT_A).splitlines()
                                              if "feed" in line]
        finally:
            remove_cut()
        times["feed_reconnect_s"] = round(wait_for_feed_connected(), 3)

    try:
        report = run_counter(folder, cut)
    finally:
        remove_cut()
    print(f"\ncut: {times} {report}")
    assert times["feed_at_cut_end"] != "connected", \
        f"the feed still shows connected after a {CUT_SECONDS} s cut: {times['feed_lines_at_cut_end']}"
    assert_feed_in_use(trusted_before, report["trusted_by_feed"])
