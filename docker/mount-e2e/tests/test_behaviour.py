import ctypes
import errno
import hashlib
import json
import mmap
import os
import shutil
import sqlite3
import stat
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse

import pytest

from conftest import (MOUNT_A, MOUNT_B, MOUNT_RO, MOUNT_ROOTED, PAST_FRESHNESS_SECONDS, api,
                      answers_trusted_by_feed, cache_bytes, delta, editor_save, errors_of, get, node_id,
                      put, requests_of, run_bounded, status_value, sync_mount, toxiproxy,
                      wait_until, wait_until_visible, batch_put)

MIB = 1024 * 1024


def sh(command):
    return subprocess.run(["sh", "-c", command], check=True, capture_output=True, text=True).stdout


def server_holds(path, content):
    """Whether the server has the file with this content; a file not saved yet is not an error."""
    try:
        return get(path) == content
    except urllib.error.HTTPError:
        return False


def test_statfs_reports_free_space():
    assert os.statvfs(MOUNT_A).f_bavail > 0


def test_append_and_redirect(folder):
    path = f"{MOUNT_A}{folder}/f"
    os.makedirs(os.path.dirname(path))
    sh(f"echo a > {path}; echo b >> {path}")
    assert open(path).read() == "a\nb\n"
    sync_mount(MOUNT_A)
    assert get(f"{folder}/f") == b"a\nb\n"


def test_partial_overwrite(folder):
    put(f"{folder}/f", "abcd")
    sh(f"printf XY | dd of={MOUNT_A}{folder}/f bs=1 seek=1 conv=notrunc status=none")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/f") == b"aXYd"


def test_touch_and_truncate(folder):
    put(f"{folder}/keep", "x")
    sh(f"touch {MOUNT_A}{folder}/empty; : > {MOUNT_A}{folder}/keep")
    assert os.stat(f"{MOUNT_A}{folder}/empty").st_size == 0
    # The empty save happens at release, which the kernel sends after close() returns.
    wait_until(lambda: server_holds(f"{folder}/empty", b"") and server_holds(f"{folder}/keep", b""))


def test_echo_over_an_existing_file_records_one_change(folder):
    put(f"{folder}/f", "one")
    sh(f"echo two > {MOUNT_A}{folder}/f")
    wait_until(lambda: server_holds(f"{folder}/f", b"two\n"))
    _, body = api("GET", f"/v1/changes?path={folder}/f")
    operations = [change["op"] for change in json.loads(body)["changes"]]
    assert operations == ["write", "create"]


def test_cat_into_a_new_file_is_one_copy_request(folder):
    put(f"{folder}/src", "content")
    before = requests_of(MOUNT_A)
    sh(f"cat {MOUNT_A}{folder}/src > {MOUNT_A}{folder}/dst")
    sync_mount(MOUNT_A)
    # cat copies a whole file with copy_file_range, which the mount sends as one copy by reference.
    used = delta(before, requests_of(MOUNT_A))
    assert used["copy"] == 1 and used["batch"] == 0 and used["put"] == 0, used
    assert get(f"{folder}/dst") == get(f"{folder}/src") == b"content"


def test_mkstemp_fchmod_replace(folder):
    put(f"{folder}/report.txt", "old")
    kept = node_id(f"{folder}/report.txt")
    directory = f"{MOUNT_A}{folder}"
    fd, temp = tempfile.mkstemp(dir=directory)
    os.fchmod(fd, 0o644)
    os.write(fd, b"new")
    os.close(fd)
    os.replace(temp, f"{directory}/report.txt")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/report.txt") == b"new"
    assert node_id(f"{folder}/report.txt") == kept
    assert sorted(os.listdir(directory)) == ["report.txt"]


# Longer than the change feed takes to report a change back to the mount that made it.
FEED_ROUND_TRIP_SECONDS = 2


def test_a_folder_filled_and_emptied_stays_the_working_directory(folder):
    put(f"{folder}/seed", "x")
    os.listdir(f"{MOUNT_A}{folder}")  # the mount subscribes the parent
    time.sleep(PAST_FRESHNESS_SECONDS)
    made = f"{MOUNT_A}{folder}/made"
    script = f"""
        stands() {{
            sleep {FEED_ROUND_TRIP_SECONDS}
            [ "$(readlink /proc/$$/cwd)" = {made} ] || {{ echo "lost $1"; exit 1; }}
        }}
        mkdir {made} && cd {made} || exit 1
        echo x > a; stands "after the first file"
        rm a; stands "after the last file"
        echo y > b; stands "after a file again"
        git init -q . && git -c user.name=a -c user.email=a@example.com commit -q --allow-empty -m one
    """
    environment = os.environ | {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "safe.directory",
                                "GIT_CONFIG_VALUE_0": "*"}
    done = subprocess.run(["bash", "-c", script], capture_output=True, text=True, env=environment)
    assert done.returncode == 0, done.stdout + done.stderr


