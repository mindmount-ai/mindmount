import errno
import mmap
import os
import threading
import time

import pytest

from conftest import (MOUNT_A, MOUNT_B, PAST_FRESHNESS_SECONDS, errors_of, get, put,
                      requests_of, run_bounded, sync_mount, wait_until)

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
