//! Release version tag normalization and semantic version comparison (`major.minor.patch` + pre-release).

/// Strip surrounding whitespace and a leading `v` / `V` prefix from a release tag.
pub fn normalize_version(raw: &str) -> String {
    raw.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let clean = normalize_version(raw);
    if clean.is_empty() {
        return None;
    }
    let (core, has_prerelease) = match clean.split_once('-') {
        Some((c, _)) => (c, true),
        None => (clean.as_str(), false),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .map(|s| s.parse::<u64>().ok())
        .unwrap_or(Some(0))?;
    let patch = parts
        .next()
        .map(|s| s.parse::<u64>().ok())
        .unwrap_or(Some(0))?;
    Some((major, minor, patch, has_prerelease))
}

/// Return `true` if `latest` represents a strictly newer SemVer release than `current`
/// (including graduating from a pre-release to the matching stable version).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((l_maj, l_min, l_pat, l_pre)) = parse_semver(latest) else {
        return false;
    };
    match (l_maj, l_min, l_pat).cmp(&(c_maj, c_min, c_pat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => c_pre && !l_pre,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.0.0", "v1.1.0"));
        assert!(is_newer_version("v1.0.9", "v1.0.10"));
        assert!(is_newer_version("1.0.0", "2.0.0"));
        assert!(is_newer_version("1.0.1-beta.1", "1.0.1"));

        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));
        assert!(!is_newer_version("1.0.1", "1.0.1-rc.1"));
    }

    #[test]
    fn version_comparison_pads_missing_parts_and_ignores_build_numbers() {
        assert_eq!(normalize_version("  V1.2+42\n"), "1.2+42");
        assert!(is_newer_version("1", "V1.0.1"));
        assert!(!is_newer_version("1.2", "1.2.0"));
        assert!(!is_newer_version("1.2.0+1", "1.2.0+2"));
    }

    #[test]
    fn prerelease_labels_are_not_ordered_within_the_same_core_version() {
        assert!(!is_newer_version("1.2.0-beta.1", "1.2.0-rc.2"));
        assert!(is_newer_version("1.2.0", "1.2.1-beta.1"));
    }

    #[test]
    fn invalid_versions_never_trigger_an_update() {
        for invalid in ["", "v", "latest", "1..0", "1.2.x", "18446744073709551616"] {
            assert!(!is_newer_version(invalid, "2.0.0"), "{invalid}");
            assert!(!is_newer_version("1.0.0", invalid), "{invalid}");
        }
    }
}