def test_a_file_renamed_over_another_is_written_on(folder):
    put(f"{folder}/log.txt", "old")
    kept = node_id(f"{folder}/log.txt")
    target = f"{MOUNT_A}{folder}/log.txt"
    with open(f"{target}.new", "w") as file:
        for text in ["one ", "two "]:
            file.write(text)
            file.flush()
            os.fsync(file.fileno())
            if text == "one ":
                os.rename(f"{target}.new", target)
        file.write("three")
    with open(target) as file:
        assert file.read() == "one two three"
    sync_mount(MOUNT_A)
    assert get(f"{folder}/log.txt") == b"one two three"

    # The next saves and the delete of a file saved this way, with no read in between.
    for content in ["four", "five"]:
        editor_save(target, content)
    with open(target, "w") as file:
        file.write("six")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/log.txt") == b"six"
    assert node_id(f"{folder}/log.txt") == kept
    editor_save(target, "seven")
    os.remove(target)
    sync_mount(MOUNT_A)
    assert not server_holds(f"{folder}/log.txt", b"seven")
    assert not os.path.exists(target)


def test_a_save_by_rename_keeps_the_files_own_acl(folder):
    path = f"{folder}/secret.txt"
    put(path, "old")
    entries = [{"principal_type": "user", "principal_id": "alice", "can_read": True, "can_write": True}]
    api("PUT", "/v1/acl", {"path": path, "entries": entries})
    temp = f"{MOUNT_A}{folder}/secret.txt.new"
    with open(temp, "w") as file:
        file.write("new")
    os.replace(temp, f"{MOUNT_A}{path}")
    sync_mount(MOUNT_A)
    assert get(path) == b"new"
    acl = json.loads(api("GET", f"/v1/acl?path={path}")[1])
    assert acl["explicit"] is True and acl["entries"] == entries, acl


def test_editor_style_save_lands(folder):
    # Its request budget is checked by bench.py ("editor-style save").
    put(f"{folder}/doc.md", "v1")
    target = f"{MOUNT_A}{folder}/doc.md"
    assert open(target).read() == "v1"
    editor_save(target)
    sync_mount(MOUNT_A)
    assert get(f"{folder}/doc.md") == b"v2"


def test_sed_in_place(folder):
    put(f"{folder}/f", "hello world\n")
    sh(f"sed -i s/world/mount/ {MOUNT_A}{folder}/f")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/f") == b"hello mount\n"


def test_vim_saves_despite_swap_files_being_rejected(folder):
    put(f"{folder}/notes.txt", "line\n")
    result = subprocess.run(
        ["vim.tiny", "-E", "-s", "-c", "normal Goadded", "-c", "wq", f"{MOUNT_A}{folder}/notes.txt"],
        capture_output=True, text=True, timeout=60,
    )
    assert result.returncode == 0, result.stderr
    sync_mount(MOUNT_A)
    assert get(f"{folder}/notes.txt") == b"line\nadded\n"


def test_openpyxl_style_truncating_write(folder):
    put(f"{folder}/book.xlsx", b"old" * 1000)
    with open(f"{MOUNT_A}{folder}/book.xlsx", "wb") as book:
        for chunk in range(100):
            book.write(bytes([chunk]) * 4096)
    sync_mount(MOUNT_A)
    assert get(f"{folder}/book.xlsx") == b"".join(bytes([c]) * 4096 for c in range(100))


