use crate::bridge::StableAbiKind;
use crate::build_options::TargetTriple;
use crate::cross_compile::is_cross_compiling;
use crate::python_interpreter::InterpreterKind;
use crate::python_interpreter::InterpreterKind::{CPython, GraalPy, PyPy};
use crate::python_interpreter::python_command;
use crate::{PlatformTag, PythonInterpreter};
use anyhow::{Result, anyhow, bail, format_err};
use platform_info::*;
use rustc_version::VersionMeta;
use serde::Deserialize;
use std::env;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::str::FromStr;
use target_lexicon::{Architecture, Environment, Triple};
use tracing::error;

mod legacy_py;
mod platform_tag;
mod pypi_tags;
mod wheel_tag;

pub use platform_tag::get_platform_tag;
pub(crate) use platform_tag::rustc_macosx_target_version;
pub use pypi_tags::{is_arch_supported_by_pypi, validate_wheel_filename_for_pypi};
pub use wheel_tag::WheelTag;

pub(crate) const RUST_1_64_0: semver::Version = semver::Version::new(1, 64, 0);
pub(crate) const RUST_1_93_0: semver::Version = semver::Version::new(1, 93, 0);

/// All supported operating system
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Windows,
    Macos,
    Ios,
    FreeBsd,
    NetBsd,
    OpenBsd,
    Dragonfly,
    Solaris,
    Illumos,
    Haiku,
    Emscripten,
    Wasi,
    Aix,
    Hurd,
    Cygwin,
    Android,
}

impl fmt::Display for Os {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Os::Linux => write!(f, "Linux"),
            Os::Windows => write!(f, "Windows"),
            Os::Macos => write!(f, "macOS"),
            Os::Ios => write!(f, "iOS"),
            Os::FreeBsd => write!(f, "FreeBSD"),
            Os::NetBsd => write!(f, "NetBSD"),
            Os::OpenBsd => write!(f, "OpenBSD"),
            Os::Dragonfly => write!(f, "DragonFly"),
            Os::Solaris => write!(f, "Solaris"),
            Os::Illumos => write!(f, "Illumos"),
            Os::Haiku => write!(f, "Haiku"),
            Os::Emscripten => write!(f, "Emscripten"),
            Os::Wasi => write!(f, "Wasi"),
            Os::Aix => write!(f, "AIX"),
            Os::Hurd => write!(f, "Hurd"),
            Os::Cygwin => write!(f, "Cygwin"),
            Os::Android => write!(f, "Android"),
        }
    }
}

/// All supported CPU architectures
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    Aarch64,
    Armv5teL,
    Armv6L,
    Armv7L,
    #[serde(alias = "ppc")]
    Powerpc,
    #[serde(alias = "ppc64le")]
    Powerpc64Le,
    #[serde(alias = "ppc64")]
    Powerpc64,
    #[serde(alias = "i686")]
    X86,
    X86_64,
    S390X,
    Wasm32,
    Riscv32,
    Riscv64,
    Mips64el,
    Mips64,
    Mipsel,
    Mips,
    Sparc64,
    Sparcv9,
    LoongArch64,
}

