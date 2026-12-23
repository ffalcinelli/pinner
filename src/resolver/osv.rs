use crate::core::version::{check_range, check_version_list, Applicability, RangeEvent};
use crate::error::PinnerError;
use crate::resolver::provider::{decode_cached_value, encode_cached_value, MAX_PAGES};
use moka::future::Cache;
use reqwest_middleware::ClientWithMiddleware;
use std::path::PathBuf;
use std::time::Duration;

/// How OSV advisories classify a commit.
///
/// Ordered by severity, so the worst verdict of several advisories is their maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OsvVerdict {
    /// No advisories.
    Clean,
    /// Ordinary vulnerabilities (CVEs and similar).
    Vulnerable,
    /// A malicious or hijacked release (supply-chain compromise).
    Compromised,
}

/// A single OSV advisory affecting a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsvAdvisory {
    /// Advisory identifier (e.g. `GHSA-…`, `MAL-…`).
    pub id: String,
    /// One-line summary, empty if OSV provides none.
    pub summary: String,
    /// Whether the advisory describes a supply-chain compromise.
    pub compromise: bool,
}

/// The classified OSV result for a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsvAssessment {
    /// The most severe verdict across all advisories.
    pub verdict: OsvVerdict,
    /// Every advisory returned by OSV.
    pub advisories: Vec<OsvAdvisory>,
}

impl OsvAssessment {
    /// An assessment with no advisories.
    pub fn clean() -> Self {
        Self {
            verdict: OsvVerdict::Clean,
            advisories: Vec::new(),
        }
    }

    /// Adds an advisory (unless already present), raising the verdict accordingly.
    pub fn add(&mut self, advisory: OsvAdvisory) {
        let verdict = if advisory.compromise {
            OsvVerdict::Compromised
        } else {
            OsvVerdict::Vulnerable
        };
        self.verdict = self.verdict.max(verdict);
        if !self.advisories.iter().any(|a| a.id == advisory.id) {
            self.advisories.push(advisory);
        }
    }

    /// Advisory identifiers, for compact reporting.
    pub fn ids(&self) -> Vec<String> {
        self.advisories.iter().map(|a| a.id.clone()).collect()
    }
}

/// Words in an OSV advisory that indicate a supply-chain compromise rather than a
/// regular vulnerability. Only used for advisories without a CWE classification.
const COMPROMISE_KEYWORDS: [&str; 6] = [
    "malicious",
    "compromised",
    "backdoor",
    "malware",
    "hijacked",
    "exfiltrat",
];

/// CWE of advisories about embedded malicious code.
const MALICIOUS_CODE_CWE: &str = "CWE-506";

/// OSV ecosystem of the actions published on GitHub.
const GITHUB_ACTIONS: &str = "GitHub Actions";

#[derive(serde::Deserialize)]
struct OsvResponse {
    #[serde(default)]
    vulns: Option<Vec<OsvVulnerability>>,
}

#[derive(serde::Deserialize)]
struct OsvVulnerability {
    id: String,
    summary: Option<String>,
    details: Option<String>,
    withdrawn: Option<String>,
    #[serde(default)]
    affected: Vec<OsvAffected>,
    database_specific: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct OsvAffected {
    package: Option<OsvPackage>,
    #[serde(default)]
    ranges: Vec<OsvRange>,
    #[serde(default)]
    versions: Vec<String>,
}

#[derive(serde::Deserialize)]
struct OsvPackage {
    ecosystem: String,
    name: String,
}

#[derive(serde::Deserialize)]
struct OsvRange {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    events: Vec<OsvEvent>,
}

#[derive(serde::Deserialize)]
struct OsvEvent {
    introduced: Option<String>,
    fixed: Option<String>,
    last_affected: Option<String>,
}

impl OsvVulnerability {
    /// Returns true if the advisory describes a supply-chain compromise.
    ///
    /// Reviewed advisories carry CWE identifiers, which decide on their own: the text
    /// of an ordinary injection bug often mentions a "malicious" file name.
    fn is_compromise(&self) -> bool {
        if self.id.starts_with("MAL-") {
            return true;
        }
        let cwes: Vec<&str> = self
            .database_specific
            .as_ref()
            .and_then(|d| d.get("cwe_ids"))
            .and_then(|c| c.as_array())
            .map(|ids| ids.iter().filter_map(|id| id.as_str()).collect())
            .unwrap_or_default();
        if !cwes.is_empty() {
            return cwes.contains(&MALICIOUS_CODE_CWE);
        }
        let text = format!(
            "{} {}",
            self.summary.as_deref().unwrap_or_default(),
            self.details.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        COMPROMISE_KEYWORDS.iter().any(|k| text.contains(k))
    }

    fn to_advisory(&self) -> OsvAdvisory {
        OsvAdvisory {
            id: self.id.clone(),
            summary: self.summary.clone().unwrap_or_default(),
            compromise: self.is_compromise(),
        }
    }
}

/// An advisory about a package, with the versions it affects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsvPackageAdvisory {
    /// The advisory itself.
    pub advisory: OsvAdvisory,
    ranges: Vec<Vec<RangeEvent>>,
    versions: Vec<String>,
}

impl OsvPackageAdvisory {
    /// Checks whether the advisory applies to a commit known by `versions`. If it is
    /// known by several, the most severe answer wins; if by none, it is unknown.
    pub fn applies_to(&self, versions: &[String]) -> Applicability {
        versions
            .iter()
            .map(|v| self.applies_to_version(v))
            .max()
            .unwrap_or(Applicability::Unknown)
    }

