mod audit;
mod linux;
#[cfg(feature = "auditwheel")]
mod macos;
#[cfg(feature = "auditwheel")]
mod macos_sign;
mod musllinux;
pub mod patchelf;
pub(crate) mod pe_patch;
mod policy;
mod repair;
#[cfg(feature = "sbom")]
pub mod sbom;
#[cfg(feature = "sbom")]
mod whichprovides;
mod windows;

pub use crate::target::PlatformTag;
#[cfg(feature = "sbom")]
pub use audit::get_sysroot_path;
pub use linux::ElfRepairer;
#[cfg(feature = "auditwheel")]
pub use macos::MacOSRepairer;
pub use policy::Policy;
pub use repair::{
    AuditResult, AuditedArtifact, PatchKind, WheelRepairer, log_grafted_libs, prepare_grafted_libs,
};
pub use windows::WindowsRepairer;
