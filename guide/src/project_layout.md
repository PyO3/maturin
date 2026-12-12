# Project Layout

Maturin expects a particular project layout depending on the contents of the
package.

## Declare a minimum supported Rust version

For packages intended for distribution, declare the minimum supported Rust
version (MSRV) with `package.rust-version` in `Cargo.toml`:

```toml
[package]
name = "my-project"
version = "0.1.0"
edition = "2021"
rust-version = "1.74"
```

Set `rust-version` to the oldest Rust toolchain your project supports. Cargo
uses this value both to give users a clear error on unsupported toolchains and
to choose a compatible `Cargo.lock` format. This matters for source
distributions: Cargo 1.83 and later default to lockfile format v4, which Rust
versions before 1.78 cannot read.

See Cargo's [`rust-version` documentation](https://doc.rust-lang.org/cargo/reference/rust-version.html)
for details.

## Pure Rust project

For a pure Rust project, the structure is as expected and what you get from `cargo new`:

```
my-rust-project/
├── Cargo.toml
├── pyproject.toml  # required for maturin configuration
└── src
    ├── lib.rs  # default for library crates
    └── main.rs  # default for binary crates
```

Maturin will add a necessary `__init__.py` to the package when building the
wheel. For convenience, this file includes the following:

```python
from .my_project import *

__doc__ = my_project.__doc__
if hasattr(my_project, "__all__"):
    __all__ = my_project.__all__
```

such that the module functions may be called directly with:

```python
import my_project

my_project.foo()
```

rather than:

```python
from my_project import my_project
```

> **Note**: there is currently no way to tell maturin to include extra data (e.g.
`package_data` in setuptools) for a pure Rust project. Instead, consider using
the layout described below for the mixed Rust/Python project.

## Mixed Rust/Python project

To create a mixed Rust/Python project, add a directory with your package name
(i.e. matching `lib.name` in your `Cargo.toml`) to contain the Python source:

```
my-rust-and-python-project
├── Cargo.toml
├── my_project  # <<< add this directory and put Python code in here
│   ├── __init__.py
│   └── bar.py
├── pyproject.toml
├── README.md
└── src
    └── lib.rs
```

Note that in a mixed Rust/Python project, maturin _does not_ modify the
existing `__init__.py` in the root package, so now to import the rust module in
Python you must use:

```python
from my_project import my_project
```

You can modify `__init__.py` yourself (see above) if you would like to import
Rust functions from a higher-level namespace.

You can specify a different python source directory in `pyproject.toml` by setting `tool.maturin.python-source`, for example

**pyproject.toml**

```toml
[tool.maturin]
python-source = "python"
```

then the project structure would look like this:

```
my-rust-and-python-project
├── Cargo.toml
├── python
│   └── my_project
│       ├── __init__.py
│       └── bar.py
├── pyproject.toml
├── README.md
└── src
    └── lib.rs
```

