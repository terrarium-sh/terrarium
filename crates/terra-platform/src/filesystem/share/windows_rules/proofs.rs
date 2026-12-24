use super::*;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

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

/// Every open of a child that may be a link takes the entry itself (`FILE_OPEN_REPARSE_POINT`),
/// and only opens or creates: no overwrite, supersede or open-if disposition exists. The pin is
/// the one open without the flag, and it names a directory the share already granted.
#[kani::proof]
#[kani::unwind(9)]
fn child_opens_never_follow_links() {
    let opens = [
        NtOpen::read_attributes(),
        NtOpen::write_attributes(),
        NtOpen::directory_metadata(),
        NtOpen::directory_listing(),
        NtOpen::directory_flush(),
        NtOpen::new_directory(),
        NtOpen::new_symlink(),
        NtOpen::file(any_access(), any_opening()),
    ];
    for open in opens {
        assert!(open.options() & FILE_OPEN_REPARSE_POINT != 0);
        assert!(open.disposition() == FILE_OPEN || open.disposition() == FILE_CREATE);
    }
    assert!(NtOpen::pin_directory().disposition() == FILE_OPEN);
    kani::cover!(true, "every open is checked");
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

/// A file open grants the read and write rights `Access` names and no other: reading never
/// carries a write right, and nothing carries `DELETE`.
#[kani::proof]
#[kani::unwind(2)]
fn file_open_grants_only_the_requested_access() {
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
    kani::cover!(access == Access::Read && opening == Opening::OpenExisting);
    kani::cover!(access == Access::ReadWrite && opening == Opening::CreateNew);
}

/// Opens that only inspect an entry hold no data-write right, the directory flush holds only
/// `FILE_ADD_FILE`, and none but the symlink creator holds `DELETE`.
#[kani::proof]
#[kani::unwind(6)]
fn inspecting_opens_hold_no_write_data_right() {
    for open in [
        NtOpen::read_attributes(),
        NtOpen::directory_metadata(),
        NtOpen::directory_listing(),
        NtOpen::new_directory(),
        NtOpen::pin_directory(),
    ] {
        assert!(open.access() & DATA_WRITE_RIGHTS == 0);
    }
    assert!(NtOpen::write_attributes().access() & (FILE_WRITE_DATA | DELETE) == 0);
    assert!(NtOpen::directory_flush().access() == FILE_ADD_FILE);
    assert!(NtOpen::new_symlink().options() & FILE_NON_DIRECTORY_FILE != 0);
    kani::cover!(true, "every inspecting open is checked");
}

/// `Exclusive` never falls back to a file that exists and `Open` never creates, so a guest's
/// create-exclusive cannot be satisfied by another file; a create-or-open tries creation first.
#[kani::proof]
#[kani::unwind(2)]
fn open_plan_creates_only_when_asked() {
    let exclusive = open_plan(Disposition::Exclusive);
    assert!(exclusive.first == Opening::CreateNew && exclusive.after_collision.is_none());
    let open = open_plan(Disposition::Open);
    assert!(open.first == Opening::OpenExisting && open.after_collision.is_none());
    let create = open_plan(Disposition::Create);
    assert!(create.first == Opening::CreateNew);
    assert!(create.after_collision == Some(Opening::OpenExisting));
    kani::cover!(
        create.after_collision.is_some(),
        "create falls back to opening"
    );
}

/// Exactly the two NTSTATUS values for a taken name are collisions, and only
/// `STATUS_FILE_IS_A_DIRECTORY` marks a directory where a file was expected.
#[kani::proof]
#[kani::unwind(2)]
fn only_taken_name_statuses_are_create_collisions() {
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
        Err(FileError::NameTooLong)
    } else {
        Err(FileError::Invalid)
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
            assert!(matches!(error, FileError::Invalid | FileError::NameTooLong));
            kani::cover!(true, "a refused leaf is refused");
        }
    }
}

