use crate::box_runtime::store::ComponentMemoryLimits;
use std::assert_matches;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::store::BoxHost;
use super::{BoxRuntime, BoxRuntimeHandle, MAX_BOX_COMPONENTS};

use crate::component::AccessMode;
use crate::component::context::DeviceContext;
use crate::component::vmm::lifecycle::Outcome;
use crate::engine::device_engine;
use wasmtime::{Module, ResourceLimiter};

#[tokio::test]
async fn completed_device_loops_retire_without_stopping_the_box() {
    let engine = device_engine().expect("engine");
    let mut runtime = BoxRuntime::new(&engine, BoxHost::new()).expect("runtime");
    runtime
        .register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
        .expect("first loop");
    runtime
        .register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
        .expect("second loop");

    runtime
        .prepare()
        .await
        .unwrap()
        .run()
        .await
        .expect("all loops exit cleanly");
}

#[tokio::test]
async fn fuel_yields_spinning_wasm_for_deadline_and_cancellation() {
    use std::future::{Future as _, poll_fn};
    use std::task::Poll;

    let engine = device_engine().expect("engine");
    let mut runtime = BoxRuntime::new(&engine, BoxHost::new()).expect("runtime");
    let spin =
        Module::new(&engine, "(module (func (export \"run\") (loop br 0)))").expect("spin module");
    let spin = wasmtime::Instance::new_async(&mut runtime.store, &spin, &[])
        .await
        .expect("spin instance")
        .get_typed_func::<(), ()>(&mut runtime.store, "run")
        .expect("spin function");
    let call = spin.call_async(&mut runtime.store, ());
    tokio::pin!(call);
    poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(250), call)
            .await
            .is_err()
    );
}

#[test]
fn empty_child_stores_cannot_bypass_box_capacity() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root");
    for _ in 0..MAX_BOX_COMPONENTS {
        let child = root.new_child(crate::component::block::BlockHost::new(
            crate::memory::GuestRam::new(4096).unwrap(),
            crate::component::block::backing::DiskGrant::Mem(
                crate::component::block::backing::BoundedDisk::new(0, AccessMode::ReadWrite),
            ),
        ));
        root.attach_child(child).expect("available slot");
    }
    let child = root.new_child(crate::box_runtime::store::RootHost::new());
    assert!(root.attach_child(child).is_err());
}

#[test]
fn device_workers_cannot_cross_boxes() {
    let engine = device_engine().expect("engine");
    let first = BoxRuntime::new(&engine, BoxHost::new()).expect("first box");
    let mut second = BoxRuntime::new(&engine, BoxHost::new()).expect("second box");
    let worker = first.new_child(crate::box_runtime::store::RootHost::new());

    assert!(second.attach_child(worker).is_err());
}

#[tokio::test]
async fn dropping_a_temporary_store_does_not_start_box_teardown() {
    use crate::component::vmm::teardown::DeviceShutdown;
    use crate::machine::DeviceKind;

    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("box");
    let (closed, mut closure) = tokio::sync::oneshot::channel();
    root.add_device_shutdown(DeviceShutdown::new(DeviceKind::Block, async move {
        closed.send(()).expect("observe close");
        Ok(())
    }))
    .expect("device cleanup");
    drop(root.new_child(crate::box_runtime::store::RootHost::new()));

    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut closure)
            .await
            .is_err()
    );
    root.store
        .data()
        .lifecycle
        .native_teardown()
        .wait_until_finished()
        .await
        .expect("box teardown");
    closure.await.expect("device closed");
}

#[test]
fn component_loop_admission_counts_attached_children() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root");
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    for _ in 0..super::MAX_BOX_COMPONENT_LOOPS {
        child
            .register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
            .expect("loop slot");
    }
    root.attach_child(child).expect("attach full child");
    assert!(
        root.register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
            .is_err()
    );
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    child
        .register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
        .expect("child slot");
    assert!(root.attach_child(child).is_err());
}

#[test]
fn child_stores_have_independent_memory_limits() {
    let engine = device_engine().unwrap();
    let root = BoxRuntime::new(&engine, BoxHost::new()).unwrap();
    let mut children = (0..10)
        .map(|_| root.new_child(crate::box_runtime::store::RootHost::new()))
        .collect::<Vec<_>>();
    for child in &mut children {
        assert!(
            ResourceLimiter::memory_growing(child.store.data_mut(), 0, 16 << 20, None).unwrap()
        );
        assert!(
            !ResourceLimiter::memory_growing(child.store.data_mut(), 16 << 20, 17 << 20, None)
                .unwrap()
        );
    }
}

