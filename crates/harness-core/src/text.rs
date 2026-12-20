//! The small conversions every module needs, defined once.
//!
//! Each of these existed in several copies that had drifted apart. `slug` in
//! particular had three versions with three different length caps and two
//! different answers for empty input, which meant the same title could become
//! two different identifiers depending on which module produced it.

use std::path::Path;
use std::time::SystemTime;

/// Render a path with one separator throughout.
///
/// Paths reach the user through JSON, a terminal and commit messages, and on
/// Windows they otherwise arrive mixed - `C:/wts\issue/demo-123` - because part
/// came from a caller and part from a tool's own output. Awkward to read and
/// worse to paste back into a shell.
pub fn slash(path: &Path) -> String {
    let raw = path.display().to_string();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", rest.replace('\\', "/"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.replace('\\', "/")
    } else {
        raw.replace('\\', "/")
    }
}

/// The current time as RFC 3339, to the second.
///
/// Seconds rather than nanoseconds: these stamps are read by people scanning a
/// ledger, and sub-second precision only makes the column wider.
pub fn now() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}

/// A lowercase, dash-separated form of `text`, safe in a path, a branch name
/// and an identifier.
///
/// `max` bounds the result. Callers cap it where the result has to fit
/// something - a session name, a directory - and pass [`usize::MAX`] where it
/// does not.
///
/// The result can be empty, when `text` holds nothing usable. That is the
/// caller's decision to make: one wants a fallback word, another wants to
/// reject the input, and returning a made-up value here would take that choice
/// away from both.
pub fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut dash = false;

    for ch in text.chars() {
        if out.len() >= max {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.extend(ch.to_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }

    out.trim_end_matches('-').to_string()
}

/// A 64-bit FNV-1a digest, rendered as hex.
///
/// Used where a short, stable, filename-safe fingerprint is wanted: the graph
/// journal's hash chain, and the directory name a centralized state root gets.
/// Deliberately not cryptographic - the threat is a careless edit or a name
/// collision, not a forged value, and a real hash would be a dependency the
/// rest of the runtime does not need.
pub fn digest(text: &str) -> String {
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x100_0000_01b3);
    }
    format!("{digest:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn paths_get_one_separator() {
        assert_eq!(slash(&PathBuf::from(r"C:\a\b")), "C:/a/b");
        assert_eq!(slash(&PathBuf::from("/a/b")), "/a/b");
        assert_eq!(slash(&PathBuf::from(r"\\?\C:\a\b")), "C:/a/b");
        assert_eq!(
            slash(&PathBuf::from(r"\\?\UNC\srv\share\a")),
            "//srv/share/a"
        );
    }

    #[test]
    fn slugs_are_lowercase_and_dash_separated() {
        assert_eq!(slug("Add Webhooks!", usize::MAX), "add-webhooks");
        assert_eq!(
            slug("Drop old columns & switch reads", usize::MAX),
            "drop-old-columns-switch-reads"
        );
    }

    /// Runs of punctuation collapse to a single dash, and a trailing one is
    /// trimmed: `feat/repo-name-` is not a branch anybody wants.
    #[test]
    fn punctuation_collapses_and_never_trails() {
        assert_eq!(slug("a -- b", usize::MAX), "a-b");
        assert_eq!(slug("trailing!!!", usize::MAX), "trailing");
        assert_eq!(slug("...leading", usize::MAX), "leading");
    }

    #[test]
    fn the_cap_is_respected_and_leaves_no_trailing_dash() {
        assert_eq!(slug(&"x".repeat(100), 10).len(), 10);
        // Truncation must not expose the dash it stopped on.
        assert!(!slug("aaaa bbbb cccc", 5).ends_with('-'));
    }

    /// Nothing usable yields nothing, rather than an invented word: what to do
    /// about it differs per caller.
    #[test]
    fn unusable_input_yields_an_empty_slug() {
        assert_eq!(slug("!!!", usize::MAX), "");
        assert_eq!(slug("", usize::MAX), "");
        assert_eq!(slug("   ", usize::MAX), "");
    }

    #[test]
    fn a_timestamp_is_rfc3339_to_the_second() {
        let stamp = now();

        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(stamp.len(), 20, "{stamp} should be YYYY-MM-DDTHH:MM:SSZ");
    }

    /// The digest names directories and chains journal entries, so it must be
    /// stable across runs and differ for different input.
    #[test]
    fn the_digest_is_stable_and_distinguishing() {
        assert_eq!(digest("a"), digest("a"));
        assert_ne!(digest("a"), digest("b"));
        assert_eq!(digest("a").len(), 16);
        assert!(digest("a").chars().all(|c| c.is_ascii_hexdigit()));
    }
}
