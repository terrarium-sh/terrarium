use super::NetworkHost;
use super::bindings::broker::{
    self, Error as BrokerError, IpAddress, SocketAddress, TcpOpenOptions as BrokerTcpOpenOptions,
};
use super::host::Denial;
use crate::component::relay::ResourceStream;
use crate::component::vsock::{GuestStream, VsockHost};
use futures_util::stream;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use terra_network::{Client, Error, TcpFlow, UdpFlow};
use terra_protocol::application::{TcpKeepalive, TcpOpenOptions};
use terra_protocol::network::{ListenerGrant, MAX_NETWORK_NAME_BYTES, ResourceKind};
use wasmtime::AsContextMut;
use wasmtime::component::{Access, Accessor, FutureReader, HasSelf, Resource, StreamReader};
use wasmtime_wasi::WasiView as _;

const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

impl From<Error> for BrokerError {
    fn from(error: Error) -> Self {
        match error {
            Error::AccessDenied => Self::AccessDenied,
            Error::InvalidArgument => Self::InvalidArgument,
            Error::LimitExceeded => Self::LimitExceeded,
            Error::ConnectionRefused => Self::ConnectionRefused,
            Error::ConnectionReset => Self::ConnectionReset,
            Error::TimedOut => Self::TimedOut,
            Error::NameUnresolvable => Self::NameUnresolvable,
            Error::ResolverBusy => Self::ResolverBusy,
            Error::Closed => Self::Closed,
            Error::Cancelled
            | Error::DatagramTooLarge
            | Error::InvalidState
            | Error::Io
            | Error::NotReady
            | Error::Protocol => Self::Io,
        }
    }
}

fn ip_address(address: IpAddr) -> IpAddress {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, d] = address.octets();
            IpAddress::Ipv4((a, b, c, d))
        }
        IpAddr::V6(address) => IpAddress::Ipv6(address.segments().into()),
    }
}

fn native_socket_address(address: SocketAddress) -> SocketAddr {
    let ip = match address.address {
        IpAddress::Ipv4((a, b, c, d)) => IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        IpAddress::Ipv6(segments) => IpAddr::V6(<[u16; 8]>::from(segments).into()),
    };
    SocketAddr::new(ip, address.port)
}

fn forwarded_tcp_options(options: &BrokerTcpOpenOptions) -> Result<TcpOpenOptions, Error> {
    let keepalive = options
        .keepalive
        .map(|keepalive| {
            TcpKeepalive::new(
                keepalive.idle_secs,
                keepalive.interval_secs,
                keepalive.probe_count,
            )
            .ok_or(Error::InvalidArgument)
        })
        .transpose()?;
    Ok(TcpOpenOptions {
        inline_urgent: options.inline_urgent,
        keepalive,
    })
}

fn published_listener(
    host: &NetworkHost,
    host_port: u16,
    ipv6: bool,
    transport: ResourceKind,
) -> Result<(Client, ListenerGrant), Error> {
    let client = host.clone_broker_client()?;
    let listener = host.listener_grants.iter().find(|listener| {
        listener.address.port() == host_port
            && listener.address.is_ipv6() == ipv6
            && listener.transport == transport
    });
    Ok((client, listener.ok_or(Error::AccessDenied)?.grant))
}

