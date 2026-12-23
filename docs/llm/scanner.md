# Pinner: Scanner & AST Parser Layer

The Scanner layer locates and parses CI/CD configurations to extract pinning targets. It operates in two phases: filesystem traversal (`walker.rs`) and syntax-tree parsing (`parser.rs`).

---

## Filesystem Traversal (`walker.rs`)

The scanner recursively walks target paths looking for workflow configurations. It has the following characteristics:

1.  **Ignore Patterns**: Uses the `ignore` crate (specifically `WalkBuilder` and `OverrideBuilder`) to respect `.gitignore` rules and process custom ignore lists configured in `.pinner.toml` or CLI args.
2.  **YAML File Filtering**: Filters files matching `.yml` or `.yaml` extensions.
3.  **Hidden Entries**: The walker sets `hidden(false)`, since CI configuration lives in dot-directories and dot-files (`.github/`, `.gitlab-ci.yml`, `.circleci/`) and the default filter would skip them whenever a parent directory is passed (`-w .`). Only `.git` is excluded.
4.  **Deduplication & Stable Order**: Each file is queued once, by canonical path, even when inputs overlap (a directory plus a file inside it, or `wf` and `./wf`). The first spelling is the one kept. Parsing the same file twice would yield duplicate tasks at the same offsets. Traversal is sorted by file name, so tasks, reports and diffs come out in the same order on every run.
5.  **Parallel Parsing via Rayon**:
    *   To keep the async tokio runtime responsive, directory walking and parsing run inside a `tokio::task::spawn_blocking` pool.
    *   Paths are parsed concurrently using `Rayon` (`into_par_iter`).
    *   **Thread-Local Parsers**: Tree-Sitter parsers are not thread-safe. To prevent expensive instantiation and lock contention, a thread-local parser (`static PARSER: RefCell<TSParser>`) is maintained and reset for each file.

---

## AST Parsing using Tree-Sitter (`parser.rs`)

`pinner` uses `tree-sitter-yaml` to build concrete syntax trees of workflow files. This is far more robust than regex-based parsing because it respects quotes, indentation, and structure.

### Tree-Sitter AST Query

The `USES_QUERY` static query captures:
1.  Standard key-value pairs where the key matches any of the dependency triggers (`uses`, `image`, `pipe`, `include`, `project`, `component`, `remote`, `ref`, `task`, `template`, `bundle`, `container`). Both block pairs (`block_mapping_pair`) and flow pairs (`flow_pair`, as in `- { uses: a/b@v1 }`) are matched, and keys may be plain or quoted (`"uses":`). The query below is abridged; see `USES_QUERY` in `parser.rs`.
2.  CircleCI nested `orbs` declarations (nested map parser).
3.  Line comments (`comment`), which are matched with preceding values to preserve comments.

```query
; Capture standard key-value pairs where the key matches our known dependency triggers.
(block_mapping_pair
  key: [
    (flow_node (plain_scalar (string_scalar) @key))
    (plain_scalar (string_scalar) @key)
  ]
  value: (_) @value
  (#match? @key "^(uses|pipe|image|include|ref|task|template|bundle|container)$"))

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
```

---

## Provider-Specific Parsing Rules

The system determines the CI provider via the file path (e.g., `.github/workflows` matches `CiProvider::GitHub`). Patterns are checked in table order and match whole path components, not raw substrings:

* Multi-component patterns (`.github/workflows`) must appear as consecutive components anywhere in the path.
* Single patterns (`k8s`, `buildspec`, `.gitlab-ci`) must appear as a whole word within a component, bounded by the component's start/end or a `-`, `_` or `.` separator. So `k8s-manifests/` and `buildspec-prod.yml` match, while a temp dir like `.tmpAk8sZq/` does not.

Each provider activates parsing rules for specific YAML keys:

| CI Provider | Match Path Pattern | Supported Keys | Resolution Target Type |
| :--- | :--- | :--- | :--- |
| **GitHub** | `.github/workflows`, `.github/actions`, `action.yml`, `action.yaml` | `uses`, `image`, `container` | GitHub Action or OCI Image |
| **GitLab** | `.gitlab-ci`, `.gitlab` | `image`, and under `include`: `ref`, `project`, `component`, `remote` | GitLab Repo, CI/CD Component, Remote File, or OCI Image |
| **Bitbucket** | `bitbucket-pipelines` | `pipe`, `image` | Bitbucket Pipe or OCI Image |
| **CircleCI** | `.circleci` | `image`, `orbs` | CircleCI Orb or OCI Image |
| **Azure DevOps**| `azure-pipelines` | `task`, `template`, `image` | Azure Task/Template or OCI Image |
| **Forgejo / Gitea**| `.forgejo/workflows`, `.gitea/workflows` | `uses`, `image`, `container` | Forgejo Action or OCI Image |
| **AWS CodeBuild**| `buildspec` | `image` | OCI Image |
| **Tekton** | `tekton` | `bundle`, `image` | Tekton Bundle or OCI Image |
| **Kubernetes** | `kubernetes`, `k8s`, pod/deployment config file names | `image` | OCI Image |
| **AppVeyor** | `appveyor.yml`, `.appveyor.yml` | none (`image` is a build VM) | - |