#[tokio::test]
async fn mmio_service_does_not_reduce_device_admission() {
    let engine = device_engine().expect("engine");
    let mut runtime = BoxRuntime::new(&engine, BoxHost::new()).expect("runtime");
    let controller = runtime.new_child(crate::box_runtime::store::RootHost::new());
    runtime.attach_child(controller).expect("controller worker");
    runtime.interrupt_controller_configured = true;
    crate::component::mmio::initialize_test_mmio(&mut runtime).expect("MMIO service");
    for _ in 0..MAX_BOX_COMPONENTS {
        crate::component::mmio::MmioDevice::grant_worker(
            &mut runtime,
            crate::machine::DeviceKind::Block,
            Box::new(|_, _| Box::pin(async { unreachable!() })),
        )
        .expect("device admission");
    }
    assert!(
        crate::component::mmio::MmioDevice::grant_worker(
            &mut runtime,
            crate::machine::DeviceKind::Block,
            Box::new(|_, _| Box::pin(async { unreachable!() })),
        )
        .is_err()
    );
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

async fn wait_for_drop(dropped: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while !dropped.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runtime task drops its resources");
}

async fn running_handle(dropped: Arc<AtomicBool>) -> BoxRuntimeHandle {
    let (started, ready) = tokio::sync::oneshot::channel();
    let handle = BoxRuntimeHandle(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
        async move {
            let _flag = DropFlag(dropped);
            let _ = started.send(());
            std::future::pending::<wasmtime::Result<()>>().await
        },
    )));
    ready.await.expect("runtime task starts");
    handle
}

#[tokio::test]
async fn cancelling_join_aborts_the_runtime_task() {
    let dropped = Arc::new(AtomicBool::new(false));
    let handle = running_handle(Arc::clone(&dropped)).await;
    let join = tokio::spawn(async move { handle.join().await });
    tokio::task::yield_now().await;
    join.abort();
    let _ = join.await;
    wait_for_drop(&dropped).await;
}

#[tokio::test]
async fn shutdown_deadline_aborts_a_cooperative_runtime_task() {
    let dropped = Arc::new(AtomicBool::new(false));
    let mut handle = running_handle(Arc::clone(&dropped)).await;
    let error = handle
        .wait_for_task(tokio::time::Instant::now())
        .await
        .expect_err("pending runtime exceeds shutdown deadline");
    assert_eq!(error.to_string(), "box runtime shutdown timed out");
    wait_for_drop(&dropped).await;
}

#[tokio::test]
async fn root_failure_stops_the_runtime_group() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root runtime");
    let mut outcome = root.lifecycle_notifier().subscribe();
    let dropped = Arc::new(AtomicBool::new(false));
    let child_drop = DropFlag(Arc::clone(&dropped));
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    child
        .register_loop(Box::new(move |_| {
            let drop_flag = child_drop;
            Box::pin(async move {
                let _drop = drop_flag;
                std::future::pending::<wasmtime::Result<()>>().await
            })
        }))
        .expect("child loop");
    root.attach_child(child).expect("attach child");
    root.register_loop(Box::new(|_| {
        Box::pin(async { Err(wasmtime::Error::msg("root worker failed")) })
    }))
    .expect("root loop");

    root.prepare()
        .await
        .unwrap()
        .start()
        .join()
        .await
        .expect_err("root worker failure");
    wait_for_drop(&dropped).await;
    assert_eq!(*outcome.borrow_and_update(), Some(Outcome::ComponentFailed));
}

#[tokio::test]
async fn child_failure_or_panic_stops_a_running_root() {
    for panics in [false, true] {
        let engine = device_engine().unwrap();
        let mut root = BoxRuntime::new(&engine, BoxHost::new()).unwrap();
        let outcome = root.lifecycle_notifier().subscribe();
        let dropped = Arc::new(AtomicBool::new(false));
        let root_drop = DropFlag(Arc::clone(&dropped));
        let (started, ready) = tokio::sync::oneshot::channel();
        root.register_loop(Box::new(move |_| {
            Box::pin(async move {
                let _drop = root_drop;
                started.send(()).unwrap();
                std::future::pending::<wasmtime::Result<()>>().await
            })
        }))
        .unwrap();
        let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
        child
            .register_loop(Box::new(move |_| {
                Box::pin(async move {
                    ready.await.unwrap();
                    assert!(!panics, "child panic");
                    Err(wasmtime::Error::msg("child failed"))
                })
            }))
            .unwrap();
        root.attach_child(child).unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            root.prepare().await.unwrap().start().join(),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains(if panics {
            "child panic"
        } else {
            "child failed"
        }));
        wait_for_drop(&dropped).await;
        assert_eq!(*outcome.borrow(), Some(Outcome::ComponentFailed));
    }
}

