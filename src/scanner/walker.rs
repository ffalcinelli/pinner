use crate::core::UpdateTask;
use crate::error::PinnerError;
use crate::scanner::parser::find_tasks;
use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use tree_sitter::Parser as TSParser;

thread_local! {
    static PARSER: std::cell::RefCell<TSParser> = std::cell::RefCell::new({
        let mut parser = TSParser::new();
        parser.set_language(&tree_sitter_yaml::LANGUAGE.into()).expect("Failed to load YAML grammar");
        parser
    });
}

/// The `Scanner` is responsible for finding all CI/CD workflow files in a given set of paths.
///
/// It handles recursive directory traversal, filtering for relevant file extensions (.yml, .yaml),
/// and applying ignore patterns. Parsing is performed concurrently using `rayon`.
pub struct Scanner {
    /// A list of patterns to ignore during scanning.
    pub ignore_list: Vec<String>,
}

impl Scanner {
    /// Creates a new `Scanner` with the given ignore list.
    pub fn new(ignore_list: Vec<String>) -> Self {
        Self { ignore_list }
    }

    /// Recursively collects all update tasks from the provided paths.
    ///
    /// This method:
    /// 1. Walks the file system for each path in `paths`.
    /// 2. Filters for YAML files while respecting the `ignore_list`.
    /// 3. Parses each file's AST and identifies dependencies concurrently.
    ///
    /// Returns a tuple containing the list of all tasks found and a map of file contents
    /// for later patching.
    pub async fn collect_tasks(
        &self,
        paths: &[PathBuf],
    ) -> Result<(Vec<UpdateTask>, HashMap<PathBuf, String>), PinnerError> {
        let mut all_paths = Vec::new();
        // Canonical paths already queued, so overlapping inputs (e.g. a directory and a
        // file inside it, or `wf` and `./wf`) never yield the same file twice.
        let mut seen = HashSet::new();

        for path in paths {
            if !path.exists() {
                return Err(PinnerError::PathNotFound(path.display().to_string()));
            }

            // Configure the directory walker with our ignore patterns.
            let mut override_builder = OverrideBuilder::new(path);
            for ignore_pattern in &self.ignore_list {
                // If the pattern doesn't start with '!', we treat it as an exclusion
                let pattern = if ignore_pattern.starts_with('!') {
                    ignore_pattern.clone()
                } else {
                    format!("!{}", ignore_pattern)
                };
                override_builder
                    .add(&pattern)
                    .map_err(|e| PinnerError::Parse(format!("Invalid ignore pattern: {}", e)))?;
            }

            let overrides = override_builder
                .build()
                .map_err(|e| PinnerError::Parse(format!("Failed to build overrides: {}", e)))?;

            // Walk the directory and collect paths to YAML files.
            // Sorted traversal keeps tasks, reports and diffs in a stable order.
            //
            // Hidden entries are included: CI configuration lives in `.github/`,
            // `.gitlab-ci.yml`, `.circleci/`, …, which the default hidden-file filter
            // would skip whenever a parent directory is passed (e.g. `-w .`).
            for entry in WalkBuilder::new(path)
                .hidden(false)
                .filter_entry(|e| e.file_name() != ".git")
                .overrides(overrides)
                .sort_by_file_name(|a, b| a.cmp(b))
                .build()
            {
                let entry = entry?;
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
                    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                    if seen.insert(canonical) {
                        all_paths.push(path.to_path_buf());
                    }
                }
            }
        }

        let ignore_list = self.ignore_list.clone();

        // Perform parsing in a blocking task to avoid stalling the async executor.
        // We use rayon for data-parallelism across all identified files.
        let results = tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            type CollectResult = Result<(Vec<UpdateTask>, (PathBuf, String)), PinnerError>;
            let results: Vec<CollectResult> = all_paths
                .into_par_iter()
                .map(|path| {
                    let content = fs::read_to_string(&path)?;

                    // Use thread-local parsers to avoid repeated initialization and ensure thread safety.
                    let tree = PARSER
                        .with(|parser| {
                            let mut parser = parser.borrow_mut();
                            parser.reset();
                            parser.parse(&content, None)
                        })
                        .ok_or_else(|| {
                            PinnerError::Parse(format!("Failed to parse {}", path.display()))
                        })?;

                    let tasks =
                        find_tasks(&path, tree.root_node(), content.as_bytes(), &ignore_list)?;
                    Ok((tasks, (path, content)))
                })
                .collect();
            results
        })
        .await
        .unwrap_or_else(|e| vec![Err(PinnerError::Io(std::io::Error::other(e.to_string())))]);

        let mut final_tasks = Vec::new();
        let mut final_file_contents = HashMap::new();

        for res in results {
            let (tasks, (path, content)) = res?;
            final_tasks.extend(tasks);
            final_file_contents.insert(path, content);
        }

        Ok((final_tasks, final_file_contents))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_scanner_collect_tasks() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "actions/checkout");
        assert!(contents.contains_key(&wf));
    }

    #[tokio::test]
    async fn test_scanner_finds_hidden_ci_dirs_under_explicit_root() {
        let dir = tempdir().unwrap();
        let wf_dir = dir.path().join(".github").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(
            wf_dir.join("ci.yml"),
            "steps:\n  - uses: actions/checkout@v3\n",
        )
        .unwrap();
        fs::write(dir.path().join(".gitlab-ci.yml"), "image: alpine:3\n").unwrap();
        // Files inside .git are never scanned.
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git").join("x.yml"), "image: busybox:1\n").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        let mut names: Vec<_> = tasks.iter().map(|t| t.action.0.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["actions/checkout", "alpine"]);
    }

    #[tokio::test]
    async fn test_scanner_ignore() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3\nuses: ignore/me@v1").unwrap();

        let scanner = Scanner::new(vec!["ignore/me".to_string()]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "actions/checkout");
    }

    #[tokio::test]
    async fn test_scanner_overlapping_paths_scanned_once() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let dotted = dir.path().join(".");
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf(), wf.clone(), dotted])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(contents.len(), 1);
        assert!(contents.contains_key(&wf));
    }

    #[tokio::test]
    async fn test_scanner_sorted_order() {
        let dir = tempdir().unwrap();
        for name in ["c.yml", "a.yml", "b.yml"] {
            fs::write(dir.path().join(name), "uses: actions/checkout@v3").unwrap();
        }

        let scanner = Scanner::new(vec![]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        let names: Vec<_> = tasks
            .iter()
            .map(|t| t.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["a.yml", "b.yml", "c.yml"]);
    }

    #[tokio::test]
    async fn test_scanner_path_not_found() {
        let scanner = Scanner::new(vec![]);
        let res = scanner
            .collect_tasks(&[PathBuf::from("/non/existent/path/999")])
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_scanner_recursive_traversal() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let wf1 = dir.path().join("wf1.yml");
        let wf2 = subdir.join("wf2.yaml");
        fs::write(&wf1, "uses: a/b@v1").unwrap();
        fs::write(&wf2, "uses: c/d@v2").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 2);
        assert!(contents.contains_key(&wf1));
        assert!(contents.contains_key(&wf2));
    }

    #[tokio::test]
    async fn test_scanner_complex_ignore() {
        let dir = tempdir().unwrap();
        let wf1 = dir.path().join("keep.yml");
        let wf2 = dir.path().join("ignore.yml");
        fs::write(&wf1, "uses: a/b@v1").unwrap();
        fs::write(&wf2, "uses: c/d@v2").unwrap();

        // Test ignoring by filename
        let scanner = Scanner::new(vec!["ignore.yml".to_string()]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "a/b");
    }
}
