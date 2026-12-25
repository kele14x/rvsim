# TODO

## Completed: virtio-net with a host-only backend

- [x] Add a virtio-net device using the shared virtio-MMIO transport and Linux's standard virtio-net driver.
- [x] Implement the TX virtqueue: on notification, read Ethernet frames from guest RAM, hand them to the backend, and complete used descriptors.
- [x] Implement the RX virtqueue: write incoming frames into guest-provided buffers, complete used descriptors, and raise a virtual interrupt unless notifications are suppressed.
- [x] Add an in-process Ethernet peer that answers ARP and ICMP echo requests. No packets leave the simulator.
- [x] Add `make net-smoke` to boot Linux, bring up `eth0` with a static IP, and verify ARP and ping against the simulated peer without host root privileges or external network access.

Virtqueue notifications trigger device work; DMA here means reading and writing guest RAM, not directly accessing the host network. See the [smoke test instructions](README.md#isolated-virtio-net-smoke-test).

## Later

- [ ] Consider TAP or user-space NAT backends without changing the guest driver.
- [ ] Add port forwarding after the host-only networking milestone is reliable.
