//! UDP sockets and the stream that carries one guest socket's datagram frames.

use super::peer::{to_guest_peer, to_host_peer, validate_peer};
use super::tcp::bound_socket_buffers;
use crate::{Error, SocketSource, map_io_error};
use lru::LruCache;
use quinn_udp::{RecvMeta, Transmit, UdpSocketState};
use socket2::SockRef;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use terra_policy::BoxPolicy;
use terra_protocol::application::{
    GuestFrame, HostFrame, MAX_NETWORK_DATAGRAM_BYTES, StreamDecoder, UDP_FRAME_OVERHEAD_BYTES,
    UdpRun, encode_udp_datagram_header, max_guest_run_bytes,
};
use terra_protocol::network::MAX_NETWORK_CHUNK_BYTES;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest, ReadHalf, WriteHalf,
};
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub(super) const UDP_PEER_TTL: Duration =
    Duration::from_secs(terra_protocol::network::UDP_PEER_TTL_SECS);

/// How long an error report waits for a guest that reads no replies. A guest that closed looks the
/// same, and its published port cannot reopen before the wait ends.
const ERROR_REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// One receive buffer holds the largest run the kernel coalesces (GRO) into a single read.
const RECEIVE_BUFFER_BYTES: usize = MAX_NETWORK_CHUNK_BYTES;

/// A UDP socket with kernel segmentation offload (GSO/GRO on Linux, USO/URO on Windows) when available.
pub(super) struct OffloadSocket {
    pub(super) socket: UdpSocket,
    offload: UdpSocketState,
}

impl OffloadSocket {
    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    async fn writable(&self) -> io::Result<()> {
        self.socket.writable().await
    }

    async fn readable(&self) -> io::Result<()> {
        self.socket.readable().await
    }

    fn try_send(
        &self,
        destination: SocketAddr,
        contents: &[u8],
        segment_size: Option<usize>,
    ) -> io::Result<()> {
        self.socket.try_io(Interest::WRITABLE, || {
            self.offload.try_send(
                (&self.socket).into(),
                &Transmit {
                    destination,
                    ecn: None,
                    contents,
                    segment_size,
                    src_ip: None,
                },
            )
        })
    }

    fn try_receive(&self, buffer: &mut [u8]) -> io::Result<RecvMeta> {
        self.socket.try_io(Interest::READABLE, || {
            let mut meta = [RecvMeta::default()];
            match self.offload.recv(
                (&self.socket).into(),
                &mut [IoSliceMut::new(buffer)],
                &mut meta,
            )? {
                0 => Err(io::ErrorKind::WouldBlock.into()),
                _ => Ok(meta[0]),
            }
        })
    }
}

/// What one read took from a socket: `length` bytes in `stride`-byte datagrams from `peer`.
struct ReceivedRun {
    peer: SocketAddr,
    stride: usize,
    length: usize,
}

pub(super) struct UdpResource {
    pub(super) ipv4: Option<Arc<OffloadSocket>>,
    pub(super) ipv6: Option<Arc<OffloadSocket>>,
    pub(super) peers: Mutex<UdpPeers>,
    pub(super) is_published: bool,
}

pub(super) struct UdpPeers {
    capacity: usize,
    /// Recency order is refresh order, so the least recent entry expires first.
    pub(super) remembered: LruCache<SocketAddr, Instant>,
    /// Policy grants as [`BoxPolicy::authorized_until`] reported them.
    authorized: LruCache<SocketAddr, u64>,
}

impl UdpPeers {
    /// The tables grow on demand: most sockets talk to one peer.
    pub(super) fn new(capacity: usize) -> Mutex<Self> {
        Mutex::new(Self {
            capacity,
            remembered: LruCache::unbounded(),
            authorized: LruCache::unbounded(),
        })
    }

    fn forget_expired(&mut self, now: Instant) {
        while self
            .remembered
            .peek_lru()
            .is_some_and(|(_, expires)| *expires <= now)
        {
            self.remembered.pop_lru();
        }
    }
}