---

## Reference Splitting & Skipped Values

`create_task` splits each value into a dependency name and a tag:
*   `name@ref` splits on `@`; otherwise the last `:` after the final `/` separates an image tag (so `localhost:5000/app` keeps its port).
*   **Image tag + digest**: For image keys (`image`, `container`, or `docker://` values), `alpine:3.20@sha256:…` yields the name `alpine`, the digest as `current_tag`, and `3.20` as `UpdateTask::image_tag`. `logical_tag()` falls back to `image_tag` when there is no version comment, and the patcher keeps the inline layout.
*   **Scalars only** (`scalar_value`): the captured value must be a plain or quoted scalar, looking through any anchor (`&name`) or tag. Offsets come from that scalar, so an anchor is never rewritten. Mappings, sequences, aliases, block scalars (`|`, `>`) and tagged sequences such as GitLab's `!reference [...]` are skipped. The exception is `image: { name: ruby:3, entrypoint: [...] }` (GitLab, Bitbucket), where the `name` entry is used.
*   **Context**: GitHub/Forgejo/Gitea step inputs (`with: { image: … }`) are parameters of an action, not dependencies, and are skipped (`is_dependency_context`). So are CircleCI `machine: { image: … }` entries, which name a VM, and `runs: { image: Dockerfile }` in Docker actions, unless the value starts with `docker://`. Azure `template:` references are never tasks (they are pinned through `resources.repositories`). Files of unknown provider only consider `uses`, `image`, `container`, `pipe`, `orbs` and `bundle`; `ref`, `task` and `template` are too generic there.
*   **Skipped values**: Local actions (`./…`) and templated values containing `$`, `{` or `}` (`${{ matrix.image }}`, `$CI_REGISTRY_IMAGE`, `{{ .Values.image }}`) are ignored, since they are resolved by the CI system at run time and cannot be pinned statically.

Pinned-reference detection is shared through `core::is_git_sha`, `is_oci_digest`, `is_hash_ref` and `is_immutable_ref` (`src/core/dependency.rs`). CircleCI orbs count as pinned only at a full `X.Y.Z` version (`is_full_version`); partial versions, `volatile` and `dev:` orbs are mutable.

---

## GitLab Special Case: Virtual Dependencies

In GitLab CI, references to external templates are written with separate `project` and `ref` keys in a YAML map:

```yaml
include:
  - project: 'my-group/my-project'
    ref: 'v1.0.0'
    file: '/templates/ci.yml'
```

When parsing the `ref` key, the parser looks up its sibling nodes in the AST to fetch the `project` key value. This only happens inside an `include:` entry; any other `ref` (for example `needs: [{ project, job, ref }]`, where GitLab looks artifacts up by ref name) is not a dependency and is skipped. It combines them into a virtual dependency format: `my-group/my-project@v1.0.0` with `ref` as the parsing key. This allows the resolver to treat it as a standard repository action.

Other `include:` entries (all of them only directly under `include`, see `is_dependency_context`):

| Entry | Task | Pinned when | `pin` |
| :--- | :--- | :--- | :--- |
| `project:` without `ref` | key `project`, no tag | never (it follows the default branch) | warns |
| `component: host/group/project/name@version` | key `component` | `version` is a full commit SHA | rewrites the version |
| `remote: https://…`, or the short form `include: 'https://…'` | key `remote`, tag = `integrity` | `integrity` is `sha256-<base64>` | warns |

*   `project` and `remote` tasks are not rewritable (`UpdateTask::is_rewritable`): pinning them means adding a key, which pinner does not do. `set` rejects them.
*   A component may start with a variable naming the instance (`GITLAB_INSTANCE_VARIABLES`, e.g. `$CI_SERVER_FQDN`). Any other variable, as in `@$CI_COMMIT_SHA`, makes it a templated value, which is skipped.
*   `local:` and `template:` entries are not reported. Local files are not followed either: pass them with `-w`.

---

## Trailing Comments Association

To distinguish between a code comment on the same line and comments on other lines, `parser.rs` uses a buffering heuristic:
1.  When a value capture is processed, its start line and position are stored in `last_value`.
2.  If the next capture is a `(comment)` node and it resides on the **same line** (i.e. `comment.start_position().row == value.start_position().row`), it is captured as `UpdateTask::comment`.
3.  If the comment is on a different line, the buffered value is pushed without a comment, and the comment is discarded (since it does not annotate this dependency).
