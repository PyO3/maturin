use anyhow::{Result, anyhow, bail, format_err};
use platform_info::*;
use rustc_version::VersionMeta;
use serde::{Deserialize, Serialize};
use std::env;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::str::FromStr;
use target_lexicon::{Architecture, Environment, Triple};
use tracing::error;

mod compatibility_tag;
mod legacy_py;
mod platform_tag;
mod pypi_tags;
mod wheel_tag;

pub use compatibility_tag::{AuditWheelMode, CompatibilityTag, PlatformTag};
pub(crate) use platform_tag::rustc_macosx_target_version;
pub use platform_tag::{MacosDeploymentTargets, get_platform_tag};
pub use pypi_tags::{is_arch_supported_by_pypi, validate_wheel_filename_for_pypi};
pub use wheel_tag::WheelTag;

/// A Rust target triple or a virtual target triple.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub enum TargetTriple {
    /// The virtual `universal2-apple-darwin` target triple, build a fat binary of
    /// `aarch64-apple-darwin` and `x86_64-apple-darwin`.
    Universal2,
    /// Any target triple supported by Rust.
    ///
    /// It's not guaranteed that the value exists, it's passed verbatim to Cargo.
    Regular(String),
}

impl FromStr for TargetTriple {
    // TODO: Use the never type once stabilized
    type Err = String;

    fn from_str(triple: &str) -> std::result::Result<Self, Self::Err> {
        match triple {
            "universal2-apple-darwin" => Ok(TargetTriple::Universal2),
            triple => Ok(TargetTriple::Regular(triple.to_string())),
        }
    }
}