/// Waits for one connection. The guest never reopens a published port, so a failure, such as a host
/// out of sockets, is retried; `None` once the broker is gone.
async fn accept_next(client: &Client, grant: ListenerGrant) -> Option<TcpFlow> {
    let mut has_failed = false;
    loop {
        match client.accept(grant).await {
            Ok(flow) => return Some(flow),
            Err(Error::Closed) => return None,
            Err(error) => {
                if !has_failed {
                    log::warn!("terra: a published port cannot accept, retrying: {error:?}");
                }
                has_failed = true;
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

/// Accepts connections until the broker is gone; no listener ends the stream at once.
fn accept_connections<T: 'static>(
    store: impl AsContextMut<Data = T>,
    vsock_host: fn(&mut T) -> &mut VsockHost,
    listener: Option<(Client, ListenerGrant)>,
) -> wasmtime::Result<StreamReader<Resource<GuestStream>>> {
    let flows = stream::unfold(listener, |listener| async {
        let (client, grant) = listener?;
        let flow = accept_next(&client, grant).await?;
        Some((flow, Some((client, grant))))
    });
    let push = move |data: &mut T, flow| Ok(vsock_host(data).push(GuestStream::tcp(flow)).ok());
    StreamReader::new(store, ResourceStream::new(flows, push))
}

impl VsockHost {
    fn push(&mut self, stream: GuestStream) -> Result<Resource<GuestStream>, Error> {
        let pushed = self.ctx().table.push(stream);
        pushed.map_err(|_| Error::LimitExceeded)
    }

    fn push_udp(&mut self, flow: UdpFlow) -> Result<Resource<GuestStream>, Error> {
        let denials = self.network.denial_diagnostics.clone();
        self.push(GuestStream::udp(flow, denials))
    }
}

impl broker::Host for VsockHost {}

impl<T: Send + 'static> broker::HostWithStore<T> for HasSelf<VsockHost> {
    fn closed(mut access: Access<'_, T, Self>) -> wasmtime::Result<FutureReader<()>> {
        let client = access.get().network.clone_broker_client();
        FutureReader::new(&mut access, async move {
            if let Ok(client) = client {
                client.wait_closed().await;
            }
            Ok::<_, wasmtime::Error>(())
        })
    }

    async fn open_tcp(
        accessor: &Accessor<T, Self>,
        peer: SocketAddress,
        options: BrokerTcpOpenOptions,
    ) -> Result<Resource<GuestStream>, BrokerError> {
        let client = accessor.with(|mut access| access.get().network.clone_broker_client())?;
        let peer = native_socket_address(peer);
        let opened = client
            .open_tcp(peer, forwarded_tcp_options(&options)?)
            .await;
        accessor.with(|mut access| {
            let host = access.get();
            if matches!(opened, Err(Error::AccessDenied)) {
                let denials = &host.network.denial_diagnostics;
                denials.report(&peer.to_string(), Denial::Access);
            }
            Ok(host.push(GuestStream::tcp(opened?))?)
        })
    }

    async fn open_udp(accessor: &Accessor<T, Self>) -> Result<Resource<GuestStream>, BrokerError> {
        let client = accessor.with(|mut access| access.get().network.clone_broker_client())?;
        let flow = client.open_udp().await?;
        Ok(accessor.with(|mut access| access.get().push_udp(flow))?)
    }

    fn published_tcp(
        mut access: Access<'_, T, Self>,
        host_port: u16,
        ipv6: bool,
    ) -> wasmtime::Result<StreamReader<Resource<GuestStream>>> {
        let network = &access.get().network;
        let listener = published_listener(network, host_port, ipv6, ResourceKind::Tcp).ok();
        let vsock_host = access.getter();
        accept_connections(&mut access, vsock_host, listener)
    }

    async fn published_udp(
        accessor: &Accessor<T, Self>,
        host_port: u16,
        ipv6: bool,
    ) -> Result<Resource<GuestStream>, BrokerError> {
        let (client, grant) = accessor.with(|mut access| {
            published_listener(&access.get().network, host_port, ipv6, ResourceKind::Udp)
        })?;
        let flow = client.open_published_udp(grant).await?;
        Ok(accessor.with(|mut access| access.get().push_udp(flow))?)
    }

    async fn resolve(
        accessor: &Accessor<T, Self>,
        name: Vec<u8>,
    ) -> Result<Vec<IpAddress>, BrokerError> {
        let client = accessor.with(|mut access| access.get().network.clone_broker_client())?;
        if name.len() > MAX_NETWORK_NAME_BYTES {
            return Err(BrokerError::InvalidArgument);
        }
        let name = String::from_utf8(name).map_err(|_| BrokerError::InvalidArgument)?;
        let name = name.trim_end_matches('.');
        let resolved = client.resolve(name.to_owned()).await;
        if matches!(resolved, Err(Error::AccessDenied)) {
            accessor.with(|mut access| {
                let denials = &access.get().network.denial_diagnostics;
                denials.report(name, Denial::NameLookup);
            });
        }
        Ok(resolved?.into_iter().map(ip_address).collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::component::relay;
    use terra_network::config::{Config, Network, PublishedListener};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    pub(crate) async fn bounded<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("test stalled")
    }

    pub(crate) fn broker_client(listeners: Vec<PublishedListener>) -> Client {
        let broker = terra_network::Broker::bind(&Config {
            policy: Network {
                allow: vec!["HOST_LOOPBACK".into()],
                ..Network::default()
            },
            listeners,
        })
        .unwrap();
        let (worker, endpoint) = tokio::io::duplex(1 << 20);
        tokio::spawn(broker.serve(endpoint));
        Client::new(worker)
    }

    #[tokio::test]
    async fn published_listeners_have_only_the_configured_family_and_port() {
        let client = broker_client(vec![]);
        let host = NetworkHost::new(Some(super::super::NetworkBackend {
            client: client.clone(),
            listeners: vec![
                PublishedListener {
                    grant: 11,
                    address: "127.0.0.1:4000".parse().unwrap(),
                    transport: ResourceKind::Tcp,
                },
                PublishedListener {
                    grant: 12,
                    address: "127.0.0.1:4000".parse().unwrap(),
                    transport: ResourceKind::Udp,
                },
            ],
        }));
        for (port, ipv6, transport, expected) in [
            (4000, false, ResourceKind::Tcp, Ok(11)),
            (4000, false, ResourceKind::Udp, Ok(12)),
            (4000, true, ResourceKind::Tcp, Err(Error::AccessDenied)),
            (4000, true, ResourceKind::Udp, Err(Error::AccessDenied)),
            (4001, false, ResourceKind::Tcp, Err(Error::AccessDenied)),
            (4001, false, ResourceKind::Udp, Err(Error::AccessDenied)),
        ] {
            let listener = published_listener(&host, port, ipv6, transport);
            assert_eq!(listener.map(|(_, grant)| grant), expected);
        }
        client.disconnect();
    }

    #[tokio::test]
    async fn a_failed_accept_is_retried_until_the_broker_is_gone() {
        const UNKNOWN_GRANT: ListenerGrant = 11;
        let client = broker_client(vec![]);
        assert!(client.accept(UNKNOWN_GRANT).await.is_err());
        let mut accepting = std::pin::pin!(accept_next(&client, UNKNOWN_GRANT));
        let retries = tokio::time::timeout(3 * ACCEPT_RETRY_DELAY, &mut accepting);
        assert!(retries.await.is_err());
        client.disconnect();
        assert!(bounded(accepting).await.is_none());
    }

    #[tokio::test]
    async fn dropping_a_pending_accept_stream_releases_the_listener_grant() {
        bounded(async {
            let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = reserved.local_addr().unwrap();
            drop(reserved);
            let client = broker_client(vec![PublishedListener {
                grant: 11,
                address,
                transport: ResourceKind::Tcp,
            }]);
            let host = VsockHost::new(
                crate::component::context::DeviceContext::new(4096).unwrap(),
                crate::component::vsock::streams::StreamEndpoint::pair().1,
                None,
            );
            let mut store =
                crate::engine::device_store(&crate::engine::device_engine().unwrap(), host);
            let input =
                accept_connections(&mut store, |host| host, Some((client.clone(), 11))).unwrap();
            let (unread_sink, _unread) =
                relay::channel::<Resource<GuestStream>>(std::num::NonZeroUsize::MIN);
            input.pipe(&mut store, unread_sink).unwrap();
            store
                .run_concurrent(async |_| {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    assert!(
                        tokio::time::timeout(Duration::from_millis(200), client.accept(11))
                            .await
                            .is_err(),
                        "a second accept waits while the pending accept owns the grant"
                    );
                })
                .await
                .unwrap();
            drop(store);
            let accepting = tokio::spawn({
                let client = client.clone();
                async move { client.accept(11).await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _connected = tokio::net::TcpStream::connect(address).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), accepting)
                .await
                .expect("the dropped accept released the grant")
                .unwrap()
                .unwrap();
            client.disconnect();
        })
        .await;
    }

    #[tokio::test]
    async fn broker_closed_future_supports_idle_eof_absence_and_cancellation() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use wasmtime::StoreContextMut;
        use wasmtime::component::{FutureConsumer, Source};
        struct Closed(Option<oneshot::Sender<()>>);
        impl FutureConsumer<VsockHost> for Closed {
            type Item = ();
            fn poll_consume(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                store: StoreContextMut<VsockHost>,
                mut source: Source<'_, ()>,
                finish: bool,
            ) -> Poll<wasmtime::Result<()>> {
                if !finish {
                    let mut value = None;
                    source.read(store, &mut value)?;
                    if value.is_some() {
                        let _ = self.0.take().unwrap().send(());
                    }
                }
                Poll::Ready(Ok(()))
            }
        }
        let engine = crate::engine::device_engine().unwrap();
        let component = wasmtime::component::Component::new(
            &engine,
            r#"(component
            (import "terra:network/broker@0.1.0" (instance $broker
                (export "closed" (func (result (future))))))
            (alias export $broker "closed" (func $closed))
            (core func $closed-lower (canon lower (func $closed)))
            (core instance $host (export "closed" (func $closed-lower)))
            (core module $wrapper
                (import "host" "closed" (func $closed (result i32)))
                (func (export "closed") (result i32) call $closed))
            (core instance $wrapper (instantiate $wrapper (with "host" (instance $host))))
            (alias core export $wrapper "closed" (core func $closed-wrapper))
            (func (export "closed") (result (future)) (canon lift (core func $closed-wrapper))))"#,
        )
        .unwrap();
        for is_enabled in [false, true] {
            let (channel, peer) = tokio::io::duplex(65536);
            let client = Client::new(channel);
            let backend = is_enabled.then(|| super::super::NetworkBackend {
                client: client.clone(),
                listeners: Vec::new(),
            });
            let host = VsockHost::new(
                crate::component::context::DeviceContext::new(4096).unwrap(),
                crate::component::vsock::streams::StreamEndpoint::pair().1,
                backend,
            );
            let mut store = crate::engine::device_store(&engine, host);
            let mut linker = wasmtime::component::Linker::new(&engine);
            broker::add_to_linker::<VsockHost, HasSelf<VsockHost>>(&mut linker, |host| host)
                .unwrap();
            let instance = linker
                .instantiate_async(&mut store, &component)
                .await
                .unwrap();
            let closed = instance
                .get_typed_func::<(), (FutureReader<()>,)>(&mut store, "closed")
                .unwrap();
            let (mut cancelled,) = closed.call_async(&mut store, ()).await.unwrap();
            cancelled.close(&mut store).unwrap();
            assert!(client.is_available());
            let (future,) = closed.call_async(&mut store, ()).await.unwrap();
            let (sender, mut outcome) = oneshot::channel();
            future.pipe(&mut store, Closed(Some(sender))).unwrap();
            store
                .run_concurrent(async |_| {
                    if is_enabled {
                        assert!(
                            tokio::time::timeout(Duration::from_millis(20), &mut outcome)
                                .await
                                .is_err()
                        );
                    }
                    drop(peer);
                    tokio::time::timeout(Duration::from_secs(1), outcome)
                        .await
                        .unwrap()
                        .unwrap();
                })
                .await
                .unwrap();
            client.disconnect();
        }
    }
}
