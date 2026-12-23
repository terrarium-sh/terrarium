use std::collections::VecDeque;
use std::task::{Context, Poll};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::FuturesUnordered};

use super::nodes::IdentityKey;
use super::{PendingReply, ReplyBody};
use crate::wire;

const MAX_ACTIVE_IO: usize = 32;
const MAX_PENDING_IO: usize = super::QUEUE_SIZE as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OrderingKeys([Option<IdentityKey>; 2]);

impl OrderingKeys {
    pub const NONE: Self = Self([None, None]);

    pub const fn one(identity: IdentityKey) -> Self {
        Self([Some(identity), None])
    }

    pub fn pair(first: IdentityKey, second: IdentityKey) -> Self {
        if first == second {
            Self::one(first)
        } else {
            Self([Some(first), Some(second)])
        }
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        self.0.into_iter().flatten().any(|identity| {
            other
                .0
                .into_iter()
                .flatten()
                .any(|running| running == identity)
        })
    }
}

pub(super) struct PreparedIo {
    pub keys: OrderingKeys,
    pub work: LocalBoxFuture<'static, Result<ReplyBody, i32>>,
}

pub(super) struct CompletedIo {
    keys: OrderingKeys,
    pub reply: PendingReply,
    pub result: Result<ReplyBody, i32>,
}

#[derive(Default)]
pub(super) struct IoScheduler {
    pending: VecDeque<(PreparedIo, PendingReply)>,
    active: FuturesUnordered<LocalBoxFuture<'static, CompletedIo>>,
    running: Vec<(OrderingKeys, u64)>,
}

impl IoScheduler {
    pub fn discard_pending(&mut self) {
        self.pending.clear();
    }

    pub fn has_work_from_reset_count(&self, reset_count: u64) -> bool {
        self.running.iter().any(|&(_, count)| count == reset_count)
            || self
                .pending
                .iter()
                .any(|(_, reply)| reply.reset_count == reset_count)
    }

    pub fn enqueue(&mut self, operation: PreparedIo, reply: PendingReply) -> Result<(), i32> {
        if self.pending.len() + self.active.len() >= MAX_PENDING_IO {
            return Err(wire::EBUSY);
        }
        self.pending.push_back((operation, reply));
        Ok(())
    }

