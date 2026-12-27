"""Executable files through the real kernels (docs/specs/2026-12-27-executable-files.md)."""
import errno
import json
import os
import stat
import subprocess
import sys
import urllib.parse

import pytest

from conftest import (MOUNT_A, MOUNT_B, MOUNT_NFS, MOUNT_RO, MOUNT_ROOTED, api, put, sync_mount,
                      wait_until)

SCRIPT = "#!/bin/sh\necho ran as $(id -u)\n"
NOBODY = 65534
# NFS saves a new file 1 s after its last write; attributes are trusted 1 s.
NFS_WAIT_SECONDS = 15


def mode_of(path):
    return stat.S_IMODE(os.stat(path).st_mode)


def stored(path):
    """The flag on the server; None while the file is not there."""
    try:
        return json.loads(api("GET", f"/v1/stat?path={urllib.parse.quote(path)}")[1])["executable"]
    except OSError:
        return None


def run_as(uid, path):
    return subprocess.run(["setpriv", "--reuid", str(uid), "--regid", str(uid), "--clear-groups",
                           path], capture_output=True, text=True, timeout=30)


def assert_refused_for_root(path):
    with pytest.raises(PermissionError) as raised:
        subprocess.run([path], timeout=30)
    assert raised.value.errno == errno.EACCES


def test_chmod_makes_a_script_run_as_the_user_who_starts_it(folder):
    put(f"{folder}/run.sh", SCRIPT)
    script = f"{MOUNT_A}{folder}/run.sh"
    assert_refused_for_root(script)

    subprocess.run(["chmod", "+x", script], check=True)
    assert mode_of(script) == 0o755
    assert run_as(NOBODY, script).stdout == f"ran as {NOBODY}\n"
    assert run_as(0, script).stdout == "ran as 0\n"
    wait_until(lambda: mode_of(f"{MOUNT_B}{folder}/run.sh") == 0o755, timeout=3)
    wait_until(lambda: mode_of(f"{MOUNT_RO}{folder}/run.sh") == 0o555, timeout=3)

    subprocess.run(["chmod", "-x", script], check=True)
    assert_refused_for_root(script)


@pytest.mark.parametrize("mount", [MOUNT_A, MOUNT_NFS])
def test_a_setuid_program_runs_as_the_user_who_starts_it(folder, mount):
    # The kernel ignores setuid on scripts, so this needs a program. `id -u` prints the
    # effective user; the file shows as uid 1000's.
    put(f"{folder}/keep", "")
    wait_until(lambda: os.path.isdir(f"{mount}{folder}"), timeout=5)
    program = f"{mount}{folder}/id"
    subprocess.run(["cp", "/usr/bin/id", program], check=True)
    subprocess.run(["chmod", "6755", program], check=True)
    assert mode_of(program) == 0o755
    out = subprocess.run(["setpriv", "--reuid", str(NOBODY), "--regid", str(NOBODY),
                          "--clear-groups", program, "-u"], capture_output=True, text=True, timeout=30)
    assert out.stdout == f"{NOBODY}\n", out.stderr


def test_no_exec_still_loads_native_libraries(folder):
    put(f"/rooted{folder}/keep", "", wait=False)
    wait_until(lambda: os.path.isdir(f"{MOUNT_ROOTED}{folder}"), timeout=5)
    library = f"{MOUNT_ROOTED}{folder}/libz.so.1"
    subprocess.run(["cp", library_path("libz.so.1"), library], check=True)
    # In a child: a library loaded here would keep the mount's file open.
    subprocess.run([sys.executable, "-c", "import ctypes, sys; ctypes.CDLL(sys.argv[1]).zlibVersion",
                    library], check=True, timeout=30)


def library_path(name):
    listed = subprocess.run(["ldconfig", "-p"], check=True, capture_output=True, text=True).stdout
    return next(line.split()[-1] for line in listed.splitlines() if line.split()[:1] == [name])


@pytest.mark.parametrize("mount", [MOUNT_A, MOUNT_NFS])
def test_every_mount_is_nosuid_and_nodev(mount):
    with open("/proc/mounts") as mounts:
        options = next(line.split()[3] for line in mounts if line.split()[1] == mount).split(",")
    assert {"nosuid", "nodev"} <= set(options), options


