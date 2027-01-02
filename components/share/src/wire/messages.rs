//! The FUSE messages of the kernel's `include/uapi/linux/fuse.h`. Each structure is its `fuse_*`
//! namesake, field for field. The guest and Wasm are both little-endian.

use zerocopy::little_endian::U64;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, TryFromBytes};

#[derive(Clone, Copy, PartialEq, TryFromBytes, KnownLayout, Immutable)]
#[expect(dead_code, reason = "the guest's bytes name the operation")]
#[repr(u32)]
pub enum Opcode {
    Lookup = 1,
    Forget = 2,
    Getattr = 3,
    Setattr = 4,
    Readlink = 5,
    Symlink = 6,
    Mkdir = 9,
    Unlink = 10,
    Rmdir = 11,
    Rename = 12,
    Link = 13,
    Open = 14,
    Read = 15,
    Write = 16,
    Statfs = 17,
    Release = 18,
    Fsync = 20,
    Init = 26,
    Opendir = 27,
    Readdir = 28,
    Releasedir = 29,
    Fsyncdir = 30,
    Getlk = 31,
    Setlk = 32,
    Setlkw = 33,
    Create = 35,
    Destroy = 38,
    BatchForget = 42,
    Fallocate = 43,
    Readdirplus = 44,
    Rename2 = 45,
    Lseek = 46,
    Syncfs = 50,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct InHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub node: u64,
    _uid: u32,
    _gid: u32,
    _pid: u32,
    _extension_len: u16,
    _padding: u16,
}

#[derive(IntoBytes, Immutable)]
#[repr(C)]
pub struct OutHeader {
    pub len: u32,
    pub error: i32,
    pub unique: u64,
}

/// Ends before the fields that only protocol versions newer than 7.35 send.
#[derive(FromBytes)]
#[repr(C)]
pub struct InitIn {
    pub major: u32,
    pub minor: u32,
    _max_readahead: u32,
    pub flags: u32,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct InitOut {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub max_write: u32,
    pub time_granularity_nanos: u32,
    pub max_pages: u16,
    pub map_alignment: u16,
    pub flags2: u32,
    pub max_stack_depth: u32,
    pub request_timeout_secs: u16,
    pub unused: [u16; 11],
}

#[derive(FromBytes)]
#[repr(C)]
pub struct SetattrIn {
    pub valid: u32,
    _padding: u32,
    _handle: u64,
    pub size: u64,
    _lock_owner: u64,
    pub accessed_secs: i64,
    pub modified_secs: i64,
    _changed_secs: i64,
    pub accessed_nanos: u32,
    pub modified_nanos: u32,
    _changed_nanos: u32,
    pub mode: u32,
    _unused4: u32,
    pub uid: u32,
    pub gid: u32,
    _unused5: u32,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct MkdirIn {
    pub mode: u32,
    _umask: u32,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct CreateIn {
    pub flags: u32,
    pub mode: u32,
    _umask: u32,
    _open_flags: u32,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct RenameIn {
    pub new_parent: u64,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct Rename2In {
    pub new_parent: u64,
    pub flags: u32,
    _padding: u32,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct LinkIn {
    pub node: u64,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct OpenIn {
    pub flags: u32,
    _open_flags: u32,
}

/// Both `fuse_read_in` and `fuse_write_in`, which share one layout.
#[derive(FromBytes)]
#[repr(C)]
pub struct TransferIn {
    _handle: u64,
    pub offset: u64,
    pub size: u32,
    _transfer_flags: u32,
    _lock_owner: u64,
    _flags: u32,
    _padding: u32,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct ForgetIn {
    pub lookups: u64,
}

#[derive(FromBytes)]
#[repr(C)]
pub struct BatchForgetIn {
    pub count: u32,
    _dummy: u32,
}

/// Read in place, so its fields accept any alignment.
#[derive(FromBytes, KnownLayout, Immutable)]
#[repr(C)]
pub struct ForgetOne {
    pub node: U64,
    pub lookups: U64,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct Attr {
    pub inode: u64,
    pub size: u64,
    pub blocks: u64,
    pub accessed_secs: i64,
    pub modified_secs: i64,
    pub changed_secs: i64,
    pub accessed_nanos: u32,
    pub modified_nanos: u32,
    pub changed_nanos: u32,
    pub mode: u32,
    pub link_count: u32,
    pub uid: u32,
    pub gid: u32,
    pub device: u32,
    pub block_size: u32,
    pub flags: u32,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct AttrOut {
    pub attr_ttl_secs: u64,
    pub attr_ttl_nanos: u32,
    pub dummy: u32,
    pub attr: Attr,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct EntryOut {
    pub node: u64,
    pub generation: u64,
    pub entry_ttl_secs: u64,
    pub attr_ttl_secs: u64,
    pub entry_ttl_nanos: u32,
    pub attr_ttl_nanos: u32,
    pub attr: Attr,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct OpenOut {
    pub handle: u64,
    pub open_flags: u32,
    pub backing_id: i32,
}

/// The two structures a CREATE returns.
#[derive(IntoBytes, Immutable)]
#[repr(C)]
pub struct CreateOut {
    pub entry: EntryOut,
    pub open: OpenOut,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct WriteOut {
    pub size: u32,
    pub padding: u32,
}

#[derive(Default, IntoBytes, Immutable)]
#[repr(C)]
pub struct StatfsOut {
    pub blocks: u64,
    pub blocks_free: u64,
    pub blocks_available: u64,
    pub files: u64,
    pub files_free: u64,
    pub block_size: u32,
    pub name_max: u32,
    pub fragment_size: u32,
    pub padding: u32,
    pub spare: [u32; 6],
}

/// Comes before each name in a directory listing.
#[derive(IntoBytes, Immutable)]
#[repr(C)]
pub struct Dirent {
    pub inode: u64,
    pub next_offset: u64,
    pub name_len: u32,
    pub kind: u32,
}

const _: () = assert!(
    size_of::<InHeader>() == 40
        && size_of::<InitOut>() == 64
        && size_of::<SetattrIn>() == 88
        && size_of::<CreateIn>() == 16
        && size_of::<Rename2In>() == 16
        && size_of::<TransferIn>() == 40
        && size_of::<BatchForgetIn>() == 8
        && size_of::<AttrOut>() == 104
        && size_of::<EntryOut>() == 128
        && size_of::<OpenOut>() == 16
        && size_of::<WriteOut>() == 8
        && size_of::<StatfsOut>() == 80
);
