# Interrupt controller component

`terra-interrupt-controller-component` implements x86 IOAPIC registers and
edge-triggered pins for hypervisors that lack an IOAPIC. Pulsing a pin returns
the interrupt configured by the guest. The host validates and injects it.

The component exports controller operations without host imports. See
[lib.rs](src/lib.rs), [interrupt-controller.wit](wit/interrupt-controller.wit),
and the [authority inventory](../../docs/component-authority.md).
