use serde::{Deserialize, Serialize};
use std::fmt;

/// Represents the CI/CD platform being used.
///
/// Each provider has its own YAML syntax and API for resolving dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CiProvider {
    /// GitHub Actions (`uses`, `image`).
    GitHub,
    /// GitLab CI/CD (`include`, `image`, `ref`).
    GitLab,
    /// Bitbucket Pipelines (`pipe`, `image`).
    Bitbucket,
    /// CircleCI (`orbs`, `image`).
    CircleCI,
    /// Forgejo/Gitea Actions (`uses`, `image`).
    Forgejo,
    /// Gitea (similar to GitHub/Forgejo).
    Gitea,
    /// Azure DevOps Pipelines (`task`, `template`, `image`).
    AzureDevOps,
    /// AWS CodeBuild (`image`).
    AwsCodeBuild,
    /// Tekton Pipelines (`bundle`, `image`).
    Tekton,
    /// Kubernetes manifest (`image`).
    Kubernetes,
    /// AppVeyor (no pinnable references: its `image` names a build VM).
    AppVeyor,
    /// Fallback for unknown or generic YAML files.
    #[default]
    Unknown,
}

/// Represents a dependency name.
///
/// This is a wrapper around a `String` representing the name of a CI/CD dependency,
/// such as a GitHub Action ("actions/checkout") or a Docker image ("alpine").
///
/// # Examples
/// ```
/// use pinner::core::DependencyName;
/// let name = DependencyName::from("actions/checkout");
/// assert_eq!(name.to_string(), "actions/checkout");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct DependencyName(pub String);

impl DependencyName {
    /// Returns true if the dependency is a Docker image (starts with docker://).
    pub fn is_docker(&self) -> bool {
        self.0.starts_with("docker://")
    }

    /// Returns the name without the "docker://" prefix if it exists.
    pub fn trim_docker_prefix(&self) -> &str {
        self.0.trim_start_matches("docker://")
    }

    /// Returns the repository owner and name part, i.e., "owner/repo" from "owner/repo/subdir".
    /// This is used for GitHub and Forgejo/Gitea repositories.
    pub fn repository_path(&self) -> &str {
        let trimmed = self.trim_docker_prefix();
        let mut parts = trimmed.splitn(3, '/');
        let owner = parts.next().unwrap_or("");
        let repo = parts.next().unwrap_or("");
        if repo.is_empty() {
            trimmed
        } else {
            let len = owner.len() + 1 + repo.len();
            &trimmed[..len]
        }
    }

    /// Returns `owner/repo` if this `uses:` reference names a GitHub repository,
    /// either in the short form (`actions/checkout`) or with a `github.com` host.
    ///
    /// Images, local paths and references to other hosts yield `None`.
    pub fn github_repository(&self) -> Option<&str> {
        if self.is_docker() {
            return None;
        }
        let name = self.0.as_str();
        let name = name.strip_prefix("https://").unwrap_or(name);
        let name = name.strip_prefix("github.com/").unwrap_or(name);
        let (owner, rest) = name.split_once('/')?;
        let repo = rest.split('/').next()?;
        // GitHub owners never contain dots or colons, but host names do.
        if owner.is_empty() || repo.is_empty() || owner.contains(['.', ':']) {
            return None;
        }
        Some(&name[..owner.len() + 1 + repo.len()])
    }
}

impl fmt::Display for DependencyName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for DependencyName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for DependencyName {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

/// Represents an immutable dependency reference.
///
/// Supports Git SHA-1 hashes, OCI/Docker container digests, and immutable versions.
///
/// # Examples
/// ```
/// use pinner::core::DependencyRef;
///
/// // Git SHA
/// let git_ref = DependencyRef::from("a1b2c3d4".to_string());
/// assert!(matches!(git_ref, DependencyRef::GitSha(_)));
///
/// // Docker Digest
/// let docker_ref = DependencyRef::from("sha256:abcdef...".to_string());
/// assert!(matches!(docker_ref, DependencyRef::DockerDigest(_)));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DependencyRef {
    /// A Git commit SHA (usually 40 characters).
    GitSha(String),
    /// An OCI/Docker content digest (prefixed with `sha256:`).
    DockerDigest(String),
    /// An immutable semantic version (used for CircleCI Orbs).
    Version(String),
}

