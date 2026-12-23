//! Package URLs (<https://github.com/package-url/purl-spec>) for the SBOM.

use crate::core::UpdateTask;
use crate::resolver::http::encode_path_segment;
use crate::resolver::registry::parse_image_ref;

/// Returns the package URL of a dependency, or `None` for kinds without a registered
/// purl type (CircleCI orbs, Azure tasks, remote files).
///
/// `gitlab_host` is the instance GitLab `include:` entries refer to.
pub(crate) fn package_url(task: &UpdateTask, gitlab_host: &str) -> Option<String> {
    if task.is_image() {
        return Some(oci(task));
    }
    let version = task.current_tag.as_deref();
    let name = task.action.0.as_str();
    match task.key.as_str() {
        "uses" => match task.action.github_repository() {
            Some(repository) => {
                let after_repository = name.find(repository)? + repository.len();
                Some(source(
                    "github",
                    &repository.to_lowercase(),
                    version,
                    &name[after_repository..],
                ))
            }
            None => {
                let name = name
                    .strip_prefix("https://")
                    .or_else(|| name.strip_prefix("http://"))
                    .unwrap_or(name);
                // `host/owner/repo/path/to/action`
                let repository_end = name
                    .match_indices('/')
                    .nth(2)
                    .map_or(name.len(), |(i, _)| i);
                let (repository, subpath) = name.split_at(repository_end);
                (repository.matches('/').count() == 2)
                    .then(|| source("git", repository, version, subpath))
            }
        },
        "pipe" => Some(source("bitbucket", &name.to_lowercase(), version, "")),
        "ref" | "project" => Some(source(
            "git",
            &format!("{}/{}", gitlab_host, name),
            version,
            "",
        )),
        "component" => {
            let (_host, path) = name.split_once('/')?;
            let (project, _component) = path.rsplit_once('/')?;
            Some(source(
                "git",
                &format!("{}/{}", gitlab_host, project),
                version,
                "",
            ))
        }
        _ => None,
    }
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// `pkg:<kind>/<path>@<version>#<subpath>` for a source repository.
fn source(kind: &str, path: &str, version: Option<&str>, subpath: &str) -> String {
    let mut purl = format!("pkg:{}/{}", kind, encode_path(path));
    if let Some(version) = version {
        purl.push('@');
        purl.push_str(&encode_path_segment(version));
    }
    let subpath = encode_path(subpath);
    if !subpath.is_empty() {
        purl.push('#');
        purl.push_str(&subpath);
    }
    purl
}

/// `pkg:oci/<name>@<digest>?repository_url=…&tag=…`. The version is only ever a
/// digest: a tag does not identify an artifact, so it is a qualifier.
fn oci(task: &UpdateTask) -> String {
    let (registry, repository) = parse_image_ref(task.action.trim_docker_prefix());
    let registry = match registry {
        crate::resolver::registry::DOCKER_HUB => "docker.io",
        other => other,
    };
    let name = repository.rsplit('/').next().unwrap_or(&repository);

    let mut purl = format!("pkg:oci/{}", encode_path_segment(&name.to_lowercase()));
    if let Some(digest) = task
        .current_tag
        .as_deref()
        .filter(|t| crate::core::is_hash_ref(t))
    {
        purl.push('@');
        purl.push_str(&encode_path_segment(&digest.to_lowercase()));
    }
    purl.push_str("?repository_url=");
    purl.push_str(&encode_path_segment(&format!(
        "{}/{}",
        registry, repository
    )));
    let tag = match &task.current_tag {
        Some(_) => task.logical_tag().filter(|t| !crate::core::is_hash_ref(t)),
        None => Some("latest".to_string()),
    };
    if let Some(tag) = tag {
        purl.push_str("&tag=");
        purl.push_str(&encode_path_segment(&tag));
    }
    purl
}

#[cfg(test)]
mod tests {
    use super::*;

    fn purl(key: &str, action: &str, tag: Option<&str>) -> Option<String> {
        let task = UpdateTask {
            key: key.to_string(),
            action: action.into(),
            current_tag: tag.map(String::from),
            ..Default::default()
        };
        package_url(&task, "gitlab.example.com")
    }

    #[test]
    fn test_source_purls() {
        for (key, action, tag, expected) in [
            (
                "uses",
                "Actions/Checkout",
                Some("v4"),
                "pkg:github/actions/checkout@v4",
            ),
            (
                "uses",
                "github/codeql-action/init",
                Some("v3"),
                "pkg:github/github/codeql-action@v3#init",
            ),
            (
                "uses",
                "https://codeberg.org/o/r/sub/dir",
                Some("release/1"),
                "pkg:git/codeberg.org/o/r@release%2F1#sub/dir",
            ),
            (
                "pipe",
                "atlassian/aws-s3-deploy",
                Some("1.0.0"),
                "pkg:bitbucket/atlassian/aws-s3-deploy@1.0.0",
            ),
            (
                "ref",
                "group/sub/project",
                Some("v1"),
                "pkg:git/gitlab.example.com/group/sub/project@v1",
            ),
            (
                "project",
                "group/project",
                None,
                "pkg:git/gitlab.example.com/group/project",
            ),
            (
                "component",
                "$CI_SERVER_FQDN/group/project/lint",
                Some("1.0"),
                "pkg:git/gitlab.example.com/group/project@1.0",
            ),
        ] {
            assert_eq!(purl(key, action, tag).as_deref(), Some(expected));
        }
    }

    #[test]
    fn test_kinds_without_a_purl_type() {
        assert_eq!(purl("orbs", "circleci/node", Some("5.0.0")), None);
        assert_eq!(purl("task", "NodeTool", Some("0")), None);
        assert_eq!(purl("remote", "https://example.com/a.yml", None), None);
    }

    #[test]
    fn test_oci_purls() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let encoded = digest.replace(':', "%3A");
        assert_eq!(
            purl("image", "alpine", None).unwrap(),
            "pkg:oci/alpine?repository_url=docker.io%2Flibrary%2Falpine&tag=latest"
        );
        assert_eq!(
            purl("uses", "docker://ghcr.io/o/app", Some(&digest)).unwrap(),
            format!("pkg:oci/app@{encoded}?repository_url=ghcr.io%2Fo%2Fapp")
        );
        let pinned = UpdateTask {
            key: "container".to_string(),
            action: "localhost:5000/app".into(),
            current_tag: Some(digest),
            image_tag: Some("1.2".to_string()),
            ..Default::default()
        };
        assert_eq!(
            package_url(&pinned, "gitlab.com").unwrap(),
            format!("pkg:oci/app@{encoded}?repository_url=localhost%3A5000%2Fapp&tag=1.2")
        );
    }
}
