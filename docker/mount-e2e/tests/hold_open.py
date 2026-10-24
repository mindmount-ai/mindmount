"""Holds a mount busy for run.sh's shutdown check: its working folder is inside the mount
and a file there is written but never closed. Usage: hold_open.py <folder> <ready-file>."""
import os
import sys
import time

HELD_FILE = "held.txt"
HELD_CONTENT = b"written before SIGTERM, never closed\n"
HOLD_SECONDS = 600


def hold(folder, ready):
    os.makedirs(folder, exist_ok=True)
    os.chdir(folder)
    held = os.open(HELD_FILE, os.O_CREAT | os.O_WRONLY)
    os.write(held, HELD_CONTENT)
    open(ready, "w").close()
    time.sleep(HOLD_SECONDS)


# run.sh imports HELD_CONTENT from this file to check the save.
if __name__ == "__main__":
    hold(sys.argv[1], sys.argv[2])
