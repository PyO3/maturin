"""
maturin's implementation of the PEP 517 interface. Calls maturin through subprocess

The Rust implementation writes its return value as JSON (`{"artifact": "..."}`)
to the temporary file specified by `MATURIN_PEP517_RESULT_FILE` (falling back to
the last line of stdout for older `maturin` binaries that don't recognize the
environment variable).

On windows, apparently pip's subprocess handling sets stdout to some windows encoding (e.g. cp1252 on my machine),
even though the terminal supports utf8. Writing directly to the binary stdout buffer avoids encoding errors due to
maturin's emojis.
"""

from __future__ import annotations

import json
import os
import platform
import shlex
import shutil
import struct
import subprocess
import sys
import sysconfig
import tempfile
from subprocess import SubprocessError
from typing import Any, Mapping

_RUST_EXTRA_ENV: dict[str, str] | None = None


def _is_truthy_env(name: str) -> bool:
    value = os.getenv(name, "").strip().lower()
    return value not in {"", "0", "false", "no", "off"}


def _split_windows_args(value: str) -> list[str]:
    """Tokenize Windows CLI arguments while supporting mid-token quoting (e.g. `--flag="a b"`)."""
    args: list[str] = []
    current: list[str] = []
    in_token = False
    quote: str | None = None
    i = 0
    n = len(value)
    while i < n:
        ch = value[i]
        if quote is None:
            if ch.isspace():
                if in_token:
                    args.append("".join(current))
                    current = []
                    in_token = False
                i += 1
                continue
            if ch in ('"', "'"):
                quote = ch
                in_token = True
                i += 1
                continue
        elif ch == quote:
            quote = None
            i += 1
            continue
        if ch == "\\":
            bs = 0
            while i < n and value[i] == "\\":
                bs += 1
                i += 1
            if i < n and value[i] == '"' and (quote is None or quote == '"'):
                current.append("\\" * (bs // 2))
                if bs % 2 == 1:
                    current.append('"')
                    in_token = True
                    i += 1
            else:
                current.append("\\" * bs)
                in_token = True
            continue
        current.append(ch)
        in_token = True
        i += 1
    if quote is not None:
        raise ValueError("No closing quotation")
    if in_token:
        args.append("".join(current))
    return args


def _split_args(value: str) -> list[str]:
    if not value:
        return []
    if os.name == "nt":
        return _split_windows_args(value)
    return shlex.split(value, posix=True)


def _find_maturin_script_in_distribution(exe_name: str) -> str | None:
    """Return the `maturin` script installed by the distribution this module was imported from."""
    try:
        from importlib import metadata
    except ImportError:  # Python 3.7
        return None
    try:
        dist = metadata.distribution("maturin")
    except metadata.PackageNotFoundError:
        return None
    # Only trust the distribution that actually provides this module.
    if os.path.normcase(os.path.realpath(str(dist.locate_file("maturin/__init__.py")))) != os.path.normcase(
        os.path.realpath(__file__)
    ):
        return None
    for file in dist.files or []:
        if file.name == exe_name and file.parent.name in ("bin", "Scripts"):
            candidate = os.path.realpath(str(dist.locate_file(file)))
            if os.path.isfile(candidate):
                return candidate
    return None


def _find_maturin_executable() -> str:
    """Locate the `maturin` binary matching this Python package.

    pip's isolated build environment installs build requirements under a temporary
    prefix and only exposes their scripts through `PATH`; `sysconfig.get_path("scripts")`
    still points at the outer environment, which may hold a different maturin version.
    So prefer the script recorded by this package's own distribution, then `PATH`, and
    only then the active scheme's scripts directory (e.g. a non-activated virtualenv).
    """
    exe_name = "maturin.exe" if sys.platform == "win32" else "maturin"
    candidate = _find_maturin_script_in_distribution(exe_name)
    if candidate:
        return candidate
    on_path = shutil.which("maturin")
    if on_path:
        return on_path
    scripts_dir = sysconfig.get_path("scripts")
    if scripts_dir:
        candidate = os.path.join(scripts_dir, exe_name)
        if os.path.isfile(candidate):
            return candidate
    return "maturin"


def get_config() -> dict[str, Any]:
    try:
        import tomllib
    except ModuleNotFoundError:
        import tomli as tomllib  # type: ignore

    with open("pyproject.toml", "rb") as fp:
        pyproject_toml = tomllib.load(fp)
    return pyproject_toml.get("tool", {}).get("maturin", {})


def get_maturin_pep517_args(config_settings: Mapping[str, Any] | None = None) -> list[str]:
    build_args = None
    if config_settings:
        # TODO: Deprecate and remove build-args in favor of maturin.build-args in maturin 2.0
        build_args = config_settings.get("maturin.build-args")
        if build_args is None:
            build_args = config_settings.get("build-args")
    if build_args is None:
        env_args = os.getenv("MATURIN_PEP517_ARGS", "")
        return _split_args(env_args)
    if isinstance(build_args, str):
        return _split_args(build_args)
    return list(build_args)


def _get_sys_executable() -> str:
    executable = sys.executable
    if _is_truthy_env("MATURIN_PEP517_USE_BASE_PYTHON") or get_config().get("use-base-python"):
        # Use the base interpreter path when running inside a venv to avoid recompilation
        # when switching between venvs
        base_executable = sys._base_executable  # type: ignore[attr-defined]
        if base_executable and os.path.exists(base_executable):
            executable = os.path.realpath(base_executable)
    return executable


def _additional_pep517_args() -> list[str]:
    # Support building for 32-bit Python on x64 Windows
    if platform.system().lower() == "windows" and platform.machine().lower() == "amd64":
        pointer_width = struct.calcsize("P") * 8
        if pointer_width == 32:
            return ["--target", "i686-pc-windows-msvc"]
    return []


def _has_interpreter_arg(args: list[str]) -> bool:
    """Return True if `args` already contains an interpreter selection flag."""
    for arg in args:
        if arg == "--":
            break
        if (
            arg in ("--interpreter", "-i", "--find-interpreter")
            or arg.startswith("--interpreter=")
            or (arg.startswith("-i") and len(arg) > 2)
        ):
            return True
    return False


def _has_compatibility_arg(args: list[str]) -> bool:
    """Return True if `args` already contains a `--compatibility` / `--manylinux` flag."""
    for arg in args:
        if arg == "--":
            break
        if arg in ("--compatibility", "--manylinux") or arg.startswith(("--compatibility=", "--manylinux=")):
            return True
    return False


def _has_out_arg(args: list[str]) -> bool:
    """Return True if `args` already contains an `--out` / `-o` flag."""
    for arg in args:
        if arg == "--":
            break
        if arg in ("--out", "-o") or arg.startswith("--out=") or (arg.startswith("-o") and len(arg) > 2):
            return True
    return False


def _extract_manifest_path_args(args: list[str]) -> list[str]:
    """Extract `-m`/`--manifest-path` arguments from build args for `write-sdist`."""
    extracted: list[str] = []
    idx = 0
    while idx < len(args):
        arg = args[idx]
        if arg == "--":
            break
        if arg in ("--manifest-path", "-m"):
            if idx + 1 < len(args):
                extracted.extend(["--manifest-path", args[idx + 1]])
                idx += 2
                continue
        elif arg.startswith(("--manifest-path=", "-m=")):
            extracted.append(arg)
        elif arg.startswith("-m") and len(arg) > 2:
            extracted.extend(["--manifest-path", arg[2:]])
        idx += 1
    return extracted


def _get_env() -> dict[str, str] | None:
    global _RUST_EXTRA_ENV
    if _RUST_EXTRA_ENV is not None:
        return {**os.environ, **_RUST_EXTRA_ENV}
    if not _is_truthy_env("MATURIN_NO_INSTALL_RUST") and not shutil.which("cargo"):
        from puccinialin import setup_rust

        print("Rust not found, installing into a temporary directory")
        _RUST_EXTRA_ENV = setup_rust()
        return {**os.environ, **_RUST_EXTRA_ENV}
    return None


def _run_maturin(command: list[str], env: dict[str, str] | None) -> str:
    with tempfile.TemporaryDirectory() as tmpdir:
        result_path = os.path.join(tmpdir, "result.json")
        run_env = dict(os.environ if env is None else env)
        run_env["MATURIN_PEP517_RESULT_FILE"] = result_path
        print("Running `{}`".format(" ".join(command)))
        sys.stdout.flush()
        result = subprocess.run(command, stdout=subprocess.PIPE, env=run_env, check=False)
        sys.stdout.buffer.write(result.stdout)
        sys.stdout.flush()
        if result.returncode != 0:
            sys.stderr.write(f"Error: command {command} returned non-zero exit status {result.returncode}\n")
            sys.exit(result.returncode)
        if os.path.isfile(result_path):
            with open(result_path, encoding="utf-8") as fp:
                data = json.load(fp)
            if isinstance(data, dict):
                artifact = data.get("artifact")
                if isinstance(artifact, str) and artifact:
                    return artifact
        output = result.stdout.decode(errors="replace").strip()
        lines = output.splitlines()
        if not lines:
            sys.stderr.write(f"Error: command {command} produced no output\n")
            sys.exit(1)
        return lines[-1]


# noinspection PyUnusedLocal
def _build_wheel(
    wheel_directory: str,
    config_settings: Mapping[str, Any] | None = None,
    metadata_directory: str | None = None,
    editable: bool = False,
) -> str:
    # PEP 517 specifies that only `sys.executable` points to the correct
    # python interpreter
    base_command = [_find_maturin_executable(), "pep517", "build-wheel"]
    options = _additional_pep517_args()
    if editable:
        options.append("--editable")

    pep517_args = get_maturin_pep517_args(config_settings)
    if pep517_args:
        options.extend(pep517_args)

    # Only auto-inject the interpreter if the user has not already supplied one
    # via MATURIN_PEP517_ARGS / config_settings.
    if not _has_interpreter_arg(options):
        base_command.extend(["-i", _get_sys_executable()])

    if not _has_compatibility_arg(options):
        # default to off if not otherwise specified
        options = ["--compatibility", "off", *options]

    if not _has_out_arg(options):
        options = ["--out", wheel_directory, *options]

    env = _get_env()
    if metadata_directory is not None:
        env = dict(os.environ if env is None else env)
        env["MATURIN_PEP517_METADATA_DIR"] = metadata_directory
    elif (env is not None and "MATURIN_PEP517_METADATA_DIR" in env) or (
        env is None and "MATURIN_PEP517_METADATA_DIR" in os.environ
    ):
        env = dict(os.environ if env is None else env)
        env.pop("MATURIN_PEP517_METADATA_DIR", None)

    command = [*base_command, *options]

    wheel_path = _run_maturin(command, env)
    filename = os.path.basename(wheel_path)
    dest_path = os.path.join(wheel_directory, filename)
    if not (os.path.exists(dest_path) and os.path.samefile(wheel_path, dest_path)):
        shutil.copy2(wheel_path, dest_path)
    return filename


# noinspection PyUnusedLocal
def build_wheel(
    wheel_directory: str,
    config_settings: Mapping[str, Any] | None = None,
    metadata_directory: str | None = None,
) -> str:
    return _build_wheel(wheel_directory, config_settings, metadata_directory)


# noinspection PyUnusedLocal
def build_sdist(sdist_directory: str, config_settings: Mapping[str, Any] | None = None) -> str:
    command = [_find_maturin_executable(), "pep517", "write-sdist", "--sdist-directory", sdist_directory]
    manifest_args = _extract_manifest_path_args(get_maturin_pep517_args(config_settings))
    if manifest_args:
        command.extend(manifest_args)
    return _run_maturin(command, _get_env())


# noinspection PyUnusedLocal
def get_requires_for_build_wheel(config_settings: Mapping[str, Any] | None = None) -> list[str]:
    if get_config().get("bindings") == "cffi" and platform.python_implementation() != "PyPy":
        requirements = ["cffi"]
    else:
        requirements = []
    if not _is_truthy_env("MATURIN_NO_INSTALL_RUST") and not shutil.which("cargo"):
        requirements += ["puccinialin"]
    return requirements


# noinspection PyUnusedLocal
def build_editable(
    wheel_directory: str,
    config_settings: Mapping[str, Any] | None = None,
    metadata_directory: str | None = None,
) -> str:
    return _build_wheel(wheel_directory, config_settings, metadata_directory, editable=True)


# Requirements to build an editable are the same as for a wheel
get_requires_for_build_editable = get_requires_for_build_wheel


# noinspection PyUnusedLocal
def get_requires_for_build_sdist(config_settings: Mapping[str, Any] | None = None) -> list[str]:
    requirements = []
    if not _is_truthy_env("MATURIN_NO_INSTALL_RUST") and not shutil.which("cargo"):
        requirements += ["puccinialin"]
    return requirements


# noinspection PyUnusedLocal
def prepare_metadata_for_build_wheel(metadata_directory: str, config_settings: Mapping[str, Any] | None = None) -> str:
    print("Checking for Rust toolchain....")
    is_cargo_installed = False
    env = _get_env()
    # On Windows, the `PATH` in `env` doesn't influence PATH resolution for the spawned
    # process, so we resolve manually.
    cargo = shutil.which("cargo", path=env.get("PATH") if env else None)
    if cargo is not None:
        try:
            output = subprocess.check_output([cargo, "--version"], env=env).decode("utf-8", "ignore")
            if "cargo" in output:
                is_cargo_installed = True
        except (FileNotFoundError, SubprocessError):
            pass

    if not is_cargo_installed:
        sys.stderr.write(
            "\nCargo, the Rust package manager, is not installed or is not on PATH.\n"
            "This package requires Rust and Cargo to compile extensions. Install it through\n"
            "the system's package manager or via https://rustup.rs/\n\n"
        )
        sys.exit(1)

    command = [
        _find_maturin_executable(),
        "pep517",
        "write-dist-info",
        "--metadata-directory",
        metadata_directory,
    ]
    options = _additional_pep517_args()
    pep517_args = get_maturin_pep517_args(config_settings)
    if pep517_args:
        options.extend(pep517_args)

    # PEP 517 specifies that only `sys.executable` points to the correct python
    # interpreter. Only auto-inject it if the user has not already supplied one
    # via MATURIN_PEP517_ARGS / config_settings, otherwise we'd pass
    # `--interpreter` twice and trip the strict arity check in maturin.
    # Insert it before the user args: they may end with `-- <rustc args>`, and
    # anything appended after that would be forwarded to rustc.
    if not _has_interpreter_arg(options):
        command.extend(["--interpreter", _get_sys_executable()])
    command.extend(options)

    return _run_maturin(command, env)


# Metadata for editable are the same as for a wheel
prepare_metadata_for_build_editable = prepare_metadata_for_build_wheel
