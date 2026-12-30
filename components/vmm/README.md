# VMM component

`terra-vmm-component` resumes host-provided vCPUs, handles exits such as x86
port I/O, and reports the event that ended the VM run. The host handles MMIO
exits and routes requests to devices.

The host provides VM and vCPU resources and a lifecycle interface for
receiving events and requesting shutdown. See [lib.rs](src/lib.rs),
[machine.rs](src/machine.rs), [lifecycle.rs](src/lifecycle.rs), and the
[authority inventory](../../docs/component-authority.md).
