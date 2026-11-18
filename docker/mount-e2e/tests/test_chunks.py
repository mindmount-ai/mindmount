"""Chunked storage through the real kernel: a whole-file `cp` copies by reference, a range copy
falls back to the kernel's read and write, and a second mount re-reads only the ranges a small
commit changed (chunked-storage spec, "Testing")."""
import hashlib
import os
import time
import urllib.request

from conftest import (API, MOUNT_A, MOUNT_B, PAST_FRESHNESS_SECONDS, TENANT, cache_bytes, delta,
                      get, put, requests_of, run_bounded, server_metric, sync_mount, wait_until,
                      wait_until_visible)

MIB = 1024 * 1024
GIB = 1024 * MIB
# The server's chunk size and the mount's cache unit (spec "Chunks", "Mount cache").
CHUNK_BYTES = 4 * MIB
RANGE_BYTES = MIB
RANGES_PER_CHUNK = CHUNK_BYTES // RANGE_BYTES
OBJECT_BYTES_WRITTEN = "mindmount_object_bytes_written_total"
# Generous bounds for a loaded 2-vCPU box: a copy by reference is one request; reading 1 GiB
# back through the mount is about a thousand range requests.
UPLOAD_DEADLINE_SECONDS = 600
COPY_DEADLINE_SECONDS = 120
READ_BACK_DEADLINE_SECONDS = 600
SMALL_DEADLINE_SECONDS = 60
CACHE_FILL_SECONDS = 30
WRITE_PIECE_BYTES = 8 * MIB


def random_file(path, size):
    """Writes `size` random bytes to the local `path`; returns their sha256."""
    digest = hashlib.sha256()
    with open(path, "wb") as out:
        for start in range(0, size, WRITE_PIECE_BYTES):
            piece = os.urandom(min(WRITE_PIECE_BYTES, size - start))
            digest.update(piece)
            out.write(piece)
    return digest.hexdigest()


def put_file(server_path, local_path):
    """Streams a local file to the server (`PUT`), so no mount saved it."""
    with open(local_path, "rb") as body:
        request = urllib.request.Request(f"{API}/v1/files{server_path}", data=body, method="PUT")
        request.add_header("x-mindmount-tenant", TENANT)
        request.add_header("content-length", str(os.path.getsize(local_path)))
        with urllib.request.urlopen(request, timeout=UPLOAD_DEADLINE_SECONDS) as response:
            assert response.status in (200, 201), response.status


def sha256_through(path, deadline):
    """The sha256 of a file read through a mount, in a child process killed at the deadline."""
    return run_bounded(deadline, ["sha256sum", path]).split()[0]


def test_cp_of_1_gib_writes_no_chunk(folder, tmp_path):
    local = tmp_path / "source.bin"
    digest = random_file(local, GIB)
    put_file(f"{folder}/source.bin", local)
    local.unlink()
    wait_until_visible(f"{folder}/source.bin", mounts=(MOUNT_B,))
    written = server_metric(OBJECT_BYTES_WRITTEN)
    # The upload wrote its chunks, so the counter is read for real, not absent.
    assert written > 0
    before = requests_of(MOUNT_B)
    run_bounded(COPY_DEADLINE_SECONDS, ["cp", f"{MOUNT_B}{folder}/source.bin", f"{MOUNT_B}{folder}/copy.bin"])
    sync_mount(MOUNT_B)
    used = delta(before, requests_of(MOUNT_B))
    # One copy request and no upload: the copy holds the source's chunks by reference.
    assert used["copy"] == 1, used
    assert used["put"] + used["patch"] + used["batch"] == 0, used
    assert server_metric(OBJECT_BYTES_WRITTEN) == written
    assert os.path.getsize(f"{MOUNT_B}{folder}/copy.bin") == GIB
    assert sha256_through(f"{MOUNT_B}{folder}/copy.bin", READ_BACK_DEADLINE_SECONDS) == digest


