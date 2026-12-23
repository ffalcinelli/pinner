# Pinner: Resolver & Provider Layer

The Resolver layer translates symbolic tags (e.g., `@v3`, `:latest`) into immutable references (SHA-1 commit hashes or OCI image digests) using network clients and local caching.

---

## Core Traits

The Resolver is highly modular and utilizes dependency injection via two main traits, enabling offline stubbing and mock-based testing:

### 1. `RemoteProvider` (`src/resolver/provider.rs`)
The trait lives in `provider.rs`, which re-exports its supporting modules: `http.rs` (client defaults, retries, `BaseHttpClient`), `cache.rs` (`CachedProvider`) and `routing.rs` (`ProviderRegistry`, `UnifiedProvider`).

Used for action/template repository resolution (e.g., GitHub, GitLab):
*   `get_commit_sha`: Retrieves the commit SHA-1 for a tag or branch.
*   `get_latest_release`: Discovers the latest official release version tag.
*   `list_tags`: Lists all tags associated with the repository.
*   `get_default_branch`: Identifies the primary branch name (e.g., `main` or `master`).
*   `tags_for_commit`: Lists the tags pointing at a commit (GitHub only; empty by default).

### 2. `RegistryProvider` (`src/resolver/registry.rs`)
Used for OCI container image resolution:
*   `resolve_digest`: Maps an image tag (e.g., `ubuntu:latest`) to its SHA-256 digest (`sha256:abc...`).
*   `verify_provenance`: Checks that a cosign signature is attached to an image, without validating it. It tries the `sha256-<hex>.sig` tag, the OCI 1.1 referrers API, then the `sha256-<hex>` fallback tag (GHCR has no referrers API). Referrers count only if they are Sigstore bundles with the `cosign/sign` predicate, so attestations are not mistaken for signatures. A `404` means no signature; other failures are errors. `Ok(false)` means *unsigned*, which callers report as a warning, never as compromised.

### HTTP Error Classification (`BaseHttpClient::handle_error`)
The GitHub, GitLab and Forgejo providers share `BaseHttpClient`, which records the provider's token variable (`GITHUB_TOKEN`, `GITLAB_TOKEN`, `FORGEJO_TOKEN`) and whether a token is actually sent (blank tokens, and tokens that are not valid header values, count as no token):
*   `429`, or `403` with `x-ratelimit-remaining: 0` / `ratelimit-remaining: 0` / `retry-after`, becomes `PinnerError::RateLimit`. So does a `403` whose body mentions a rate limit (GitHub secondary rate limits may send no headers). The message includes the reset time when known and, if no token is set, names the provider's token variable.
*   Any other `401`/`403` becomes `PinnerError::Authentication` (fatal). It says either that a token is required or that the token was rejected; in the second case it lists every place the token can be set (flag, environment variable, `.pinner.toml`).
*   `RateLimitMiddleware` uses the same header check to decide what to retry, so permission `403`s are not retried. It makes three attempts in total and waits as long as `retry-after` / `x-ratelimit-reset` asks, but only if that wait is at most 15 seconds. A longer wait (e.g. an exhausted hourly quota) returns the response at once, so `handle_error` can report the reset time.
*   Everything else becomes `PinnerError::Api` (non-fatal).

