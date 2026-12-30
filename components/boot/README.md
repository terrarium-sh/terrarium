# Boot component

`terra-boot-component` plans the kernel entry point, kernel segments, and boot
data for an x86 or Arm guest. The host passes the machine configuration,
kernel prefix, kernel size, and kernel command line to the component's
`stage` export. It validates the returned plan before copying the kernel
segments and boot data into guest RAM.

See [the boot implementation](src/boot.rs), [the component entry point](src/lib.rs),
[boot.wit](wit/boot.wit), and the [authority inventory](../../docs/component-authority.md).
