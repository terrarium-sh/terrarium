# Interrupt controller component

`terra-interrupt-controller-component` models the x86 IOAPIC for hypervisors
that have none: its registers and edge-triggered pins. Pulsing a pin returns
the interrupt that the guest routed it to, for native code to validate and
inject.

The component exports controller operations without host imports. See
[lib.rs](src/lib.rs), [interrupt-controller.wit](wit/interrupt-controller.wit),
and the [authority inventory](../../docs/component-authority.md).
