// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-independent OCI v1.2 configuration, state and lifecycle rules.
//! OS descriptors, KVM and runtime-internal accounting stay out of this crate.
mod spec;
mod state;
pub use spec::*;
pub use state::*;

pub const OCI_VERSION: &str = "1.2.0";
pub type Result<T> = std::result::Result<T, String>;
pub mod seccomp;
