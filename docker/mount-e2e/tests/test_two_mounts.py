import errno
import mmap
import os
import threading
import time

import pytest

from conftest import (MOUNT_A, MOUNT_B, PAST_FRESHNESS_SECONDS, errors_of, get, put,
                      sync_mount, wait_until)

MIB = 1024 * 1024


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
        put(f"{folder}/f", new)
        put(f"{folder}/f", old)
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
    # A close only queues the save; the fsync sends it and reports the conflict.
    fd = os.open(f"{MOUNT_B}{folder}/f", os.O_WRONLY | os.O_TRUNC)
    try:
        os.write(fd, b"b's edit of v1")
        with pytest.raises(OSError) as raised:
            os.fsync(fd)
        assert raised.value.errno == errno.ESTALE
    finally:
        os.close(fd)
    assert get(f"{folder}/f") == b"v2 from mount a"
    assert f"{folder}/f" in errors_of(MOUNT_B)
    # The rejected buffer is gone: the mount shows the server's version again.
    assert open(f"{MOUNT_B}{folder}/f").read() == "v2 from mount a"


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
    # A close only queues the save; the fsync sends it and reports the conflict.
    try:
        with pytest.raises(OSError) as raised:
            os.fsync(fd)
        assert raised.value.errno == errno.ESTALE
    finally:
        os.close(fd)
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
    assert open(f"{MOUNT_A}{folder}/d/f").read() == "x"
    assert os.listdir(f"{MOUNT_A}{folder}/d") == ["f"]
    with pytest.raises(OSError) as raised:
        os.rmdir(f"{MOUNT_A}{folder}/d")
    assert raised.value.errno == errno.ENOTEMPTY