def test_programs_that_create_or_replace_files_keep_the_flag(folder):
    local = f"{MOUNT_A}{folder}"
    os.makedirs(local)
    put(f"{folder}/tool", SCRIPT)
    subprocess.run(["sh", "-ec", """
        cd "$0"
        chmod +x tool
        cp tool copy
        sed -i s/ran/RAN/ tool
        cp tool again; rm again; echo data > again
    """, local], check=True)
    assert mode_of(f"{local}/tool") == 0o755
    assert run_as(NOBODY, f"{local}/tool").stdout.startswith("RAN")
    sync_mount(MOUNT_A)
    assert [stored(f"{folder}/{name}") for name in ("tool", "copy", "again")] == [True, True, False]


def test_git_checkout_keeps_the_mode_of_scripts(folder):
    repo = f"{MOUNT_A}{folder}/repo"
    os.makedirs(repo)
    env = {**os.environ, "GIT_AUTHOR_NAME": "e2e", "GIT_AUTHOR_EMAIL": "", "GIT_COMMITTER_NAME": "e2e",
           "GIT_COMMITTER_EMAIL": "", "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "safe.directory",
           "GIT_CONFIG_VALUE_0": "*"}
    out = subprocess.run(["sh", "-ec", """
        cd "$0"
        git init -q . && git config core.fileMode true
        printf '#!/bin/sh\necho hi\n' > run.sh; echo x > plain; chmod +x run.sh
        git add . && git commit -qm one
        rm run.sh plain && git checkout -q -- .
        git status --porcelain; ./run.sh
    """, repo], env=env, capture_output=True, text=True, timeout=120)
    assert (out.returncode, out.stdout) == (0, "hi\n"), out.stderr
    assert (mode_of(f"{repo}/run.sh"), mode_of(f"{repo}/plain")) == (0o755, 0o644)


def test_no_exec_refuses_a_script_for_root_too(folder):
    # The rooted mount runs with --no-exec; its folders are below /rooted on the server.
    put(f"/rooted{folder}/run.sh", SCRIPT)
    api("PATCH", "/v1/executable", {"path": f"/rooted{folder}/run.sh", "executable": True})
    script = f"{MOUNT_ROOTED}{folder}/run.sh"
    wait_until(lambda: os.path.exists(script), timeout=3)
    assert mode_of(script) == 0o644
    assert_refused_for_root(script)
    subprocess.run(["chmod", "+x", script], check=True)
    assert_refused_for_root(script)
    subprocess.run(["sed", "-i", "s/ran/RAN/", script], check=True)
    sync_rooted(folder)
    assert stored(f"/rooted{folder}/run.sh") is True, "other mounts keep it executable"


def test_the_nfs_backend_runs_scripts_too(folder):
    put(f"{folder}/run.sh", SCRIPT)
    local = f"{MOUNT_NFS}{folder}"
    script = f"{local}/run.sh"
    wait_until(lambda: os.path.exists(script), timeout=5)
    assert_refused_for_root(script)
    subprocess.run(["chmod", "4755", script], check=True)
    assert mode_of(script) == 0o755
    assert run_as(NOBODY, script).stdout == f"ran as {NOBODY}\n"
    subprocess.run(["cp", script, f"{local}/copy"], check=True)
    wait_until(lambda: stored(f"{folder}/copy") is True, timeout=NFS_WAIT_SECONDS)

    # Another machine's chmod: the kernel may trust what it knew for a moment, not for long.
    api("PATCH", "/v1/executable", {"path": f"{folder}/run.sh", "executable": False})
    took = wait_until(lambda: run_refused(script), timeout=NFS_WAIT_SECONDS)
    print(f"\nnfs: a remote chmod -x was enforced after {took:.1f} s")


def sync_rooted(folder):
    """`sync_mount` uses a marker the rooted mount does not have: an fsync of any file does."""
    fd = os.open(f"{MOUNT_ROOTED}{folder}/run.sh", os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def run_refused(path):
    try:
        subprocess.run([path], capture_output=True, timeout=30)
        return False
    except PermissionError:
        return True