### Shared Request Helpers
*   **Client defaults** (`http_client_builder`): every client (providers, registry, OSV, CircleCI, `pr-create`) sends a `pinner/<version>` User-Agent and uses a 30 s request / 10 s connect timeout.
*   **Retries** (`with_retries`): `RateLimitMiddleware` wraps `RetryTransientMiddleware` (3 retries, exponential backoff). The inner layer does not retry `429` (`TransientExceptRateLimit`), so a rate-limited request makes at most three attempts and honors `retry-after`.
*   **`BaseHttpClient::get_json`**: returns `Ok(None)` only for `404`. Fallbacks (latest release → default branch, missing tag list → empty, missing repository → `main`) apply to `404` alone, so rate limits, rejected tokens and server errors propagate and `PinnerError::is_fatal` can stop the run.
*   **`BaseHttpClient::get_json_pages`**: follows `Link: rel="next"` (GitHub, GitLab, Forgejo) for up to `MAX_PAGES` (10) pages, and only on the API's own origin so the token is never sent elsewhere. Bitbucket follows `next` (Cloud) and `nextPageStart` (Data Center) the same way.
*   **URL safety** (`validate_url_component`): `UnifiedProvider` rejects dependency names and refs containing `..`/`.` segments, `?`, `#`, `%`, `\`, whitespace or control characters before any URL is built, so a scanned value cannot redirect an authenticated request to another repository. GitLab refs and project ids are percent-encoded with `encode_path_segment`.

---

## The Caching Decorator (`CachedProvider`)

To prevent API rate-limiting and accelerate execution, `CachedProvider<T: RemoteProvider>` decorates any remote provider with a two-tiered caching system:

1.  **Memory Cache**: Uses the `moka` crate for high-performance, asynchronous in-memory caching.
2.  **Disk Cache**: Uses the `cacache` crate for persistent, directory-based caching.
3.  **Offline Mode**: When offline mode is enabled, network requests are bypassed, and values are exclusively read from cache. If a cache miss occurs, `PinnerError::Offline` is returned. `run_with_config` also returns `PinnerError::Offline` for commands that need the network (`scan`, `verify --check-osv`).
4.  **Tag Lists**: `list_tags` is cached in memory only (a fresh list each run), and concurrent lookups of the same repository share one request (`moka`'s `try_get_with`; errors are shared via `PinnerError::duplicate`, which keeps their fatality). With a zero TTL (`--no-cache`) every call goes to the provider.
5.  **Cache Keys**: Memory keys include the action, tag and YAML key. Disk keys are additionally scoped by a namespace (`CachedProvider::with_namespace`) that `lib.rs` builds from the configured provider URLs, so results cached for github.com are never served for a GitHub Enterprise host with the same repository names.

---

## Registry Resolution (`OciRegistryProvider`)

OCI container images are resolved to digests using standard registry APIs:
*   **Image Parsing** (`parse_image_ref`): Names without a registry host go to Docker Hub (`registry-1.docker.io`, with single-segment names under `library/`); `docker.io` and `index.docker.io` are normalized to it.
*   **Authentication**: Supports Docker credentials lookup via `docker-credential` helpers (an external process, run on the blocking pool) or explicit `--oci-username`/`--oci-password` (basic auth). Explicit credentials are sent only to the `--oci-registry` host (`with_credential_registry`, default Docker Hub), and token realms must be `https` (`is_trusted_realm`; plain `http` is accepted only for loopback hosts), so an image added to a workflow cannot collect them.
*   **Docker Hub Handling**: Pre-fetches a bearer token from `auth.docker.io`, saving a round-trip.
*   **Token Challenges**: Other registries (GHCR, Quay, GCR, …) are tried directly. On a `401` with `WWW-Authenticate: Bearer realm=…,service=…,scope=…`, a token is fetched from the realm (with credentials when available) and the request is retried. This is what makes anonymous pulls of public images work.
*   **Multi-Platform Digests**: The `Accept` header lists the OCI image index and Docker manifest list types first, so a tag resolves to the digest covering every platform rather than a single-platform fallback.
*   **HEAD First**: Manifests are requested with `HEAD` (free under Docker Hub pull limits), falling back to `GET` on `405`/`501` or when the digest header is missing. The returned `Docker-Content-Digest` must be a well-formed `sha256:` digest.
*   **Registry URL Template**: Formats requests using dynamic base URLs like `https://{registry}/v2/{repository}/manifests/{tag}`.

---

## Provider Registry & Routing Logic

The `ProviderRegistry` holds the collection of remote providers. When the `Resolver` receives a dependency, it routes it using a specific precedence rule:

```
                  ┌──────────────────────────────┐
                  │   Is there an explicit       │
                  │   domain name match?         │
                  └──────────────┬───────────────┘
                                 │
                    Yes ┌────────┴────────┐ No
         ┌──────────────▼──────┐   ┌──────▼──────────────────────┐
         │ Route to matching   │   │ Is there a unique YAML key  │
         │ domain provider.    │   │ match (e.g., pipe, orbs)?   │
         │ (e.g., gitlab.com)  │   └──────────────┬──────────────┘
         └─────────────────────┘                  │
                                     Yes ┌────────┴────────┐ No
                          ┌──────────────▼──────┐   ┌──────▼───────────────┐
                          │ Route to matching   │   │ Default to:          │
                          │ key provider.       │   │ GitHub Provider      │
                          └─────────────────────┘   └──────────────────────┘
```

### Registered Providers:
Domain matching (`ProviderRegistry::route`) is a host prefix, over each provider's well-known host plus the host of its configured URL (`with_configured_host`): `gitlab.com/group/repo` or `https://codeberg.org/o/r` match, while `org/forgejo-release` does not. The host is stripped before the provider is called, so it sees `group/repo`.

1.  **GitHub** (`ReqwestGithubProvider`): Handles `github.com` references for `uses` and `image` keys, and is the fallback. Short `uses:` names in Forgejo/Gitea workflows also go here, since those runners resolve them against GitHub or a faithful mirror.
2.  **Azure** (`ReqwestAzureProvider`): Handles `task`. Azure Pipelines does not accept a commit SHA for a task, so every lookup returns a non-fatal `PinnerError::Api`: tasks are reported but never rewritten.
3.  **Bitbucket** (`ReqwestBitbucketProvider`): Handles `bitbucket.org` references and the `pipe` key. Data Center branch lookups require an exact `displayId` match.
4.  **GitLab** (`ReqwestGitLabProvider`): Handles `gitlab.com` references and the `include`/`ref`/`component` keys. Components (`host/group/project/name`) are looked up as `group/project`, and only on the configured instance (`ProviderRegistry::component_project`): any other host is a non-fatal error, since the same path there would be a different project. The latest release skips `upcoming_release` entries.
5.  **Forgejo** (`ReqwestForgejoProvider`): Handles `codeberg.org` references (domain only). Commits are resolved with `git/commits/{ref}` and releases with `releases/latest`.
6.  **CircleCI** (`ReqwestCircleCiProvider`): Handles CircleCI `orbs` through the GraphQL API. `list_tags` asks for the newest 1000 versions (`VERSION_WINDOW`) and retries with 100 if the API rejects that query. A `429` is reported as a fatal rate limit.

