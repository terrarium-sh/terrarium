//! TCP sockets and the relay between one socket and one yamux stream.

use crate::{Error, SocketSource, map_io_error};
use futures_util::{AsyncRead as _, AsyncWrite as _};
use socket2::SockRef;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use terra_protocol::application::TcpOpenOptions;
use terra_protocol::network::{MAX_NETWORK_CHUNK_BYTES, MAX_NETWORK_PAYLOAD_BYTES, TcpEvent};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

/// How often a stalled socket write looks whether the client dropped the stream, which yamux
/// reports to nobody while the stream has unread bytes.
const DROPPED_STREAM_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Applies the options every outbound TCP socket carries.
fn configure_outbound(socket: &SockRef<'_>, options: TcpOpenOptions) -> io::Result<()> {
    if options.inline_urgent {
        socket.set_out_of_band_inline(true)?;
    }
    if let Some(keepalive) = options.keepalive {
        socket.set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(keepalive.idle_secs().into()))
                .with_interval(Duration::from_secs(keepalive.interval_secs().into()))
                .with_retries(keepalive.probe_count().into()),
        )?;
    }
    bound_socket_buffers(socket)
}

/// Binds one published TCP listener natively; see [`super::bind_listeners`].
pub(super) fn bind_tcp_listener_socket(address: SocketAddr) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        None,
    )?;
    reserve_listener_address(&socket)?;
    bound_socket_buffers(&SockRef::from(&socket))?;
    socket.bind(&address.into())?;
    socket.listen(64)?;
    Ok(socket)
}

/// Unix lets a restarted box rebind its port in `TIME_WAIT`. On Windows `SO_REUSEADDR` would let
/// another local process bind the published port, so the listener claims it exclusively.
fn reserve_listener_address(socket: &socket2::Socket) -> io::Result<()> {
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    #[cfg(windows)]
    {
        use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET};
        super::udp::set_socket_option(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, 1)?;
    }
    Ok(())
}

pub(super) fn bound_socket_buffers(socket: &SockRef<'_>) -> io::Result<()> {
    socket.set_recv_buffer_size(crate::MAX_SOCKET_BUFFER_BYTES as usize)?;
    socket.set_send_buffer_size(crate::MAX_SOCKET_BUFFER_BYTES as usize)
}

pub(super) async fn connect(
    sockets: &SocketSource,
    peer: SocketAddr,
    options: TcpOpenOptions,
) -> Result<TcpStream, Error> {
    let stream = tokio::time::timeout(Duration::from_secs(30), open_stream(sockets, peer, options))
        .await
        .map_err(|_| Error::TimedOut)?
        .map_err(map_io_error)?;
    stream.set_nodelay(true).map_err(map_io_error)?;
    Ok(stream)
}

async fn open_stream(
    sockets: &SocketSource,
    peer: SocketAddr,
    options: TcpOpenOptions,
) -> io::Result<TcpStream> {
    match sockets {
        SocketSource::Native => {
            let socket = if peer.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            configure_outbound(&SockRef::from(&socket), options)?;
            socket.connect(peer).await
        }
        SocketSource::Delegated(outbound) => {
            let socket = outbound.connect_tcp(peer).await?;
            configure_outbound(&SockRef::from(&socket), options)?;
            socket.set_nonblocking(true)?;
            TcpStream::from_std(socket.into())
        }
    }
}

/// Skips connections their client already reset, which fail accept or its socket options on some
/// hosts; an error here would close the published port for good.
pub(super) async fn accept(listener: &TcpListener) -> Result<TcpStream, Error> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(map_io_error(error)),
        };
        if !peer.ip().is_loopback() {
            return Err(Error::AccessDenied);
        }
        if bound_socket_buffers(&SockRef::from(&stream))
            .and_then(|()| stream.set_nodelay(true))
            .is_ok()
        {
            return Ok(stream);
        }
    }
}

/// Where the client's upload stands between two reads; [`TcpEvent`] describes its chunks.
#[derive(Default)]
struct UploadChunks {
    /// The start of a length that a read cut off.
    length: Vec<u8>,
    /// Bytes still to come of the current chunk.
    left: usize,
}

