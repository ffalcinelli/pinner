use crate::core::UpdateTask;
use crate::core::{is_hash_ref, CiProvider, DependencyName};
use crate::error::PinnerError;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;
use tree_sitter::{Node, Point, Query, QueryCursor, StreamingIterator};

impl CiProvider {
    /// Detects the CI provider based on the file path.
    ///
    /// This heuristic matches standard CI/CD directory structures (e.g., `.github/workflows`).
    ///
    /// Patterns match whole path components (`.github/workflows`) or whole words within
    /// a component (`k8s` matches `k8s-manifests/` but not `.tmpak8sz/`), so unrelated
    /// directory names elsewhere in the path cannot change the detected provider.
    pub fn from_path(path: &Path) -> Self {
        let components: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().to_lowercase()),
                _ => None,
            })
            .collect();
        let mappings = [
            (".github/workflows", CiProvider::GitHub),
            (".github/actions", CiProvider::GitHub),
            (".forgejo/workflows", CiProvider::Forgejo),
            (".gitea/workflows", CiProvider::Gitea),
            (".gitlab-ci", CiProvider::GitLab),
            (".gitlab", CiProvider::GitLab),
            ("bitbucket-pipelines", CiProvider::Bitbucket),
            (".circleci", CiProvider::CircleCI),
            ("azure-pipelines", CiProvider::AzureDevOps),
            ("buildspec", CiProvider::AwsCodeBuild),
            ("tekton", CiProvider::Tekton),
            ("kubernetes", CiProvider::Kubernetes),
            ("k8s", CiProvider::Kubernetes),
        ];

        for (pattern, provider) in mappings {
            let parts: Vec<&str> = pattern.split('/').collect();
            let matched = if parts.len() > 1 {
                components
                    .windows(parts.len())
                    .any(|w| w.iter().zip(&parts).all(|(c, p)| c == p))
            } else {
                components.iter().any(|c| contains_word(c, pattern))
            };
            if matched {
                return provider;
            }
        }

        // Check composite actions and common Kubernetes manifest file names
        if let Some(file_name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_lowercase())
        {
            if file_name == "action.yml" || file_name == "action.yaml" {
                return CiProvider::GitHub;
            }
            if matches!(
                file_name.trim_start_matches('.'),
                "appveyor.yml" | "appveyor.yaml"
            ) {
                return CiProvider::AppVeyor;
            }
            if file_name == "pod.yaml"
                || file_name == "pod.yml"
                || file_name == "deployment.yaml"
                || file_name == "deployment.yml"
                || file_name == "statefulset.yaml"
                || file_name == "statefulset.yml"
                || file_name == "daemonset.yaml"
                || file_name == "daemonset.yml"
                || file_name == "replicaset.yaml"
                || file_name == "replicaset.yml"
                || file_name == "job.yaml"
                || file_name == "job.yml"
                || file_name == "cronjob.yaml"
                || file_name == "cronjob.yml"
            {
                return CiProvider::Kubernetes;
            }
        }

        CiProvider::Unknown
    }

    /// Returns true if the given YAML key represents a dependency for this provider.
    ///
    /// For example, GitHub Actions uses the `uses` key, while Bitbucket Pipelines uses `pipe`.
    pub fn supports_key(&self, key: &str) -> bool {
        match self {
            CiProvider::GitHub | CiProvider::Forgejo | CiProvider::Gitea => {
                matches!(key, "uses" | "image" | "container")
            }
            CiProvider::GitLab => matches!(
                key,
                "include" | "image" | "ref" | "project" | "component" | "remote"
            ),
            CiProvider::Bitbucket => matches!(key, "pipe" | "image"),
            // CircleCI support includes Docker Images (e.g. cimg/*) and Orbs.
            CiProvider::CircleCI => matches!(key, "image" | "orbs"),
            // Azure `template:` references are local files or `file@repository-alias`
            // and are pinned through `resources.repositories`, not in place.
            CiProvider::AzureDevOps => matches!(key, "task" | "image"),
            CiProvider::AwsCodeBuild => matches!(key, "image"),
            CiProvider::Tekton => matches!(key, "bundle" | "image"),
            CiProvider::Kubernetes => matches!(key, "image"),
            CiProvider::AppVeyor => false,
            // Without a known provider, only keys that are unambiguous dependency
            // references are considered; `ref`, `task` or `template` are too generic.
            CiProvider::Unknown => {
                matches!(
                    key,
                    "uses" | "image" | "container" | "pipe" | "orbs" | "bundle"
                )
            }
        }
    }
}

/// Returns true for providers using the GitHub Actions workflow syntax.
fn is_github_like(provider: CiProvider) -> bool {
    matches!(
        provider,
        CiProvider::GitHub | CiProvider::Forgejo | CiProvider::Gitea
    )
}

/// Returns false if `key` does not declare a dependency when nested under `context`,
/// the key of the nearest enclosing mapping pair.
fn is_dependency_context(provider: CiProvider, context: Option<&str>, key: &str) -> bool {
    match context {
        // Step inputs (`with: { image: … }`) are parameters of the action, not
        // dependencies of the workflow.
        Some("with") => !is_github_like(provider),
        // `machine: { image: ubuntu-2204:current }` names a CircleCI VM image.
        Some("machine") => !(provider == CiProvider::CircleCI && key == "image"),
        // GitLab uses these keys elsewhere too, e.g. `trigger: { project: … }`.
        _ if matches!(key, "project" | "component" | "remote") => context == Some("include"),
        _ => true,
    }
}

/// Returns true if `pattern` occurs in `component` bounded on both sides by the
/// start/end of the component or by a `-`, `_` or `.` separator.
fn contains_word(component: &str, pattern: &str) -> bool {
    let is_sep = |c: char| matches!(c, '-' | '_' | '.');
    component.match_indices(pattern).any(|(i, m)| {
        let before = component[..i].chars().next_back();
        let after = component[i + m.len()..].chars().next();
        before.is_none_or(is_sep) && after.is_none_or(is_sep)
    })
}