#[tokio::test]
async fn child_failure_releases_native_vcpu_rendezvous_before_cleanup() {
    use crate::component::vmm::platform::HostVcpuWithStore;
    use crate::component::vmm::teardown::DeviceShutdown;
    use crate::component::vmm::{Completion, Exit, Platform};
    use crate::machine::DeviceKind;

    let engine = device_engine().unwrap();
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).unwrap();
    let (native, resource) = root.store.data_mut().platform.add_test_vcpu();
    let resource_index = resource.rep();
    let (native_finished, native_result) = tokio::sync::oneshot::channel();
    let (exit_pending, failed_child) = tokio::sync::oneshot::channel();
    root.register_loop(Box::new(move |accessor| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let _ = native_finished.send(native.exchange(Exit::Halt));
            });
            let platform = accessor.with_getter::<Platform>(|store| &mut store.platform);
            assert_matches!(
                <Platform as HostVcpuWithStore<BoxHost>>::resume(
                    &platform,
                    wasmtime::component::Resource::new_borrow(resource_index),
                    Completion::Start,
                )
                .await?,
                Ok(Exit::Halt)
            );
            exit_pending.send(()).unwrap();
            std::future::pending::<wasmtime::Result<()>>().await
        })
    }))
    .unwrap();

    let native_released = Arc::new(AtomicBool::new(false));
    let released_during_cleanup = Arc::clone(&native_released);
    root.add_device_shutdown(DeviceShutdown::new(DeviceKind::Memory, async move {
        let native_result = tokio::time::timeout(Duration::from_secs(2), native_result)
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(native_result.is_err(), "{native_result:?}");
        released_during_cleanup.store(true, Ordering::Release);
        Ok(())
    }))
    .unwrap();
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    child
        .register_loop(Box::new(move |_| {
            Box::pin(async move {
                failed_child.await.unwrap();
                Err(wasmtime::Error::msg("child failed"))
            })
        }))
        .unwrap();
    root.attach_child(child).unwrap();
    let error = root
        .prepare()
        .await
        .unwrap()
        .start()
        .join()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("child failed"), "{error}");
    assert!(native_released.load(Ordering::Acquire));
}

#[tokio::test]
async fn child_failure_stops_native_resources_before_healthy_workers_drop() {
    use crate::component::vmm::teardown::DeviceShutdown;
    use crate::machine::DeviceKind;

    struct DropAfterNativeStop {
        native_stopped: Arc<AtomicBool>,
        dropped_after_stop: Arc<AtomicBool>,
    }

    impl Drop for DropAfterNativeStop {
        fn drop(&mut self) {
            self.dropped_after_stop.store(
                self.native_stopped.load(Ordering::Acquire),
                Ordering::Release,
            );
        }
    }

    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root runtime");
    let native_stopped = Arc::new(AtomicBool::new(false));
    let native_stop = Arc::clone(&native_stopped);
    root.add_device_shutdown(DeviceShutdown::new(DeviceKind::Memory, async move {
        native_stop.store(true, Ordering::Release);
        Ok(())
    }))
    .expect("native teardown");
    root.register_loop(Box::new(|_| {
        Box::pin(async { std::future::pending::<wasmtime::Result<()>>().await })
    }))
    .expect("root loop");

    let dropped_after_stop = Arc::new(AtomicBool::new(false));
    let (healthy_ready, failed_child) = tokio::sync::oneshot::channel();
    let mut healthy = root.new_child(crate::box_runtime::store::RootHost::new());
    let healthy_native_stopped = Arc::clone(&native_stopped);
    let healthy_dropped_after_stop = Arc::clone(&dropped_after_stop);
    healthy
        .register_loop(Box::new(move |_| {
            let guard = DropAfterNativeStop {
                native_stopped: Arc::clone(&healthy_native_stopped),
                dropped_after_stop: Arc::clone(&healthy_dropped_after_stop),
            };
            Box::pin(async move {
                let _guard = guard;
                healthy_ready.send(()).expect("healthy worker starts");
                std::future::pending::<wasmtime::Result<()>>().await
            })
        }))
        .expect("healthy child loop");
    root.attach_child(healthy).expect("healthy child");

    let mut failing = root.new_child(crate::box_runtime::store::RootHost::new());
    failing
        .register_loop(Box::new(move |_| {
            Box::pin(async move {
                failed_child.await.expect("healthy worker starts");
                Err(wasmtime::Error::msg("service worker failed"))
            })
        }))
        .expect("failing child loop");
    root.attach_child(failing).expect("failing child");

    let error = root
        .prepare()
        .await
        .expect("prepared runtime")
        .start()
        .join()
        .await
        .expect_err("service worker fails");
    assert!(error.to_string().contains("service worker failed"));
    assert!(native_stopped.load(Ordering::Acquire));
    assert!(dropped_after_stop.load(Ordering::Acquire));
}

