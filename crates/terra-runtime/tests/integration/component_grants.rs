use crate::support;
use std::assert_matches;

use terra_runtime::component::agent::{AgentHost, agent_component_linker};
use terra_runtime::component::block::{BlockHost, block_component_linker};
use terra_runtime::component::context::DeviceContext;
use terra_runtime::component::mem::mem_component_linker;
use terra_runtime::component::share::{ShareHost, share_component_linker};
use terra_runtime::component::vmm::vmm_component_linker;
use terra_runtime::component::vsock::vsock_component_linker;
use terra_runtime::engine::device_engine;
use wasmtime::component::{Component, Linker};

fn build_resource_probe(engine: &wasmtime::Engine, interface: &str, resource: &str) -> Component {
    Component::new(
        engine,
        format!(
            r#"
        (component
            (import "{interface}" (instance $api (export "{resource}" (type (sub resource)))))
            (alias export $api "{resource}" (type $resource))
            (export "resource" (type $resource))
            (core func $drop (canon resource.drop $resource))
            (func (export "drop") (param "value" (own $resource))
                (canon lift (core func $drop))))
    "#
        ),
    )
    .expect("resource import probe compiles")
}

fn build_function_probe(
    engine: &wasmtime::Engine,
    interface: &str,
    function: &str,
    signature: &str,
) -> Component {
    Component::new(
        engine,
        format!(
            r#"(component
                (import "{interface}" (instance (export "{function}" (func {signature}))))
            )"#
        ),
    )
    .expect("function import probe compiles")
}

fn accepts<T: 'static>(linker: &Linker<T>, probe: &Component) -> bool {
    linker.instantiate_pre(probe).is_ok()
}

/// `empty` is the linker boot and the interrupt controller get.
fn find_linkers_accepting(engine: &wasmtime::Engine, probe: &Component) -> Vec<&'static str> {
    [
        (
            "block",
            accepts(
                &block_component_linker::<BlockHost>(engine).expect("block linker"),
                probe,
            ),
        ),
        (
            "share",
            accepts(
                &share_component_linker::<ShareHost>(engine).expect("share linker"),
                probe,
            ),
        ),
        (
            "mem",
            accepts(
                &mem_component_linker::<DeviceContext>(engine).expect("memory linker"),
                probe,
            ),
        ),
        (
            "agent",
            accepts(
                &agent_component_linker::<AgentHost>(engine).expect("agent linker"),
                probe,
            ),
        ),
        (
            "vsock",
            accepts(
                &vsock_component_linker(engine).expect("vsock linker"),
                probe,
            ),
        ),
        (
            "vmm",
            accepts(&vmm_component_linker(engine).expect("VMM linker"), probe),
        ),
        ("empty", accepts(&Linker::<()>::new(engine), probe)),
    ]
    .into_iter()
    .filter_map(|(name, accepted)| accepted.then_some(name))
    .collect()
}

const NO_LINKER: [&str; 0] = [];

fn assert_unlinked<T: 'static>(linker: &Linker<T>, probe: &Component, import: &str) {
    assert!(!accepts(linker, probe), "{import} must not be linked");
}

fn assert_unused_clock_functions<T: 'static>(linker: &Linker<T>, engine: &wasmtime::Engine) {
    let clock = "wasi:clocks/monotonic-clock@0.3.1";
    for (function, signature) in [
        ("get-resolution", "(result u64)"),
        ("wait-until", "(param \"when\" u64)"),
    ] {
        let probe = build_function_probe(engine, clock, function, signature);
        assert_unlinked(linker, &probe, function);
    }
}

fn assert_system_clock_now_denied<T: 'static>(linker: &Linker<T>, engine: &wasmtime::Engine) {
    let component = Component::new(
        engine,
        r#"(component
            (type $api (instance
                (type (record (field "seconds" s64) (field "nanoseconds" u32)))
                (export "instant" (type (eq 0)))
                (type (func (result 1)))
                (export "now" (func (type 2)))))
            (import "wasi:clocks/system-clock@0.3.1" (instance $api (type $api))))"#,
    )
    .expect("system clock probe compiles");
    assert_unlinked(linker, &component, "wasi:clocks/system-clock.now");
}

