"""The NFS backend (`mindmount mount --backend nfs`) mounted by the Linux kernel client.

The mount saves a file once no WRITE came for its idle time (1 s), not at close: NFS has no
close. So a test that reads the writes through the API waits for them with SAVE_WAIT_SECONDS."""
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse

from conftest import MOUNT_NFS, api, batch_put, get, node_id, put, wait_until

MIB = 1024 * 1024
# A save happens 1 s after the last WRITE; the kernel's write-back may hold pages a little
# longer, and the save itself takes a request.
SAVE_WAIT_SECONDS = 15
# A check that something never reaches the server waits this long after a later save showed:
# past the 1 s idle time of anything written before it.
PAST_IDLE_SAVE_SECONDS = 2
# The kernel trusts attributes for `actimeo=1` and the mount its records for 1 s.
VISIBLE_WAIT_SECONDS = 5
# `test_change_through_the_api_shows` fails only past this; it prints what it measured.
API_CHANGE_LIMIT_SECONDS = 10
LISTED_FILES = 3000
# The slow writer: `pv -L 512k` of 4 MiB, so about 8 s of steady writes.
SLOW_WRITER_BYTES = 4 * MIB
SLOW_WRITER_RATE = "512k"
NPM_V1 = "/npm-v1"
NPM_CACHE = "/npm-cache"
# A package of the v1 lockfile (docker/mount-bench/fixtures/npm/v1).
NPM_PACKAGE = "lodash"
NPM_DEADLINE_SECONDS = 1800
GIT_DEADLINE_SECONDS = 600
# git takes its identity from these; the e-mail stays empty, as the benchmark's fixtures do.
# The mount shows its files as uid 1000 (`--uid`) and the runner is root, so git is told the
# repository is safe.
GIT_ENV = {"GIT_AUTHOR_NAME": "e2e", "GIT_AUTHOR_EMAIL": "", "GIT_COMMITTER_NAME": "e2e",
           "GIT_COMMITTER_EMAIL": "", "GIT_CONFIG_COUNT": "1",
           "GIT_CONFIG_KEY_0": "safe.directory", "GIT_CONFIG_VALUE_0": "*"}


def run(argv, cwd=None, seconds=120, env=None):
    """Runs a command on the mount in a child process, killed at the deadline."""
    done = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, timeout=seconds,
                          env={**os.environ, **GIT_ENV, **(env or {})})
    assert done.returncode == 0, f"{argv}: exit {done.returncode}\n{done.stdout}\n{done.stderr}"
    return done.stdout


def server_holds(path, content):
    """Whether the server has the file with this content; a file not saved yet is not an error."""
    try:
        return get(path) == content
    except urllib.error.HTTPError:
        return False


def server_has(path):
    try:
        get(path)
        return True
    except urllib.error.HTTPError as error:
        assert error.code == 404, error
        return False


def wait_for_save(path, content):
    wait_until(lambda: server_holds(path, content), timeout=SAVE_WAIT_SECONDS, interval=0.2)


def listed_names(folder):
    _, body = api("GET", f"/v1/list?path={urllib.parse.quote(folder)}")
    return [entry["name"] for entry in json.loads(body)["entries"]]


def wait_visible(path):
    """Waits until a file written through the API shows on the mount."""
    wait_until(lambda: os.path.exists(f"{MOUNT_NFS}{path}"), timeout=VISIBLE_WAIT_SECONDS)


def mount_dir(folder):
    """Makes `folder` on the mount and returns its local path."""
    path = f"{MOUNT_NFS}{folder}"
    os.makedirs(path)
    return path


def test_ls_cat_grep_find(folder):
    files = [(f"{folder}/many/f{i:04}.txt", f"line {i}\n") for i in range(LISTED_FILES)]
    files += [(f"{folder}/notes/a.md", "alpha needle\n"), (f"{folder}/notes/deep/b.md", "beta\n")]
    batch_put(files)
    wait_visible(files[-1][0])
    local = f"{MOUNT_NFS}{folder}"

    names = run(["ls", "-a", f"{local}/many"]).split()
    listed = [name for name in names if name not in (".", "..")]
    assert sorted(listed) == sorted(f"f{i:04}.txt" for i in range(LISTED_FILES))
    assert len(listed) == len(set(listed)), "a name was listed twice"
    assert run(["cat", f"{local}/many/f0042.txt"]) == "line 42\n"
    assert run(["grep", "-rl", "needle", f"{local}/notes"]).split() == [f"{local}/notes/a.md"]
    # Each file read keeps its read session open for the idle time: with the sidecar's soft
    # limit of 256 open files, this works only because the mount raised it.
    last = f"f{LISTED_FILES - 1:04}.txt"
    assert run(["grep", "-rlx", f"line {LISTED_FILES - 1}", f"{local}/many"]).split() == [
        f"{local}/many/{last}"]
    found = run(["find", local, "-name", "*.md"]).split()
    assert sorted(found) == [f"{local}/notes/a.md", f"{local}/notes/deep/b.md"]


