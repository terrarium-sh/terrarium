use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use terra_limits::errno::{ENAMETOOLONG, EPERM};

const REPARSE_TAGS: [u32; 3] = [
    IO_REPARSE_TAG_LX_SYMLINK,
    IO_REPARSE_TAG_SYMLINK,
    IO_REPARSE_TAG_MOUNT_POINT,
];
const KINDS: [Kind; 8] = [
    Kind::Directory,
    Kind::RegularFile,
    Kind::SymbolicLink,
    Kind::BlockDevice,
    Kind::CharacterDevice,
    Kind::Fifo,
    Kind::Socket,
    Kind::Other,
];
const ACCESSES: [Access; 3] = [Access::Read, Access::Write, Access::ReadWrite];
const OPENINGS: [Opening; 2] = [Opening::CreateNew, Opening::OpenExisting];
const DATA_WRITE_RIGHTS: u32 = FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE;

fn any_access() -> Access {
    ACCESSES[kani::any_where(|index: &usize| *index < ACCESSES.len())]
}

fn any_opening() -> Opening {
    OPENINGS[kani::any_where(|index: &usize| *index < OPENINGS.len())]
}

fn any_text<const N: usize>(bytes: &[u8; N]) -> Option<&str> {
    let length = kani::any_where(|length: &usize| *length <= N);
    std::str::from_utf8(&bytes[..length]).ok()
}

/// Every child open takes the entry itself (`FILE_OPEN_REPARSE_POINT`), uses only `FILE_OPEN` or
/// `FILE_CREATE`, grants only the access its role needs, and sets `OBJ_DONT_REPARSE` on named
/// opens.
#[kani::proof]
#[kani::unwind(11)]
fn nt_opens_confine_links_and_rights() {
    for open in [
        NtOpen::read_attributes(),
        NtOpen::write_attributes(),
        NtOpen::delete_entry(),
        NtOpen::directory_beneath(),
        NtOpen::directory_listing(),
        NtOpen::directory_flush(),
        NtOpen::new_directory(),
        NtOpen::new_symlink(),
        NtOpen::share_root(),
        NtOpen::file(any_access(), any_opening()),
    ] {
        assert!(open.options() & FILE_OPEN_REPARSE_POINT != 0);
        assert!(open.disposition() == FILE_OPEN || open.disposition() == FILE_CREATE);
    }
    assert!(NtOpen::pin_directory().disposition() == FILE_OPEN);
    let leaf = ObjectName::Leaf(RelativeName("a"));
    assert!(object_attributes(Some(leaf)) == OBJ_DONT_REPARSE);
    let root = object_attributes(Some(ObjectName::ShareRoot(OsStr::new("a"))));
    assert!(root == OBJ_DONT_REPARSE | OBJ_CASE_INSENSITIVE);
    assert!(NtOpen::share_root().access() == GENERIC_READ);
    let access = any_access();
    let opening = any_opening();
    let open = NtOpen::file(access, opening);
    let allowed = FILE_READ_ATTRIBUTES | FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES;
    assert!(open.access() & !allowed == 0);
    assert!(open.access() & FILE_READ_ATTRIBUTES != 0);
    assert!((open.access() & FILE_READ_DATA != 0) == access.reads());
    assert!((open.access() & FILE_WRITE_DATA != 0) == access.writes());
    assert!((open.access() & FILE_WRITE_ATTRIBUTES != 0) == access.writes());
    assert!(open.options() & FILE_NON_DIRECTORY_FILE != 0);
    assert!((open.disposition() == FILE_CREATE) == (opening == Opening::CreateNew));
    assert!((open.disposition() == FILE_OPEN) == (opening == Opening::OpenExisting));
    for open in [
        NtOpen::read_attributes(),
        NtOpen::directory_beneath(),
        NtOpen::directory_listing(),
        NtOpen::new_directory(),
        NtOpen::pin_directory(),
    ] {
        assert!(open.access() & DATA_WRITE_RIGHTS == 0);
    }
    assert!(NtOpen::read_attributes().access() == FILE_READ_ATTRIBUTES);
    assert!(NtOpen::write_attributes().access() & (FILE_WRITE_DATA | DELETE) == 0);
    assert!(NtOpen::delete_entry().access() == (DELETE | FILE_READ_ATTRIBUTES));
    assert!(NtOpen::delete_entry().options() == FILE_OPEN_REPARSE_POINT);
    assert!(NtOpen::directory_flush().access() == FILE_ADD_FILE);
    assert!(NtOpen::new_symlink().access() == (DATA_WRITE_RIGHTS | FILE_READ_ATTRIBUTES));
    assert!(NtOpen::new_symlink().options() & FILE_NON_DIRECTORY_FILE != 0);
    kani::cover!(access == Access::Read && opening == Opening::OpenExisting);
    kani::cover!(access == Access::ReadWrite && opening == Opening::CreateNew);
}

