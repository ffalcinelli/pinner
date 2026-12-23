//! End-to-end tests of the `pinner` binary.
//!
//! Every test runs the binary through [`pinner`], which isolates it from the
//! developer's machine: it runs in a temporary directory, ignores the global
//! configuration, writes its cache under that directory, and sees no API tokens.
//! Network access goes to `mockito` servers only.

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::Path;
use tempfile::{tempdir, TempDir};

const SHA: &str = "8f4b7f84864484a7bf31766abe9204da3cbe65b3";

/// Returns a hermetic `pinner` command running in `dir`.
fn pinner(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir)
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        // dirs::cache_dir() honors XDG_CACHE_HOME on Linux and HOME elsewhere.
        .env("XDG_CACHE_HOME", dir.join(".cache"))
        .env("HOME", dir)
        .env_remove("PINNER_OFFLINE")
        .env_remove("PINNER_OSV_URL");
    for token in [
        "GITHUB_TOKEN",
        "GITLAB_TOKEN",
        "BITBUCKET_TOKEN",
        "FORGEJO_TOKEN",
        "CIRCLECI_TOKEN",
    ] {
        cmd.env_remove(token);
    }
    cmd
}

/// A temporary directory holding `ci.yml` with `content`.
fn workflow(content: &str) -> (TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, content).unwrap();
    (dir, wf)
}

#[test]
fn test_cli_help() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--help")
        .assert()
        .success()
        // `pinner.exe [OPTIONS] <COMMAND>` on Windows.
        .stdout(predicate::str::is_match(r"Usage: pinner(\.exe)? \[OPTIONS\] <COMMAND>").unwrap());
}

#[test]
fn test_cli_version() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("pinner"));
}

#[test]
fn test_cli_verify_failure() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    // Exit status 1: the workflows fail verification.
    pinner(dir.path())
        .arg("--workflows")
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Verification failed"));
}

#[test]
fn test_cli_verify_failure_quiet_still_says_why() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    pinner(dir.path())
        .arg("--quiet")
        .arg("--workflows")
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Verification failed"));
}

#[test]
fn test_cli_verify_success() {
    let (dir, wf) = workflow(&format!("uses: actions/checkout@{SHA}"));
    pinner(dir.path())
        .arg("--workflows")
        .arg(&wf)
        .arg("verify")
        .assert()
        .success();
}

#[test]
fn test_cli_pin_uses_github_url_from_env() {
    let mut server = mockito::Server::new();
    let mock = server
        .mock("GET", "/repos/actions/checkout/commits/v3")
        .with_status(200)
        .with_body(format!(r#"{{"sha":"{SHA}"}}"#))
        .create();

    let (dir, wf) = workflow("uses: actions/checkout@v3\n");
    pinner(dir.path())
        .env("PINNER_GITHUB_URL", server.url())
        .arg("--workflows")
        .arg(&wf)
        .arg("--yes")
        .arg("pin")
        .assert()
        .success();

    mock.assert();
    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        format!("uses: actions/checkout@{SHA} # v3\n")
    );
}

#[test]
fn test_cli_pin_dry_run_and_json() {
    let mut server = mockito::Server::new();
    let _mock = server
        .mock("GET", "/repos/actions/checkout/commits/v3")
        .with_status(200)
        .with_body(format!(r#"{{"sha":"{SHA}"}}"#))
        .create();
    let (dir, wf) = workflow("uses: actions/checkout@v3\n");

    // --dry-run reports the change without writing it.
    pinner(dir.path())
        .env("PINNER_GITHUB_URL", server.url())
        .arg("-w")
        .arg(&wf)
        .arg("--dry-run")
        .arg("pin")
        .assert()
        .success()
        .stdout(predicate::str::contains(SHA));
    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        "uses: actions/checkout@v3\n"
    );

    // JSON output cannot prompt, so it needs --yes to write...
    pinner(dir.path())
        .env("PINNER_GITHUB_URL", server.url())
        .arg("-w")
        .arg(&wf)
        .arg("--format")
        .arg("json")
        .arg("pin")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--yes"));
    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        "uses: actions/checkout@v3\n"
    );

    // ...and then prints the updates as JSON.
    let out = pinner(dir.path())
        .env("PINNER_GITHUB_URL", server.url())
        .arg("-w")
        .arg(&wf)
        .arg("--format")
        .arg("json")
        .arg("--yes")
        .arg("pin")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["updates"][0]["action"], "actions/checkout");
}