impl UploadChunks {
    /// Moves the data of the chunks in `bytes` together, so that one socket write takes all of it.
    /// Also returns whether the upload ended there.
    fn join_data<'a>(&mut self, bytes: &'a mut [u8]) -> (&'a [u8], bool) {
        let mut data = 0..0;
        let mut offset = 0;
        let mut is_finished = false;
        while offset < bytes.len() && !is_finished {
            if self.left == 0 {
                self.length.push(bytes[offset]);
                offset += 1;
                if let Some(length) = self.length.first_chunk() {
                    self.left = u32::from_le_bytes(*length) as usize;
                    self.length.clear();
                    is_finished = self.left == 0;
                }
                continue;
            }
            let count = self.left.min(bytes.len() - offset);
            if data.is_empty() {
                data = offset..offset;
            }
            bytes.copy_within(offset..offset + count, data.end);
            data.end += count;
            offset += count;
            self.left -= count;
        }
        (&bytes[data], is_finished)
    }
}

struct Relay {
    tcp: TcpStream,
    stream: Mutex<yamux::Stream>,
    /// Held while one event is sent, so that no other cuts it in two.
    sending: tokio::sync::Mutex<()>,
    #[cfg(windows)]
    write_shutdown_started: AtomicBool,
}

/// Copies bytes both ways until both directions finish or one fails; dropping the stream aborts.
pub(super) async fn relay(stream: yamux::Stream, tcp: TcpStream) {
    let relay = Relay {
        tcp,
        stream: Mutex::new(stream),
        sending: tokio::sync::Mutex::new(()),
        #[cfg(windows)]
        write_shutdown_started: AtomicBool::new(false),
    };
    let download = relay.download();
    let upload = relay.upload();
    tokio::pin!(download, upload);
    let mut is_eof_sent = false;
    let mut is_upload_finished = false;
    let mut unexpected = [0];
    while !(is_eof_sent && is_upload_finished) {
        tokio::select! {
            is_ok = &mut download, if !is_eof_sent => {
                if !is_ok {
                    return;
                }
                is_eof_sent = true;
            }
            is_ok = &mut upload, if !is_upload_finished => {
                if !is_ok {
                    return;
                }
                is_upload_finished = true;
            }
            // Nothing follows a finished upload but the end of a dropped stream.
            _ = relay.receive(&mut unexpected), if is_upload_finished => return,
            () = relay.report_tcp_error(), if is_eof_sent && !is_upload_finished => return,
        }
    }
}

impl Relay {
    fn stream(&self) -> MutexGuard<'_, yamux::Stream> {
        self.stream.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns 0 once the client dropped the stream.
    async fn receive(&self, buffer: &mut [u8]) -> usize {
        poll_fn(|context| Pin::new(&mut *self.stream()).poll_read(context, buffer))
            .await
            .unwrap_or(0)
    }

    /// Sends `event` and the bytes it announces.
    async fn send(&self, event: TcpEvent, data: &[u8]) -> bool {
        let Ok(mut frame) = terra_protocol::encode_frame(&event) else {
            return false;
        };
        frame.extend_from_slice(data);
        let _sending = self.sending.lock().await;
        let mut left = &frame[..];
        while !left.is_empty() {
            let sending =
                poll_fn(|context| Pin::new(&mut *self.stream()).poll_write(context, left));
            let Ok(sent) = sending.await else {
                return false;
            };
            left = &left[sent..];
        }
        true
    }