/// Tree-sitter query to identify potential dependency nodes in YAML.
///
/// It targets common keys like `uses`, `image`, `pipe`, etc., and also captures
/// the specific structure of CircleCI Orbs. Comments are captured separately
/// to associate them with the preceding value if they appear on the same line.
static USES_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    Query::new(
        &tree_sitter_yaml::LANGUAGE.into(),
        r#"
        ; Capture standard key-value pairs where the key matches our known dependency triggers.
        ; Keys may be plain or quoted, and pairs may be in block or flow (`{ uses: x }`) style.
        (block_mapping_pair
          key: [
            (flow_node [
              (plain_scalar (string_scalar) @key)
              (double_quote_scalar) @key
              (single_quote_scalar) @key
            ])
            (plain_scalar (string_scalar) @key)
          ]
          value: (_) @value
          (#match? @key "^[\"']?(uses|pipe|image|include|project|component|remote|ref|task|template|bundle|container)[\"']?$"))

        (flow_pair
          key: (flow_node [
            (plain_scalar (string_scalar) @key)
            (double_quote_scalar) @key
            (single_quote_scalar) @key
          ])
          value: (_) @value
          (#match? @key "^[\"']?(uses|pipe|image|include|project|component|remote|ref|task|template|bundle|container)[\"']?$"))

        ; Capture CircleCI Orbs which have a nested structure: orbs -> name -> value.
        (block_mapping_pair
          key: [
            (flow_node (plain_scalar (string_scalar) @key))
            (plain_scalar (string_scalar) @key)
          ]
          (#eq? @key "orbs")
          value: (block_node
            (block_mapping
              (block_mapping_pair
                value: [
                  (flow_node (plain_scalar (string_scalar) @value))
                  (plain_scalar (string_scalar) @value)
                ]
              )
            )
          )
        )

        ; Capture comments to associate them with the value node above them.
        (comment) @comment
        "#,
    )
    .map_err(|e| format!("Failed to create tree-sitter query: {:?}", e))
});

/// Removes surrounding quotes from a string.
fn unquote(s: &str) -> String {
    let s = s.trim();
    if ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
        && s.len() >= 2
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

fn is_pair(node: &Node) -> bool {
    matches!(node.kind(), "block_mapping_pair" | "flow_pair")
}

fn is_scalar(node: &Node) -> bool {
    matches!(
        node.kind(),
        "plain_scalar" | "double_quote_scalar" | "single_quote_scalar" | "string_scalar"
    )
}

/// Returns the unquoted key of a mapping pair.
fn pair_key(pair: Node, content: &[u8]) -> Option<String> {
    let key = pair.child_by_field_name("key")?;
    Some(unquote(key.utf8_text(content).unwrap_or("")))
}

/// Returns the scalar node holding a dependency value, looking through the
/// `flow_node` wrapper and any anchor (`&name`) or tag (`!tag`).
///
/// Mappings, sequences, aliases and block scalars (`|`, `>`) are not dependency
/// strings and yield `None`, so their text is never mistaken for a reference.
fn scalar_value(node: Node) -> Option<Node> {
    if is_scalar(&node) {
        return Some(node);
    }
    if node.kind() != "flow_node" {
        return None;
    }
    let mut cursor = node.walk();
    let child = node
        .named_children(&mut cursor)
        .find(|c| !matches!(c.kind(), "anchor" | "tag"))?;
    is_scalar(&child).then_some(child)
}

/// Returns the value node of the `key` entry of a (block or flow) mapping value.
fn mapping_entry<'a>(value: Node<'a>, content: &[u8], key: &str) -> Option<Node<'a>> {
    let mut cursor = value.walk();
    let mapping = value
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "block_mapping" | "flow_mapping"))?;
    let mut cursor = mapping.walk();
    let pair = mapping
        .named_children(&mut cursor)
        .find(|c| is_pair(c) && pair_key(*c, content).as_deref() == Some(key))?;
    pair.child_by_field_name("value")
}

/// Returns the key of the nearest mapping pair enclosing `pair`.
fn parent_key(pair: Node, content: &[u8]) -> Option<String> {
    let mut node = pair.parent()?;
    loop {
        if is_pair(&node) {
            return pair_key(node, content);
        }
        node = node.parent()?;
    }
}

/// Resolves the GitLab project name for an `include` entry.
///
/// In GitLab CI, an `include` can specify a `project` and a `ref`. This function
/// finds the sibling `project` key of a `ref` value, but only inside an `include:`
/// entry: a `ref` elsewhere (e.g. `needs: [{project, job, ref}]`, where GitLab
/// looks artifacts up by ref name) is not a dependency.
fn resolve_gitlab_project(v_node: Node, content: &[u8]) -> Option<String> {
    let parent_pair = v_node.parent()?;
    if parent_key(parent_pair, content).as_deref() != Some("include") {
        return None;
    }
    sibling_value(parent_pair, content, "project")
}

/// Returns the scalar value of the `key` entry in the mapping that contains `pair`.
fn sibling_value(pair: Node, content: &[u8], key: &str) -> Option<String> {
    let mapping = pair.parent()?;
    let mut cursor = mapping.walk();
    let sibling = mapping
        .named_children(&mut cursor)
        .find(|c| is_pair(c) && pair_key(*c, content).as_deref() == Some(key))?;
    let value = scalar_value(sibling.child_by_field_name("value")?)?;
    Some(unquote(value.utf8_text(content).unwrap_or("")))
}