/// The pin refuses delete sharing, so a guest cannot rename the directory while the host builds a
/// path from it, and it opens only a directory, with an access that is not attribute-only (those
/// handles skip share-mode checks).
#[kani::proof]
#[kani::unwind(2)]
fn pin_directory_refuses_delete_sharing() {
    let pin = NtOpen::pin_directory();
    assert!(pin.share_mode() & FILE_SHARE_DELETE == 0);
    assert!(pin.access() & FILE_TRAVERSE != 0);
    assert!(pin.access() & !(FILE_TRAVERSE | FILE_READ_ATTRIBUTES) == 0);
    assert!(pin.options() == FILE_DIRECTORY_FILE);
    kani::cover!(
        pin.share_mode() == SHARE_READ_WRITE,
        "the pin shares read and write only"
    );
}

#[kani::proof]
#[kani::unwind(2)]
fn removal_selects_the_entry_kind_without_following_links() {
    let attributes: u32 = kani::any();
    let tag: u32 = kani::any();
    let actual_directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        && (attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            || tag & REPARSE_TAG_NAME_SURROGATE == 0);
    if actual_directory {
        assert!(EntryType::Directory.validate(attributes, tag) == Ok(()));
        assert!(EntryType::NonDirectory.validate(attributes, tag) == Err(FileError(EISDIR)));
    } else {
        assert!(EntryType::Directory.validate(attributes, tag) == Err(FileError(ENOTDIR)));
        assert!(EntryType::NonDirectory.validate(attributes, tag) == Ok(()));
    }
    assert!(EntryType::NonDirectory.may_unlink_readonly());
    assert!(!EntryType::Directory.may_unlink_readonly());
    kani::cover!(actual_directory);
    kani::cover!(
        attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            == FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT
            && tag == IO_REPARSE_TAG_MOUNT_POINT
    );
}

/// `Exclusive` never falls back to a file that exists and `Open` never creates, and exactly the
/// two NTSTATUS values for a taken name are collisions.
#[kani::proof]
#[kani::unwind(2)]
fn open_plan_and_collisions_match_disposition() {
    let exclusive = open_plan(Disposition::Exclusive);
    assert!(exclusive.first == Opening::CreateNew && exclusive.after_collision.is_none());
    let open = open_plan(Disposition::Open);
    assert!(open.first == Opening::OpenExisting && open.after_collision.is_none());
    let create = open_plan(Disposition::Create);
    assert!(create.first == Opening::CreateNew);
    assert!(create.after_collision == Some(Opening::OpenExisting));
    let status: i32 = kani::any();
    assert!(
        is_create_collision(status)
            == (status == 0xC000_0035_u32.cast_signed() || status == 0xC000_00BA_u32.cast_signed())
    );
    assert!(is_directory_where_file_expected(status) == (status == 0xC000_00BA_u32.cast_signed()));
    kani::cover!(is_create_collision(status), "a taken-name status");
    kani::cover!(!is_create_collision(status), "another status");
}

static CHECKED_LEAF: AtomicUsize = AtomicUsize::new(0);
static CHECKED_LEAF_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Records the Windows-rules leaf it accepts; `names.rs`'s proofs say which leaves the real one
/// accepts.
fn validate_leaf_model(name: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Windows);
    if kani::any() {
        CHECKED_LEAF.store(name.as_ptr() as usize, Ordering::Relaxed);
        CHECKED_LEAF_BYTES.store(name.len(), Ordering::Relaxed);
        Ok(())
    } else if kani::any() {
        Err(FileError(ENAMETOOLONG))
    } else {
        Err(FileError(EINVAL))
    }
}

