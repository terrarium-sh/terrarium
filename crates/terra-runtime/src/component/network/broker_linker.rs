use super::NetworkHost;
use super::bindings::broker::{
    Error as BrokerError, IpAddress, SocketAddress, TcpOpenOptions as BrokerTcpOpenOptions,
};
use super::host::Denial;
use crate::component::context::DeviceHost;
use crate::component::relay::ResourceStream;
use crate::component::vsock::GuestStream;
use futures_util::StreamExt;
use futures_util::stream;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use terra_network::{Client, Error, TcpFlow, UdpFlow};
use terra_protocol::application::{TcpKeepalive, TcpOpenOptions};
use terra_protocol::network::{ListenerGrant, MAX_NETWORK_NAME_BYTES, ResourceKind};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use wasmtime::component::{FutureReader, Resource, ResourceType, StreamReader, WasmList};
use wasmtime::{AsContext, AsContextMut, StoreContextMut};
use wasmtime_wasi::WasiView;

const BROKER_INTERFACE: &str = "terra:network/broker@0.1.0";

struct BrokerListener {
    client: Client,
    grant: ListenerGrant,
    closed: CancellationToken,
    is_accepting: bool,
}

impl Drop for BrokerListener {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

struct Completion(Option<oneshot::Sender<Result<(), Error>>>);

impl Completion {
    fn finish(&mut self, result: Result<(), Error>) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(result);
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        self.finish(Err(Error::Cancelled));
    }
}

fn create_completion<T: 'static>(
    store: &mut StoreContextMut<T>,
) -> wasmtime::Result<(Completion, FutureReader<Result<(), BrokerError>>)> {
    let (sender, receiver) = oneshot::channel();
    let future = FutureReader::new(store, async move {
        let result = receiver.await.unwrap_or(Err(Error::Cancelled));
        Ok::<_, wasmtime::Error>(result.map_err(broker_error))
    })?;
    Ok((Completion(Some(sender)), future))
}

async fn until_closed<R>(
    closed: &CancellationToken,
    operation: impl Future<Output = Result<R, Error>>,
) -> Result<R, Error> {
    tokio::select! {
        biased;
        () = closed.cancelled() => Err(Error::Closed),
        result = operation => result,
    }
}

fn begin_accept<D: WasiView + 'static>(
    store: impl AsContextMut<Data = D>,
    client: Client,
    grant: ListenerGrant,
    closed: CancellationToken,
    is_duplicate: bool,
    mut completion: Completion,
) -> wasmtime::Result<StreamReader<Resource<GuestStream>>> {
    let flows = if is_duplicate {
        completion.finish(Err(Error::InvalidState));
        stream::empty().boxed()
    } else {
        stream::unfold((client, closed), move |(client, closed)| async move {
            let flow = until_closed(&closed, client.accept(grant)).await;
            Some((flow, (client, closed)))
        })
        .boxed()
    };
    let push = move |host: &mut D, accepted: Result<TcpFlow, Error>| {
        let pushed = accepted.and_then(|flow| push_resource(host, GuestStream::tcp(flow)));
        match pushed {
            Ok(resource) => Ok(Some(resource)),
            Err(error) => {
                completion.finish(Err(error));
                Ok(None)
            }
        }
    };
    StreamReader::new(store, ResourceStream::new(flows, push))
}

fn broker_error(error: Error) -> BrokerError {
    match error {
        Error::AccessDenied => BrokerError::AccessDenied,
        Error::InvalidArgument => BrokerError::InvalidArgument,
        Error::InvalidState | Error::NotReady => BrokerError::InvalidState,
        Error::LimitExceeded => BrokerError::LimitExceeded,
        Error::Cancelled => BrokerError::Cancelled,
        Error::ConnectionRefused => BrokerError::ConnectionRefused,
        Error::ConnectionReset => BrokerError::ConnectionReset,
        Error::TimedOut => BrokerError::TimedOut,
        Error::NameUnresolvable => BrokerError::NameUnresolvable,
        Error::ResolverBusy => BrokerError::ResolverBusy,
        Error::DatagramTooLarge => BrokerError::DatagramTooLarge,
        Error::Closed => BrokerError::Closed,
        Error::Io | Error::Protocol => BrokerError::Io,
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

fn grant_listener(host: &NetworkHost, host_port: u16, ipv6: bool) -> Result<BrokerListener, Error> {
    let client = host.clone_broker_client()?;
    let grant = resolve_listener_grant(host, host_port, ipv6, ResourceKind::Tcp)?;
    Ok(BrokerListener {
        client,
        grant,
        closed: CancellationToken::new(),
        is_accepting: false,
    })
}

fn resolve_listener_grant(
    host: &NetworkHost,
    host_port: u16,
    ipv6: bool,
    transport: ResourceKind,
) -> Result<ListenerGrant, Error> {
    host.listener_grants
        .iter()
        .find(|listener| {
            listener.address.port() == host_port
                && listener.address.is_ipv6() == ipv6
                && listener.transport == transport
        })
        .map(|listener| listener.grant)
        .ok_or(Error::AccessDenied)
}

fn push_resource<T: WasiView, R: Send + 'static>(
    host: &mut T,
    resource: R,
) -> Result<Resource<R>, Error> {
    host.ctx()
        .table
        .push(resource)
        .map_err(|_| Error::LimitExceeded)
}

fn push_udp<T: WasiView + AsMut<NetworkHost>>(
    host: &mut T,
    flow: UdpFlow,
) -> Result<Resource<GuestStream>, Error> {
    let denials = host.as_mut().denial_diagnostics.clone();
    push_resource(host, GuestStream::udp(flow, denials))
}

fn drop_resource<T: WasiView, R: 'static>(
    mut store: StoreContextMut<T>,
    rep: u32,
) -> wasmtime::Result<()> {
    store
        .data_mut()
        .ctx()
        .table
        .delete(Resource::<R>::new_own(rep))?;
    Ok(())
}

