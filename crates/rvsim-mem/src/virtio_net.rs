use std::collections::VecDeque;

use rvsim_core::trap::Trap;

use crate::flat::FlatMemory;
use crate::virtio_mmio::{Descriptor, Transport, VERSION_1};

pub const VIRTIO_NET_BASE: u32 = 0x1000_2000;
pub const VIRTIO_NET_SIZE: u32 = 0x1000;
pub const VIRTIO_NET_IRQ: u32 = 2;

const MAC_FEATURE: u64 = 1 << 5;
const FEATURES: u64 = VERSION_1 | MAC_FEATURE;
const RX: usize = 0;
const TX: usize = 1;
const MAX_PENDING: usize = 128;
// Modern virtio-net includes num_buffers even without mergeable RX buffers.
const NET_HEADER: usize = 12;
const ETH_HEADER: usize = 14;
const MAX_FRAME: usize = ETH_HEADER + 1500;
const GUEST_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
const PEER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const PEER_IP: [u8; 4] = [192, 0, 2, 1];
const BROADCAST: [u8; 6] = [255; 6];

#[derive(Default)]
pub struct VirtioNet {
    transport: Transport<2>,
    pending: VecDeque<Vec<u8>>,
}

impl VirtioNet {
    pub fn interrupt_pending(&self) -> bool {
        self.transport.interrupt != 0
    }

    pub fn read32(&self, offset: u32) -> Result<u32, Trap> {
        match offset {
            0x100 => Ok(u32::from_le_bytes(GUEST_MAC[..4].try_into().unwrap())),
            0x104 => Ok(u32::from(u16::from_le_bytes(
                GUEST_MAC[4..].try_into().unwrap(),
            ))),
            _ => self.transport.read32(offset, 1, FEATURES),
        }
    }

    pub fn read8(&self, offset: u32) -> Result<u8, Trap> {
        if !(0x100..0x108).contains(&offset) {
            return Err(Trap::LoadAccessFault);
        }
        Ok((self.read32(offset & !3)? >> ((offset & 3) * 8)) as u8)
    }

    pub fn read16(&self, offset: u32) -> Result<u16, Trap> {
        if offset & 1 != 0 || !(0x100..0x108).contains(&offset) {
            return Err(Trap::LoadAccessFault);
        }
        Ok((self.read32(offset & !3)? >> ((offset & 3) * 8)) as u16)
    }

    pub fn write32(&mut self, offset: u32, value: u32, ram: &mut FlatMemory) -> Result<(), Trap> {
        if let Some(queue) = self.transport.write32(offset, value, FEATURES)? {
            if self.process(queue, ram).is_err() {
                self.transport.needs_reset();
            }
        } else if offset == 0x070 && value == 0 {
            self.pending.clear();
        }
        Ok(())
    }

    fn process(&mut self, queue: usize, ram: &mut FlatMemory) -> Result<(), Trap> {
        if queue == TX {
            self.transport
                .process_queue(TX, ram, usize::MAX, |ram, chain| {
                    let reply = transmit(ram, chain)?;
                    if self.pending.len() < MAX_PENDING {
                        self.pending.extend(reply);
                    }
                    Ok(0)
                })?;
        }
        if !self.pending.is_empty() && self.transport.queues[RX].ready {
            self.transport
                .process_queue(RX, ram, self.pending.len(), |ram, chain| {
                    let reply = self.pending.pop_front().unwrap();
                    receive(ram, chain, &reply)
                })?;
        }
        Ok(())
    }
}

fn transmit(ram: &FlatMemory, chain: &[Descriptor]) -> Result<Option<Vec<u8>>, Trap> {
    if chain.iter().any(|d| d.flags & 2 != 0) {
        return Err(Trap::LoadAccessFault);
    }
    let len: u64 = chain.iter().map(|d| u64::from(d.len)).sum();
    let mut packet = [0u8; NET_HEADER + MAX_FRAME];
    if !(NET_HEADER as u64..=packet.len() as u64).contains(&len) {
        return Ok(None);
    }
    let mut offset = 0;
    for d in chain {
        let end = offset + d.len as usize;
        packet[offset..end].copy_from_slice(ram.slice(d.addr, d.len as usize)?);
        offset = end;
    }
    if packet[..2] != [0, 0] {
        return Ok(None);
    }
    Ok(peer_reply(&packet[NET_HEADER..offset]))
}