/// Returns the remote files included in the short form, `include: 'https://…'` or
/// `include: ['https://…']`. Other scalars are paths in the same repository.
fn short_form_remotes<'a>(value: Node<'a>, content: &[u8]) -> Vec<Node<'a>> {
    let mut found = Vec::new();
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        if let Some(scalar) = scalar_value(node) {
            let text = unquote(scalar.utf8_text(content).unwrap_or(""));
            if is_http_url(&text) {
                found.push(scalar);
            }
        } else if matches!(
            node.kind(),
            "block_node" | "flow_node" | "block_sequence" | "block_sequence_item" | "flow_sequence"
        ) {
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
    }
    found
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// Strips the GitLab variable naming the current instance from a component path.
/// Such a reference is static, unlike other values containing variables.
fn strip_instance_variable(component: &str) -> &str {
    crate::core::GITLAB_INSTANCE_VARIABLES
        .iter()
        .find_map(|var| component.strip_prefix(var)?.strip_prefix('/'))
        .unwrap_or(component)
}

/// Dependencies to skip, compiled once per scan.
///
/// Patterns containing glob characters (`org/*`) are matched as globs against the
/// dependency name; other patterns match any name containing them.
#[derive(Default)]
pub struct IgnoreList {
    globs: GlobSet,
    substrings: Vec<String>,
}

impl IgnoreList {
    /// Compiles the patterns. Invalid globs are reported and skipped.
    pub fn new(patterns: &[String]) -> Self {
        let mut builder = GlobSetBuilder::new();
        let mut substrings = Vec::new();
        for pattern in patterns {
            let has_wildcards = pattern
                .chars()
                .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'));
            if !has_wildcards {
                substrings.push(pattern.clone());
                continue;
            }
            match Glob::new(pattern) {
                Ok(glob) => {
                    builder.add(glob);
                }
                Err(e) => tracing::warn!("Ignoring invalid ignore pattern `{}`: {}", pattern, e),
            }
        }
        let globs = builder.build().unwrap_or_else(|e| {
            tracing::warn!("Ignoring invalid ignore patterns: {}", e);
            GlobSet::empty()
        });
        Self { globs, substrings }
    }

    /// Returns true if the dependency `name` should be skipped.
    pub fn matches(&self, name: &str) -> bool {
        self.globs.is_match(name) || self.substrings.iter().any(|p| name.contains(p.as_str()))
    }
}

/// Identifies all dependency update tasks within a YAML AST node.
///
/// This function uses tree-sitter queries to find relevant keys (like `uses`, `image`, `orbs`)
/// and maps them to `UpdateTask` domain models. It handles provider-specific logic
/// and associates end-of-line comments with their respective values.
pub fn find_tasks(
    path: &Path,
    node: Node,
    content: &[u8],
    ignore_list: &[String],
) -> Result<Vec<UpdateTask>, PinnerError> {
    find_tasks_with(path, node, content, &IgnoreList::new(ignore_list))
}

/// Like [`find_tasks`], with an ignore list compiled once for many files.
pub fn find_tasks_with(
    path: &Path,
    node: Node,
    content: &[u8],
    ignore_list: &IgnoreList,
) -> Result<Vec<UpdateTask>, PinnerError> {
    let mut results = Vec::new();
    let query = USES_QUERY
        .as_ref()
        .map_err(|e| PinnerError::Parse(e.clone()))?;

    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, node, content);

    let key_idx = query
        .capture_index_for_name("key")
        .ok_or_else(|| PinnerError::Parse("key capture missing".to_string()))?;
    let value_idx = query
        .capture_index_for_name("value")
        .ok_or_else(|| PinnerError::Parse("value capture missing".to_string()))?;
    let comment_idx = query.capture_index_for_name("comment");

    let provider = CiProvider::from_path(path);
    let ctx = FileContext {
        path,
        provider,
        ignore_list,
    };

    let comment_rows = standalone_comment_rows(node, content);

    // We keep track of the last value found to associate it with a potential comment
    // on the same line. Because tree-sitter queries can return captures in sequence,
    // we "buffer" the value until we see if a comment follows it on the same line.
    let mut last_value: Option<BufferedValue> = None;

    // Turns a buffered value (and its same-line comment, if any) into a task.
    let flush =
        |buffered: BufferedValue, comment: Option<String>, results: &mut Vec<UpdateTask>| {
            let BufferedValue {
                start,
                end,
                value,
                integrity,
                pos,
                key,
            } = buffered;
            let line = pos.row + 1;
            let position = Position {
                start,
                end,
                line,
                column: pos.column + 1,
            };
            if let Some(mut task) = create_task(ctx, position, value, integrity, comment, key) {
                task.preceding_comments = collect_preceding_comments(&comment_rows, line);
                results.push(task);
            }
        };

    while let Some(m) = matches.next() {
        let mut current_key = String::new();
        for cap in m.captures() {
            if cap.index == key_idx {
                current_key = unquote(cap.node.utf8_text(content).unwrap_or(""));
            } else if cap.index == value_idx {
                if !provider.supports_key(&current_key) {
                    continue;
                }

                // If we had a buffered value from a previous match that didn't have a same-line comment,
                // push it now.
                if let Some(buffered) = last_value.take() {
                    flush(buffered, None, &mut results);
                }

                let context = cap.node.parent().and_then(|pair| parent_key(pair, content));
                if !is_dependency_context(provider, context.as_deref(), &current_key) {
                    continue;
                }

                if provider == CiProvider::GitLab && current_key == "include" {
                    for remote in short_form_remotes(cap.node, content) {
                        let buffered = BufferedValue {
                            start: remote.start_byte(),
                            end: remote.end_byte(),
                            value: unquote(remote.utf8_text(content).unwrap_or("")),
                            integrity: None,
                            pos: remote.start_position(),
                            key: "remote".to_string(),
                        };
                        flush(buffered, None, &mut results);
                    }
                    continue;
                }

                // Only scalars are dependency references. GitLab and Bitbucket also
                // accept `image: { name: ruby:3, entrypoint: [...] }`.
                let v_node = match scalar_value(cap.node) {
                    Some(n) => n,
                    None if current_key == "image" => {
                        match mapping_entry(cap.node, content, "name").and_then(scalar_value) {
                            Some(n) => n,
                            None => continue,
                        }
                    }
                    None => continue,
                };
                let mut val = unquote(v_node.utf8_text(content).unwrap_or(""));

                // A Docker action's `runs.image` is a path to a Dockerfile unless it
                // names an image explicitly.
                if is_github_like(provider)
                    && context.as_deref() == Some("runs")
                    && current_key == "image"
                    && !val.starts_with("docker://")
                {
                    continue;
                }

                // GitLab special case: combine 'project' and 'ref' into a single virtual dependency.
                if current_key == "ref" {
                    match resolve_gitlab_project(cap.node, content) {
                        Some(project) => val = format!("{}@{}", project, val),
                        None => continue,
                    }
                }

                let pair = cap.node.parent();
                // With a `ref`, the `ref` value stands for the include (see above).
                if current_key == "project"
                    && pair.is_some_and(|p| sibling_value(p, content, "ref").is_some())
                {
                    continue;
                }
                let integrity = (current_key == "remote")
                    .then(|| sibling_value(pair?, content, "integrity"))
                    .flatten();

                last_value = Some(BufferedValue {
                    start: v_node.start_byte(),
                    end: v_node.end_byte(),
                    value: val,
                    integrity,
                    pos: v_node.start_position(),
                    key: current_key.clone(),
                });
            } else if Some(cap.index) == comment_idx {
                if let Some(buffered) = last_value.take() {
                    // Only a comment on the same line as the value belongs to it.
                    let comment = (cap.node.start_position().row == buffered.pos.row)
                        .then(|| cap.node.utf8_text(content).unwrap_or("").to_string());
                    flush(buffered, comment, &mut results);
                }
            }
        }
    }

    if let Some(buffered) = last_value {
        flush(buffered, None, &mut results);
    }
    // Short-form includes are found ahead of the entries around them.
    results.sort_by_key(|t| t.start);
    Ok(results)
}