#[test]
fn test_cli_pin_without_terminal_or_yes_fails() {
    let mut server = mockito::Server::new();
    let _mock = server
        .mock("GET", "/repos/actions/checkout/commits/v3")
        .with_status(200)
        .with_body(format!(r#"{{"sha":"{SHA}"}}"#))
        .create();
    let (dir, wf) = workflow("uses: actions/checkout@v3\n");

    // stdin is not a terminal under the test harness.
    pinner(dir.path())
        .env("PINNER_GITHUB_URL", server.url())
        .arg("-w")
        .arg(&wf)
        .arg("pin")
        .write_stdin("")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--yes"));
    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        "uses: actions/checkout@v3\n"
    );
}

#[test]
fn test_cli_quiet_verbose_conflict_binary() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--quiet")
        .arg("--verbose")
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "the argument '--quiet' cannot be used with '--verbose'",
        ));
}

#[test]
fn test_cli_oci_username_requires_password_binary() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--oci-username")
        .arg("foo")
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "the following required arguments were not provided:\n  --oci-password <OCI_PASSWORD>",
        ));
}

#[test]
fn test_cli_json_removed_binary() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--json")
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unexpected argument '--json' found",
        ));
}

#[test]
fn test_cli_unhandled_error_styling() {
    let dir = tempdir().unwrap();
    // A missing path is a top-level error: exit status 2, with an error and a hint.
    pinner(dir.path())
        .arg("--workflows")
        .arg("non_existent_directory_for_test")
        .arg("verify")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("error:"))
        .stderr(predicate::str::contains(
            "Path not found: non_existent_directory_for_test",
        ))
        .stderr(predicate::str::contains("hint:"))
        .stderr(predicate::str::contains("specified path exists"));
}

#[test]
fn test_cli_offline_error_hint() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .env("PINNER_OFFLINE", "true")
        .arg("scan")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Cannot run scan in offline mode"))
        .stderr(predicate::str::contains("offline = true"));
}

#[test]
fn test_cli_no_ci_configuration_hint() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains("No CI configuration found"));

    // Naming a default path explicitly does not suggest passing `-w`.
    pinner(dir.path())
        .arg("-w")
        .arg(".github/workflows")
        .arg("verify")
        .assert()
        .failure()
        .stderr(predicate::str::contains("specified path exists"))
        .stderr(predicate::str::contains("No CI configuration found").not());
}

#[test]
fn test_cli_set_with_tag() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    pinner(dir.path())
        .arg("--workflows")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg(SHA)
        .arg("--tag")
        .arg("v4.5.6")
        .assert()
        .success();

    let content = fs::read_to_string(&wf).unwrap();
    assert!(content.contains(&format!("actions/checkout@{SHA} # v4.5.6")));
}

#[test]
fn test_cli_set_overlapping_workflow_paths() {
    let (dir, wf) = workflow("uses: actions/checkout@v3\n");
    // The directory and a file inside it both name ci.yml; it must be patched once.
    pinner(dir.path())
        .arg("-w")
        .arg(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg(SHA)
        .assert()
        .success();

    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        format!("uses: actions/checkout@{SHA} # v3\n")
    );
}

#[test]
fn test_cli_set_rejects_invalid_hash() {
    let (dir, wf) = workflow("uses: actions/checkout@v3\n");
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg("not a sha!")
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a full commit SHA"));

    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        "uses: actions/checkout@v3\n"
    );
}

#[test]
fn test_cli_set_unknown_action_fails() {
    let (dir, wf) = workflow("uses: actions/checkout@v3\n");
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/nope")
        .arg(SHA)
        .assert()
        .failure()
        .stderr(predicate::str::contains("No occurrences of actions/nope"));
}

#[test]
fn test_cli_verify_format_markdown() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    pinner(dir.path())
        .arg("--workflows")
        .arg(&wf)
        .arg("--format")
        .arg("markdown")
        .arg("verify")
        .assert()
        .failure()
        .stdout(predicate::str::contains("## Pinner Verification Report"))
        .stdout(predicate::str::contains(
            "| ❌ | `actions/checkout` | `v3` |",
        ));
}