/// A relative name exists exactly for the text `validate_leaf_for` accepts under the Windows
/// rules, and names that same text; `leaf_names_are_exactly_single_components` pins which text
/// those rules accept, DOS device names included.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::validate_leaf_for,
    validate_leaf_model
)]
#[kani::unwind(8)]
fn relative_names_are_single_leaves() {
    let bytes: [u8; 6] = kani::any();
    let Some(text) = any_text(&bytes) else {
        return;
    };
    match RelativeName::validated(text) {
        Ok(name) => {
            assert!(CHECKED_LEAF.load(Ordering::Relaxed) == text.as_ptr() as usize);
            assert!(CHECKED_LEAF_BYTES.load(Ordering::Relaxed) == text.len());
            assert!(core::ptr::eq(name.as_str(), text));
            kani::cover!(true, "an accepted leaf is named");
        }
        Err(error) => {
            assert!(matches!(error, FileError(EINVAL | ENAMETOOLONG)));
            kani::cover!(true, "a refused leaf is refused");
        }
    }
}

static CHECKED_PATH: AtomicUsize = AtomicUsize::new(0);

/// Accepts or refuses any path; `names.rs`'s proof says which paths the real one accepts.
fn validate_path_model(path: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Windows);
    CHECKED_PATH.store(path.as_ptr() as usize, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        Err(FileError(EINVAL))
    }
}

/// A relative path exists only for text `validate_path_for` accepts under the Windows rules, and
/// is that text with `\\` for `/`, so its names are the validated leaves.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::validate_path_for,
    validate_path_model
)]
#[kani::unwind(6)]
fn relative_paths_are_the_validated_names() {
    let bytes: [u8; 3] = kani::any();
    for byte in bytes {
        kani::assume(byte.is_ascii());
    }
    // SAFETY: every byte was assumed to be ASCII.
    #[allow(unsafe_code)]
    let path = unsafe { std::str::from_utf8_unchecked(&bytes) };
    let result = RelativePath::validated(path);
    assert!(CHECKED_PATH.load(Ordering::Relaxed) == path.as_ptr() as usize);
    if let Ok(relative) = result {
        let joined = relative.as_str().as_bytes();
        assert!(joined.len() == bytes.len());
        for (given, sent) in bytes.iter().zip(joined) {
            assert!(*sent == if *given == b'/' { b'\\' } else { *given });
        }
        kani::cover!(joined[1] == b'\\', "two names are joined");
    }
}

/// Any ASCII text of up to `N` bytes, avoiding std's UTF-8 validation loop in CBMC.
fn any_ascii_text<const N: usize>(bytes: &[u8; N]) -> &str {
    for byte in bytes {
        kani::assume(byte.is_ascii());
    }
    let length = kani::any_where(|length: &usize| *length <= N);
    // SAFETY: every byte was assumed to be ASCII.
    #[allow(unsafe_code)]
    unsafe {
        std::str::from_utf8_unchecked(&bytes[..length])
    }
}

/// Accepts more names than the real check, which
/// `dos_device_names_are_exactly_the_reserved_set` pins.
fn no_dos_device_name(_name: &str) -> bool {
    false
}

/// Appending a leaf extends the directory's path by one component: the directory path is kept
/// as is, at most one separator joins it to the leaf, and the leaf, which holds no separator, is
/// the rest.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::is_dos_device_name,
    no_dos_device_name
)]
#[kani::unwind(6)]
fn append_leaf_adds_exactly_one_component() {
    let base_bytes: [u8; 3] = kani::any();
    let leaf_bytes: [u8; 3] = kani::any();
    let base = any_ascii_text(&base_bytes);
    let leaf = any_ascii_text(&leaf_bytes);
    let Ok(leaf_name) = RelativeName::validated(leaf) else {
        return;
    };
    let mut directory_path = OsString::with_capacity(base_bytes.len() + 1 + leaf_bytes.len());
    directory_path.push(base);
    let path = append_leaf(directory_path, leaf_name);
    let bytes = path.as_encoded_bytes();
    assert!(bytes.starts_with(base.as_bytes()));
    assert!(bytes.ends_with(leaf.as_bytes()));
    let added = &bytes[base.len()..bytes.len() - leaf.len()];
    let needs_separator = !matches!(base.as_bytes().last(), None | Some(b'\\' | b'/'));
    assert!(
        added
            == if needs_separator {
                b"\\".as_slice()
            } else {
                b""
            }
    );
    assert!(!leaf.bytes().any(|byte| matches!(byte, b'/' | b'\\')));
    kani::cover!(needs_separator);
    kani::cover!(!needs_separator && !base.is_empty());
}

