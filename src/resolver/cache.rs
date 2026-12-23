//! The caching decorator for [`RemoteProvider`]s: `moka` in memory, `cacache` on disk.

use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::RemoteProvider;
use async_trait::async_trait;
use moka::future::Cache;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// A decorator that adds caching to any [`RemoteProvider`].
///
/// It uses the `moka` library for high-performance, asynchronous in-memory caching,
/// and `cacache` for persistent disk-based caching.
/// This significantly reduces the number of API calls when the same dependency
/// is used multiple times across different files in a project, and across different runs.
pub struct CachedProvider<T: RemoteProvider> {
    inner: T,
    sha_cache: Cache<(DependencyName, String, String), DependencyRef>,
    release_cache: Cache<(DependencyName, String), String>,
    branch_cache: Cache<(DependencyName, String), BranchName>,
    /// Tag lists, kept in memory only (a fresh list per run) and shared by
    /// concurrent lookups, e.g. `checkout@v3` and `checkout@v4` upgraded together.
    /// Unused with a zero TTL (`--no-cache`).
    tags_cache: Cache<(DependencyName, String), Arc<Vec<String>>>,
    disk_cache_path: Option<PathBuf>,
    namespace: String,
    offline: bool,
    ttl: Duration,
}

impl<T: RemoteProvider> CachedProvider<T> {
    /// Wraps a provider with a cache.
    ///
    /// Default TTL for memory caches is 1 hour. Persistent disk cache is stored in the provided path if any.
    pub fn new(inner: T, disk_cache_path: Option<PathBuf>, offline: bool, ttl: Duration) -> Self {
        let memory_ttl = if ttl > Duration::from_secs(0) {
            ttl
        } else {
            Duration::from_secs(1)
        };
        Self {
            inner,
            sha_cache: Cache::builder()
                .max_capacity(1000)
                .time_to_live(memory_ttl)
                .build(),
            release_cache: Cache::builder()
                .max_capacity(500)
                .time_to_live(memory_ttl)
                .build(),
            branch_cache: Cache::builder()
                .max_capacity(500)
                .time_to_live(memory_ttl)
                .build(),
            tags_cache: Cache::builder()
                .max_capacity(200)
                .time_to_live(memory_ttl)
                .build(),
            disk_cache_path,
            namespace: String::new(),
            offline,
            ttl,
        }
    }

    /// Scopes disk cache entries to `namespace`, typically derived from the configured
    /// provider URLs, so results cached for one host (e.g. github.com) are never served
    /// for another (e.g. a GitHub Enterprise instance) with the same repository names.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    fn disk_key(&self, kind: &str, parts: &[&str]) -> String {
        let mut key = String::new();
        if !self.namespace.is_empty() {
            key.push_str(&self.namespace);
            key.push('|');
        }
        key.push_str(kind);
        for part in parts {
            key.push(':');
            key.push_str(part);
        }
        key
    }

    /// Reads from the disk cache, returning the decoded value if it's within TTL.
    async fn try_read_disk_cache(&self, disk_key: &str) -> Option<String> {
        if let Some(path) = &self.disk_cache_path {
            if let Ok(data) = cacache::read(path, disk_key).await {
                return decode_cached_value(&data, self.ttl);
            }
        }
        None
    }
}

pub(crate) fn encode_cached_value(value: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{}:{}", now, value)
}

pub(crate) fn decode_cached_value(data: &[u8], ttl: Duration) -> Option<String> {
    let s = String::from_utf8_lossy(data);
    let parts: Vec<&str> = s.splitn(2, ':').collect();
    if parts.len() == 2 {
        if let Ok(timestamp) = parts[0].parse::<u64>() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if now >= timestamp && now - timestamp < ttl.as_secs() {
                return Some(parts[1].to_string());
            }
        }
    }
    None
}

#[async_trait]
impl<T: RemoteProvider> RemoteProvider for CachedProvider<T> {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        let mem_key = (action.clone(), tag.to_string(), key.to_string());
        let disk_key = self.disk_key("sha", &[&action.0, tag, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(sha) = self.sha_cache.get(&mem_key).await {
                return Ok(sha);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                let sha = DependencyRef::from(val);
                self.sha_cache.insert(mem_key, sha.clone()).await;
                return Ok(sha);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for commit SHA of {}@{} is disabled in offline mode",
                action, tag
            )));
        }

        let sha = self.inner.get_commit_sha(action, tag, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.sha_cache.insert(mem_key, sha.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&sha.to_string());
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(sha)
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        let mem_key = (action.clone(), key.to_string());
        let disk_key = self.disk_key("release", &[&action.0, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(tag) = self.release_cache.get(&mem_key).await {
                return Ok(tag);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                self.release_cache.insert(mem_key, val.clone()).await;
                return Ok(val);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for latest release of {} is disabled in offline mode",
                action
            )));
        }

        let tag = self.inner.get_latest_release(action, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.release_cache.insert(mem_key, tag.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&tag);
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(tag)
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for listing tags of {} is disabled in offline mode",
                action
            )));
        }
        // Tag lists are not cached on disk, to avoid stale version lists, and
        // `--no-cache` (ttl 0) skips the in-memory cache too.
        if self.ttl.is_zero() {
            return self.inner.list_tags(action, key).await;
        }
        let mem_key = (action.clone(), key.to_string());
        let tags = self
            .tags_cache
            .try_get_with(mem_key, async {
                self.inner.list_tags(action, key).await.map(Arc::new)
            })
            .await
            .map_err(|e| e.duplicate())?;
        Ok(tags.as_ref().clone())
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<BranchName, PinnerError> {
        let mem_key = (action.clone(), key.to_string());
        let disk_key = self.disk_key("branch", &[&action.0, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(branch) = self.branch_cache.get(&mem_key).await {
                return Ok(branch);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                let branch = BranchName(val);
                self.branch_cache.insert(mem_key, branch.clone()).await;
                return Ok(branch);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for default branch of {} is disabled in offline mode",
                action
            )));
        }

        let branch = self.inner.get_default_branch(action, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.branch_cache.insert(mem_key, branch.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&branch.0);
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(branch)
    }
    /// Not cached: it is only called for the few dependencies that have advisories.
    async fn tags_for_commit(
        &self,
        action: &DependencyName,
        sha: &str,
        key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for the tags of {}@{} is disabled in offline mode",
                action, sha
            )));
        }
        self.inner.tags_for_commit(action, sha, key).await
    }
}
