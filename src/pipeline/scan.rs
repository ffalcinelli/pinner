use crate::config::SecurityEntry;
use crate::core::{is_git_sha, is_hash_ref, is_oci_digest, DependencyRef, UpdateResult};
use crate::error::PinnerError;
use crate::patcher::formatter::HashSecurityStatus;
use crate::pipeline::init::{init_project_with_options, SetupOptions};
use crate::pipeline::Pipeline;
use crate::resolver::OsvVerdict;
use colored::Colorize;
use futures::stream::{self, StreamExt};
use std::path::PathBuf;

/// How a scanned dependency reference was classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanVerdict {
    /// No advisories, or a signed image.
    Clean,
    /// OSV reports ordinary vulnerabilities.
    Vulnerable,
    /// OSV reports a malicious/compromised release.
    Compromised,
    /// Image without a cosign signature. Reported, but never written to any list.
    Unsigned,
}

/// A reference to classify: the one in use, or its upgrade candidate.
struct ScanTarget {
    action: String,
    /// YAML key the dependency is declared under.
    key: String,
    sha: String,
    tag: Option<String>,
    /// See [`ScanEntry::candidate`].
    candidate: String,
}

/// A scanned dependency reference (the one in use, or its upgrade candidate).
struct ScanEntry {
    action: String,
    sha: String,
    /// Upgrade candidate shown in the report (`"None"` when there is none).
    candidate: String,
    /// Human-readable version, when known.
    tag: Option<String>,
    /// OSV advisories as `(id, summary)`.
    advisories: Vec<(String, String)>,
}

