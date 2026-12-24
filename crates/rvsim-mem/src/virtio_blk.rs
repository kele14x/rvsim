use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvsim_core::mem::Memory;
use rvsim_core::trap::Trap;

use crate::flat::FlatMemory;

pub const VIRTIO_BLK_BASE: u32 = 0x1000_1000;
pub const VIRTIO_BLK_SIZE: u32 = 0x1000;
pub const VIRTIO_BLK_IRQ: u32 = 1;
const QUEUE_MAX: u32 = 128;
const VERSION_1: u64 = 1 << 32;
const RO: u64 = 1 << 5;
const FLUSH: u64 = 1 << 9;
const NEEDS_RESET: u32 = 64;

#[derive(Default)]
struct Transport {
    feature_sel: u32,
    driver_feature_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queue_num: u32,
    queue_ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
    used_idx: u16,
    interrupt: u32,
    status: u32,
}

pub struct VirtioBlk {
    image: File,
    capacity: u64,
    read_only: bool,
    transport: Transport,
}

#[derive(Clone, Copy)]
struct Descriptor {
    addr: u32,
    len: u32,
    flags: u16,
    next: u16,
}

impl VirtioBlk {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_mode(path, true)
    }

    pub fn open_writable(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_mode(path, false)
    }

    /// Opens a writable private copy of `path` in the system temporary
    /// directory. The source image is only read. The returned path names the
    /// copy so the caller can remove it on exit or inspect it after a crash.
    pub fn open_ephemeral(path: impl AsRef<Path>) -> io::Result<(Self, PathBuf)> {
        let mut source = OpenOptions::new().read(true).open(path)?;
        Self::capacity_of(source.metadata()?)?;
        let (copy_path, mut copy) = create_temporary_image()?;
        if let Err(error) = io::copy(&mut source, &mut copy) {
            drop(copy);
            let _ = std::fs::remove_file(&copy_path);
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "cannot copy disk image to {}: {}",
                    copy_path.display(),
                    error
                ),
            ));
        }
        let capacity = Self::capacity_of(copy.metadata()?)?;
        let disk = Self {
            image: copy,
            capacity,
            read_only: false,
            transport: Transport::default(),
        };
        Ok((disk, copy_path))
    }

    fn open_with_mode(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let image = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let capacity = Self::capacity_of(image.metadata()?)?;
        Ok(Self {
            image,
            capacity,
            read_only,
            transport: Transport::default(),
        })
    }

    fn capacity_of(metadata: Metadata) -> io::Result<u64> {
        if !metadata.is_file() || metadata.len() == 0 || !metadata.len().is_multiple_of(512) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw disk image must be a nonempty regular file with a size divisible by 512",
            ));
        }
        Ok(metadata.len() / 512)
    }

    fn features(&self) -> u64 {
        VERSION_1 | if self.read_only { RO } else { FLUSH }
    }

    pub fn interrupt_pending(&self) -> bool {
        self.transport.interrupt != 0
    }

    pub fn read32(&self, offset: u32) -> Result<u32, Trap> {
        if offset & 3 != 0 {
            return Err(Trap::LoadAccessFault);
        }
        let t = &self.transport;
        Ok(match offset {
            0x000 => 0x7472_6976,
            0x004 => 2,
            0x008 => 2,
            0x00c => 0x5256_534d,
            0x010 => match t.feature_sel {
                0 => self.features() as u32,
                1 => (self.features() >> 32) as u32,
                _ => 0,
            },
            0x034 if t.queue_sel == 0 => QUEUE_MAX,
            0x044 if t.queue_sel == 0 => u32::from(t.queue_ready),
            0x060 => t.interrupt,
            0x070 => t.status,
            0x100 => self.capacity as u32,
            0x104 => (self.capacity >> 32) as u32,
            _ => 0,
        })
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
        if offset & 3 != 0 {
            return Err(Trap::StoreAccessFault);
        }
        if offset == 0x050 {
            if value == 0
                && self.transport.status & (4 | NEEDS_RESET | 128) == 4
                && self.process_queue(ram).is_err()
            {
                self.transport.status |= NEEDS_RESET;
                self.transport.interrupt |= 2;
            }
            return Ok(());
        }
        let features = self.features();
        let t = &mut self.transport;
        match offset {
            0x014 => t.feature_sel = value,
            0x024 => t.driver_feature_sel = value,
            0x020 if t.status & 8 == 0 => match t.driver_feature_sel {
                0 => t.driver_features = (t.driver_features & !0xffff_ffff) | u64::from(value),
                1 => {
                    t.driver_features = (t.driver_features & 0xffff_ffff) | (u64::from(value) << 32)
                }
                _ => {}
            },
            0x030 => t.queue_sel = value,
            0x038 if t.queue_sel == 0 && !t.queue_ready => t.queue_num = value,
            0x044 if t.queue_sel == 0 => t.queue_ready = value == 1,
            0x064 => t.interrupt &= !value,
            0x070 => {
                if value == 0 {
                    *t = Transport::default();
                } else {
                    t.status = value | (t.status & NEEDS_RESET);
                    if t.driver_features & !features != 0 || t.driver_features & VERSION_1 == 0 {
                        t.status &= !8;
                    }
                    if t.status & 8 == 0 {
                        t.status &= !4;
                    }
                }
            }
            0x080 if t.queue_sel == 0 && !t.queue_ready => {
                t.desc = (t.desc & !0xffff_ffff) | u64::from(value)
            }
            0x084 if t.queue_sel == 0 && !t.queue_ready => {
                t.desc = (t.desc & 0xffff_ffff) | (u64::from(value) << 32)
            }
            0x090 if t.queue_sel == 0 && !t.queue_ready => {
                t.avail = (t.avail & !0xffff_ffff) | u64::from(value)
            }
            0x094 if t.queue_sel == 0 && !t.queue_ready => {
                t.avail = (t.avail & 0xffff_ffff) | (u64::from(value) << 32)
            }
            0x0a0 if t.queue_sel == 0 && !t.queue_ready => {
                t.used = (t.used & !0xffff_ffff) | u64::from(value)
            }
            0x0a4 if t.queue_sel == 0 && !t.queue_ready => {
                t.used = (t.used & 0xffff_ffff) | (u64::from(value) << 32)
            }
            _ => {}
        }
        Ok(())
    }

    fn dma(ram: &FlatMemory, addr: u64, len: usize) -> Result<u32, Trap> {
        let addr = u32::try_from(addr).map_err(|_| Trap::LoadAccessFault)?;
        ram.slice(addr, len)?;
        Ok(addr)
    }

    fn chain(&self, ram: &FlatMemory, desc: u32, head: u16) -> Result<Vec<Descriptor>, Trap> {
        let mut chain = Vec::new();
        let mut visited = [false; QUEUE_MAX as usize];
        let mut index = head;
        loop {
            if u32::from(index) >= self.transport.queue_num || visited[index as usize] {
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
            let entry = Descriptor {
                addr: Self::dma(ram, addr, len as usize)?,
                len,
                flags,
                next: u16::from_le_bytes(bytes[14..16].try_into().unwrap()),
            };
            chain.push(entry);
            if flags & 1 == 0 {
                return Ok(chain);
            }
            index = entry.next;
        }
    }

    fn request(&self, ram: &mut FlatMemory, chain: &[Descriptor]) -> Result<u32, Trap> {
        let status = chain.last().ok_or(Trap::LoadAccessFault)?;
        if chain.len() < 2 || status.flags & 2 == 0 || status.len < 1 {
            return Err(Trap::LoadAccessFault);
        }
        let header = chain[0];
        let data = &chain[1..chain.len() - 1];
        let mut result = 1;
        let mut written = 0;
        if header.flags & 2 == 0 && header.len >= 16 {
            let bytes = ram.slice(header.addr, 16)?;
            let kind = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
            let sector = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            let len: u64 = data.iter().map(|d| u64::from(d.len)).sum();
            match kind {
                0 if !data.is_empty()
                    && data.iter().all(|d| d.flags & 2 != 0)
                    && len < u64::from(u32::MAX)
                    && len.is_multiple_of(512)
                    && sector <= self.capacity
                    && len / 512 <= self.capacity - sector =>
                {
                    let mut offset = sector * 512;
                    result = 0;
                    // A fixed buffer bounds host allocation even for hostile descriptor lengths.
                    let mut buffer = [0u8; 4096];
                    for d in data {
                        let mut remaining = d.len;
                        let mut addr = d.addr;
                        while remaining > 0 {
                            let count = remaining.min(buffer.len() as u32) as usize;
                            if self
                                .image
                                .read_exact_at(&mut buffer[..count], offset)
                                .is_err()
                            {
                                result = 1;
                                break;
                            }
                            ram.load(addr, &buffer[..count])?;
                            written += count as u32;
                            remaining -= count as u32;
                            offset += count as u64;
                            if remaining > 0 {
                                addr += count as u32;
                            }
                        }
                        if result != 0 {
                            break;
                        }
                    }
                }
                1 if !self.read_only
                    && !data.is_empty()
                    && data.iter().all(|d| d.flags & 2 == 0)
                    && len < u64::from(u32::MAX)
                    && len.is_multiple_of(512)
                    && sector <= self.capacity
                    && len / 512 <= self.capacity - sector =>
                {
                    let mut offset = sector * 512;
                    result = 0;
                    for d in data {
                        let bytes = ram.slice(d.addr, d.len as usize)?;
                        for chunk in bytes.chunks(4096) {
                            if self.image.write_all_at(chunk, offset).is_err() {
                                result = 1;
                                break;
                            }
                            offset += chunk.len() as u64;
                        }
                        if result != 0 {
                            break;
                        }
                    }
                    if result == 0 && self.transport.driver_features & FLUSH == 0 {
                        result = u8::from(self.image.sync_all().is_err());
                    }
                }
                4 if !self.read_only && self.transport.driver_features & FLUSH != 0 => {
                    if data.is_empty() {
                        result = u8::from(self.image.sync_all().is_err());
                    }
                }
                8 if len >= 20 && data.iter().all(|d| d.flags & 2 != 0) => {
                    let id = if self.read_only {
                        b"rvsim-read-only-disk"
                    } else {
                        b"rvsim-writable-disk\0"
                    };
                    for d in data {
                        let count = (d.len as usize).min(id.len() - written as usize);
                        ram.load(d.addr, &id[written as usize..written as usize + count])?;
                        written += count as u32;
                        if written == 20 {
                            break;
                        }
                    }
                    result = 0;
                }
                0 | 1 => {}
                _ => result = 2,
            }
        }
        ram.write8(status.addr, result)?;
        written.checked_add(1).ok_or(Trap::StoreAccessFault)
    }

    fn process_queue(&mut self, ram: &mut FlatMemory) -> Result<(), Trap> {
        let t = &self.transport;
        if !t.queue_ready || !t.queue_num.is_power_of_two() || t.queue_num > QUEUE_MAX {
            return Err(Trap::LoadAccessFault);
        }
        if t.desc & 15 != 0 || t.avail & 1 != 0 || t.used & 3 != 0 {
            return Err(Trap::LoadAccessFault);
        }
        let desc = Self::dma(ram, t.desc, t.queue_num as usize * 16)?;
        let avail = Self::dma(ram, t.avail, 6 + t.queue_num as usize * 2)?;
        let used = Self::dma(ram, t.used, 6 + t.queue_num as usize * 8)?;
        let avail_idx = ram.read16(avail + 2)?;
        if u32::from(avail_idx.wrapping_sub(t.last_avail)) > t.queue_num {
            return Err(Trap::LoadAccessFault);
        }
        while self.transport.last_avail != avail_idx {
            let slot = u32::from(self.transport.last_avail) % self.transport.queue_num;
            let head = ram.read16(avail + 4 + slot * 2)?;
            let chain = self.chain(ram, desc, head)?;
            let written = self.request(ram, &chain)?;
            let t = &mut self.transport;
            let slot = u32::from(t.used_idx) % t.queue_num;
            ram.write32(used + 4 + slot * 8, u32::from(head))?;
            ram.write32(used + 8 + slot * 8, written)?;
            t.used_idx = t.used_idx.wrapping_add(1);
            t.last_avail = t.last_avail.wrapping_add(1);
            ram.write16(used + 2, t.used_idx)?;
            if ram.read16(avail)? & 1 == 0 {
                t.interrupt |= 1;
            }
        }
        Ok(())
    }
}