fn receive(ram: &mut FlatMemory, chain: &[Descriptor], reply: &[u8]) -> Result<u32, Trap> {
    if chain.iter().any(|d| d.flags & 2 == 0) {
        return Err(Trap::StoreAccessFault);
    }
    let capacity: u64 = chain.iter().map(|d| u64::from(d.len)).sum();
    if capacity < reply.len() as u64 {
        return Ok(0);
    }
    let mut remaining = reply;
    for d in chain {
        let (data, rest) = remaining.split_at(remaining.len().min(d.len as usize));
        ram.load(d.addr, data)?;
        remaining = rest;
        if remaining.is_empty() {
            break;
        }
    }
    Ok(reply.len() as u32)
}

fn peer_reply(frame: &[u8]) -> Option<Vec<u8>> {
    let (eth, payload) = frame.split_at_checked(ETH_HEADER)?;
    match eth[12..14] {
        [0x08, 0x06] if eth[..6] == BROADCAST || eth[..6] == PEER_MAC => {
            let arp = payload.get(..28)?;
            if arp[..8] != [0, 1, 0x08, 0, 6, 4, 0, 1]
                || arp[8..14] != eth[6..12]
                || arp[24..28] != PEER_IP
            {
                return None;
            }
            let mut reply = reply_frame(eth, arp);
            let arp = &mut reply[NET_HEADER + ETH_HEADER..];
            arp[7] = 2;
            arp.copy_within(8..18, 18);
            arp[8..14].copy_from_slice(&PEER_MAC);
            arp[14..18].copy_from_slice(&PEER_IP);
            Some(reply)
        }
        [0x08, 0x00] if eth[..6] == PEER_MAC => {
            let ip = payload.get(..20)?;
            let len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
            let fragments = u16::from_be_bytes([ip[6], ip[7]]);
            if ip[0] != 0x45
                || fragments & !0x4000 != 0
                || ip[9] != 1
                || ip[16..20] != PEER_IP
                || checksum(ip) != 0
            {
                return None;
            }
            let icmp = payload.get(20..len)?;
            if icmp.len() < 8 || icmp[..2] != [8, 0] || checksum(icmp) != 0 {
                return None;
            }
            let mut reply = reply_frame(eth, &payload[..len]);
            let (ip, icmp) = reply[NET_HEADER + ETH_HEADER..].split_at_mut(20);
            ip.copy_within(12..16, 16);
            ip[12..16].copy_from_slice(&PEER_IP);
            ip[8] = 64;
            ip[10..12].fill(0);
            let ip_sum = checksum(ip);
            ip[10..12].copy_from_slice(&ip_sum.to_be_bytes());
            icmp[0] = 0;
            icmp[2..4].fill(0);
            let icmp_sum = checksum(icmp);
            icmp[2..4].copy_from_slice(&icmp_sum.to_be_bytes());
            Some(reply)
        }
        _ => None,
    }
}

fn reply_frame(eth: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut reply = Vec::with_capacity(NET_HEADER + ETH_HEADER + payload.len());
    reply.extend_from_slice(&[0; NET_HEADER]);
    reply.extend_from_slice(&eth[6..12]);
    reply.extend_from_slice(&PEER_MAC);
    reply.extend_from_slice(&eth[12..14]);
    reply.extend_from_slice(payload);
    reply
}

fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in bytes.chunks(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bus::Bus, clint::Clint, plic::Plic, plic::PLIC_BASE, uart::Uart};
    use rvsim_core::csr::MIP_SEIP;
    use rvsim_core::mem::Memory;
    use std::sync::{Arc, Mutex};

    const BASE: u32 = 0x8000_0000;
    const RX_DESC: u32 = BASE;
    const RX_AVAIL: u32 = BASE + 0x100;
    const RX_USED: u32 = BASE + 0x200;
    const TX_DESC: u32 = BASE + 0x300;
    const TX_AVAIL: u32 = BASE + 0x400;
    const TX_USED: u32 = BASE + 0x500;
    const TX_DATA: u32 = BASE + 0x600;
    const RX_DATA: u32 = BASE + 0x800;
    const GUEST_IP: [u8; 4] = [192, 0, 2, 2];

    fn fixture() -> Bus {
        let mut bus = Bus::new(
            FlatMemory::new(0x2000, BASE),
            Clint::new(),
            Plic::new(),
            Uart::new(
                Box::new(std::io::sink()),
                Arc::new(Mutex::new(VecDeque::new())),
            ),
        );
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 8), Ok(0));
        bus.virtio_net = Some(VirtioNet::default());
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 8), Ok(1));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x10), Ok(MAC_FEATURE as u32));
        assert_eq!(bus.read8(VIRTIO_NET_BASE + 0x105), Ok(2));
        for (offset, value) in [
            (0x024, 1),
            (0x020, 1),
            (0x024, 0),
            (0x020, MAC_FEATURE as u32),
        ] {
            mmio(&mut bus, offset, value);
        }
        for (index, desc, avail, used) in [
            (RX, RX_DESC, RX_AVAIL, RX_USED),
            (TX, TX_DESC, TX_AVAIL, TX_USED),
        ] {
            mmio(&mut bus, 0x030, index as u32);
            assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x034), Ok(128));
            for (offset, value) in [
                (0x038, 8),
                (0x080, desc),
                (0x090, avail),
                (0x0a0, used),
                (0x044, 1),
            ] {
                mmio(&mut bus, offset, value);
            }
        }
        mmio(&mut bus, 0x030, 2);
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x034), Ok(0));
        mmio(&mut bus, 0x070, 15);
        bus
    }

    fn mmio(bus: &mut Bus, offset: u32, value: u32) {
        bus.write32(VIRTIO_NET_BASE + offset, value).unwrap();
    }

    fn descriptor(ram: &mut FlatMemory, table: u32, index: u16, addr: u32, len: usize, flags: u16) {
        let desc = table + u32::from(index) * 16;
        ram.write32(desc, addr).unwrap();
        ram.write32(desc + 8, len as u32).unwrap();
        ram.write16(desc + 12, flags).unwrap();
        ram.write16(desc + 14, index + 1).unwrap();
    }

    fn arp_request() -> Vec<u8> {
        [
            BROADCAST.as_slice(),
            &GUEST_MAC,
            &[0x08, 0x06],
            &[0, 1, 0x08, 0, 6, 4, 0, 1],
            &GUEST_MAC,
            &GUEST_IP,
            &[0; 6],
            &PEER_IP,
        ]
        .concat()
    }

    fn post_tx(ram: &mut FlatMemory, frame: &[u8]) {
        let packet = [&[0; NET_HEADER][..], frame].concat();
        ram.load(TX_DATA, &packet[..5]).unwrap();
        ram.load(TX_DATA + 32, &packet[5..]).unwrap();
        descriptor(ram, TX_DESC, 0, TX_DATA, 5, 1);
        descriptor(ram, TX_DESC, 1, TX_DATA + 32, packet.len() - 5, 0);
        ram.write16(TX_AVAIL, 1).unwrap();
        ram.write16(TX_AVAIL + 2, 1).unwrap();
    }

    #[test]
    fn arp_reply_waits_for_rx_buffers_and_raises_only_rx_irq() {
        let mut bus = fixture();
        bus.write32(PLIC_BASE + 4 * VIRTIO_NET_IRQ, 1).unwrap();
        bus.write32(PLIC_BASE + 0x2080, 1 << VIRTIO_NET_IRQ)
            .unwrap();
        post_tx(&mut bus.ram, &arp_request());
        mmio(&mut bus, 0x050, TX as u32);
        assert_eq!(bus.read16(TX_USED + 2), Ok(1));
        assert_eq!(bus.read32(TX_USED + 8), Ok(0));
        assert_eq!(bus.read16(RX_USED + 2), Ok(0));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(0));
        bus.tick(0);
        assert_eq!(bus.pending_interrupts() & MIP_SEIP, 0);

        descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 18, 3);
        descriptor(&mut bus.ram, RX_DESC, 1, RX_DATA + 64, 128, 2);
        bus.ram.write8(RX_DATA + 64 + 36, 0xff).unwrap();
        bus.ram.write16(RX_AVAIL + 2, 1).unwrap();
        mmio(&mut bus, 0x050, RX as u32);
        assert_eq!(bus.read16(RX_USED + 2), Ok(1));
        assert_eq!(bus.read32(RX_USED + 4), Ok(0));
        assert_eq!(bus.read32(RX_USED + 8), Ok(54));
        assert_eq!(
            bus.ram.slice(RX_DATA, 18).unwrap(),
            [&[0; NET_HEADER][..], &GUEST_MAC].concat()
        );
        assert_eq!(
            bus.ram.slice(RX_DATA + 64, 36).unwrap(),
            [
                PEER_MAC.as_slice(),
                &[0x08, 0x06],
                &[0, 1, 0x08, 0, 6, 4, 0, 2],
                &PEER_MAC,
                &PEER_IP,
                &GUEST_MAC,
                &GUEST_IP,
            ]
            .concat()
        );
        assert_eq!(bus.read8(RX_DATA + 64 + 36), Ok(0xff));
        bus.tick(1);
        assert_ne!(bus.pending_interrupts() & MIP_SEIP, 0);
        assert_eq!(bus.read32(PLIC_BASE + 0x201004), Ok(VIRTIO_NET_IRQ));
        mmio(&mut bus, 0x064, 1);
        bus.write32(PLIC_BASE + 0x201004, VIRTIO_NET_IRQ).unwrap();
        bus.tick(2);
        assert_eq!(bus.pending_interrupts() & MIP_SEIP, 0);
    }

    fn echo_request() -> Vec<u8> {
        let mut ip = [
            0x45, 0, 0, 31, 0, 0, 0x40, 0, 42, 1, 0, 0, 192, 0, 2, 2, 192, 0, 2, 1,
        ];
        let mut icmp = [8, 0, 0, 0, 0x12, 0x34, 0x56, 0x78, 1, 2, 3];
        let ip_sum = checksum(&ip);
        ip[10..12].copy_from_slice(&ip_sum.to_be_bytes());
        let icmp_sum = checksum(&icmp);
        icmp[2..4].copy_from_slice(&icmp_sum.to_be_bytes());
        [PEER_MAC.as_slice(), &GUEST_MAC, &[8, 0], &ip, &icmp].concat()
    }

    #[test]
    fn tx_kick_delivers_an_echo_reply_to_a_posted_rx_buffer() {
        let mut bus = fixture();
        let frame = echo_request();
        post_tx(&mut bus.ram, &frame);
        descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 128, 2);
        bus.ram.write16(RX_AVAIL, 1).unwrap();
        bus.ram.write16(RX_AVAIL + 2, 1).unwrap();
        mmio(&mut bus, 0x050, TX as u32);
        let len = NET_HEADER + frame.len();
        assert_eq!(bus.read32(RX_USED + 8), Ok(len as u32));
        let reply = bus.ram.slice(RX_DATA, len).unwrap();
        assert_eq!(reply[..NET_HEADER], [0; NET_HEADER]);
        let (eth, payload) = reply[NET_HEADER..].split_at(ETH_HEADER);
        let (ip, icmp) = payload.split_at(20);
        assert_eq!(eth[..6], GUEST_MAC);
        assert_eq!(eth[6..12], PEER_MAC);
        assert_eq!(ip[12..16], PEER_IP);
        assert_eq!(ip[16..20], GUEST_IP);
        assert_eq!(checksum(ip), 0);
        assert_eq!(icmp[..2], [0, 0]);
        assert_eq!(icmp[4..], frame[ETH_HEADER + 24..]);
        assert_eq!(checksum(icmp), 0);
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(0));
    }

    #[test]
    fn unready_tx_queue_kick_is_ignored_without_affecting_rx() {
        let mut bus = fixture();
        mmio(&mut bus, 0x030, TX as u32);
        mmio(&mut bus, 0x044, 0);
        mmio(&mut bus, 0x030, RX as u32);
        post_tx(&mut bus.ram, &arp_request());
        descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 128, 2);
        bus.ram.write16(RX_AVAIL + 2, 1).unwrap();

        mmio(&mut bus, 0x050, TX as u32);
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x070), Ok(15));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(0));
        assert_eq!(bus.read16(TX_USED + 2), Ok(0));
        assert_eq!(bus.read16(RX_USED + 2), Ok(0));

        mmio(&mut bus, 0x030, TX as u32);
        mmio(&mut bus, 0x044, 1);
        mmio(&mut bus, 0x030, RX as u32);
        mmio(&mut bus, 0x050, TX as u32);
        assert_eq!(bus.read16(TX_USED + 2), Ok(1));
        assert_eq!(bus.read16(RX_USED + 2), Ok(1));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(1));
    }

    #[test]
    fn undersized_rx_buffer_completes_without_a_partial_write() {
        let mut bus = fixture();
        post_tx(&mut bus.ram, &arp_request());
        descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 53, 2);
        bus.ram.load(RX_DATA, &[0xff; 54]).unwrap();
        bus.ram.write16(RX_AVAIL + 2, 1).unwrap();
        mmio(&mut bus, 0x050, TX as u32);
        assert_eq!(bus.read16(RX_USED + 2), Ok(1));
        assert_eq!(bus.read32(RX_USED + 8), Ok(0));
        assert_eq!(bus.ram.slice(RX_DATA, 54).unwrap(), &[0xff; 54]);
    }

    #[test]
    fn malformed_packets_are_ignored() {
        let mut arp = arp_request();
        *arp.last_mut().unwrap() = 9;
        assert!(peer_reply(&arp).is_none());
        let echo = echo_request();
        for len in 0..echo.len() {
            assert!(peer_reply(&echo[..len]).is_none());
        }
        for index in [0, ETH_HEADER + 8, ETH_HEADER + 26] {
            let mut invalid = echo.clone();
            invalid[index] ^= 1;
            assert!(peer_reply(&invalid).is_none());
        }
    }

    #[test]
    fn overlapping_ring_regions_are_rejected_before_dma() {
        use crate::virtio_mmio::NEEDS_RESET;

        for addr in [TX_AVAIL + 4, RX_DESC + 16] {
            let mut bus = fixture();
            post_tx(&mut bus.ram, &arp_request());
            mmio(&mut bus, 0x030, TX as u32);
            mmio(&mut bus, 0x044, 0);
            mmio(&mut bus, 0x0a0, addr);
            mmio(&mut bus, 0x044, 1);
            let before = bus.ram.slice(BASE, 0x1000).unwrap().to_vec();

            mmio(&mut bus, 0x050, TX as u32);
            assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x070), Ok(15 | NEEDS_RESET));
            assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(2));
            assert_eq!(bus.ram.slice(BASE, before.len()).unwrap(), before);
            assert!(bus.virtio_net.as_ref().unwrap().pending.is_empty());
        }
    }

    #[test]
    fn writable_rx_buffers_cannot_overlap_active_ring_metadata() {
        use crate::virtio_mmio::NEEDS_RESET;

        for addr in [RX_USED + 4, TX_DESC - 4] {
            let mut bus = fixture();
            post_tx(&mut bus.ram, &arp_request());
            mmio(&mut bus, 0x050, TX as u32);
            descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 18, 3);
            descriptor(&mut bus.ram, RX_DESC, 1, addr, 64, 2);
            bus.ram.write16(RX_AVAIL + 2, 1).unwrap();
            let before = bus.ram.slice(BASE, 0x1000).unwrap().to_vec();

            mmio(&mut bus, 0x050, RX as u32);
            assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x070), Ok(15 | NEEDS_RESET));
            assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(2));
            assert_eq!(bus.ram.slice(BASE, before.len()).unwrap(), before);
        }
    }

    #[test]
    fn invalid_dma_requires_reset_and_device_reset_discards_pending_frames() {
        use crate::virtio_mmio::NEEDS_RESET;

        let mut bus = fixture();
        post_tx(&mut bus.ram, &arp_request());
        mmio(&mut bus, 0x050, TX as u32);
        descriptor(&mut bus.ram, RX_DESC, 0, RX_DATA, 128, 2);
        bus.ram.write32(RX_DESC + 4, 1).unwrap();
        bus.ram.write16(RX_AVAIL + 2, 1).unwrap();
        mmio(&mut bus, 0x050, RX as u32);
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x070), Ok(15 | NEEDS_RESET));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(2));
        assert_eq!(bus.read16(RX_USED + 2), Ok(0));
        assert_eq!(bus.read8(RX_DATA), Ok(0));
        assert_eq!(bus.virtio_net.as_ref().unwrap().pending.len(), 1);
        mmio(&mut bus, 0x070, 0);
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x070), Ok(0));
        assert_eq!(bus.read32(VIRTIO_NET_BASE + 0x060), Ok(0));
        assert!(bus.virtio_net.as_ref().unwrap().pending.is_empty());
    }
}
