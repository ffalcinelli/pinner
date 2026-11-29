use crate::cli::OutputFormat;
use crate::core::UpdateResult;
use colored::Colorize;
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use std::fmt::Write;

/// Represents the summary of updates in JSON format.
#[derive(Serialize)]
pub struct JsonOutput<'a> {
    /// List of all successful updates.
    pub updates: &'a [UpdateResult],
}

/// Security status of a hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashSecurityStatus {
    /// Hash is explicitly vetted/trusted.
    Vetted,
    /// Hash is explicitly marked as compromised.
    Compromised,
    /// Hash is not checked/verified yet.
    NotChecked,
}

/// Helper to generate visual security labels.
pub fn format_security_status(status: HashSecurityStatus, show: bool) -> String {
    if !show {
        return String::new();
    }
    match status {
        HashSecurityStatus::Vetted => format!("{}", " [✓ vetted]".green().bold()),
        HashSecurityStatus::Compromised => format!("{}", " [✗ compromised]".red().bold()),
        HashSecurityStatus::NotChecked => format!("{}", " [? not checked]".yellow()),
    }
}

/// The `Formatter` is responsible for generating human-readable and machine-readable output.
///
/// It handles:
/// - Line-by-line diffs (using `similar`).
/// - Inline (word-level) diffs for more surgical feedback.
/// - JSON and Markdown summary reports.
pub struct Formatter {
    /// The desired output format (Text, JSON, Markdown).
    pub format: OutputFormat,
    /// If true, suppresses most console output.
    pub quiet: bool,
    /// Vetted dependency hashes or references.
    pub vetted: Vec<String>,
    /// Compromised dependency hashes or references.
    pub compromised: Vec<String>,
    /// Show visual security feedback.
    pub show_security_feedback: bool,
}

impl Formatter {
    /// Creates a new `Formatter`.
    pub fn new(
        format: OutputFormat,
        quiet: bool,
        vetted: Vec<String>,
        compromised: Vec<String>,
        show_security_feedback: bool,
    ) -> Self {
        Self {
            format,
            quiet,
            vetted,
            compromised,
            show_security_feedback,
        }
    }

    /// Helper to check security status of a hash.
    pub fn check_hash_security(&self, action: &str, hash: &str) -> HashSecurityStatus {
        self.check_ref_security(action, None, hash)
    }

    /// Security status of the reference an update writes, checked like `verify`
    /// does: images also match `name:tag@digest` entries, using the tag the image
    /// is written with (inline) or tracks (its version comment).
    pub fn result_security(&self, res: &UpdateResult) -> HashSecurityStatus {
        let tag = if res.task.is_image() {
            res.task.image_tag.as_deref().or(res
                .new_tag
                .as_deref()
                .filter(|t| !crate::core::is_hash_ref(t)))
        } else {
            None
        };
        self.check_ref_security(&res.action.to_string(), tag, &res.new_sha.to_string())
    }

    /// Checks a pinned reference against the `compromised` and `vetted` lists.
    ///
    /// An entry matches the bare hash or `name@hash` (with or without `docker://` and
    /// the `sha256:` prefix); for `name:tag@digest` images, `name:tag@digest` matches
    /// too. A bare name in `compromised` flags every hash of that dependency, but a
    /// bare name in `vetted` vets nothing: vetting applies to reviewed hashes only.
    pub fn check_ref_security(
        &self,
        action: &str,
        image_tag: Option<&str>,
        hash: &str,
    ) -> HashSecurityStatus {
        let clean_action = action.trim_start_matches("docker://");
        let hash_bare = hash.strip_prefix("sha256:").unwrap_or(hash);
        let names: Vec<String> = [
            Some(clean_action.to_string()),
            image_tag.map(|t| format!("{}:{}", clean_action, t)),
        ]
        .into_iter()
        .flatten()
        .collect();

        let matches_ref = |item: &str| {
            let item = item.trim().trim_start_matches("docker://");
            let item_bare = item.strip_prefix("sha256:").unwrap_or(item);
            if item == hash || item_bare == hash_bare {
                return true;
            }
            match item.rsplit_once('@') {
                Some((name, h)) => {
                    let h = h.strip_prefix("sha256:").unwrap_or(h);
                    h == hash_bare && names.iter().any(|n| n == name)
                }
                None => false,
            }
        };
        let names_dependency = |item: &str| {
            let item = item.trim().trim_start_matches("docker://");
            item == clean_action
        };

        if self
            .compromised
            .iter()
            .any(|i| matches_ref(i) || names_dependency(i))
        {
            HashSecurityStatus::Compromised
        } else if self.vetted.iter().any(|i| matches_ref(i)) {
            HashSecurityStatus::Vetted
        } else {
            HashSecurityStatus::NotChecked
        }
    }

