# Pinner: High-Level Architecture & Domain Overview

`pinner` is a high-performance Rust CLI tool that automates the security best practice of pinning mutable dependency tags (like `@v1` or `:latest`) to immutable references (SHA-1 hashes or digest hashes) in CI/CD workflow files. This mitigates supply chain risks (like tag-jacking).

---

## Architectural Pipeline (Domain-Driven)

The system is designed as a strict, decoupled pipeline consisting of three stages: **Scanner**, **Resolver**, and **Patcher**.

```mermaid
graph TD
    subgraph Scanner Phase
        Files[CI/CD Configuration Files] --> Walker[Walker: walk directory concurrently]
        Walker --> TS[Parser: tree-sitter-yaml AST parsing]
        TS --> Tasks[UpdateTasks generated]
    end

    subgraph Resolver Phase
        Tasks --> Grouping[Group duplicate tasks]
        Grouping --> Network[Concurrently query UnifiedProvider]
        Network --> Cache[Check memory & disk cache]
        Cache --> Providers[Remote & Registry API Clients]
        Providers --> Results[UpdateResults generated]
    end

    subgraph Patcher Phase
        Results --> Mutator[Mutator: surgical string replacement]
        Mutator --> Formatter[Formatter: generate diffs/UI output]
        Formatter --> Write[Disk: write changes atomically]
    end
```

---

## Core Domain Models

These models represent the pure domain of the project and are decoupled from side-effects:

*   **`DependencyName`** (`src/core/dependency.rs`): Represents the repository or image namespace (e.g., `actions/checkout` or `library/ubuntu`).
*   **`DependencyRef`** (`src/core/dependency.rs`): Represents an immutable commit SHA-1 or a container registry image digest (sha256).
*   **`CiProvider`** (`src/core/dependency.rs`): Enum for CI platforms (`GitHub`, `GitLab`, `Forgejo`, `Gitea`, `Bitbucket`, `CircleCI`, `AzureDevOps`, `AwsCodeBuild`, `Tekton`, `Kubernetes`, `AppVeyor`, etc.).
*   **`UpdateTask`** (`src/core/update.rs`): Extracted location containing file path, byte offsets (`start`, `end`), line/column numbers, current tag, trailing comments, preceding block/header comments (`preceding_comments`), CI provider, and the matching YAML key (`uses`, `image`, etc.).
*   **`UpdateResult`** (`src/core/update.rs`): Struct containing the original task, the resolved immutable `DependencyRef` (SHA), and the new version tag (to be put in comments).

---

## Directory Structure Map

Here is a map of the `src/` directory to understand where different components reside:

```
src/
├── main.rs            # CLI Entry Point: Parses options and invokes commands.
├── cli.rs             # CLI Configuration: Configures clap commands, arguments, and strategies.
├── lib.rs             # Library Entry Point: builds the components and dispatches commands (run_with_config).
├── error.rs           # Error Handling: Defines custom PinnerError types.
├── config.rs          # Config Loader: Loads/validates .pinner.toml + global config, merges security lists.
├── pipeline/          # Orchestration: the scan -> resolve -> patch flow of each command.
│   ├── mod.rs         # Pipeline: pin, upgrade, verify, set.
│   ├── scan.rs        # scan: OSV/provenance report and .pinner.toml updates (toml_edit).
│   ├── init.rs        # init and install-hook.
│   ├── sbom.rs        # export-sbom (CycloneDX).
│   ├── purl.rs        # Package URLs for the SBOM.
│   └── pr.rs          # pr-create: git branch/commit/push and the PR/MR API call.
├── core/              # Domain Layer: Pure logic and core domain structures.
│   ├── mod.rs
│   ├── dependency.rs  # Domain types for dependencies, references, CI providers, SHA/digest helpers.
│   ├── update.rs      # Structures representing scan/resolution targets.
│   └── version.rs     # Relaxed version parsing and OSV range matching.
├── scanner/           # Scanning Layer: Traverses directories and parses syntax trees.
│   ├── mod.rs
│   ├── walker.rs      # File system traversal (ignore crate) with parallel parsing (rayon).
│   └── parser.rs      # AST YAML parsing using tree-sitter-yaml.
├── resolver/          # Resolution Layer: Queries remote APIs to translate tags to SHAs.
│   ├── mod.rs
│   ├── provider.rs    # RemoteProvider trait (re-exports the pieces below).
│   ├── http.rs        # Client defaults, retry/rate-limit middleware, BaseHttpClient, URL safety.
│   ├── cache.rs       # CachedProvider (moka memory + cacache disk).
│   ├── routing.rs     # ProviderRegistry and the UnifiedProvider facade.
│   ├── unified.rs     # Resolver: grouping, concurrency, pin/upgrade candidate selection.
│   ├── github.rs      # GitHub API client.
│   ├── gitlab.rs      # GitLab API client.
│   ├── bitbucket.rs   # Bitbucket API client.
│   ├── azure.rs       # Azure Pipelines tasks (reported, never pinned to a SHA).
│   ├── forgejo.rs     # Forgejo/Gitea API client.
│   ├── circleci.rs    # CircleCI orb registry client (GraphQL).
│   ├── registry.rs    # OCI container registry client for fetching digests.
│   └── osv.rs         # OSV vulnerability client.
└── patcher/           # Patching Layer: Modifies source files and formats output.
    ├── mod.rs
    ├── mutator.rs     # Surgical byte-offset replacements on file contents.
    ├── formatter.rs   # Console diff rendering and status outputs.
    ├── report.rs      # `verify` findings rendered as text/GitHub/Markdown/JUnit.
    ├── disk.rs        # Patch calculation and atomic file writes.
    └── ui.rs          # Prompts and confirmations (UserInterface trait).
```