    async fn read_some(&self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            self.tcp.readable().await?;
            match self.tcp.try_read(buffer) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
        }
    }

    async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let writable = self.tcp.writable();
            match tokio::time::timeout(DROPPED_STREAM_CHECK_INTERVAL, writable).await {
                Ok(ready) => ready?,
                Err(_) if self.stream().is_closed() => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Err(_) => continue,
            }
            match self.tcp.try_write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(length) => bytes = &bytes[length..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Returns whether `Eof` was sent; `false` means the relay must end.
    async fn download(&self) -> bool {
        let mut buffer = vec![0; MAX_NETWORK_CHUNK_BYTES];
        loop {
            let (event, length) = match self.read_some(&mut buffer).await {
                Ok(0) => (TcpEvent::Eof, 0),
                Ok(length) => (TcpEvent::Data(length), length),
                Err(error) => (TcpEvent::Failed(map_io_error(error)), 0),
            };
            if !self.send(event, &buffer[..length]).await {
                return false;
            }
            match event {
                TcpEvent::Data(_) => {}
                TcpEvent::Eof => return true,
                TcpEvent::WriteShutdown(_) | TcpEvent::Failed(_) => return false,
            }
        }
    }

    /// Returns whether `WriteShutdown` was sent; `false` means the relay must end.
    async fn upload(&self) -> bool {
        let mut buffer = vec![0; MAX_NETWORK_PAYLOAD_BYTES];
        let mut chunks = UploadChunks::default();
        loop {
            let length = self.receive(&mut buffer).await;
            if length == 0 {
                return false;
            }
            let (data, is_finished) = chunks.join_data(&mut buffer[..length]);
            if let Err(error) = self.write_all(data).await {
                self.send(TcpEvent::Failed(map_io_error(error)), &[]).await;
                return false;
            }
            if is_finished {
                let result = self.shutdown_write().map_err(map_io_error);
                return self.send(TcpEvent::WriteShutdown(result), &[]).await;
            }
        }
    }

    fn shutdown_write(&self) -> io::Result<()> {
        #[cfg(windows)]
        self.write_shutdown_started.store(true, Ordering::SeqCst);
        let shutdown = SockRef::from(&self.tcp).shutdown(std::net::Shutdown::Write);
        #[cfg(windows)]
        if shutdown.is_err() {
            self.write_shutdown_started.store(false, Ordering::SeqCst);
        }
        shutdown
    }

    async fn report_tcp_error(&self) {
        let error = self.wait_tcp_error().await;
        self.send(TcpEvent::Failed(error), &[]).await;
    }

    #[cfg(not(windows))]
    async fn wait_tcp_error(&self) -> Error {
        if let Err(error) = self.tcp.ready(tokio::io::Interest::ERROR).await {
            return map_io_error(error);
        }
        match self.tcp.take_error() {
            Ok(None) => Error::ConnectionReset,
            Ok(Some(error)) | Err(error) => map_io_error(error),
        }
    }

    #[cfg(windows)]
    async fn wait_tcp_error(&self) -> Error {
        loop {
            tokio::select! {
                ready = self.tcp.ready(tokio::io::Interest::ERROR) => {
                    if let Err(error) = ready {
                        return map_io_error(error);
                    }
                    return match self.tcp.take_error() {
                        Ok(None) => Error::ConnectionReset,
                        Ok(Some(error)) | Err(error) => map_io_error(error),
                    };
                }
                () = tokio::time::sleep(Duration::from_millis(50)) => {
                    match self.tcp.take_error() {
                        Ok(None) => {}
                        Ok(Some(error)) | Err(error) => return map_io_error(error),
                    }
                    match read_windows_tcp_state(&self.tcp) {
                        Ok(windows_sys::Win32::Networking::WinSock::TCPSTATE_CLOSED)
                            if !self.write_shutdown_started.load(Ordering::SeqCst) => return Error::ConnectionReset,
                        Ok(_) => {}
                        Err(error) => return map_io_error(error),
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_windows_tcp_state(socket: &TcpStream) -> io::Result<i32> {
    use windows_sys::Win32::Networking::WinSock::{
        SIO_TCP_INFO, SOCKET_ERROR, TCP_INFO_v0, WSAGetLastError, WSAIoctl,
    };

    let version = 0u32;
    let mut info = TCP_INFO_v0::default();
    let info_bytes = u32::try_from(std::mem::size_of::<TCP_INFO_v0>())
        .map_err(|_| io::Error::other("TCP info size exceeds ioctl limit"))?;
    let raw_socket = usize::try_from(socket.as_raw_socket())
        .map_err(|_| io::Error::other("socket handle exceeds ioctl limit"))?;
    let mut returned = 0u32;
    // SAFETY: WSAIoctl completes synchronously with live input and output buffers.
    let status = unsafe {
        WSAIoctl(
            raw_socket,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            4,
            (&raw mut info).cast(),
            info_bytes,
            &raw mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if status == SOCKET_ERROR {
        // SAFETY: WSAGetLastError reads the calling thread's last Winsock error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    if returned < info_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short TCP info"));
    }
    Ok(info.State)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_chunks_cut_between_any_bytes_join_into_their_data() {
        let mut stream = Vec::new();
        for chunk in [&b"a"[..], b"bcd", &[7; 300], b""] {
            stream.extend(u32::try_from(chunk.len()).unwrap().to_le_bytes());
            stream.extend(chunk);
        }
        stream.extend(b"behind the end");
        let expected = [&b"abcd"[..], &[7; 300]].concat();
        for size in 1..=stream.len() {
            let mut chunks = UploadChunks::default();
            let mut joined = Vec::new();
            let is_ended = stream.chunks(size).any(|read| {
                let mut read = read.to_vec();
                let (data, is_finished) = chunks.join_data(&mut read);
                joined.extend_from_slice(data);
                is_finished
            });
            assert!(is_ended);
            assert_eq!(joined, expected, "reads of {size} bytes");
        }
    }
}