#[test]
fn clock_linkers_exclude_unused_methods() {
    let engine = device_engine().expect("device engine");
    let share = share_component_linker::<ShareHost>(&engine).expect("share linker");
    let frontend = vsock_component_linker(&engine).expect("vsock linker");
    let agent = agent_component_linker::<AgentHost>(&engine).expect("agent linker");
    assert_unused_clock_functions(&share, &engine);
    assert_unused_clock_functions(&frontend, &engine);
    assert_unused_clock_functions(&agent, &engine);
    let now = build_function_probe(
        &engine,
        "wasi:clocks/monotonic-clock@0.3.1",
        "now",
        "(result u64)",
    );
    assert_unlinked(&frontend, &now, "wasi:clocks/monotonic-clock.now");
    assert_system_clock_now_denied(&share, &engine);
    assert_system_clock_now_denied(&frontend, &engine);
}

fn assert_ram_import_denied<T: 'static>(linker: &Linker<T>, engine: &wasmtime::Engine) {
    let component = Component::new(
        engine,
        r#"
        (component
            (type $memory (instance (export "address-limit" (func (result u64)))))
            (import "terra:host/memory@0.1.0" (instance $memory (type $memory))))
        "#,
    )
    .expect("RAM import probe compiles");
    assert!(
        linker.instantiate_pre(&component).is_err(),
        "component gets no guest RAM import"
    );
}

#[test]
fn wasi_filesystem_and_socket_resources_are_device_specific() {
    let engine = device_engine().expect("device engine");
    for (interface, resource) in [
        ("wasi:filesystem/types@0.3.1", "descriptor"),
        ("wasi:sockets/types@0.3.1", "tcp-socket"),
        ("wasi:sockets/types@0.3.1", "udp-socket"),
    ] {
        let probe = build_resource_probe(&engine, interface, resource);
        assert_eq!(
            find_linkers_accepting(&engine, &probe),
            NO_LINKER,
            "{interface}.{resource}"
        );
    }
}

#[test]
fn the_broker_is_exclusive_to_vsock_frontend() {
    let engine = device_engine().expect("device engine");
    let stream = "terra:network/byte-stream@0.1.0";
    let probe = build_resource_probe(&engine, stream, "guest-stream");
    assert_eq!(
        find_linkers_accepting(&engine, &probe),
        ["vsock"],
        "{stream}"
    );
    let broker = "terra:network/broker@0.1.0";
    let probe = build_function_probe(&engine, broker, "closed", "(result (future))");
    assert_eq!(
        find_linkers_accepting(&engine, &probe),
        ["vsock"],
        "{broker}"
    );
}

#[test]
fn terra_share_resources_are_exclusive_to_share() {
    let engine = device_engine().expect("device engine");
    let interface = "terra:share/host@0.1.0";
    for resource in ["descriptor", "opened"] {
        let probe = build_resource_probe(&engine, interface, resource);
        assert_eq!(
            find_linkers_accepting(&engine, &probe),
            ["share"],
            "{interface}.{resource}"
        );
    }
    // Old WASI filesystem imports are denied everywhere, including share.
    for interface in [
        "wasi:filesystem/types@0.3.1",
        "wasi:filesystem/preopens@0.3.1",
    ] {
        for probe in [
            build_resource_probe(&engine, interface, "descriptor"),
            build_function_probe(&engine, interface, "get-directories", "(result (list u32))"),
        ] {
            assert_eq!(
                find_linkers_accepting(&engine, &probe),
                NO_LINKER,
                "{interface}"
            );
        }
    }
}

#[test]
fn host_service_clients_are_exclusive_to_agent() {
    let engine = device_engine().expect("device engine");
    let interface = "terra:agent/host-service@0.1.0";
    let probe = build_resource_probe(&engine, interface, "client");
    assert_eq!(
        find_linkers_accepting(&engine, &probe),
        ["agent"],
        "{interface}"
    );
}

const DEVICE_COMPONENTS: [(&str, &[u8]); 5] = [
    ("block", support::artifacts::wasm::BLOCK),
    ("share", support::artifacts::wasm::SHARE),
    ("mem", support::artifacts::wasm::MEM),
    ("agent", support::artifacts::wasm::AGENT),
    ("vsock", support::artifacts::wasm::VSOCK),
];

#[test]
fn component_linkers_exclude_ungranted_interfaces() {
    let engine = device_engine().expect("device engine");
    for (name, bytes) in DEVICE_COMPONENTS {
        let component = Component::new(&engine, bytes).expect("component compiles");
        assert_eq!(
            find_linkers_accepting(&engine, &component),
            [name],
            "{name} component"
        );
    }
}