---

## Pipeline Execution Flow

When a command like `pinner pin` or `pinner upgrade` runs (orchestrated by `Pipeline` in `src/pipeline/`):

1.  **Initialization**: `main.rs` loads configuration once via `Config::load()` (global files, then `.pinner.toml`/`.pinner.yaml`, then `PINNER_*` variables for known keys only; unknown keys are rejected, and provider `*_url` keys from the repository's own files are ignored), merges it with CLI flags and calls `run_with_config`. An invalid local file or variable aborts with an error; an invalid global file is skipped with a warning; `PINNER_NO_GLOBAL_CONFIG` disables global files. `Config::layered` merges the vetted/compromised lists so local entries override opposite global ones. On failure, `main.rs` exits with status 1 for `VerificationFailed` and 2 otherwise, prints the full error chain and, when the root cause is a `PinnerError`, the suggestion from `PinnerError::hint()` (missing paths, config, authentication and offline errors). `DEFAULT_WORKFLOW_PATHS` in `lib.rs` lists the paths discovered when `--workflows` is omitted.
2.  **Scanning**: `walker.rs` concurrently searches the targeted workflow paths. For each matching file, `parser.rs` executes a Tree-Sitter query on the YAML AST to find all dependency key-value pairs (e.g. `uses: actions/checkout@v3`), yielding a list of `UpdateTask`s.
3.  **Resolution**: The `Resolver` (`resolver/unified.rs`) groups `UpdateTask`s by their action name/tag to avoid redundant HTTP requests. Tasks are resolved concurrently (governed by the `concurrency` setting) via `UnifiedProvider`, which chooses the correct platform provider (e.g., `ReqwestGithubProvider` for GitHub Actions, or `RegistryProvider` for container images). Responses are cached in-memory and on disk to speed up subsequent executions.
4.  **Patching**: The `apply_update` function in `patcher/mutator.rs` updates the content string at the exact offsets of the task. If a dry run is specified, `patcher/formatter.rs` prints a diff. Otherwise, `patcher/disk.rs` writes the modifications back to disk atomically.

---

## Verification & Platform Integration (GitHub Native vs. Pinner)

GitHub provides a built-in repository/organization setting: "Require actions to be pinned to a full-length commit SHA". While this provides basic syntactic enforcement for `uses:` clauses in GitHub Actions, Pinner's `verify` command and GitHub Action (`action/action.yml`) provide critical security layers beyond GitHub's native setting:
- **Container / Docker Image Digests**: Validates OCI container digests (`image:`, `container:`, `services:`), which GitHub's native setting does not inspect.
- **OSV Vulnerability Detection (`--check-osv`)**: Queries OpenSSF OSV to detect compromised or vulnerable SHAs, whereas GitHub only validates that the SHA is 40 hex characters.
- **Strict Vetting Whitelist (`--strict`)**: Enforces repository-approved hashes against `.pinner.toml`.
- **Shift-Left Local Pre-commit (`pinner install-hook`)**: Prevents unpinned commits before code is pushed to CI.
- **Rich Diagnostic Reports (`--format`)**: Generates GitHub workflow annotations, Markdown summary tables, and JUnit XML test reports.
- **Cross-Platform Uniformity**: Provides the same security guarantee across GitHub (including local composite actions), GitLab, Bitbucket, Azure DevOps, Tekton, CircleCI, etc.

