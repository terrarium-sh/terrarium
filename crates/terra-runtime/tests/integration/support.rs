use terra_runtime::component::AccessMode;
use terra_runtime::component::block::backing::{DiskGrant, DiskHandle};
use terra_runtime::{TrustedArtifact, TrustedArtifacts};

pub mod agent;
#[allow(dead_code)]
#[path = "../../src/test_fixtures.rs"]
pub mod artifacts;
pub mod stream_relay;

/// An empty writable disk in a temporary file that only the grant still reaches.
pub fn temporary_disk(capacity: u64) -> DiskGrant {
    let file = tempfile::NamedTempFile::new().expect("disk file");
    file.as_file().set_len(capacity).expect("disk capacity");
    DiskGrant::File(DiskHandle::open(file.path(), AccessMode::ReadWrite).expect("disk"))
}
