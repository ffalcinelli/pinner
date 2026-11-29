use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn test_cli_help() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--help");
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("pinner [OPTIONS] <COMMAND>"));
}

#[test]
fn test_cli_version() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--version");
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("pinner"));
}

#[test]
fn test_cli_verify_failure() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("verify");
    // Exit status 1: the workflows fail verification.
    cmd.assert()
        .code(1)
        .stderr(predicate::str::contains("Verification failed"));
}

#[test]
fn test_cli_verify_failure_quiet_still_says_why() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir.path())
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("--quiet")
        .arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("verify");
    cmd.assert()
        .code(1)
        .stderr(predicate::str::contains("Verification failed"));
}

#[test]
fn test_cli_verify_success() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(
        &wf,
        "uses: actions/checkout@a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("verify");
    cmd.assert().success();
}

#[test]
fn test_cli_env_override() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    // Use a non-existent URL to force a failure that confirms the env var is read
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.env("PINNER_GITHUB_URL", "http://invalid-url-pinner-test")
        .env("PINNER_NO_CACHE", "true")
        .arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("--yes")
        .arg("pin");

    // It should try to reach the invalid URL and print a warning about failed requests
    cmd.assert()
        .success()
        .stderr(predicate::str::contains("Request failed"));
}

#[test]
fn test_cli_quiet_verbose_conflict_binary() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--quiet").arg("--verbose").arg("verify");
    cmd.assert().failure().stderr(predicate::str::contains(
        "the argument '--quiet' cannot be used with '--verbose'",
    ));
}

#[test]
fn test_cli_oci_username_requires_password_binary() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--oci-username").arg("foo").arg("verify");
    cmd.assert().failure().stderr(predicate::str::contains(
        "the following required arguments were not provided:\n  --oci-password <OCI_PASSWORD>",
    ));
}

#[test]
fn test_cli_json_removed_binary() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--json").arg("verify");
    cmd.assert().failure().stderr(predicate::str::contains(
        "unexpected argument '--json' found",
    ));
}

#[test]
fn test_cli_unhandled_error_styling() {
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    // Pass a non-existent directory to trigger a top-level unhandled PathNotFound error
    cmd.arg("--workflows")
        .arg("non_existent_directory_for_test")
        .arg("verify");

    // We expect it to fail and print our stylized error and hint.
    // Note that colored output might include ANSI escape codes, or it might be stripped
    // by assert_cmd depending on the environment. We check for the presence of the
    // lowercase "error:" and "hint:" prefixes and the messages.
    // Exit status 2: pinner itself could not run.
    cmd.assert()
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
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir.path())
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        .env("PINNER_OFFLINE", "true")
        .arg("scan");

    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("Cannot run scan in offline mode"))
        .stderr(predicate::str::contains("offline = true"));
}

#[test]
fn test_cli_no_ci_configuration_hint() {
    let dir = tempdir().unwrap();
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir.path())
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("verify");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("No CI configuration found"));

    // Naming a default path explicitly does not suggest passing `-w`.
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir.path())
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("-w")
        .arg(".github/workflows")
        .arg("verify");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("specified path exists"))
        .stderr(predicate::str::contains("No CI configuration found").not());
}

#[test]
fn test_cli_set_with_tag() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg("8f4b7f84864484a7bf31766abe9204da3cbe65b3")
        .arg("--tag")
        .arg("v4.5.6");
    cmd.assert().success();

    let content = fs::read_to_string(&wf).unwrap();
    assert!(content.contains("actions/checkout@8f4b7f84864484a7bf31766abe9204da3cbe65b3 # v4.5.6"));
}

#[test]
fn test_cli_set_overlapping_workflow_paths() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3\n").unwrap();

    // The directory and a file inside it both name ci.yml; it must be patched once.
    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("-w")
        .arg(dir.path())
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg("8f4b7f84864484a7bf31766abe9204da3cbe65b3");
    cmd.assert().success();

    let content = fs::read_to_string(&wf).unwrap();
    assert_eq!(
        content,
        "uses: actions/checkout@8f4b7f84864484a7bf31766abe9204da3cbe65b3 # v3\n"
    );
}

#[test]
fn test_cli_set_rejects_invalid_hash() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3\n").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/checkout")
        .arg("not a sha!");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("not a full commit SHA"));

    assert_eq!(
        fs::read_to_string(&wf).unwrap(),
        "uses: actions/checkout@v3\n"
    );
}

#[test]
fn test_cli_set_unknown_action_fails() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3\n").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("-w")
        .arg(&wf)
        .arg("--yes")
        .arg("set")
        .arg("actions/nope")
        .arg("8f4b7f84864484a7bf31766abe9204da3cbe65b3");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("No occurrences of actions/nope"));
}

#[test]
fn test_cli_verify_format_markdown() {
    let dir = tempdir().unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("--format")
        .arg("markdown")
        .arg("verify");
    cmd.assert()
        .failure()
        .stdout(predicate::str::contains("## Pinner Verification Report"))
        .stdout(predicate::str::contains(
            "| ❌ | `actions/checkout` | `v3` |",
        ));
}

#[test]
fn test_cli_invalid_config_fails() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".pinner.toml"), "compromised = [").unwrap();
    let wf = dir.path().join("ci.yml");
    fs::write(&wf, "uses: actions/checkout@v3").unwrap();

    let mut cmd = Command::cargo_bin("pinner").unwrap();
    cmd.current_dir(dir.path())
        .env("PINNER_NO_GLOBAL_CONFIG", "1")
        .arg("--workflows")
        .arg(wf.to_str().unwrap())
        .arg("verify");
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("Config error"))
        .stderr(predicate::str::contains(".pinner.toml"));
}
