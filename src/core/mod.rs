//! The core module defines the central domain models and traits used throughout Pinner.
//!
//! It is strictly decoupled from side effects (like I/O or network), making it
//! easy to reason about and test the core logic.

pub mod dependency;
pub mod update;
pub mod version;

pub use dependency::{
    is_full_version, is_git_sha, is_hash_ref, is_immutable_ref, is_integrity_hash, is_oci_digest,
    orb_version_matches, BranchName, CiProvider, DependencyName, DependencyRef,
    GITLAB_INSTANCE_VARIABLES,
};
pub use update::{
    is_image_key, CompromisedDependency, NonVettedDependency, UnpinnedDependency,
    UnsignedDependency, UpdateResult, UpdateTask, VerificationResult, VulnerableDependency,
};