impl fmt::Display for DependencyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitSha(s) => write!(f, "{}", s),
            Self::DockerDigest(s) => write!(f, "{}", s),
            Self::Version(s) => write!(f, "{}", s),
        }
    }
}

impl From<String> for DependencyRef {
    fn from(s: String) -> Self {
        if s.starts_with("sha256:") {
            Self::DockerDigest(s)
        } else {
            Self::GitSha(s)
        }
    }
}

/// Returns true if `s` is a full 40-character hexadecimal Git commit SHA-1.
pub fn is_git_sha(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Returns true if `s` is a complete OCI content digest (`sha256:` followed by 64 hex characters).
pub fn is_oci_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Returns true if `s` looks like a content hash rather than a symbolic tag:
/// a Git commit SHA-1 or any `sha256:`-prefixed digest.
///
/// This is deliberately lenient about digest length; use [`is_oci_digest`] when
/// the value must be a well-formed digest.
pub fn is_hash_ref(s: &str) -> bool {
    is_git_sha(s) || s.starts_with("sha256:")
}

/// Returns true if `tag` is a complete `MAJOR.MINOR.PATCH` version (e.g. `5.1.0`).
pub fn is_full_version(tag: &str) -> bool {
    let parts: Vec<&str> = tag.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// Returns true if `version` is a full version within the partial orb version
/// `prefix` (e.g. `5.2.1` is within `5` and `5.2`, but not within `52`).
pub fn orb_version_matches(prefix: &str, version: &str) -> bool {
    is_full_version(version)
        && (version == prefix
            || version
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.')))
}

/// GitLab variables naming the instance a pipeline runs on, as used at the start of
/// `include: component:` references (`$CI_SERVER_FQDN/group/project/name@1.0`).
pub const GITLAB_INSTANCE_VARIABLES: [&str; 4] = [
    "$CI_SERVER_FQDN",
    "${CI_SERVER_FQDN}",
    "$CI_SERVER_HOST",
    "${CI_SERVER_HOST}",
];

/// Returns true if `s` is a `sha256-<base64>` hash, as used by the `integrity` key of
/// GitLab `include: remote:` entries. GitLab rejects a file that does not match.
pub fn is_integrity_hash(s: &str) -> bool {
    s.strip_prefix("sha256-").is_some_and(|b64| {
        // 32 bytes are 43 Base64 characters plus one of padding.
        b64.len() == 44
            && b64.ends_with('=')
            && b64[..43]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    })
}

/// Returns true if `tag` is an immutable reference for a dependency declared under `key`.
///
/// Git SHAs and full OCI digests are always immutable. A CircleCI orb is immutable
/// only at a full published version (`5.1.0`): partial versions (`5`, `5.1`) float
/// to the newest matching release, and `volatile` and `dev:*` orbs are mutable. A
/// GitLab remote include is immutable only with an `integrity` hash.
pub fn is_immutable_ref(tag: &str, key: &str) -> bool {
    match key {
        // A remote file is fixed only by a hash of its content, whatever its URL says.
        "remote" => is_integrity_hash(tag),
        "orbs" if is_full_version(tag) => true,
        _ => is_git_sha(tag) || is_oci_digest(tag),
    }
}

/// Represents a Git branch name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchName(pub String);

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for BranchName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dependency_name_docker() {
        let action = DependencyName::from("actions/checkout");
        assert!(!action.is_docker());
        assert_eq!(action.trim_docker_prefix(), "actions/checkout");
        assert_eq!(action.repository_path(), "actions/checkout");

        let action_sub = DependencyName::from("snyk/actions/setup");
        assert_eq!(action_sub.repository_path(), "snyk/actions");

        let action_sub2 = DependencyName::from("actions/aws/ecr/login");
        assert_eq!(action_sub2.repository_path(), "actions/aws");

        let docker = DependencyName::from("docker://alpine");
        assert!(docker.is_docker());
        assert_eq!(docker.trim_docker_prefix(), "alpine");
        assert_eq!(docker.repository_path(), "alpine");
    }

    #[test]
    fn test_dependency_ref_parsing() {
        let git_ref = DependencyRef::from("a1b2c3d4".to_string());
        assert!(matches!(git_ref, DependencyRef::GitSha(_)));
        assert_eq!(format!("{}", git_ref), "a1b2c3d4");

        let docker_ref = DependencyRef::from("sha256:abcdef".to_string());
        assert!(matches!(docker_ref, DependencyRef::DockerDigest(_)));
        assert_eq!(format!("{}", docker_ref), "sha256:abcdef");

        let ver_ref = DependencyRef::Version("1.2.3".to_string());
        assert_eq!(format!("{}", ver_ref), "1.2.3");
    }

    #[test]
    fn test_hash_detection() {
        let sha = "de0fac2e4500dabe0009e67214ff5f5447ce83dd";
        let digest = format!("sha256:{}", "a".repeat(64));

        assert!(is_git_sha(sha));
        assert!(!is_git_sha("v4"));
        assert!(!is_git_sha(&"z".repeat(40)));

        assert!(is_oci_digest(&digest));
        assert!(!is_oci_digest("sha256:abc"));
        assert!(!is_oci_digest(sha));

        assert!(is_hash_ref(sha));
        assert!(is_hash_ref("sha256:abc"));
        assert!(!is_hash_ref("latest"));

        assert!(is_immutable_ref(sha, "uses"));
        assert!(is_immutable_ref(&digest, "image"));
        assert!(!is_immutable_ref("sha256:abc", "image"));
        assert!(!is_immutable_ref("v4", "uses"));
        assert!(is_immutable_ref("5.0.0", "orbs"));
        assert!(!is_immutable_ref("5", "orbs"));
        assert!(!is_immutable_ref("5.1", "orbs"));
        assert!(!is_immutable_ref("dev:alpha", "orbs"));
        assert!(!is_immutable_ref("volatile", "orbs"));
        assert!(!is_immutable_ref("", "orbs"));
    }

    #[test]
    fn test_orb_version_matches() {
        assert!(orb_version_matches("5", "5.2.1"));
        assert!(orb_version_matches("5.2", "5.2.1"));
        assert!(orb_version_matches("5.2.1", "5.2.1"));
        assert!(!orb_version_matches("5", "52.0.0"));
        assert!(!orb_version_matches("5", "6.0.0"));
        assert!(!orb_version_matches("5", "5.2"));
    }

    #[test]
    fn test_github_repository() {
        let repo = |s: &str| {
            DependencyName::from(s)
                .github_repository()
                .map(String::from)
        };
        assert_eq!(
            repo("actions/checkout").as_deref(),
            Some("actions/checkout")
        );
        assert_eq!(
            repo("github/codeql-action/init").as_deref(),
            Some("github/codeql-action")
        );
        assert_eq!(repo("https://github.com/o/r").as_deref(), Some("o/r"));
        for other in [
            "docker://ghcr.io/o/r",
            "https://codeberg.org/o/r",
            "git.example.com/o/r",
            "localhost:3000/o/r",
            "checkout",
        ] {
            assert_eq!(repo(other), None, "{other}");
        }
    }

    #[test]
    fn test_remote_includes_are_immutable_only_with_integrity() {
        let hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
        assert!(is_immutable_ref(hash, "remote"));
        assert!(!is_immutable_ref(hash, "image"));
        for bad in ["sha256-", "sha256-abc=", "sha512-47DE", "v1"] {
            assert!(!is_immutable_ref(bad, "remote"), "{bad}");
        }
        assert!(!is_immutable_ref(&"a".repeat(40), "remote"));
    }
}
