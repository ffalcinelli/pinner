//! Relaxed version parsing and vulnerability range matching.
//!
//! CI dependencies are often referenced by partial versions (`v4`, `1.2`), which
//! stand for a whole span of releases rather than a single one. The matching here
//! keeps that distinction, so "maybe affected" is never reported as "not affected".

use semver::Version;

/// Whether an advisory applies to a version. Ordered by severity, so the overall
/// result over several ranges or versions is their maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Applicability {
    /// The version is outside every affected range.
    NotAffected,
    /// The version is missing, unparsable, or spans affected and unaffected releases.
    Unknown,
    /// The version is affected.
    Affected,
}

/// A boundary of an OSV version range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeEvent {
    /// First affected version (`0` means "from the beginning").
    Introduced(String),
    /// First version that is no longer affected.
    Fixed(String),
    /// Last affected version.
    LastAffected(String),
}

/// Fills in missing components, so `v3` becomes `3.0.0` and `4.1-beta` `4.1.0-beta`.
pub(crate) fn normalize_semver(s: &str) -> String {
    let s = s.trim_start_matches('v');
    let parts: Vec<&str> = s.split('.').collect();
    if parts.is_empty() || parts[0].is_empty() {
        return s.to_string();
    }
    if !parts[0].chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return s.to_string();
    }

    if parts.len() == 1 {
        let part = parts[0];
        if let Some((num, rest)) = split_numeric_prefix(part) {
            if rest.is_empty() {
                format!("{}.0.0", num)
            } else {
                format!("{}.0.0{}", num, rest)
            }
        } else {
            s.to_string()
        }
    } else if parts.len() == 2 {
        let major = parts[0];
        let minor_part = parts[1];
        if let Some((num, rest)) = split_numeric_prefix(minor_part) {
            if rest.is_empty() {
                format!("{}.{}.0", major, num)
            } else {
                format!("{}.{}.0{}", major, num, rest)
            }
        } else {
            s.to_string()
        }
    } else {
        s.to_string()
    }
}

fn split_numeric_prefix(s: &str) -> Option<(String, String)> {
    let mut num_end = 0;
    for c in s.chars() {
        if c.is_ascii_digit() {
            num_end += 1;
        } else {
            break;
        }
    }
    if num_end > 0 {
        Some((s[..num_end].to_string(), s[num_end..].to_string()))
    } else {
        None
    }
}

/// Parses a version, accepting a leading `v` and missing components.
pub(crate) fn parse_relaxed_semver(s: &str) -> Option<Version> {
    Version::parse(&normalize_semver(s)).ok()
}

/// Returns true if `s` names one exact release (`v1.2.3`, `1.2.3-rc.1`), as opposed
/// to a partial version (`v1`) or a branch.
pub fn is_exact_version(s: &str) -> bool {
    Version::parse(s.trim_start_matches('v')).is_ok()
}

/// The releases a version string can stand for.
enum VersionSpan {
    Exact(Version),
    /// `[start, end)`, e.g. `v4` is `[4.0.0, 5.0.0)`.
    Partial(Version, Version),
}

impl VersionSpan {
    fn parse(s: &str) -> Option<Self> {
        let start = parse_relaxed_semver(s)?;
        let bare = s.trim_start_matches('v');
        let is_partial = bare.chars().all(|c| c.is_ascii_digit() || c == '.');
        let end = match bare.split('.').count() {
            1 if is_partial => Version::new(start.major.checked_add(1)?, 0, 0),
            2 if is_partial => Version::new(start.major, start.minor.checked_add(1)?, 0),
            _ => return Some(Self::Exact(start)),
        };
        Some(Self::Partial(start, end))
    }
}

/// One affected interval; the upper bound is `(version, inclusive)`.
struct Interval {
    start: Version,
    end: Option<(Version, bool)>,
}

impl Interval {
    fn check(&self, span: &VersionSpan) -> Applicability {
        // Whether the interval ends before `v`, i.e. `v` is past the upper bound.
        let ends_before = |v: &Version| match &self.end {
            Some((end, true)) => v > end,
            Some((end, false)) => v >= end,
            None => false,
        };
        match span {
            VersionSpan::Exact(v) if *v >= self.start && !ends_before(v) => Applicability::Affected,
            VersionSpan::Exact(_) => Applicability::NotAffected,
            VersionSpan::Partial(first, end) => {
                if *end <= self.start || ends_before(first) {
                    return Applicability::NotAffected;
                }
                let covers_end = self.end.as_ref().is_none_or(|(e, _)| e >= end);
                if *first >= self.start && covers_end {
                    Applicability::Affected
                } else {
                    Applicability::Unknown
                }
            }
        }
    }
}

/// Builds the affected intervals described by `events`, or `None` if a boundary
/// cannot be parsed.
fn intervals(events: &[RangeEvent]) -> Option<Vec<Interval>> {
    let mut sorted = Vec::with_capacity(events.len());
    for event in events {
        let (RangeEvent::Introduced(v) | RangeEvent::Fixed(v) | RangeEvent::LastAffected(v)) =
            event;
        sorted.push((parse_relaxed_semver(v)?, event));
    }
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let mut result = Vec::new();
    let mut open: Option<Version> = None;
    for (version, event) in sorted {
        match event {
            RangeEvent::Introduced(_) => {
                open.get_or_insert(version);
            }
            RangeEvent::Fixed(_) | RangeEvent::LastAffected(_) => {
                if let Some(start) = open.take() {
                    let inclusive = matches!(event, RangeEvent::LastAffected(_));
                    result.push(Interval {
                        start,
                        end: Some((version, inclusive)),
                    });
                }
            }
        }
    }
    if let Some(start) = open {
        result.push(Interval { start, end: None });
    }
    Some(result)
}

