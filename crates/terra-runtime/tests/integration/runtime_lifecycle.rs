use std::sync::Arc;
use std::time::Duration;

use crate::support::STREAM_CONSUMER;
use crate::support::stream_relay::delayed_bytes;
use terra_runtime::box_runtime::{BoxHost, BoxRuntime};
use wasmtime::component::{Component, Linker, StreamReader};

const FAST_COMPONENT: &str = r#"(component
    (core module $module
        (func (export "ping") (result i32) i32.const 7))
    (core instance $instance (instantiate $module))
    (alias core export $instance "ping" (core func $ping))
    (func (export "ping") (result u32)
        (canon lift (core func $ping))))"#;

fn runtime() -> BoxRuntime {
    let engine = terra_runtime::engine::device_engine().expect("engine");
    BoxRuntime::new(&engine, BoxHost::new()).expect("runtime")
}

#[tokio::test]
async fn stalled_io_loop_does_not_delay_another_loop_in_the_same_box() {
    let mut runtime = runtime();
    let component = Component::new(runtime.store.engine(), FAST_COMPONENT).expect("component");
    let linker = Linker::<BoxHost>::new(runtime.store.engine());
    let instance = linker
        .instantiate_async(&mut runtime.store, &component)
        .await
        .expect("component instance");
    let ping = instance
        .get_typed_func::<(), (u32,)>(&mut runtime.store, "ping")
        .expect("ping export");
    let stalled =
        Component::new(runtime.store.engine(), STREAM_CONSUMER).expect("stalled component");
    let stalled = linker
        .instantiate_async(&mut runtime.store, &stalled)
        .await
        .expect("stalled component instance");
    let consume = stalled
        .get_typed_func::<(StreamReader<u8>,), (u32,)>(&mut runtime.store, "consume")
        .expect("consume export");
    let (slow_release, slow_wait) = tokio::sync::oneshot::channel();
    let input = StreamReader::new(&mut runtime.store, delayed_bytes(slow_wait, Arc::default()))
        .expect("stalled input stream");
    let (fast_started, fast_ready) = tokio::sync::oneshot::channel();
    runtime
        .register_loop(Box::new(move |accessor| {
            Box::pin(async move {
                assert_eq!(
                    consume.call_concurrent(accessor, (input,)).await?,
                    (0x0403_0201,)
                );
                Ok(())
            })
        }))
        .expect("slow loop");
    runtime
        .register_loop(Box::new(move |accessor| {
            Box::pin(async move {
                assert_eq!(ping.call_concurrent(accessor, ()).await?, (7,));
                let _ = fast_started.send(());
                Ok(())
            })
        }))
        .expect("fast loop");
    let handle = runtime.prepare().await.expect("runtime prepared").start();
    tokio::time::timeout(Duration::from_secs(1), fast_ready)
        .await
        .expect("fast loop is not blocked by stalled I/O")
        .expect("fast loop starts");
    let _ = slow_release.send(vec![1, 2, 3, 4]);
    handle.join().await.expect("box stops cleanly");
}

#[tokio::test]
async fn a_failed_box_does_not_stop_an_independent_box() {
    let mut failed = runtime();
    failed
        .register_loop(Box::new(|_| {
            Box::pin(async { Err(wasmtime::Error::msg("synthetic device failure")) })
        }))
        .expect("failing loop");
    let mut independent = runtime();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    independent
        .register_loop(Box::new(|_| {
            Box::pin(async move {
                let _ = started.send(());
                let _ = wait.await;
                Ok(())
            })
        }))
        .expect("independent loop");
    let failed = failed.prepare().await.expect("runtime prepared").start();
    let independent = independent
        .prepare()
        .await
        .expect("runtime prepared")
        .start();
    assert!(failed.join().await.is_err(), "failure reaches only its box");
    tokio::time::timeout(Duration::from_secs(1), ready)
        .await
        .expect("independent box stays scheduled")
        .expect("independent loop starts");
    let _ = release.send(());
    independent
        .join()
        .await
        .expect("independent box stops cleanly");
}