/// Over `alphabet`, a symbolic path of up to `LENGTH` symbols.
fn any_path<const LENGTH: usize, const SYMBOLS: usize>(
    alphabet: [u8; SYMBOLS],
    buffer: &mut [u8; LENGTH],
) -> &str {
    for byte in buffer.iter_mut() {
        let symbol: usize = kani::any();
        kani::assume(symbol < SYMBOLS);
        *byte = alphabet[symbol];
    }
    let length = kani::any_where(|length: &usize| *length <= buffer.len());
    assert!(alphabet.iter().all(u8::is_ascii));
    // SAFETY: every byte in `alphabet` was asserted to be ASCII.
    #[allow(unsafe_code)]
    unsafe {
        std::str::from_utf8_unchecked(&buffer[..length])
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

/// Names over the walk harnesses' alphabets are never DOS device names, which
/// `dos_device_names_are_exactly_the_reserved_set` pins, so this model is exact for them.
fn no_dos_device_name(_name: &str) -> bool {
    false
}

/// The walk hands the opener every directory name before the last one, in order, and returns the
/// last name as the leaf, untouched.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::is_dos_device_name,
    no_dos_device_name
)]
#[kani::unwind(7)]
fn walk_opens_the_parents_in_order_and_returns_the_leaf() {
    let mut buffer = [0; 5];
    let path = any_path([b'a', b'/'], &mut buffer);
    let base = path.as_ptr() as usize;
    let mut opened = 0_usize;
    let mut next_start = 0_usize;
    let walked = walk_to_parent(0_usize, path, |depth, name| {
        let name = name.as_str();
        assert!(name.as_ptr() as usize == base + next_start);
        assert!(name.bytes().all(|byte| byte != b'/'));
        next_start += name.len() + 1;
        assert!(path.as_bytes()[next_start - 1] == b'/');
        opened += 1;
        Ok(depth + 1)
    });
    if let Ok((depth, leaf)) = walked {
        let leaf = leaf.as_str();
        assert!(leaf.as_ptr() as usize == base + next_start);
        assert!(leaf.bytes().all(|byte| byte != b'/'));
        assert!(next_start + leaf.len() == path.len());
        assert!(depth == opened);
    }
    kani::cover!(walked.is_ok() && opened > 0);
}

const WALK_PATH_BYTES: usize = 4;
const WALK_SLOTS: usize = WALK_PATH_BYTES + 1;

static WALK_BASE_PTR: AtomicUsize = AtomicUsize::new(0);
static WALK_ALLOW_MASK: AtomicU8 = AtomicU8::new(0);
static WALK_CHECKED_LENS: [AtomicUsize; WALK_SLOTS] = [
    AtomicUsize::new(usize::MAX),
    AtomicUsize::new(usize::MAX),
    AtomicUsize::new(usize::MAX),
    AtomicUsize::new(usize::MAX),
    AtomicUsize::new(usize::MAX),
];

fn component_offset(name: &str, base: usize) -> usize {
    let address = name.as_ptr() as usize;
    assert!(address >= base);
    let offset = address - base;
    assert!(offset < WALK_SLOTS);
    offset
}

/// Records every Windows-rules component passed to `validate_leaf_for` and decides acceptance
/// from `WALK_ALLOW_MASK` keyed by the component's start offset in the path.
fn record_walk_validation(name: &str, rules: LeafRules) -> Result<(), FileError> {
    assert!(rules == LeafRules::Windows);
    let offset = component_offset(name, WALK_BASE_PTR.load(Ordering::Relaxed));
    WALK_CHECKED_LENS[offset].store(name.len(), Ordering::Relaxed);
    if (WALK_ALLOW_MASK.load(Ordering::Relaxed) & (1_u8 << offset)) != 0 {
        Ok(())
    } else if kani::any() {
        Err(FileError::NameTooLong)
    } else {
        Err(FileError::Invalid)
    }
}

struct PathComponents {
    all_valid: bool,
    leaf_offset: usize,
    leaf_len: usize,
    offsets: [usize; WALK_SLOTS],
    lens: [usize; WALK_SLOTS],
    count: usize,
}

