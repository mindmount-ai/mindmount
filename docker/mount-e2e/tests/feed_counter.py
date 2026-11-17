"""The counter of the change-feed tests, run as a child process so a call stuck in a mount is
killed at the test's deadline.

`write <folder> <log> <stop file> <deadline s>`: every 100 ms, saves `values/<n>` (content
`<n>`) and then `counter` (content `<n> <time>`) in the folder, each with an fsync, so the
save has reached the server when its line is logged. A failed save is retried with the same
`n`, so a value is never skipped.

`read <folder> <log> <stop file> <deadline s>`: reads `counter` in a loop and lists `values/`
every few reads, logging what each answer showed and when it was asked.

Both stop when the stop file exists, or at the deadline. Every log line is one JSON object;
times are `time.time()`, shared by the processes of the runner container."""
import json
import os
import sys
import time

TICK_SECONDS = 0.1
READ_PAUSE_SECONDS = 0.02
READS_PER_LISTING = 5


def save(path, content):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, content.encode())
        os.fsync(fd)
    finally:
        os.close(fd)


def write(folder, log, stop, deadline):
    os.makedirs(f"{folder}/values", exist_ok=True)
    n = 1
    next_tick = time.time()
    while not os.path.exists(stop) and time.time() < deadline:
        started = time.time()
        try:
            save(f"{folder}/values/{n}", f"{n}\n")
            value_saved = time.time()
            save(f"{folder}/counter", f"{n} {started:.3f}\n")
        except OSError as error:
            log({"n": n, "error": str(error), "at": time.time()})
            time.sleep(TICK_SECONDS)
            continue
        log({"n": n, "started": started, "value_saved": value_saved, "saved": time.time()})
        n += 1
        next_tick = max(next_tick + TICK_SECONDS, time.time())
        time.sleep(max(0.0, next_tick - time.time()))


def read(folder, log, stop, deadline):
    reads = 0
    while not os.path.exists(stop) and time.time() < deadline:
        asked = time.time()
        try:
            with open(f"{folder}/counter") as counter:
                content = counter.read()
            log({"asked": asked, "answered": time.time(), "n": int(content.split()[0])})
        except (OSError, ValueError, IndexError) as error:
            log({"asked": asked, "error": f"{type(error).__name__}: {error}"})
        reads += 1
        if reads % READS_PER_LISTING == 0:
            asked = time.time()
            try:
                names = os.listdir(f"{folder}/values")
                log({"asked": asked, "answered": time.time(), "values": sorted(int(n) for n in names)})
            except (OSError, ValueError) as error:
                log({"asked": asked, "listing_error": f"{type(error).__name__}: {error}"})
        time.sleep(READ_PAUSE_SECONDS)


def main():
    mode, folder, log_path, stop, deadline_seconds = sys.argv[1:6]
    deadline = time.time() + float(deadline_seconds)
    with open(log_path, "a", buffering=1) as log_file:
        def log(entry):
            log_file.write(json.dumps(entry) + "\n")

        {"write": write, "read": read}[mode](folder, log, stop, deadline)


if __name__ == "__main__":
    main()