impl Arch {
    pub fn as_str(&self) -> &str {
        match *self {
            Arch::Aarch64 => "aarch64",
            Arch::Armv5teL => "armv5tel",
            Arch::Armv6L => "armv6l",
            Arch::Armv7L => "armv7l",
            Arch::Powerpc => "ppc",
            Arch::Powerpc64Le => "ppc64le",
            Arch::Powerpc64 => "ppc64",
            Arch::X86 => "i686",
            Arch::X86_64 => "x86_64",
            Arch::S390X => "s390x",
            Arch::Wasm32 => "wasm32",
            Arch::Riscv32 => "riscv32",
            Arch::Riscv64 => "riscv64",
            Arch::Mips64el => "mips64el",
            Arch::Mips64 => "mips64",
            Arch::Mipsel => "mipsel",
            Arch::Mips => "mips",
            Arch::Sparc64 => "sparc64",
            Arch::Sparcv9 => "sparcv9",
            Arch::LoongArch64 => "loongarch64",
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Arch {
    /// Represents the hardware platform.
    ///
    /// This is the same as the native platform's `uname -m` output.
    pub fn machine(&self) -> &'static str {
        // See https://www.freebsd.org/cgi/man.cgi?query=arch&sektion=7&format=html
        // MACHINE_ARCH	vs MACHINE_CPUARCH vs MACHINE section
        match self {
            Arch::Aarch64 => "arm64",
            Arch::Armv5teL | Arch::Armv6L | Arch::Armv7L => "arm",
            Arch::Powerpc | Arch::Powerpc64Le | Arch::Powerpc64 => "powerpc",
            Arch::X86 => "i386",
            Arch::X86_64 => "amd64",
            Arch::Riscv32 | Arch::Riscv64 => "riscv",
            Arch::Mips64el | Arch::Mips64 | Arch::Mipsel | Arch::Mips => "mips",
            // sparc64 is unsupported since FreeBSD 13.0
            Arch::Sparc64 => "sparc64",
            Arch::Sparcv9 => "sparcv9",
            Arch::Wasm32 => "wasm32",
            Arch::S390X => "s390x",
            Arch::LoongArch64 => "loongarch64",
        }
    }
}

// Returns the set of supported architectures for each operating system
fn get_supported_architectures(os: &Os) -> &'static [Arch] {
    match os {
        Os::Android => &[
            Arch::Aarch64,
            Arch::Armv5teL,
            Arch::Armv6L,
            Arch::Armv7L,
            Arch::X86,
            Arch::X86_64,
        ],
        Os::Linux => &[
            Arch::Aarch64,
            Arch::Armv5teL,
            Arch::Armv6L,
            Arch::Armv7L,
            Arch::Powerpc,
            Arch::Powerpc64,
            Arch::Powerpc64Le,
            Arch::S390X,
            Arch::X86,
            Arch::X86_64,
            Arch::Riscv32,
            Arch::Riscv64,
            Arch::Mips64el,
            Arch::Mips64,
            Arch::Mipsel,
            Arch::Mips,
            Arch::Sparc64,
            Arch::LoongArch64,
        ],
        Os::Windows => &[Arch::X86, Arch::X86_64, Arch::Aarch64],
        Os::Macos => &[Arch::Aarch64, Arch::X86_64],
        Os::Ios => &[Arch::Aarch64, Arch::X86_64],
        Os::FreeBsd | Os::NetBsd => &[
            Arch::Aarch64,
            Arch::Armv6L,
            Arch::Armv7L,
            Arch::Powerpc,
            Arch::Powerpc64,
            Arch::Powerpc64Le,
            Arch::X86,
            Arch::X86_64,
            Arch::Riscv32,
            Arch::Riscv64,
            Arch::Mips64el,
            Arch::Mipsel,
            Arch::Sparc64,
        ],
        Os::OpenBsd => &[
            Arch::X86,
            Arch::X86_64,
            Arch::Aarch64,
            Arch::Armv7L,
            Arch::Powerpc,
            Arch::Powerpc64,
            Arch::Powerpc64Le,
            Arch::Riscv32,
            Arch::Riscv64,
            Arch::Sparc64,
        ],
        Os::Dragonfly => &[Arch::X86_64],
        Os::Illumos => &[Arch::X86_64],
        Os::Haiku => &[Arch::X86_64],
        Os::Solaris => &[Arch::X86_64, Arch::Sparc64, Arch::Sparcv9],
        Os::Emscripten | Os::Wasi => &[Arch::Wasm32],
        Os::Aix => &[Arch::Powerpc64],
        Os::Hurd => &[Arch::X86, Arch::X86_64],
        Os::Cygwin => &[Arch::X86, Arch::X86_64],
    }
}

/// The part of the current platform that is relevant when building wheels and is supported
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Target {
    os: Os,
    arch: Arch,
    env: Environment,
    triple: String,
    cross_compiling: bool,
    /// rustc version information
    pub(crate) rustc_version: VersionMeta,
    /// Is user specified `--target`
    pub(crate) user_specified: bool,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.triple)
    }
}

impl Target {
    /// Uses the given target triple or tries the guess the current target by using the one used
    /// for compilation
    ///
    /// Fails if the target triple isn't supported
    pub fn from_target_triple(target_triple: Option<&TargetTriple>) -> Result<Self> {
        let rustc_version = rustc_version_meta()?;

        let triple = match &target_triple {
            None => rustc_version.host.to_string(),
            Some(TargetTriple::Universal2) => "aarch64-apple-darwin".to_string(),
            Some(TargetTriple::Regular(target_triple)) => target_triple.clone(),
        };

        Self::from_triple(rustc_version, &triple, target_triple.is_some())
    }

    /// Convert a Rust target triple to a [`Target`].
    pub fn from_resolved_target_triple(target_triple: &str) -> Result<Self> {
        let rustc_version = rustc_version_meta()?;

        Self::from_triple(rustc_version, target_triple, true)
    }