impl UdpResource {
    fn lock_peers(&self) -> MutexGuard<'_, UdpPeers> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn authorize_send(&self, policy: &BoxPolicy, peer: SocketAddr) -> bool {
        if self.is_published {
            self.knows_peer(peer)
        } else {
            self.authorize(policy, peer)
        }
    }

    /// Consults `policy` only once the cached grant for `peer` lapses.
    fn authorize(&self, policy: &BoxPolicy, peer: SocketAddr) -> bool {
        let now = policy.now();
        if self
            .lock_peers()
            .authorized
            .get(&peer)
            .is_some_and(|until| *until > now)
        {
            return true;
        }
        let granted_until = policy.authorized_until(peer);
        let peers = &mut *self.lock_peers();
        if let Some(until) = granted_until {
            put_bounded(&mut peers.authorized, peers.capacity, peer, until);
        } else {
            peers.authorized.pop(&peer);
        }
        granted_until.is_some()
    }

    pub(super) fn remember_peer(&self, peer: SocketAddr) {
        let now = Instant::now();
        let peers = &mut *self.lock_peers();
        peers.forget_expired(now);
        put_bounded(
            &mut peers.remembered,
            peers.capacity,
            peer,
            now + UDP_PEER_TTL,
        );
    }

    pub(super) fn knows_peer(&self, peer: SocketAddr) -> bool {
        let mut peers = self.lock_peers();
        peers.forget_expired(Instant::now());
        peers.remembered.contains(&peer)
    }
}

fn put_bounded<V>(
    cache: &mut LruCache<SocketAddr, V>,
    capacity: usize,
    peer: SocketAddr,
    value: V,
) {
    if cache.len() >= capacity && !cache.contains(&peer) {
        cache.pop_lru();
    }
    cache.put(peer, value);
}