impl Pipeline {
    /// Scans workflows and queries OSV to identify compromised dependencies.
    ///
    /// Clean references can be added to `vetted` and compromised ones to
    /// `compromised` in `.pinner.toml` (all of them with `yes`). With `--dry-run`
    /// nothing is written. Returns [`PinnerError::VerificationFailed`] when any
    /// compromised dependency was found, after updating the configuration.
    pub async fn scan(&self, paths: &[PathBuf], yes: bool) -> Result<(), PinnerError> {
        let dry_run = self.patcher.dry_run;
        let quiet = self.patcher.formatter.quiet;
        macro_rules! say {
            ($($arg:tt)*) => { if !quiet { println!($($arg)*) } };
        }

        let config_file = existing_config_file();
        if config_file.is_none() {
            say!(
                "{} No .pinner.toml configuration found. Initializing project configuration...",
                "ℹ".blue().bold()
            );
            init_project_with_options(SetupOptions { yes, dry_run })?;
        }

        let (tasks, _) = self.scanner.collect_tasks(paths).await?;

        let mut results = Vec::new();
        let mut unpinned_tasks = Vec::new();

        for task in tasks {
            if let Some(tag) = task.current_tag.clone() {
                if is_git_sha(&tag) || is_oci_digest(&tag) {
                    results.push(UpdateResult {
                        action: task.action.clone(),
                        path: task.path.clone(),
                        old_tag: Some(tag.clone()),
                        new_sha: DependencyRef::from(tag),
                        new_tag: task.logical_tag(),
                        task,
                    });
                    continue;
                }
            }
            unpinned_tasks.push(task);
        }

        if !unpinned_tasks.is_empty() {
            let resolved = self.resolver.resolve_tasks(unpinned_tasks, true).await?;
            results.extend(resolved);
        }

        if results.is_empty() {
            say!("{}", "✔ No dependencies found to scan.".green().bold());
            return Ok(());
        }

        say!("{}", "Scanning dependencies with OSV database...".cyan());

        let concurrency = self.resolver.concurrency.max(1);

        // Pass 1: resolve upgrade candidates, so both the current reference and the
        // candidate get scanned.
        let with_candidates: Vec<_> = stream::iter(results)
            .map(|res| async move {
                let candidate = self
                    .resolver
                    .get_upgrade_candidate(&res.task)
                    .await
                    .ok()
                    .flatten();
                (res, candidate)
            })
            .buffered(concurrency)
            .collect()
            .await;

        let mut scan_targets = Vec::new();
        for (res, upgrade_cand) in with_candidates {
            let upgrade_cand_str = match &upgrade_cand {
                Some((r, Some(t))) => format!("{} # {}", r, t),
                Some((r, None)) => r.to_string(),
                None => "None".to_string(),
            };

            if let Some((cand_ref, cand_tag)) = upgrade_cand {
                let cand_sha = cand_ref.to_string();
                if cand_sha != res.new_sha.to_string() {
                    // An upgrade candidate has no candidate of its own.
                    scan_targets.push(ScanTarget {
                        action: res.action.to_string(),
                        key: res.task.key.clone(),
                        sha: cand_sha,
                        tag: cand_tag,
                        candidate: "None".to_string(),
                    });
                }
            }

            scan_targets.push(ScanTarget {
                action: res.action.to_string(),
                key: res.task.key,
                sha: res.new_sha.to_string(),
                tag: res.new_tag,
                candidate: upgrade_cand_str,
            });
        }

        // De-duplicate scan targets by (action, sha) to avoid redundant requests
        let mut seen = std::collections::HashSet::new();
        scan_targets.retain(|t| seen.insert((t.action.clone(), t.sha.clone())));

        // Pass 2: classify every target.
        let outcomes: Vec<_> = stream::iter(scan_targets)
            .map(|target| self.scan_target(target))
            .buffer_unordered(concurrency)
            .collect()
            .await;

        let mut clean_deps = Vec::new();
        let mut vulnerable_deps = Vec::new();
        let mut compromised_deps = Vec::new();
        let mut unsigned_deps = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok((ScanVerdict::Clean, entry)) => clean_deps.push(entry),
                Ok((ScanVerdict::Vulnerable, entry)) => vulnerable_deps.push(entry),
                Ok((ScanVerdict::Compromised, entry)) => compromised_deps.push(entry),
                Ok((ScanVerdict::Unsigned, entry)) => unsigned_deps.push(entry),
                Err(warning) => {
                    if !quiet {
                        eprintln!("{} {}", "warning:".yellow().bold(), warning)
                    }
                }
            }
        }

        say!("\n{}", "=== Pinner Security Scan Report ===".bold().cyan());

        if !compromised_deps.is_empty() {
            say!(
                "\n{}",
                "✗ Compromised Dependencies (Supply Chain Attacks):"
                    .red()
                    .bold()
            );
            for e in &compromised_deps {
                say!(
                    "  {}@{} is COMPROMISED! (Upgrade candidate: {})",
                    e.action.yellow(),
                    e.sha.cyan(),
                    e.candidate.magenta()
                );
                for (id, summary) in &e.advisories {
                    say!("    - {}: {}", id.red(), summary);
                }
            }
        }

        if !vulnerable_deps.is_empty() {
            say!(
                "\n{}",
                "⚠ Vulnerable Dependencies (Standard CVEs):".yellow().bold()
            );
            for e in &vulnerable_deps {
                say!(
                    "  {}@{} has known vulnerabilities: (Upgrade candidate: {})",
                    e.action.yellow(),
                    e.sha.cyan(),
                    e.candidate.magenta()
                );
                for (id, summary) in &e.advisories {
                    say!("    - {}: {}", id.magenta(), summary);
                }
            }
        }

        if !unsigned_deps.is_empty() {
            say!(
                "\n{}",
                "⚠ Unsigned Images (no cosign signature, provenance not verifiable):"
                    .yellow()
                    .bold()
            );
            for e in &unsigned_deps {
                say!(
                    "  {}@{} (Upgrade candidate: {})",
                    e.action.yellow(),
                    e.sha.cyan(),
                    e.candidate.magenta()
                );
            }
        }

        if !clean_deps.is_empty() {
            say!("\n{}", "✔ Clean Dependencies:".green().bold());
            for e in &clean_deps {
                say!(
                    "  {}@{} (Upgrade candidate: {})",
                    e.action.yellow(),
                    e.sha.cyan(),
                    e.candidate.magenta()
                );
            }
        }

        // References already listed in the merged (local + global) configuration.
        let combined_vetted = &self.patcher.formatter.vetted;
        let combined_compromised = &self.patcher.formatter.compromised;

        let compromised_count = compromised_deps.len();
        let new_entries = |deps: Vec<ScanEntry>, listed: &[String]| -> Vec<ScanEntry> {
            deps.into_iter()
                .filter(|d| {
                    let full_ref = format!("{}@{}", d.action, d.sha);
                    !listed.iter().any(|e| *e == full_ref || *e == d.sha)
                })
                .collect()
        };
        let clean_to_vet = self.choose(
            yes,
            "Select clean dependencies to add to the vetted whitelist in .pinner.toml",
            new_entries(clean_deps, combined_vetted),
        )?;
        let compromised_to_blacklist = self.choose(
            yes,
            "Select compromised dependencies to add to the compromised blacklist in .pinner.toml",
            new_entries(compromised_deps, combined_compromised),
        )?;

        if !clean_to_vet.is_empty() || !compromised_to_blacklist.is_empty() {
            // RFC 3339 in UTC with whole-second precision, e.g. `2026-01-01T00:00:00Z`.
            let now_ts = jiff::Timestamp::now()
                .strftime("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            let to_entries = |deps: Vec<ScanEntry>| -> Vec<SecurityEntry> {
                deps.into_iter()
                    .map(|d| SecurityEntry {
                        reference: format!("{}@{}", d.action, d.sha),
                        tag: d.tag,
                        timestamp: Some(now_ts.clone()),
                    })
                    .collect()
            };
            let vetted = to_entries(clean_to_vet);
            let compromised = to_entries(compromised_to_blacklist);

            match existing_config_file() {
                _ if dry_run => {
                    say!(
                        "\n{} Would update .pinner.toml (dry run):",
                        "ℹ".blue().bold()
                    );
                    print_entries(quiet, &vetted, &compromised);
                }
                Some(path) if path != ".pinner.toml" => {
                    // YAML configuration is not rewritten; show what to add instead.
                    say!(
                        "\n{} Add these entries to {} to record the scan results:",
                        "ℹ".blue().bold(),
                        path
                    );
                    print_entries(quiet, &vetted, &compromised);
                }
                _ => {
                    update_pinner_toml(&vetted, &compromised)?;
                    say!("\n{} Updated .pinner.toml", "✔".green().bold());
                }
            }
        }

        if !vulnerable_deps.is_empty() {
            say!("\n{}", "⚠ Note: Vulnerable dependencies with standard CVEs were detected. Review these carefully before manually vetting them.".yellow());
        }

        if compromised_count > 0 {
            return Err(PinnerError::VerificationFailed(format!(
                "{} compromised dependenc{} found",
                compromised_count,
                if compromised_count == 1 { "y" } else { "ies" }
            )));
        }
        Ok(())
    }

    /// Lets the user pick which entries to record (all of them with `yes`).
    fn choose(
        &self,
        yes: bool,
        prompt: &str,
        entries: Vec<ScanEntry>,
    ) -> Result<Vec<ScanEntry>, PinnerError> {
        if entries.is_empty() || yes {
            return Ok(entries);
        }
        let items: Vec<String> = entries
            .iter()
            .map(|d| format!("{}@{}", d.action, d.sha))
            .collect();
        let chosen = self.patcher.ui.select_items(prompt, &items)?;
        Ok(entries
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| chosen.contains(idx))
            .map(|(_, d)| d)
            .collect())
    }

    /// Classifies one reference the same way `verify --check-osv` does: references in
    /// the configured compromised list are compromised, commits are classified with
    /// the shared OSV assessment, and images are checked for a cosign signature. Lookup
    /// failures are returned as warning messages so the reference is neither vetted nor
    /// blacklisted on incomplete information.
    async fn scan_target(&self, target: ScanTarget) -> Result<(ScanVerdict, ScanEntry), String> {
        let ScanTarget {
            action,
            key,
            sha,
            tag,
            candidate,
        } = target;
        let mut entry = ScanEntry {
            tag: tag.filter(|t| !is_hash_ref(t)),
            action,
            sha,
            candidate,
            advisories: Vec::new(),
        };

        // A reference blacklisted in the configuration is compromised, exactly as in
        // `verify`, regardless of what OSV or the registry report.
        let listed = self
            .patcher
            .formatter
            .check_hash_security(&entry.action, &entry.sha);
        if listed == HashSecurityStatus::Compromised {
            entry.advisories.push((
                "config".to_string(),
                "Listed in the compromised list of your configuration".to_string(),
            ));
            return Ok((ScanVerdict::Compromised, entry));
        }

        if !is_git_sha(&entry.sha) {
            let image = entry
                .action
                .strip_prefix("docker://")
                .unwrap_or(&entry.action);
            return match self
                .resolver
                .registry
                .verify_provenance(image, &entry.sha)
                .await
            {
                Ok(true) => Ok((ScanVerdict::Clean, entry)),
                Ok(false) => Ok((ScanVerdict::Unsigned, entry)),
                Err(e) => Err(format!(
                    "Could not verify OCI provenance for {}@{} due to error: {}",
                    image, entry.sha, e
                )),
            };
        }

        let assessment = self
            .resolver
            .assess_dependency(
                &entry.action.as_str().into(),
                &entry.sha,
                &key,
                entry.tag.as_deref(),
            )
            .await
            .map_err(|e| {
                format!(
                    "Could not check OSV for {}@{}: {}",
                    entry.action, entry.sha, e
                )
            })?;
        entry.advisories = assessment
            .advisories
            .into_iter()
            .map(|a| (a.id, a.summary))
            .collect();
        let verdict = match assessment.verdict {
            OsvVerdict::Clean => ScanVerdict::Clean,
            OsvVerdict::Vulnerable => ScanVerdict::Vulnerable,
            OsvVerdict::Compromised => ScanVerdict::Compromised,
        };
        Ok((verdict, entry))
    }
}