    fn from_triple(
        rustc_version: VersionMeta,
        target_triple: &str,
        user_specified: bool,
    ) -> Result<Self> {
        use target_lexicon::{
            ArmArchitecture, Mips32Architecture, Mips64Architecture, OperatingSystem,
        };
        let platform = Triple::from_str(target_triple)
            .map_err(|_| format_err!("Unknown target triple {}", target_triple))?;

        let os = match platform.operating_system {
            OperatingSystem::Linux => match platform.environment {
                Environment::Android | Environment::Androideabi => Os::Android,
                _ => Os::Linux,
            },
            OperatingSystem::Windows => Os::Windows,
            OperatingSystem::MacOSX(_) | OperatingSystem::Darwin(_) => Os::Macos,
            OperatingSystem::IOS(_) => Os::Ios,
            OperatingSystem::Netbsd => Os::NetBsd,
            OperatingSystem::Freebsd => Os::FreeBsd,
            OperatingSystem::Openbsd => Os::OpenBsd,
            OperatingSystem::Dragonfly => Os::Dragonfly,
            OperatingSystem::Solaris => Os::Solaris,
            OperatingSystem::Illumos => Os::Illumos,
            OperatingSystem::Haiku => Os::Haiku,
            OperatingSystem::Emscripten => Os::Emscripten,
            OperatingSystem::Wasi | OperatingSystem::WasiP1 | OperatingSystem::WasiP2 => Os::Wasi,
            OperatingSystem::Aix => Os::Aix,
            OperatingSystem::Hurd => Os::Hurd,
            OperatingSystem::Cygwin => Os::Cygwin,
            unsupported => bail!("The operating system {:?} is not supported", unsupported),
        };

        let arch = match platform.architecture {
            Architecture::X86_64 | Architecture::X86_64h => Arch::X86_64,
            Architecture::X86_32(_) => Arch::X86,
            Architecture::Arm(arm_arch) => match arm_arch {
                ArmArchitecture::Armv5te => Arch::Armv5teL,
                ArmArchitecture::Arm | ArmArchitecture::Armv6 => Arch::Armv6L,
                ArmArchitecture::Armv7 => Arch::Armv7L,
                _ => bail!("The architecture {} is not supported", arm_arch),
            },
            Architecture::Aarch64(_) => Arch::Aarch64,
            Architecture::Powerpc => Arch::Powerpc,
            Architecture::Powerpc64 => Arch::Powerpc64,
            Architecture::Powerpc64le => Arch::Powerpc64Le,
            Architecture::S390x => Arch::S390X,
            Architecture::Wasm32 => Arch::Wasm32,
            Architecture::Riscv32(_) => Arch::Riscv32,
            Architecture::Riscv64(_) => Arch::Riscv64,
            Architecture::Mips64(mips64_arch) => match mips64_arch {
                Mips64Architecture::Mips64el => Arch::Mips64el,
                Mips64Architecture::Mips64 => Arch::Mips64,
                _ => bail!("The architecture {} is not supported", mips64_arch),
            },
            Architecture::Mips32(mips32_arch) => match mips32_arch {
                Mips32Architecture::Mipsel => Arch::Mipsel,
                Mips32Architecture::Mips => Arch::Mips,
                _ => bail!("The architecture {} is not supported", mips32_arch),
            },
            Architecture::Sparc64 => Arch::Sparc64,
            Architecture::Sparcv9 => Arch::Sparcv9,
            Architecture::LoongArch64 => Arch::LoongArch64,
            unsupported => bail!("The architecture {} is not supported", unsupported),
        };

        if !get_supported_architectures(&os).contains(&arch) {
            bail!("{} is not supported on {}", arch, os);
        }

        let mut target = Target {
            os,
            arch,
            env: platform.environment,
            triple: target_triple.to_string(),
            rustc_version,
            user_specified,
            cross_compiling: false,
        };
        target.cross_compiling = is_cross_compiling(&target)?;
        Ok(target)
    }

    /// Returns the platform architecture
    pub fn get_platform_arch(&self) -> Result<String> {
        if self.cross_compiling || self.target_triple() != self.host_triple() {
            return Ok(self.arch.to_string());
        }
        let machine = PlatformInfo::new().map(|info| info.machine().to_string_lossy().into_owned());
        let arch = match machine {
            Ok(machine) => {
                let linux32 = (machine == "x86_64" && self.arch != Arch::X86_64)
                    || (machine == "aarch64" && self.arch != Arch::Aarch64);
                if linux32 {
                    // When running in Docker sometimes uname returns 64-bit architecture while the container is actually 32-bit,
                    // In this case we trust the architecture of rustc target
                    self.arch.to_string()
                } else {
                    machine
                }
            }
            Err(err) => {
                error!("Failed to get machine architecture: {}", err);
                self.arch.to_string()
            }
        };
        Ok(arch)
    }