#[test]
fn service_components_receive_no_host_resources() {
    let engine = device_engine().expect("device engine");
    let linker = Linker::<()>::new(&engine);
    for (name, bytes) in [
        ("boot", support::artifacts::wasm::BOOT),
        (
            "interrupt controller",
            support::artifacts::wasm::INTERRUPT_CONTROLLER,
        ),
    ] {
        let component = Component::new(&engine, bytes).expect("service component compiles");
        if name == "boot" {
            assert!(component.component_type().imports(&engine).next().is_none());
        }
        linker
            .instantiate_pre(&component)
            .map_err(|error| format!("{name} requested host authority: {error:#}"))
            .expect("service links without host authority");
    }

    assert_ram_import_denied(&linker, &engine);
}

#[test]
fn only_vmm_receives_virtual_machine_and_vcpu_resources() {
    let engine = device_engine().expect("device engine");
    for (interface, resource) in [
        ("terra:vmm/virtualization@0.1.0", "vm"),
        ("terra:vmm/platform@0.1.0", "vcpu"),
    ] {
        let probe = build_resource_probe(&engine, interface, resource);
        assert_eq!(
            find_linkers_accepting(&engine, &probe),
            ["vmm"],
            "{interface}.{resource}"
        );
    }
}

#[test]
fn no_component_receives_random_authority() {
    use terra_runtime::box_runtime::StoreState;

    let engine = device_engine().expect("device engine");
    let shared_agent =
        agent_component_linker::<StoreState<AgentHost>>(&engine).expect("shared agent linker");
    for (interface, function, result) in [
        ("random", "get-random-u64", "u64"),
        ("random", "get-random-bytes", "(list u8)"),
        ("insecure", "get-insecure-random-u64", "u64"),
        ("insecure-seed", "get-insecure-seed", "(tuple u64 u64)"),
    ] {
        let interface = format!("wasi:random/{interface}@0.3.1");
        let probe =
            build_function_probe(&engine, &interface, function, &format!("(result {result})"));
        assert_eq!(
            find_linkers_accepting(&engine, &probe),
            NO_LINKER,
            "{interface}.{function}"
        );
        assert_unlinked(&shared_agent, &probe, &interface);
    }
    for (name, bytes) in DEVICE_COMPONENTS {
        let component = Component::new(&engine, bytes).expect("component compiles");
        assert_eq!(
            accepts(&shared_agent, &component),
            name == "agent",
            "shared agent linker, {name} component"
        );
    }
    for (interface, resource) in [
        ("wasi:filesystem/types@0.3.1", "descriptor"),
        ("wasi:sockets/types@0.3.1", "tcp-socket"),
        ("wasi:sockets/types@0.3.1", "udp-socket"),
    ] {
        let probe = build_resource_probe(&engine, interface, resource);
        assert_unlinked(&shared_agent, &probe, interface);
    }
}

#[test]
fn device_cli_context_has_no_host_data_or_terminal_streams() {
    use wasmtime_wasi::{
        cli::WasiCliView,
        p3::bindings::cli::{
            environment::Host as EnvironmentHost, terminal_stderr::Host as TerminalStderrHost,
            terminal_stdin::Host as TerminalStdinHost, terminal_stdout::Host as TerminalStdoutHost,
        },
    };

    let mut device = DeviceContext::new(4096).expect("device host");
    let mut cli = WasiCliView::cli(&mut device);
    assert_eq!(
        EnvironmentHost::get_environment(&mut cli).expect("environment"),
        [] as [(std::string::String, std::string::String); 0]
    );
    assert_eq!(
        EnvironmentHost::get_arguments(&mut cli).expect("arguments"),
        [] as [std::string::String; 0]
    );
    assert_eq!(
        EnvironmentHost::get_initial_cwd(&mut cli).expect("initial directory"),
        None
    );
    assert!(
        TerminalStdinHost::get_terminal_stdin(&mut cli)
            .expect("terminal stdin")
            .is_none()
    );
    assert!(
        TerminalStdoutHost::get_terminal_stdout(&mut cli)
            .expect("terminal stdout")
            .is_none()
    );
    assert!(
        TerminalStderrHost::get_terminal_stderr(&mut cli)
            .expect("terminal stderr")
            .is_none()
    );
}

