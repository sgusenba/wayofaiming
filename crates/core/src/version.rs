//! Release version numbers (`MAJOR.MINOR.PATCH`, optionally prefixed `v`)
//! for the update check.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// True if `self` is a newer release than `other`.
    pub fn is_newer_than(&self, other: &Version) -> bool {
        self > other
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseVersionError(String);

impl fmt::Display for ParseVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a version: {:?}", self.0)
    }
}

impl std::error::Error for ParseVersionError {}

impl FromStr for Version {
    type Err = ParseVersionError;

    /// Accepts `1.2.3` and `v1.2.3`; anything after `-` or `+`
    /// (pre-release / build metadata) is ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseVersionError(s.to_string());
        let core = s.trim().trim_start_matches(['v', 'V']);
        let core = core.split(['-', '+']).next().unwrap_or_default();
        let mut parts = core.split('.').map(|p| p.parse::<u64>().map_err(|_| err()));
        let v = Version {
            major: parts.next().ok_or_else(err)??,
            minor: parts.next().ok_or_else(err)??,
            patch: parts.next().ok_or_else(err)??,
        };
        if parts.next().is_some() {
            return Err(err());
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        s.parse().unwrap()
    }

    #[test]
    fn parses_with_and_without_prefix() {
        assert_eq!(v("v1.2.3"), Version { major: 1, minor: 2, patch: 3 });
        assert_eq!(v("0.1.0"), Version { major: 0, minor: 1, patch: 0 });
        assert_eq!(v("v2.0.1-beta+5"), Version { major: 2, minor: 0, patch: 1 });
    }

    #[test]
    fn rejects_garbage() {
        for s in ["", "v", "1.2", "1.2.3.4", "a.b.c", "latest"] {
            assert!(s.parse::<Version>().is_err(), "{s}");
        }
    }

    #[test]
    fn orders_numerically() {
        assert!(v("0.1.10").is_newer_than(&v("0.1.9")));
        assert!(v("1.0.0").is_newer_than(&v("0.99.99")));
        assert!(!v("0.1.0").is_newer_than(&v("v0.1.0")));
        assert!(!v("0.1.0").is_newer_than(&v("0.2.0")));
    }
}