def test_create_edit_rename_delete(folder):
    local = mount_dir(folder)
    with open(f"{local}/draft.txt", "w") as file:
        file.write("one\n")
    with open(f"{local}/draft.txt", "a") as file:
        file.write("two\n")
    assert open(f"{local}/draft.txt").read() == "one\ntwo\n"
    wait_for_save(f"{folder}/draft.txt", b"one\ntwo\n")

    os.rename(f"{local}/draft.txt", f"{local}/final.txt")
    wait_until(lambda: server_holds(f"{folder}/final.txt", b"one\ntwo\n"),
               timeout=SAVE_WAIT_SECONDS, interval=0.2)
    assert not server_has(f"{folder}/draft.txt")

    os.remove(f"{local}/final.txt")
    assert not os.path.exists(f"{local}/final.txt")
    wait_until(lambda: not server_has(f"{folder}/final.txt"), timeout=SAVE_WAIT_SECONDS, interval=0.2)


def test_editor_style_save(folder):
    put(f"{folder}/notes.md", "v1", wait=False)
    wait_visible(f"{folder}/notes.md")
    target = f"{MOUNT_NFS}{folder}/notes.md"
    assert open(target).read() == "v1"
    kept = node_id(f"{folder}/notes.md")

    temp = f"{MOUNT_NFS}{folder}/.notes.md.tmp"
    with open(temp, "w") as file:
        file.write("v2 from the editor")
        file.flush()
        os.fsync(file.fileno())
    os.replace(temp, target)
    assert open(target).read() == "v2 from the editor"
    wait_for_save(f"{folder}/notes.md", b"v2 from the editor")
    assert node_id(f"{folder}/notes.md") == kept
    assert ".notes.md.tmp" not in listed_names(folder)


