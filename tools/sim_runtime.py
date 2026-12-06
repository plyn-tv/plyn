"""Prepare a simulator runtime directory under a trusted parent."""

import os
from pathlib import Path
import stat
import sys


def prepare(runtime):
    path = Path(runtime)
    # Restrict new parent directories too. Do not change permissions on existing paths.
    old_umask = os.umask(0o077)
    try:
        path.mkdir(parents=True, exist_ok=True)
    finally:
        os.umask(old_umask)

    info = path.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid()
            or info.st_mode & (stat.S_IWGRP | stat.S_IWOTH)):
        raise OSError(f"{path} must be a directory you own, with no group or other write access")


if __name__ == "__main__":
    try:
        prepare(sys.argv[1])
    except OSError as exc:
        sys.exit(f"simulator runtime: {exc}")