pub(crate) fn add<T: DeviceHost + AsMut<NetworkHost>>(
    linker: &mut wasmtime::component::Linker<T>,
) -> wasmtime::Result<()> {
    let mut interface = linker.instance(BROKER_INTERFACE)?;
    interface.resource(
        "listener",
        ResourceType::host::<BrokerListener>(),
        drop_resource::<T, BrokerListener>,
    )?;
    add_open(&mut interface)?;
    add_listener(&mut interface)?;
    add_resolve(&mut interface)?;
    interface.func_wrap("closed", |mut store, (): ()| {
        let client = store.data_mut().as_mut().clone_broker_client();
        let closed = FutureReader::new(&mut store, async move {
            if let Ok(client) = client {
                client.wait_closed().await;
            }
            Ok::<_, wasmtime::Error>(())
        })?;
        Ok((closed,))
    })?;
    Ok(())
}

fn add_open<T: WasiView + AsMut<NetworkHost> + 'static>(
    interface: &mut wasmtime::component::LinkerInstance<'_, T>,
) -> wasmtime::Result<()> {
    interface.func_wrap_concurrent(
        "open-tcp",
        |access, (peer, options): (SocketAddress, BrokerTcpOpenOptions)| {
            Box::pin(async move {
                let client =
                    match access.with(|mut store| store.get().as_mut().clone_broker_client()) {
                        Ok(client) => client,
                        Err(error) => return Ok((Err(broker_error(error)),)),
                    };
                let peer = native_socket_address(peer);
                let result = match forwarded_tcp_options(&options) {
                    Ok(options) => client.open_tcp(peer, options).await,
                    Err(error) => Err(error),
                };
                if matches!(result, Err(Error::AccessDenied)) {
                    access.with(|mut store| {
                        store
                            .get()
                            .as_mut()
                            .denial_diagnostics
                            .report(&peer.to_string(), Denial::Access);
                    });
                }
                let result = result.and_then(|flow| {
                    access.with(|mut store| push_resource(store.get(), GuestStream::tcp(flow)))
                });
                Ok((result.map_err(broker_error),))
            })
        },
    )?;
    interface.func_wrap_concurrent("open-udp", |access, (): ()| {
        Box::pin(async move {
            let client = match access.with(|mut store| store.get().as_mut().clone_broker_client()) {
                Ok(client) => client,
                Err(error) => return Ok((Err(broker_error(error)),)),
            };
            let result = client
                .open_udp()
                .await
                .and_then(|flow| access.with(|mut store| push_udp(store.get(), flow)));
            Ok((result.map_err(broker_error),))
        })
    })?;
    Ok(())
}