    /// Returns the platform release
    pub fn get_platform_release(&self) -> Result<String> {
        let os = self.os.to_string();
        let os_version = env::var(format!("MATURIN_{}_VERSION", os.to_ascii_uppercase()));
        let release = match os_version {
            Ok(os_ver) => os_ver,
            Err(_) => {
                let info = PlatformInfo::new()
                    .map_err(|e| anyhow!("Failed to fetch platform information: {e}"))?;
                info.release().to_string_lossy().into_owned()
            }
        };
        let release = release.replace(['.', '-'], "_");
        Ok(release)
    }

    /// Returns the name python uses in `platform.machine()` for this architecture.
    pub fn get_python_arch(&self) -> &str {
        match self.arch {
            Arch::Aarch64 => "aarch64",
            Arch::Armv5teL => "armv5tel",
            Arch::Armv6L => "armv6l",
            Arch::Armv7L => "armv7l",
            Arch::Powerpc => "ppc",
            Arch::Powerpc64Le => "powerpc64le",
            Arch::Powerpc64 => "powerpc64",
            Arch::X86 => "i386",
            Arch::X86_64 => "x86_64",
            Arch::S390X => "s390x",
            Arch::Wasm32 => "wasm32",
            Arch::Riscv32 => "riscv32",
            Arch::Riscv64 => "riscv64",
            // It's kinda surprising that Python doesn't include the `el` suffix
            Arch::Mips64el | Arch::Mips64 => "mips64",
            Arch::Mipsel | Arch::Mips => "mips",
            Arch::Sparc64 => "sparc64",
            Arch::Sparcv9 => "sparcv9",
            Arch::LoongArch64 => "loongarch64",
        }
    }

    /// Returns the extension architecture name python uses in `ext_suffix` for this architecture.
    pub fn get_python_ext_arch(&self, python_impl: InterpreterKind) -> &str {
        if matches!(
            self.target_arch(),
            Arch::Armv5teL | Arch::Armv6L | Arch::Armv7L
        ) {
            "arm"
        } else if matches!(self.target_arch(), Arch::Powerpc64Le)
            && python_impl == InterpreterKind::PyPy
        {
            "ppc_64"
        } else if matches!(self.target_arch(), Arch::X86) && python_impl == InterpreterKind::PyPy {
            "x86"
        } else if matches!(self.target_arch(), Arch::Powerpc) {
            "powerpc"
        } else {
            self.get_python_arch()
        }
    }

    /// Returns the environment python uses in `ext_suffix` for this architecture.
    pub fn get_python_target_env(
        &self,
        python_impl: InterpreterKind,
        python_version: (usize, usize),
    ) -> String {
        match python_impl {
            CPython => {
                // For musl handling see https://github.com/pypa/auditwheel/issues/349
                if matches!(self.target_arch(), Arch::Mips64 | Arch::Mips64el) && self.is_linux() {
                    "gnuabi64".to_string()
                } else if python_version >= (3, 11) {
                    self.target_env().to_string()
                } else {
                    self.target_env().to_string().replace("musl", "gnu")
                }
            }
            PyPy | GraalPy => "gnu".to_string(),
        }
    }

    /// Returns CPython's `SOABI_PLATFORM` for this target, if it can be derived from the
    /// target alone.
    ///
    /// On Linux and Android this is the multiarch triplet (e.g. `x86_64-linux-gnu`),
    /// on macOS it is `darwin`.
    pub(crate) fn get_soabi_platform(&self) -> Option<String> {
        if self.is_linux() || self.is_android() {
            let python_ext_arch = self.get_python_ext_arch(CPython);
            let target_env = self.get_python_target_env(CPython, (3, 15));
            Some(format!("{python_ext_arch}-linux-{target_env}"))
        } else if self.is_macos() {
            Some("darwin".to_string())
        } else {
            None
        }
    }