    pub fn poll_complete(&mut self, context: &mut Context<'_>) -> Option<CompletedIo> {
        while self.active.len() < MAX_ACTIVE_IO {
            // Check earlier pending operations too so a single-node op cannot overtake a pair op
            // waiting on its other node.
            let Some(index) =
                self.pending
                    .iter()
                    .enumerate()
                    .position(|(index, (operation, _))| {
                        !self
                            .running
                            .iter()
                            .any(|&(running, _)| operation.keys.conflicts_with(&running))
                            && !self
                                .pending
                                .iter()
                                .take(index)
                                .any(|(earlier, _)| operation.keys.conflicts_with(&earlier.keys))
                    })
            else {
                break;
            };
            let Some((operation, reply)) = self.pending.remove(index) else {
                break;
            };
            self.running.push((operation.keys, reply.reset_count));
            self.active.push(
                async move {
                    CompletedIo {
                        keys: operation.keys,
                        reply,
                        result: operation.work.await,
                    }
                }
                .boxed_local(),
            );
        }
        let Poll::Ready(Some(completed)) = self.active.poll_next_unpin(context) else {
            return None;
        };
        let finished = (completed.keys, completed.reply.reset_count);
        if let Some(index) = self.running.iter().position(|&entry| entry == finished) {
            self.running.swap_remove(index);
        }
        Some(completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{channel::oneshot, task::noop_waker};

    fn reply(unique: u64) -> PendingReply {
        PendingReply {
            queue: 1,
            head: 0,
            output: Vec::new(),
            unique,
            reset_count: 1,
        }
    }

    #[test]
    fn stalled_io_preserves_file_order_across_reset_without_blocking_other_files() {
        let (release, stalled) = oneshot::channel();
        let mut io = IoScheduler::default();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 1)),
                work: async move { stalled.await.map(ReplyBody::Bytes).map_err(|_| wire::EIO) }
                    .boxed_local(),
            },
            reply(1),
        )
        .unwrap();
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(io.poll_complete(&mut context).is_none());
        io.discard_pending();
        let mut after_reset = reply(2);
        after_reset.reset_count = 2;
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 1)),
                work: async { Ok(ReplyBody::Bytes(vec![2])) }.boxed_local(),
            },
            after_reset,
        )
        .unwrap();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 2)),
                work: async { Ok(ReplyBody::Bytes(vec![3])) }.boxed_local(),
            },
            reply(3),
        )
        .unwrap();
        let completed = io.poll_complete(&mut context).unwrap();
        assert_eq!(completed.reply.unique, 3);
        assert!(io.poll_complete(&mut context).is_none());
        release.send(vec![1]).unwrap();
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 1);
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 2);
    }

    #[test]
    fn metadata_bypasses_stalled_io_but_still_blocks_reinitialization() {
        let (release, stalled) = oneshot::channel();
        let mut io = IoScheduler::default();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 1)),
                work: async move { stalled.await.map(ReplyBody::Bytes).map_err(|_| wire::EIO) }
                    .boxed_local(),
            },
            reply(1),
        )
        .unwrap();
        let (finish_metadata, metadata) = oneshot::channel();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::NONE,
                work: async move { metadata.await.map(ReplyBody::Bytes).map_err(|_| wire::EIO) }
                    .boxed_local(),
            },
            reply(2),
        )
        .unwrap();
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(io.poll_complete(&mut context).is_none());
        finish_metadata.send(Vec::new()).unwrap();
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 2);
        assert!(io.has_work_from_reset_count(1));
        release.send(Vec::new()).unwrap();
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 1);
        assert!(!io.has_work_from_reset_count(1));
    }

    #[test]
    fn pair_ordering_serializes_both_nodes_in_fifo_order() {
        let (release_second, stalled_second) = oneshot::channel();
        let (release_pair, stalled_pair) = oneshot::channel();
        let mut io = IoScheduler::default();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 2)),
                work: async move {
                    stalled_second
                        .await
                        .map(ReplyBody::Bytes)
                        .map_err(|_| wire::EIO)
                }
                .boxed_local(),
            },
            reply(1),
        )
        .unwrap();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::pair((0, 0, 1), (0, 0, 2)),
                work: async move {
                    stalled_pair
                        .await
                        .map(ReplyBody::Bytes)
                        .map_err(|_| wire::EIO)
                }
                .boxed_local(),
            },
            reply(2),
        )
        .unwrap();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 1)),
                work: async { Ok(ReplyBody::Bytes(vec![3])) }.boxed_local(),
            },
            reply(3),
        )
        .unwrap();
        io.enqueue(
            PreparedIo {
                keys: OrderingKeys::one((0, 0, 3)),
                work: async { Ok(ReplyBody::Bytes(vec![4])) }.boxed_local(),
            },
            reply(4),
        )
        .unwrap();
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 4);
        assert!(io.poll_complete(&mut context).is_none());
        release_second.send(vec![1]).unwrap();
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 1);
        assert!(io.poll_complete(&mut context).is_none());
        release_pair.send(vec![2]).unwrap();
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 2);
        assert_eq!(io.poll_complete(&mut context).unwrap().reply.unique, 3);
    }

    #[test]
    fn pair_ordering_deduplicates_matching_identities() {
        assert_eq!(
            OrderingKeys::pair((0, 0, 5), (0, 0, 5)),
            OrderingKeys::one((0, 0, 5))
        );
    }

    #[test]
    fn io_admission_and_execution_are_bounded_and_drop_cancels_reads() {
        let mut releases = Vec::new();
        let mut io = IoScheduler::default();
        for node in 0..MAX_PENDING_IO {
            let (release, stalled) = oneshot::channel();
            releases.push(release);
            io.enqueue(
                PreparedIo {
                    keys: OrderingKeys::one((0, 0, node as u64)),
                    work: async move { stalled.await.map(ReplyBody::Bytes).map_err(|_| wire::EIO) }
                        .boxed_local(),
                },
                reply(node as u64),
            )
            .unwrap();
        }
        assert_eq!(
            io.enqueue(
                PreparedIo {
                    keys: OrderingKeys::one((0, 0, u64::MAX)),
                    work: async { Ok(ReplyBody::Bytes(Vec::new())) }.boxed_local(),
                },
                reply(u64::MAX)
            ),
            Err(wire::EBUSY)
        );
        let waker = noop_waker();
        assert!(io.poll_complete(&mut Context::from_waker(&waker)).is_none());
        assert_eq!(io.active.len(), MAX_ACTIVE_IO);
        assert_eq!(io.pending.len(), MAX_PENDING_IO - MAX_ACTIVE_IO);
        io.discard_pending();
        assert_eq!(io.active.len(), MAX_ACTIVE_IO);
        assert!(io.pending.is_empty());
        assert!(
            releases[..MAX_ACTIVE_IO]
                .iter()
                .all(|release| !release.is_canceled())
        );
        assert!(
            releases[MAX_ACTIVE_IO..]
                .iter()
                .all(oneshot::Sender::is_canceled)
        );
        assert!(io.has_work_from_reset_count(1));
        assert!(!io.has_work_from_reset_count(2));
        drop(io);
        assert!(releases.iter().all(oneshot::Sender::is_canceled));
    }
}
