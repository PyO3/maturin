from __future__ import annotations

import importlib
import inspect
import io
import json
import os
import runpy
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

import maturin
from maturin import __main__ as maturin_main


class FakeBufferStream:
    def __init__(self) -> None:
        self.buffer = io.BytesIO()
        self.text = io.StringIO()

    def write(self, data: str) -> int:
        return self.text.write(data)

    def flush(self) -> None:
        pass


class TestEnvAndArgHelpers(unittest.TestCase):
    def test_is_truthy_env(self) -> None:
        for val in ("", "0", "false", "FALSE", " no ", "off"):
            with mock.patch.dict(os.environ, {"MATURIN_TEST_FLAG": val}, clear=False):
                self.assertFalse(maturin._is_truthy_env("MATURIN_TEST_FLAG"), repr(val))
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("MATURIN_TEST_FLAG", None)
            self.assertFalse(maturin._is_truthy_env("MATURIN_TEST_FLAG"))
        for val in ("1", "true", "True", "yes", "on", "custom"):
            with mock.patch.dict(os.environ, {"MATURIN_TEST_FLAG": val}, clear=False):
                self.assertTrue(maturin._is_truthy_env("MATURIN_TEST_FLAG"), repr(val))

    def test_split_windows_args(self) -> None:
        self.assertEqual(
            maturin._split_windows_args(r"--manifest-path C:\repo\sub\Cargo.toml"),
            ["--manifest-path", r"C:\repo\sub\Cargo.toml"],
        )
        self.assertEqual(
            maturin._split_windows_args('--flag="a b" \'c d\' ""'),
            ["--flag=a b", "c d", ""],
        )
        self.assertEqual(
            maturin._split_windows_args(r'"a\"b" "c\\" d\\'),
            ['a"b', "c\\", r"d\\"],
        )
        with self.assertRaisesRegex(ValueError, "No closing quotation"):
            maturin._split_windows_args('--flag="unterminated')

    def test_split_args_dispatches_by_os(self) -> None:
        self.assertEqual(maturin._split_args(""), [])
        with mock.patch.object(os, "name", "nt"):
            self.assertEqual(maturin._split_args(r"C:\a\b"), [r"C:\a\b"])
        with mock.patch.object(os, "name", "posix"):
            self.assertEqual(maturin._split_args("--features 'a b'"), ["--features", "a b"])

    def test_get_maturin_pep517_args_precedence_and_list_handling(self) -> None:
        src_list = ["--profile=dev", "--features", "a,b"]
        result = maturin.get_maturin_pep517_args({"build-args": src_list})
        self.assertEqual(result, ["--profile=dev", "--features", "a,b"])
        result.append("--mutated")
        self.assertEqual(src_list, ["--profile=dev", "--features", "a,b"])

        self.assertEqual(maturin.get_maturin_pep517_args({"maturin.build-args": ["--release"]}), ["--release"])
        with mock.patch.dict(os.environ, {"MATURIN_PEP517_ARGS": "--release"}, clear=False):
            self.assertEqual(
                maturin.get_maturin_pep517_args({"maturin.build-args": "", "build-args": "--strip"}),
                [],
            )
            self.assertEqual(
                maturin.get_maturin_pep517_args({"maturin.build-args": [], "build-args": ["--strip"]}),
                [],
            )
            self.assertEqual(
                maturin.get_maturin_pep517_args({"maturin.build-args": None, "build-args": "--strip"}),
                ["--strip"],
            )
            self.assertEqual(maturin.get_maturin_pep517_args(None), ["--release"])

    def test_has_arg_helpers_and_double_dash_barrier(self) -> None:
        self.assertFalse(maturin._has_interpreter_arg([]))
        self.assertFalse(maturin._has_interpreter_arg(["--release"]))
        for args in (
            ["--interpreter", "py"],
            ["-i", "py"],
            ["--interpreter=py"],
            ["-ipy"],
            ["--find-interpreter"],
        ):
            self.assertTrue(maturin._has_interpreter_arg(args), args)
        self.assertFalse(maturin._has_interpreter_arg(["--", "--interpreter", "py"]))

        for args in (
            ["--compatibility", "manylinux2014"],
            ["--compatibility=musllinux_1_2"],
            ["--manylinux", "2014"],
            ["--manylinux=off"],
        ):
            self.assertTrue(maturin._has_compatibility_arg(args), args)
        self.assertFalse(maturin._has_compatibility_arg(["--", "--compatibility", "off"]))

        for args in (["--out", "dist"], ["-o", "dist"], ["--out=dist"], ["-odist"]):
            self.assertTrue(maturin._has_out_arg(args), args)
        self.assertFalse(maturin._has_out_arg(["--", "--out", "dist"]))

    def test_extract_manifest_path_args(self) -> None:
        self.assertEqual(
            maturin._extract_manifest_path_args(
                [
                    "--release",
                    "-m",
                    "a/Cargo.toml",
                    "--manifest-path",
                    "b/Cargo.toml",
                    "--manifest-path=c/Cargo.toml",
                    "-md/Cargo.toml",
                    "-m=e/Cargo.toml",
                    "-m==f/Cargo.toml",
                    "--",
                    "-m",
                    "ignored/Cargo.toml",
                ]
            ),
            [
                "--manifest-path",
                "a/Cargo.toml",
                "--manifest-path",
                "b/Cargo.toml",
                "--manifest-path=c/Cargo.toml",
                "--manifest-path",
                "d/Cargo.toml",
                "-m=e/Cargo.toml",
                "-m==f/Cargo.toml",
            ],
        )
        self.assertEqual(maturin._extract_manifest_path_args(["-m"]), [])

    def test_additional_pep517_args_win32_on_amd64(self) -> None:
        with mock.patch("platform.system", return_value="Windows"), mock.patch(
            "platform.machine", return_value="AMD64"
        ), mock.patch("struct.calcsize", return_value=4):
            self.assertEqual(maturin._additional_pep517_args(), ["--target", "i686-pc-windows-msvc"])

        with mock.patch("platform.system", return_value="Windows"), mock.patch(
            "platform.machine", return_value="AMD64"
        ), mock.patch("struct.calcsize", return_value=8):
            self.assertEqual(maturin._additional_pep517_args(), [])

        with mock.patch("platform.system", return_value="Linux"), mock.patch(
            "platform.machine", return_value="x86_64"
        ), mock.patch("struct.calcsize", return_value=4):
            self.assertEqual(maturin._additional_pep517_args(), [])


