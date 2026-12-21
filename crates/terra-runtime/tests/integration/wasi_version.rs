use crate::support;

use terra_runtime::component::share::{ShareHost, share_component_linker};
use terra_runtime::engine::device_engine;
use wasmtime::component::Component;

const WASI_FILESYSTEM: &[u8] = b"wasi:filesystem";
const TERRA_HOST: &[u8] = b"terra:share/host@0.1.0";

#[test]
fn share_component_links_without_wasi_filesystem_authority() {
    let engine = device_engine().expect("device engine");
    let linker = share_component_linker::<ShareHost>(&engine).expect("share linker");
    let component = support::artifacts::wasm::SHARE;
    assert!(
        !component
            .windows(WASI_FILESYSTEM.len())
            .any(|bytes| bytes == WASI_FILESYSTEM),
        "share component must not import WASI filesystem authority"
    );
    assert!(
        component
            .windows(TERRA_HOST.len())
            .any(|bytes| bytes == TERRA_HOST),
        "share component imports terra:share/host@0.1.0"
    );
    let component = Component::new(&engine, component).expect("share component compiles");
    assert!(
        linker.instantiate_pre(&component).is_ok(),
        "share host linker instantiates the share component"
    );
}