fn path_components(bytes: &[u8], allow_mask: u8) -> PathComponents {
    let mut offsets = [0; WALK_SLOTS];
    let mut lens = [0; WALK_SLOTS];
    let mut count = 0;
    let mut start = 0;
    let mut all_valid = true;
    let mut index = 0;
    while index < bytes.len() {
        if matches!(bytes[index], b'/' | b'\\') {
            offsets[count] = start;
            lens[count] = index - start;
            all_valid &= (allow_mask & (1_u8 << start)) != 0;
            count += 1;
            start = index + 1;
        }
        index += 1;
    }
    let leaf_offset = start;
    let leaf_len = bytes.len() - start;
    offsets[count] = leaf_offset;
    lens[count] = leaf_len;
    all_valid &= (allow_mask & (1_u8 << leaf_offset)) != 0;
    count += 1;
    PathComponents {
        all_valid,
        leaf_offset,
        leaf_len,
        offsets,
        lens,
        count,
    }
}

/// Every component of a path must be accepted by `validate_leaf_for` under Windows rules or
/// the walk ends in a refusal, and a leaf refused up front opens no directory; `names.rs`'s
/// proofs pin which components `validate_leaf_for` refuses.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::validate_leaf_for,
    record_walk_validation
)]
#[kani::unwind(7)]
fn walk_refuses_any_unvalidated_component() {
    let mut buffer = [0; WALK_PATH_BYTES];
    let path = any_path([b'a', b'/', b'\\'], &mut buffer);
    let base = path.as_ptr() as usize;
    let allow_mask: u8 = kani::any();
    WALK_BASE_PTR.store(base, Ordering::Relaxed);
    WALK_ALLOW_MASK.store(allow_mask, Ordering::Relaxed);
    let components = path_components(path.as_bytes(), allow_mask);
    let mut opened = 0_usize;
    let walked = walk_to_parent(0_usize, path, |depth, name| {
        let offset = component_offset(name.as_str(), base);
        assert!((allow_mask & (1_u8 << offset)) != 0);
        assert!(WALK_CHECKED_LENS[offset].load(Ordering::Relaxed) == name.as_str().len());
        opened += 1;
        Ok(*depth)
    });
    assert!(walked.is_ok() == components.all_valid);
    if let Ok((_, leaf)) = walked {
        let offset = component_offset(leaf.as_str(), base);
        assert!(offset == components.leaf_offset && leaf.as_str().len() == components.leaf_len);
        let mut index = 0;
        while index < components.count {
            assert!(
                WALK_CHECKED_LENS[components.offsets[index]].load(Ordering::Relaxed)
                    == components.lens[index]
            );
            index += 1;
        }
    }
    if (allow_mask & (1_u8 << components.leaf_offset)) == 0 {
        assert!(opened == 0);
    }
    kani::cover!(walked.is_ok());
    kani::cover!(!components.all_valid && opened > 0);
}

/// An opener's refusal, such as a link on the way, stops the walk at that directory.
#[kani::proof]
#[kani::unwind(5)]
fn walk_stops_at_the_first_refused_directory() {
    let refuse_at: usize = kani::any();
    let mut opened = 0_usize;
    let walked = walk_to_parent(0_usize, "a/b/c/d", |depth, _| {
        opened += 1;
        if opened - 1 == refuse_at {
            Err(FileError::Loop)
        } else {
            Ok(depth + 1)
        }
    });
    assert!(walked.is_err() == (refuse_at < 3));
    assert!(opened == if refuse_at < 3 { refuse_at + 1 } else { 3 });
    kani::cover!(walked.is_err(), "a refusal stops the walk");
    kani::cover!(walked.is_ok(), "every directory opens");
}