/// Undoes the don't-fragment flag `UdpSocketState::new` sets for QUIC path-MTU probing: guest
/// datagrams up to `MAX_NETWORK_DATAGRAM_BYTES` must still leave over links with a smaller MTU.
fn allow_fragmentation(socket: &socket2::Socket, is_ipv6: bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if is_ipv6 {
        set_socket_option(
            socket,
            libc::IPPROTO_IPV6,
            libc::IPV6_MTU_DISCOVER,
            libc::IPV6_PMTUDISC_WANT,
        )?;
        set_socket_option(socket, libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, 0)?;
    } else {
        set_socket_option(
            socket,
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_WANT,
        )?;
    }
    #[cfg(target_vendor = "apple")]
    if is_ipv6 {
        set_socket_option(socket, libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, 0)?;
    } else {
        set_socket_option(socket, libc::IPPROTO_IP, libc::IP_DONTFRAG, 0)?;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Networking::WinSock::{
            IP_DONTFRAGMENT, IPPROTO_IP, IPPROTO_IPV6, IPV6_DONTFRAG,
        };
        if is_ipv6 {
            set_socket_option(socket, IPPROTO_IPV6, IPV6_DONTFRAG, 0)?;
        } else {
            set_socket_option(socket, IPPROTO_IP, IP_DONTFRAGMENT, 0)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[allow(unsafe_code)]
pub(super) fn set_socket_option(
    socket: &socket2::Socket,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let length = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
        .map_err(|_| io::Error::other("socket option size exceeds socklen_t"))?;
    // SAFETY: setsockopt only reads `value` for `length` bytes during the call on a live descriptor.
    let status = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            (&raw const value).cast(),
            length,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(super) fn set_socket_option(
    socket: &socket2::Socket,
    level: i32,
    name: i32,
    value: i32,
) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket as _;
    use windows_sys::Win32::Networking::WinSock::{SOCKET_ERROR, WSAGetLastError, setsockopt};
    let raw_socket = usize::try_from(socket.as_raw_socket())
        .map_err(|_| io::Error::other("socket handle exceeds setsockopt limit"))?;
    let length = i32::try_from(std::mem::size_of::<i32>())
        .map_err(|_| io::Error::other("socket option size exceeds setsockopt limit"))?;
    // SAFETY: setsockopt only reads `value` for `length` bytes during the call on a live socket.
    let status = unsafe { setsockopt(raw_socket, level, name, (&raw const value).cast(), length) };
    if status == SOCKET_ERROR {
        // SAFETY: WSAGetLastError reads the calling thread's last Winsock error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

/// Binds one published or outbound UDP socket natively.
pub(crate) fn bind_udp_socket(local: SocketAddr) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(local),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    if local.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.bind(&local.into())?;
    Ok(socket)
}

/// Prepares a bound UDP socket, wherever it was bound, for offloaded sends and receives.
pub(super) fn adopt_udp(socket: socket2::Socket) -> io::Result<Arc<OffloadSocket>> {
    bound_socket_buffers(&SockRef::from(&socket))?;
    socket.set_nonblocking(true)?;
    let offload = UdpSocketState::new((&socket).into())?;
    let is_ipv6 = socket
        .local_addr()?
        .as_socket()
        .is_some_and(|address| address.is_ipv6());
    allow_fragmentation(&socket, is_ipv6)?;
    Ok(Arc::new(OffloadSocket {
        socket: UdpSocket::from_std(socket.into())?,
        offload,
    }))
}

/// Sends `bytes` as `stride`-byte datagrams from `*sent` on, in the largest offloaded writes the
/// socket allows. After a failed offloaded write the socket stops offloading, and the write is retried unoffloaded.
fn send_pending(
    socket: &OffloadSocket,
    peer: SocketAddr,
    bytes: &[u8],
    stride: usize,
    sent: &mut usize,
) -> io::Result<()> {
    loop {
        let max_segments = socket.offload.max_gso_segments().max(1);
        let end = bytes.len().min(*sent + stride * max_segments);
        let write = &bytes[*sent..end];
        let segment_size = (write.len() > stride).then_some(stride);
        match socket.try_send(peer, write, segment_size) {
            Ok(()) => *sent = end,
            Err(error)
                if error.kind() != io::ErrorKind::WouldBlock
                    && socket.offload.max_gso_segments() < max_segments =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
        if *sent == bytes.len() {
            return Ok(());
        }
    }
}

pub(super) async fn send_run(
    udp: &UdpResource,
    policy: &BoxPolicy,
    run: UdpRun<&[u8]>,
) -> Result<(), Error> {
    let UdpRun { segment, bytes, .. } = run;
    let peer = if udp.is_published {
        run.peer
    } else {
        to_host_peer(run.peer)
    };
    validate_peer(peer)?;
    let socket = if peer.is_ipv4() { &udp.ipv4 } else { &udp.ipv6 }
        .as_deref()
        .ok_or(Error::Io)?;
    let stride = if segment == 0 {
        bytes.len()
    } else {
        usize::from(segment)
    };
    let mut sent = 0;
    loop {
        if !udp.authorize_send(policy, peer) {
            return Err(Error::AccessDenied);
        }
        socket.writable().await.map_err(map_io_error)?;
        if !udp.authorize_send(policy, peer) {
            return Err(Error::AccessDenied);
        }
        match send_pending(socket, peer, bytes, stride, &mut sent) {
            Ok(()) => {
                if !udp.is_published {
                    udp.remember_peer(peer);
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(map_io_error(error)),
        }
    }
}

/// Publication sockets learn loopback senders; other sockets accept only recent authorized peers.
fn accept_datagram_from(udp: &UdpResource, policy: &BoxPolicy, peer: SocketAddr) -> bool {
    if udp.is_published {
        if !peer.ip().is_loopback() {
            return false;
        }
        udp.remember_peer(peer);
        true
    } else {
        udp.knows_peer(peer) && udp.authorize(policy, peer)
    }
}

/// Reads one run of equal-size datagrams into `buffer`; `None` drops it for its size or its peer.
fn try_receive_run(
    socket: &OffloadSocket,
    udp: &UdpResource,
    policy: &BoxPolicy,
    buffer: &mut [u8],
) -> io::Result<Option<ReceivedRun>> {
    let meta = socket.try_receive(buffer)?;
    let peer = SocketAddr::new(meta.addr.ip().to_canonical(), meta.addr.port());
    let is_accepted =
        meta.stride <= MAX_NETWORK_DATAGRAM_BYTES && accept_datagram_from(udp, policy, peer);
    Ok(is_accepted.then_some(ReceivedRun {
        peer,
        stride: meta.stride,
        length: meta.len,
    }))
}

/// Wait for one run on either family; ICMP-reported peer errors are not socket failures.
async fn receive_run(
    udp: &UdpResource,
    policy: &BoxPolicy,
    buffer: &mut [u8],
) -> io::Result<Option<ReceivedRun>> {
    async fn readable(socket: Option<&OffloadSocket>) -> io::Result<&OffloadSocket> {
        let Some(socket) = socket else {
            return std::future::pending().await;
        };
        socket.readable().await?;
        Ok(socket)
    }
    loop {
        let socket = tokio::select! {
            socket = readable(udp.ipv4.as_deref()) => socket,
            socket = readable(udp.ipv6.as_deref()) => socket,
        };
        let received = socket.and_then(|socket| try_receive_run(socket, udp, policy, buffer));
        match received {
            Ok(run) => return Ok(run),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if is_about_one_datagram(&error) => tokio::task::yield_now().await,
            Err(error) => return Err(error),
        }
    }
}

fn is_about_one_datagram(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

pub(super) fn open(sockets: &SocketSource) -> Result<UdpResource, Error> {
    let open_family = |domain| sockets.bind_udp(domain).and_then(adopt_udp).ok();
    let ipv4 = open_family(socket2::Domain::IPV4);
    let ipv6 = open_family(socket2::Domain::IPV6);
    if ipv4.is_none() && ipv6.is_none() {
        return Err(Error::Io);
    }
    Ok(UdpResource {
        ipv4,
        ipv6,
        peers: UdpPeers::new(crate::MAX_UDP_OUTBOUND_PEERS),
        is_published: false,
    })
}

pub(super) fn open_published(socket: Arc<OffloadSocket>) -> Result<UdpResource, Error> {
    let is_ipv4 = socket.local_addr().map_err(map_io_error)?.is_ipv4();
    Ok(UdpResource {
        ipv4: is_ipv4.then(|| socket.clone()),
        ipv6: (!is_ipv4).then_some(socket),
        peers: UdpPeers::new(terra_protocol::network::MAX_UDP_PUBLICATION_PEERS),
        is_published: true,
    })
}

type Replies<S> = tokio::sync::Mutex<WriteHalf<S>>;

/// Carries datagrams both ways until the guest closes its socket; a failed send is answered with
/// its error. Ending before the guest closed resets the flow.
pub(super) async fn serve<S: AsyncRead + AsyncWrite>(
    stream: S,
    udp: &UdpResource,
    policy: &BoxPolicy,
) {
    let (frames, replies) = tokio::io::split(stream);
    let replies = Replies::new(replies);
    let _ended = tokio::select! {
        sent = send_datagrams(frames, &replies, udp, policy) => sent,
        received = receive_datagrams(&replies, udp, policy) => received,
    };
}

/// Sends the guest's datagrams in order until its stream ends after a whole frame.
async fn send_datagrams<S: AsyncRead + AsyncWrite>(
    mut stream: ReadHalf<S>,
    replies: &Replies<S>,
    udp: &UdpResource,
    policy: &BoxPolicy,
) -> io::Result<()> {
    let mut frames = StreamDecoder::default();
    loop {
        while let Some(frame) = frames.next_frame().map_err(io::Error::other)? {
            let GuestFrame::UdpSend(run) = frame else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            if let Err(error) = send_run(udp, policy, run).await {
                let peer = run.peer;
                let report = HostFrame::UdpError { peer, error };
                let report = report.encode().map_err(io::Error::other)?;
                tokio::time::timeout(ERROR_REPORT_TIMEOUT, async {
                    replies.lock().await.write_all(&report).await
                })
                .await??;
            }
        }
        match stream.read(frames.read_buffer()).await? {
            0 => return Ok(()),
            count => frames.commit(count),
        }
    }
}

/// Hands every datagram run to the guest as soon as a socket has it.
pub(super) async fn receive_datagrams<S: AsyncWrite>(
    replies: &Replies<S>,
    udp: &UdpResource,
    policy: &BoxPolicy,
) -> io::Result<()> {
    let mut buffer = vec![0; UDP_FRAME_OVERHEAD_BYTES + RECEIVE_BUFFER_BYTES];
    loop {
        let run = receive_run(udp, policy, &mut buffer[UDP_FRAME_OVERHEAD_BYTES..]).await?;
        let Some(run) = run else {
            tokio::task::yield_now().await;
            continue;
        };
        let peer = if udp.is_published {
            run.peer
        } else {
            to_guest_peer(run.peer)
        };
        let mut start = 0;
        loop {
            let bytes = max_guest_run_bytes(run.stride.max(1)).min(run.length - start);
            let header = encode_udp_datagram_header(UdpRun {
                peer,
                segment: u16::try_from(run.stride).map_err(io::Error::other)?,
                bytes,
            });
            // The header lands on the end of the frame before, which has already left.
            let frame = &mut buffer[start..][..UDP_FRAME_OVERHEAD_BYTES + bytes];
            frame[..UDP_FRAME_OVERHEAD_BYTES].copy_from_slice(&header.map_err(io::Error::other)?);
            replies.lock().await.write_all(frame).await?;
            start += bytes;
            if start == run.length {
                break;
            }
        }
    }
}
