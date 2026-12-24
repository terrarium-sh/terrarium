//! The host side of one guest socket's stream, held directly on its yamux stream to the broker.

use super::host::{Denial, DenialDiagnostics};
use crate::component::vsock::streams::{STREAM_BUFFER_BYTES, StreamError, admitted_bytes};
use crate::memory::{append_runs, write_runs};
use futures_util::{AsyncWrite, StreamExt as _};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use terra_network::{Error, TcpFlow, UdpFlow};
use terra_platform::guest_runs::total_len;
use terra_protocol::application::{
    Frame as _, FrameError, HostFrame, UDP_FRAME_OVERHEAD_BYTES, frame_len,
};
use terra_protocol::decode_frame;
use terra_protocol::network::{MAX_NETWORK_CHUNK_BYTES, TcpEvent};
use tokio::sync::Notify;

const _: () = assert!(terra_protocol::vsock::FLOW_UPSTREAM_BYTES as usize <= STREAM_BUFFER_BYTES);

pub(crate) struct BrokerStream {
    /// `None` once the stream failed or was dropped.
    flow: Mutex<Option<Flow>>,
    changes: Arc<Changes>,
}

/// Wakes every pending wait. yamux keeps one waker per direction and several waits poll the
/// stream, so every poll shares this one, or a wait would lose its wakeup to another.
struct Changes(Notify);

