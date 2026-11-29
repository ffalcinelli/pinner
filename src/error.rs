use thiserror::Error;

/// Custom error type for Pinner operations.
#[derive(Error, Debug)]
pub enum PinnerError {
    /// IO-related errors (file reading, writing, etc.).
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// Errors returned by a remote provider API.
    #[error("API error: {0}")]
    Api(String),
    /// Errors during YAML parsing (using tree-sitter).
    #[error("Parse error: {0}")]
    Parse(String),
    /// Specified workflow path not found on the file system.
    #[error("Path not found: {0}")]
    PathNotFound(String),
    /// Unpinned dependencies found during a `verify` command.
    #[error("Verification failed: {0}")]
    VerificationFailed(String),
    /// Errors from the `ignore` crate during directory walking.
    #[error("Ignore error: {0}")]
    Ignore(#[from] ignore::Error),
    /// Configuration related errors (e.g., invalid CLI arguments or config file).
    #[error("Config error: {0}")]
    Config(String),
    /// API rate limit errors (often includes a reset time).
    #[error("Rate limit error: {0}")]
    RateLimit(String),
    /// Authentication errors (invalid or missing tokens).
    #[error("Authentication error: {0}")]
    Authentication(String),
    /// Operations that are not supported for a specific provider or dependency.
    #[error("Unsupported operation: {0}")]
    Unsupported(String),
    /// Errors specific to OCI container registries.
    #[error("Registry error: {0}")]
    Registry(String),
    /// Low-level HTTP errors from `reqwest`.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    /// Errors from the `reqwest-middleware` stack.
    #[error("Middleware error: {0}")]
    Middleware(#[from] reqwest_middleware::Error),
    /// Network operations are disabled in offline mode.
    #[error("Offline error: {0}")]
    Offline(String),
    /// An interactive prompt could not be shown (e.g. no terminal attached).
    #[error("Interactive prompt failed: {0}")]
    Prompt(String),
    /// A git command failed, or the repository is not in a usable state.
    #[error("Git error: {0}")]
    Git(String),
}

impl PinnerError {
    /// Returns true if the error is a `PathNotFound` error.
    pub fn is_path_not_found(&self) -> bool {
        matches!(self, PinnerError::PathNotFound(_))
    }

    /// Returns an actionable suggestion to show the user alongside the error, if any.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            PinnerError::PathNotFound(_) => {
                Some("Ensure the specified path exists and is accessible.")
            }
            PinnerError::Config(_) => {
                Some("Check .pinner.toml, PINNER_* environment variables and command-line flags.")
            }
            PinnerError::Authentication(_) => Some(
                "Use a token that is valid, not expired, and authorized for the repository (e.g. SSO approval).",
            ),
            PinnerError::Offline(_) => Some(
                "Offline mode is enabled by --offline, PINNER_OFFLINE or `offline = true` in .pinner.toml; remove that setting to go online. An online run also fills the cache for later offline runs.",
            ),
            PinnerError::Prompt(_) => Some("Pass --yes to run without prompting."),
            _ => None,
        }
    }

    /// Returns an owned copy of this error with the same message and fatality, for
    /// errors shared between callers (e.g. through a deduplicating cache).
    ///
    /// Wrapped library errors cannot be cloned, so `Io` keeps its kind and message,
    /// `Ignore` becomes `Parse` (both fatal) and `Http`/`Middleware` become `Api`
    /// (all non-fatal).
    pub fn duplicate(&self) -> PinnerError {
        use PinnerError::*;
        match self {
            Io(e) => Io(std::io::Error::new(e.kind(), e.to_string())),
            Api(m) => Api(m.clone()),
            Parse(m) => Parse(m.clone()),
            PathNotFound(m) => PathNotFound(m.clone()),
            VerificationFailed(m) => VerificationFailed(m.clone()),
            Ignore(e) => Parse(e.to_string()),
            Config(m) => Config(m.clone()),
            RateLimit(m) => RateLimit(m.clone()),
            Authentication(m) => Authentication(m.clone()),
            Unsupported(m) => Unsupported(m.clone()),
            Registry(m) => Registry(m.clone()),
            Http(e) => Api(e.to_string()),
            Middleware(e) => Api(e.to_string()),
            Offline(m) => Offline(m.clone()),
            Prompt(m) => Prompt(m.clone()),
            Git(m) => Git(m.clone()),
        }
    }

    /// Returns true if the error should stop the entire process (e.g., rate limits).
    ///
    /// Some errors (like a 404 for a single repository) are considered non-fatal
    /// during a batch operation, and the pipeline will continue with a warning.
    pub fn is_fatal(&self) -> bool {
        match self {
            PinnerError::RateLimit(_) => true,
            PinnerError::Authentication(_) => true,
            PinnerError::Config(_) => true,
            PinnerError::Io(_) => true,
            PinnerError::Parse(_) => true,
            PinnerError::PathNotFound(_) => true,
            PinnerError::VerificationFailed(_) => true,
            PinnerError::Ignore(_) => true,
            PinnerError::Unsupported(_) => true,
            PinnerError::Offline(_) => true,
            PinnerError::Prompt(_) => true,
            PinnerError::Git(_) => true,
            // Generic API errors (like 404) or Registry errors for a single image are not fatal
            PinnerError::Api(_) => false,
            PinnerError::Registry(_) => false,
            PinnerError::Http(_) => false,
            PinnerError::Middleware(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn test_error_display() {
        let err = PinnerError::Api("failed".to_string());
        assert_eq!(format!("{}", err), "API error: failed");
        assert!(!err.is_path_not_found());

        let err = PinnerError::Parse("yaml".to_string());
        assert_eq!(format!("{}", err), "Parse error: yaml");

        let err = PinnerError::PathNotFound("path/to/wf".to_string());
        assert_eq!(format!("{}", err), "Path not found: path/to/wf");
        assert!(err.is_path_not_found());

        let err = PinnerError::Config("invalid".to_string());
        assert_eq!(format!("{}", err), "Config error: invalid");

        let err = PinnerError::VerificationFailed("unpinned".to_string());
        assert_eq!(format!("{}", err), "Verification failed: unpinned");

        let err = PinnerError::RateLimit("exceeded".to_string());
        assert_eq!(format!("{}", err), "Rate limit error: exceeded");
    }

    #[test]
    fn test_error_is_fatal() {
        assert!(PinnerError::RateLimit("".into()).is_fatal());
        assert!(PinnerError::Config("".into()).is_fatal());
        assert!(PinnerError::Io(io::Error::other("")).is_fatal());
        assert!(PinnerError::Parse("".into()).is_fatal());
        assert!(PinnerError::PathNotFound("".into()).is_fatal());
        assert!(PinnerError::VerificationFailed("".into()).is_fatal());
        assert!(PinnerError::Ignore(ignore::Error::Io(io::Error::other(""))).is_fatal());
        assert!(!PinnerError::Api("".into()).is_fatal());
    }

    #[test]
    fn test_error_is_fatal_exhaustive() {
        assert!(PinnerError::Authentication("".into()).is_fatal());
        assert!(PinnerError::Unsupported("".into()).is_fatal());
        assert!(PinnerError::Offline("".into()).is_fatal());
        assert!(PinnerError::Prompt("".into()).is_fatal());
        assert!(PinnerError::Git("".into()).is_fatal());
        assert!(!PinnerError::Registry("".into()).is_fatal());
    }

    #[test]
    fn test_error_hint() {
        assert!(PinnerError::PathNotFound("ci.yml".into())
            .hint()
            .unwrap()
            .contains("specified path exists"));

        assert!(PinnerError::Config("".into()).hint().is_some());
        assert!(PinnerError::Authentication("".into()).hint().is_some());
        assert!(PinnerError::Offline("".into())
            .hint()
            .unwrap()
            .contains("offline = true"));
        assert!(PinnerError::Prompt("".into())
            .hint()
            .unwrap()
            .contains("--yes"));

        // Rate-limit messages already name the provider's token variable.
        assert!(PinnerError::RateLimit("".into()).hint().is_none());
        assert!(PinnerError::VerificationFailed("".into()).hint().is_none());
        assert!(PinnerError::Api("".into()).hint().is_none());
    }

    #[test]
    fn test_duplicate_keeps_message_and_fatality() {
        let errors = [
            PinnerError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "gone")),
            PinnerError::Api("a".into()),
            PinnerError::RateLimit("r".into()),
            PinnerError::Authentication("t".into()),
            PinnerError::Offline("o".into()),
            PinnerError::Git("g".into()),
        ];
        for e in errors {
            let d = e.duplicate();
            assert_eq!(d.to_string(), e.to_string());
            assert_eq!(d.is_fatal(), e.is_fatal());
        }
    }

    #[tokio::test]
    async fn test_error_is_fatal_async() {
        let reqwest_err1 = reqwest::Client::new()
            .get("http://127.0.0.1:9")
            .send()
            .await
            .unwrap_err();
        let reqwest_err2 = reqwest::Client::new()
            .get("http://127.0.0.1:9")
            .send()
            .await
            .unwrap_err();
        let middleware_err = reqwest_middleware::Error::Reqwest(reqwest_err2);

        assert!(!PinnerError::Http(reqwest_err1).is_fatal());
        assert!(!PinnerError::Middleware(middleware_err).is_fatal());
    }

    #[test]
    fn test_error_from_io() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "not found");
        let err = PinnerError::from(io_err);
        assert!(matches!(err, PinnerError::Io(_)));
        assert!(format!("{}", err).contains("IO error: not found"));
    }

    #[test]
    fn test_error_from_ignore() {
        let io_err = io::Error::other("ignore err");
        let err = PinnerError::Ignore(ignore::Error::Io(io_err));
        assert!(format!("{}", err).contains("Ignore error"));
    }
}