/// Maps each row holding a YAML comment on its own line to the comment text.
///
/// Only real comment nodes count: a `# v1` line inside a block scalar (such as a
/// shell comment in `run: |`) is script content, not a YAML comment.
fn standalone_comment_rows(root: Node, content: &[u8]) -> HashMap<usize, String> {
    let mut rows = HashMap::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "comment" {
            let start = node.start_byte();
            let line_start = content[..start]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |p| p + 1);
            if content[line_start..start]
                .iter()
                .all(|b| b.is_ascii_whitespace())
            {
                let text = node.utf8_text(content).unwrap_or("").trim().to_string();
                rows.insert(node.start_position().row, text);
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    rows
}

/// Collects the comment lines directly above the 1-based `line`, top to bottom.
fn collect_preceding_comments(
    comment_rows: &HashMap<usize, String>,
    line: usize,
) -> Option<String> {
    let mut collected = Vec::new();
    let mut row = line.checked_sub(2)?;
    while let Some(text) = comment_rows.get(&row) {
        collected.push(text.clone());
        match row.checked_sub(1) {
            Some(r) => row = r,
            None => break,
        }
    }
    if collected.is_empty() {
        None
    } else {
        collected.reverse();
        Some(collected.join("\n"))
    }
}

#[derive(Clone, Copy)]
struct FileContext<'a> {
    path: &'a Path,
    provider: CiProvider,
    ignore_list: &'a IgnoreList,
}

/// A dependency value waiting for the comment that may follow it on its line.
struct BufferedValue {
    start: usize,
    end: usize,
    value: String,
    /// The `integrity` hash next to a GitLab `remote` include.
    integrity: Option<String>,
    pos: Point,
    key: String,
}

struct Position {
    start: usize,
    end: usize,
    line: usize,
    column: usize,
}

fn create_task(
    ctx: FileContext,
    pos: Position,
    value: String,
    integrity: Option<String>,
    comment: Option<String>,
    key: String,
) -> Option<UpdateTask> {
    // `include:` is only matched for its short form (see `short_form_remotes`).
    if key == "include" || key == "template" {
        return None;
    }
    if key == "container"
        && (value.contains('\n') || value.contains("image:") || value.trim().is_empty())
    {
        return None;
    }
    if value.starts_with("./") {
        return None;
    }
    // Templated values (`${{ matrix.image }}`, `$CI_REGISTRY_IMAGE`, `{{ .Values.image }}`)
    // are resolved by the CI system at run time and cannot be pinned statically.
    let static_part = if key == "component" {
        strip_instance_variable(&value)
    } else {
        value.as_str()
    };
    if static_part.contains(['$', '{', '}']) {
        return None;
    }

    let (action_part, tag) = if matches!(key.as_str(), "project" | "remote") {
        // Neither carries a version of its own, and a URL may contain `@` or `:`.
        (value.as_str(), integrity.as_deref())
    } else if let Some((a, t)) = value.split_once('@') {
        (a, Some(t))
    } else {
        let is_docker = value.starts_with("docker://");
        let path_to_check = value.strip_prefix("docker://").unwrap_or(value.as_str());

        if let Some(last_colon) = path_to_check.rfind(':') {
            let after_colon = &path_to_check[last_colon + 1..];
            if after_colon.contains('/') {
                (value.as_str(), None)
            } else {
                let split_idx = if is_docker {
                    last_colon + "docker://".len()
                } else {
                    last_colon
                };
                (&value[..split_idx], Some(&value[split_idx + 1..]))
            }
        } else {
            (value.as_str(), None)
        }
    };

    // `name:tag@digest` image references: split the inline tag off the name so the
    // image resolves correctly, and keep it so updates can preserve the layout.
    let is_image_ref = crate::core::is_image_key(&key) || action_part.starts_with("docker://");
    let (action_part, image_tag) = match tag {
        Some(t) if is_image_ref && is_hash_ref(t) => split_image_tag(action_part),
        _ => (action_part, None),
    };

    let action = DependencyName::from(action_part);

    if ctx.ignore_list.matches(&action.0) {
        return None;
    }

    Some(UpdateTask {
        path: ctx.path.to_path_buf(),
        start: pos.start,
        end: pos.end,
        line: pos.line,
        column: pos.column,
        action,
        current_tag: tag.map(|s| s.to_string()),
        comment,
        preceding_comments: None,
        image_tag,
        key,
        provider: ctx.provider,
    })
}