    /// Returns the stable ABI extension suffix for unix targets, e.g. `.abi3.so`.
    ///
    /// Python 3.15+ also accepts suffixes that include `SOABI_PLATFORM`, e.g.
    /// `.abi3-x86_64-linux-gnu.so` (gh-122931), so the platform is only added when the
    /// stable ABI minimum version is 3.15 or newer; older Pythons reject such filenames.
    ///
    /// The interpreter's `SOABI_PLATFORM` is only used when it describes the target,
    /// i.e. when not cross compiling or when it was read from the target's sysconfig.
    pub(crate) fn stable_abi_extension_suffix(
        &self,
        kind: StableAbiKind,
        min_version: (u8, u8),
        interpreter: Option<&PythonInterpreter>,
    ) -> String {
        if self.is_cygwin() {
            return format!(".{kind}.dll");
        }
        if min_version < (3, 15) {
            return format!(".{kind}.so");
        }
        let soabi_platform = interpreter
            .filter(|interp| !self.cross_compiling || !interp.runnable)
            .and_then(|interp| {
                interp
                    .soabi_platform
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| self.get_soabi_platform());
        match soabi_platform {
            Some(platform) => format!(".{kind}-{platform}.so"),
            None => format!(".{kind}.so"),
        }
    }

    /// Returns the name python uses in `sys.platform` for this os
    pub fn get_python_os(&self) -> &str {
        match self.os {
            Os::Android => "android",
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::Macos => "darwin",
            Os::Ios => "ios",
            Os::FreeBsd => "freebsd",
            Os::NetBsd => "netbsd",
            Os::OpenBsd => "openbsd",
            Os::Dragonfly => "dragonfly",
            Os::Solaris => "sunos",
            Os::Illumos => "sunos",
            Os::Haiku => "haiku",
            Os::Emscripten => "emscripten",
            // This isn't real, there's no sys.platform here
            Os::Wasi => "wasi",
            Os::Aix => "aix",
            Os::Hurd => "gnu",
            Os::Cygwin => "cygwin",
        }
    }

    /// Returns the oldest possible Manylinux tag for this architecture
    pub fn get_minimum_manylinux_tag(&self) -> PlatformTag {
        match self.arch {
            Arch::Aarch64 | Arch::Armv7L | Arch::Powerpc64 | Arch::Powerpc64Le | Arch::S390X => {
                PlatformTag::manylinux2014()
            }
            Arch::X86 | Arch::X86_64 => {
                // rustc 1.64.0 bumps glibc requirement to 2.17
                // see https://blog.rust-lang.org/2022/08/01/Increasing-glibc-kernel-requirements.html
                if self.rustc_version.semver >= RUST_1_64_0 {
                    PlatformTag::manylinux2014()
                } else {
                    PlatformTag::manylinux2010()
                }
            }
            Arch::Riscv64 => PlatformTag::Manylinux {
                major: 2,
                minor: 31,
            },
            Arch::LoongArch64 => PlatformTag::Manylinux {
                major: 2,
                minor: 36,
            },
            Arch::Armv5teL
            | Arch::Armv6L
            | Arch::Wasm32
            | Arch::Riscv32
            | Arch::Mips64el
            | Arch::Mips64
            | Arch::Mipsel
            | Arch::Mips
            | Arch::Powerpc
            | Arch::Sparc64
            | Arch::Sparcv9 => PlatformTag::Linux,
        }
    }

    /// Returns whether the platform is 64 bit or 32 bit
    pub fn pointer_width(&self) -> usize {
        match self.arch {
            Arch::Aarch64
            | Arch::Powerpc64
            | Arch::Powerpc64Le
            | Arch::X86_64
            | Arch::S390X
            | Arch::Riscv64
            | Arch::Mips64el
            | Arch::Mips64
            | Arch::Sparc64
            | Arch::Sparcv9
            | Arch::LoongArch64 => 64,
            Arch::Armv5teL
            | Arch::Armv6L
            | Arch::Armv7L
            | Arch::X86
            | Arch::Wasm32
            | Arch::Mipsel
            | Arch::Mips
            | Arch::Riscv32
            | Arch::Powerpc => 32,
        }
    }

    /// Returns target triple as string
    #[inline]
    pub fn target_triple(&self) -> &str {
        &self.triple
    }

    /// Returns host triple as string
    #[inline]
    pub fn host_triple(&self) -> &str {
        &self.rustc_version.host
    }

    /// Returns true if the current platform is not windows
    pub fn is_unix(&self) -> bool {
        match self.os {
            Os::Windows => false,
            Os::Linux
            | Os::Macos
            | Os::Ios
            | Os::FreeBsd
            | Os::NetBsd
            | Os::OpenBsd
            | Os::Dragonfly
            | Os::Solaris
            | Os::Illumos
            | Os::Haiku
            | Os::Emscripten
            | Os::Wasi
            | Os::Aix
            | Os::Hurd
            | Os::Cygwin
            | Os::Android => true,
        }
    }

    /// Returns target operating system
    #[inline]
    pub fn target_os(&self) -> Os {
        self.os
    }

    /// Returns target architecture
    #[inline]
    pub fn target_arch(&self) -> Arch {
        self.arch
    }

    /// Returns target environment
    #[inline]
    pub fn target_env(&self) -> Environment {
        self.env
    }

    /// Returns true if the current platform is linux
    #[inline]
    pub fn is_linux(&self) -> bool {
        self.os == Os::Linux
    }

    /// Returns true if the current platform is freebsd
    #[inline]
    pub fn is_freebsd(&self) -> bool {
        self.os == Os::FreeBsd
    }

    /// Returns true if the current platform is mac os
    #[inline]
    pub fn is_macos(&self) -> bool {
        self.os == Os::Macos
    }

    /// Returns true if the current platform is iOS
    #[inline]
    pub fn is_ios(&self) -> bool {
        self.os == Os::Ios
    }

    /// Returns true if the current platform is windows
    #[inline]
    pub fn is_windows(&self) -> bool {
        self.os == Os::Windows
    }

    /// Returns true if the current environment is msvc
    #[inline]
    pub fn is_msvc(&self) -> bool {
        self.env == Environment::Msvc
    }

    /// Returns true if the current platform is cygwin
    #[inline]
    pub fn is_cygwin(&self) -> bool {
        self.os == Os::Cygwin
    }

    /// Returns true if the current platform is illumos
    #[inline]
    pub fn is_illumos(&self) -> bool {
        self.os == Os::Illumos
    }

    /// Returns true if the current platform is haiku
    #[inline]
    pub fn is_haiku(&self) -> bool {
        self.os == Os::Haiku
    }

    /// Returns true if the current platform is Emscripten
    #[inline]
    pub fn is_emscripten(&self) -> bool {
        self.os == Os::Emscripten
    }

    /// Returns true if we're building a binary for wasm32-wasi
    #[inline]
    pub fn is_wasi(&self) -> bool {
        self.os == Os::Wasi
    }

    /// Returns true if we're building a binary for GNU/Hurd
    #[inline]
    pub fn is_hurd(&self) -> bool {
        self.os == Os::Hurd
    }

    /// Returns true if we're building a binary for AIX
    #[inline]
    pub fn is_aix(&self) -> bool {
        self.os == Os::Aix
    }

    /// Returns true if we're building a binary for Android
    pub fn is_android(&self) -> bool {
        self.os == Os::Android
    }

    /// Returns true if the current platform's target env is Musl
    #[inline]
    pub fn is_musl_libc(&self) -> bool {
        matches!(
            self.env,
            Environment::Musl
                | Environment::Musleabi
                | Environment::Musleabihf
                | Environment::Muslabi64
        )
    }

    /// Is cross compiling for this target
    #[inline]
    pub fn cross_compiling(&self) -> bool {
        self.cross_compiling
    }

    #[cfg(test)]
    pub(crate) fn set_cross_compiling(&mut self, cross_compiling: bool) {
        self.cross_compiling = cross_compiling;
    }

    /// Returns the path to the python executable inside a venv
    pub fn get_venv_python(&self, venv_base: impl AsRef<Path>) -> PathBuf {
        let python = if self.is_windows() {
            "python.exe"
        } else {
            "python"
        };
        self.get_venv_bin_dir(venv_base).join(python)
    }

    /// Returns the directory where the binaries are stored inside a venv
    pub fn get_venv_bin_dir(&self, venv_base: impl AsRef<Path>) -> PathBuf {
        venv_bin_dir(venv_base.as_ref(), self.is_windows())
    }

    /// Returns the path to the host Python executable, even when cross-compiling.
    ///
    /// Checks in order: `VIRTUAL_ENV`'s python, `pythonLocation` (GitHub Actions),
    /// and finally falls back to `python.exe` (Windows) or `python3` (Unix).
    pub fn get_python(&self) -> PathBuf {
        let host_windows = cfg!(windows);
        if let Some(venv) = env::var_os("VIRTUAL_ENV") {
            // Use the full path to the venv's python to ensure we get the
            // correct version, rather than relying on PATH resolution (#2198)
            let venv_python = venv_bin_dir(Path::new(&venv), host_windows).join(if host_windows {
                "python.exe"
            } else {
                "python"
            });
            if venv_python.exists() {
                return venv_python;
            }
        }
        // GitHub Actions setup-python sets pythonLocation to the install dir
        if let Some(python_location) = env::var_os("pythonLocation") {
            let python_location = Path::new(&python_location);
            let python = if host_windows {
                python_location.join("python.exe")
            } else {
                python_location.join("bin").join("python3")
            };
            if python.exists() {
                return python;
            }
        }
        if host_windows {
            PathBuf::from("python.exe")
        } else {
            PathBuf::from("python3")
        }
    }
}

fn venv_bin_dir(venv: &Path, windows: bool) -> PathBuf {
    if windows {
        let bin_dir = venv.join("Scripts");
        if bin_dir.join("python.exe").exists() {
            return bin_dir;
        }
        // Python installed via msys2 on Windows might produce a POSIX-like venv
        // See https://github.com/PyO3/maturin/issues/1108
        let bin_dir = venv.join("bin");
        if bin_dir.join("python.exe").exists() {
            return bin_dir;
        }
        // for conda environment
        venv.to_path_buf()
    } else {
        venv.join("bin")
    }
}

fn rustc_version_meta() -> Result<VersionMeta> {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Mutex, OnceLock};