    fn applies_to_version(&self, version: &str) -> Applicability {
        let by_range = self.ranges.iter().map(|r| check_range(version, r));
        let by_list =
            (!self.versions.is_empty()).then(|| check_version_list(version, &self.versions));
        by_range
            .chain(by_list)
            .max()
            // The advisory names the package without saying which versions.
            .unwrap_or(Applicability::Unknown)
    }
}

fn parse_response(body: &str) -> Result<Vec<OsvVulnerability>, PinnerError> {
    let response: OsvResponse = serde_json::from_str(body)
        .map_err(|e| PinnerError::Api(format!("Invalid OSV response: {}", e)))?;
    Ok(response.vulns.unwrap_or_default())
}

/// Classifies an OSV `/v1/query` response body for a commit.
///
/// An advisory is a compromise when it comes from OSV's malicious-packages database
/// (`MAL-` identifiers) or is classified as embedded malicious code (CWE-506).
/// Advisories without any CWE are compromises if their text mentions malicious,
/// backdoored, hijacked or exfiltrating code. Any other advisory is an ordinary
/// vulnerability. `verify` and `scan` both use this, so they always agree.
pub fn assess_osv_response(body: &str) -> Result<OsvAssessment, PinnerError> {
    let mut assessment = OsvAssessment::clean();
    for vuln in parse_response(body)? {
        assessment.add(vuln.to_advisory());
    }
    Ok(assessment)
}

/// Extracts the advisories about the GitHub action `repository` from a response body.
///
/// One advisory can cover several packages, so only the entries naming this
/// repository count. Withdrawn advisories are skipped.
fn parse_package_advisories(
    body: &str,
    repository: &str,
) -> Result<Vec<OsvPackageAdvisory>, PinnerError> {
    let mut advisories = Vec::new();
    for vuln in parse_response(body)? {
        if vuln.withdrawn.is_some() {
            continue;
        }
        let mut ranges = Vec::new();
        let mut versions = Vec::new();
        for affected in &vuln.affected {
            let names_repository = affected.package.as_ref().is_some_and(|p| {
                p.ecosystem == GITHUB_ACTIONS && p.name.eq_ignore_ascii_case(repository)
            });
            if !names_repository {
                continue;
            }
            versions.extend(affected.versions.iter().cloned());
            // `GIT` ranges list commits, which the commit query already covers.
            for range in affected.ranges.iter().filter(|r| r.kind != "GIT") {
                let mut events = Vec::new();
                for e in &range.events {
                    events.extend(e.introduced.clone().map(RangeEvent::Introduced));
                    events.extend(e.fixed.clone().map(RangeEvent::Fixed));
                    events.extend(e.last_affected.clone().map(RangeEvent::LastAffected));
                }
                ranges.push(events);
            }
        }
        advisories.push(OsvPackageAdvisory {
            advisory: vuln.to_advisory(),
            ranges,
            versions,
        });
    }
    Ok(advisories)
}

/// Client to query the OSV database with in-memory and on-disk caching.
pub struct OsvClient {
    client: ClientWithMiddleware,
    memory_cache: Cache<String, String>,
    disk_cache_path: Option<PathBuf>,
    offline: bool,
    ttl: Duration,
}

impl OsvClient {
    /// Creates a new `OsvClient`.
    pub fn new(disk_cache_path: Option<PathBuf>, offline: bool, ttl: Duration) -> Self {
        let memory_ttl = if ttl > Duration::from_secs(0) {
            ttl
        } else {
            Duration::from_secs(1)
        };

        let client = crate::resolver::provider::http_client_builder()
            .build()
            .unwrap_or_else(|e| {
                tracing::warn!(
                    "Failed to configure the OSV HTTP client ({}); using defaults",
                    e
                );
                reqwest::Client::new()
            });
        Self {
            client: crate::resolver::provider::with_retries(client),
            memory_cache: Cache::builder()
                .max_capacity(1000)
                .time_to_live(memory_ttl)
                .build(),
            disk_cache_path,
            offline,
            ttl,
        }
    }

