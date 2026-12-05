import importlib
import os
import sys
from pathlib import Path

project_root = Path(__file__).resolve().parent
sys.path = [path for path in sys.path if path and Path(path).resolve() != project_root]

profdata_dir = Path(os.environ["LLVM_PROFILE_FILE"]).parent
profraws = list(profdata_dir.glob("*.profraw"))
assert not profraws, f"Unexpected build-time .profraw files before training: {profraws}"

attrs = importlib.import_module("attrs")
pyo3_mixed = importlib.import_module("pyo3_mixed")


assert attrs is not None
assert pyo3_mixed.get_42() == 42
pyo3_mixed.print_cli_args()