    type CacheKey = (Option<OsString>, Option<OsString>, Option<OsString>);
    static META: OnceLock<Mutex<HashMap<CacheKey, VersionMeta>>> = OnceLock::new();
    let key = (
        env::var_os("RUSTC"),
        env::var_os("RUSTUP_TOOLCHAIN"),
        env::var_os("PATH"),
    );
    let cache = META.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(meta) = guard.get(&key)
    {
        return Ok(meta.clone());
    }

    let meta = rustc_version::version_meta().map_err(|err| match err {
        rustc_version::Error::CouldNotExecuteCommand(e)
            if e.kind() == std::io::ErrorKind::NotFound =>
        {
            anyhow::anyhow!(
                "rustc, the rust compiler, is not installed or not in PATH. \
                 This package requires Rust and Cargo to compile extensions. \
                 Install it through the system's package manager or via https://rustup.rs/."
            )
        }
        err => anyhow::anyhow!("Failed to run rustc to get the host target: {err}"),
    })?;

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, meta.clone());
    }
    Ok(meta)
}

pub(crate) fn detect_arch_from_python(python: &Path, target: &Target) -> Option<TargetTriple> {
    match python_command(python)
        .arg("-c")
        .arg("import sysconfig; print(sysconfig.get_platform(), end='')")
        .output()
    {
        Ok(output) if output.status.success() => {
            let platform = String::from_utf8_lossy(&output.stdout);
            if platform.contains("macos") {
                if platform.contains("x86_64") && target.target_arch() != Arch::X86_64 {
                    return Some(TargetTriple::Regular("x86_64-apple-darwin".to_string()));
                } else if platform.contains("arm64") && target.target_arch() != Arch::Aarch64 {
                    return Some(TargetTriple::Regular("aarch64-apple-darwin".to_string()));
                }
            } else if platform.contains("win") {
                // Detect Windows arch mismatches (32-bit win32, x86_64 win-amd64, ARM64 win-arm64)
                if platform.trim() == "win32" && target.target_arch() != Arch::X86 {
                    return Some(TargetTriple::Regular("i686-pc-windows-msvc".to_string()));
                } else if platform.contains("amd64") && target.target_arch() != Arch::X86_64 {
                    return Some(TargetTriple::Regular("x86_64-pc-windows-msvc".to_string()));
                } else if platform.contains("arm64") && target.target_arch() != Arch::Aarch64 {
                    return Some(TargetTriple::Regular("aarch64-pc-windows-msvc".to_string()));
                }
            }
        }
        _ => eprintln!("⚠️  Warning: Failed to determine python platform"),
    }
    None
}