/// A reparse point is a link exactly when it is a reparse point and its tag carries the
/// name-surrogate bit, so cloud placeholders and dedup files stay files, and the symlink,
/// junction and WSL tags are links, found by every kind-classifying path.
#[kani::proof]
#[kani::unwind(4)]
fn only_name_surrogate_reparse_points_are_links() {
    let attributes: u32 = kani::any();
    let tag: u32 = kani::any();
    let is_directory: bool = kani::any();
    let expected = attributes & 0x400 != 0 && tag & 0x2000_0000 != 0;
    assert!(is_name_surrogate(attributes, tag) == expected);
    let kind = classify_kind(attributes, tag, is_directory);
    assert!((kind == Kind::SymbolicLink) == expected);
    if !expected {
        let device = attributes & 0x40 != 0;
        assert!(
            kind == if is_directory {
                Kind::Directory
            } else if device {
                Kind::Other
            } else {
                Kind::RegularFile
            }
        );
    }
    for tag in REPARSE_TAGS {
        assert!(is_name_surrogate(0x400, tag));
        assert!(classify_kind(0x400, tag, is_directory) == Kind::SymbolicLink);
    }
    for tag in [0x9000_001A_u32, 0x8000_0013] {
        assert!(!is_name_surrogate(0x400, tag));
    }
    kani::cover!(expected, "a link is found");
    kani::cover!(
        !expected && attributes & 0x400 != 0,
        "a non-link reparse point stays a file"
    );
    assert!(!is_wsl_symlink(attributes, tag) || is_name_surrogate(attributes, tag));
    assert!(is_wsl_symlink(0x400, IO_REPARSE_TAG_LX_SYMLINK));
    let is_symlink: bool = kani::any();
    assert!((kind_of_find_data(attributes, is_symlink) == Kind::SymbolicLink) == is_symlink);
    kani::cover!(is_symlink);
    kani::cover!(!is_symlink && attributes & 0x10 != 0);
}

/// Every kind reports its own file-type bits, permission bits of at most 0o755 (0o777 for a
/// link) with no setuid, setgid or sticky bit, no write bit for a read-only file, and no mode
/// for `Other`; a chmod changes only regular files, and sets read-only exactly when no write
/// bit remains.
#[kani::proof]
#[kani::unwind(2)]
fn modes_map_exactly_and_chmod_changes_only_regular_files() {
    let index = kani::any_where(|index: &usize| *index < KINDS.len());
    let kind = KINDS[index];
    let attributes: u32 = kani::any();
    let mode: u32 = kani::any();
    let file_type = [
        0o040_000, 0o100_000, 0o120_000, 0o060_000, 0o020_000, 0o010_000, 0o140_000,
    ];
    match mode_of(kind, attributes) {
        None => {
            assert!(kind == Kind::Other);
        }
        Some(reported) => {
            assert!(reported & 0o170_000 == file_type[index]);
            assert!(reported & 0o7000 == 0);
            if kind != Kind::SymbolicLink {
                assert!(reported & 0o022 == 0);
            }
            if kind == Kind::RegularFile {
                assert!((reported & 0o222 == 0) == (attributes & 1 != 0));
            }
        }
    }
    match readonly_after_chmod(kind, mode) {
        Ok(Some(is_readonly)) => {
            assert!(kind == Kind::RegularFile);
            assert!(is_readonly == (mode & 0o222 == 0));
        }
        Ok(None) => assert!(kind == Kind::Directory && mode & 0o777 == 0o755),
        Err(error) => match kind {
            Kind::Directory => assert!(error == FileError(EOPNOTSUPP) && mode & 0o777 != 0o755),
            Kind::RegularFile => unreachable!(),
            _ => assert!(error == FileError(EACCES)),
        },
    }
    kani::cover!(kind == Kind::RegularFile && readonly_after_chmod(kind, mode) == Ok(Some(true)));
    kani::cover!(kind == Kind::Directory && readonly_after_chmod(kind, mode) == Ok(None));
    kani::cover!(mode_of(kind, attributes).is_none());
}

