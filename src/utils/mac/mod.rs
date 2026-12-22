use std::process::Command;

use core_graphics_helmer_fork::access::ScreenCaptureAccess;

/// Lowest macOS release that has the ScreenCaptureKit era capture APIs scap uses.
const MIN_SUPPORTED_VERSION: (u32, u32) = (12, 3);

pub fn has_permission() -> bool {
    ScreenCaptureAccess.preflight()
}

pub fn request_permission() -> bool {
    ScreenCaptureAccess.request()
}

/// Compares versions numerically instead of lexicographically.
///
/// The previous implementation compared the raw version bytes against `"12.3"`,
/// which is wrong twice over: `"12.10"` sorts *before* `"12.3"` byte-wise, and a
/// major-only release like `"9.9"` sorts after `"12.3"`. Parsing into integers
/// removes both failure modes.
///
/// Missing minor (`"15"`) means `0`, and a non-numeric minor (`"12.x"`) degrades
/// to `0` as well: a future `sw_vers` format change must not silently make us
/// claim the machine is unsupported. A non-numeric *major* is genuinely
/// unparsable and yields `None` so the caller can decide what to do.
fn parse_os_version(s: &str) -> Option<(u32, u32)> {
    let mut parts = s.trim().split('.');

    let major = parts.next()?.trim().parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|part| part.trim().parse::<u32>().ok())
        .unwrap_or(0);

    // Any `patch` component is deliberately ignored: no scap capability keys off
    // it, and `sw_vers` may append suffixes there.
    Some((major, minor))
}

pub fn is_supported() -> bool {
    // `sw_vers` ships with every macOS release, needs no extra crate, and is not
    // deprecated -- it replaces the old `sysinfo` round trip for the version.
    let output = match Command::new("sw_vers").arg("-productVersion").output() {
        Ok(output) => output,
        // Opt-in rule: an inconclusive probe must never block a capture that
        // would in fact work, so a failed spawn reports "supported".
        Err(_) => return true,
    };

    match parse_os_version(&String::from_utf8_lossy(&output.stdout)) {
        Some(version) => version >= MIN_SUPPORTED_VERSION,
        // Same reasoning as above: unreadable output is a probe failure, not a
        // verdict that the OS is too old.
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_os_version;

    #[test]
    fn trailing_newline_from_sw_vers_is_ignored() {
        assert_eq!(parse_os_version("12.3\n"), Some((12, 3)));
    }

    #[test]
    fn surrounding_whitespace_is_ignored() {
        assert_eq!(parse_os_version(" 14.0\n"), Some((14, 0)));
    }

    #[test]
    fn missing_minor_defaults_to_zero() {
        assert_eq!(parse_os_version("15"), Some((15, 0)));
    }

    #[test]
    fn patch_component_is_ignored() {
        assert_eq!(parse_os_version("14.2.1\n"), Some((14, 2)));
    }

    #[test]
    fn versions_compare_numerically_not_lexicographically() {
        // The bug this module used to have: b"12.10" < b"12.3" as bytes. Comparing
        // the parsed `Option` tuples keeps this assert free of unwraps.
        let min = parse_os_version("12.3");
        assert!(parse_os_version("12.10") >= min);
        assert!(parse_os_version("13.0") >= min);
        // And a single-digit major must not sort above a two-digit one.
        assert!(parse_os_version("9.9") < min);
    }

    #[test]
    fn garbage_is_unparsable() {
        assert_eq!(parse_os_version(""), None);
        assert_eq!(parse_os_version("   \n"), None);
        assert_eq!(parse_os_version("not-a-version\n"), None);
        assert_eq!(parse_os_version("sw_vers: command not found"), None);
    }
}
