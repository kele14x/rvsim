use rvsim_core::mem::Memory;
use rvsim_core::trap::Trap;

use crate::flat::FlatMemory;

const QUEUE_MAX: u32 = 128;
pub(crate) const VERSION_1: u64 = 1 << 32;
pub(crate) const NEEDS_RESET: u32 = 64;
const DRIVER_OK: u32 = 4;
const FEATURES_OK: u32 = 8;
const FAILED: u32 = 128;

pub(crate) struct Transport<const N: usize> {
    feature_sel: u32,
    driver_feature_sel: u32,
    pub(crate) driver_features: u64,
    queue_sel: u32,
    pub(crate) queues: [SplitQueue; N],
    pub(crate) interrupt: u32,
    status: u32,
}

impl<const N: usize> Default for Transport<N> {
    fn default() -> Self {
        Self {
            feature_sel: 0,
            driver_feature_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queues: [SplitQueue::default(); N],
            interrupt: 0,
            status: 0,
        }
    }
}

pub(crate) fn read_empty_slot(offset: u32) -> Result<u32, Trap> {
    Transport::<0>::default().read32(offset, 0, 0)
}

impl<const N: usize> Transport<N> {
    pub(crate) fn read32(&self, offset: u32, device_id: u32, features: u64) -> Result<u32, Trap> {
        if offset & 3 != 0 {
            return Err(Trap::LoadAccessFault);
        }
        let queue = self.queues.get(self.queue_sel as usize);
        Ok(match offset {
            0x000 => 0x7472_6976,
            0x004 => 2,
            0x008 => device_id,
            0x00c => 0x5256_534d,
            0x010 => match self.feature_sel {
                0 => features as u32,
                1 => (features >> 32) as u32,
                _ => 0,
            },
            0x034 if queue.is_some() => QUEUE_MAX,
            0x044 => u32::from(queue.is_some_and(|q| q.ready)),
            0x060 => self.interrupt,
            0x070 => self.status,
            _ => 0,
        })
    }

