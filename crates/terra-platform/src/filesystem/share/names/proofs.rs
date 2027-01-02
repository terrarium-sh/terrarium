use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{
    FileError, LeafRules, MAX_LEAF_BYTES, is_dos_device_name, validate_leaf_for, validate_path_for,
    validate_target,
};
use terra_limits::errno::{EINVAL, ENAMETOOLONG, EPERM};

static IS_DOS_DEVICE_NAME: AtomicBool = AtomicBool::new(false);

/// Answers the verdict the harness chose; `dos_device_names_are_exactly_the_reserved_set` pins
/// what the real check answers.
fn dos_device_name_model(_name: &str) -> bool {
    IS_DOS_DEVICE_NAME.load(Ordering::Relaxed)
}

/// Every UTF-8 name of up to six bytes is accepted under `LeafRules::Unix` exactly when it is
/// one non-empty path component other than "." and "..", with no NUL, `/`, `\` or `:`, and under
/// `LeafRules::Windows` exactly when it is also not a DOS device name, whatever the DOS check
/// answers.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::is_dos_device_name,
    dos_device_name_model
)]
#[kani::unwind(8)]
fn leaf_names_are_exactly_single_components() {
    let is_dos_device_name: bool = kani::any();
    IS_DOS_DEVICE_NAME.store(is_dos_device_name, Ordering::Relaxed);
    let bytes: [u8; 6] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let name = &bytes[..length];
    let Ok(text) = std::str::from_utf8(name) else {
        return;
    };
    let is_dot = |index: usize| name[index] == b'.';
    let is_special = (length == 1 && is_dot(0)) || (length == 2 && is_dot(0) && is_dot(1));
    let has_separator = name.iter().any(|byte| matches!(byte, b'/' | 0));
    let has_windows_separator = name.iter().any(|byte| matches!(byte, b'\\' | b':'));
    let is_invalid_unix = length == 0 || is_special || has_separator || has_windows_separator;
    let unix_expected = if is_invalid_unix {
        Err(FileError(EINVAL))
    } else {
        Ok(())
    };
    let windows_expected = if is_invalid_unix || is_dos_device_name {
        Err(FileError(EINVAL))
    } else {
        Ok(())
    };
    assert_eq!(validate_leaf_for(text, LeafRules::Unix), unix_expected);
    assert_eq!(
        validate_leaf_for(text, LeafRules::Windows),
        windows_expected
    );
    kani::cover!(
        unix_expected.is_ok() && text.chars().any(|c| !c.is_ascii()),
        "a multi-byte name is accepted"
    );
    kani::cover!(is_special, "a dot name is refused");
    kani::cover!(
        has_windows_separator && !has_separator && length > 1,
        "a Windows separator is refused on every host"
    );
    kani::cover!(
        unix_expected.is_ok() && windows_expected.is_err(),
        "a DOS device name is refused on Windows only"
    );
}

/// Every UTF-8 link target of up to six bytes is invalid exactly when it is empty or holds a
/// NUL, is otherwise refused exactly when it starts at a root or names a drive, and is
/// accepted otherwise, so no link the guest makes names an absolute host path.
#[kani::proof]
#[kani::unwind(8)]
fn absolute_link_targets_are_refused() {
    let bytes: [u8; 6] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let target = &bytes[..length];
    let Ok(text) = std::str::from_utf8(target) else {
        return;
    };
    let has_nul = target.iter().any(|byte| *byte == 0);
    let is_absolute = matches!(target.first(), Some(b'/' | b'\\')) || target.get(1) == Some(&b':');
    let expected = if length == 0 || has_nul {
        Err(FileError(EINVAL))
    } else if is_absolute {
        Err(FileError(EPERM))
    } else {
        Ok(())
    };
    assert_eq!(validate_target(text), expected);
    kani::cover!(
        expected.is_ok() && length == 6,
        "a relative target is accepted"
    );
    kani::cover!(
        expected == Err(FileError(EPERM)),
        "an absolute target is refused"
    );
}

/// A name of ASCII letters is too long exactly when it has more than `MAX_LEAF_BYTES` bytes,
/// the limit `leaf_names_are_exactly_single_components` cannot reach in six bytes. Such a name is
/// no DOS device name, which the DOS check is modelled to say.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::is_dos_device_name,
    dos_device_name_model
)]
#[kani::unwind(260)]
fn leaf_names_past_the_byte_limit_are_too_long() {
    IS_DOS_DEVICE_NAME.store(false, Ordering::Relaxed);
    static LETTERS: [u8; MAX_LEAF_BYTES + 1] = [b'a'; MAX_LEAF_BYTES + 1];
    let length = kani::any_where(|length: &usize| {
        (MAX_LEAF_BYTES - 1..=MAX_LEAF_BYTES + 1).contains(length)
    });
    // SAFETY: every byte is an ASCII letter.
    #[allow(unsafe_code)]
    let name = unsafe { std::str::from_utf8_unchecked(&LETTERS[..length]) };
    let expected = if length > MAX_LEAF_BYTES {
        Err(FileError(ENAMETOOLONG))
    } else {
        Ok(())
    };
    assert_eq!(validate_leaf_for(name, LeafRules::Unix), expected);
    assert_eq!(validate_leaf_for(name, LeafRules::Windows), expected);
    kani::cover!(length == MAX_LEAF_BYTES, "the longest name is accepted");
    kani::cover!(length > MAX_LEAF_BYTES, "a longer name is refused");
}