/// Returns the project configuration file in use, if any.
fn existing_config_file() -> Option<&'static str> {
    [".pinner.toml", ".pinner.yaml", ".pinner.yml"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
}

fn print_entries(quiet: bool, vetted: &[SecurityEntry], compromised: &[SecurityEntry]) {
    if quiet {
        return;
    }
    for (key, list) in [("vetted", vetted), ("compromised", compromised)] {
        for e in list {
            println!("  {} += {}", key, e.reference);
        }
    }
}

/// Appends entries to the `vetted` and `compromised` arrays of `.pinner.toml`.
///
/// The file is edited in place with `toml_edit`, so comments, key order and
/// unrelated settings are kept. References already present are not added again.
fn update_pinner_toml(
    vetted: &[SecurityEntry],
    compromised: &[SecurityEntry],
) -> Result<(), PinnerError> {
    let path = std::path::Path::new(".pinner.toml");
    let content = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    let mut doc: toml_edit::DocumentMut = content
        .parse()
        .map_err(|e| PinnerError::Config(format!("Failed to parse .pinner.toml: {}", e)))?;

    append_entries(&mut doc, "vetted", vetted)?;
    append_entries(&mut doc, "compromised", compromised)?;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    use std::io::Write;
    file.write_all(doc.to_string().as_bytes())?;
    Ok(())
}