    /// Queries OSV for a commit and classifies the advisories.
    pub async fn assess_commit(&self, commit: &str) -> Result<OsvAssessment, PinnerError> {
        match self.query_commit(commit).await? {
            Some(body) => assess_osv_response(&body),
            None => Ok(OsvAssessment::clean()),
        }
    }

    /// Queries OSV for vulnerability info for a given commit SHA.
    ///
    /// If caching is enabled and a cache entry exists, returns the cached JSON string.
    pub async fn query_commit(&self, commit: &str) -> Result<Option<String>, PinnerError> {
        let body = self
            .query(
                &format!("osv:commit:{}", commit),
                &format!("commit {}", commit),
                serde_json::json!({ "commit": commit }),
            )
            .await?;
        Ok(Some(body))
    }

    /// Queries OSV for the advisories about the GitHub action `owner/repo`.
    ///
    /// OSV does not index these by commit, nor evaluate their version ranges, so all
    /// of them are returned for the caller to match with
    /// [`OsvPackageAdvisory::applies_to`].
    pub async fn query_package(
        &self,
        repository: &str,
    ) -> Result<Vec<OsvPackageAdvisory>, PinnerError> {
        let mut advisories: Vec<OsvPackageAdvisory> = Vec::new();
        // OSV compares names case-sensitively, but GitHub does not, so a reference
        // may be written differently. Advisories mostly use the lowercase name.
        let mut names = vec![repository.to_string(), repository.to_ascii_lowercase()];
        names.dedup();
        for name in names {
            let body = self
                .query(
                    &format!("osv:package:{}:{}", GITHUB_ACTIONS, name),
                    &name,
                    serde_json::json!({
                        "package": { "ecosystem": GITHUB_ACTIONS, "name": name }
                    }),
                )
                .await?;
            for found in parse_package_advisories(&body, repository)? {
                if !advisories
                    .iter()
                    .any(|a| a.advisory.id == found.advisory.id)
                {
                    advisories.push(found);
                }
            }
        }
        Ok(advisories)
    }

    /// Returns the response body for `query`, from the caches if possible. `subject`
    /// names what is looked up in error messages.
    async fn query(
        &self,
        cache_key: &str,
        subject: &str,
        query: serde_json::Value,
    ) -> Result<String, PinnerError> {
        let caching = !self.ttl.is_zero();
        if caching {
            if let Some(cached) = self.memory_cache.get(cache_key).await {
                return Ok(cached);
            }
            if let Some(path) = &self.disk_cache_path {
                if let Ok(data) = cacache::read(path, cache_key).await {
                    if let Some(val) = decode_cached_value(&data, self.ttl) {
                        self.memory_cache
                            .insert(cache_key.to_string(), val.clone())
                            .await;
                        return Ok(val);
                    }
                }
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request to OSV for {} is disabled in offline mode",
                subject
            )));
        }

        let body = self.fetch_all_pages(subject, query).await?;