static PATH_ADDRESS: AtomicUsize = AtomicUsize::new(0);
static NEXT_LEAF_OFFSET: AtomicUsize = AtomicUsize::new(0);
static IS_LEAF_REFUSED: AtomicBool = AtomicBool::new(false);

/// Refuses or accepts each leaf at will, and asserts the leaves offered tile the path;
/// `leaf_names_are_exactly_single_components` pins what the real check accepts.
fn path_leaf_model(name: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Windows);
    assert!(
        !IS_LEAF_REFUSED.load(Ordering::Relaxed),
        "a refusal ends the check"
    );
    let offset = name.as_ptr() as usize - PATH_ADDRESS.load(Ordering::Relaxed);
    assert!(
        offset == NEXT_LEAF_OFFSET.load(Ordering::Relaxed),
        "each leaf starts one separator past the last"
    );
    assert!(!name.bytes().any(|byte| byte == b'/'));
    NEXT_LEAF_OFFSET.store(offset + name.len() + 1, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        IS_LEAF_REFUSED.store(true, Ordering::Relaxed);
        Err(FileError(ENAMETOOLONG))
    }
}

/// A path is accepted exactly when every leaf `validate_leaf_for` is asked about passes, and
/// those leaves joined by `/` are the whole path, so an accepted path consists of valid leaves
/// only.
#[kani::proof]
#[kani::stub(crate::filesystem::share::names::validate_leaf_for, path_leaf_model)]
#[kani::unwind(10)]
fn paths_are_checked_leaf_by_leaf() {
    // Sliced from longer strings: CBMC runs out of memory on an empty leaf at the end of an
    // allocation. Each path is a case of its own, which keeps the search in it concrete.
    match kani::any_where(|choice: &u8| *choice < 5) {
        0 => check_path(&"x"[..0]),
        1 => check_path(&"ax"[..1]),
        2 => check_path(&"a/ax"[..3]),
        3 => check_path(&"/ax"[..2]),
        _ => check_path(&"a/x"[..2]),
    }
}

fn check_path(path: &str) {
    PATH_ADDRESS.store(path.as_ptr() as usize, Ordering::Relaxed);
    let result = validate_path_for(path, LeafRules::Windows);
    if IS_LEAF_REFUSED.load(Ordering::Relaxed) {
        assert!(result == Err(FileError(ENAMETOOLONG)));
        kani::cover!(true, "a refused leaf refuses the path");
    } else {
        assert!(result == Ok(()));
        assert!(NEXT_LEAF_OFFSET.load(Ordering::Relaxed) == path.len() + 1);
        kani::cover!(path.is_empty(), "an empty path is checked as one leaf");
        kani::cover!(path.len() == 3, "a multi-leaf path is checked leaf by leaf");
        kani::cover!(
            path.ends_with('/'),
            "a trailing separator leaves an empty leaf"
        );
    }
}

/// Every ASCII name of up to five bytes is a DOS device name exactly when its part before
/// the first dot, without trailing spaces, is CON, PRN, AUX or NUL, or COM or LPT with a digit
/// 1 to 9, in any letter case. Longer names and superscript digits are pinned by unit test.
#[kani::proof]
#[kani::unwind(7)]
fn dos_device_names_are_exactly_the_reserved_set() {
    let bytes: [u8; 5] = kani::any();
    let length = kani::any_where(|length: &usize| *length <= bytes.len());
    let name = &bytes[..length];
    kani::assume(name.is_ascii());
    let text = std::str::from_utf8(name).unwrap();
    let dot = name.iter().position(|byte| *byte == b'.').unwrap_or(length);
    let mut end = dot;
    while end > 0 && name[end - 1] == b' ' {
        end -= 1;
    }
    let base = &name[..end];
    let is_word = |word: &[u8]| {
        base.len() == word.len()
            && base
                .iter()
                .zip(word)
                .all(|(byte, expected)| byte.to_ascii_uppercase() == *expected)
    };
    let is_numbered = |prefix: &[u8]| {
        base.len() == 4 && is_word_prefix(base, prefix) && (b'1'..=b'9').contains(&base[3])
    };
    let expected = is_word(b"CON")
        || is_word(b"PRN")
        || is_word(b"AUX")
        || is_word(b"NUL")
        || is_numbered(b"COM")
        || is_numbered(b"LPT");
    assert_eq!(is_dos_device_name(text), expected);
    kani::cover!(
        expected && length > 4,
        "a device name with an extension is recognized"
    );
    kani::cover!(
        !expected && length == 4 && base.len() == 4,
        "COM0-like names are not"
    );
}

fn is_word_prefix(base: &[u8], prefix: &[u8]) -> bool {
    base.iter()
        .zip(prefix)
        .all(|(byte, expected)| byte.to_ascii_uppercase() == *expected)
}
