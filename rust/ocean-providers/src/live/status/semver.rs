//! `@ocean/shared/semver`: the versions programs print and the ranges the
//! compatibility policies name.

use std::{cmp::Ordering, sync::LazyLock};

use regex_lite::Regex;

struct Version {
    core: [u64; 3],
    prerelease: Vec<String>,
}

fn digits(segment: &str) -> Option<u64> {
    (!segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()))
        .then(|| segment.parse().ok())
        .flatten()
}

/// `parseSemver`: build metadata is dropped, and one or two numbers are filled
/// with zeros.
fn parse(value: &str) -> Option<Version> {
    let value = value.trim().split('+').next().unwrap_or_default();
    let (main, prerelease) = value.split_once('-').unwrap_or((value, ""));
    let mut segments: Vec<&str> = main.split('.').map(str::trim).collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    while segments.len() < 3 {
        segments.push("0");
    }
    let [major, minor, patch] = segments[..] else {
        return None;
    };
    Some(Version {
        core: [
            digits(major.strip_prefix('v').unwrap_or(major))?,
            digits(minor)?,
            digits(patch)?,
        ],
        prerelease: prerelease
            .split('.')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect(),
    })
}

/// Whether `parseSemver` reads it.
pub fn is_version(value: &str) -> bool {
    parse(value).is_some()
}

/// `compareSemverVersions`: text order when either is not a version.
pub fn compare(left: &str, right: &str) -> Ordering {
    let (Some(a), Some(b)) = (parse(left), parse(right)) else {
        return left.cmp(right);
    };
    a.core.cmp(&b.core).then_with(
        || match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (left, right) in a.prerelease.iter().zip(&b.prerelease) {
                    let order = match (digits(left), digits(right)) {
                        (Some(left), Some(right)) => left.cmp(&right),
                        (Some(_), None) => Ordering::Less,
                        (None, Some(_)) => Ordering::Greater,
                        (None, None) => left.cmp(right),
                    };
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                a.prerelease.len().cmp(&b.prerelease.len())
            }
        },
    )
}

static VERSION: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$")
        .ok()
});
static OPERATOR_GAP: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(\^|>=|>|<=|<|=)\s+(v?[0-9])").ok());
static COMPARATOR: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(\^|>=|>|<=|<|=)?\s*v?([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?$").ok()
});

fn number(found: Option<regex_lite::Match<'_>>) -> Option<u64> {
    found.map_or(Some(0), |found| found.as_str().parse().ok())
}

/// `satisfiesSemverRange`: `||` between groups and spaces between comparators.
/// Prereleases are compared by their numbers alone.
pub fn satisfies(version: &str, range: &str) -> bool {
    let (Some(versions), Some(gap), Some(comparators)) =
        (VERSION.as_ref(), OPERATOR_GAP.as_ref(), COMPARATOR.as_ref())
    else {
        return false;
    };
    let version = version.trim();
    let version = version.strip_prefix('v').unwrap_or(version);
    let Some(found) = versions.captures(version) else {
        return false;
    };
    let (Some(major), Some(minor), Some(patch)) = (
        number(found.get(1)),
        number(found.get(2)),
        number(found.get(3)),
    ) else {
        return false;
    };
    let version = [major, minor, patch];
    range.split("||").any(|group| {
        let group = gap.replace_all(group.trim(), "${1}${2}");
        let mut tokens = group.split_whitespace().peekable();
        tokens.peek().is_some()
            && tokens.all(|token| {
                let Some(found) = comparators.captures(token) else {
                    return false;
                };
                let (Some(major), Some(minor), Some(patch)) = (
                    number(found.get(2)),
                    number(found.get(3)),
                    number(found.get(4)),
                ) else {
                    return false;
                };
                let target = [major, minor, patch];
                let order = version.cmp(&target);
                match found.get(1).map_or("=", |operator| operator.as_str()) {
                    "^" => {
                        order != Ordering::Less
                            && if target[0] > 0 || found.get(3).is_none() {
                                version[0] == target[0]
                            } else if target[1] > 0 || found.get(4).is_none() {
                                version[..2] == [0, target[1]]
                            } else {
                                version == [0, 0, target[2]]
                            }
                    }
                    ">=" => order != Ordering::Less,
                    ">" => order == Ordering::Greater,
                    "<=" => order != Ordering::Greater,
                    "<" => order == Ordering::Less,
                    _ => order == Ordering::Equal,
                }
            })
    })
}
