# Remaining work

For each item, record the result that demonstrates the behavior. Run VM tests
on the native host for each hypervisor under test.

## Filesystem and I/O correctness

- [ ] **Define when changes to shared files become visible.** Shares send no
  change notifications from the host to the guest. The guest can cache names,
  missing names and attributes for up to one second. Specify how caching and writeback affect
  open files, directory listings and memory mappings when the host or another
  box renames, truncates or syncs a file. Verify the behavior in share
  component tests and native VM tests. [Share component](../components/share)

- [ ] **Test concurrent access to mounts.** Extend the single-guest Git,
  atomic save, executable and memory mapping tests in
  [boot.rs](../crates/terra/tests/boot.rs) to include writes by the host and
  other boxes. The native acceptance run on 2026-09-13 covered host file
  replacement, guest truncation, visibility of new and deleted files, read-only
  access and stopping one box while another used the share. Add I/O failures
  (including `ENOSPC`), queue saturation, cancellation, reset and shutdown.

- [ ] **Test durability and recovery.** Stall or fill each device's queues,
  delay or fail I/O, and cancel, reset or shut down the device. Verify that
  other devices and boxes keep working. Test recovery after power loss
  separately from recovery after a successful `fsync` or `sync`. Extend the
  [worker tests](../crates/terra-runtime/tests/integration) and run native tests
  where the result depends on the hypervisor.

## Time and performance

- [ ] **Check guest time and entropy on each backend.** Measure the initial
  clock offset, drift correction and clock jumps, including across suspend
  and resume. Define Windows time zone behavior and test TZif files and
  daylight saving transitions. Check that the kernel and backend provide
  enough entropy before lifecycle commands, TLS or key generation begin.
  The [runtime](../crates/terra-runtime/src/component/agent/host.rs) sends
  `HostState` after the boot plan. The [agent component](../components/agent)
  sends `AgentCommand::SyncClock` for subsequent corrections. See the
  [control protocol](../crates/terra-protocol/src/control.rs).

- [ ] **Measure performance against the base commit.** Run both binaries
  under the same conditions with Git, builds, parallel CPU work, concurrent
  network traffic, storage I/O and multiple boxes. Measure setup time, time
  to readiness, throughput, tail latency at the console, CPU use, resident
  memory, MMIO and KVM exit costs, and shutdown time. Investigate mount
  throughput regressions and intermittent failures in the hook that checks
  the CPU count if they recur. Extend the benchmark drivers.
  [VM benchmarks](../scripts/bench/bench-vmm.py),
  [network benchmarks](../scripts/bench/bench-network.py)

## Containment and sustained operation

- [ ] **Enforce resource limits per box.** Cover CPU, native memory,
  persistent disk space, bandwidth and connections. Test that exhausting a
  limit leaves other boxes unaffected. Document which limits the
  [runtime](../crates/terra-runtime/src/box_runtime.rs) enforces (including
  component memory, disk extents and log sizes) and which OS controls
  operators need for hard limits on worker and kernel memory.

- [ ] **Define how to revoke access and recover from crashes.** Test revoking
  network, mount and service access with open connections and file handles.
  Specify restart behavior, bounded retry delays and host audit events that
  omit secrets and handle guest output as untrusted. Add a dedicated broker
  only if restricting destinations cannot constrain an approved operation.

- [ ] **Resolve unproved boundary gates.** Prove or document the reason for
  trusting each gate marked `unproved` in the
  [gate inventory](../scripts/checks/boundary-gates.json). Then set
  `ALLOWS_UNPROVED = False` in the
  [checker](../scripts/checks/check-boundary-gates.py) so `make kani` rejects
  new unproved gates.

- [ ] **Validate isolation under stress.** Extend the
  [fuzz targets](../fuzz/fuzz_targets) to native imports and control input.
  Prove that RAM, files, network access, control channels and resources stay
  isolated between boxes during reset and teardown. On each backend, exhaust
  resources across multiple boxes and run stress tests for several days.
  Test runtime and guest kernel updates and restarts for long-lived boxes.
  Record commands, artifact hashes and host results for each native run.
  Commission an independent review of grant enforcement and add regression
  tests for the findings.

## Deferred work

Require a concrete need and an acceptance plan before adding shared component
memory or rings, GPU acceleration, PCI/MSI-X, DAX, snapshots, whole-box Wasm
metering or memory reclamation under host pressure. Use private guest disks
when a workload needs full Linux filesystem semantics.