#[tokio::test]
async fn completed_root_stops_child_workers() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root runtime");
    let dropped = Arc::new(AtomicBool::new(false));
    let child_drop = DropFlag(Arc::clone(&dropped));
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    let mut shutdown = root.shutdown.subscribe();
    child
        .register_loop(Box::new(move |_| {
            let drop_flag = child_drop;
            Box::pin(async move {
                let _drop = drop_flag;
                shutdown.changed().await.expect("root shutdown signal");
                Ok(())
            })
        }))
        .expect("child loop");
    root.attach_child(child).expect("attach child");
    root.register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
        .expect("root loop");

    root.prepare()
        .await
        .unwrap()
        .start()
        .join()
        .await
        .expect("root completion");
    wait_for_drop(&dropped).await;
}

#[tokio::test]
async fn root_and_child_stores_make_progress_together() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root runtime");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let completed = Arc::new(AtomicUsize::new(0));
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    let child_barrier = Arc::clone(&barrier);
    let child_completed = Arc::clone(&completed);
    child
        .register_loop(Box::new(move |_| {
            Box::pin(async move {
                child_barrier.wait().await;
                child_completed.fetch_add(1, Ordering::AcqRel);
                Ok(())
            })
        }))
        .expect("child loop");
    root.attach_child(child).expect("attach child");
    let root_completed = Arc::clone(&completed);
    root.register_loop(Box::new(move |_| {
        let barrier = Arc::clone(&barrier);
        let completed = Arc::clone(&root_completed);
        Box::pin(async move {
            barrier.wait().await;
            completed.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    }))
    .expect("root loop");

    tokio::time::timeout(
        Duration::from_secs(1),
        root.prepare().await.unwrap().start().join(),
    )
    .await
    .expect("stores make progress in parallel")
    .expect("runtime completion");
    assert_eq!(completed.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn child_failure_during_shutdown_fails_the_group() {
    let engine = device_engine().expect("engine");
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).expect("root");
    let outcome = root.lifecycle_notifier().subscribe();
    root.register_loop(Box::new(|_| Box::pin(async { Ok(()) })))
        .expect("root loop");
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    let mut shutdown = root.shutdown.subscribe();
    child
        .register_loop(Box::new(move |_| {
            Box::pin(async move {
                shutdown
                    .wait_for(|stopping| *stopping)
                    .await
                    .expect("shutdown");
                Err(wasmtime::Error::msg("child flush failed"))
            })
        }))
        .expect("child loop");
    root.attach_child(child).expect("attach child");
    let error = root
        .prepare()
        .await
        .unwrap()
        .start()
        .join()
        .await
        .expect_err("flush error propagates");
    assert_eq!(error.to_string(), "child flush failed");
    assert_eq!(*outcome.borrow(), Some(Outcome::ComponentFailed));
}

#[tokio::test]
async fn competing_failures_publish_the_primary_error_before_native_cleanup() {
    use crate::component::vmm::teardown::DeviceShutdown;
    use crate::machine::DeviceKind;

    let engine = device_engine().unwrap();
    let mut root = BoxRuntime::new(&engine, BoxHost::new()).unwrap();
    let vmm =
        wasmtime::component::Component::new(&engine, crate::test_fixtures::wasm::VMM).unwrap();
    root.initialize_mmio().unwrap();
    root.initialize_vmm(&vmm).await.unwrap();
    let failure = root.vmm.as_ref().unwrap().failure_sink();
    let outcome = root.lifecycle_notifier().subscribe();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    root.add_device_shutdown(DeviceShutdown::new(DeviceKind::Block, async move {
        entered.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(2)).unwrap();
        Err("cleanup failed".to_owned())
    }))
    .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let child_barrier = Arc::clone(&barrier);
    let mut child = root.new_child(crate::box_runtime::store::RootHost::new());
    child
        .register_loop(Box::new(move |_| {
            Box::pin(async move {
                child_barrier.wait().await;
                Err(wasmtime::Error::msg("child failed"))
            })
        }))
        .unwrap();
    root.attach_child(child).unwrap();
    root.register_loop(Box::new(move |_| {
        Box::pin(async move {
            barrier.wait().await;
            Err(wasmtime::Error::msg("root failed"))
        })
    }))
    .unwrap();

    let running = root.prepare().await.unwrap().start();
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let primary = failure.lock().unwrap().clone().unwrap();
    assert_matches!(primary.as_str(), "root failed" | "child failed");
    assert_eq!(*outcome.borrow(), Some(Outcome::ComponentFailed));
    release.send(()).unwrap();
    assert_eq!(running.join().await.unwrap_err().to_string(), primary);
    assert_eq!(failure.lock().unwrap().as_deref(), Some(primary.as_str()));
}

#[tokio::test]
async fn configured_component_limit_counts_all_memories_and_is_inherited() {
    let engine = device_engine().unwrap();
    let limits = ComponentMemoryLimits::new(16 << 20).unwrap();
    let root = BoxRuntime::new(&engine, BoxHost::with_memory_limits(limits)).unwrap();
    let mut first = root.new_child(crate::box_runtime::store::RootHost::new());
    let mut peer = root.new_child(crate::box_runtime::store::RootHost::new());
    let two_memories = wasmtime::Module::new(&engine, "(module (memory 256) (memory 1))").unwrap();
    let error = wasmtime::Instance::new_async(&mut first.store, &two_memories, &[])
        .await
        .expect_err("combined memory limit");
    assert!(error.to_string().contains("memory"), "{error}");
    let memory = wasmtime::Module::new(&engine, "(module (memory 256))").unwrap();
    wasmtime::Instance::new_async(&mut peer.store, &memory, &[])
        .await
        .unwrap();
    assert!(
        !ResourceLimiter::memory_growing(
            peer.store.data_mut(),
            16 << 20,
            (16 << 20) + 65_536,
            None
        )
        .unwrap()
    );
    drop(first);
    let mut replacement = root.new_child(crate::box_runtime::store::RootHost::new());
    wasmtime::Instance::new_async(&mut replacement.store, &memory, &[])
        .await
        .unwrap();
}

#[test]
fn dropping_a_box_moves_filesystem_resource_cleanup_off_the_caller() {
    use wasmtime_wasi::WasiView;
    struct BlockOnDrop {
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Drop for BlockOnDrop {
        fn drop(&mut self) {
            let _ = self.started.send(());
            let _ = self.release.recv();
        }
    }
    let root = tempfile::tempdir().unwrap();
    let engine = device_engine().unwrap();
    let runtime = BoxRuntime::new(&engine, BoxHost::new()).unwrap();
    let grant = crate::component::share::ShareGrant::new(
        &root.path().canonicalize().unwrap(),
        AccessMode::ReadWrite,
    )
    .unwrap();
    let pool =
        crate::component::share::SharePool::new(crate::component::share::root_handles(&[grant]))
            .unwrap();
    let mut filesystem =
        crate::component::share::ShareHost::new(DeviceContext::new(4096).unwrap(), pool, 0);
    let (started, ready) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    filesystem
        .ctx()
        .table
        .push(BlockOnDrop {
            started,
            release: blocked,
        })
        .unwrap();
    let host = runtime.new_child(filesystem);
    let (dropped, done) = std::sync::mpsc::channel();
    let caller = std::thread::spawn(move || {
        drop(host);
        dropped.send(()).unwrap();
    });
    ready.recv_timeout(Duration::from_secs(3)).unwrap();
    let result = done.recv_timeout(Duration::from_secs(1));
    drop(release);
    caller.join().unwrap();
    result.expect("native resource cleanup must not block the dropping thread");
}

#[tokio::test]
async fn dropping_root_starts_cleanup_without_waiting_for_it_or_the_last_observer() {
    use crate::component::vmm::teardown::DeviceShutdown;
    use crate::machine::DeviceKind;

    let host = BoxHost::new();
    let teardown = host.lifecycle.native_teardown();
    let (entered, started) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    teardown
        .install_device(DeviceShutdown::new(DeviceKind::Block, async move {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        }))
        .unwrap();
    let (dropped, done) = std::sync::mpsc::channel();
    let caller = std::thread::spawn(move || {
        drop(host);
        dropped.send(()).unwrap();
    });
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    let result = done.recv_timeout(Duration::from_secs(1));
    release.send(()).unwrap();
    caller.join().unwrap();
    result.expect("root retirement must not wait for native cleanup");
    teardown.wait_until_finished().await.unwrap();
}