fn append_entries(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    entries: &[SecurityEntry],
) -> Result<(), PinnerError> {
    if entries.is_empty() {
        return Ok(());
    }
    let item = doc
        .entry(key)
        .or_insert_with(|| toml_edit::value(toml_edit::Array::new()));
    let array = item
        .as_array_mut()
        .ok_or_else(|| PinnerError::Config(format!("`{}` in .pinner.toml is not an array", key)))?;
    let existing: Vec<String> = array
        .iter()
        .filter_map(|v| match v {
            toml_edit::Value::String(s) => Some(s.value().clone()),
            toml_edit::Value::InlineTable(t) => t
                .get("ref")
                .or_else(|| t.get("reference"))
                .and_then(|r| r.as_str())
                .map(String::from),
            _ => None,
        })
        .collect();

    for entry in entries {
        if existing.contains(&entry.reference) {
            continue;
        }
        let mut table = toml_edit::InlineTable::new();
        table.insert("ref", entry.reference.as_str().into());
        if let Some(tag) = &entry.tag {
            table.insert("tag", tag.as_str().into());
        }
        if let Some(ts) = &entry.timestamp {
            table.insert("timestamp", ts.as_str().into());
        }
        let mut value = toml_edit::Value::InlineTable(table);
        value.decor_mut().set_prefix("\n    ");
        array.push_formatted(value);
    }
    if !array.trailing().as_str().is_some_and(|t| t.contains('\n')) {
        array.set_trailing("\n");
    }
    array.set_trailing_comma(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    // use super::*;
    use crate::cli::UpgradeStrategy;
    use crate::patcher::{Formatter, Patcher};
    use crate::pipeline::Pipeline;
    use crate::resolver::provider::MockRemoteProvider;
    use crate::resolver::registry::MockRegistryProvider;
    use crate::resolver::{OsvClient, Resolver};
    use crate::scanner::Scanner;
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::tempdir;

    fn entry(reference: &str) -> crate::config::SecurityEntry {
        crate::config::SecurityEntry {
            reference: reference.to_string(),
            tag: Some("v1".to_string()),
            timestamp: None,
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_update_pinner_toml_keeps_comments_and_dedups() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());
        let original = "# my settings\nconcurrency = 3 # keep me\n\nvetted = [\n    \"a/b@1111111111111111111111111111111111111111\",\n]\n";
        fs::write(".pinner.toml", original).unwrap();

        super::update_pinner_toml(
            &[
                entry("a/b@1111111111111111111111111111111111111111"),
                entry("c/d@2222222222222222222222222222222222222222"),
            ],
            &[entry("evil/x@3333333333333333333333333333333333333333")],
        )
        .unwrap();

        let content = fs::read_to_string(".pinner.toml").unwrap();
        assert!(content.starts_with("# my settings\nconcurrency = 3 # keep me\n"));
        assert_eq!(content.matches("a/b@1111").count(), 1, "{content}");
        let config: crate::config::Config = toml::from_str(&content).unwrap();
        assert_eq!(config.vetted.unwrap().len(), 2);
        assert_eq!(
            config.compromised.unwrap()[0].reference,
            "evil/x@3333333333333333333333333333333333333333"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan_dry_run_writes_nothing() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());
        let f = dir.path().join("f.yml");
        fs::write(&f, "").unwrap();

        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            Arc::new(OsvClient::new(None, false, Duration::from_secs(0))),
            UpgradeStrategy::Latest,
            1,
        );
        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            Arc::new(crate::patcher::ui::TestUi { response: true }),
            true,
        );
        Pipeline::new(Scanner::new(vec![]), resolver, patcher)
            .scan(std::slice::from_ref(&f), true)
            .await
            .unwrap();
        // Not even the initial .pinner.toml is created in a dry run.
        assert!(!std::path::Path::new(".pinner.toml").exists());
    }

    #[tokio::test]
    async fn test_pipeline_scan_no_deps() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(OsvClient::new(None, false, Duration::from_secs(0)));
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, false, vec![], vec![], true),
            ui,
            true,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline.scan(std::slice::from_ref(&f), true).await;

        assert!(res.is_ok());
    }
}
