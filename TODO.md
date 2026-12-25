# TODO

## Next: virtio-net with a host-only backend

- [ ] Add a virtio-net device using the existing virtio-MMIO infrastructure and Linux's standard virtio-net driver.
- [ ] Implement the TX virtqueue: on notification, read Ethernet frames from guest RAM, hand them to the backend, and complete used descriptors.
- [ ] Implement the RX virtqueue: write incoming frames into guest-provided buffers, complete used descriptors, and raise a virtual interrupt unless notifications are suppressed.
- [ ] Add an in-process Ethernet peer that answers ARP and ICMP echo requests. No packets leave the simulator.
- [ ] Add an automated test-harness smoke check that boots Linux, brings up `eth0` with a static IP, and pings the simulated peer, exercising both transmit and receive without root or external network access.

Virtqueue notifications trigger device work; DMA here means reading and writing guest RAM, not directly accessing the host network.

## Later

- [ ] Consider TAP or user-space NAT backends without changing the guest driver.
- [ ] Add port forwarding after the host-only networking milestone is reliable.
