#!/usr/bin/env python3
"""Stream nextest output and identify possible test-temp exhaustion on failure."""
import os
import re
import subprocess
import sys


FULL = re.compile(rb"no space left on device|\bENOSPC\b|database or disk is full|SQLITE_FULL", re.I)
SQLITE_IO = re.compile(rb"disk I/O error|SQLITE_IOERR", re.I)


def run(command):
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    full = False
    sqlite_io = False
    for line in process.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
        full |= bool(FULL.search(line))
        sqlite_io |= bool(SQLITE_IO.search(line))
    status = process.wait()
    folder = os.environ.get("NUCLEUS_TEST_TMPDIR")
    if status and folder and (full or sqlite_io):
        if full:
            print(f"Test temp ran out of space (or an ENOSPC failure occurred): {folder}", file=sys.stderr)
        else:
            print(f"SQLite I/O error: test temp may have run out of space: {folder}", file=sys.stderr)
    return status if status >= 0 else 128 - status


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:]))