/// The walk to a link's parent refuses as read-only the first directory it opens whose identity
/// is a read-only grant, opening nothing past it, and otherwise ends where `walk_to_parent` ends:
/// a link is never made beneath a read-only share, whichever writable share the request names.
#[kani::proof]
#[kani::unwind(5)]
fn the_link_walk_never_enters_a_read_only_grant() {
    let read_only_grants = [any_identity(), any_identity()];
    let identities = [any_identity(), any_identity(), any_identity()];
    let mut opened = 0_usize;
    let is_read_only_grant = |identity: &FileId| read_only_grants.contains(identity);
    let walked = walk_to_writable_parent(0_usize, "a/b/c/d", is_read_only_grant, |depth, _| {
        let identity = identities[opened];
        opened += 1;
        Ok((depth + 1, identity))
    });
    let first_read_only = identities
        .iter()
        .position(|identity| read_only_grants.contains(identity));
    match first_read_only {
        Some(index) => assert!(matches!(walked, Err(FileError::ReadOnly)) && opened == index + 1),
        None => assert!(matches!(walked, Ok((3, leaf)) if leaf.as_str() == "d") && opened == 3),
    }
    kani::cover!(
        first_read_only == Some(1),
        "a read-only grant part way is refused"
    );
    kani::cover!(
        walked.is_ok(),
        "a walk beside every read-only grant reaches the parent"
    );
}

/// Appending a leaf extends the directory's path by one component: the directory path is kept
/// as is, at most one separator joins it to the leaf, and the leaf, which holds no separator, is
/// the rest. `is_dos_device_name` is stubbed to `false`, so a superset of valid leaves is checked.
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

/// Up to three names of up to two bytes, as `components_match_ignoring_ascii_case` takes them.
fn any_components() -> ([[u8; 2]; 3], [usize; 3], usize) {
    let length = || kani::any_where(|length: &usize| *length <= 2);
    (
        kani::any(),
        [length(), length(), length()],
        kani::any_where(|count: &usize| *count <= 3),
    )
}

/// A share root's final path matches the root as typed exactly when both have the same number of
/// components and each pair of names is equal after ASCII uppercasing, so a path one component
/// longer or shorter never matches, whatever its shared names.
#[kani::proof]
#[kani::unwind(4)]
fn root_paths_match_exactly_name_for_name_in_any_ascii_casing() {
    let (left, left_lengths, left_count) = any_components();
    let (right, right_lengths, right_count) = any_components();
    let left_names = (0..left_count).map(|index| &left[index][..left_lengths[index]]);
    let right_names = (0..right_count).map(|index| &right[index][..right_lengths[index]]);
    let matches = components_match_ignoring_ascii_case(left_names, right_names);
    let same_name = |index: usize| {
        left_lengths[index] == right_lengths[index]
            && (0..left_lengths[index]).all(|byte| {
                left[index][byte].to_ascii_uppercase() == right[index][byte].to_ascii_uppercase()
            })
    };
    let shared_names_match = (0..left_count.min(right_count)).all(same_name);
    assert!(matches == (left_count == right_count && shared_names_match));
    kani::cover!(
        matches && left_count == 3 && left[0][0] != right[0][0] && left_lengths[0] > 0,
        "names in different casing match"
    );
    kani::cover!(
        !matches && left_count == right_count + 1 && shared_names_match,
        "a path one component longer does not match"
    );
}

/// The broker serves a request only from a root the launcher holds under the requested identity,
/// returning the first matching grant and allowing writes only when no matching grant is read-only.
#[kani::proof]
#[kani::unwind(5)]
fn broker_serves_only_granted_roots() {
    let roots: [(u8, bool); 3] = kani::any();
    let requested: u8 = kani::any();
    let needs_writable: bool = kani::any();
    let required = if needs_writable {
        AccessMode::ReadWrite
    } else {
        AccessMode::ReadOnly
    };
    let granted = granted_root(&roots, &requested, required, |is_writable| {
        if *is_writable {
            AccessMode::ReadWrite
        } else {
            AccessMode::ReadOnly
        }
    });
    let has_match = roots.iter().any(|(identity, _)| *identity == requested);
    let any_read_only = roots
        .iter()
        .any(|(identity, is_writable)| *identity == requested && !*is_writable);
    let expected = has_match && (!needs_writable || !any_read_only);
    assert!(granted.is_some() == expected);
    if let Some(is_writable) = granted {
        assert!(*is_writable || !needs_writable);
        assert!(!needs_writable || !any_read_only);
    }
    kani::cover!(granted.is_some() && needs_writable);
    kani::cover!(granted.is_none() && has_match && any_read_only && needs_writable);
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
    assert!(
        (not_a_directory_error(attributes) == FileError::Unsupported) == (attributes & 0x40 != 0)
    );
}

