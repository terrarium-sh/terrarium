# Guest kernel

The build applies `patches/*.patch` in filename order to the pinned Linux
source, then copies `overlay/` into the source tree. Edit Terra's socket
adapter in [overlay/net/terra/socket.c](overlay/net/terra/socket.c). Keep
changes to upstream files in `patches/`.

From the repository root, run `make kernel` to build for the configured
architecture. `make kernel-export` bundles the kernel, resolved configuration,
and build input fingerprint in `build/terra-kernel-<arch>.tar.gz` and writes a
companion checksum. The fingerprint covers the source pin, configuration,
patches, overlay, and build recipe. Run
`python3 -B scripts/kernel/test-kernel-vsock.py` to check the socket adapter and
transport harness.

The first external UDP `connect` or send opens a vsock stream and waits for the
opening handshake. A send that opens the stream waits even with `MSG_DONTWAIT`.
