//! Leaf-name and link-target rules shared by the host shims.

use super::FileError;

pub const MAX_LEAF_BYTES: usize = 255;
pub const MAX_TARGET_BYTES: usize = 4095;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafRules {
    Unix,
    Windows,
}

pub fn validate_leaf_for(name: &str, rules: LeafRules) -> Result<(), FileError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." {
        return Err(FileError::Invalid);
    }
    if bytes.len() > MAX_LEAF_BYTES {
        return Err(FileError::NameTooLong);
    }
    // Windows would store `\` and `:` as subfolders and alternate data streams; every host refuses
    // them so a share's names stay portable.
    if bytes
        .iter()
        .any(|&byte| matches!(byte, b'/' | b'\\' | b':' | 0))
    {
        return Err(FileError::Invalid);
    }
    if matches!(rules, LeafRules::Windows) && is_dos_device_name(name) {
        return Err(FileError::Invalid);
    }
    Ok(())
}

pub(super) fn is_dos_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let bytes = base.as_bytes();
    base.eq_ignore_ascii_case("CON")
        || base.eq_ignore_ascii_case("PRN")
        || base.eq_ignore_ascii_case("AUX")
        || base.eq_ignore_ascii_case("NUL")
        || base.eq_ignore_ascii_case("CONIN$")
        || base.eq_ignore_ascii_case("CONOUT$")
        || base.eq_ignore_ascii_case("CLOCK$")
        || (bytes.len() >= 4
            && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
            // Windows also counts the Latin-1 superscripts ¹ ² ³ as device digits.
            && matches!(bytes[3..], [b'1'..=b'9'] | [0xC2, 0xB2 | 0xB3 | 0xB9]))
}

pub fn validate_target(target: &str) -> Result<(), FileError> {
    let bytes = target.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_TARGET_BYTES || bytes.contains(&0) {
        return Err(FileError::Invalid);
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' || bytes.get(1) == Some(&b':') {
        return Err(FileError::NotPermitted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        FileError, LeafRules, MAX_LEAF_BYTES, MAX_TARGET_BYTES, is_dos_device_name,
        validate_leaf_for, validate_target,
    };

    /// Names past `leaf_names_are_exactly_single_components`' six bytes: the limit counts bytes,
    /// not characters, and spaces at either end are kept.
    #[test]
    fn validate_leaf_bounds_names_by_bytes() {
        for rules in [LeafRules::Unix, LeafRules::Windows] {
            assert_eq!(
                validate_leaf_for(&"a".repeat(MAX_LEAF_BYTES + 1), rules),
                Err(FileError::NameTooLong)
            );
            assert_eq!(
                validate_leaf_for(&"é".repeat(MAX_LEAF_BYTES / 2 + 1), rules),
                Err(FileError::NameTooLong)
            );
            for name in ["a".repeat(MAX_LEAF_BYTES), "é".repeat(MAX_LEAF_BYTES / 2)] {
                assert_eq!(validate_leaf_for(&name, rules), Ok(()));
            }
            for name in [" leading", "trailing "] {
                assert_eq!(validate_leaf_for(name, rules), Ok(()), "{name:?}");
            }
        }
    }

    /// The byte limit, past `absolute_link_targets_are_refused`' six bytes.
    #[test]
    fn validate_target_bounds_targets_by_bytes() {
        assert_eq!(
            validate_target(&"a".repeat(MAX_TARGET_BYTES + 1)),
            Err(FileError::Invalid)
        );
        assert_eq!(validate_target(&"a".repeat(MAX_TARGET_BYTES)), Ok(()));
    }

    #[test]
    fn dos_device_names_are_recognized_and_refused_only_on_windows() {
        for name in [
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "CONIN$",
            "conout$",
            "CLOCK$",
            "COM1",
            "com9",
            "LPT1",
            "COM¹",
            "lpt²",
            "COM³.txt",
            "CON.txt",
            "nul ",
            "COM1.extra",
        ] {
            assert!(is_dos_device_name(name), "{name}");
            assert_eq!(validate_leaf_for(name, LeafRules::Unix), Ok(()), "{name}");
            assert_eq!(
                validate_leaf_for(name, LeafRules::Windows),
                Err(FileError::Invalid),
                "{name}"
            );
        }
        for name in [
            "console", "COM0", "LPT10", "COM⁴", "COM¹¹", "file", "dir.name",
        ] {
            assert!(!is_dos_device_name(name), "{name}");
            assert_eq!(validate_leaf_for(name, LeafRules::Unix), Ok(()), "{name}");
            assert_eq!(
                validate_leaf_for(name, LeafRules::Windows),
                Ok(()),
                "{name}"
            );
        }
    }
}

#[cfg(kani)]
mod proofs;