/// Find data is a link exactly when std says so; otherwise the attributes decide, and a reparse
/// tag is not known there, so such an entry is never a link.
#[kani::proof]
#[kani::unwind(2)]
fn find_data_links_come_only_from_std() {
    let attributes: u32 = kani::any();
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
            Kind::Directory => assert!(error == FileError::Unsupported && mode & 0o777 != 0o755),
            Kind::RegularFile => unreachable!(),
            _ => assert!(error == FileError::Access),
        },
    }
    kani::cover!(kind == Kind::RegularFile && readonly_after_chmod(kind, mode) == Ok(Some(true)));
    kani::cover!(kind == Kind::Directory && readonly_after_chmod(kind, mode) == Ok(None));
    kani::cover!(mode_of(kind, attributes).is_none());
}

/// Any FILETIME's sub-second part is a whole number of ticks below one second.
#[kani::proof]
#[kani::unwind(2)]
fn filetime_nanoseconds_are_whole_ticks_below_one_second() {
    let time = time_from_filetime(kani::any());
    assert!(time.nanoseconds < 1_000_000_000 && time.nanoseconds % 100 == 0);
    kani::cover!(time.nanoseconds > 0);
}

/// The smallest and largest FILETIMEs convert without overflow, to the floored seconds and the
/// remaining ticks. CBMC cannot decide the 64-bit division for all FILETIMEs in between within
/// minutes, so `filetime_seconds_are_floored` covers those.
#[kani::proof]
#[kani::unwind(2)]
fn filetime_converts_the_extreme_ticks() {
    let low = time_from_filetime(i64::MIN);
    assert!(low.seconds == -922_337_203_686 - 11_644_473_600 && low.nanoseconds == 522_419_200);
    let high = time_from_filetime(i64::MAX);
    assert!(high.seconds == 922_337_203_685 - 11_644_473_600 && high.nanoseconds == 477_580_700);
    kani::cover!(low.seconds < high.seconds, "both extremes convert");
}

/// Converting any guest time never panics, and refuses a sub-second part of a full second.
#[kani::proof]
#[kani::unwind(2)]
fn guest_times_convert_without_panicking() {
    let time = Time {
        seconds: kani::any(),
        nanoseconds: kani::any(),
    };
    let converted = system_time_from_time(time);
    if time.nanoseconds >= 1_000_000_000 {
        assert!(converted == Err(FileError::Invalid));
    }
    kani::cover!(converted.is_ok());
}

/// Any text of up to two bytes, standing in for std's UTF-16 decoding of a symlink or junction,
/// whose allocations exceed CBMC's memory.
fn any_utf16_path(_: &[u8], _: usize) -> Result<String, FileError> {
    let bytes: [u8; 2] = kani::any();
    any_text(&bytes)
        .map(str::to_owned)
        .ok_or(FileError::Invalid)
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
            assert!(error == FileError::Invalid);
            assert!(!has_version || N == 4 || std::str::from_utf8(&data[4..]).is_err());
        }
    }
    kani::cover!(
        is_accepted == (N > 4),
        "a target is accepted where one fits after the version, refused otherwise"
    );
}

/// The path bytes a symlink or junction header points at lie inside the data, whatever offset
/// and length the header claims, for both header sizes; an odd offset or length is refused and
/// a buffer shorter than the header is refused. The UTF-16 decoding that follows is std's.
#[kani::proof]
#[kani::unwind(2)]
fn reparse_paths_stay_inside_the_buffer() {
    let bytes: [u8; 24] = kani::any();
    let data = any_buffer(&bytes);
    let header_length = if kani::any() { 8 } else { 12 };
    let path = reparse_path_bytes(data, header_length);
    if data.len() < header_length {
        assert!(path == Err(FileError::Invalid));
    } else if let Ok(path) = path {
        let offset = usize::from(u16::from_le_bytes([data[0], data[1]]));
        let length = usize::from(u16::from_le_bytes([data[2], data[3]]));
        assert!(offset % 2 == 0 && length % 2 == 0);
        assert!(path.len() == length && header_length + offset + length <= data.len());
        assert!(std::ptr::eq(
            path.as_ptr(),
            data[header_length + offset..].as_ptr()
        ));
    }
    kani::cover!(path.is_ok() && !path.unwrap().is_empty());
}