def make_bare_repository(where):
    """A bare repository under `where` with one commit of a few files; returns its file URL."""
    source = f"{where}/source"
    os.makedirs(f"{source}/src")
    for name, text in {"README.md": "# demo\n", "src/main.py": "print('hi')\n",
                       "src/util.py": "def add(a, b):\n    return a + b\n"}.items():
        with open(f"{source}/{name}", "w") as file:
            file.write(text)
    git = ["git", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"]
    run(git + ["init", "-q", source])
    run(git + ["-C", source, "add", "."])
    run(git + ["-C", source, "commit", "-q", "-m", "first"])
    run(["git", "clone", "-q", "--bare", source, f"{where}/repo.git"])
    return f"file://{where}/repo.git"


def test_git_clone_status_commit(folder):
    local = mount_dir(folder)
    with tempfile.TemporaryDirectory() as where:
        url = make_bare_repository(where)
        run(["git", "clone", "-q", url, f"{local}/repo"], seconds=GIT_DEADLINE_SECONDS)
    repo = f"{local}/repo"
    assert run(["git", "-C", repo, "status", "--porcelain"]) == ""

    with open(f"{repo}/src/util.py", "a") as file:
        file.write("\n\ndef sub(a, b):\n    return a - b\n")
    run(["git", "-C", repo, "add", "src/util.py"])
    run(["git", "-C", repo, "commit", "-q", "-m", "sub"], seconds=GIT_DEADLINE_SECONDS)
    assert run(["git", "-C", repo, "status", "--porcelain"]) == ""
    assert run(["git", "-C", repo, "log", "--format=%s"]).split() == ["sub", "first"]

    # The commit reached the server: the branch names it, and the committed files hold it.
    head = run(["git", "-C", repo, "rev-parse", "HEAD"])
    wait_for_save(f"{folder}/repo/.git/refs/heads/main", head.encode())
    for name in run(["git", "-C", repo, "ls-files"]).split():
        committed = run(["git", "-C", repo, "show", f"HEAD:{name}"]).encode()
        wait_for_save(f"{folder}/repo/{name}", committed)


def test_npm_install_offline(folder):
    local = mount_dir(folder)
    for name in ("package.json", "package-lock.json"):
        shutil.copy(f"{NPM_V1}/{name}", f"{local}/{name}")
    started = time.monotonic()
    run(["npm", "ci", "--offline", "--no-audit", "--no-fund", "--ignore-scripts",
         "--no-bin-links", "--loglevel=error", "--cache", NPM_CACHE],
        cwd=local, seconds=NPM_DEADLINE_SECONDS)
    print(f"\nnfs: npm ci of the v1 lockfile took {time.monotonic() - started:.1f} s")
    run(["node", "-e", f"require('{NPM_PACKAGE}')"], cwd=local)


def test_change_through_the_api_shows(folder):
    path = f"{folder}/shared.txt"
    put(path, "before", wait=False)
    wait_visible(path)
    local = f"{MOUNT_NFS}{path}"
    assert open(local).read() == "before"

    put(path, "after the API change", wait=False)
    started = time.monotonic()
    wait_until(lambda: open(local).read() == "after the API change",
               timeout=API_CHANGE_LIMIT_SECONDS, interval=0.05)
    print(f"\nnfs: a change through the API showed on the mount after "
          f"{time.monotonic() - started:.2f} s")


def test_local_only_names_stay_off_the_server(folder):
    local = mount_dir(folder)
    os.makedirs(f"{local}/.Trashes")
    local_only = {".DS_Store": b"finder", "._x": b"apple double", ".Trashes/x": b"trash"}
    for name, content in local_only.items():
        with open(f"{local}/{name}", "wb") as file:
            file.write(content)
    with open(f"{local}/regular.txt", "wb") as file:
        file.write(b"saved")

    for name, content in local_only.items():
        assert open(f"{local}/{name}", "rb").read() == content
    # The regular file's save shows the local-only ones had their chance to reach the server.
    wait_for_save(f"{folder}/regular.txt", b"saved")
    time.sleep(PAST_IDLE_SAVE_SECONDS)
    for name in local_only:
        assert not server_has(f"{folder}/{name}"), name
    assert listed_names(folder) == ["regular.txt"]


def test_deleted_open_file_never_reaches_the_server(folder):
    local = mount_dir(folder)
    file = open(f"{local}/scratch.bin", "wb")
    try:
        file.write(b"first")
        file.flush()
        os.remove(f"{local}/scratch.bin")
        file.write(b" and more after the delete")
        file.flush()
        os.fsync(file.fileno())
    finally:
        file.close()
    with open(f"{local}/marker.txt", "wb") as marker:
        marker.write(b"done")

    wait_for_save(f"{folder}/marker.txt", b"done")
    time.sleep(PAST_IDLE_SAVE_SECONDS)
    names = listed_names(folder)
    assert names == ["marker.txt"], names
    assert not any(name.startswith(".nfs") for name in os.listdir(local))


def test_slow_writer_versions(folder):
    # History on for the folder, so each save that is not merged becomes a version.
    put(f"{folder}/seed.txt", "seed", wait=False)
    api("PUT", "/v1/anchors", {"path": folder, "history": "on"})
    wait_visible(f"{folder}/seed.txt")
    content = os.urandom(SLOW_WRITER_BYTES)
    with tempfile.NamedTemporaryFile() as source:
        source.write(content)
        source.flush()
        started = time.monotonic()
        run(["sh", "-c", f'pv -q -L {SLOW_WRITER_RATE} "$0" > "$1"', source.name,
             f"{MOUNT_NFS}{folder}/slow.bin"], seconds=120)
        wrote = time.monotonic() - started
    path = f"{folder}/slow.bin"
    wait_until(lambda: hashlib.sha256(get(path)).digest() == hashlib.sha256(content).digest()
               if server_has(path) else False, timeout=SAVE_WAIT_SECONDS + 30, interval=0.5)

    _, body = api("GET", f"/v1/versions?path={urllib.parse.quote(path)}")
    versions = json.loads(body)["versions"]
    _, body = api("GET", f"/v1/changes?path={urllib.parse.quote(path)}")
    saves = [change for change in json.loads(body)["changes"] if change["op"] in ("create", "write")]
    print(f"\nnfs: slow writer, {SLOW_WRITER_BYTES // MIB} MiB at {SLOW_WRITER_RATE}/s in "
          f"{wrote:.1f} s: {len(versions)} versions, {len(saves)} saves in the change log")
    assert len(versions) >= 1
