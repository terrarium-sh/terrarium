# Terrarium sandbox

This box runs Alpine Linux in an isolated microVM.

- You run as {who}.
- {rootfs}
- Only the `workload.mounts` listed below are shared with the host.
- The box filters outbound traffic. Check the [network policy](#network) if
  a destination is unreachable.

## Workload

The command configured for this box is

`{cmd}`

## Resolved workload configuration

```yaml
{yaml}```

- `hw` sets the box's resources. `rootfs_mib` caps the root filesystem size, and
  `rootfs_readonly: true` makes the root disk image read-only.
- `workload.mounts` are host directories shared with the guest. Each entry
  uses `HOST:GUEST:MODE`. The host and guest paths show the same files, and a
  `:ro` mount rejects guest writes.
- `workload.on_start` runs before your workload, `workload.pre_stop` runs on an
  orderly stop, and `workload.daemons` are background commands started with the
  workload.
- `volumes` are ext4 images of `size_mib` MiB, mounted at their `guest` paths.
  A `lifetime: box` volume keeps its data across restarts. A `lifetime: setup`
  volume does too, until the box is set up again. A `lifetime: boot` volume
  starts empty at every boot. A volume with `rootfs_overlay: true` holds writes
  to a read-only root filesystem for one boot.
- `env` shows variable names from the recipe with redacted values. Your
  environment contains the values and any variables loaded from `env_file`.
- `workload.sudo` lists the commands an unprivileged user can run as root with
  `doas` or `sudo`.

## Network

The egress policy is {egress}.

- {network_mode}
- Localhost, Unix sockets and guest-local routes stay inside the VM. To reach
  a service on the host's loopback interface, add an `allow` rule for
  `HOST_LOOPBACK` or for a `hosts` record with `addr: HOST_LOOPBACK`.
- Private, link-local and cloud metadata address ranges require explicit
  `allow` rules. So do addresses collected from host interfaces at VM startup,
  even if those addresses are public.
- With `mode: allowlist`, only destinations covered by `allow` are reachable.
  The resolver answers only for names covered by `allow` or listed in `hosts`.
  An empty allowlist blocks outbound connections and external DNS queries.
- With `mode: unrestricted-public`, public destinations are reachable, including
  public addresses on a LAN. The host interface addresses still require an
  explicit rule. Filtering uses the destination address, so a public NAT
  address that forwards to the host may be reachable.
- A `hosts` record pins a name's address. Reaching that address still depends
  on the egress policy.