/// The data a reparse buffer's header claims is exactly the bytes after the header, inside the
/// buffer, for any buffer however truncated or lying about its length.
#[kani::proof]
#[kani::unwind(2)]
fn reparse_data_stays_inside_the_buffer() {
    let bytes: [u8; 24] = kani::any();
    let buffer = any_buffer(&bytes);
    let parsed = reparse_data(buffer);
    if buffer.len() < REPARSE_HEADER_BYTES {
        assert!(parsed == Err(FileError::Invalid));
    } else if let Ok((tag, data)) = parsed {
        assert!(tag == u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]));
        let length = usize::from(u16::from_le_bytes([buffer[4], buffer[5]]));
        assert!(data.len() == length && REPARSE_HEADER_BYTES + length <= buffer.len());
        assert!(std::ptr::eq(
            data.as_ptr(),
            buffer[REPARSE_HEADER_BYTES..].as_ptr()
        ));
    }
    kani::cover!(parsed.is_ok());
}

/// Exactly the WSL symlink, symlink and mount-point tags name a link a guest may read; any
/// other tag, such as a cloud placeholder or dedup stream, is refused whole.
#[kani::proof]
#[kani::unwind(5)]
fn only_link_tags_are_readable() {
    let tag: u32 = kani::any();
    assert!(link_tag(tag).is_some() == REPARSE_TAGS.contains(&tag));
    kani::cover!(link_tag(tag).is_some());
    kani::cover!(link_tag(tag).is_none());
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
        Err(FileError::NotPermitted)
    } else {
        Err(FileError::Invalid)
    }
}

/// `readlink` hands a guest exactly the target `validate_target` accepted, whichever link tag the
/// buffer carries. std's UTF-16 decoding of symlink and junction targets is stubbed with any
/// short text. A header claiming one byte more than the buffer holds is refused; other claims
/// are `reparse_data_stays_inside_the_buffer`'s.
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

/// A target too long for a reparse buffer's 16-bit data length is refused before anything is
/// built.
#[kani::proof]
#[kani::unwind(2)]
#[allow(unsafe_code)]
fn targets_past_the_reparse_length_are_refused() {
    const TOO_LONG: usize = u16::MAX as usize - 3;
    static TARGET: [u8; TOO_LONG] = [b'a'; TOO_LONG];
    // SAFETY: every byte is ASCII.
    let target = unsafe { std::str::from_utf8_unchecked(&TARGET) };
    let refused = wsl_symlink_buffer(target).is_err();
    assert!(refused);
    kani::cover!(refused, "a target past the length field is refused");
}

/// A WSL link buffer for a target is the reparse header (the WSL tag, a data length covering the
/// rest, zero reserved), then the WSL version, then the target bytes, and `reparse_data` hands the
/// WSL parser exactly the version and target, which `wsl_symlink_data_is_parsed_exactly` reads.
#[kani::proof]
#[kani::unwind(8)]
fn wsl_symlink_buffer_has_the_layout_the_parsers_read() {
    at_each_length!(check_buffer_layout, [1, 2, 3, 4]);
}