        if caching {
            self.memory_cache
                .insert(cache_key.to_string(), body.clone())
                .await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&body);
                let _ = cacache::write(path, cache_key, encoded.as_bytes()).await;
            }
        }
        Ok(body)
    }

    /// Sends `query`, following `next_page_token`. A single page is returned as
    /// received; several are merged into one `{"vulns": [...]}` document.
    async fn fetch_all_pages(
        &self,
        subject: &str,
        mut query: serde_json::Value,
    ) -> Result<String, PinnerError> {
        #[derive(serde::Deserialize)]
        struct Page {
            #[serde(default)]
            vulns: Option<Vec<serde_json::Value>>,
            next_page_token: Option<String>,
        }

        let mut merged = Vec::new();
        for page_number in 0..MAX_PAGES {
            let body = self.post(&query).await?;
            let page: Page = serde_json::from_str(&body)
                .map_err(|e| PinnerError::Api(format!("Invalid OSV response: {}", e)))?;
            let token = page.next_page_token.filter(|t| !t.is_empty());
            if page_number == 0 && token.is_none() {
                return Ok(body);
            }
            merged.extend(page.vulns.unwrap_or_default());
            match token {
                Some(token) => query["page_token"] = token.into(),
                None => return Ok(serde_json::json!({ "vulns": merged }).to_string()),
            }
        }
        // A truncated list could hide the one advisory that matters.
        Err(PinnerError::Api(format!(
            "OSV returned more than {} pages for {}",
            MAX_PAGES, subject
        )))
    }

    async fn post(&self, query: &serde_json::Value) -> Result<String, PinnerError> {
        let base_url = std::env::var("PINNER_OSV_URL")
            .unwrap_or_else(|_| "https://api.osv.dev/v1/query".to_string());

        let response = self
            .client
            .post(&base_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(query.to_string())
            .send()
            .await
            .map_err(|e| PinnerError::Api(format!("Failed to send OSV request: {}", e)))?;

        if !response.status().is_success() {
            return Err(PinnerError::Api(format!(
                "OSV API returned error status: {}",
                response.status()
            )));
        }

        response
            .text()
            .await
            .map_err(|e| PinnerError::Api(format!("Failed to read OSV response body: {}", e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Server;
    use tempfile::tempdir;

    #[tokio::test]
    #[serial_test::serial]
    async fn test_osv_query_uncached() {
        let mut server = Server::new_async().await;
        let response_body = r#"{"vulns":[]}"#;

        let _m = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"hash123"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(response_body)
            .create_async()
            .await;

        std::env::set_var("PINNER_OSV_URL", server.url());

        let client = OsvClient::new(None, false, Duration::from_secs(0));
        let res = client.query_commit("hash123").await.unwrap().unwrap();
        assert_eq!(res, response_body);

        std::env::remove_var("PINNER_OSV_URL");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_osv_query_cached_memory() {
        let mut server = Server::new_async().await;
        let response_body = r#"{"vulns":[{"id":"VULN-1"}]}"#;

        let _m = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"hash123"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(response_body)
            .expect(1) // Request should only be made ONCE
            .create_async()
            .await;

        std::env::set_var("PINNER_OSV_URL", server.url());

        let client = OsvClient::new(None, false, Duration::from_secs(3600));

        // First call - misses cache, hits server
        let res1 = client.query_commit("hash123").await.unwrap().unwrap();
        assert_eq!(res1, response_body);

        // Second call - hits memory cache
        let res2 = client.query_commit("hash123").await.unwrap().unwrap();
        assert_eq!(res2, response_body);

        std::env::remove_var("PINNER_OSV_URL");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_osv_query_cached_disk() {
        let mut server = Server::new_async().await;
        let response_body = r#"{"vulns":[]}"#;

        let _m = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"hash_disk"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(response_body)
            .expect(1) // Request should only be made ONCE
            .create_async()
            .await;

        std::env::set_var("PINNER_OSV_URL", server.url());

        let tmp = tempdir().unwrap();
        let client1 = OsvClient::new(
            Some(tmp.path().to_path_buf()),
            false,
            Duration::from_secs(3600),
        );

        // First call - misses cache, writes to disk
        let res1 = client1.query_commit("hash_disk").await.unwrap().unwrap();
        assert_eq!(res1, response_body);

        // Create a new client pointing to the same disk path to bypass memory cache
        let client2 = OsvClient::new(
            Some(tmp.path().to_path_buf()),
            false,
            Duration::from_secs(3600),
        );

        // Second call - hits disk cache
        let res2 = client2.query_commit("hash_disk").await.unwrap().unwrap();
        assert_eq!(res2, response_body);

        std::env::remove_var("PINNER_OSV_URL");
    }

    #[tokio::test]
    async fn test_osv_query_offline_error() {
        let client = OsvClient::new(None, true, Duration::from_secs(3600));
        let res = client.query_commit("hash123").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));
    }

    #[test]
    fn test_assess_osv_response() {
        assert_eq!(
            assess_osv_response(r#"{"vulns":[]}"#).unwrap(),
            OsvAssessment::clean()
        );
        assert_eq!(assess_osv_response("{}").unwrap(), OsvAssessment::clean());

        let cve =
            assess_osv_response(r#"{"vulns":[{"id":"GHSA-1","summary":"Denial of service"}]}"#)
                .unwrap();
        assert_eq!(cve.verdict, OsvVerdict::Vulnerable);
        assert_eq!(cve.ids(), vec!["GHSA-1"]);
        assert!(!cve.advisories[0].compromise);

        let mixed = assess_osv_response(
            r#"{"vulns":[
                {"id":"GHSA-1","summary":"Denial of service"},
                {"id":"GHSA-2","summary":"Release","details":"The tag was HIJACKED to exfiltrate secrets"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(mixed.verdict, OsvVerdict::Compromised);
        assert!(mixed.advisories[1].compromise);

        let mal = assess_osv_response(r#"{"vulns":[{"id":"MAL-2025-1"}]}"#).unwrap();
        assert_eq!(mal.verdict, OsvVerdict::Compromised);

        assert!(assess_osv_response("not json").is_err());
    }

    #[test]
    fn test_compromise_is_decided_by_cwe_when_present() {
        // GHSA-9p44-j4g5-cfx5: an ordinary injection bug whose text says "malicious".
        let injection = assess_osv_response(
            r#"{"vulns":[{"id":"GHSA-1","details":"a malicious file name",
                "database_specific":{"cwe_ids":["CWE-78"]}}]}"#,
        )
        .unwrap();
        assert_eq!(injection.verdict, OsvVerdict::Vulnerable);

        let hijacked = assess_osv_response(
            r#"{"vulns":[{"id":"GHSA-2","summary":"secrets in logs",
                "database_specific":{"cwe_ids":["CWE-506"]}}]}"#,
        )
        .unwrap();
        assert_eq!(hijacked.verdict, OsvVerdict::Compromised);
    }

    #[test]
    fn test_package_advisories_use_only_the_named_package() {
        let body = r#"{"vulns":[
            {"id":"GHSA-1","affected":[
                {"package":{"ecosystem":"Go","name":"github.com/o/a"},"versions":["0.69.4"]},
                {"package":{"ecosystem":"GitHub Actions","name":"o/a"},
                 "ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"0"},{"fixed":"0.35.0"}]}]},
                {"package":{"ecosystem":"GitHub Actions","name":"o/b"},
                 "ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"0"}]}]}
            ]},
            {"id":"GHSA-2","withdrawn":"2025-01-01T00:00:00Z","affected":[
                {"package":{"ecosystem":"GitHub Actions","name":"o/a"}}]}
        ]}"#;
        let found = parse_package_advisories(body, "O/A").unwrap();
        assert_eq!(found.len(), 1);
        let applies = |v: &str| found[0].applies_to(&[v.to_string()]);
        assert_eq!(applies("v0.34.0"), Applicability::Affected);
        assert_eq!(applies("v0.35.0"), Applicability::NotAffected);
        assert_eq!(found[0].applies_to(&[]), Applicability::Unknown);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_query_package_merges_pages_and_name_spellings() {
        let mut server = Server::new_async().await;
        let vuln = |id: &str| {
            format!(
                r#"{{"id":"{id}","affected":[{{"package":{{"ecosystem":"GitHub Actions","name":"org/act"}},"versions":["1.0.0"]}}]}}"#
            )
        };
        let query = |name: &str, token: &str| {
            mockito::Matcher::JsonString(format!(
                r#"{{"package":{{"ecosystem":"GitHub Actions","name":"{name}"}}{token}}}"#
            ))
        };
        let _as_written = server
            .mock("POST", "/")
            .match_body(query("Org/Act", ""))
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let _page1 = server
            .mock("POST", "/")
            .match_body(query("org/act", ""))
            .with_body(format!(
                r#"{{"vulns":[{}],"next_page_token":"p2"}}"#,
                vuln("GHSA-1")
            ))
            .expect(1)
            .create_async()
            .await;
        let _page2 = server
            .mock("POST", "/")
            .match_body(query("org/act", r#","page_token":"p2""#))
            .with_body(format!(r#"{{"vulns":[{}]}}"#, vuln("GHSA-2")))
            .expect(1)
            .create_async()
            .await;

        std::env::set_var("PINNER_OSV_URL", server.url());
        let client = OsvClient::new(None, false, Duration::from_secs(3600));
        for _ in 0..2 {
            // The second round is served from memory.
            let found = client.query_package("Org/Act").await.unwrap();
            let ids: Vec<_> = found.iter().map(|a| a.advisory.id.as_str()).collect();
            assert_eq!(ids, vec!["GHSA-1", "GHSA-2"]);
        }
        std::env::remove_var("PINNER_OSV_URL");
        _as_written.assert_async().await;
        _page1.assert_async().await;
        _page2.assert_async().await;
    }
}