/// Splits `name:tag` into `("name", Some("tag"))`. A colon that belongs to a registry
/// port (`localhost:5000/app`) is not a tag separator.
fn split_image_tag(name: &str) -> (&str, Option<String>) {
    let last_segment = name.rfind('/').map_or(0, |i| i + 1);
    match name[last_segment..].rfind(':') {
        Some(i) => {
            let colon = last_segment + i;
            (&name[..colon], Some(name[colon + 1..].to_string()))
        }
        None => (name, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser as TSParser;

    fn parse_yaml(content: &str) -> (tree_sitter::Tree, Vec<u8>) {
        let mut parser = TSParser::new();
        parser
            .set_language(&tree_sitter_yaml::LANGUAGE.into())
            .expect("Error loading YAML grammar");
        let tree = parser.parse(content, None).expect("Error parsing YAML");
        (tree, content.as_bytes().to_vec())
    }

    #[test]
    fn test_find_tasks_github() {
        let yaml = "uses: actions/checkout@v3";
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(results[0].current_tag.as_deref(), Some("v3"));
        assert_eq!(results[0].key, "uses");
    }

    #[test]
    fn test_find_tasks_image_tag_and_digest() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let yaml = format!(
            "jobs:\n  a:\n    container: alpine:3.20@{d}\n    steps:\n      - uses: docker://localhost:5000/app:1.2@{d}\n",
            d = digest
        );
        let (tree, content) = parse_yaml(&yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].action.0, "alpine");
        assert_eq!(results[0].image_tag.as_deref(), Some("3.20"));
        assert_eq!(results[0].current_tag.as_deref(), Some(digest.as_str()));
        assert_eq!(results[1].action.0, "docker://localhost:5000/app");
        assert_eq!(results[1].image_tag.as_deref(), Some("1.2"));
    }

    #[test]
    fn test_find_tasks_skips_templated_values() {
        let yaml = "jobs:\n  a:\n    container: ${{ matrix.image }}\n    steps:\n      - uses: ${{ inputs.action }}\nimage: $CI_REGISTRY_IMAGE:latest\n";
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();
        assert!(results.is_empty(), "{:?}", results);
    }

    #[test]
    fn test_split_image_tag() {
        assert_eq!(
            split_image_tag("alpine:3.20"),
            ("alpine", Some("3.20".into()))
        );
        assert_eq!(split_image_tag("alpine"), ("alpine", None));
        assert_eq!(
            split_image_tag("localhost:5000/app"),
            ("localhost:5000/app", None)
        );
        assert_eq!(
            split_image_tag("docker://ghcr.io/o/r:v1"),
            ("docker://ghcr.io/o/r", Some("v1".into()))
        );
    }

    #[test]
    fn test_find_tasks_with_quotes() {
        let yaml = "uses: \"actions/checkout@v3\"";
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(results[0].current_tag.as_deref(), Some("v3"));
    }

    #[test]
    fn test_find_tasks_with_comment() {
        let yaml = "uses: actions/checkout@hash # v3";
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(results[0].current_tag.as_deref(), Some("hash"));
        assert_eq!(results[0].comment, Some("# v3".to_string()));
    }

    #[test]
    fn test_find_tasks_circleci_orbs() {
        let yaml = r#"
version: 2.1
orbs:
  node: circleci/node@5.0.0
  slack: circleci/slack@4.1.0
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".circleci/config.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);

        let node_orb = results
            .iter()
            .find(|r| r.action.0 == "circleci/node")
            .unwrap();
        assert_eq!(node_orb.key, "orbs");
        assert_eq!(node_orb.current_tag.as_deref(), Some("5.0.0"));

        let slack_orb = results
            .iter()
            .find(|r| r.action.0 == "circleci/slack")
            .unwrap();
        assert_eq!(slack_orb.key, "orbs");
        assert_eq!(slack_orb.current_tag.as_deref(), Some("4.1.0"));
    }

    #[test]
    fn test_find_other_keys() {
        let yaml = r#"
image: alpine:latest
pipe: sonarsource/sonarcloud-scan:1.4.0
include: other-template.yml
orbs:
  node: circleci/node@5.0.0
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("other.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        let keys: Vec<String> = results.iter().map(|r| r.key.clone()).collect();
        assert!(keys.contains(&"image".to_string()));
        assert!(keys.contains(&"pipe".to_string()));
    }

    fn find_node_with_text<'a>(
        node: tree_sitter::Node<'a>,
        text: &str,
        content: &[u8],
    ) -> Option<tree_sitter::Node<'a>> {
        if node.utf8_text(content).unwrap_or("") == text {
            return Some(node);
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if let Some(found) = find_node_with_text(child, text, content) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn test_resolve_gitlab_project_success() {
        let yaml = r#"
include:
  - project: 'my-group/my-project'
    ref: 'v1.0.0'
"#;
        let (tree, content) = parse_yaml(yaml);
        let node = find_node_with_text(tree.root_node(), "'v1.0.0'", &content).unwrap();
        let project = resolve_gitlab_project(node, &content);
        assert_eq!(project, Some("my-group/my-project".to_string()));
    }

    #[test]
    fn test_gitlab_ref_project() {
        let yaml = r#"
include:
  - project: 'my-group/my-project'
    ref: 'v1.0.0'
    file: '/templates/.gitlab-ci.yml'
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".gitlab-ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        let ref_node = results.iter().find(|r| r.key == "ref").unwrap();
        assert_eq!(ref_node.action.0, "my-group/my-project");
        assert_eq!(ref_node.current_tag.as_deref(), Some("v1.0.0"));
    }

    #[test]
    fn test_github_ignore_include() {
        let yaml = r#"
strategy:
  matrix:
    include:
      - os: ubuntu-latest
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert!(results.is_empty());
    }

    #[test]
    fn test_unquote_exhaustive() {
        assert_eq!(unquote("'v1'"), "v1");
        assert_eq!(unquote("\"v2\""), "v2");
        assert_eq!(unquote("v3"), "v3");
        assert_eq!(unquote("'"), "'");
        assert_eq!(unquote("\""), "\"");
        assert_eq!(unquote("''"), "");
        assert_eq!(unquote("  'v4'  "), "v4");
    }

    #[test]
    fn test_ci_provider_from_path() {
        assert_eq!(
            CiProvider::from_path(Path::new(".github/workflows/ci.yml")),
            CiProvider::GitHub
        );
        assert_eq!(
            CiProvider::from_path(Path::new(".gitlab-ci.yml")),
            CiProvider::GitLab
        );
        assert_eq!(
            CiProvider::from_path(Path::new("bitbucket-pipelines.yml")),
            CiProvider::Bitbucket
        );
        assert_eq!(
            CiProvider::from_path(Path::new(".circleci/config.yml")),
            CiProvider::CircleCI
        );
    }

    #[test]
    fn test_ci_provider_supports_key() {
        let github = CiProvider::GitHub;
        assert!(github.supports_key("uses"));
        assert!(github.supports_key("image"));
        assert!(!github.supports_key("pipe"));

        let gitlab = CiProvider::GitLab;
        assert!(gitlab.supports_key("include"));
        assert!(gitlab.supports_key("ref"));
        assert!(!gitlab.supports_key("uses"));
    }

    #[test]
    fn test_find_tasks_azure_devops() {
        let yaml = r#"
steps:
- task: NodeTool@0
  inputs:
    versionSpec: '16.x'
- template: templates/build.yml@templates-repo
  parameters:
    buildConfig: 'Release'
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("azure-pipelines.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        // `template: file@repo-alias` is pinned via `resources.repositories`, not in place.
        assert_eq!(results.len(), 1);

        let task = results.iter().find(|r| r.key == "task").unwrap();
        assert_eq!(task.action.0, "NodeTool");
        assert_eq!(task.current_tag.as_deref(), Some("0"));
    }

    fn scan(path: &str, yaml: &str) -> Vec<UpdateTask> {
        let (tree, content) = parse_yaml(yaml);
        find_tasks(Path::new(path), tree.root_node(), &content, &[]).unwrap()
    }

    fn names(tasks: &[UpdateTask]) -> Vec<(String, Option<String>)> {
        tasks
            .iter()
            .map(|t| (t.action.0.clone(), t.current_tag.clone()))
            .collect()
    }

    #[test]
    fn test_find_tasks_flow_style_and_quoted_keys() {
        let yaml = "steps:\n  - { uses: a/b@v1 }\n  - \"uses\": c/d@v2\n  - 'uses': e/f@v3\nservices: {db: {image: postgres:14}}\n";
        let tasks = scan(".github/workflows/ci.yml", yaml);
        assert_eq!(
            names(&tasks),
            vec![
                ("a/b".to_string(), Some("v1".to_string())),
                ("c/d".to_string(), Some("v2".to_string())),
                ("e/f".to_string(), Some("v3".to_string())),
                ("postgres".to_string(), Some("14".to_string())),
            ]
        );
        // Offsets cover only the value, so patching keeps the surrounding braces.
        assert_eq!(&yaml[tasks[0].start..tasks[0].end], "a/b@v1");
    }

    #[test]
    fn test_find_tasks_anchor_points_at_scalar() {
        let yaml = "steps:\n  - uses: &co actions/checkout@v4\n";
        let tasks = scan(".github/workflows/ci.yml", yaml);
        assert_eq!(
            names(&tasks),
            vec![("actions/checkout".into(), Some("v4".into()))]
        );
        assert_eq!(&yaml[tasks[0].start..tasks[0].end], "actions/checkout@v4");
    }

    #[test]
    fn test_find_tasks_skips_non_scalar_values() {
        let yaml =
            "steps:\n  - uses: >-\n      a/b@v1\njob:\n  image: !reference [.defaults, image]\n";
        assert!(scan(".gitlab-ci.yml", yaml).is_empty());
        assert!(scan(".github/workflows/ci.yml", yaml).is_empty());
    }

    #[test]
    fn test_find_tasks_gitlab_image_mapping() {
        let yaml = "job:\n  image:\n    name: ruby:3.3\n    entrypoint: [\"\"]\n";
        let tasks = scan(".gitlab-ci.yml", yaml);
        assert_eq!(names(&tasks), vec![("ruby".into(), Some("3.3".into()))]);
        assert_eq!(&yaml[tasks[0].start..tasks[0].end], "ruby:3.3");
    }

    #[test]
    fn test_find_tasks_gitlab_ref_only_under_include() {
        let yaml = r#"
include:
  - project: group/templates
    ref: v1.0
job:
  needs:
    - project: group/other
      job: build
      ref: main
"#;
        let tasks = scan(".gitlab-ci.yml", yaml);
        assert_eq!(
            names(&tasks),
            vec![("group/templates".into(), Some("v1.0".into()))]
        );
    }

    #[test]
    fn test_find_tasks_ignores_github_step_inputs() {
        let yaml = "steps:\n  - uses: anchore/scan-action@v3\n    with:\n      image: localbuild/app:latest\n";
        let tasks = scan(".github/workflows/ci.yml", yaml);
        assert_eq!(
            names(&tasks),
            vec![("anchore/scan-action".into(), Some("v3".into()))]
        );
    }

    #[test]
    fn test_docker_action_image_is_a_dockerfile_unless_prefixed() {
        let action = |image: &str| format!("runs:\n  using: docker\n  image: {image}\n");
        for path in ["Dockerfile", "'Dockerfile'", "../docker/Dockerfile.ci"] {
            let tasks = scan(".github/actions/x/action.yml", &action(path));
            assert!(tasks.is_empty(), "{path}: {tasks:?}");
        }
        let tasks = scan("action.yml", &action("docker://alpine:3.20"));
        assert_eq!(
            names(&tasks),
            vec![("docker://alpine".into(), Some("3.20".into()))]
        );
    }

    #[test]
    fn test_circleci_machine_image_is_not_a_container() {
        let yaml = "executors:\n  vm:\n    machine:\n      image: ubuntu-2204:current\njobs:\n  a:\n    machine: { image: windows-server-2022-gui:current }\n  b:\n    docker:\n      - image: cimg/base:2024.01\n";
        let tasks = scan(".circleci/config.yml", yaml);
        assert_eq!(
            names(&tasks),
            vec![("cimg/base".into(), Some("2024.01".into()))]
        );
    }

    #[test]
    fn test_appveyor_image_is_a_vm() {
        for path in ["appveyor.yml", ".appveyor.yml"] {
            assert!(scan(path, "image: Visual Studio 2022\n").is_empty());
        }
    }

    #[test]
    fn test_unknown_provider_skips_generic_keys() {
        let yaml = "ref: main\ntemplate: foo\ntask: Bash@3\nimage: alpine:3\n";
        let tasks = scan("some/random.yml", yaml);
        assert_eq!(names(&tasks), vec![("alpine".into(), Some("3".into()))]);
    }

    #[test]
    fn test_find_tasks_aws_codebuild() {
        let yaml = r#"
version: 0.2
phases:
  install:
    runtime-versions:
      nodejs: 16
build:
  commands:
    - echo "Building..."
image: aws/codebuild/standard:5.0
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("buildspec.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "aws/codebuild/standard");
        assert_eq!(results[0].current_tag.as_deref(), Some("5.0"));
    }

    #[test]
    fn test_find_tasks_multi_document() {
        let yaml = r#"
uses: actions/checkout@v1
---
uses: actions/setup-node@v2
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(results[1].action.0, "actions/setup-node");
    }

    #[test]
    fn test_find_tasks_malformed_yaml() {
        // Tree-sitter is resilient and should still find the dependency in partial/broken YAML
        let yaml = r#"
jobs:
  build:
    steps:
      - uses: actions/checkout@v3
    invalid_yaml_here: [
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
    }

    #[test]
    fn test_find_tasks_empty_yaml() {
        let yaml = "";
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert!(results.is_empty());
    }

    #[test]
    fn test_find_tasks_complex_nesting() {
        let yaml = r#"
jobs:
  build:
    steps:
      - name: Checkout
        uses: actions/checkout@v3
      - name: Nested
        run: |
          echo "hello"
        env:
          IMAGE: "not-a-dependency"
      - image: redis:6.0 # This is a dependency
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|r| r.action.0 == "actions/checkout"));
        assert!(results.iter().any(|r| r.action.0 == "redis"));
    }

    #[test]
    fn test_create_task_with_ports() {
        let yaml = r#"
- image: localhost:5000/my-image:v1.0.0
- image: localhost:5000/my-image
- image: docker://localhost:5000/my-image:v2.0.0
- image: docker://localhost:5000/my-image
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("bitbucket-pipelines.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 4);

        assert_eq!(results[0].action.0, "localhost:5000/my-image");
        assert_eq!(results[0].current_tag.as_deref(), Some("v1.0.0"));

        assert_eq!(results[1].action.0, "localhost:5000/my-image");
        assert_eq!(results[1].current_tag.as_deref(), None);

        assert_eq!(results[2].action.0, "docker://localhost:5000/my-image");
        assert_eq!(results[2].current_tag.as_deref(), Some("v2.0.0"));

        assert_eq!(results[3].action.0, "docker://localhost:5000/my-image");
        assert_eq!(results[3].current_tag.as_deref(), None);
    }

    #[test]
    fn test_find_tasks_ignore_list_glob() {
        let yaml = r#"
- uses: actions/checkout@v3
- uses: actions/setup-node@v2
- uses: docker://gcr.io/internal/my-image@sha256:abc
- uses: docker://gcr.io/external/other-image@sha256:123
- uses: normal/action@v1
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");

        // Ignore patterns:
        // 1. "actions/*" -> Matches actions/checkout and actions/setup-node
        // 2. "*internal/*" -> Matches docker://gcr.io/internal/my-image
        // 3. "normal/action" -> Matches normal/action (exact substring)
        let ignore_list = vec![
            "actions/*".to_string(),
            "*internal/*".to_string(),
            "normal/action".to_string(),
        ];

        let results = find_tasks(path, tree.root_node(), &content, &ignore_list).unwrap();

        // Only docker://gcr.io/external/other-image should remain!
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "docker://gcr.io/external/other-image");
    }

    #[test]
    fn test_ci_provider_from_path_tekton_k8s() {
        assert_eq!(
            CiProvider::from_path(Path::new("tekton/task.yaml")),
            CiProvider::Tekton
        );
        assert_eq!(
            CiProvider::from_path(Path::new("k8s/deployment.yaml")),
            CiProvider::Kubernetes
        );
        assert_eq!(
            CiProvider::from_path(Path::new("pod.yaml")),
            CiProvider::Kubernetes
        );
    }

    #[test]
    fn test_ci_provider_from_path_matches_whole_words() {
        let cases = [
            // Patterns inside unrelated names (e.g. random temp dirs) must not match.
            ("/tmp/.tmpAk8sZq/f.yml", CiProvider::Unknown),
            ("/tmp/protekton2/f.yml", CiProvider::Unknown),
            ("/srv/mybuildspecs/f.yml", CiProvider::Unknown),
            // Whole words within a component still match.
            ("k8s-manifests/app.yaml", CiProvider::Kubernetes),
            ("deploy/my_k8s/app.yaml", CiProvider::Kubernetes),
            ("K8S/app.yaml", CiProvider::Kubernetes),
            ("tekton.pipeline.yaml", CiProvider::Tekton),
            ("buildspec-prod.yml", CiProvider::AwsCodeBuild),
            ("azure-pipelines-ci.yml", CiProvider::AzureDevOps),
            (".gitlab-ci.yaml", CiProvider::GitLab),
            // Multi-component patterns match consecutive components anywhere in the path.
            ("/home/u/repo/.github/workflows/ci.yml", CiProvider::GitHub),
            ("repo/.forgejo/workflows/ci.yml", CiProvider::Forgejo),
            ("repo/.github/ci.yml", CiProvider::Unknown),
        ];
        for (path, expected) in cases {
            assert_eq!(CiProvider::from_path(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn test_find_tasks_tekton_bundle() {
        let yaml = r#"
apiVersion: tekton.dev/v1beta1
kind: Task
metadata:
  name: git-clone
spec:
  taskRef:
    name: git-clone
    bundle: gcr.io/tekton-releases/catalog/git-clone:0.1
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("tekton/git-clone.yaml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].action.0,
            "gcr.io/tekton-releases/catalog/git-clone"
        );
        assert_eq!(results[0].current_tag.as_deref(), Some("0.1"));
        assert_eq!(results[0].key, "bundle");
    }

    #[test]
    fn test_find_tasks_kubernetes_image() {
        let yaml = r#"
apiVersion: v1
kind: Pod
metadata:
  name: web
spec:
  containers:
  - name: web
    image: nginx:1.21.0
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("pod.yaml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "nginx");
        assert_eq!(results[0].current_tag.as_deref(), Some("1.21.0"));
        assert_eq!(results[0].key, "image");
    }

    #[test]
    fn test_find_tasks_preceding_comments() {
        let yaml = r#"
# This is a block comment
# that explains checkout.
- uses: actions/checkout@v3
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(
            results[0].preceding_comments.as_deref(),
            Some("# This is a block comment\n# that explains checkout.")
        );
    }

    #[test]
    fn test_find_tasks_github_composite_action() {
        assert_eq!(
            CiProvider::from_path(Path::new("action.yml")),
            CiProvider::GitHub
        );
        assert_eq!(
            CiProvider::from_path(Path::new("action.yaml")),
            CiProvider::GitHub
        );
        assert_eq!(
            CiProvider::from_path(Path::new(".github/actions/my-action/action.yml")),
            CiProvider::GitHub
        );

        let yaml = r#"
name: My Composite Action
runs:
  using: "composite"
  steps:
    - uses: actions/checkout@v4
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new("action.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "actions/checkout");
        assert_eq!(results[0].current_tag.as_deref(), Some("v4"));
        assert_eq!(results[0].provider, CiProvider::GitHub);
    }

    #[test]
    fn test_find_tasks_container_scalar() {
        let yaml = r#"
jobs:
  build:
    runs-on: ubuntu-latest
    container: node:18-alpine
    steps:
      - uses: actions/checkout@v3
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].action.0, "node");
        assert_eq!(results[0].current_tag.as_deref(), Some("18-alpine"));
        assert_eq!(results[0].key, "container");

        assert_eq!(results[1].action.0, "actions/checkout");
        assert_eq!(results[1].current_tag.as_deref(), Some("v3"));
    }

    #[test]
    fn test_find_tasks_container_mapping() {
        let yaml = r#"
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: node:18-alpine
    steps:
      - uses: actions/checkout@v3
"#;
        let (tree, content) = parse_yaml(yaml);
        let path = Path::new(".github/workflows/ci.yml");
        let results = find_tasks(path, tree.root_node(), &content, &[]).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].action.0, "node");
        assert_eq!(results[0].current_tag.as_deref(), Some("18-alpine"));
        assert_eq!(results[0].key, "image");

        assert_eq!(results[1].action.0, "actions/checkout");
        assert_eq!(results[1].current_tag.as_deref(), Some("v3"));
    }

    #[test]
    fn test_find_tasks_gitlab_includes() {
        let hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
        let yaml = format!(
            r#"
include:
  - https://example.com/short.yml
  - /local/path.yml
  - local: /ci/build.yml
  - template: Jobs/SAST.gitlab-ci.yml
  - component: $CI_SERVER_FQDN/group/project/lint@1.0 # keep
    inputs:
      project: not/an-include
  - component: gitlab.com/group/project/own@$CI_COMMIT_SHA
  - project: group/pinned
    ref: v1
    file: /a.yml
  - {{ project: group/floating, file: /b.yml }}
  - remote: https://user@example.com:8443/a.yml
  - remote: "https://example.com/b.yml"
    integrity: {hash}
job:
  trigger:
    project: group/downstream
"#
        );
        let tasks = scan(".gitlab-ci.yml", &yaml);
        let found: Vec<_> = tasks
            .iter()
            .map(|t| {
                (
                    t.key.as_str(),
                    t.action.0.as_str(),
                    t.current_tag.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            vec![
                ("remote", "https://example.com/short.yml", None),
                (
                    "component",
                    "$CI_SERVER_FQDN/group/project/lint",
                    Some("1.0")
                ),
                ("ref", "group/pinned", Some("v1")),
                ("project", "group/floating", None),
                ("remote", "https://user@example.com:8443/a.yml", None),
                ("remote", "https://example.com/b.yml", Some(hash)),
            ]
        );
        assert_eq!(tasks[1].comment.as_deref(), Some("# keep"));
    }

    #[test]
    fn test_find_tasks_gitlab_single_include() {
        for yaml in [
            "include: 'https://example.com/a.yml'\n",
            "include: ['https://example.com/a.yml', '/local.yml']\n",
            "include:\n  remote: https://example.com/a.yml\n",
            "include: { remote: 'https://example.com/a.yml' }\n",
        ] {
            let tasks = scan(".gitlab/ci/x.yml", yaml);
            assert_eq!(
                names(&tasks),
                vec![("https://example.com/a.yml".into(), None)],
                "{yaml}"
            );
        }
        // The same keys mean nothing in other CI systems.
        let yaml = "include:\n  - project: a/b\n  - remote: https://example.com/a.yml\n";
        assert!(scan(".github/workflows/ci.yml", yaml).is_empty());
    }
}