fn check_buffer_layout<const N: usize>() {
    let target: [u8; N] = kani::any();
    let Ok(text) = std::str::from_utf8(&target) else {
        return;
    };
    let buffer = wsl_symlink_buffer(text).unwrap();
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

/// What `read_symlink` finds on a model root: no link, or one `validate_target_model` may accept or
/// refuse.
const LINKS: [Option<&str>; 2] = [None, Some("a")];

/// A share root model that records each operation the broker runs on it.
struct RecordingRoot {
    is_writable: bool,
    is_failing: bool,
    link: Option<&'static str>,
    calls: std::cell::Cell<u8>,
    created: std::cell::Cell<Option<(*const u8, *const u8)>>,
    probe: FileId,
    probe_is_read_only: std::cell::Cell<Option<bool>>,
    read: std::cell::Cell<Option<*const u8>>,
}

impl SymlinkRoot for RecordingRoot {
    fn access(&self) -> AccessMode {
        if self.is_writable {
            AccessMode::ReadWrite
        } else {
            AccessMode::ReadOnly
        }
    }

    fn create_symlink(
        &self,
        path: &str,
        target: &str,
        is_read_only_grant: &dyn Fn(&FileId) -> bool,
    ) -> io::Result<()> {
        self.calls.set(self.calls.get() + 1);
        self.created.set(Some((path.as_ptr(), target.as_ptr())));
        self.probe_is_read_only
            .set(Some(is_read_only_grant(&self.probe)));
        if self.is_failing {
            Err(io::ErrorKind::Other.into())
        } else {
            Ok(())
        }
    }

    fn read_symlink(&self, path: &str) -> io::Result<Option<String>> {
        self.calls.set(self.calls.get() + 1);
        self.read.set(Some(path.as_ptr()));
        if self.is_failing {
            Err(io::ErrorKind::Other.into())
        } else {
            Ok(self.link.map(str::to_owned))
        }
    }
}

fn any_identity() -> FileId {
    FileId {
        volume: kani::any(),
        high: kani::any(),
        low: kani::any(),
    }
}

fn any_recording_root() -> (FileId, RecordingRoot) {
    let root = RecordingRoot {
        is_writable: kani::any(),
        is_failing: kani::any(),
        link: LINKS[kani::any_where(|index: &usize| *index < LINKS.len())],
        calls: std::cell::Cell::new(0),
        created: std::cell::Cell::new(None),
        probe: any_identity(),
        probe_is_read_only: std::cell::Cell::new(None),
        read: std::cell::Cell::new(None),
    };
    (any_identity(), root)
}

/// The launcher runs a VM's symlink request on exactly one root, the first it holds under the
/// requested identity (for creation, only when no matching grant is read-only), once, with exactly
/// the request's path and target, and touches no other root; a creation hands the root a
/// predicate true exactly for the read-only grants' identities, for its walk to refuse, and a
/// read hands back exactly the target `validate_target` accepted. So a VM that forges requests
/// reaches no share it was not granted.
#[kani::proof]
#[kani::stub(
    crate::filesystem::share::names::validate_target,
    validate_target_model
)]
#[kani::unwind(17)]
fn broker_runs_each_request_only_on_its_granted_root() {
    let roots = [any_recording_root(), any_recording_root()];
    let is_create: bool = kani::any();
    let request = if is_create {
        SymlinkRequest::Create {
            root: any_identity(),
            path: "p".to_owned(),
            target: "t".to_owned(),
        }
    } else {
        SymlinkRequest::Read {
            root: any_identity(),
            path: "p".to_owned(),
        }
    };
    let (requested, path) = match &request {
        SymlinkRequest::Create { root, path, .. } | SymlinkRequest::Read { root, path } => {
            (*root, path.as_ptr())
        }
    };
    let any_read_only = roots
        .iter()
        .any(|(identity, root)| *identity == requested && !root.is_writable);
    let granted = if is_create && any_read_only {
        None
    } else {
        roots
            .iter()
            .position(|(identity, _)| *identity == requested)
    };
    let result = answer_symlink_request(&roots, &request);
    let accepted = ACCEPTED_TARGET.load(Ordering::Relaxed);
    let create_target_refused = matches!(
        result,
        Err(SymlinkRefusal::TargetRefused | SymlinkRefusal::InvalidTarget)
    ) && is_create;
    for (index, (_, root)) in roots.iter().enumerate() {
        let should_call = granted == Some(index) && !create_target_refused;
        assert!(root.calls.get() == u8::from(should_call));
        if is_create {
            assert!(root.read.get().is_none());
        } else {
            assert!(root.created.get().is_none());
        }
    }
    match (granted, &request) {
        (None, _) => assert!(matches!(result, Err(SymlinkRefusal::NotGranted))),
        (Some(index), SymlinkRequest::Create { target, .. }) => {
            let root = &roots[index].1;
            if create_target_refused {
                assert!(accepted == 0 && root.created.get().is_none());
            } else {
                assert!(accepted == target.as_ptr() as usize);
                assert!(ACCEPTED_TARGET_BYTES.load(Ordering::Relaxed) == target.len());
                assert!(root.created.get() == Some((path, target.as_ptr())));
                let probe_is_read_only = roots
                    .iter()
                    .any(|(identity, grant)| *identity == root.probe && !grant.is_writable);
                assert!(root.probe_is_read_only.get() == Some(probe_is_read_only));
                assert!(root.is_failing == matches!(result, Err(SymlinkRefusal::Io(_))));
                assert!(root.is_failing || matches!(result, Ok(None)));
            }
        }
        (Some(index), SymlinkRequest::Read { .. }) => {
            let root = &roots[index].1;
            assert!(root.read.get() == Some(path));
            match &result {
                Ok(Some(target)) => {
                    assert!(!root.is_failing && root.link == Some(target.as_str()));
                    assert!(accepted == target.as_ptr() as usize);
                    assert!(ACCEPTED_TARGET_BYTES.load(Ordering::Relaxed) == target.len());
                }
                Ok(None) => panic!("a read always names a target or refuses"),
                Err(SymlinkRefusal::TargetRefused) => assert!(root.link.is_some() && accepted == 0),
                Err(SymlinkRefusal::InvalidTarget) => {
                    panic!("a read maps every target error to TargetRefused")
                }
                Err(SymlinkRefusal::NotASymlink) => assert!(root.link.is_none()),
                Err(SymlinkRefusal::Io(_)) => assert!(root.is_failing),
                Err(SymlinkRefusal::NotGranted) => panic!("a granted root was refused"),
            }
        }
    }
    kani::cover!(is_create && matches!(result, Ok(None)), "a link created");
    kani::cover!(
        is_create && matches!(result, Err(SymlinkRefusal::TargetRefused)),
        "a refused create target stopped before calling the root"
    );
    kani::cover!(
        is_create && matches!(result, Err(SymlinkRefusal::InvalidTarget)),
        "an invalid create target stopped before calling the root"
    );
    kani::cover!(matches!(result, Ok(Some(_))), "a link read");
    kani::cover!(
        !is_create && matches!(result, Err(SymlinkRefusal::TargetRefused)),
        "a refused read target withheld"
    );
    kani::cover!(granted.is_none() && roots.iter().any(|(identity, _)| *identity == requested));
}

