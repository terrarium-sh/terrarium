use crate::support::STREAM_CONSUMER;
use crate::support::stream_relay::delayed_bytes;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use wasmtime::component::{Component, Linker, StreamReader};
use wasmtime::{Engine, Store};

const FORWARD: &str = r#"(component
    (type $bytes (stream u8))
    (core module $module
        (func (export "forward") (param i32) (result i32) local.get 0))
    (core instance $instance (instantiate $module))
    (alias core export $instance "forward" (core func $forward))
    (func (export "forward") (param "input" $bytes) (result $bytes)
        (canon lift (core func $forward))))"#;

fn store(engine: &Engine) -> Store<()> {
    terra_runtime::engine::device_store(engine, ())
}

#[tokio::test]
async fn streams_pass_between_components_in_one_store_without_shared_memory() {
    let engine = terra_runtime::engine::device_engine().expect("engine");
    assert!(!engine.get_shared_memory());
    let mut store = store(&engine);
    let linker = Linker::new(&engine);
    let forwarding = Component::new(&engine, FORWARD).expect("forwarding component");
    let consuming = Component::new(&engine, STREAM_CONSUMER).expect("consuming component");
    let forwarding = linker
        .instantiate_async(&mut store, &forwarding)
        .await
        .expect("forwarder");
    let consuming = linker
        .instantiate_async(&mut store, &consuming)
        .await
        .expect("consumer");
    let forward = forwarding
        .get_typed_func::<(StreamReader<u8>,), (StreamReader<u8>,)>(&mut store, "forward")
        .expect("forward export");
    let consume = consuming
        .get_typed_func::<(StreamReader<u8>,), (u32,)>(&mut store, "consume")
        .expect("consume export");
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let input = StreamReader::new(&mut store, delayed_bytes(receiver, Arc::clone(&dropped)))
        .expect("stream");
    let (input,) = forward
        .call_async(&mut store, (input,))
        .await
        .expect("transfer handle");
    let sending = async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        sender
            .send(vec![1, 2, 3, 4])
            .expect("receiver is still waiting");
    };
    let reading = consume.call_async(&mut store, (input,));
    let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(sending, reading)
    })
    .await
    .expect("async delivery deadline");
    assert_eq!(result.expect("consume bytes"), (0x0403_0201,));
    assert!(
        dropped.load(Ordering::Acquire),
        "consumer closed the stream"
    );
}

#[test]
fn an_empty_store_cannot_resolve_another_stores_stream() {
    let engine = terra_runtime::engine::device_engine().expect("engine");
    let mut owner = store(&engine);
    let mut other = store(&engine);
    let stream = StreamReader::new(&mut owner, vec![1_u8]).expect("stream");
    let error = stream
        .try_into_stream_any(&mut other)
        .expect_err("stream belongs to owner");
    assert!(
        error.to_string().contains("unknown handle index"),
        "{error:#}"
    );
}

#[test]
fn a_foreign_handle_does_not_transfer_the_source_even_when_slot_indices_collide() {
    let engine = terra_runtime::engine::device_engine().expect("engine");
    let mut owner = store(&engine);
    let mut other = store(&engine);
    let owner_dropped = Arc::new(AtomicBool::new(false));
    let other_dropped = Arc::new(AtomicBool::new(false));
    let (_owner_sender, owner_receiver) = tokio::sync::oneshot::channel();
    let (_other_sender, other_receiver) = tokio::sync::oneshot::channel();
    let stream = StreamReader::new(
        &mut owner,
        delayed_bytes(owner_receiver, Arc::clone(&owner_dropped)),
    )
    .expect("owner stream");
    let mut other_stream = StreamReader::new(
        &mut other,
        delayed_bytes(other_receiver, Arc::clone(&other_dropped)),
    )
    .expect("other stream");
    match stream.try_into_stream_any(&mut other) {
        Ok(mut aliased) => aliased
            .close(&mut other)
            .expect("colliding store-local endpoint"),
        Err(_) => other_stream
            .close(&mut other)
            .expect("rejected foreign endpoint"),
    }
    assert!(other_dropped.load(Ordering::Acquire));
    assert!(!owner_dropped.load(Ordering::Acquire));
    drop(owner);
    assert!(owner_dropped.load(Ordering::Acquire));
}

#[tokio::test]
async fn closing_an_idle_stream_releases_its_waiting_source() {
    let engine = terra_runtime::engine::device_engine().expect("engine");
    let mut store = store(&engine);
    let (mut sender, receiver) = tokio::sync::oneshot::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let mut stream = StreamReader::new(&mut store, delayed_bytes(receiver, Arc::clone(&dropped)))
        .expect("stream");
    stream.close(&mut store).expect("close unused endpoint");
    tokio::time::timeout(std::time::Duration::from_secs(2), sender.closed())
        .await
        .expect("source released");
    assert!(dropped.load(Ordering::Acquire));
}
