use terra_runtime::component::AccessMode;
use terra_runtime::component::block::backing::{DiskGrant, DiskHandle};
use terra_runtime::{TrustedArtifact, TrustedArtifacts};

pub mod agent;
#[allow(dead_code)]
#[path = "../../src/test_fixtures.rs"]
pub mod artifacts;
pub mod stream_relay;

/// Reads four bytes from its input stream and returns them.
pub const STREAM_CONSUMER: &str = r#"(component
    (type $bytes (stream u8))
    (core module $storage (memory (export "memory") 1 1))
    (core instance $storage (instantiate $storage))
    (alias core export $storage "memory" (core memory $memory))
    (core func $read (canon stream.read $bytes (memory $memory) async))
    (core func $close (canon stream.drop-readable $bytes))
    (core func $new (canon waitable-set.new))
    (core func $drop (canon waitable-set.drop))
    (core func $join (canon waitable.join))
    (core func $return (canon task.return (result u32)))
    (core instance $io
        (export "read" (func $read)) (export "close" (func $close))
        (export "new" (func $new)) (export "drop" (func $drop))
        (export "join" (func $join)) (export "return" (func $return)))
    (core module $module
        (import "storage" "memory" (memory 1 1))
        (import "io" "read" (func $read (param i32 i32 i32) (result i32)))
        (import "io" "close" (func $close (param i32)))
        (import "io" "new" (func $new (result i32)))
        (import "io" "drop" (func $drop (param i32)))
        (import "io" "join" (func $join (param i32 i32)))
        (import "io" "return" (func $return (param i32)))
        (global $input (mut i32) (i32.const 0))
        (global $set (mut i32) (i32.const 0))
        (func $finish (param $result i32) (result i32)
            local.get $result i32.const 4 i32.shr_u i32.const 4 i32.ne
            if unreachable end
            global.get $input call $close
            global.get $set call $drop
            i32.const 0 i32.load call $return
            i32.const 0)
        (func (export "consume") (param $input i32) (result i32)
            (local $result i32)
            local.get $input global.set $input
            call $new global.set $set
            local.get $input global.get $set call $join
            local.get $input i32.const 0 i32.const 4 call $read local.tee $result
            i32.const -1 i32.eq
            if (result i32)
                global.get $set i32.const 4 i32.shl i32.const 2 i32.or
            else local.get $result call $finish end)
        (func (export "callback") (param i32 i32 i32) (result i32)
            local.get 2 call $finish))
    (core instance $instance (instantiate $module
        (with "storage" (instance $storage)) (with "io" (instance $io))))
    (alias core export $instance "consume" (core func $consume))
    (alias core export $instance "callback" (core func $callback))
    (func (export "consume") async (param "input" $bytes) (result u32)
        (canon lift (core func $consume) async (callback $callback))))"#;

/// An empty writable disk in a temporary file that only the grant still reaches.
pub fn temporary_disk(capacity: u64) -> DiskGrant {
    let file = tempfile::NamedTempFile::new().expect("disk file");
    file.as_file().set_len(capacity).expect("disk capacity");
    DiskGrant::File(DiskHandle::open(file.path(), AccessMode::ReadWrite).expect("disk"))
}