/// Returns whether building for `target` constitutes cross-compilation relative
/// to the host toolchain.
fn is_cross_compiling(target: &Target) -> bool {
    let target_triple = target.target_triple();
    let host = target.host_triple();
    if target_triple == host {
        // Not cross-compiling
        return false;
    }

    if target_triple == "x86_64-apple-darwin" && host == "aarch64-apple-darwin" {
        // Not cross-compiling to compile for x86-64 Python from macOS arm64
        return false;
    }
    if target_triple == "aarch64-apple-darwin" && host == "x86_64-apple-darwin" {
        // Not cross-compiling to compile for arm64 Python from macOS x86_64
        return false;
    }

    if target_triple.starts_with("i686-pc-windows") && host.starts_with("x86_64-pc-windows") {
        // Not cross-compiling to compile for 32-bit Python from windows 64-bit
        return false;
    }
    if target_triple.starts_with("x86_64-pc-windows") && host.starts_with("aarch64-pc-windows") {
        // Not cross-compiling to compile for x86-64 Python from Windows arm64,
        // Windows arm64 can run x86-64 binaries natively
        return false;
    }
    if (target_triple.ends_with("windows-gnu") || target_triple.ends_with("windows-gnullvm"))
        && (host.ends_with("windows-msvc")
            || host.ends_with("windows-gnu")
            || host.ends_with("windows-gnullvm"))
        && target_triple.split('-').next() == host.split('-').next()
    {
        // Not cross-compiling to compile for Windows GNU/GNU-LLVM from a same-arch Windows host
        return false;
    }

    if target.target_os() == Os::Ios {
        // Not cross-compiling to compile for iOS. There's no on-device compilation,
        // so compilation will always be in a "fake" cross-platform venv with a
        // working python/sysconfig that can interrogated.
        return false;
    }

    true
}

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
        target.cross_compiling = is_cross_compiling(&target);
        Ok(target)
    }

    /// Returns the platform architecture
    pub fn get_platform_arch(&self) -> String {
        if self.cross_compiling || self.target_triple() != self.host_triple() {
            return self.arch.to_string();
        }
        let machine = PlatformInfo::new().map(|info| info.machine().to_string_lossy().into_owned());
        match machine {
            Ok(machine) => resolve_platform_arch(self.arch, &machine),
            Err(err) => {
                error!("Failed to get machine architecture: {}", err);
                self.arch.to_string()
            }
        }
    }

    /// Returns the platform release
    pub fn get_platform_release(&self) -> Result<String> {
        self.get_platform_release_with_env(|key| env::var(key).ok())
    }

    pub(crate) fn get_platform_release_with_env(
        &self,
        env_var: impl Fn(&str) -> Option<String>,
    ) -> Result<String> {
        let os = self.os.to_string();
        let os_version = env_var(&format!("MATURIN_{}_VERSION", os.to_ascii_uppercase()));
        let release = match os_version {
            Some(os_ver) => os_ver,
            None => {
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

    /// Zig has some special libc version restrictions.
    pub(crate) fn default_zig_platform_tag(&self) -> PlatformTag {
        if self.is_musl_libc() {
            self.get_minimum_musllinux_tag()
        } else if self.target_triple() == "powerpc64le-unknown-linux-gnu" {
            // Zig requires glibc >= 2.19 on ppc64le. The first bundled
            // manylinux policy that meets this requirement is 2.24.
            PlatformTag::Manylinux {
                major: 2,
                minor: 24,
            }
        } else {
            self.get_minimum_manylinux_tag()
        }
    }

    /// Returns the oldest possible Manylinux tag for this architecture
    pub fn get_minimum_manylinux_tag(&self) -> PlatformTag {
        if !self.has_manylinux_abi() {
            return PlatformTag::Linux;
        }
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

    /// Returns the oldest possible Musllinux tag for this architecture
    pub fn get_minimum_musllinux_tag(&self) -> PlatformTag {
        match self.arch {
            Arch::Aarch64
            | Arch::Armv7L
            | Arch::Powerpc64Le
            | Arch::S390X
            | Arch::X86
            | Arch::X86_64
            | Arch::Riscv64
            | Arch::LoongArch64
                if self.has_manylinux_abi() =>
            {
                PlatformTag::Musllinux { major: 1, minor: 2 }
            }
            _ => PlatformTag::Linux,
        }
    }

    /// Manylinux and musllinux only cover the hard-float ABI on 32-bit Arm
    fn has_manylinux_abi(&self) -> bool {
        !matches!(self.env, Environment::Gnueabi | Environment::Musleabi)
    }

    /// Returns whether the platform is 64 bit or 32 bit
    pub fn pointer_width(&self) -> usize {
        if matches!(self.env, Environment::Gnux32 | Environment::GnuIlp32) {
            return 32;
        }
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
        // Check for Scripts/python.exe (standard venv) or bin/python.exe (MSYS2),
        // falling back to venv root for conda environments where Scripts/ exists
        // without python.exe.
        let scripts = venv.join("Scripts");
        if scripts.join("python.exe").exists() {
            return scripts;
        }
        let bin = venv.join("bin");
        if bin.join("python.exe").exists() {
            return bin;
        }
        venv.to_path_buf()
    } else {
        venv.join("bin")
    }
}

fn resolve_platform_arch(target_arch: Arch, machine: &str) -> String {
    let linux32 = (machine == "x86_64" && target_arch != Arch::X86_64)
        || (machine == "aarch64" && target_arch != Arch::Aarch64);
    if linux32 {
        // When running in Docker sometimes uname returns 64-bit architecture while the container is actually 32-bit,
        // In this case we trust the architecture of rustc target
        target_arch.to_string()
    } else {
        machine.to_string()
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

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn target(triple: &str, cross_compiling: bool) -> Target {
        let mut target = Target::from_resolved_target_triple(triple).unwrap();
        target.cross_compiling = cross_compiling;
        target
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
    fn test_pointer_width_ilp32_targets() {
        for triple in [
            "x86_64-unknown-linux-gnux32",
            "aarch64-unknown-linux-gnu_ilp32",
        ] {
            let t = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(t.pointer_width(), 32, "{triple}");
        }
        for triple in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
            let t = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(t.pointer_width(), 64, "{triple}");
        }
    }

    #[test]
    fn test_minimum_manylinux_and_musllinux_tags() {
        for (triple, manylinux, musllinux) in [
            (
                "armv7-unknown-linux-gnueabihf",
                "manylinux_2_17",
                "musllinux_1_2",
            ),
            (
                "armv7-unknown-linux-musleabihf",
                "manylinux_2_17",
                "musllinux_1_2",
            ),
            ("armv7-unknown-linux-gnueabi", "linux", "linux"),
            ("armv7-unknown-linux-musleabi", "linux", "linux"),
            ("arm-unknown-linux-musleabihf", "linux", "linux"),
            ("armv5te-unknown-linux-musleabi", "linux", "linux"),
            ("powerpc64-unknown-linux-musl", "manylinux_2_17", "linux"),
            (
                "loongarch64-unknown-linux-musl",
                "manylinux_2_36",
                "musllinux_1_2",
            ),
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(
                target.get_minimum_manylinux_tag().to_string(),
                manylinux,
                "{triple}"
            );
            assert_eq!(
                target.get_minimum_musllinux_tag().to_string(),
                musllinux,
                "{triple}"
            );
        }
    }

    #[test]
    fn test_is_cross_compiling_windows_mingw_toolchains() {
        let base_meta = rustc_version_meta().unwrap();
        let make_target = |host: &str, target_triple: &str| {
            let mut meta = base_meta.clone();
            meta.host = host.to_string();
            Target::from_triple(meta, target_triple, true).unwrap()
        };

        // Same-arch Windows GNU / GNU-LLVM / MSVC -> Windows GNU / GNU-LLVM are native
        for (host, target_triple) in [
            ("x86_64-pc-windows-gnu", "x86_64-pc-windows-gnullvm"),
            ("x86_64-pc-windows-gnullvm", "x86_64-pc-windows-gnu"),
            ("x86_64-pc-windows-msvc", "x86_64-pc-windows-gnu"),
            ("x86_64-pc-windows-msvc", "x86_64-pc-windows-gnullvm"),
            ("aarch64-pc-windows-msvc", "aarch64-pc-windows-gnullvm"),
        ] {
            assert!(
                !make_target(host, target_triple).cross_compiling(),
                "{host} -> {target_triple} should not be cross-compiling"
            );
        }

        // Cross-arch, non-Windows host, or GNU -> MSVC remain cross-compiling
        for (host, target_triple) in [
            ("x86_64-pc-windows-gnu", "aarch64-pc-windows-gnullvm"),
            ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnullvm"),
            ("x86_64-pc-windows-gnu", "x86_64-pc-windows-msvc"),
            ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"),
            ("i686-pc-windows-msvc", "x86_64-pc-windows-msvc"),
        ] {
            assert!(
                make_target(host, target_triple).cross_compiling(),
                "{host} -> {target_triple} should be cross-compiling"
            );
        }

        // Windows 64-bit -> 32-bit and ARM64 -> x86_64 run natively
        for (host, target_triple) in [
            ("x86_64-pc-windows-msvc", "i686-pc-windows-msvc"),
            ("x86_64-pc-windows-gnu", "i686-pc-windows-gnu"),
            ("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc"),
            ("aarch64-pc-windows-gnullvm", "x86_64-pc-windows-gnullvm"),
        ] {
            assert!(
                !make_target(host, target_triple).cross_compiling(),
                "{host} -> {target_triple} should not be cross-compiling"
            );
        }
    }

    #[test]
    fn test_resolve_platform_arch_handles_32bit_docker_on_64bit_host() {
        assert_eq!(resolve_platform_arch(Arch::X86, "x86_64"), "i686");
        assert_eq!(resolve_platform_arch(Arch::Armv7L, "aarch64"), "armv7l");
        assert_eq!(resolve_platform_arch(Arch::Armv6L, "aarch64"), "armv6l");
        assert_eq!(resolve_platform_arch(Arch::X86_64, "x86_64"), "x86_64");
        assert_eq!(resolve_platform_arch(Arch::Aarch64, "aarch64"), "aarch64");
        assert_eq!(resolve_platform_arch(Arch::X86, "i686"), "i686");
        assert_eq!(resolve_platform_arch(Arch::Armv7L, "armv7l"), "armv7l");
    }

    #[test]
    fn test_venv_bin_dir_and_python_for_windows_conda_msys2_and_unix() {
        let win = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        let unix = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();

        // Bare conda layout: <venv>/python.exe with no Scripts/
        let conda_bare = tempfile::tempdir().unwrap();
        fs_err::write(conda_bare.path().join("python.exe"), "").unwrap();
        assert_eq!(win.get_venv_bin_dir(conda_bare.path()), conda_bare.path());
        assert_eq!(
            win.get_venv_python(conda_bare.path()),
            conda_bare.path().join("python.exe")
        );

        // Conda layout with Scripts/ and bin/ directories that do not contain python.exe
        fs_err::create_dir_all(conda_bare.path().join("Scripts")).unwrap();
        fs_err::create_dir_all(conda_bare.path().join("bin")).unwrap();
        assert_eq!(win.get_venv_bin_dir(conda_bare.path()), conda_bare.path());
        assert_eq!(
            win.get_venv_python(conda_bare.path()),
            conda_bare.path().join("python.exe")
        );

        // MSYS2 POSIX-style venv on Windows: bin/python.exe
        fs_err::write(conda_bare.path().join("bin").join("python.exe"), "").unwrap();
        assert_eq!(
            win.get_venv_bin_dir(conda_bare.path()),
            conda_bare.path().join("bin")
        );
        assert_eq!(
            win.get_venv_python(conda_bare.path()),
            conda_bare.path().join("bin").join("python.exe")
        );

        // Standard Windows venv: Scripts/python.exe takes precedence
        fs_err::write(conda_bare.path().join("Scripts").join("python.exe"), "").unwrap();
        assert_eq!(
            win.get_venv_bin_dir(conda_bare.path()),
            conda_bare.path().join("Scripts")
        );
        assert_eq!(
            win.get_venv_python(conda_bare.path()),
            conda_bare.path().join("Scripts").join("python.exe")
        );

        // Unix venv always uses bin/python
        assert_eq!(
            unix.get_venv_bin_dir(conda_bare.path()),
            conda_bare.path().join("bin")
        );
        assert_eq!(
            unix.get_venv_python(conda_bare.path()),
            conda_bare.path().join("bin").join("python")
        );
    }

    #[test]
    fn test_ppc64_be_vs_le_and_hurd_python_os() {
        let be = Target::from_resolved_target_triple("powerpc64-unknown-linux-gnu").unwrap();
        assert_eq!(be.target_arch(), Arch::Powerpc64);
        assert_eq!(be.target_arch().as_str(), "ppc64");
        assert_eq!(be.get_python_arch(), "powerpc64");
        assert_eq!(be.pointer_width(), 64);

        let le = Target::from_resolved_target_triple("powerpc64le-unknown-linux-gnu").unwrap();
        assert_eq!(le.target_arch(), Arch::Powerpc64Le);
        assert_eq!(le.target_arch().as_str(), "ppc64le");
        assert_eq!(le.get_python_arch(), "powerpc64le");
        assert_eq!(le.pointer_width(), 64);

        let hurd = Target::from_resolved_target_triple("x86_64-unknown-hurd-gnu").unwrap();
        assert_eq!(hurd.get_python_os(), "gnu");
    }
}