#[test]
fn test_cli_verify_formats_github_junit_json() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");

    pinner(dir.path())
        .args(["--format", "github", "-w"])
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("::error file="));

    pinner(dir.path())
        .args(["--format", "junit", "-w"])
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("<testsuite"))
        .stdout(predicate::str::contains("<failure"));

    let out = pinner(dir.path())
        .args(["--format", "json", "-w"])
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["unpinned"][0]["action"], "actions/checkout");
}

#[test]
fn test_cli_config_file_is_merged_with_flags() {
    let (dir, wf) = workflow(&format!("uses: actions/checkout@{SHA}"));
    // `strict = true` from the config makes an unvetted (but pinned) action fail...
    fs::write(dir.path().join(".pinner.toml"), "strict = true\n").unwrap();
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not vetted"));

    // ...and --no-strict on the command line overrides it.
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("verify")
        .arg("--no-strict")
        .assert()
        .success();
}

#[test]
fn test_cli_invalid_config_fails() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    fs::write(dir.path().join(".pinner.toml"), "compromised = [").unwrap();
    pinner(dir.path())
        .arg("--workflows")
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Config error"))
        .stderr(predicate::str::contains(".pinner.toml"));
}

#[test]
fn test_cli_unknown_config_key_fails() {
    let (dir, wf) = workflow("uses: actions/checkout@v3");
    fs::write(dir.path().join(".pinner.toml"), "stict = true\n").unwrap();
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("verify")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("stict"));
}

#[test]
fn test_cli_init_yes() {
    let dir = tempdir().unwrap();
    pinner(dir.path())
        .arg("--yes")
        .arg("init")
        .assert()
        .success();
    let content = fs::read_to_string(dir.path().join(".pinner.toml")).unwrap();
    assert!(content.contains("vetted = ["));

    // The generated file is a valid configuration for the next run.
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, format!("uses: actions/checkout@{SHA}")).unwrap();
    pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("verify")
        .assert()
        .success();
}

