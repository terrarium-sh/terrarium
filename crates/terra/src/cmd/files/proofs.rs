use super::{Announced, Refusal, Remaining, check_accepted, check_done, check_sending};
use terra_protocol::{FileReply, MAX_TRANSFER_FILE_BYTES};

fn any_reply() -> FileReply {
    match kani::any::<u8>() % 4 {
        0 => FileReply::Accepted,
        1 => FileReply::Sending {
            size: kani::any(),
            executable: kani::any(),
        },
        2 => FileReply::Done,
        _ => FileReply::Err(String::from("reason")),
    }
}

/// A get takes raw bytes only after a `Sending` within the limit, and then exactly the size and
/// executable bit it announced. A size past the limit is refused, and every other reply ends the
/// copy, the guest's own error with its reason.
#[kani::proof]
#[kani::unwind(8)]
fn only_a_sending_within_the_limit_announces_a_file() {
    let reply = any_reply();
    let checked = check_sending(reply.clone());
    match reply {
        FileReply::Sending { size, executable } if size <= MAX_TRANSFER_FILE_BYTES => {
            assert!(checked == Ok(Announced { size, executable }));
        }
        FileReply::Sending { size, .. } => assert!(checked == Err(Refusal::PastTheLimit(size))),
        FileReply::Err(reason) => assert!(checked == Err(Refusal::Guest(reason))),
        FileReply::Accepted | FileReply::Done => {
            assert!(matches!(checked, Err(Refusal::OutOfTurn(_))));
        }
    }
    kani::cover!(
        checked
            .as_ref()
            .is_ok_and(|announced| announced.size == MAX_TRANSFER_FILE_BYTES)
    );
    kani::cover!(checked == Err(Refusal::PastTheLimit(MAX_TRANSFER_FILE_BYTES + 1)));
    kani::cover!(matches!(checked, Err(Refusal::Guest(_))));
    kani::cover!(checked == Err(Refusal::OutOfTurn("Done")));
}

/// A put sends its bytes only after `Accepted`, and a copy is complete only on `Done`: every other
/// reply ends it before a rename, the guest's own error with its reason.
#[kani::proof]
#[kani::unwind(8)]
fn each_step_takes_only_its_own_reply() {
    let reply = any_reply();
    let accepted = check_accepted(reply.clone());
    let done = check_done(reply.clone());
    match reply {
        FileReply::Accepted => {
            assert!(accepted.is_ok());
            assert!(matches!(done, Err(Refusal::OutOfTurn(_))));
        }
        FileReply::Sending { .. } => {
            assert!(matches!(accepted, Err(Refusal::OutOfTurn(_))));
            assert!(matches!(done, Err(Refusal::OutOfTurn(_))));
        }
        FileReply::Done => {
            assert!(matches!(accepted, Err(Refusal::OutOfTurn(_))));
            assert!(done.is_ok());
        }
        FileReply::Err(reason) => {
            assert!(accepted == Err(Refusal::Guest(reason.clone())));
            assert!(done == Err(Refusal::Guest(reason)));
        }
    }
    kani::cover!(accepted.is_ok());
    kani::cover!(done.is_ok());
    kani::cover!(done == Err(Refusal::OutOfTurn("Sending")));
    kani::cover!(accepted == Err(Refusal::OutOfTurn("Done")));
}

/// A read never asks for more than its buffer holds or the copy still owes, and asks for nothing
/// only once nothing is owed.
#[kani::proof]
#[kani::unwind(2)]
fn a_read_asks_for_at_most_what_is_owed() {
    let owed: u64 = kani::any();
    let capacity: usize = kani::any();
    kani::assume(capacity > 0);
    let want = Remaining(owed).next_read_len(capacity);
    match want {
        None => assert!(owed == 0),
        Some(want) => assert!(want >= 1 && want <= capacity && want as u64 <= owed),
    }
    kani::cover!(want == Some(capacity));
    kani::cover!(want.is_some_and(|want| want < capacity));
    kani::cover!(want.is_none());
}

/// Counting a read takes exactly its bytes off what is owed. A read of nothing, a stream that
/// ended early, or of more than is owed is refused and changes nothing.
#[kani::proof]
#[kani::unwind(2)]
fn a_read_counts_only_within_what_is_owed() {
    let owed: u64 = kani::any();
    let received: usize = kani::any();
    let mut remaining = Remaining(owed);
    let is_taken = remaining.take(received);
    assert!(is_taken == (received > 0 && received as u64 <= owed));
    assert!(
        remaining.0
            == if is_taken {
                owed - received as u64
            } else {
                owed
            }
    );
    kani::cover!(is_taken && remaining.0 == 0);
    kani::cover!(is_taken && remaining.0 > 0);
    kani::cover!(!is_taken && received == 0);
    kani::cover!(!is_taken && received > 0);
}

const STEPS: usize = 4;

/// Over a copy of up to four reads, whatever lengths a reader returns within the slice it is
/// handed, every counted read makes progress, the bytes written never pass the announced size,
/// and the copy ends only once exactly that many were written.
#[kani::proof]
#[kani::unwind(5)]
fn a_copy_writes_exactly_its_announced_size() {
    let size: u64 = kani::any();
    let capacity: usize = kani::any();
    kani::assume(capacity > 0);
    let mut remaining = Remaining(size);
    let mut written: u64 = 0;
    for _ in 0..STEPS {
        let Some(want) = remaining.next_read_len(capacity) else {
            assert!(written == size);
            kani::cover!(size > capacity as u64, "a copy of several reads completes");
            return;
        };
        let received: usize = kani::any();
        kani::assume(received <= want);
        let owed = remaining.0;
        if !remaining.take(received) {
            assert!(received == 0 && written < size);
            kani::cover!(written > 0, "a stream that ends early is refused");
            return;
        }
        assert!(remaining.0 < owed);
        written += received as u64;
        assert!(written <= size && written + remaining.0 == size);
    }
}