---

## Batch Coalescing & Concurrency (`Resolver`)

The high-level resolution engine is implemented in `Resolver` (`src/resolver/unified.rs`):

1.  **Grouping**: Before making any API requests, the resolver groups incoming `UpdateTask`s by `(action, current_tag, key)`. For example, if `actions/checkout@v3` is referenced 15 times, the resolver resolves it exactly once, eliminating duplicate requests.
2.  **Pin vs. Upgrade**:
    *   `resolve_pin` hashes mutable references. Images without a tag are pinned as `latest`. Orbs are pinned to a full published version (`resolve_orb_pin`): `@5`/`@5.1` to the newest matching `X.Y.Z`, `@volatile` to the latest release; `dev:` orbs are left alone. GitLab component versions `~latest`, `1` and `1.2` resolve to the highest matching stable tag (`resolve_component_version`), which becomes the version comment.
    *   `resolve_upgrade` picks a candidate with `select_candidate_tag` (`latest`: latest release; `major`/`minor`: highest tag within the current major or major.minor, never a pre-release unless the current version is one) and applies it only if `is_newer`. `commit` follows the default branch head.
    *   Images re-resolve the tag they track (`UpdateTask::logical_tag()`: version comment or inline `name:tag@digest` tag). A digest-pinned image with no recoverable tag is left alone.
    *   `get_upgrade_candidate` (used by `scan`) shares the same selection without the newer-than check.
3.  **Asynchronous Stream Concurrency**:
    *   Resolved groups are converted into a future stream.
    *   Uses `futures::stream::StreamExt::buffer_unordered(concurrency)` to process tasks concurrently up to the user-defined limits, preventing connection exhaustion. `--concurrency` must be at least 1, and `Resolver::new` clamps to 1 (a limit of 0 would never poll the stream).
    *   Propagates critical errors (e.g., OAuth rate limits) immediately while isolating non-fatal errors (e.g., a single invalid custom action) so that other tasks continue processing.

---

## Vulnerability & Security Auditing (`OsvClient`)

In addition to resolving references, `pinner` integrates with security auditing databases:
- **OSV Vulnerability Check**: The `OsvClient` (`src/resolver/osv.rs`) queries the OpenSSF OSV (Open Source Vulnerability) database to check if a resolved commit SHA contains known vulnerabilities or has been flagged as compromised.
- **Two lookups per action** (`Resolver::assess_dependency`): OSV does not index GitHub Actions advisories by commit; even the commit behind CVE-2025-30066 returns nothing. So besides `query_commit`, `uses:` references to GitHub (`DependencyName::github_repository`) are looked up with `query_package`. It asks for the name as written and in lowercase, because OSV names are case-sensitive, follows `next_page_token`, and skips withdrawn advisories.
- **Version matching** (`src/core/version.rs`): OSV does not evaluate versions for this ecosystem, so `OsvPackageAdvisory::applies_to` does. Only when a repository has advisories, `known_versions` picks the version of the commit: exact release tags on it (`RemoteProvider::tags_for_commit`), then an exact version comment, then partial ones. Moving tags are ignored once an exact one is known. A partial version such as `v4` is a span: `Affected` if fully inside a range, `NotAffected` if disjoint, otherwise `Unknown`. If no advisory applies but one is `Unknown`, `assess_dependency` returns an error, which `verify` lists as unchecked.
- **`tags_for_commit`** has a default that returns no tags. Only GitHub implements it; `CachedProvider` and `UnifiedProvider` must forward it.
- **Vulnerability Checks during Verification & Scanning**: Used by the `verify` command (with `--check-osv`, also available via GitHub Action `check-osv: true`) and the `scan` command to flag and blacklist compromised hashes. Both use the shared `Resolver::assess_dependency`, which returns an `OsvAssessment`. Its `OsvVerdict` is `Compromised` for `MAL-` advisories and those classified as CWE-506 (embedded malicious code), `Vulnerable` for any other advisory, and `Clean` otherwise. Only advisories without CWE identifiers are classified by keywords in their text (malicious, backdoor, hijacked, …). The OSV client sends a `pinner` user-agent and uses the standard retry policy. In `scan`, a failed lookup is reported as a warning and the reference is neither vetted nor blacklisted. In `verify --check-osv`, a failed lookup (and, in strict mode, a failed signature lookup) is listed in `VerificationResult::unchecked`, which makes verification fail.