impl Wake for Changes {
    fn wake(self: Arc<Self>) {
        self.0.notify_waiters();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Upload {
    Open,
    /// The guest finished; queued bytes and the end are still to be sent.
    Finishing,
    Ended,
    /// The broker confirmed that it sent every byte.
    Delivered,
}

/// How the stream marks the bytes and the end of each direction.
enum Framing {
    /// As [`TcpEvent`] describes, with every end marked, so any other end is a break.
    Tcp(TcpEvents),
    /// The guest's own frames. The broker ends the stream after ours closed, which it does once it
    /// sent every datagram; a broker that fails after the close looks the same.
    Udp(DenialScanner, DenialDiagnostics),
}

struct Flow {
    stream: yamux::Stream,
    framing: Framing,
    outgoing: Vec<u8>,
    /// Guest bytes in `outgoing`. Chunk lengths there count as such until sent, so that `taken`
    /// never runs ahead.
    unsent: usize,
    /// Guest bytes sent since the last wait for them.
    taken: usize,
    upload: Upload,
    /// The broker's last packet, while `unread` names the parts of it that the guest still gets.
    packet: Option<yamux::Packet>,
    unread: VecDeque<Range<usize>>,
    is_reading: bool,
    has_download_ended: bool,
}

impl Flow {
    /// Sends, closes and receives as far as the stream allows without waiting; `Err` once the
    /// stream failed.
    fn advance(&mut self, context: &mut Context<'_>) -> Result<(), ()> {
        while !self.outgoing.is_empty() {
            let sending = Pin::new(&mut self.stream).poll_write(context, &self.outgoing);
            let Poll::Ready(sent) = sending else {
                break;
            };
            let sent = sent.map_err(drop)?;
            self.outgoing = self.outgoing.split_off(sent);
            let left = self.unsent.min(self.outgoing.len());
            self.taken += self.unsent - left;
            self.unsent = left;
            context.waker().wake_by_ref();
        }
        if self.upload == Upload::Finishing && self.outgoing.is_empty() {
            match self.framing {
                Framing::Tcp(_) => self.upload = Upload::Ended,
                Framing::Udp(..) => {
                    // A broker that ended early reset the stream, which closing would not report.
                    if self.stream.is_closed() {
                        return Err(());
                    }
                    if let Poll::Ready(closed) = Pin::new(&mut self.stream).poll_close(context) {
                        closed.map_err(drop)?;
                        self.upload = Upload::Ended;
                    }
                }
            }
        }
        let ends = self.ends();
        while self.unread.is_empty() && self.ends() != (Upload::Delivered, true) {
            self.packet = None;
            let Poll::Ready(received) = self.stream.poll_next_unpin(context) else {
                break;
            };
            match received {
                Some(packet) => self.receive(packet.map_err(drop)?)?,
                None => self.end()?,
            }
        }
        if self.ends() != ends {
            context.waker().wake_by_ref();
        }
        Ok(())
    }

    /// How far each direction has ended.
    fn ends(&self) -> (Upload, bool) {
        (self.upload, self.has_download_ended)
    }

    fn receive(&mut self, packet: yamux::Packet) -> Result<(), ()> {
        let bytes = packet.as_ref();
        match &mut self.framing {
            Framing::Udp(scanner, denials) => {
                let report = |peer: SocketAddr| denials.report(&peer.to_string(), Denial::Access);
                scanner.scan(bytes, report).map_err(drop)?;
                if !bytes.is_empty() {
                    self.unread.push_back(0..bytes.len());
                }
            }
            Framing::Tcp(events) => {
                let mut offset = 0;
                while offset < bytes.len() {
                    if events.data_left != 0 {
                        let count = events.data_left.min(bytes.len() - offset);
                        events.data_left -= count;
                        self.unread.push_back(offset..offset + count);
                        offset += count;
                        continue;
                    }
                    events.head.push(bytes[offset]);
                    offset += 1;
                    let Some(event) = decode_frame(&events.head).map_err(drop)? else {
                        continue;
                    };
                    events.head.clear();
                    match event {
                        TcpEvent::Data(length @ 1..=MAX_NETWORK_CHUNK_BYTES)
                            if !self.has_download_ended =>
                        {
                            events.data_left = length;
                        }
                        TcpEvent::Eof if !self.has_download_ended => self.has_download_ended = true,
                        TcpEvent::WriteShutdown(Ok(())) if self.upload == Upload::Ended => {
                            self.upload = Upload::Delivered;
                        }
                        TcpEvent::Data(_)
                        | TcpEvent::Eof
                        | TcpEvent::WriteShutdown(_)
                        | TcpEvent::Failed(_) => return Err(()),
                    }
                }
            }
        }
        if self.is_reading {
            self.packet = Some(packet);
        } else {
            self.unread.clear();
        }
        Ok(())
    }

    /// Takes the broker's end of the stream; `Err` when it came too early.
    fn end(&mut self) -> Result<(), ()> {
        match self.framing {
            Framing::Udp(..) if self.upload == Upload::Ended => {
                self.upload = Upload::Delivered;
                self.has_download_ended = true;
                Ok(())
            }
            Framing::Udp(..) | Framing::Tcp(_) => Err(()),
        }
    }
}

impl BrokerStream {
    pub(crate) fn tcp(flow: TcpFlow) -> Self {
        Self::new(flow.into_inner(), Framing::Tcp(TcpEvents::default()))
    }

    pub(crate) fn udp(flow: UdpFlow, denials: DenialDiagnostics) -> Self {
        let framing = Framing::Udp(DenialScanner::default(), denials);
        Self::new(flow.into_inner(), framing)
    }

    fn new(stream: yamux::Stream, framing: Framing) -> Self {
        Self {
            flow: Mutex::new(Some(Flow {
                stream,
                framing,
                outgoing: Vec::new(),
                unsent: 0,
                taken: 0,
                upload: Upload::Open,
                packet: None,
                unread: VecDeque::new(),
                is_reading: true,
                has_download_ended: false,
            })),
            changes: Arc::new(Changes(Notify::new())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Flow>> {
        self.flow.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `act` on the live flow; its `Err` fails the stream.
    fn drive<T>(
        &self,
        act: impl FnOnce(&mut Flow, &mut Context<'_>) -> Result<T, ()>,
    ) -> Result<T, StreamError> {
        let waker = Waker::from(Arc::clone(&self.changes));
        let mut flow = self.lock();
        let live = flow.as_mut().ok_or(StreamError::Stale)?;
        let outcome = act(live, &mut Context::from_waker(&waker));
        outcome.map_err(|()| {
            *flow = None;
            self.changes.0.notify_waiters();
            StreamError::Stale
        })
    }

    async fn wait<T>(
        &self,
        mut check: impl FnMut(&mut Flow, &mut Context<'_>) -> Result<Option<T>, ()>,
    ) -> Result<T, StreamError> {
        loop {
            // Created before the check, so that no change after the check is missed.
            let changed = self.changes.0.notified();
            if let Some(value) = self.drive(&mut check)? {
                return Ok(value);
            }
            changed.await;
        }
    }

    /// Queues all of the guest bytes for the broker; refused when they would not fit.
    pub(crate) fn write_from_guest(&self, sources: &[&[AtomicU8]]) -> Result<(), StreamError> {
        self.drive(|flow, context| {
            if flow.upload != Upload::Open {
                return Ok(Err(StreamError::Closed));
            }
            let offered = total_len(sources);
            if admitted_bytes(flow.unsent, offered) < offered {
                return Ok(Err(StreamError::Full));
            }
            // An empty chunk would end a TCP upload.
            if offered == 0 {
                return Ok(Ok(()));
            }
            if let Framing::Tcp(_) = flow.framing {
                let length = u32::try_from(offered).map_err(drop)?;
                flow.outgoing.extend(length.to_le_bytes());
            }
            append_runs(sources, &mut flow.outgoing);
            flow.unsent += offered;
            flow.advance(context)?;
            Ok(Ok(()))
        })?
    }

    /// Copies received bytes into the guest and returns how many; 0 when none are waiting.
    pub(crate) fn read_into_guest(&self, targets: &[&[AtomicU8]]) -> Result<usize, StreamError> {
        let mut is_alive = true;
        let count = self.drive(|flow, context| {
            flow.advance(context)?;
            let mut count = 0;
            while let (Some(packet), Some(part)) = (&flow.packet, flow.unread.front_mut()) {
                let copied = write_runs(targets, count, &packet.as_ref()[part.clone()]);
                count += copied;
                part.start += copied;
                if part.start < part.end {
                    break;
                }
                flow.unread.pop_front();
                // The bytes copied so far still count when the stream breaks behind them.
                is_alive = flow.advance(context).is_ok();
            }
            Ok(count)
        })?;
        if !is_alive {
            self.disconnect();
        }
        Ok(count)
    }

    /// Discards received bytes from now on; they are still read, so that the broker can finish.
    pub(crate) fn close_read(&self) {
        let _ = self.drive(|flow, context| {
            flow.is_reading = false;
            flow.unread.clear();
            context.waker().wake_by_ref();
            flow.advance(context)
        });
    }

    /// Resolves with how many bytes were sent since the last call, once any were.
    pub(crate) async fn wait_written(&self) -> Result<u64, StreamError> {
        self.wait(|flow, context| {
            flow.advance(context)?;
            let taken = std::mem::take(&mut flow.taken);
            Ok((taken != 0).then_some(taken as u64))
        })
        .await
    }

    pub(crate) async fn finish_write(&self) -> Result<(), StreamError> {
        self.wait(|flow, context| {
            if flow.upload == Upload::Open {
                flow.upload = Upload::Finishing;
                if let Framing::Tcp(_) = flow.framing {
                    flow.outgoing.extend(0_u32.to_le_bytes());
                }
            }
            flow.advance(context)?;
            Ok((flow.upload == Upload::Delivered).then_some(()))
        })
        .await
    }

    /// Resolves with true once bytes wait for the guest, or with false once none will follow.
    pub(crate) async fn wait_readable(&self) -> Result<bool, StreamError> {
        let has_bytes = self
            .wait(|flow, context| {
                flow.advance(context)?;
                let has_ended = !flow.is_reading || flow.has_download_ended;
                let has_bytes = !flow.unread.is_empty();
                Ok((has_bytes || has_ended).then_some(has_bytes))
            })
            .await?;
        // The rest of a burst may arrive meanwhile, and then shares one guest interrupt.
        tokio::task::yield_now().await;
        Ok(has_bytes)
    }

    /// Ends the yamux stream and every pending wait.
    pub(crate) fn disconnect(&self) {
        *self.lock() = None;
        self.changes.0.notify_waiters();
    }
}

/// Where the broker's TCP events and the data behind them stand between packets.
#[derive(Default)]
struct TcpEvents {
    /// The start of an event that a packet cut off.
    head: Vec<u8>,
    /// Bytes still to come of the data that the last event announced.
    data_left: usize,
}

/// Finds the broker's denial reports in its frame stream without buffering datagrams.
#[derive(Default)]
struct DenialScanner {
    /// The start of the current frame: a whole report, or all but the bytes of a datagram run.
    head: Vec<u8>,
    /// Bytes left of the current datagram run.
    skipped: usize,
}

impl DenialScanner {
    fn scan(
        &mut self,
        mut bytes: &[u8],
        mut report: impl FnMut(SocketAddr),
    ) -> Result<(), FrameError> {
        while !bytes.is_empty() {
            let skipped = self.skipped.min(bytes.len());
            self.skipped -= skipped;
            let missing = UDP_FRAME_OVERHEAD_BYTES - self.head.len();
            let (start, rest) = bytes[skipped..].split_at(missing.min(bytes.len() - skipped));
            self.head.extend_from_slice(start);
            bytes = rest;
            if self.head.len() < UDP_FRAME_OVERHEAD_BYTES {
                continue;
            }
            let header = self.head.first_chunk().ok_or(FrameError)?;
            self.skipped = frame_len(*header)?
                .checked_sub(UDP_FRAME_OVERHEAD_BYTES)
                .ok_or(FrameError)?;
            if let Some((HostFrame::UdpError { peer, error }, _)) = HostFrame::decode(&self.head)?
                && error == Error::AccessDenied
            {
                report(peer);
            }
            self.head.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terra_protocol::application::UdpRun;

    /// A report is found wherever the broker's packets split it, between datagrams of any size.
    #[test]
    fn a_denial_report_split_anywhere_is_reported_once() {
        let peer: SocketAddr = "[2001:db8::1]:53".parse().unwrap();
        let datagram = |length| {
            HostFrame::UdpDatagram(UdpRun {
                peer,
                segment: 0,
                bytes: vec![7; length],
            })
        };
        let frames = [
            datagram(1000),
            datagram(0),
            HostFrame::UdpError {
                peer,
                error: Error::AccessDenied,
            },
            HostFrame::UdpError {
                peer,
                error: Error::Io,
            },
            datagram(1),
        ];
        let bytes: Vec<u8> = frames
            .iter()
            .flat_map(|frame| frame.encode().unwrap())
            .collect();
        for split in 0..=bytes.len() {
            let mut scanner = DenialScanner::default();
            let mut reported = Vec::new();
            for packet in [&bytes[..split], &bytes[split..]] {
                scanner.scan(packet, |peer| reported.push(peer)).unwrap();
            }
            assert_eq!(reported, [peer], "split at {split}");
        }
        let mut scanner = DenialScanner::default();
        let mut reported = 0;
        for byte in &bytes {
            let byte = std::slice::from_ref(byte);
            scanner.scan(byte, |_| reported += 1).unwrap();
        }
        assert_eq!(reported, 1);
        assert_eq!(
            DenialScanner::default().scan(&[0xff; UDP_FRAME_OVERHEAD_BYTES], |_| {}),
            Err(FrameError)
        );
    }
}