class TestExecutableAndInterpreterSelection(unittest.TestCase):
    def test_get_sys_executable_default_env_pyproject_and_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            real_py = Path(tmpdir) / "real-python"
            real_py.write_text("", encoding="utf-8")
            link_py = Path(tmpdir) / "link-python"
            try:
                os.symlink(real_py, link_py)
            except OSError:
                link_py = real_py

            with mock.patch.dict(os.environ, {"MATURIN_PEP517_USE_BASE_PYTHON": "0"}, clear=False), mock.patch.object(
                maturin, "get_config", return_value={}
            ), mock.patch.object(sys, "_base_executable", str(link_py), create=True):
                self.assertEqual(maturin._get_sys_executable(), sys.executable)

            with mock.patch.dict(os.environ, {"MATURIN_PEP517_USE_BASE_PYTHON": "1"}, clear=False), mock.patch.object(
                maturin, "get_config", return_value={}
            ), mock.patch.object(sys, "_base_executable", str(link_py), create=True):
                self.assertEqual(maturin._get_sys_executable(), os.path.realpath(str(real_py)))

            with mock.patch.dict(os.environ, {}, clear=False), mock.patch.object(
                maturin, "get_config", return_value={"use-base-python": True}
            ), mock.patch.object(sys, "_base_executable", str(link_py), create=True):
                os.environ.pop("MATURIN_PEP517_USE_BASE_PYTHON", None)
                self.assertEqual(maturin._get_sys_executable(), os.path.realpath(str(real_py)))

            with mock.patch.dict(os.environ, {"MATURIN_PEP517_USE_BASE_PYTHON": "1"}, clear=False), mock.patch.object(
                maturin, "get_config", return_value={}
            ), mock.patch.object(sys, "_base_executable", str(Path(tmpdir) / "missing-python"), create=True):
                self.assertEqual(maturin._get_sys_executable(), sys.executable)

            with mock.patch.dict(os.environ, {"MATURIN_PEP517_USE_BASE_PYTHON": "1"}, clear=False), mock.patch.object(
                maturin, "get_config", return_value={}
            ), mock.patch.object(sys, "_base_executable", "", create=True):
                self.assertEqual(maturin._get_sys_executable(), sys.executable)

    def test_find_maturin_executable_and_main_discovery_order(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            dist_bin = root / "dist" / "bin" / "maturin"
            dist_bin.parent.mkdir(parents=True)
            dist_bin.write_text("", encoding="utf-8")

            scripts_dir = root / "scripts"
            scripts_dir.mkdir()
            scripts_bin = scripts_dir / "maturin"
            scripts_bin.write_text("", encoding="utf-8")

            class FakeDist:
                def __init__(self, init_path: Path, exe_path: Path) -> None:
                    self._init = init_path
                    self._exe = exe_path
                    self.files = [Path("bin/maturin")]

                def locate_file(self, path: object) -> Path:
                    if str(path) == "maturin/__init__.py":
                        return self._init
                    return self._exe

            # Distribution matching __file__ wins over PATH and sysconfig.
            matching_dist = FakeDist(Path(maturin.__file__), dist_bin)
            with mock.patch.object(sys, "platform", "linux"), mock.patch(
                "importlib.metadata.distribution", return_value=matching_dist
            ), mock.patch("shutil.which", return_value="/path/maturin"), mock.patch(
                "sysconfig.get_path", return_value=str(scripts_dir)
            ):
                self.assertEqual(maturin._find_maturin_executable(), os.path.realpath(str(dist_bin)))
                self.assertEqual(maturin_main.get_maturin_path(), Path(os.path.realpath(str(dist_bin))))

            # Mismatched distribution is ignored; PATH wins over sysconfig (pip isolated env).
            other_dist = FakeDist(root / "other" / "maturin" / "__init__.py", dist_bin)
            with mock.patch.object(sys, "platform", "linux"), mock.patch(
                "importlib.metadata.distribution", return_value=other_dist
            ), mock.patch("shutil.which", return_value="/isolated/bin/maturin"), mock.patch(
                "sysconfig.get_path", return_value=str(scripts_dir)
            ):
                self.assertEqual(maturin._find_maturin_executable(), "/isolated/bin/maturin")
                self.assertEqual(maturin_main.get_maturin_path(), Path("/isolated/bin/maturin"))

            # Falls back to sysconfig scripts dir when absent from dist and PATH.
            with mock.patch.object(sys, "platform", "linux"), mock.patch.object(
                maturin, "_find_maturin_script_in_distribution", return_value=None
            ), mock.patch("shutil.which", return_value=None), mock.patch(
                "sysconfig.get_path", return_value=str(scripts_dir)
            ):
                self.assertEqual(maturin._find_maturin_executable(), str(scripts_bin))

            # Falls back to literal "maturin" when nothing found.
            empty_dir = root / "empty"
            empty_dir.mkdir()
            with mock.patch.object(sys, "platform", "linux"), mock.patch.object(
                maturin, "_find_maturin_script_in_distribution", return_value=None
            ), mock.patch("shutil.which", return_value=None), mock.patch(
                "sysconfig.get_path", return_value=str(empty_dir)
            ):
                self.assertEqual(maturin._find_maturin_executable(), "maturin")

    def test_main_get_maturin_path_checks_all_sysconfig_schemes(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            empty_dir = root / "empty"
            empty_dir.mkdir()
            user_scripts = root / "nt_user_scripts"
            user_scripts.mkdir()
            exe = user_scripts / "maturin.exe"
            exe.write_text("", encoding="utf-8")

            def fake_get_path(name: str, scheme: str | None = None) -> str:
                if scheme == "nt_user":
                    return str(user_scripts)
                return str(empty_dir)

            with mock.patch.object(sys, "platform", "win32"), mock.patch.object(
                maturin_main, "_find_maturin_script_in_distribution", return_value=None
            ), mock.patch("shutil.which", return_value=None), mock.patch(
                "sysconfig.get_scheme_names", return_value=("nt", "nt_user")
            ), mock.patch("sysconfig.get_path", side_effect=fake_get_path):
                self.assertEqual(maturin_main.get_maturin_path(), exe)

            with mock.patch.object(sys, "platform", "win32"), mock.patch.object(
                maturin_main, "_find_maturin_script_in_distribution", return_value=None
            ), mock.patch("shutil.which", return_value=None), mock.patch(
                "sysconfig.get_scheme_names", return_value=("nt",)
            ), mock.patch("sysconfig.get_path", return_value=str(empty_dir)):
                self.assertIsNone(maturin_main.get_maturin_path())

    def test_main_entry_win32_posix_and_missing(self) -> None:
        fake_exe = Path("/fake/maturin.exe")

        with mock.patch.object(sys, "platform", "win32"), mock.patch.object(
            sys, "argv", ["maturin", "develop", "--release"]
        ), mock.patch.object(maturin, "_find_maturin_script_in_distribution", return_value=str(fake_exe)), mock.patch(
            "subprocess.call", return_value=7
        ) as call_mock, mock.patch("os.execv") as execv_mock:
            with self.assertRaises(SystemExit) as ctx:
                runpy.run_module("maturin.__main__", run_name="__main__")
            self.assertEqual(ctx.exception.code, 7)
            call_mock.assert_called_once_with([str(fake_exe), "develop", "--release"])
            execv_mock.assert_not_called()

        fake_posix = Path("/fake/maturin")
        with mock.patch.object(sys, "platform", "linux"), mock.patch.object(
            sys, "argv", ["maturin", "build"]
        ), mock.patch.object(maturin, "_find_maturin_script_in_distribution", return_value=str(fake_posix)), mock.patch(
            "os.execv"
        ) as execv_mock:
            runpy.run_module("maturin.__main__", run_name="__main__")
            execv_mock.assert_called_once_with(fake_posix, [str(fake_posix), "build"])

        stderr = io.StringIO()
        with mock.patch.object(sys, "platform", "linux"), mock.patch.object(
            maturin, "_find_maturin_script_in_distribution", return_value=None
        ), mock.patch("shutil.which", return_value=None), mock.patch(
            "sysconfig.get_scheme_names", return_value=()
        ), mock.patch("sysconfig.get_path", return_value=""), mock.patch.object(sys, "stderr", stderr):
            with self.assertRaises(SystemExit) as ctx:
                runpy.run_module("maturin.__main__", run_name="__main__")
            self.assertEqual(ctx.exception.code, 1)
            self.assertIn("Unable to find `maturin` script", stderr.getvalue())


class TestRunMaturinAndHooks(unittest.TestCase):
    def test_run_maturin_result_file_ipc_and_stdout_fallback(self) -> None:
        # Structured JSON result file wins over noisy stdout and preserves whitespace.
        def fake_run_json(
            cmd: list[str], stdout: int, env: dict[str, str], check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            with open(env["MATURIN_PEP517_RESULT_FILE"], "w", encoding="utf-8") as fp:
                json.dump({"artifact": "  /tmp/my pkg/foo.whl"}, fp)
            return subprocess.CompletedProcess(cmd, 0, stdout=b"noise\nwrong_line\n")

        fake_stdout = FakeBufferStream()
        with mock.patch("subprocess.run", side_effect=fake_run_json), mock.patch.object(sys, "stdout", fake_stdout):
            self.assertEqual(maturin._run_maturin(["maturin"], None), "  /tmp/my pkg/foo.whl")
            self.assertEqual(fake_stdout.buffer.getvalue(), b"noise\nwrong_line\n")

        # Older maturin binary without result.json falls back to last stdout line.
        fake_stdout = FakeBufferStream()
        with mock.patch(
            "subprocess.run",
            return_value=subprocess.CompletedProcess(["maturin"], 0, stdout=b"building...\n/tmp/foo.whl\n"),
        ), mock.patch.object(sys, "stdout", fake_stdout):
            self.assertEqual(maturin._run_maturin(["maturin"], None), "/tmp/foo.whl")

        # Empty artifact in JSON falls back to stdout; empty stdout exits 1 without IndexError.
        def fake_run_empty_json(
            cmd: list[str], stdout: int, env: dict[str, str], check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            with open(env["MATURIN_PEP517_RESULT_FILE"], "w", encoding="utf-8") as fp:
                json.dump({"artifact": ""}, fp)
            return subprocess.CompletedProcess(cmd, 0, stdout=b"")

        fake_stdout = FakeBufferStream()
        fake_stderr = io.StringIO()
        with mock.patch("subprocess.run", side_effect=fake_run_empty_json), mock.patch.object(
            sys, "stdout", fake_stdout
        ), mock.patch.object(sys, "stderr", fake_stderr):
            with self.assertRaises(SystemExit) as ctx:
                maturin._run_maturin(["maturin"], None)
            self.assertEqual(ctx.exception.code, 1)
            self.assertIn("produced no output", fake_stderr.getvalue())

    def test_run_maturin_flushes_stdout_and_preserves_exit_code_on_failure(self) -> None:
        fake_stdout = FakeBufferStream()
        fake_stderr = io.StringIO()
        payload = b"cargo error \xf0\x9f\xa6\x80\n"
        with mock.patch(
            "subprocess.run", return_value=subprocess.CompletedProcess(["maturin"], 42, stdout=payload)
        ), mock.patch.object(sys, "stdout", fake_stdout), mock.patch.object(
            sys, "stderr", fake_stderr
        ), self.assertRaises(SystemExit) as ctx:
            maturin._run_maturin(["maturin"], None)
        self.assertEqual(ctx.exception.code, 42)
        self.assertEqual(fake_stdout.buffer.getvalue(), payload)
        self.assertIn("returned non-zero exit status 42", fake_stderr.getvalue())

    def test_build_wheel_options_env_and_samefile_copy_guard(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            wheel_dir = Path(tmpdir) / "wheel_dir"
            other_dir = Path(tmpdir) / "other_dir"
            wheel_dir.mkdir()
            other_dir.mkdir()
            in_wheel_dir = wheel_dir / "pkg-0.1.0-py3-none-any.whl"
            in_wheel_dir.write_bytes(b"wheel")
            in_other_dir = other_dir / "pkg-0.1.0-py3-none-any.whl"
            in_other_dir.write_bytes(b"wheel-other")

            captured: dict[str, object] = {}

            def capture_run(cmd: list[str], env: dict[str, str] | None) -> str:
                captured["cmd"] = cmd
                captured["env"] = env
                return str(in_wheel_dir)

            # Default invocation injects -i <sys.executable>, --compatibility off, --out <wheel_dir>,
            # strips inherited MATURIN_PEP517_METADATA_DIR, and skips copy2 when samefile.
            with mock.patch.dict(
                os.environ, {"MATURIN_PEP517_METADATA_DIR": "/outer/meta"}, clear=False
            ), mock.patch.object(maturin, "_find_maturin_executable", return_value="/bin/maturin"), mock.patch.object(
                maturin, "_additional_pep517_args", return_value=[]
            ), mock.patch.object(maturin, "_get_sys_executable", return_value=sys.executable), mock.patch.object(
                maturin, "_get_env", return_value=None
            ), mock.patch.object(maturin, "_run_maturin", side_effect=capture_run), mock.patch(
                "shutil.copy2"
            ) as copy_mock:
                name = maturin.build_wheel(str(wheel_dir))
                self.assertEqual(name, in_wheel_dir.name)
                copy_mock.assert_not_called()
                cmd = captured["cmd"]
                assert isinstance(cmd, list)
                self.assertEqual(cmd[:5], ["/bin/maturin", "pep517", "build-wheel", "-i", sys.executable])
                self.assertIn("--compatibility", cmd)
                self.assertEqual(cmd[cmd.index("--compatibility") + 1], "off")
                self.assertIn("--out", cmd)
                self.assertEqual(cmd[cmd.index("--out") + 1], str(wheel_dir))
                env = captured["env"]
                assert isinstance(env, dict)
                self.assertNotIn("MATURIN_PEP517_METADATA_DIR", env)
                self.assertEqual(os.environ["MATURIN_PEP517_METADATA_DIR"], "/outer/meta")

            # Explicit interpreter, compatibility, out, metadata_directory, and copy from external out dir.
            def capture_other(cmd: list[str], env: dict[str, str] | None) -> str:
                captured["cmd"] = cmd
                captured["env"] = env
                return str(in_other_dir)

            with mock.patch.object(maturin, "_find_maturin_executable", return_value="/bin/maturin"), mock.patch.object(
                maturin, "_additional_pep517_args", return_value=[]
            ), mock.patch.object(maturin, "_get_env", return_value=None), mock.patch.object(
                maturin, "_run_maturin", side_effect=capture_other
            ), mock.patch("shutil.copy2") as copy_mock:
                name = maturin.build_wheel(
                    str(wheel_dir),
                    config_settings={
                        "build-args": f'--interpreter /custom/py --compatibility manylinux2014 --out "{other_dir}"'
                    },
                    metadata_directory="/tmp/pregen.dist-info",
                )
                self.assertEqual(name, in_other_dir.name)
                copy_mock.assert_called_once_with(str(in_other_dir), str(in_wheel_dir))
                cmd = captured["cmd"]
                assert isinstance(cmd, list)
                self.assertNotIn("-i", cmd)
                self.assertEqual(cmd.count("--interpreter"), 1)
                self.assertEqual(cmd.count("--compatibility"), 1)
                self.assertEqual(cmd.count("--out"), 1)
                env = captured["env"]
                assert isinstance(env, dict)
                self.assertEqual(env["MATURIN_PEP517_METADATA_DIR"], "/tmp/pregen.dist-info")

            # Flags after `--` do not suppress auto-injected defaults.
            with mock.patch.object(maturin, "_find_maturin_executable", return_value="/bin/maturin"), mock.patch.object(
                maturin, "_additional_pep517_args", return_value=[]
            ), mock.patch.object(maturin, "_get_sys_executable", return_value="/venv/python"), mock.patch.object(
                maturin, "_get_env", return_value=None
            ), mock.patch.object(maturin, "_run_maturin", side_effect=capture_run):
                maturin.build_wheel(
                    str(wheel_dir),
                    config_settings={"build-args": "-- --compatibility off --out /ignored"},
                )
                cmd = captured["cmd"]
                assert isinstance(cmd, list)
                sep = cmd.index("--")
                self.assertIn("--compatibility", cmd[:sep])
                self.assertIn("--out", cmd[:sep])

    def test_build_sdist_drops_wheel_args_and_forwards_manifest_path(self) -> None:
        captured: list[list[str]] = []
        with mock.patch.object(maturin, "_find_maturin_executable", return_value="/bin/maturin"), mock.patch.object(
            maturin, "_get_env", return_value=None
        ), mock.patch.object(maturin, "_run_maturin", side_effect=lambda cmd, env: captured.append(cmd) or "a.tar.gz"):
            maturin.build_sdist(
                "/tmp/sdist",
                config_settings={"build-args": "--release --strip --features foo --compatibility manylinux2014"},
            )
            maturin.build_sdist(
                "/tmp/sdist",
                config_settings={"build-args": "--release -m rust/Cargo.toml -- -m ignored"},
            )

        self.assertEqual(
            captured[0],
            ["/bin/maturin", "pep517", "write-sdist", "--sdist-directory", "/tmp/sdist"],
        )
        self.assertEqual(
            captured[1],
            [
                "/bin/maturin",
                "pep517",
                "write-sdist",
                "--sdist-directory",
                "/tmp/sdist",
                "--manifest-path",
                "rust/Cargo.toml",
            ],
        )

    def test_prepare_metadata_cargo_path_env_reuse_and_interpreter_ordering(self) -> None:
        env = {"PATH": "/tmp/puccinialin/bin"}
        with mock.patch.object(maturin, "_get_env", return_value=env) as get_env_mock, mock.patch(
            "shutil.which", return_value="/tmp/puccinialin/bin/cargo.exe"
        ) as which_mock, mock.patch(
            "subprocess.check_output", return_value=b"cargo 1.85.0\n"
        ) as check_out_mock, mock.patch.object(
            maturin, "_find_maturin_executable", return_value="/bin/maturin"
        ), mock.patch.object(maturin, "_additional_pep517_args", return_value=[]), mock.patch.object(
            maturin, "_get_sys_executable", return_value=sys.executable
        ), mock.patch.object(maturin, "_run_maturin", return_value="pkg-0.1.0.dist-info") as run_mock:
            res = maturin.prepare_metadata_for_build_wheel(
                "/tmp/meta", config_settings={"build-args": "-- -C target-cpu=native"}
            )
            self.assertEqual(res, "pkg-0.1.0.dist-info")
            which_mock.assert_called_once_with("cargo", path="/tmp/puccinialin/bin")
            check_out_mock.assert_called_once_with(["/tmp/puccinialin/bin/cargo.exe", "--version"], env=env)
            self.assertEqual(get_env_mock.call_count, 1)
            cmd, passed_env = run_mock.call_args.args
            self.assertIs(passed_env, env)
            self.assertLess(cmd.index("--interpreter"), cmd.index("--"))
            self.assertEqual(cmd[cmd.index("--interpreter") + 1], sys.executable)

        # Does not duplicate --interpreter when user already passed -i.
        with mock.patch.object(maturin, "_get_env", return_value=env), mock.patch(
            "shutil.which", return_value="/bin/cargo"
        ), mock.patch("subprocess.check_output", return_value=b"cargo 1.85.0\n"), mock.patch.object(
            maturin, "_find_maturin_executable", return_value="/bin/maturin"
        ), mock.patch.object(maturin, "_additional_pep517_args", return_value=[]), mock.patch.object(
            maturin, "_run_maturin", return_value="pkg-0.1.0.dist-info"
        ) as run_mock:
            maturin.prepare_metadata_for_build_wheel("/tmp/meta", config_settings={"build-args": "-i /custom/py"})
            cmd = run_mock.call_args.args[0]
            self.assertNotIn("--interpreter", cmd)
            self.assertIn("-i", cmd)

        # Missing cargo prints helpful message to stderr and exits 1.
        stderr = io.StringIO()
        with mock.patch.object(maturin, "_get_env", return_value=None), mock.patch(
            "shutil.which", return_value=None
        ), mock.patch.object(sys, "stderr", stderr):
            with self.assertRaises(SystemExit) as ctx:
                maturin.prepare_metadata_for_build_wheel("/tmp/meta")
            self.assertEqual(ctx.exception.code, 1)
            self.assertIn("Cargo, the Rust package manager, is not installed", stderr.getvalue())

    def test_get_requires_for_build_wheel_cffi_pypy_and_puccinialin(self) -> None:
        with mock.patch.object(maturin, "get_config", return_value={"bindings": "cffi"}), mock.patch(
            "shutil.which", return_value="/usr/bin/cargo"
        ):
            with mock.patch("platform.python_implementation", return_value="CPython"):
                self.assertEqual(maturin.get_requires_for_build_wheel(), ["cffi"])
            with mock.patch("platform.python_implementation", return_value="PyPy"):
                self.assertEqual(maturin.get_requires_for_build_wheel(), [])

        with mock.patch.object(maturin, "get_config", return_value={}), mock.patch(
            "shutil.which", return_value=None
        ), mock.patch.dict(os.environ, {"MATURIN_NO_INSTALL_RUST": "0"}, clear=False):
            self.assertEqual(maturin.get_requires_for_build_wheel(), ["puccinialin"])
            self.assertEqual(maturin.get_requires_for_build_sdist(), ["puccinialin"])

        with mock.patch.object(maturin, "get_config", return_value={}), mock.patch(
            "shutil.which", return_value=None
        ), mock.patch.dict(os.environ, {"MATURIN_NO_INSTALL_RUST": "1"}, clear=False):
            self.assertEqual(maturin.get_requires_for_build_wheel(), [])
            self.assertEqual(maturin.get_requires_for_build_sdist(), [])

    def test_get_env_caches_puccinialin_and_reflects_live_environ(self) -> None:
        fake_puccinialin = types.ModuleType("puccinialin")
        setup_rust = mock.Mock(return_value={"CARGO_HOME": "/tmp/fake-cargo"})
        fake_puccinialin.setup_rust = setup_rust  # type: ignore[attr-defined]

        orig_cache = maturin._RUST_EXTRA_ENV
        try:
            maturin._RUST_EXTRA_ENV = None
            with mock.patch.dict(sys.modules, {"puccinialin": fake_puccinialin}), mock.patch.dict(
                os.environ, {"MATURIN_NO_INSTALL_RUST": "0"}, clear=False
            ), mock.patch("shutil.which", return_value=None):
                env1 = maturin._get_env()
                assert env1 is not None
                self.assertEqual(env1["CARGO_HOME"], "/tmp/fake-cargo")
                os.environ["MATURIN_LIVE_ENV_CHECK"] = "updated"
                env2 = maturin._get_env()
                assert env2 is not None
                self.assertEqual(env2["CARGO_HOME"], "/tmp/fake-cargo")
                self.assertEqual(env2["MATURIN_LIVE_ENV_CHECK"], "updated")
                self.assertEqual(setup_rust.call_count, 1)
        finally:
            maturin._RUST_EXTRA_ENV = orig_cache
            os.environ.pop("MATURIN_LIVE_ENV_CHECK", None)

    def test_import_maturin_succeeds_without_tomllib_or_tomli(self) -> None:
        code = (
            "import sys; sys.modules['tomllib'] = None; sys.modules['tomli'] = None; "
            "import maturin; assert hasattr(maturin, 'build_wheel')"
        )
        env = dict(os.environ)
        repo_root = str(Path(__file__).resolve().parent.parent)
        env["PYTHONPATH"] = repo_root + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
        res = subprocess.run([sys.executable, "-c", code], env=env, capture_output=True, text=True, check=False)
        self.assertEqual(res.returncode, 0, res.stderr)


class TestBootstrapModule(unittest.TestCase):
    def _load_bootstrap_with_stub_setuptools(self) -> types.ModuleType:
        fake_setuptools = types.ModuleType("setuptools")
        fake_build_meta = types.ModuleType("setuptools.build_meta")

        def must_not_call(*_args: object, **_kwargs: object) -> list[str]:
            raise AssertionError("bootstrap hooks must not invoke setuptools.build_meta")

        fake_build_meta.get_requires_for_build_wheel = must_not_call  # type: ignore[attr-defined]
        fake_build_meta.get_requires_for_build_sdist = must_not_call  # type: ignore[attr-defined]
        fake_build_meta.get_requires_for_build_editable = must_not_call  # type: ignore[attr-defined]
        fake_setuptools.build_meta = fake_build_meta  # type: ignore[attr-defined]

        with mock.patch.dict(
            sys.modules,
            {
                "setuptools": fake_setuptools,
                "setuptools.build_meta": fake_build_meta,
            },
        ):
            sys.modules.pop("maturin.bootstrap", None)
            return importlib.import_module("maturin.bootstrap")

    def test_bootstrap_hooks_signature_env_and_no_setuptools_call(self) -> None:
        bootstrap = self._load_bootstrap_with_stub_setuptools()
        self.assertIs(bootstrap.get_requires_for_build_editable, bootstrap.get_requires_for_build_wheel)
        for fn in (
            bootstrap.get_requires_for_build_wheel,
            bootstrap.get_requires_for_build_editable,
            bootstrap.get_requires_for_build_sdist,
        ):
            self.assertIn("config_settings", inspect.signature(fn).parameters)

        with mock.patch("shutil.which", return_value=None), mock.patch.dict(
            os.environ, {"MATURIN_NO_INSTALL_RUST": "0"}, clear=False
        ):
            self.assertEqual(bootstrap.get_requires_for_build_wheel(config_settings=None), ["puccinialin>=0.1,<0.2"])
            self.assertEqual(
                bootstrap.get_requires_for_build_editable(config_settings={"k": "v"}),
                ["puccinialin>=0.1,<0.2"],
            )
            self.assertEqual(bootstrap.get_requires_for_build_sdist(config_settings=None), ["puccinialin>=0.1,<0.2"])

        with mock.patch("shutil.which", return_value="/usr/bin/cargo"):
            self.assertEqual(bootstrap.get_requires_for_build_wheel(config_settings=None), [])
            self.assertEqual(bootstrap.get_requires_for_build_sdist(config_settings=None), [])

        with mock.patch("shutil.which", return_value=None), mock.patch.dict(
            os.environ, {"MATURIN_NO_INSTALL_RUST": "1"}, clear=False
        ):
            self.assertEqual(bootstrap.get_requires_for_build_wheel(config_settings=None), [])
            self.assertEqual(bootstrap.get_requires_for_build_sdist(config_settings=None), [])


if __name__ == "__main__":
    unittest.main()
