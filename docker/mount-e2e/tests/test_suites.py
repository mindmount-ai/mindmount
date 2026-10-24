import glob
import os
import re
import subprocess

from conftest import MOUNT_A, put

PJDFSTEST_ROOT = "/opt/pjdfstest/tests"
NOT_OK = re.compile(r"not ok (\d+)")
PJDFSTEST_DIRS = ["open", "unlink", "rename", "mkdir", "rmdir", "truncate", "ftruncate"]


def test_fsx_without_mmap(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    result = subprocess.run(["fsx", "-N", "5000", "-S", "42", "-R", "-W", f"{MOUNT_A}{folder}/fsx.dat"],
                            capture_output=True, text=True, timeout=1800)
    assert result.returncode == 0, result.stdout[-4000:]


def test_fsx_with_mmap(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    result = subprocess.run(["fsx", "-N", "5000", "-S", "42", f"{MOUNT_A}{folder}/fsx.dat"],
                            capture_output=True, text=True, timeout=1800)
    assert result.returncode == 0, result.stdout[-4000:]


def pjdfstest_failures(script, workdir):
    """`{"<dir>/<file>.t:<n>": "not ok ..."}` for each failed test (TODO lines are not
    failures). A script that ends before its plan is done fails as `<file>:incomplete`."""
    result = subprocess.run(["sh", script], cwd=workdir, capture_output=True, text=True, timeout=600)
    name = os.path.relpath(script, PJDFSTEST_ROOT)
    output = result.stdout.splitlines()
    failures = {
        f"{name}:{NOT_OK.match(l).group(1)}": l
        for l in output if NOT_OK.match(l) and "# TODO" not in l
    }
    plan = re.search(r"^1\.\.(\d+)$", result.stdout, re.M)
    ran = sum(1 for l in output if re.match(r"(not )?ok \d+", l))
    if not plan or ran != int(plan.group(1)):
        failures[f"{name}:incomplete"] = (result.stdout + result.stderr)[-300:]
    return failures


def test_pjdfstest_subset_has_no_unexpected_failures(folder):
    # Server folders exist while they hold something: without this file, the working folder
    # would vanish when a test removes its last entry.
    put(f"{folder}/.keep", "")
    workdir = f"{MOUNT_A}{folder}"
    failures = {}
    for directory in PJDFSTEST_DIRS:
        for script in sorted(glob.glob(f"{PJDFSTEST_ROOT}/{directory}/*.t")):
            failures.update(pjdfstest_failures(script, workdir))
    with open("/known-pjdfstest-failures.txt") as baseline:
        known = {l.split("#")[0].strip() for l in baseline if l.split("#")[0].strip()}
    unexpected = sorted(set(failures) - known)
    assert not unexpected, "\n".join(f"{key}: {failures[key][:300]}" for key in unexpected)