def test_head_and_tail_of_a_large_file_fetch_about_one_chunk(folder):
    data = bytes(range(256)) * (50 * MIB // 256)
    put(f"{folder}/big.bin", data)
    path = f"{MOUNT_A}{folder}/big.bin"
    os.stat(path)
    before = requests_of(MOUNT_A)
    assert sh(f"head -c 100 {path} | od -An -tx1 | tr -d ' \\n'") == data[:100].hex()
    assert sh(f"tail -c 100 {path} | od -An -tx1 | tr -d ' \\n'") == data[-100:].hex()
    used = delta(before, requests_of(MOUNT_A))
    assert used["get"] == 0 and used["range"] <= 4, used


# A folder's subscription ends 20 s after its last use (the server's `feed.idle_secs`), and the
# folder's records return to the 1 s rule. This bounds the wait for it.
SUBSCRIPTIONS_END_DEADLINE_SECONDS = 30


def wait_until_mount_a_subscribes_no_folder():
    """Waits until mount A's feed holds no folder. Nothing uses mount A meanwhile (the status
    is read through its status folder's handle, which uses no folder), so every folder idles
    out, the test's own last."""
    wait_until(lambda: status_value(MOUNT_A, "feed folders") == "0",
               timeout=SUBSCRIPTIONS_END_DEADLINE_SECONDS, interval=0.5)


def reopen_counted(reopen):
    """Runs `reopen` and returns the requests it sent and the answers the feed kept for it."""
    trusted_before = answers_trusted_by_feed(MOUNT_A)
    before = requests_of(MOUNT_A)
    reopen()
    used = delta(before, requests_of(MOUNT_A))
    return used, answers_trusted_by_feed(MOUNT_A) - trusted_before


def put_and_read_small(folder):
    put(f"{folder}/small", "cached")
    path = f"{MOUNT_A}{folder}/small"
    assert open(path).read() == "cached"
    return lambda: assert_reads(path, "cached")


def assert_reads(path, content):
    assert open(path).read() == content


def test_reopening_an_unchanged_file_in_a_subscribed_folder_downloads_nothing(folder):
    reopen = put_and_read_small(folder)
    time.sleep(PAST_FRESHNESS_SECONDS)
    used, trusted = reopen_counted(reopen)
    # With the change feed the folder stays subscribed and confirmed, so the record stays
    # trusted past 1 s and no stat is needed; the content is the cached copy.
    assert used["get"] == 0 and used["range"] == 0 and used["stat"] == 0, used
    assert trusted > 0, "the feed kept no answer of the reopen"


def test_reopening_an_unchanged_file_after_its_subscription_ended_stats_instead_of_downloading(
        folder):
    reopen = put_and_read_small(folder)
    wait_until_mount_a_subscribes_no_folder()
    used, _ = reopen_counted(reopen)
    # On the 1 s rule again: one stat finds the version the content cache holds.
    assert used["get"] == 0 and used["range"] == 0 and used["stat"] >= 1, used


LARGE_FILE_DATA = bytes(range(256)) * (10 * MIB // 256)


def put_and_read_large(folder):
    put(f"{folder}/large.bin", LARGE_FILE_DATA)
    path = f"{MOUNT_A}{folder}/large.bin"

    def read_start():
        with open(path, "rb") as large:
            assert large.read(100) == LARGE_FILE_DATA[:100]

    read_start()
    return read_start


def test_reopening_a_large_file_in_a_subscribed_folder_downloads_nothing(folder):
    reopen = put_and_read_large(folder)
    time.sleep(PAST_FRESHNESS_SECONDS)
    used, trusted = reopen_counted(reopen)
    # With the change feed the record stays trusted past 1 s, so no stat is needed.
    assert used["get"] == 0 and used["stat"] == 0, used
    assert trusted > 0, "the feed kept no answer of the reopen"


def test_reopening_a_large_file_after_its_subscription_ended_reads_ranges(folder):
    reopen = put_and_read_large(folder)
    wait_until_mount_a_subscribes_no_folder()
    used, _ = reopen_counted(reopen)
    assert used["get"] == 0 and used["stat"] >= 1, used


def test_twenty_thousand_entries_are_all_listed(folder):
    batch_put([(f"{folder}/f{i:05}", "x") for i in range(20000)])
    assert len(os.listdir(f"{MOUNT_A}{folder}")) == 20000


WALK_FOLDERS = 30
FILES_PER_FOLDER = 3
# The second walk must finish while the first walk's snapshot is still fresh (1 s).
WALK_ATTEMPTS = 3
WALK_BUDGET_SECONDS = 0.8


def count_files(root):
    return int(sh(f"find {root} -type f | wc -l").strip())


def test_a_recursive_walk_reads_a_subtree_and_a_local_change_relists_only_its_folders(folder):
    batch_put([
        (f"{folder}/d{d:02}/f{f}", "x")
        for d in range(WALK_FOLDERS) for f in range(FILES_PER_FOLDER)
    ])
    root = f"{MOUNT_A}{folder}"
    expected = WALK_FOLDERS * FILES_PER_FOLDER
    for attempt in range(WALK_ATTEMPTS):
        time.sleep(PAST_FRESHNESS_SECONDS)
        before = requests_of(MOUNT_A)
        started = time.monotonic()
        assert count_files(root) == expected
        first = delta(before, requests_of(MOUNT_A))
        with open(f"{root}/d07/new-{attempt}", "w") as new:
            new.write("y")
        middle = requests_of(MOUNT_A)
        assert count_files(root) == expected + 1
        second = delta(middle, requests_of(MOUNT_A))
        if time.monotonic() - started > WALK_BUDGET_SECONDS:
            expected += 1
            continue
        # The first walk lists a couple of folders, then reads the subtree in one go.
        assert first["read_batch"] >= 1 and first["list"] <= 4, first
        # The second walk reuses the snapshot; only the changed folder and the walk's
        # root (its parent) are listed again.
        assert second["read_batch"] == 0 and second["list"] <= 2, second
        return
    pytest.fail("the walks never fit inside the snapshot's freshness window")


def test_folder_move_rm_r_and_mkdir_p(folder):
    put(f"{folder}/d1/x/a", "a")
    sh(f"mv {MOUNT_A}{folder}/d1 {MOUNT_A}{folder}/d2")
    assert get(f"{folder}/d2/x/a") == b"a"
    sh(f"rm -r {MOUNT_A}{folder}/d2")
    assert not os.path.exists(f"{MOUNT_A}{folder}/d2")
    # The deletes are queued; after a sync the server has no such file.
    sync_mount(MOUNT_A)
    with pytest.raises(urllib.error.HTTPError) as missing:
        get(f"{folder}/d2/x/a")
    assert missing.value.code == 404
    sh(f"mkdir -p {MOUNT_A}{folder}/p/q && echo z > {MOUNT_A}{folder}/p/q/z")
    sync_mount(MOUNT_A)
    assert get(f"{folder}/p/q/z") == b"z\n"


# Long enough that a listing is still in flight when the unlink beside it runs.
LISTING_LATENCY_MS = 400
UNLINK_DELAY_SECONDS = 0.1


def test_npm_moves_a_package_aside_and_removes_it(folder):
    """npm's reify: package files written and closed (no sync), the package folder renamed to
    `.<name>-<random>`, then removed with `rm -r` while other files in it are removed. A
    listing in the moved folder answered after an unlink beside it keeps its names, so the
    removal leaves nothing behind and the same rename works again."""
    pkg = f"{MOUNT_A}{folder}/node_modules/pkg"
    os.makedirs(f"{pkg}/test")
    names = [f"t{i}.js" for i in range(5)]
    for name in ["index.js"] + [f"test/{n}" for n in names]:
        with open(f"{pkg}/{name}", "w") as f:
            f.write(name)
    aside = f"{MOUNT_A}{folder}/node_modules/.pkg-x"
    os.rename(pkg, aside)
    os.stat(f"{aside}/index.js")
    os.stat(f"{aside}/test")
    unlinked = threading.Timer(UNLINK_DELAY_SECONDS, os.unlink, [f"{aside}/index.js"])
    toxiproxy("POST", "/proxies/mindmount/toxics",
              {"name": "slow-listing", "type": "latency",
               "attributes": {"latency": LISTING_LATENCY_MS}})
    try:
        unlinked.start()
        listed = sorted(os.listdir(f"{aside}/test"))
        unlinked.join()
    finally:
        toxiproxy("DELETE", "/proxies/mindmount/toxics/slow-listing")
    assert listed == names
    sh(f"rm -r {aside}")
    assert not os.path.exists(aside)
    # npm's next install: the new version moved aside under the same name.
    os.makedirs(pkg)
    with open(f"{pkg}/index.js", "w") as f:
        f.write("v2")
    os.rename(pkg, aside)
    sync_mount(MOUNT_A)
    assert get(f"{folder}/node_modules/.pkg-x/index.js") == b"v2"
    for name in names:
        with pytest.raises(urllib.error.HTTPError) as missing:
            get(f"{folder}/node_modules/.pkg-x/test/{name}")
        assert missing.value.code == 404
    assert os.listdir(f"{MOUNT_A}{folder}/node_modules") == [".pkg-x"]
    assert folder not in errors_of(MOUNT_A)


def test_cache_folders_are_rejected(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    with pytest.raises(PermissionError) as raised:
        os.mkdir(f"{MOUNT_A}{folder}/__pycache__")
    assert raised.value.errno == errno.EPERM


def test_read_only_mount_shows_read_only_modes(folder):
    put(f"{folder}/f", "x")
    mode = os.stat(f"{MOUNT_RO}{folder}/f").st_mode
    assert stat.S_IMODE(mode) == 0o444
    with pytest.raises(OSError) as raised:
        open(f"{MOUNT_RO}{folder}/f", "w")
    assert raised.value.errno in (errno.EROFS, errno.EACCES)


def test_links_are_symlinks(folder):
    put(f"{folder}/docs/a.md", "x")
    api("POST", "/v1/links", {"path": f"{folder}/l", "target": f"{folder}/docs", "traverse": False})
    wait_until_visible(f"{folder}/l", (MOUNT_A,))
    assert os.readlink(f"{MOUNT_A}{folder}/l") == "docs"
    assert open(f"{MOUNT_A}{folder}/l/a.md").read() == "x"
    with pytest.raises(PermissionError):
        os.symlink("docs", f"{MOUNT_A}{folder}/l2")


def test_a_link_outside_the_root_dangles_in_the_status_folder(folder):
    put(f"{folder}/target.txt", "host must not see this")
    # Only the rooted mount sees it, and the test waits on that mount itself below.
    put(f"/rooted{folder}/.keep", "", wait=False)
    api("POST", "/v1/links", {"path": f"/rooted{folder}/out", "target": f"{folder}/target.txt"})
    link = f"{MOUNT_ROOTED}{folder}/out"
    expected = f"../.mindmount/outside-root{folder}/target.txt"

    def readlink_answers_the_status_folder_text():
        try:
            return os.readlink(link) == expected
        except FileNotFoundError:
            return False

    wait_until(readlink_answers_the_status_folder_text, timeout=PAST_FRESHNESS_SECONDS)
    with pytest.raises(FileNotFoundError):
        open(link)


def test_the_workload_user_owns_entries_and_others_cannot_write(folder):
    put(f"{folder}/f", "x")
    path = f"{MOUNT_A}{folder}/f"
    assert os.stat(path).st_uid == 1000
    owner = subprocess.run(["setpriv", "--reuid", "1000", "--regid", "1000", "--clear-groups",
                            "sh", "-c", f"echo mine > {path}"], capture_output=True)
    assert owner.returncode == 0, owner.stderr
    sync_mount(MOUNT_A)
    stranger = subprocess.run(["setpriv", "--reuid", "2000", "--regid", "2000", "--clear-groups",
                               "sh", "-c", f"echo theirs > {path}"], capture_output=True)
    assert stranger.returncode != 0
    assert get(f"{folder}/f") == b"mine\n"


# Raw libc mmap: Python's mmap module dups the descriptor, which would hide the case where
# the last write through a mapping happens after close.
libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int,
                      ctypes.c_int, ctypes.c_long]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
PROT_READ_WRITE = mmap.PROT_READ | mmap.PROT_WRITE
MAP_FAILED = ctypes.c_void_p(-1).value
MS_SYNC = 4
MAPPED_SIZE = 8192
MAPPED_EDIT = b"HELLO"
MAPPED_OFFSET = 100


def edit_through_a_shared_mapping(path, close_first, msync):
    fd = os.open(path, os.O_RDWR)
    address = libc.mmap(None, MAPPED_SIZE, PROT_READ_WRITE, mmap.MAP_SHARED, fd, 0)
    assert address not in (None, MAP_FAILED), ctypes.get_errno()
    if close_first:
        os.close(fd)
    ctypes.memmove(address + MAPPED_OFFSET, MAPPED_EDIT, len(MAPPED_EDIT))
    if msync:
        assert libc.msync(address, MAPPED_SIZE, MS_SYNC) == 0, ctypes.get_errno()
    if not close_first:
        os.close(fd)
    libc.munmap(address, MAPPED_SIZE)


def mapped_edit_saved(folder, name):
    saved = get(f"{folder}/{name}")
    return saved[MAPPED_OFFSET:MAPPED_OFFSET + len(MAPPED_EDIT)] == MAPPED_EDIT


@pytest.mark.parametrize("close_first, msync", [(False, False), (True, True)],
                         ids=["written-then-closed", "closed-then-written-then-msync"])
def test_writes_through_a_shared_mapping_are_saved_on_close_or_msync(folder, close_first, msync):
    put(f"{folder}/mapped", b"a" * MAPPED_SIZE)
    edit_through_a_shared_mapping(f"{MOUNT_A}{folder}/mapped", close_first, msync)
    sync_mount(MOUNT_A)
    assert mapped_edit_saved(folder, "mapped")


def test_a_mapping_written_after_close_without_msync_is_logged_when_discarded(folder):
    # Documented limitation: written data is uploaded on flush/fsync only, and a write
    # through a mapping after the last close is followed by no flush, only by release.
    put(f"{folder}/mapped", b"a" * MAPPED_SIZE)
    edit_through_a_shared_mapping(f"{MOUNT_A}{folder}/mapped", close_first=True, msync=False)
    wait_until(lambda: f"{folder}/mapped" in errors_of(MOUNT_A))
    assert not mapped_edit_saved(folder, "mapped")


def test_a_file_replaced_by_a_folder_shows_as_a_folder_and_its_handle_keeps_working(folder):
    put(f"{folder}/f", "old")
    fd = os.open(f"{MOUNT_B}{folder}/f", os.O_RDONLY)
    try:
        assert os.read(fd, 16) == b"old"
        api("DELETE", f"/v1/files{folder}/f")
        put(f"{folder}/f/inner", "x")
        time.sleep(PAST_FRESHNESS_SECONDS)
        assert os.path.isdir(f"{MOUNT_B}{folder}/f")  # was EIO: the old inode kept its number
        assert os.fstat(fd).st_size == 3
        assert os.pread(fd, 16, 0) == b"old"
    finally:
        os.close(fd)


def test_two_mounts_race_for_a_lock_file(folder):
    # A name on the immediate-claim list (`*.lock`) is claimed on the server at the create,
    # so two `git commit`s on two machines cannot both take the git index lock.
    put(f"{folder}/repo/HEAD", "ref: refs/heads/main\n")
    barrier = threading.Barrier(2)
    outcomes = {}

    def claim(mount):
        barrier.wait()
        try:
            fd = os.open(f"{mount}{folder}/repo/index.lock", os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        except OSError as error:
            outcomes[mount] = error.errno
            return
        os.write(fd, mount.encode())
        os.close(fd)
        outcomes[mount] = 0

    threads = [threading.Thread(target=claim, args=(mount,)) for mount in (MOUNT_A, MOUNT_B)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert sorted(outcomes.values()) == [0, errno.EEXIST], outcomes
    winner = next(mount for mount, outcome in outcomes.items() if outcome == 0)
    wait_until(lambda: server_holds(f"{folder}/repo/index.lock", winner.encode()))


def test_sync_of_a_read_handle_sends_the_queue(folder):
    # `sync <file>` opens the file read-only; its fsync still sends what the mount queued, so
    # other mounts and the API see the saves at once, with no wait for the 10 ms window.
    names = [f"f{i}" for i in range(20)]
    os.makedirs(f"{MOUNT_A}{folder}")
    for name in names:
        with open(f"{MOUNT_A}{folder}/{name}", "w") as f:
            f.write(f"content of {name}")
    sh(f"sync {MOUNT_A}{folder}/f0")
    wait_until_visible(f"{folder}/f19", (MOUNT_B,))
    for name in names:
        assert get(f"{folder}/{name}") == f"content of {name}".encode()
        assert open(f"{MOUNT_B}{folder}/{name}").read() == f"content of {name}"


def test_rm_r_and_recreate(folder):
    for name in ("a/b/one", "a/b/two", "a/three"):
        put(f"{folder}/{name}", "old")
    tree = f"{MOUNT_A}{folder}/a"
    assert sorted(os.listdir(tree)) == ["b", "three"]
    sh(f"rm -r {tree}")
    sh(f"mkdir {tree}")
    sh(f"echo new > {tree}/inside")
    sync_mount(MOUNT_A)
    assert os.listdir(tree) == ["inside"]
    assert get(f"{folder}/a/inside") == b"new\n"
    for name in ("a/b/one", "a/b/two", "a/three"):
        with pytest.raises(urllib.error.HTTPError) as missing:
            get(f"{folder}/{name}")
        assert missing.value.code == 404
    assert os.listdir(f"{MOUNT_B}{folder}/a") == ["inside"]


def test_rm_then_write_the_same_name(folder):
    put(f"{folder}/f", "old")
    path = f"{MOUNT_A}{folder}/f"
    assert open(path).read() == "old"
    sh(f"rm {path}; echo x > {path}")
    assert open(path).read() == "x\n"
    sync_mount(MOUNT_A)
    assert get(f"{folder}/f") == b"x\n"
    assert open(f"{MOUNT_B}{folder}/f").read() == "x\n"
    assert f"{folder}/f" not in errors_of(MOUNT_A)


# A package tree like an installed `node_modules`: packages nested deeper than the parent
# folders GNU rm keeps open, so it opens `..` again on its way up and checks it.
PACKAGES = 40
PACKAGE_DEPTH = 6
COPY_DEADLINE_SECONDS = 120


def make_package_tree(root):
    for package in range(PACKAGES):
        folder = f"{root}/pkg-{package:03}"
        for level in range(PACKAGE_DEPTH):
            os.makedirs(folder)
            for name in ("index.js", "package.json"):
                with open(f"{folder}/{name}", "w") as f:
                    f.write(f"{package} {level} {name}\n")
            folder = f"{folder}/lib"


def test_rm_rf_right_after_cp_r_removes_the_whole_copy(folder):
    with tempfile.TemporaryDirectory() as source:
        make_package_tree(f"{source}/node_modules")
        copy = f"{MOUNT_A}{folder}/node_modules"
        run_bounded(COPY_DEADLINE_SECONDS, ["mkdir", "-p", f"{MOUNT_A}{folder}"])
        for _ in range(2):
            run_bounded(COPY_DEADLINE_SECONDS, ["cp", "-r", f"{source}/node_modules", copy])
            run_bounded(COPY_DEADLINE_SECONDS, ["rm", "-rf", copy])
            run_bounded(COPY_DEADLINE_SECONDS, ["test", "!", "-e", copy])


ABSENT_NAMES = 30


def test_probing_absent_names_lists_the_folder_once(folder):
    put(f"{folder}/existing", "x")
    os.stat(f"{MOUNT_A}{folder}")
    probes = "; ".join(f"test -e {MOUNT_A}{folder}/absent-{i} || true" for i in range(ABSENT_NAMES))
    before = requests_of(MOUNT_A)
    run_bounded(10, ["sh", "-c", probes])
    used = delta(before, requests_of(MOUNT_A))
    # The first miss stats, the second lists the folder, the rest answer from the listing.
    assert used["list"] == 1 and used["stat"] <= 1, used


DELETED_FILES = 200
DELETE_WALK_MAX_STATS = 10


def test_rm_r_of_a_big_folder_stats_a_few_times(folder):
    batch_put([(f"{folder}/tree/f{i}", "x") for i in range(DELETED_FILES)])
    wait_until_visible(f"{folder}/tree/f{DELETED_FILES - 1}", mounts=(MOUNT_A,))
    before = requests_of(MOUNT_A)
    run_bounded(60, ["rm", "-r", f"{MOUNT_A}{folder}/tree"])
    used = delta(before, requests_of(MOUNT_A))
    # A folder's record answers getattr through this mount's deletes below it, so the
    # kernel's per-entry getattr storm sends about one stat per folder per second.
    assert used["stat"] <= DELETE_WALK_MAX_STATS, used


MISSING_NAMES = 50
MISSING_NAMES_MAX_REQUESTS = 3


def test_missing_names_in_a_folder_made_here_send_few_requests(folder):
    made = f"{MOUNT_A}{folder}/made"
    os.makedirs(made)
    time.sleep(PAST_FRESHNESS_SECONDS)  # past the new folder's own "not found" answers
    before = requests_of(MOUNT_A)
    probes = "; ".join(f"test -e {made}/absent-{i} || true" for i in range(MISSING_NAMES))
    run_bounded(10, ["sh", "-c", probes])
    used = delta(before, requests_of(MOUNT_A))
    # The first miss lists the folder, which answers every name in it not found for 1 s.
    assert used["total"] <= MISSING_NAMES_MAX_REQUESTS, used


NEW_FOLDERS = 20


def test_mkdir_of_new_names_in_a_listed_folder_sends_no_stat(folder):
    put(f"{folder}/existing", "x")
    os.listdir(f"{MOUNT_A}{folder}")
    before = requests_of(MOUNT_A)
    for i in range(NEW_FOLDERS):
        os.mkdir(f"{MOUNT_A}{folder}/new-{i}")
    used = delta(before, requests_of(MOUNT_A))
    # The listing's answer makes each name free for the kernel's lookup and for mkdir's own check.
    assert used["stat"] == 0, used


# Over the default inline limit (256 KiB), so saves of these files may be deltas.
LARGE_FILE_BYTES = 20 * MIB
# The Dropbox content hash hashes the content in blocks of this size.
CONTENT_HASH_BLOCK_BYTES = 4 * MIB


def content_hash(data):
    """The Dropbox content hash: the SHA-256 of the blocks' SHA-256 digests, in order."""
    blocks = (data[start:start + CONTENT_HASH_BLOCK_BYTES]
              for start in range(0, len(data), CONTENT_HASH_BLOCK_BYTES))
    return hashlib.sha256(b"".join(hashlib.sha256(block).digest() for block in blocks)).hexdigest()


def server_hash(path):
    _, body = api("GET", f"/v1/stat?path={urllib.parse.quote(path)}")
    return json.loads(body)["content_hash"]


def assert_server_has(path, data):
    assert get(path) == data
    assert server_hash(path) == content_hash(data)


def requests_once_saved(mount, before):
    """The requests `mount` sent since `before`, once its one save of a file over the inline
    limit was answered. `close` of such a file waits for its save; reading the counts before any
    `sync_mount` keeps the marker file's own requests out of them."""
    def saved():
        used = delta(before, requests_of(mount))
        return used["patch"] + used["put"] >= 1

    wait_until(saved)
    return delta(before, requests_of(mount))


def large_file(folder, name):
    """A file of LARGE_FILE_BYTES random bytes, put through the API."""
    data = os.urandom(LARGE_FILE_BYTES)
    put(f"{folder}/{name}", data)
    return data


def test_append_to_a_large_file_sends_a_delta(folder):
    data = large_file(folder, "log")
    before = requests_of(MOUNT_A)
    sh(f"echo appended >> {MOUNT_A}{folder}/log")
    used = requests_once_saved(MOUNT_A, before)
    # Opening for writing downloads nothing, and the save is one delta of the new bytes.
    assert used["patch"] == 1 and used["put"] == 0, used
    assert used["get"] == 0 and used["range"] == 0, used
    assert_server_has(f"{folder}/log", data + b"appended\n")


def test_dd_notrunc_write_at_an_offset(folder):
    data = large_file(folder, "db")
    offset = 7 * MIB + 123
    before = requests_of(MOUNT_A)
    sh(f"printf XYZ | dd of={MOUNT_A}{folder}/db bs=1 seek={offset} conv=notrunc status=none")
    used = requests_once_saved(MOUNT_A, before)
    assert used["patch"] == 1 and used["put"] == 0, used
    assert used["get"] == 0 and used["range"] == 0, used
    assert_server_has(f"{folder}/db", data[:offset] + b"XYZ" + data[offset + 3:])


def test_rewrite_after_read(folder):
    rows = b"".join(b"row %08d,some,columns,here\n" % i for i in range(LARGE_FILE_BYTES // 32))
    put(f"{folder}/table.csv", rows)
    path = f"{MOUNT_A}{folder}/table.csv"
    # Reading the file through the mount puts its chunks in the content cache, so the rewrite
    # can be diffed against them; the default cache (1 GiB) holds the whole file.
    cached_before = cache_bytes(MOUNT_A)
    with open(path, "rb") as table:
        assert table.read() == rows
    # The chunks are written to the cache off the reader's path.
    wait_until(lambda: cache_bytes(MOUNT_A) >= cached_before + len(rows))
    changed = rows.replace(b"row 00012345,", b"row 00012345,CHANGED,", 1)
    before = requests_of(MOUNT_A)
    with open(path, "wb") as table:  # O_TRUNC, as an editing agent writes the whole file
        for start in range(0, len(changed), MIB):
            table.write(changed[start:start + MIB])
    used = requests_once_saved(MOUNT_A, before)
    assert used["patch"] == 1 and used["put"] == 0, used
    assert_server_has(f"{folder}/table.csv", changed)


SQLITE_ROWS = 20_000
SQLITE_COMMITS = 5


def test_sqlite_over_the_inline_limit(folder):
    with tempfile.TemporaryDirectory() as local:
        database = sqlite3.connect(f"{local}/start.db")
        database.execute("CREATE TABLE rows (id INTEGER PRIMARY KEY, body TEXT)")
        database.executemany("INSERT INTO rows (body) VALUES (?)",
                             ((f"row {i} " + "x" * 80,) for i in range(SQLITE_ROWS)))
        database.commit()
        database.close()
        os.makedirs(f"{MOUNT_A}{folder}")
        shutil.copyfile(f"{local}/start.db", f"{MOUNT_A}{folder}/app.db")
    sync_mount(MOUNT_A)
    assert len(get(f"{folder}/app.db")) > 256 * 1024
    before = requests_of(MOUNT_A)
    database = sqlite3.connect(f"{MOUNT_A}{folder}/app.db")
    for commit in range(SQLITE_COMMITS):
        database.execute("INSERT INTO rows (body) VALUES (?)", (f"commit {commit}",))
        database.commit()  # the default rollback journal: each commit syncs the database
    database.close()
    sync_mount(MOUNT_A)
    used = delta(before, requests_of(MOUNT_A))
    # The database's saves are deltas; its journal is a small file saved through batches.
    assert used["patch"] >= SQLITE_COMMITS and used["put"] == 0, used
    saved = get(f"{folder}/app.db")
    assert server_hash(f"{folder}/app.db") == content_hash(saved)
    with tempfile.TemporaryDirectory() as local:
        with open(f"{local}/copy.db", "wb") as copy:
            copy.write(saved)
        database = sqlite3.connect(f"{local}/copy.db")
        assert database.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert database.execute("SELECT count(*) FROM rows").fetchone() == (SQLITE_ROWS + SQLITE_COMMITS,)
        database.close()