> **Note**
>
> This structure is recommended to avoid [a common `ImportError` pitfall](https://github.com/PyO3/maturin/issues/490)


### Alternate Python source directory (src layout)

Having a directory with `package_name` in the root of the project can
occasionally cause confusion as Python allows importing local packages and
modules. A popular way to avoid this is with the `src`-layout, where the Python
package is nested within a `src` directory. Unfortunately this interferes with
the structure of a typical Rust project. Fortunately, Python is not particular
about the name of the parent source directory.

maturin will detect the following src layout automatically:

```
my-rust-and-python-project
├── src  # put python code in src folder
│   └── my_project
│       ├── __init__.py
│       └── bar.py
├── pyproject.toml
├── README.md
└── rust # put rust code in rust folder
    |── Cargo.toml
    └── src
        └── lib.rs
```
#### Import Rust as a top-level module

The extension does not have to live inside a Python package. To place a compiled extension directly at the root of the wheel (without a generated `<ext>/__init__.py` wrapper package), set `extension-layout = "top-level"` with a single-segment `module-name`:

```toml
[tool.maturin]
module-name = "_my_project"
extension-layout = "top-level"
```

This works both for pure-Rust projects (producing a bare `_my_project.<so>` at the wheel root) and alongside Python packages via `python-packages` (with or without `python-source`):

```toml
[tool.maturin]
python-source = "src"
python-packages = ["my_project"]
module-name = "_my_project"
extension-layout = "top-level" # optional when both python-source and python-packages are set
```

```text
my_project/__init__.py
_my_project.cpython-312-x86_64-linux-gnu.so
_my_project.pyi  # optional hand-written or generated stub
```

> **Note**
>
> Type stubs for a top-level single-file module (`<ext>.pyi`) are outside PEP 561. Pyright uses them, but mypy ignores them for installed packages. If you need mypy support for your extension's type stubs, keep the extension inside a package (either `"in-package"` or `"wrapped"`).

You can also set `extension-layout` to `"wrapped"` or `"in-package"` to enforce a layout explicitly instead of relying on `"auto"` inference (see [`extension-layout`](./config.md#extension-layout)).

#### Import Rust as a submodule of your project

If the Python module created by Rust has the same name as the Python package in a mixed Rust/Python project, IDEs might get confused.
You might also want to discourage end users from using the Rust functions directly by giving it a different name, say '\_my_project'.
This can be done by adding `module-name = <package name>.<rust pymodule name>` to the `[tool.maturin]` in your `pyproject.toml`. For example:

```toml
[tool.maturin]
module-name = "my_project._my_project"
```

Update the module name in `lib.rs` to match the expected module name:

```diff
#[pymodule]
- fn my_project(...)
+ fn _my_project(...)
```

If you are using the `pyo3` bindings, you can alternatively add `#[pyo3(name = ...)]` to the `#[pymodule]` declaration:

```diff
#[pymodule]
+ #[pyo3(name = "_my_project")]
fn my_project(...)
```

You can then import your Rust module inside your Python source as follows:

```python
from my_project import _my_project
```

IDEs can then recognize the `_my_project` module as separate from your main Python source module. This allows for code completion of the types inside your Rust Python module for certain IDEs.


## Adding Python type information

To distribute typing information, you need to add:

* an empty marker file called `py.typed` in the root of the Python package
* inline types in Python files and/or `.pyi` "stub" files

In a pure Rust project, add type stubs in a `<module_name>.pyi` file in the
project root. Maturin will automatically include this file along with the
required `py.typed` file for you.

```
my-rust-project/
├── Cargo.toml
├── my_project.pyi  # <<< add type stubs for Rust functions in the my_project module here
├── pyproject.toml
└── src
    └── lib.rs
```

In a mixed Rust/Python project, additional files in the Python source dir (but
not in `.gitignore`) will be automatically included in the build outputs
(source distribution and/or wheel). Type information can be therefore added to
the root Python package directory as you might do in a pure Python package.
This requires you to add the `py.typed` marker file yourself.

```
my-project
├── Cargo.toml
├── python
│   └── my_project
│       ├── __init__.py
│       ├── py.typed  # <<< add this empty file
│       ├── my_project.pyi  # <<< add type stubs for Rust functions in the my_project module here
│       ├── bar.pyi  # <<< add type stubs for bar.py here OR type bar.py inline
│       └── bar.py
├── pyproject.toml
├── README.md
└── src
    └── lib.rs
```

### Regenerating type stubs

`maturin generate-stubs --out python` adds `# Generated by maturin. Do not edit.`
as the first line of each `.pyi` file it writes. When a stub becomes obsolete,
maturin deletes it only if it still has this header. Removing the header prevents
automatic deletion, but **does not prevent overwriting** if the same path is
generated again.

Older versions wrote stubs without the header. Regenerating them at the same
paths adds the header automatically. If you switch between `_native.pyi` and
`_native/__init__.pyi`, maturin warns about an unmarked stub left over from the
other layout. Check it and remove it manually if it is obsolete.

## Data

You can add wheel data by creating a `<module_name>.data` folder or setting its location as `data` in pyproject.toml under `[tool.maturin]` or in Cargo.toml under `[project.metadata.maturin]`.

The data folder may have the following subfolder:

 * `data`: The contents of this folder will simply be unpacked into the virtualenv
 * `scripts`: Treated similar to entry points, files in there are installed as standalone executable
 * `headers`: For `.h` C header files
 * `purelib`: This also exists, but seems to be barely used
 * `platlib`: This also exists, but seems to be barely used

If you add a symlink in the data directory, we'll include the actual file so you have more flexibility.
