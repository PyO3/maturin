from __future__ import annotations

import os
import sys
import sysconfig
from pathlib import Path


def get_maturin_path() -> Path | None:
    exe_name = "maturin.exe" if sys.platform == "win32" else "maturin"
    seen: set[str] = set()
    candidate_dirs: list[str] = []

    # Check the active scheme's scripts directory first, then fall back to all schemes.
    active_scripts = sysconfig.get_path("scripts")
    if active_scripts:
        candidate_dirs.append(active_scripts)
        seen.add(active_scripts)
    for scheme in sysconfig.get_scheme_names():
        scripts_dir = sysconfig.get_path("scripts", scheme)
        if scripts_dir and scripts_dir not in seen:
            candidate_dirs.append(scripts_dir)
            seen.add(scripts_dir)

    for scripts_dir in candidate_dirs:
        candidate = Path(scripts_dir) / exe_name
        if candidate.is_file():
            return candidate

    return None


if __name__ == "__main__":
    maturin = get_maturin_path()
    if maturin is None:
        print("Unable to find `maturin` script", file=sys.stderr)
        sys.exit(1)

    if sys.platform == "win32":
        import subprocess

        code = subprocess.call([str(maturin)] + sys.argv[1:])
        sys.exit(code)
    else:
        os.execv(maturin, [str(maturin)] + sys.argv[1:])
