# Vendored sources

Initialize the submodules before building from a Git checkout.

```sh
git submodule update --init --recursive
```

## bubblewrap

[`bubblewrap`](bubblewrap) is a Git submodule pinned to upstream v0.13.1.
Linux builds compile the embedded launcher directly from this checkout with
static libcap and the Zig musl toolchain.

Update the submodule pointer and its `BUBBLEWRAP_VERSION` and `BUBBLEWRAP_COMMIT`
pins together. Run `make check-bubblewrap` to verify the version and checkout
commit. `make source-dist` includes the full submodule source tree so the
extracted releases can build without Git metadata. See [pins.mk](../pins.mk).

## Downloaded sources

The build scripts download pinned kernel and filesystem inputs and verify
their SHA-256 checksums. The kernel build applies Terra's patches and
configuration and packages `vmlinux` for embedding. The
`scripts/toolchain/zig-musl-*` wrappers use Zig as the musl C toolchain.

To update Linux, change `KERNEL_VERSION` and `KERNEL_SHA256` in `pins.mk` and
check that `KERNEL_URL` points to the pinned tarball. Run `make guest-assets`
to rebuild the images and check the resolved kernel configuration. Then run
`make verify`. On a host with `/dev/kvm`, run `make test-component-boot` and
`make test-component-vmm`.