#[test]
fn test_cli_export_sbom() {
    let (dir, wf) = workflow(&format!(
        "steps:\n  - uses: actions/checkout@{SHA}\n  - uses: docker://alpine:3.20\n  - uses: actions/checkout@{SHA} # again\n"
    ));
    let out = pinner(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("export-sbom")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let sbom: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(sbom["bomFormat"], "CycloneDX");
    assert_eq!(sbom["version"], 1);
    let purls: Vec<&str> = sbom["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["purl"].as_str().unwrap())
        .collect();
    assert_eq!(
        purls,
        vec![
            format!("pkg:github/actions/checkout@{SHA}").as_str(),
            "pkg:oci/alpine?repository_url=docker.io%2Flibrary%2Falpine&tag=3.20",
        ]
    );
}

/// Mocks OSV: no commit has advisories (as is the case for real GitHub Actions
/// advisories), and the package `name` has the given ones.
fn osv_server(name: &str, advisories: &str) -> mockito::ServerGuard {
    let mut server = mockito::Server::new();
    server
        .mock("POST", "/")
        .match_body(mockito::Matcher::Regex(r#""commit""#.to_string()))
        .with_body("{}")
        .create();
    server
        .mock("POST", "/")
        .match_body(mockito::Matcher::JsonString(format!(
            r#"{{"package":{{"ecosystem":"GitHub Actions","name":"{name}"}}}}"#
        )))
        .with_body(advisories)
        .create();
    server
}

fn mock_tags(name: &str, body: &str) -> mockito::ServerGuard {
    let mut server = mockito::Server::new();
    server
        .mock("GET", format!("/repos/{name}/tags?per_page=100").as_str())
        .with_body(body)
        .create();
    server
}

/// Runs `verify --check-osv` on a workflow using `reference`.
fn verify_osv(
    reference: &str,
    osv: &mockito::ServerGuard,
    github: &mockito::ServerGuard,
) -> assert_cmd::assert::Assert {
    let (dir, wf) = workflow(&format!("steps:\n  - uses: {reference}\n"));
    pinner(dir.path())
        .env("PINNER_OSV_URL", osv.url())
        .env("PINNER_GITHUB_URL", github.url())
        .arg("-w")
        .arg(&wf)
        .args(["verify", "--check-osv"])
        .assert()
}

#[test]
fn test_cli_verify_osv_finds_hijacked_action() {
    // The commit every tj-actions/changed-files tag pointed to in CVE-2025-30066.
    let sha = "0e58ed8671d6b60d0890c21b07f8835ace038e67";
    let osv = osv_server(
        "tj-actions/changed-files",
        r#"{"vulns":[{"id":"GHSA-mrrh-fwg8-r2c3","database_specific":{"cwe_ids":["CWE-506"]},
            "affected":[{"package":{"ecosystem":"GitHub Actions","name":"tj-actions/changed-files"},
            "ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"0"},{"fixed":"46.0.1"}]}]}]}]}"#,
    );
    let github = mock_tags("tj-actions/changed-files", "[]");
    for comment in ["v45.0.7", "v45"] {
        verify_osv(
            &format!("tj-actions/changed-files@{sha} # {comment}"),
            &osv,
            &github,
        )
        .code(1)
        .stderr(predicate::str::contains("compromised"))
        .stderr(predicate::str::contains("GHSA-mrrh-fwg8-r2c3"));
    }
}

#[test]
fn test_cli_verify_osv_uses_release_tag_of_commit() {
    let osv = osv_server(
        "actions/download-artifact",
        r#"{"vulns":[{"id":"GHSA-cxww-7g56-2vh6","database_specific":{"cwe_ids":["CWE-22"]},
            "affected":[{"package":{"ecosystem":"GitHub Actions","name":"actions/download-artifact"},
            "ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"4.0.0"},{"fixed":"4.1.3"}]}]}]}]}"#,
    );
    let reference = format!("actions/download-artifact@{SHA} # v4");
    let tagged = |tag: &str| {
        mock_tags(
            "actions/download-artifact",
            &format!(
                r#"[{{"name":"v4","commit":{{"sha":"{SHA}"}}}},{{"name":"{tag}","commit":{{"sha":"{SHA}"}}}}]"#
            ),
        )
    };
    verify_osv(&reference, &osv, &tagged("v4.3.0")).success();
    verify_osv(&reference, &osv, &tagged("v4.1.0"))
        .code(1)
        .stderr(predicate::str::contains("vulnerable"));

    // `v4` spans affected and fixed releases: undecided, so it cannot pass.
    let untagged = mock_tags("actions/download-artifact", "[]");
    verify_osv(&reference, &osv, &untagged)
        .code(1)
        .stderr(predicate::str::contains("cannot tell whether GHSA-cxww"))
        .stderr(predicate::str::contains("could not be completed"));
}

#[test]
fn test_cli_gitlab_includes_verify_pin_verify() {
    let mut gitlab = mockito::Server::new();
    gitlab
        .mock(
            "GET",
            "/api/v4/projects/group%2Fproject/repository/tags?per_page=100",
        )
        .with_body(r#"[{"name":"1.4.2"},{"name":"1.10.0"},{"name":"2.0.0-rc.1"}]"#)
        .create();
    gitlab
        .mock(
            "GET",
            "/api/v4/projects/group%2Fproject/repository/commits/1.10.0",
        )
        .with_body(format!(r#"{{"id":"{SHA}"}}"#))
        .create();

    let dir = tempdir().unwrap();
    let ci = dir.path().join(".gitlab-ci.yml");
    let run = |args: &[&str]| {
        pinner(dir.path())
            .env("PINNER_GITLAB_URL", gitlab.url())
            .args(args)
            .assert()
    };

    fs::write(
        &ci,
        "include:\n  - component: $CI_SERVER_FQDN/group/project/lint@~latest\n    inputs: {stage: test}\n",
    )
    .unwrap();
    run(&["verify"]).code(1);
    run(&["--yes", "pin"]).success();
    assert_eq!(
        fs::read_to_string(&ci).unwrap(),
        format!("include:\n  - component: $CI_SERVER_FQDN/group/project/lint@{SHA} # 1.10.0\n    inputs: {{stage: test}}\n")
    );
    run(&["verify"]).success();

    // These are reported, but `pin` and `set` never write a broken include.
    let floating = "include:\n  - project: group/project\n    file: /a.yml\n  - remote: https://example.com/a.yml\n";
    fs::write(&ci, floating).unwrap();
    run(&["verify"])
        .code(1)
        .stderr(predicate::str::contains("group/project@HEAD"));
    run(&["--yes", "pin"])
        .success()
        .stderr(predicate::str::contains("a `ref:` with a commit SHA"))
        .stderr(predicate::str::contains("an `integrity:` hash"));
    run(&["--yes", "set", "group/project", SHA])
        .code(2)
        .stderr(predicate::str::contains("no version to replace"));
    assert_eq!(fs::read_to_string(&ci).unwrap(), floating);
}