#[test]
fn runtime_vmm_cannot_import_boot_resources_or_vm_memory_methods() {
    let engine = device_engine().expect("engine");
    let linker = vmm_component_linker(&engine).expect("VMM linker");
    let kernel_image =
        build_resource_probe(&engine, "terra:vmm/virtualization@0.1.0", "kernel-image");
    assert_unlinked(&linker, &kernel_image, "kernel-image");
    for (method, parameters, result) in [
        (
            "read-ram",
            "(param \"address\" u64) (param \"length\" u32)",
            "(result (result (list u8) (error $error)))",
        ),
        (
            "write-ram",
            "(param \"address\" u64) (param \"bytes\" (list u8))",
            "(result (result (error $error)))",
        ),
        (
            "finish-boot",
            "(param \"entry\" u64) (param \"boot-argument\" u64)",
            "(result (result (error $error)))",
        ),
        ("start-vcpus", "", "(result (result (error $error)))"),
    ] {
        let component = Component::new(
            &engine,
            format!(
                r#"
            (component
                (import "terra:vmm/virtualization@0.1.0" (instance
                    (export "vm" (type $vm (sub resource)))
                    (type $error-type (enum "unavailable"))
                    (export "error" (type $error (eq $error-type)))
                    (export "[method]vm.{method}" (func
                        (param "self" (borrow $vm)) {parameters} {result})))))
        "#
            ),
        )
        .expect("old VM method probe compiles");
        assert!(
            linker.instantiate_pre(&component).is_err(),
            "runtime exposed {method}"
        );
    }
}

#[test]
fn agent_has_no_guest_memory_or_interrupt_authority() {
    let engine = device_engine().expect("device engine");
    let agent = agent_component_linker::<AgentHost>(&engine).expect("agent linker");
    assert_ram_import_denied(&agent, &engine);
    let raise = build_function_probe(&engine, "terra:host/interrupt@0.1.0", "raise", "");
    assert_unlinked(&agent, &raise, "terra:host/interrupt.raise");
}

#[test]
fn vsock_frontend_has_no_agent_service_or_role_stream_functions() {
    let engine = device_engine().expect("device engine");
    let frontend = vsock_component_linker(&engine).expect("vsock linker");
    for (function, result) in [("plan", "(list u8)"), ("stop", "(stream u8)")] {
        let probe = build_function_probe(
            &engine,
            "terra:agent/host-service@0.1.0",
            function,
            &format!("(result {result})"),
        );
        assert_unlinked(&frontend, &probe, function);
    }
    let accept = build_function_probe(
        &engine,
        "terra:vsock/role-stream@0.1.0",
        "accept",
        "async (param \"output\" (stream u8)) (result (option (stream u8)))",
    );
    assert_unlinked(&frontend, &accept, "terra:vsock/role-stream.accept");
}

#[test]
fn agent_and_frontend_exports_match_their_single_setup_flow() {
    use wasmtime::component::types::ComponentItem;

    let engine = device_engine().expect("device engine");
    for (bytes, interface_name, expected) in [
        (
            support::artifacts::wasm::AGENT,
            "terra:agent/api@0.1.0",
            &[("close", true), ("events", true)][..],
        ),
        (
            support::artifacts::wasm::VSOCK,
            "terra:vsock-frontend/api@0.1.0",
            &[("configure-device", false), ("run", true)][..],
        ),
    ] {
        let component = Component::new(&engine, bytes).expect("component compiles");
        let component_type = component.component_type();
        let interface = component_type
            .get_export(&engine, interface_name)
            .expect("API export");
        assert_matches!(&interface.ty, ComponentItem::ComponentInstance(_));
        if let ComponentItem::ComponentInstance(interface) = interface.ty {
            let mut functions = Vec::new();
            for (name, export) in interface.exports(&engine) {
                if let ComponentItem::ComponentFunc(function) = export.ty {
                    functions.push((name, function.async_()));
                    if name == "configure-device" {
                        let parameters = function.params().collect::<Vec<_>>();
                        assert_eq!(parameters.len(), 1);
                        assert_eq!(parameters[0].0, "published-ports");
                        assert_matches!(
                            parameters[0].1,
                            wasmtime::component::types::Type::Option(_)
                        );
                    }
                }
            }
            functions.sort_unstable();
            assert_eq!(functions, expected);
        }
        assert!(
            component_type
                .get_export(&engine, "terra:network/api@0.1.0")
                .is_none()
        );
    }
}
