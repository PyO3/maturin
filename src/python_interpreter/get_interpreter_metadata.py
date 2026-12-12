import json
import platform
import struct
import sys
import sysconfig

if platform.python_implementation() == "PyPy":
    # Workaround for PyPy 3.6 on windows:
    #  - sysconfig.get_config_var("EXT_SUFFIX") differs to importlib until
    #    Python 3.8
    #  - PyPy does not load the plain ".pyd" suffix because it expects that's
    #    for a CPython extension module
    #
    # This workaround can probably be removed once PyPy for Python 3.8 is the
    # main PyPy version.
    import importlib.machinery

    ext_suffix = importlib.machinery.EXTENSION_SUFFIXES[0]
else:
    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX")

metadata = {
    # sys.implementation.name can differ from platform.python_implementation(), for example
    # Pyston has sys.implementation.name == "pyston" while platform.python_implementation() == cpython
    "implementation_name": sys.implementation.name,
    "executable": sys.executable or None,
    "major": sys.version_info.major,
    "minor": sys.version_info.minor,
    "releaselevel": sys.version_info.releaselevel,
    "abiflags": sysconfig.get_config_var("ABIFLAGS"),
    "interpreter": platform.python_implementation().lower(),
    "ext_suffix": ext_suffix,
    "soabi": sysconfig.get_config_var("SOABI") or None,
    "soabi_platform": sysconfig.get_config_var("SOABI_PLATFORM") or None,
    "platform": sysconfig.get_platform(),
    # Directory containing libpython, used when the target requires linking it (e.g. iOS, Android, AIX, Cygwin)
    "libdir": sysconfig.get_config_var("LIBDIR") or None,
    # This one isn't technically necessary, but still very useful for sanity checks
    "system": platform.system().lower(),
    # Used during native discovery to reject mismatched 32-bit/64-bit interpreters
    "pointer_width": struct.calcsize("P") * 8,
    "gil_disabled": sysconfig.get_config_var("Py_GIL_DISABLED") == 1,
    "debug": sysconfig.get_config_var("Py_DEBUG") == 1,
}

print(json.dumps(metadata))