/// Any FILETIME converts into whole 100 ns ticks below one second, and any guest time converts
/// without panicking (refusing nanoseconds >= 1e9). CBMC cannot decide the seconds of every
/// FILETIME within minutes, so fixed ones show that they floor, out to both extremes.
#[kani::proof]
#[kani::unwind(9)]
fn windows_times_convert_without_panicking() {
    let filetime = time_from_filetime(kani::any());
    assert!(filetime.nanoseconds < 1_000_000_000 && filetime.nanoseconds % 100 == 0);
    const EPOCH_SECONDS: i64 = 11_644_473_600;
    const EPOCH_TICKS: i64 = EPOCH_SECONDS * 10_000_000;
    for (ticks, seconds, nanoseconds) in [
        (EPOCH_TICKS, 0, 0),
        (EPOCH_TICKS + 1, 0, 100),
        (EPOCH_TICKS - 1, -1, 999_999_900),
        (EPOCH_TICKS + 15_000_000, 1, 500_000_000),
        (0, -EPOCH_SECONDS, 0),
        (-1, -EPOCH_SECONDS - 1, 999_999_900),
        (i64::MIN, -922_337_203_686 - EPOCH_SECONDS, 522_419_200),
        (i64::MAX, 922_337_203_685 - EPOCH_SECONDS, 477_580_700),
    ] {
        let converted = time_from_filetime(ticks);
        assert!(converted.seconds == seconds && converted.nanoseconds == nanoseconds);
    }
    let time = Time {
        seconds: kani::any(),
        nanoseconds: kani::any(),
    };
    let converted = system_time_from_time(time);
    if time.nanoseconds >= 1_000_000_000 {
        assert!(converted == Err(FileError(EINVAL)));
    }
    kani::cover!(filetime.nanoseconds > 0);
    kani::cover!(converted.is_ok());
}

/// Any text of up to two bytes, standing in for std's UTF-16 decoding of a symlink or junction,
/// whose allocations exceed CBMC's memory.
fn any_utf16_path(_: &[u8], _: usize) -> Result<String, FileError> {
    let bytes: [u8; 2] = kani::any();
    any_text(&bytes).map(str::to_owned).ok_or(FileError(EINVAL))
}

/// A slice of up to `N` symbolic bytes.
fn any_buffer<const N: usize>(bytes: &[u8; N]) -> &[u8] {
    &bytes[..kani::any_where(|length: &usize| *length <= N)]
}

/// Runs `$check::<N>` for a symbolic `N` among the listed lengths: CBMC's memory model cannot
/// allocate a symbolic number of bytes, which the parsers do, so each length is its own case.
macro_rules! at_each_length {
    ($check:ident, [$($length:literal),*]) => {
        match kani::any::<usize>() {
            $($length => $check::<$length>(),)*
            _ => kani::assume(false),
        }
    };
}

/// The WSL parser accepts exactly a WSL version followed by a non-empty UTF-8 target, and
/// returns that target as is.
#[kani::proof]
#[kani::unwind(8)]
fn wsl_symlink_data_is_parsed_exactly() {
    at_each_length!(check_wsl_symlink_data, [0, 3, 4, 5, 6, 7]);
}

fn check_wsl_symlink_data<const N: usize>() {
    let data: [u8; N] = kani::any();
    let parsed = parse_wsl_symlink_data(&data);
    let has_version = N >= 4 && data[..4] == WSL_SYMLINK_VERSION.to_le_bytes();
    let is_accepted = parsed.is_ok();
    match parsed {
        Ok(target) => {
            assert!(has_version && N > 4);
            assert!(target.as_bytes() == &data[4..]);
        }
        Err(error) => {
            assert!(error == FileError(EINVAL));
            assert!(!has_version || N == 4 || std::str::from_utf8(&data[4..]).is_err());
        }
    }
    kani::cover!(
        is_accepted == (N > 4),
        "a target is accepted where one fits after the version, refused otherwise"
    );
}