    /// Generates a standard line-based diff between two strings.
    pub fn format_diff(&self, old: &str, new: &str, results: &[UpdateResult]) -> String {
        let mut out = String::new();
        let diff = TextDiff::from_lines(old, new);
        for change in diff.iter_all_changes() {
            let sign = match change.tag() {
                ChangeTag::Delete => "-".red(),
                ChangeTag::Insert => "+".green(),
                ChangeTag::Equal => " ".normal(),
            };
            let mut line_str = change.to_string();
            if change.tag() == ChangeTag::Insert {
                for res in results {
                    let sha_str = res.new_sha.to_string();
                    if line_str.contains(&sha_str) {
                        let status = self.result_security(res);
                        let status_str =
                            format_security_status(status, self.show_security_feedback);
                        let trimmed_len = line_str.trim_end().len();
                        let newline = &line_str[trimmed_len..];
                        if !status_str.is_empty() {
                            line_str =
                                format!("{}{}{}", &line_str[..trimmed_len], status_str, newline);
                        }
                        break;
                    }
                }
            }
            write!(out, "{}{}", sign, line_str).unwrap();
        }
        out
    }

    /// Generates a word-level inline diff for a single change.
    ///
    /// This is particularly useful for showing exactly which part of a URI or hash changed.
    pub fn format_inline_diff(&self, old: &str, new: &str, status: HashSecurityStatus) -> String {
        let mut out = String::new();
        let old_trimmed = old.trim();
        let new_trimmed = new.trim();
        // Use word-level diffing for high granularity.
        let diff = TextDiff::from_words(old_trimmed, new_trimmed);

        // First line: removals
        write!(out, "  {} ", "-".red()).unwrap();
        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Delete => write!(out, "{}", change.value().red()).unwrap(),
                ChangeTag::Equal => write!(out, "{}", change.value().dimmed()).unwrap(),
                ChangeTag::Insert => {}
            }
        }
        out.push('\n');

        // Second line: additions
        write!(out, "  {} ", "+".green()).unwrap();
        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Insert => write!(out, "{}", change.value().green().bold()).unwrap(),
                ChangeTag::Equal => write!(out, "{}", change.value().yellow()).unwrap(),
                ChangeTag::Delete => {}
            }
        }
        let status_str = format_security_status(status, self.show_security_feedback);
        out.push_str(&status_str);
        out.push('\n');
        out
    }

    /// Prints a summary of all updates in the configured format.
    pub fn print_results(&self, results: &[UpdateResult]) -> Result<(), crate::error::PinnerError> {
        match self.format {
            OutputFormat::Json => {
                let output = JsonOutput { updates: results };
                // Fails for paths that are not valid UTF-8.
                let json = serde_json::to_string_pretty(&output).map_err(|e| {
                    crate::error::PinnerError::Api(format!(
                        "Failed to serialize JSON output: {}",
                        e
                    ))
                })?;
                println!("{}", json);
            }
            OutputFormat::Markdown => {
                println!("\n# Pinner Update Summary\n");
                println!("| File | Action | Old Ref | New SHA |");
                println!("|------|--------|---------|---------|");
                for res in results {
                    println!(
                        "| `{}` | `{}` | `{}` | `{}` |",
                        res.path.display(),
                        res.action,
                        res.old_tag.as_deref().unwrap_or("-"),
                        res.new_sha
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::OutputFormat;
    use crate::core::{DependencyRef, UpdateTask};
    use std::path::PathBuf;

    #[test]
    fn test_format_diff() {
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec!["hash3".to_string()],
            vec![],
            true,
        );
        let old = "line1\nuses: actions/checkout@v2\n";
        let new = "line1\nuses: actions/checkout@hash3\n";

        let res = UpdateResult {
            task: UpdateTask::default(),
            action: "actions/checkout".into(),
            path: PathBuf::from("f.yml"),
            old_tag: Some("v2".to_string()),
            new_sha: DependencyRef::GitSha("hash3".to_string()),
            new_tag: Some("v2".to_string()),
        };

        let diff = formatter.format_diff(old, new, &[res]);
        assert!(diff.contains("uses: actions/checkout@v2"));
        assert!(diff.contains("uses: actions/checkout@hash3"));
        assert!(diff.contains("[✓ vetted]"));
    }

    #[test]
    fn test_format_inline_diff() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let old = "actions/checkout@v2";
        let new = "actions/checkout@hash";
        let diff = formatter.format_inline_diff(old, new, HashSecurityStatus::NotChecked);
        assert!(diff.contains("-"));
        assert!(diff.contains("+"));
        assert!(diff.contains("v2"));
        assert!(diff.contains("hash"));
        assert!(diff.contains("[? not checked]"));
    }

    #[test]
    fn test_name_only_entries_flag_but_never_vet() {
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec!["actions/checkout".to_string()],
            vec!["evil/action".to_string()],
            true,
        );
        // A vetted name alone does not vet arbitrary hashes...
        assert_eq!(
            formatter.check_hash_security("actions/checkout", "any_hash"),
            HashSecurityStatus::NotChecked
        );
        // ...but a compromised name flags every hash of that dependency.
        assert_eq!(
            formatter.check_hash_security("evil/action", "any_hash"),
            HashSecurityStatus::Compromised
        );
    }

    #[test]
    fn test_result_security_uses_the_image_tag_like_verify() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec![format!("alpine:3.20@{}", digest)],
            vec![],
            true,
        );
        let res = UpdateResult {
            task: UpdateTask {
                key: "image".to_string(),
                ..Default::default()
            },
            action: "alpine".into(),
            path: "ci.yml".into(),
            old_tag: Some("3.20".to_string()),
            new_sha: DependencyRef::from(digest.clone()),
            new_tag: Some("3.20".to_string()),
        };
        assert_eq!(formatter.result_security(&res), HashSecurityStatus::Vetted);
    }

    #[test]
    fn test_check_ref_security_matches_tagged_image_entries() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec![format!("alpine:3.20@{}", digest)],
            vec![],
            true,
        );
        assert_eq!(
            formatter.check_ref_security("alpine", Some("3.20"), &digest),
            HashSecurityStatus::Vetted
        );
        assert_eq!(
            formatter.check_ref_security("docker://alpine", Some("3.20"), &digest),
            HashSecurityStatus::Vetted
        );
        // The entry names a different tag than the one in the file.
        assert_eq!(
            formatter.check_ref_security("alpine", Some("3.19"), &digest),
            HashSecurityStatus::NotChecked
        );
        // Another image with the same digest is not vetted by this entry.
        assert_eq!(
            formatter.check_ref_security("busybox", None, &digest),
            HashSecurityStatus::NotChecked
        );
    }

    #[test]
    fn test_check_hash_security() {
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec![
                "vetted_hash".to_string(),
                "actions/checkout@vetted_ref_hash".to_string(),
            ],
            vec![
                "comp_hash".to_string(),
                "actions/checkout@comp_ref_hash".to_string(),
            ],
            true,
        );

        assert_eq!(
            formatter.check_hash_security("actions/checkout", "vetted_hash"),
            HashSecurityStatus::Vetted
        );
        assert_eq!(
            formatter.check_hash_security("actions/checkout", "vetted_ref_hash"),
            HashSecurityStatus::Vetted
        );
        assert_eq!(
            formatter.check_hash_security("actions/checkout", "comp_hash"),
            HashSecurityStatus::Compromised
        );
        assert_eq!(
            formatter.check_hash_security("actions/checkout", "comp_ref_hash"),
            HashSecurityStatus::Compromised
        );
        assert_eq!(
            formatter.check_hash_security("actions/checkout", "other_hash"),
            HashSecurityStatus::NotChecked
        );
    }

    #[test]
    fn test_format_diff_disabled_feedback() {
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec!["hash3".to_string()],
            vec![],
            false,
        );
        let old = "line1\nuses: actions/checkout@v2\n";
        let new = "line1\nuses: actions/checkout@hash3\n";

        let res = UpdateResult {
            task: UpdateTask::default(),
            action: "actions/checkout".into(),
            path: PathBuf::from("f.yml"),
            old_tag: Some("v2".to_string()),
            new_sha: DependencyRef::GitSha("hash3".to_string()),
            new_tag: Some("v2".to_string()),
        };

        let diff = formatter.format_diff(old, new, &[res]);
        assert!(diff.contains("uses: actions/checkout@v2"));
        assert!(diff.contains("uses: actions/checkout@hash3"));
        assert!(!diff.contains("[✓ vetted]"));
    }

    #[test]
    fn test_format_security_status_compromised() {
        assert_eq!(
            format_security_status(HashSecurityStatus::Compromised, true),
            format!("{}", " [✗ compromised]".red().bold())
        );
    }

    #[test]
    fn test_check_hash_security_docker() {
        let formatter = Formatter::new(
            OutputFormat::Text,
            false,
            vec!["docker://alpine@sha256:vetted".to_string()],
            vec!["docker://alpine@sha256:comp".to_string()],
            true,
        );

        assert_eq!(
            formatter.check_hash_security("docker://alpine", "sha256:vetted"),
            HashSecurityStatus::Vetted
        );
        assert_eq!(
            formatter.check_hash_security("docker://alpine", "sha256:comp"),
            HashSecurityStatus::Compromised
        );
        assert_eq!(
            formatter.check_hash_security("docker://alpine", "sha256:other"),
            HashSecurityStatus::NotChecked
        );
    }

    #[test]
    fn test_print_results_json_markdown() {
        let formatter_json = Formatter::new(OutputFormat::Json, false, vec![], vec![], true);
        let formatter_md = Formatter::new(OutputFormat::Markdown, false, vec![], vec![], true);

        let res = UpdateResult {
            task: UpdateTask::default(),
            action: "actions/checkout".into(),
            path: PathBuf::from("f.yml"),
            old_tag: Some("v2".to_string()),
            new_sha: DependencyRef::GitSha("hash3".to_string()),
            new_tag: Some("v2".to_string()),
        };

        formatter_json
            .print_results(std::slice::from_ref(&res))
            .unwrap();
        formatter_md
            .print_results(std::slice::from_ref(&res))
            .unwrap();
    }

    #[test]
    fn test_json_output_serialization() {
        let res = UpdateResult {
            task: UpdateTask::default(),
            action: "actions/checkout".into(),
            path: PathBuf::from("f.yml"),
            old_tag: Some("v2".to_string()),
            new_sha: DependencyRef::GitSha("hash3".to_string()),
            new_tag: Some("v2".to_string()),
        };
        let output = JsonOutput {
            updates: std::slice::from_ref(&res),
        };
        let serialized = serde_json::to_string(&output).unwrap();
        assert!(serialized.contains("actions/checkout"));
        assert!(serialized.contains("hash3"));
        assert!(serialized.contains("f.yml"));
    }
}