/// Checks `version` against one OSV range.
pub fn check_range(version: &str, events: &[RangeEvent]) -> Applicability {
    let (Some(span), Some(intervals)) = (VersionSpan::parse(version), intervals(events)) else {
        return Applicability::Unknown;
    };
    intervals
        .iter()
        .map(|i| i.check(&span))
        .max()
        .unwrap_or(Applicability::NotAffected)
}

/// Checks `version` against an explicit OSV list of affected versions.
///
/// A listed partial version (`1`, for the moving tag `v1`) matches only that same
/// tag, never an exact release such as `1.3.2`.
pub fn check_version_list(version: &str, listed: &[String]) -> Applicability {
    let bare = version.trim_start_matches('v');
    if listed.iter().any(|l| l.trim_start_matches('v') == bare) {
        return Applicability::Affected;
    }
    match VersionSpan::parse(version) {
        None => Applicability::Unknown,
        Some(VersionSpan::Exact(_)) => Applicability::NotAffected,
        Some(VersionSpan::Partial(start, end)) => {
            let within = |l: &String| {
                is_exact_version(l)
                    && parse_relaxed_semver(l).is_some_and(|v| v >= start && v < end)
            };
            if listed.iter().any(within) {
                Applicability::Unknown
            } else {
                Applicability::NotAffected
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Applicability::*;

    fn range(introduced: &str, fixed: &str) -> Vec<RangeEvent> {
        vec![
            RangeEvent::Introduced(introduced.into()),
            RangeEvent::Fixed(fixed.into()),
        ]
    }

    #[test]
    fn test_normalize_semver() {
        assert_eq!(normalize_semver("v3"), "3.0.0");
        assert_eq!(normalize_semver("3-alpha"), "3.0.0-alpha");
        assert_eq!(normalize_semver("4.1"), "4.1.0");
        assert_eq!(normalize_semver("4.1-beta"), "4.1.0-beta");
        assert_eq!(normalize_semver("v1.2.3"), "1.2.3");
        assert_eq!(normalize_semver("main"), "main");
    }

    #[test]
    fn test_is_exact_version() {
        assert!(is_exact_version("v1.2.3"));
        assert!(is_exact_version("1.2.3-rc.1"));
        for v in ["v1", "1.2", "main", "", "1.2.3.4"] {
            assert!(!is_exact_version(v), "{v}");
        }
    }

    #[test]
    fn test_check_range_exact_versions() {
        // tj-actions/changed-files, CVE-2025-30066.
        let r = range("0", "46.0.1");
        assert_eq!(check_range("v45.0.7", &r), Affected);
        assert_eq!(check_range("46.0.1", &r), NotAffected);
        // A fixed version written with one component.
        assert_eq!(check_range("v40.9.9", &range("0", "41")), Affected);
        assert_eq!(check_range("v41.0.0", &range("0", "41")), NotAffected);
        // Never fixed.
        let open = [RangeEvent::Introduced("2".into())];
        assert_eq!(check_range("v9.0.0", &open), Affected);
        assert_eq!(check_range("v1.9.9", &open), NotAffected);
    }

    #[test]
    fn test_check_range_partial_versions() {
        // actions/download-artifact, GHSA-cxww-7g56-2vh6.
        let r = range("4.0.0", "4.1.3");
        assert_eq!(check_range("v4", &r), Unknown);
        assert_eq!(check_range("v4.0", &r), Affected);
        assert_eq!(check_range("v4.1", &r), Unknown);
        assert_eq!(check_range("v4.2", &r), NotAffected);
        assert_eq!(check_range("v3", &r), NotAffected);
        assert_eq!(check_range("v5", &r), NotAffected);
        assert_eq!(check_range("v45", &range("0", "46.0.1")), Affected);
    }

    #[test]
    fn test_check_range_last_affected_and_multiple_intervals() {
        let events = vec![
            // Deliberately out of order.
            RangeEvent::Introduced("3.0.0".into()),
            RangeEvent::Introduced("0".into()),
            RangeEvent::Fixed("3.1.0".into()),
            RangeEvent::LastAffected("1.5.0".into()),
        ];
        assert_eq!(check_range("1.5.0", &events), Affected);
        assert_eq!(check_range("1.5.1", &events), NotAffected);
        assert_eq!(check_range("2.0.0", &events), NotAffected);
        assert_eq!(check_range("3.0.5", &events), Affected);
        assert_eq!(check_range("3.1.0", &events), NotAffected);
        assert_eq!(check_range("1.5", &events), Unknown);
    }

    #[test]
    fn test_check_range_unparsable_is_unknown() {
        assert_eq!(check_range("main", &range("0", "1")), Unknown);
        assert_eq!(check_range("1.0.0", &range("0", "someday")), Unknown);
        assert_eq!(check_range("1.0.0", &[]), NotAffected);
    }

    #[test]
    fn test_check_version_list() {
        // reviewdog/action-setup, CVE-2025-30154, lists only the moving tag.
        let listed = vec!["1".to_string()];
        assert_eq!(check_version_list("v1", &listed), Affected);
        assert_eq!(check_version_list("v1.3.2", &listed), NotAffected);
        assert_eq!(check_version_list("main", &listed), Unknown);

        let listed = vec!["0.69.4".to_string()];
        assert_eq!(check_version_list("v0.69.4", &listed), Affected);
        assert_eq!(check_version_list("v0.69", &listed), Unknown);
        assert_eq!(check_version_list("v0.70", &listed), NotAffected);
    }
}