# Writes `length` bytes from `offset` of argv[1] into the new file argv[2] with
# copy_file_range. The source offset is not 0, so the mount refuses each call (EOPNOTSUPP)
# and the kernel copies through read and write; the program must not see that.
COPY_RANGE = """
import os, sys
source, target, offset, length = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
src = os.open(source, os.O_RDONLY)
dst = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
done = 0
while done < length:
    copied = os.copy_file_range(src, dst, length - done, offset + done)
    if copied == 0:
        sys.exit(f"copy_file_range copied nothing at {done} of {length}")
    done += copied
os.close(dst)
os.close(src)
"""


def test_range_copy_succeeds_through_the_kernel(folder):
    data = os.urandom(3 * CHUNK_BYTES + 123)
    put(f"{folder}/source.bin", data)
    offset = 4096
    before = requests_of(MOUNT_B)
    run_bounded(SMALL_DEADLINE_SECONDS, ["python3", "-c", COPY_RANGE, f"{MOUNT_B}{folder}/source.bin",
                                         f"{MOUNT_B}{folder}/part.bin", str(offset), str(len(data) - offset)])
    sync_mount(MOUNT_B)
    used = delta(before, requests_of(MOUNT_B))
    assert used["copy"] == 0, used
    assert get(f"{folder}/part.bin") == data[offset:]
    # The refusal never turned copies off: a later whole-file cp still copies by reference.
    before = requests_of(MOUNT_B)
    run_bounded(SMALL_DEADLINE_SECONDS, ["cp", f"{MOUNT_B}{folder}/source.bin", f"{MOUNT_B}{folder}/whole.bin"])
    sync_mount(MOUNT_B)
    used = delta(before, requests_of(MOUNT_B))
    assert used["copy"] == 1, used
    assert used["put"] + used["patch"] + used["batch"] == 0, used
    assert get(f"{folder}/whole.bin") == data


def test_second_mount_rereads_only_changed_ranges(folder, tmp_path):
    data = bytearray(os.urandom(8 * CHUNK_BYTES))
    put(f"{folder}/big.bin", bytes(data))
    on_a = f"{MOUNT_A}{folder}/big.bin"
    cached_before = cache_bytes(MOUNT_A)
    assert sha256_through(on_a, SMALL_DEADLINE_SECONDS) == hashlib.sha256(data).hexdigest()
    # The ranges reach the cache off the reader's path.
    wait_until(lambda: cache_bytes(MOUNT_A) >= cached_before + len(data), timeout=CACHE_FILL_SECONDS)

    # A 4 KiB commit inside the fourth chunk, made by mount B.
    page = os.urandom(4096)
    offset = 3 * CHUNK_BYTES + 2 * 4096
    patch = tmp_path / "page.bin"
    patch.write_bytes(page)
    before_b = requests_of(MOUNT_B)
    run_bounded(SMALL_DEADLINE_SECONDS, ["dd", f"if={patch}", f"of={MOUNT_B}{folder}/big.bin", "bs=4096",
                                         f"seek={offset // 4096}", "conv=notrunc", "status=none"])
    sync_mount(MOUNT_B)
    saved = delta(before_b, requests_of(MOUNT_B))
    assert saved["patch"] == 1 and saved["put"] == 0, saved
    data[offset:offset + len(page)] = page
    # The server holds the commit (sync_mount); mount A trusts its record of the file for at
    # most the freshness window.
    time.sleep(PAST_FRESHNESS_SECONDS)

    before = requests_of(MOUNT_A)
    assert sha256_through(on_a, SMALL_DEADLINE_SECONDS) == hashlib.sha256(data).hexdigest()
    used = delta(before, requests_of(MOUNT_A))
    # The new version's manifest once, then only the changed chunk's ranges: about 4 MiB of
    # a 32 MiB file, never the whole file.
    assert used["get"] == 0, used
    assert used["manifest"] == 1, used
    assert used["range"] == RANGES_PER_CHUNK, used