/// Reparse headers and symlink/junction path slices stay inside their buffers, and only the
/// WSL symlink, symlink and mount-point tags are readable.
#[kani::proof]
#[kani::unwind(5)]
fn reparse_buffers_stay_inside_bounds_and_link_tags() {
    let bytes: [u8; 24] = kani::any();
    let buffer = any_buffer(&bytes);
    let header_length = if kani::any() { 8 } else { 12 };
    let path = reparse_path_bytes(buffer, header_length);
    if buffer.len() < header_length {
        assert!(path == Err(FileError(EINVAL)));
    } else if let Ok(path) = path {
        let offset = usize::from(u16::from_le_bytes([buffer[0], buffer[1]]));
        let length = usize::from(u16::from_le_bytes([buffer[2], buffer[3]]));
        assert!(offset % 2 == 0 && length % 2 == 0);
        assert!(path.len() == length && header_length + offset + length <= buffer.len());
        assert!(std::ptr::eq(
            path.as_ptr(),
            buffer[header_length + offset..].as_ptr()
        ));
    }
    let parsed = reparse_data(buffer);
    if buffer.len() < REPARSE_HEADER_BYTES {
        assert!(parsed == Err(FileError(EINVAL)));
    } else if let Ok((tag, data)) = parsed {
        assert!(tag == u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]));
        let length = usize::from(u16::from_le_bytes([buffer[4], buffer[5]]));
        assert!(data.len() == length && REPARSE_HEADER_BYTES + length <= buffer.len());
        assert!(std::ptr::eq(
            data.as_ptr(),
            buffer[REPARSE_HEADER_BYTES..].as_ptr()
        ));
    }
    let mut header = [0_u8; REPARSE_HEADER_BYTES];
    let tag: u32 = kani::any();
    header[..4].copy_from_slice(&tag.to_le_bytes());
    let is_known_tag = REPARSE_TAGS.contains(&tag);
    assert!(parse_reparse_target(&header) == Err(FileError(EINVAL)));
    kani::cover!(path.is_ok() && !path.unwrap().is_empty());
    kani::cover!(parsed.is_ok());
    kani::cover!(is_known_tag);
    kani::cover!(!is_known_tag);
}

static ACCEPTED_TARGET: AtomicUsize = AtomicUsize::new(0);
static ACCEPTED_TARGET_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Records the target it accepts; `names.rs`'s proofs say which targets the real one accepts.
fn validate_target_model(target: &str) -> Result<(), FileError> {
    if kani::any() {
        ACCEPTED_TARGET.store(target.as_ptr() as usize, Ordering::Relaxed);
        ACCEPTED_TARGET_BYTES.store(target.len(), Ordering::Relaxed);
        Ok(())
    } else if kani::any() {
        Err(FileError(EPERM))
    } else {
        Err(FileError(EINVAL))
    }
}

/// `readlink` hands a guest exactly the target `validate_target` accepted, whichever link tag the
/// buffer carries. std's UTF-16 decoding of symlink and junction targets is stubbed with any
/// short text. A header claiming one byte more than the buffer holds is refused; other claims
/// are `reparse_buffers_stay_inside_bounds_and_link_tags`'s.
#[kani::proof]
#[kani::stub(parse_reparse_path, any_utf16_path)]
#[kani::stub(
    crate::filesystem::share::names::validate_target,
    validate_target_model
)]
#[kani::unwind(8)]
fn readlink_yields_only_guest_safe_targets() {
    at_each_length!(check_readlink, [13, 14, 16]);
}

fn check_readlink<const N: usize>() {
    let mut buffer: [u8; N] = kani::any();
    let tag = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    buffer[4..6].copy_from_slice(
        &u16::try_from(N - REPARSE_HEADER_BYTES + 1)
            .unwrap()
            .to_le_bytes(),
    );
    assert!(readlink_target(&buffer).is_err());
    buffer[4..6].copy_from_slice(
        &u16::try_from(N - REPARSE_HEADER_BYTES)
            .unwrap()
            .to_le_bytes(),
    );
    let result = readlink_target(&buffer);
    if let Ok(target) = &result {
        assert!(target.as_ptr() as usize == ACCEPTED_TARGET.load(Ordering::Relaxed));
        assert!(target.len() == ACCEPTED_TARGET_BYTES.load(Ordering::Relaxed));
    }
    kani::cover!(
        result.is_ok() && tag == IO_REPARSE_TAG_LX_SYMLINK,
        "a WSL target is handed over"
    );
    kani::cover!(
        result.is_ok() && tag != IO_REPARSE_TAG_LX_SYMLINK,
        "a symlink or junction target is handed over"
    );
    kani::cover!(
        result.is_err() && !REPARSE_TAGS.contains(&tag),
        "another tag is refused"
    );
}

/// A WSL link buffer for a target is the reparse header (the WSL tag, a data length covering the
/// rest, zero reserved), then the WSL version, then the target bytes, and `reparse_data` hands the
/// WSL parser exactly the version and target, which `wsl_symlink_data_is_parsed_exactly` reads.
/// Only a target `validate_target` accepted gets one.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::validate_target,
    validate_target_model
)]
#[kani::unwind(8)]
fn wsl_symlink_buffer_has_the_layout_the_parsers_read() {
    at_each_length!(check_buffer_layout, [1, 2, 3, 4]);
}