fn create_temporary_image() -> io::Result<(PathBuf, File)> {
    static NEXT_COPY: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir();
    for _ in 0..32 {
        let sequence = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = directory.join(format!(
            "rvsim-disk-{}-{}-{}.raw",
            std::process::id(),
            nanos,
            sequence
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary disk image",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_IMAGE: AtomicUsize = AtomicUsize::new(0);
    const BASE: u32 = 0x8000_0000;
    const AVAIL: u32 = BASE + 0x100;
    const USED: u32 = BASE + 0x200;
    const HEADER: u32 = BASE + 0x300;
    const DATA: u32 = BASE + 0x400;
    const STATUS: u32 = BASE + 0x900;

    struct Image(std::path::PathBuf);

    impl Image {
        fn new(bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rvsim-disk-{}-{}",
                std::process::id(),
                NEXT_IMAGE.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            std::io::Write::write_all(&mut file, bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).unwrap();
        }
    }

    fn descriptor(ram: &mut FlatMemory, index: u32, addr: u64, len: u32, flags: u16, next: u16) {
        let off = BASE + index * 16;
        ram.write32(off, addr as u32).unwrap();
        ram.write32(off + 4, (addr >> 32) as u32).unwrap();
        ram.write32(off + 8, len).unwrap();
        ram.write16(off + 12, flags).unwrap();
        ram.write16(off + 14, next).unwrap();
    }

    fn fixture() -> (Image, VirtioBlk, FlatMemory) {
        fixture_with_mode(true)
    }

    fn fixture_with_mode(read_only: bool) -> (Image, VirtioBlk, FlatMemory) {
        fixture_with_driver_features(read_only, if read_only { RO as u32 } else { FLUSH as u32 })
    }

    fn fixture_with_driver_features(
        read_only: bool,
        driver_features: u32,
    ) -> (Image, VirtioBlk, FlatMemory) {
        let bytes: Vec<u8> = (0..8192)
            .map(|i| ((i * 37 + 11) ^ (i >> 9)) as u8)
            .collect();
        let image = Image::new(&bytes);
        let mut device = if read_only {
            VirtioBlk::open(&image.0).unwrap()
        } else {
            VirtioBlk::open_writable(&image.0).unwrap()
        };
        let mut ram = FlatMemory::new(0x2000, BASE);
        for (off, value) in [
            (0x070, 3),
            (0x024, 0),
            (0x020, driver_features),
            (0x024, 1),
            (0x020, 1),
            (0x070, 11),
            (0x030, 0),
            (0x038, 8),
            (0x080, BASE),
            (0x090, AVAIL),
            (0x0a0, USED),
            (0x044, 1),
            (0x070, 15),
        ] {
            device.write32(off, value, &mut ram).unwrap();
        }
        descriptor(&mut ram, 0, u64::from(HEADER), 16, 1, 1);
        descriptor(&mut ram, 1, u64::from(DATA), 512, 3, 2);
        descriptor(&mut ram, 2, u64::from(STATUS), 1, 2, 0);
        ram.write32(HEADER + 8, 7).unwrap();
        ram.write8(STATUS, 0xff).unwrap();
        ram.write16(AVAIL + 2, 1).unwrap();
        (image, device, ram)
    }

    fn notify(device: &mut VirtioBlk, ram: &mut FlatMemory) {
        device.write32(0x050, 0, ram).unwrap();
    }

    #[test]
    fn reads_nonzero_sector_and_completes_used_ring_once() {
        let (image, mut device, mut ram) = fixture();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        let disk = std::fs::read(&image.0).unwrap();
        assert_eq!(ram.slice(DATA, 512).unwrap(), &disk[7 * 512..8 * 512]);
        assert_eq!(ram.read16(USED + 2), Ok(1));
        assert_eq!(ram.read32(USED + 4), Ok(0));
        assert_eq!(ram.read32(USED + 8), Ok(513));
        assert!(device.interrupt_pending());
        device.write32(0x064, 1, &mut ram).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read16(USED + 2), Ok(1));
        assert!(!device.interrupt_pending());
        assert_eq!(std::fs::read(&image.0).unwrap(), disk);
    }

    #[test]
    fn scatter_read_and_multiple_available_heads() {
        let (_image, mut device, mut ram) = fixture();
        descriptor(&mut ram, 1, u64::from(DATA), 256, 3, 3);
        descriptor(&mut ram, 3, u64::from(DATA + 256), 256, 3, 2);
        ram.write16(AVAIL + 6, 0).unwrap();
        ram.write16(AVAIL + 2, 2).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        assert_eq!(ram.read16(USED + 2), Ok(2));
        assert_eq!(ram.read32(USED + 16), Ok(513));
    }

    #[test]
    fn writes_out_of_range_reads_and_unsupported_requests_return_status() {
        for (kind, sector, expected) in [(1, 7, 1), (0, 16, 1), (0, u64::MAX, 1), (4, 7, 2)] {
            let (image, mut device, mut ram) = fixture();
            let original = std::fs::read(&image.0).unwrap();
            ram.write32(HEADER, kind).unwrap();
            ram.write32(HEADER + 8, sector as u32).unwrap();
            ram.write32(HEADER + 12, (sector >> 32) as u32).unwrap();
            if kind == 1 {
                ram.write16(BASE + 28, 1).unwrap();
            }
            notify(&mut device, &mut ram);
            assert_eq!(ram.read8(STATUS), Ok(expected));
            assert_eq!(ram.read32(USED + 8), Ok(1));
            assert_eq!(ram.read8(DATA), Ok(0));
            assert_eq!(std::fs::read(&image.0).unwrap(), original);
        }
    }

    #[test]
    fn writable_features_and_reset_preserve_the_selected_mode() {
        let (_image, mut device, mut ram) = fixture_with_mode(false);
        assert_eq!(device.read32(0x010), Ok(FLUSH as u32));
        assert_eq!(device.transport.driver_features, VERSION_1 | FLUSH);
        device.write32(0x070, 0, &mut ram).unwrap();
        assert_eq!(device.read32(0x010), Ok(FLUSH as u32));
        device.write32(0x024, 1, &mut ram).unwrap();
        device.write32(0x020, 1, &mut ram).unwrap();
        device.write32(0x024, 0, &mut ram).unwrap();
        device.write32(0x020, RO as u32, &mut ram).unwrap();
        device.write32(0x070, 11, &mut ram).unwrap();
        assert_eq!(device.read32(0x070).unwrap() & 8, 0);
        let (_image, device, _ram) = fixture();
        assert_eq!(device.read32(0x010), Ok(RO as u32));
    }

    #[test]
    fn scatter_write_flush_and_reopen_preserve_bytes_and_complete_synchronously() {
        let (image, mut device, mut ram) = fixture_with_mode(false);
        let original = std::fs::read(&image.0).unwrap();
        let payload = [0xa5; 512];
        ram.load(DATA, &payload).unwrap();
        ram.write32(HEADER, 1).unwrap();
        descriptor(&mut ram, 1, u64::from(DATA), 256, 1, 3);
        descriptor(&mut ram, 3, u64::from(DATA + 256), 256, 1, 2);
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        assert_eq!(ram.read16(USED + 2), Ok(1));
        assert_eq!(ram.read32(USED + 8), Ok(1));
        assert_eq!(ram.slice(DATA, 512).unwrap(), payload);
        assert!(device.interrupt_pending());
        let mut expected = original;
        expected[7 * 512..8 * 512].copy_from_slice(&payload);
        assert_eq!(std::fs::read(&image.0).unwrap(), expected);
        ram.write32(HEADER, 4).unwrap();
        descriptor(&mut ram, 0, u64::from(HEADER), 16, 1, 2);
        ram.write8(STATUS, 0xff).unwrap();
        ram.write16(AVAIL + 6, 0).unwrap();
        ram.write16(AVAIL + 2, 2).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        assert_eq!(ram.read16(USED + 2), Ok(2));
        assert_eq!(ram.read32(USED + 16), Ok(1));
        drop(device);
        let device = VirtioBlk::open(&image.0).unwrap();
        let mut persisted = [0; 512];
        device.image.read_exact_at(&mut persisted, 7 * 512).unwrap();
        assert_eq!(persisted, payload);
        assert_eq!(device.capacity, 16);
    }

    #[test]
    fn writes_without_flush_negotiation_complete_synchronously_and_reopen() {
        let (image, mut device, mut ram) = fixture_with_driver_features(false, 0);
        assert_eq!(device.transport.driver_features, VERSION_1);
        assert_eq!(device.read32(0x070), Ok(15));
        let mut expected = std::fs::read(&image.0).unwrap();
        let payload = [0xa5; 512];
        ram.load(DATA, &payload).unwrap();
        ram.write32(HEADER, 1).unwrap();
        descriptor(&mut ram, 1, u64::from(DATA), 256, 1, 3);
        descriptor(&mut ram, 3, u64::from(DATA + 256), 256, 1, 2);
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        assert_eq!(ram.read16(USED + 2), Ok(1));
        assert_eq!(ram.read32(USED + 8), Ok(1));
        assert_eq!(ram.slice(DATA, 512).unwrap(), payload);
        assert!(device.interrupt_pending());
        expected[7 * 512..8 * 512].copy_from_slice(&payload);
        assert_eq!(std::fs::read(&image.0).unwrap(), expected);
        drop(device);
        let device = VirtioBlk::open(&image.0).unwrap();
        let mut persisted = [0; 512];
        device.image.read_exact_at(&mut persisted, 7 * 512).unwrap();
        assert_eq!(persisted, payload);
    }

    #[test]
    fn write_completion_requires_sync_only_without_negotiated_flush() {
        for (features, expected) in [(0, 1), (FLUSH as u32, 0)] {
            let (image, mut device, mut ram) = fixture_with_driver_features(false, features);
            let original = std::fs::read(&image.0).unwrap();
            device.image = OpenOptions::new().write(true).open("/dev/null").unwrap();
            assert!(device.image.write_all_at(&[0xa5; 512], 7 * 512).is_ok());
            assert!(device.image.sync_all().is_err());
            ram.load(DATA, &[0xa5; 512]).unwrap();
            ram.write32(HEADER, 1).unwrap();
            descriptor(&mut ram, 1, u64::from(DATA), 512, 1, 2);
            notify(&mut device, &mut ram);
            assert_eq!(ram.read8(STATUS), Ok(expected), "features {features}");
            assert_eq!(ram.read16(USED + 2), Ok(1));
            assert_eq!(ram.read32(USED + 8), Ok(1));
            assert_eq!(ram.slice(DATA, 512).unwrap(), [0xa5; 512]);
            assert!(device.interrupt_pending());
            assert_eq!(std::fs::read(&image.0).unwrap(), original);
        }
    }

    #[test]
    fn writes_larger_than_the_host_chunk_size_are_bounded() {
        let (image, mut device, ram) = fixture_with_mode(false);
        let mut larger = FlatMemory::new(0x6000, BASE);
        larger.load(BASE, ram.slice(BASE, 0x2000).unwrap()).unwrap();
        let payload: Vec<u8> = (0..8192).map(|index| (index * 17) as u8).collect();
        larger.load(DATA, &payload).unwrap();
        larger.write32(HEADER, 1).unwrap();
        larger.write32(HEADER + 8, 0).unwrap();
        descriptor(&mut larger, 1, u64::from(DATA), 8192, 1, 2);
        descriptor(&mut larger, 2, u64::from(BASE + 0x5000), 1, 2, 0);
        notify(&mut device, &mut larger);
        assert_eq!(larger.read8(BASE + 0x5000), Ok(0));
        assert_eq!(larger.read32(USED + 8), Ok(1));
        assert_eq!(std::fs::read(&image.0).unwrap(), payload);
    }

    #[test]
    fn invalid_writes_do_not_modify_the_backing_image() {
        for case in 0..7 {
            let (image, mut device, mut ram) = fixture_with_mode(false);
            let original = std::fs::read(&image.0).unwrap();
            ram.write32(HEADER, 1).unwrap();
            descriptor(&mut ram, 1, u64::from(DATA), 512, 1, 2);
            match case {
                0 => descriptor(&mut ram, 1, u64::from(DATA), 512, 3, 2),
                1 => descriptor(&mut ram, 1, u64::from(DATA), 511, 1, 2),
                2 => ram.write32(HEADER + 8, 16).unwrap(),
                3 => {
                    ram.write32(HEADER + 8, u32::MAX).unwrap();
                    ram.write32(HEADER + 12, u32::MAX).unwrap();
                }
                4 => descriptor(&mut ram, 1, u64::from(BASE + 0x1fff), 512, 1, 2),
                5 => device.image = File::open(&image.0).unwrap(),
                6 => {
                    descriptor(&mut ram, 1, u64::from(DATA), 256, 1, 3);
                    descriptor(&mut ram, 3, u64::from(BASE + 0x1fff), 256, 1, 2);
                }
                _ => unreachable!(),
            }
            notify(&mut device, &mut ram);
            if case == 4 || case == 6 {
                assert_ne!(device.read32(0x070).unwrap() & NEEDS_RESET, 0);
                assert_eq!(ram.read8(STATUS), Ok(0xff));
                assert_eq!(ram.read16(USED + 2), Ok(0));
            } else {
                assert_eq!(ram.read8(STATUS), Ok(1));
                assert_eq!(ram.read32(USED + 8), Ok(1));
            }
            assert_eq!(std::fs::read(&image.0).unwrap(), original);
        }
    }

    #[test]
    fn flush_requires_negotiation_no_data_and_successful_host_sync() {
        for (case, expected) in [(0, 2), (1, 1), (2, 1), (3, 0)] {
            let (image, mut device, mut ram) = fixture_with_mode(false);
            let original = std::fs::read(&image.0).unwrap();
            ram.write32(HEADER, 4).unwrap();
            descriptor(&mut ram, 0, u64::from(HEADER), 16, 1, 2);
            match case {
                0 => device.transport.driver_features &= !FLUSH,
                1 => descriptor(&mut ram, 0, u64::from(HEADER), 16, 1, 1),
                2 => device.image = File::open("/dev/null").unwrap(),
                3 => {}
                _ => unreachable!(),
            }
            notify(&mut device, &mut ram);
            assert_eq!(ram.read8(STATUS), Ok(expected), "case {case}");
            assert_eq!(ram.read32(USED + 8), Ok(1));
            assert_eq!(std::fs::read(&image.0).unwrap(), original);
        }
    }

    #[test]
    fn writable_open_never_creates_or_truncates_images() {
        let image = Image::new(&[0x5a; 512]);
        let missing = image.0.with_extension("missing");
        assert_eq!(
            VirtioBlk::open_writable(&missing).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!missing.exists());
        drop(VirtioBlk::open_writable(&image.0).unwrap());
        assert_eq!(std::fs::read(&image.0).unwrap(), [0x5a; 512]);
        for size in [0, 511, 513] {
            let image = Image::new(&vec![0; size]);
            assert_eq!(
                VirtioBlk::open_writable(&image.0).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(std::fs::metadata(&image.0).unwrap().len(), size as u64);
        }
    }

    #[test]
    fn get_id_is_bounded_and_interrupt_suppression_is_respected() {
        let (_image, mut device, mut ram) = fixture();
        ram.write32(HEADER, 8).unwrap();
        ram.write16(AVAIL, 1).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.slice(DATA, 20).unwrap(), b"rvsim-read-only-disk");
        assert_eq!(ram.read32(USED + 8), Ok(21));
        assert!(!device.interrupt_pending());
    }

    #[test]
    fn malformed_dma_and_chains_require_reset_without_writing_status() {
        for case in 0..8 {
            let (_image, mut device, mut ram) = fixture();
            match case {
                0 => descriptor(&mut ram, 1, 0x1_8000_0400, 512, 3, 2),
                1 => descriptor(&mut ram, 1, u64::from(BASE + 0x1fff), 512, 3, 2),
                2 => descriptor(&mut ram, 1, u64::from(DATA), 512, 3, 1),
                3 => descriptor(&mut ram, 1, u64::from(DATA), 512, 7, 2),
                4 => ram.write16(AVAIL + 4, 8).unwrap(),
                5 => ram.write16(AVAIL + 2, 9).unwrap(),
                6 => device.transport.used = 0x1000_0000,
                7 => device.transport.queue_num = 3,
                _ => unreachable!(),
            }
            notify(&mut device, &mut ram);
            assert_ne!(
                device.read32(0x070).unwrap() & NEEDS_RESET,
                0,
                "case {case}"
            );
            assert_eq!(ram.read8(STATUS), Ok(0xff));
            assert_eq!(ram.read16(USED + 2), Ok(0));
            assert!(device.interrupt_pending());
        }
    }

    #[test]
    fn direction_and_length_errors_do_not_write_data() {
        for (len, flags) in [(511, 3), (512, 1)] {
            let (_image, mut device, mut ram) = fixture();
            descriptor(&mut ram, 1, u64::from(DATA), len, flags, 2);
            notify(&mut device, &mut ram);
            assert_eq!(ram.read8(STATUS), Ok(1));
            assert_eq!(ram.read8(DATA), Ok(0));
        }
    }

    #[test]
    fn feature_negotiation_reset_and_register_access() {
        let (_image, mut device, mut ram) = fixture();
        assert_eq!(device.read32(0x000), Ok(0x7472_6976));
        assert_eq!(device.read32(0x004), Ok(2));
        assert_eq!(device.read8(0x100), Ok(16));
        assert_eq!(device.read16(0x100), Ok(16));
        assert_eq!(device.read32(0x100), Ok(16));
        assert_eq!(device.read32(1), Err(Trap::LoadAccessFault));
        assert_eq!(device.read8(0), Err(Trap::LoadAccessFault));
        device.write32(0x070, 0, &mut ram).unwrap();
        assert_eq!(device.read32(0x070), Ok(0));
        assert_eq!(device.read32(0x044), Ok(0));
        assert_eq!(device.read32(0x060), Ok(0));
        device.write32(0x070, 11, &mut ram).unwrap();
        assert_eq!(device.read32(0x070).unwrap() & 8, 0);
        device.write32(0x024, 1, &mut ram).unwrap();
        device.write32(0x020, 1, &mut ram).unwrap();
        device.write32(0x024, 0, &mut ram).unwrap();
        device.write32(0x020, 1, &mut ram).unwrap();
        device.write32(0x070, 11, &mut ram).unwrap();
        assert_eq!(device.read32(0x070).unwrap() & 8, 0);
        device.write32(0x030, 1, &mut ram).unwrap();
        assert_eq!(device.read32(0x034), Ok(0));
    }

    #[test]
    fn ring_indices_wrap_and_unready_devices_do_not_process() {
        let (_image, mut device, mut ram) = fixture();
        device.transport.last_avail = u16::MAX;
        device.transport.used_idx = u16::MAX;
        ram.write16(AVAIL + 2, 0).unwrap();
        ram.write16(AVAIL + 4 + 7 * 2, 0).unwrap();
        device.write32(0x070, 11, &mut ram).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0xff));
        device.write32(0x070, 15, &mut ram).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        assert_eq!(ram.read16(USED + 2), Ok(0));
        assert_eq!(ram.read32(USED + 4 + 7 * 8), Ok(0));
    }

    #[test]
    fn bus_routes_mmio_and_plic_acknowledgement() {
        use crate::{
            bus::Bus,
            clint::Clint,
            plic::{Plic, PLIC_BASE},
            uart::Uart,
        };
        let (_image, device, ram) = fixture();
        let mut bus = Bus::new(
            ram,
            Clint::new(),
            Plic::new(),
            Uart::with_sink(Box::new(io::sink())),
        );
        bus.virtio_blk = Some(device);
        assert_eq!(bus.read32(VIRTIO_BLK_BASE), Ok(0x7472_6976));
        bus.write32(PLIC_BASE + 4, 1).unwrap();
        bus.write32(PLIC_BASE + 0x2080, 2).unwrap();
        bus.write32(VIRTIO_BLK_BASE + 0x050, 0).unwrap();
        bus.tick(1);
        assert!(bus.plic.seip_pending());
        assert_eq!(bus.read32(PLIC_BASE + 0x201004), Ok(1));
        bus.write32(VIRTIO_BLK_BASE + 0x064, 1).unwrap();
        bus.write32(PLIC_BASE + 0x201004, 1).unwrap();
        bus.tick(2);
        assert!(!bus.plic.seip_pending());
    }

    #[test]
    fn rejects_empty_and_unaligned_images() {
        for size in [0, 511, 513] {
            let image = Image::new(&vec![0; size]);
            assert_eq!(
                VirtioBlk::open(&image.0).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn ephemeral_copy_isolates_writes_and_leaves_source_untouched() {
        let bytes: Vec<u8> = (0..8192)
            .map(|i| ((i * 37 + 11) ^ (i >> 9)) as u8)
            .collect();
        let source = Image::new(&bytes);
        let (mut device, copy) = VirtioBlk::open_ephemeral(&source.0).unwrap();
        assert_ne!(copy, source.0);
        assert_eq!(std::fs::read(&copy).unwrap(), bytes);
        assert_eq!(device.read32(0x010), Ok(FLUSH as u32));
        let mut ram = FlatMemory::new(0x2000, BASE);
        for (off, value) in [
            (0x070, 3),
            (0x024, 0),
            (0x020, FLUSH as u32),
            (0x024, 1),
            (0x020, 1),
            (0x070, 11),
            (0x030, 0),
            (0x038, 8),
            (0x080, BASE),
            (0x090, AVAIL),
            (0x0a0, USED),
            (0x044, 1),
            (0x070, 15),
        ] {
            device.write32(off, value, &mut ram).unwrap();
        }
        descriptor(&mut ram, 0, u64::from(HEADER), 16, 1, 1);
        descriptor(&mut ram, 1, u64::from(DATA), 512, 1, 2);
        descriptor(&mut ram, 2, u64::from(STATUS), 1, 2, 0);
        let payload = [0xa5; 512];
        ram.load(DATA, &payload).unwrap();
        ram.write32(HEADER, 1).unwrap();
        ram.write32(HEADER + 8, 7).unwrap();
        ram.write8(STATUS, 0xff).unwrap();
        ram.write16(AVAIL + 2, 1).unwrap();
        notify(&mut device, &mut ram);
        assert_eq!(ram.read8(STATUS), Ok(0));
        let mut expected = bytes.clone();
        expected[7 * 512..8 * 512].copy_from_slice(&payload);
        assert_eq!(std::fs::read(&copy).unwrap(), expected);
        assert_eq!(std::fs::read(&source.0).unwrap(), bytes);
        drop(device);
        std::fs::remove_file(&copy).unwrap();
        assert!(!copy.exists());
    }

    #[test]
    fn ephemeral_open_rejects_missing_and_invalid_images() {
        let missing = std::env::temp_dir().join(format!(
            "rvsim-ephemeral-missing-{}.raw",
            std::process::id()
        ));
        assert_eq!(
            VirtioBlk::open_ephemeral(&missing).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        for size in [0, 511, 513] {
            let bytes = vec![0x5a; size];
            let image = Image::new(&bytes);
            assert_eq!(
                VirtioBlk::open_ephemeral(&image.0).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(std::fs::read(&image.0).unwrap(), bytes);
        }
    }
}