pub(crate) fn detect_target_from_cross_python(python: &Path) -> Option<TargetTriple> {
    match python_command(python)
        .arg("-c")
        .arg("import sys, sysconfig; print(sysconfig.get_platform(), end='') if getattr(sys, 'cross_compiling', False) else ''")
        .output()
    {
        Ok(output) if output.status.success() => {
            let platform = String::from_utf8_lossy(&output.stdout);
            if platform.ends_with("-arm64-iphoneos") {
                return Some(TargetTriple::Regular("aarch64-apple-ios".to_string()));
            } else if platform.ends_with("-arm64-iphonesimulator") {
                return Some(TargetTriple::Regular("aarch64-apple-ios-sim".to_string()));
            } else if platform.ends_with("-x86_64-iphonesimulator") {
                return Some(TargetTriple::Regular("x86_64-apple-ios".to_string()));
            }
        }
        _ => eprintln!("⚠️  Warning: Failed to determine python platform"),
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn target(triple: &str, cross_compiling: bool) -> Target {
        let mut target = Target::from_resolved_target_triple(triple).unwrap();
        target.cross_compiling = cross_compiling;
        target
    }

    fn interpreter(target: &Target, soabi_platform: &str, runnable: bool) -> PythonInterpreter {
        let mut interpreter = PythonInterpreter::placeholder(3, 15, target);
        interpreter.soabi_platform = Some(soabi_platform.to_string());
        interpreter.runnable = runnable;
        interpreter
    }

    #[test]
    fn test_get_python_uses_host_for_cross_target() {
        let native = Target::from_target_triple(None).unwrap();
        let cross = target(
            if cfg!(windows) {
                "aarch64-unknown-linux-gnu"
            } else {
                "x86_64-pc-windows-msvc"
            },
            true,
        );
        assert_eq!(native.get_python(), cross.get_python());
        if let Some(venv) = env::var_os("VIRTUAL_ENV") {
            let venv_python = native.get_venv_python(venv);
            if venv_python.exists() {
                assert_eq!(cross.get_python(), venv_python);
            }
        }
    }

    #[test]
    fn test_stable_abi_extension_suffix_before_315() {
        let linux = target("x86_64-unknown-linux-gnu", false);
        let python = interpreter(&linux, "x86_64-linux-gnu", true);
        for kind in [StableAbiKind::Abi3, StableAbiKind::Abi3t] {
            for min_version in [(3, 8), (3, 14)] {
                assert_eq!(
                    linux.stable_abi_extension_suffix(kind, min_version, Some(&python)),
                    format!(".{kind}.so")
                );
            }
        }
        let cygwin = target("x86_64-pc-cygwin", true);
        assert_eq!(
            cygwin.stable_abi_extension_suffix(StableAbiKind::Abi3, (3, 15), None),
            ".abi3.dll"
        );
    }

    #[test]
    fn test_stable_abi_extension_suffix_inferred() {
        let cases = [
            ("x86_64-unknown-linux-gnu", ".abi3-x86_64-linux-gnu.so"),
            ("aarch64-unknown-linux-gnu", ".abi3-aarch64-linux-gnu.so"),
            ("i686-unknown-linux-gnu", ".abi3-i386-linux-gnu.so"),
            ("x86_64-unknown-linux-musl", ".abi3-x86_64-linux-musl.so"),
            (
                "armv7-unknown-linux-gnueabihf",
                ".abi3-arm-linux-gnueabihf.so",
            ),
            ("aarch64-linux-android", ".abi3-aarch64-linux-android.so"),
            ("x86_64-apple-darwin", ".abi3-darwin.so"),
            ("aarch64-apple-ios", ".abi3.so"),
        ];
        for (triple, expected) in cases {
            let target = target(triple, true);
            assert_eq!(
                target.stable_abi_extension_suffix(StableAbiKind::Abi3, (3, 15), None),
                expected,
                "{triple}"
            );
        }
        let linux = target("x86_64-unknown-linux-gnu", true);
        assert_eq!(
            linux.stable_abi_extension_suffix(StableAbiKind::Abi3t, (3, 15), None),
            ".abi3t-x86_64-linux-gnu.so"
        );
    }

    #[test]
    fn test_stable_abi_extension_suffix_from_interpreter() {
        // Native build: trust the interpreter's SOABI_PLATFORM
        let native = target("x86_64-unknown-linux-gnu", false);
        let python = interpreter(&native, "x86_64-custom-linux-gnu", true);
        assert_eq!(
            native.stable_abi_extension_suffix(StableAbiKind::Abi3, (3, 15), Some(&python)),
            ".abi3-x86_64-custom-linux-gnu.so"
        );

        // Cross compiling with a target sysconfig (non-runnable): trust it too
        let cross = target("aarch64-unknown-linux-gnu", true);
        let sysconfig = interpreter(&cross, "aarch64-custom-linux-gnu", false);
        assert_eq!(
            cross.stable_abi_extension_suffix(StableAbiKind::Abi3, (3, 15), Some(&sysconfig)),
            ".abi3-aarch64-custom-linux-gnu.so"
        );

        // Cross compiling with a host interpreter: its platform describes the host, not the target
        let host = interpreter(&cross, "darwin", true);
        assert_eq!(
            cross.stable_abi_extension_suffix(StableAbiKind::Abi3, (3, 15), Some(&host)),
            ".abi3-aarch64-linux-gnu.so"
        );
        assert_eq!(
            cross.stable_abi_extension_suffix(StableAbiKind::Abi3t, (3, 15), Some(&host)),
            ".abi3t-aarch64-linux-gnu.so"
        );
    }
}