fn check_buffer_layout<const N: usize>() {
    let target: [u8; N] = kani::any();
    let Ok(text) = std::str::from_utf8(&target) else {
        return;
    };
    let Ok(buffer) = wsl_symlink_buffer(text) else {
        assert!(ACCEPTED_TARGET.load(Ordering::Relaxed) == 0);
        kani::cover!(true, "a refused target gets no buffer");
        return;
    };
    assert!(ACCEPTED_TARGET.load(Ordering::Relaxed) == text.as_ptr() as usize);
    assert!(buffer.len() == REPARSE_HEADER_BYTES + 4 + N);
    assert!(buffer[..4] == IO_REPARSE_TAG_LX_SYMLINK.to_le_bytes());
    assert!(usize::from(u16::from_le_bytes([buffer[4], buffer[5]])) == 4 + N);
    assert!(buffer[6..8] == [0, 0]);
    assert!(buffer[8..12] == WSL_SYMLINK_VERSION.to_le_bytes());
    assert!(buffer[12..] == target);
    let read_back = reparse_data(&buffer);
    assert!(read_back.is_ok_and(|(tag, data)| {
        tag == IO_REPARSE_TAG_LX_SYMLINK && std::ptr::eq(data, &buffer[REPARSE_HEADER_BYTES..])
    }));
    kani::cover!(!text.is_empty(), "a target is laid out and read back");
}

struct FailingChannel;

impl Read for FailingChannel {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::ConnectionReset.into())
    }
}

/// The launcher reads a request as the handle and the text in it, without text as a request to
/// read the link, refuses text that is not UTF-8, and the VM encodes a request the same way.
#[kani::proof]
#[kani::unwind(14)]
fn symlink_requests_are_read_exactly() {
    at_each_length!(check_request, [0, 1, 2]);
}

fn check_request<const N: usize>() {
    let link: u64 = kani::any();
    let text: [u8; N] = kani::any();
    let mut message = link.to_le_bytes().to_vec();
    message.extend((N as u16).to_le_bytes());
    message.extend(text);
    let request = SymlinkRequest::read(&mut message.as_slice());
    match &request {
        Ok(request) => {
            assert!(request.link == link);
            assert!(request.target.as_deref().unwrap_or_default().as_bytes() == text);
            assert!(request.target.is_none() == (N == 0));
            assert!(request.encode().is_ok_and(|encoded| encoded == message));
        }
        Err(_) => assert!(std::str::from_utf8(&text).is_err()),
    }
    kani::cover!(request.is_ok(), "a request is read");
}

/// A request cut short anywhere, a failing channel and text past the two-byte length field are
/// refused.
#[kani::proof]
#[kani::unwind(13)]
#[allow(unsafe_code)]
fn broker_refuses_cut_and_overlong_requests() {
    let message: [u8; 11] = [0, 0, 0, 0, 0, 0, 0, 0, 2, 0, b'a'];
    for length in 0..=message.len() {
        assert!(SymlinkRequest::read(&mut &message[..length]).is_err());
    }
    assert!(SymlinkRequest::read(&mut FailingChannel).is_err());

    const TOO_LONG: usize = u16::MAX as usize + 1;
    static TEXT: [u8; TOO_LONG] = [b'a'; TOO_LONG];
    // SAFETY: every byte is ASCII.
    let text = unsafe { std::str::from_utf8_unchecked(&TEXT) };
    let mut bytes = Vec::new();
    let is_refused = write_text(&mut bytes, text).is_err();
    assert!(is_refused && bytes.is_empty());
    kani::cover!(is_refused, "cut and overlong requests are refused");
}

/// The launcher asks for write rights on the VM's handle exactly to make a link, which Windows
/// grants only if the VM has them, and never for the right to delete.
#[kani::proof]
#[kani::unwind(2)]
fn a_link_request_needs_write_rights_only_to_make_a_link() {
    let request = SymlinkRequest {
        link: kani::any(),
        target: kani::any::<bool>().then(String::new),
    };
    let access = request.link_access();
    assert!((access & FILE_WRITE_DATA != 0) == request.target.is_some());
    assert!((access & FILE_WRITE_ATTRIBUTES != 0) == request.target.is_some());
    assert!(access & !(FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES) == 0);
    kani::cover!(request.target.is_some(), "a link is made");
    kani::cover!(request.target.is_none(), "a link is read");
}