    pub(crate) fn write32(
        &mut self,
        offset: u32,
        value: u32,
        features: u64,
    ) -> Result<Option<usize>, Trap> {
        if offset & 3 != 0 {
            return Err(Trap::StoreAccessFault);
        }
        match offset {
            0x014 => self.feature_sel = value,
            0x024 => self.driver_feature_sel = value,
            0x020 if self.status & FEATURES_OK == 0 => match self.driver_feature_sel {
                0 => set_low(&mut self.driver_features, value),
                1 => set_high(&mut self.driver_features, value),
                _ => {}
            },
            0x030 => self.queue_sel = value,
            0x050 => {
                let index = value as usize;
                if self.status & (DRIVER_OK | NEEDS_RESET | FAILED) == DRIVER_OK
                    && self.queues.get(index).is_some_and(|queue| queue.ready)
                {
                    return Ok(Some(index));
                }
            }
            0x064 => self.interrupt &= !value,
            0x070 if value == 0 => *self = Self::default(),
            0x070 => {
                self.status = value | (self.status & NEEDS_RESET);
                if self.driver_features & !features != 0 || self.driver_features & VERSION_1 == 0 {
                    self.status &= !FEATURES_OK;
                }
                if self.status & FEATURES_OK == 0 {
                    self.status &= !DRIVER_OK;
                }
            }
            _ => {
                if let Some(queue) = self.queues.get_mut(self.queue_sel as usize) {
                    queue.write32(offset, value);
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn needs_reset(&mut self) {
        self.status |= NEEDS_RESET;
        self.interrupt |= 2;
    }

    pub(crate) fn process_queue(
        &mut self,
        index: usize,
        ram: &mut FlatMemory,
        limit: usize,
        mut request: impl FnMut(&mut FlatMemory, &[Descriptor]) -> Result<u32, Trap>,
    ) -> Result<(), Trap> {
        let mut active = [None; N];
        for (i, queue) in self.queues.iter().enumerate().filter(|(_, q)| q.ready) {
            let ranges = queue.ring_ranges(ram)?;
            for (j, range) in ranges.iter().enumerate() {
                if ranges[..j]
                    .iter()
                    .chain(active.iter().flatten().flatten())
                    .any(|&other| range.overlaps(other))
                {
                    return Err(Trap::LoadAccessFault);
                }
            }
            active[i] = Some(ranges);
        }
        let [desc, avail, used] = active[index].ok_or(Trap::LoadAccessFault)?.map(|r| r.start);
        let overlaps_ring = |range: DmaRange| {
            active
                .iter()
                .flatten()
                .flatten()
                .any(|&ring| range.overlaps(ring))
        };
        let q = &mut self.queues[index];
        let pending = u32::from(ram.read16(avail + 2)?.wrapping_sub(q.last_avail));
        if pending > q.num {
            return Err(Trap::LoadAccessFault);
        }
        for _ in 0..(pending as usize).min(limit) {
            let slot = u32::from(q.last_avail) % q.num;
            let head = ram.read16(avail + 4 + slot * 2)?;
            let chain = q.chain(ram, desc, head, overlaps_ring)?;
            let written = request(ram, &chain)?;
            let slot = u32::from(q.used_idx) % q.num;
            ram.write32(used + 4 + slot * 8, u32::from(head))?;
            ram.write32(used + 8 + slot * 8, written)?;
            q.used_idx = q.used_idx.wrapping_add(1);
            q.last_avail = q.last_avail.wrapping_add(1);
            ram.write16(used + 2, q.used_idx)?;
            if ram.read16(avail)? & 1 == 0 {
                self.interrupt |= 1;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SplitQueue {
    pub(crate) num: u32,
    pub(crate) ready: bool,
    desc: u64,
    avail: u64,
    pub(crate) used: u64,
    pub(crate) last_avail: u16,
    pub(crate) used_idx: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct Descriptor {
    pub(crate) addr: u32,
    pub(crate) len: u32,
    pub(crate) flags: u16,
}

impl SplitQueue {
    fn write32(&mut self, offset: u32, value: u32) {
        if offset == 0x044 {
            self.ready = value == 1;
        } else if !self.ready {
            match offset {
                0x038 => self.num = value,
                0x080 => set_low(&mut self.desc, value),
                0x084 => set_high(&mut self.desc, value),
                0x090 => set_low(&mut self.avail, value),
                0x094 => set_high(&mut self.avail, value),
                0x0a0 => set_low(&mut self.used, value),
                0x0a4 => set_high(&mut self.used, value),
                _ => {}
            }
        }
    }

    fn ring_ranges(&self, ram: &FlatMemory) -> Result<[DmaRange; 3], Trap> {
        if !self.num.is_power_of_two()
            || self.num > QUEUE_MAX
            || self.desc & 15 != 0
            || self.avail & 1 != 0
            || self.used & 3 != 0
        {
            return Err(Trap::LoadAccessFault);
        }
        let num = self.num as usize;
        Ok([
            DmaRange::new(ram, self.desc, num * 16)?,
            DmaRange::new(ram, self.avail, 4 + num * 2)?,
            DmaRange::new(ram, self.used, 4 + num * 8)?,
        ])
    }

    fn chain(
        &self,
        ram: &FlatMemory,
        desc: u32,
        head: u16,
        overlaps_ring: impl Fn(DmaRange) -> bool,
    ) -> Result<Vec<Descriptor>, Trap> {
        let mut chain = Vec::new();
        let mut visited = [false; QUEUE_MAX as usize];
        let mut index = head;
        loop {
            if u32::from(index) >= self.num || visited[index as usize] {
                return Err(Trap::LoadAccessFault);
            }
            visited[index as usize] = true;
            let bytes = ram.slice(desc + u32::from(index) * 16, 16)?;
            let addr = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            let flags = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
            if flags & !3 != 0 {
                return Err(Trap::LoadAccessFault);
            }
            let range = DmaRange::new(ram, addr, len as usize)?;
            if flags & 2 != 0 && overlaps_ring(range) {
                return Err(Trap::StoreAccessFault);
            }
            chain.push(Descriptor {
                addr: range.start,
                len,
                flags,
            });
            if flags & 1 == 0 {
                return Ok(chain);
            }
            index = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
        }
    }
}

#[derive(Clone, Copy)]
struct DmaRange {
    start: u32,
    end: u64,
}

impl DmaRange {
    fn new(ram: &FlatMemory, addr: u64, len: usize) -> Result<Self, Trap> {
        let start = u32::try_from(addr).map_err(|_| Trap::LoadAccessFault)?;
        let end = addr + len as u64;
        if end > 1 << 32 {
            return Err(Trap::LoadAccessFault);
        }
        ram.slice(start, len)?;
        Ok(Self { start, end })
    }

    fn overlaps(self, other: Self) -> bool {
        u64::from(self.start.max(other.start)) < self.end.min(other.end)
    }
}

fn set_low(field: &mut u64, value: u32) {
    *field = (*field & !0xffff_ffff) | u64::from(value);
}

fn set_high(field: &mut u64, value: u32) {
    *field = (*field & 0xffff_ffff) | (u64::from(value) << 32);
}