fn add_listener<T: WasiView + AsMut<NetworkHost> + 'static>(
    interface: &mut wasmtime::component::LinkerInstance<'_, T>,
) -> wasmtime::Result<()> {
    interface.func_wrap_concurrent("published-udp", |access, (host_port, ipv6): (u16, bool)| {
        Box::pin(async move {
            let granted = access.with(|mut store| {
                let host = store.get().as_mut();
                Ok::<_, Error>((
                    host.clone_broker_client()?,
                    resolve_listener_grant(host, host_port, ipv6, ResourceKind::Udp)?,
                ))
            });
            let result = match granted {
                Ok((client, grant)) => client.open_published_udp(grant).await,
                Err(error) => Err(error),
            };
            let result =
                result.and_then(|flow| access.with(|mut store| push_udp(store.get(), flow)));
            Ok((result.map_err(broker_error),))
        })
    })?;
    interface.func_wrap(
        "published-listener",
        |mut store, (host_port, ipv6): (u16, bool)| {
            let result = grant_listener(store.data_mut().as_mut(), host_port, ipv6)
                .and_then(|listener| push_resource(store.data_mut(), listener));
            Ok((result.map_err(broker_error),))
        },
    )?;
    interface.func_wrap(
        "[method]listener.accept",
        |mut store, (resource,): (Resource<BrokerListener>,)| {
            let listener = store.data_mut().ctx().table.get_mut(&resource)?;
            let is_duplicate = std::mem::replace(&mut listener.is_accepting, true);
            let (client, grant, closed) = (
                listener.client.clone(),
                listener.grant,
                listener.closed.clone(),
            );
            let (completion, future) = create_completion(&mut store)?;
            let stream = begin_accept(&mut store, client, grant, closed, is_duplicate, completion)?;
            Ok(((stream, future),))
        },
    )?;
    Ok(())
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

fn add_resolve<T: WasiView + AsMut<NetworkHost> + 'static>(
    interface: &mut wasmtime::component::LinkerInstance<'_, T>,
) -> wasmtime::Result<()> {
    interface.func_wrap_concurrent("resolve", |access, (name,): (WasmList<u8>,)| {
        Box::pin(async move {
            let (client, name) = access.with(|mut store| {
                let client = store.get().as_mut().clone_broker_client();
                let name = if name.len() <= MAX_NETWORK_NAME_BYTES {
                    std::str::from_utf8(name.as_le_slice(store.as_context()))
                        .map(|name| name.trim_end_matches('.').to_owned())
                        .map_err(|_| Error::InvalidArgument)
                } else {
                    Err(Error::InvalidArgument)
                };
                (client, name)
            });
            let client = match client {
                Ok(client) => client,
                Err(error) => return Ok((Err(broker_error(error)),)),
            };
            let result = match name {
                Ok(name) => {
                    let result = client
                        .resolve(name.clone())
                        .await
                        .map(|addresses| addresses.into_iter().map(ip_address).collect::<Vec<_>>());
                    if matches!(result, Err(Error::AccessDenied)) {
                        access.with(|mut store| {
                            store
                                .get()
                                .as_mut()
                                .denial_diagnostics
                                .report(&name, Denial::NameLookup);
                        });
                    }
                    result
                }
                Err(error) => Err(error),
            };
            Ok((result.map_err(broker_error),))
        })
    })?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::component::relay;
    use std::time::Duration;
    use terra_network::config::{Config, Network, PublishedListener};
    use tokio::net::TcpListener;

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

    fn completion() -> (Completion, oneshot::Receiver<Result<(), Error>>) {
        let (sender, receiver) = oneshot::channel();
        (Completion(Some(sender)), receiver)
    }

    #[tokio::test]
    async fn published_listener_resources_have_only_the_configured_family_and_port() {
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
        assert_eq!(grant_listener(&host, 4000, false).unwrap().grant, 11);
        assert_eq!(
            resolve_listener_grant(&host, 4000, false, ResourceKind::Udp),
            Ok(12)
        );
        assert_eq!(
            resolve_listener_grant(&host, 4000, true, ResourceKind::Udp),
            Err(Error::AccessDenied)
        );
        assert_eq!(
            resolve_listener_grant(&host, 4001, false, ResourceKind::Udp),
            Err(Error::AccessDenied)
        );
        assert!(matches!(
            grant_listener(&host, 4000, true),
            Err(Error::AccessDenied)
        ));
        assert!(matches!(
            grant_listener(&host, 4001, false),
            Err(Error::AccessDenied)
        ));
        client.disconnect();
    }

    #[tokio::test]
    async fn second_accept_is_invalid_state() {
        let client = broker_client(vec![]);
        let host = crate::component::vsock::VsockHost::new(
            crate::component::context::DeviceContext::new(4096).unwrap(),
            crate::component::vsock::streams::StreamEndpoint::new(),
            None,
        );
        let mut store = crate::engine::device_store(&crate::engine::device_engine().unwrap(), host);
        let (done, outcome) = completion();
        begin_accept(
            &mut store,
            client.clone(),
            11,
            CancellationToken::new(),
            true,
            done,
        )
        .unwrap();
        assert_eq!(outcome.await.unwrap(), Err(Error::InvalidState));
        client.disconnect();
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
            let host = crate::component::vsock::VsockHost::new(
                crate::component::context::DeviceContext::new(4096).unwrap(),
                crate::component::vsock::streams::StreamEndpoint::new(),
                None,
            );
            let mut store =
                crate::engine::device_store(&crate::engine::device_engine().unwrap(), host);
            let (done, outcome) = completion();
            let input = begin_accept(
                &mut store,
                client.clone(),
                11,
                CancellationToken::new(),
                false,
                done,
            )
            .unwrap();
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
            assert_eq!(outcome.await.unwrap(), Err(Error::Cancelled));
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
        impl FutureConsumer<crate::component::vsock::VsockHost> for Closed {
            type Item = ();
            fn poll_consume(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                store: StoreContextMut<crate::component::vsock::VsockHost>,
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
            let host = crate::component::vsock::VsockHost::new(
                crate::component::context::DeviceContext::new(4096).unwrap(),
                crate::component::vsock::streams::StreamEndpoint::new(),
                backend,
            );
            let mut store = crate::engine::device_store(&engine, host);
            let mut linker = wasmtime::component::Linker::new(&engine);
            add(&mut linker).unwrap();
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