struct FailingChannel;

impl Read for FailingChannel {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::ConnectionReset.into())
    }
}

/// The launcher refuses an unknown request kind, a text that is not UTF-8 and a failing channel
/// instead of reading a request or the VM closing.
#[kani::proof]
#[kani::unwind(3)]
fn broker_refuses_malformed_requests() {
    let mut unknown = [0_u8; 27];
    unknown[0] = kani::any_where(|kind: &u8| *kind != SYMLINK_CREATE && *kind != SYMLINK_READ);
    assert!(SymlinkRequest::read(&mut unknown.as_slice()).is_err());

    let mut not_utf8 = [0_u8; 28];
    not_utf8[0] = SYMLINK_READ;
    not_utf8[25] = 1;
    not_utf8[27] = 0xFF;
    assert!(SymlinkRequest::read(&mut not_utf8.as_slice()).is_err());

    assert!(SymlinkRequest::read(&mut FailingChannel).is_err());
    kani::cover!(true, "every malformed request refused");
}

/// The VM side refuses a text past the two-byte length instead of truncating it.
#[kani::proof]
#[kani::unwind(2)]
#[allow(unsafe_code)]
fn broker_refuses_texts_past_their_length_field() {
    const TOO_LONG: usize = u16::MAX as usize + 1;
    static TEXT: [u8; TOO_LONG] = [b'a'; TOO_LONG];
    // SAFETY: every byte is ASCII.
    let text = unsafe { std::str::from_utf8_unchecked(&TEXT) };
    let mut bytes = Vec::new();
    let refused = write_text(&mut bytes, text).is_err();
    assert!(refused && bytes.is_empty());
    kani::cover!(refused, "a text past its length field is refused");
}
