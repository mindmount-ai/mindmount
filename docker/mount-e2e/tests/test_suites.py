import glob
import os
import re
import subprocess

import pytest

from conftest import MOUNT_A, put

PJDFSTEST_ROOT = "/opt/pjdfstest/tests"
NOT_OK = re.compile(r"not ok (\d+)")
PJDFSTEST_DIRS = ["open", "unlink", "rename", "mkdir", "rmdir", "truncate", "ftruncate"]


FSX_OPERATIONS = "5000"
FSX_SEED = "42"
FSX_TIMEOUT_SECONDS = 1800
FSX_WITHOUT_MMAP_FLAGS = ["-R", "-W"]


@pytest.mark.parametrize("mmap", [False, True], ids=["without-mmap", "with-mmap"])
def test_fsx(folder, mmap):
    os.makedirs(f"{MOUNT_A}{folder}")
    flags = [] if mmap else FSX_WITHOUT_MMAP_FLAGS
    result = subprocess.run(
        ["fsx", "-N", FSX_OPERATIONS, "-S", FSX_SEED, *flags, f"{MOUNT_A}{folder}/fsx.dat"],
        capture_output=True, text=True, timeout=FSX_TIMEOUT_SECONDS,
    )
    assert result.returncode == 0, result.stdout[-4000:]


def pjdfstest_failures(script, workdir):
    """`{"<dir>/<file>.t:<n>": "not ok ..."}` for each failed test (TODO lines are not
    failures). A script that ends before its plan is done fails as `<file>:incomplete`."""
    result = subprocess.run(["sh", script], cwd=workdir, capture_output=True, text=True, timeout=600)
    name = os.path.relpath(script, PJDFSTEST_ROOT)
    output = result.stdout.splitlines()
    failures = {
        f"{name}:{NOT_OK.match(line).group(1)}": line
        for line in output if NOT_OK.match(line) and "# TODO" not in line
    }
    plan = re.search(r"^1\.\.(\d+)$", result.stdout, re.M)
    ran = sum(1 for line in output if re.match(r"(not )?ok \d+", line))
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
        known = {entry for entry in (line.split("#")[0].strip() for line in baseline) if entry}
    scripts = {entry for entry in known if ":" not in entry}
    tests = known - scripts
    failed_scripts = {key.split(":")[0] for key in failures}
    unexpected = sorted(
        key for key in failures if key not in tests and key.split(":")[0] not in scripts
    )
    assert not unexpected, "\n".join(f"{key}: {failures[key][:300]}" for key in unexpected)
    # The baseline cannot go stale: a listed test or script that now passes is listed no more.
    stale = sorted((tests - set(failures)) | (scripts - failed_scripts))
    assert not stale, "now passing, remove from known-pjdfstest-failures.txt:\n" + "\n".join(stale)
