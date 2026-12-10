from __future__ import annotations

import os
import shutil
import sys
import sysconfig
from pathlib import Path

from . import _find_maturin_script_in_distribution


def get_maturin_path() -> Path | None:
    exe_name = "maturin.exe" if sys.platform == "win32" else "maturin"

    # Prefer the script installed by this package's own distribution, then PATH,
    # and only then sysconfig scripts directories (pip's isolated build env exposes
    # build requirements via PATH while sysconfig points at the outer environment).
    from_dist = _find_maturin_script_in_distribution(exe_name)
    if from_dist:
        return Path(from_dist)

    on_path = shutil.which("maturin")
    if on_path:
        return Path(on_path)

    seen: set[str] = set()
    candidate_dirs: list[str] = []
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
