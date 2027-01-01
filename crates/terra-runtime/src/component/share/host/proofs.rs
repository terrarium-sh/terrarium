//! What the component claims and what the host answers cross the boundary unchanged.
use super::*;

fn any_kind() -> Kind {
    match kani::any_where(|choice: &u8| *choice < 8) {
        0 => Kind::Directory,
        1 => Kind::RegularFile,
        2 => Kind::SymbolicLink,
        3 => Kind::BlockDevice,
        4 => Kind::CharacterDevice,
        5 => Kind::Fifo,
        6 => Kind::Socket,
        _ => Kind::Other,
    }
}

fn any_time() -> Time {
    Time {
        seconds: kani::any(),
        nanoseconds: kani::any(),
    }
}

/// The object a location claims is the one its stat described, so the host compares what it once
/// saw. Each time reaches the guest under its own name.
#[kani::proof]
#[kani::unwind(2)]
fn objects_and_times_cross_the_boundary_unchanged() {
    let stat = Stat {
        identity: FileId {
            volume: kani::any(),
            high: kani::any(),
            low: kani::any(),
        },
        generation: kani::any(),
        kind: any_kind(),
        mode: kani::any(),
        link_count: kani::any(),
        size: kani::any(),
        accessed: Some(any_time()),
        modified: Some(any_time()),
        changed: Some(any_time()),
    };
    let sent = wit::FileStat::from(stat);
    assert!(ObjectId::from(sent.object) == stat.object());
    assert!(sent.mode == stat.mode);
    assert!(sent.link_count == stat.link_count && sent.size == stat.size);
    assert!(sent.accessed.map(Time::from) == stat.accessed);
    assert!(sent.modified.map(Time::from) == stat.modified);
    assert!(sent.changed.map(Time::from) == stat.changed);
    kani::cover!(stat.kind == Kind::Other, "every kind is sent");
}
