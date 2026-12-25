//! Single-hart, all-stop RISC-V remote debugging. No guest code is patched.

use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvsim_core::cpu::{Hart, PRIV_M};
use rvsim_core::csr::{CSR_FCSR, CSR_SATP};
use rvsim_core::mem::Memory;
use rvsim_mem::bus::Bus;
use rvsim_mem::flat::FlatMemory;

const PACKET_SIZE: usize = 0x1000;
const MEMORY_READ_LIMIT: usize = PACKET_SIZE / 2;
const WIRE_LIMIT: usize = PACKET_SIZE * 2;
const QUEUE_LIMIT: usize = 0x10000;
const BREAKPOINT_LIMIT: usize = 1024;
const REGISTER_COUNT: usize = 66;
const REGISTER_BYTES: usize = 32 * 4 + 4 + 32 * 8 + 4;
const IDLE: Duration = Duration::from_millis(2);
const DRAIN_LIMIT: Duration = Duration::from_secs(1);
const HEX: &[u8; 16] = b"0123456789abcdef";

type DebugResult<T> = Result<T, ()>;

const CONSOLE_LIMIT: usize = 0x10000;
const STEP_OUTPUT: usize = 8;
const PASS_OUTPUT: &[u8] = b"PASS\n";

#[derive(Default)]
struct ConsoleState {
    pending: AtomicUsize,
    error: Mutex<Option<io::Error>>,
}

impl ConsoleState {
    fn check(&self) -> io::Result<()> {
        match self.error.lock().unwrap().as_ref() {
            Some(error) => Err(io::Error::new(error.kind(), error.to_string())),
            None => Ok(()),
        }
    }

    fn fail(&self, error: io::Error) {
        let mut stored = self.error.lock().unwrap();
        if stored.is_none() {
            *stored = Some(error);
        }
    }
}

#[derive(Clone)]
struct ConsoleWriter {
    sender: mpsc::SyncSender<u8>,
    state: Arc<ConsoleState>,
}

impl ConsoleWriter {
    fn enqueue(&self, bytes: &[u8]) -> io::Result<()> {
        self.state.check()?;
        if self
            .state
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending
                    .checked_add(bytes.len())
                    .filter(|&n| n <= CONSOLE_LIMIT)
            })
            .is_err()
        {
            self.state
                .fail(io::Error::other("GDB console output queue limit exceeded"));
            return self.state.check();
        }
        for (index, &byte) in bytes.iter().enumerate() {
            if self.sender.try_send(byte).is_err() {
                self.state
                    .pending
                    .fetch_sub(bytes.len() - index, Ordering::AcqRel);
                self.state
                    .fail(io::Error::other("GDB console worker unavailable"));
                return self.state.check();
            }
        }
        Ok(())
    }
}

impl Write for ConsoleWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.enqueue(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.state.check()
    }
}

pub struct ConsoleOutput {
    writer: ConsoleWriter,
}

impl ConsoleOutput {
    fn ready(&self, tohost: Option<u32>) -> io::Result<bool> {
        self.writer.state.check()?;
        let reserve = STEP_OUTPUT + tohost.map_or(0, |_| PASS_OUTPUT.len());
        Ok(self.writer.state.pending.load(Ordering::Acquire) <= CONSOLE_LIMIT - reserve)
    }

    fn finish(&self, code: i32, exit_signal: &AtomicI32) -> io::Result<i32> {
        self.drain(exit_signal)?;
        Ok(interrupted(exit_signal).unwrap_or(code))
    }

    fn drain(&self, exit_signal: &AtomicI32) -> io::Result<()> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        loop {
            if exit_signal.load(Ordering::Relaxed) != 0 {
                return Ok(());
            }
            self.writer.state.check()?;
            if self.writer.state.pending.load(Ordering::Acquire) == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "GDB console drain timed out",
                ));
            }
            thread::park_timeout(IDLE);
        }
    }
}

pub fn console() -> (Box<dyn Write + Send>, ConsoleOutput) {
    let (sender, receiver) = mpsc::sync_channel(CONSOLE_LIMIT);
    let state = Arc::new(ConsoleState::default());
    let worker_state = state.clone();
    thread::spawn(move || {
        let mut stdout = io::stdout();
        let mut bytes = [0; 1024];
        while let Ok(byte) = receiver.recv() {
            bytes[0] = byte;
            let mut count = 1;
            while count < bytes.len() {
                match receiver.try_recv() {
                    Ok(byte) => {
                        bytes[count] = byte;
                        count += 1;
                    }
                    Err(_) => break,
                }
            }
            if let Err(error) = stdout
                .write_all(&bytes[..count])
                .and_then(|()| stdout.flush())
            {
                worker_state.fail(error);
                return;
            }
            worker_state.pending.fetch_sub(count, Ordering::AcqRel);
        }
    });
    let writer = ConsoleWriter { sender, state };
    (Box::new(writer.clone()), ConsoleOutput { writer })
}

fn nibble(byte: u8) -> DebugResult<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(()),
    }
}

fn number(bytes: &[u8]) -> DebugResult<u64> {
    if bytes.is_empty() {
        return Err(());
    }
    bytes.iter().try_fold(0u64, |value, &byte| {
        value
            .checked_mul(16)
            .and_then(|value| value.checked_add(u64::from(nibble(byte).ok()?)))
            .ok_or(())
    })
}

fn address(bytes: &[u8]) -> DebugResult<u32> {
    u32::try_from(number(bytes)?).map_err(|_| ())
}

fn unhex(bytes: &[u8]) -> DebugResult<Vec<u8>> {
    if bytes.len() > PACKET_SIZE || !bytes.len().is_multiple_of(2) {
        return Err(());
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok((nibble(pair[0])? << 4) | nibble(pair[1])?))
        .collect()
}

fn hex(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(HEX[usize::from(byte >> 4)]);
        result.push(HEX[usize::from(byte & 15)]);
    }
    result
}

fn split(bytes: &[u8], delimiter: u8) -> DebugResult<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == delimiter).ok_or(())?;
    Ok((&bytes[..index], &bytes[index + 1..]))
}

fn memory_request(bytes: &[u8]) -> DebugResult<(u32, usize)> {
    let (addr, len) = split(bytes, b',')?;
    let addr = address(addr)?;
    let len = usize::try_from(number(len)?).map_err(|_| ())?;
    if len > PACKET_SIZE || u64::from(addr) + len as u64 > 1u64 << 32 {
        return Err(());
    }
    Ok((addr, len))
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(payload.len() * 2 + 4);
    result.push(b'$');
    let mut checksum = 0u8;
    for &byte in payload {
        if matches!(byte, b'$' | b'#' | b'}' | b'*') {
            result.push(b'}');
            result.push(byte ^ 0x20);
            checksum = checksum.wrapping_add(b'}').wrapping_add(byte ^ 0x20);
        } else {
            result.push(byte);
            checksum = checksum.wrapping_add(byte);
        }
    }
    result.extend_from_slice(&[
        b'#',
        HEX[(checksum >> 4) as usize],
        HEX[(checksum & 15) as usize],
    ]);
    result
}

fn unescape(bytes: &[u8]) -> DebugResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut escaped = false;
    for &byte in bytes {
        if escaped {
            result.push(byte ^ 0x20);
            escaped = false;
        } else if byte == b'}' {
            escaped = true;
        } else {
            result.push(byte);
        }
        if result.len() > PACKET_SIZE {
            return Err(());
        }
    }
    if escaped {
        Err(())
    } else {
        Ok(result)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Packet(Vec<u8>),
    BadPacket,
    Ack,
    Nak,
    Interrupt,
}

#[derive(Default)]
struct Receiver {
    // 0: idle, 1: payload, 2/3: checksum digits.
    state: u8,
    raw: Vec<u8>,
    checksum: u8,
    high: Option<u8>,
    escaped: bool,
    oversized: bool,
}

impl Receiver {
    fn start(&mut self) {
        self.state = 1;
        self.raw.clear();
        self.checksum = 0;
        self.escaped = false;
        self.oversized = false;
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        for &byte in bytes {
            match self.state {
                0 => match byte {
                    b'$' => self.start(),
                    b'+' => events.push(Event::Ack),
                    b'-' => events.push(Event::Nak),
                    3 => events.push(Event::Interrupt),
                    _ => {}
                },
                1 => {
                    if !self.escaped && byte == b'$' {
                        events.push(Event::BadPacket);
                        self.start();
                    } else if !self.escaped && byte == b'#' {
                        self.state = 2;
                    } else {
                        self.checksum = self.checksum.wrapping_add(byte);
                        if self.raw.len() < WIRE_LIMIT {
                            self.raw.push(byte);
                        } else {
                            self.oversized = true;
                        }
                        self.escaped = !self.escaped && byte == b'}';
                    }
                }
                2 => {
                    self.high = nibble(byte).ok();
                    self.state = 3;
                    if byte == b'$' {
                        events.push(Event::BadPacket);
                        self.start();
                    }
                }
                _ => {
                    let received = self
                        .high
                        .zip(nibble(byte).ok())
                        .map(|(hi, lo)| hi << 4 | lo);
                    let payload = if !self.oversized && received == Some(self.checksum) {
                        unescape(&self.raw)
                    } else {
                        Err(())
                    };
                    events.push(match payload {
                        Ok(payload) => Event::Packet(payload),
                        Err(()) => Event::BadPacket,
                    });
                    self.raw.clear();
                    self.state = 0;
                    if byte == b'$' {
                        self.start();
                    }
                }
            }
        }
        events
    }
}

struct Outgoing {
    bytes: Vec<u8>,
    offset: usize,
    start_no_ack: bool,
}

struct Connection {
    stream: TcpStream,
    receiver: Receiver,
    outgoing: VecDeque<Outgoing>,
    packets: VecDeque<(Vec<u8>, bool)>,
    queued_bytes: usize,
    last_frame: Option<Vec<u8>>,
    awaiting_ack: bool,
    no_ack: bool,
}

impl Connection {
    fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            receiver: Receiver::default(),
            outgoing: VecDeque::new(),
            packets: VecDeque::new(),
            queued_bytes: 0,
            last_frame: None,
            awaiting_ack: false,
            no_ack: false,
        })
    }

    fn reserve(&mut self, count: usize) -> io::Result<()> {
        if count > QUEUE_LIMIT - self.queued_bytes {
            return Err(io::Error::other("GDB output queue limit exceeded"));
        }
        self.queued_bytes += count;
        Ok(())
    }

    fn control(&mut self, byte: u8) -> io::Result<()> {
        self.reserve(1)?;
        self.outgoing.push_back(Outgoing {
            bytes: vec![byte],
            offset: 0,
            start_no_ack: false,
        });
        Ok(())
    }

    fn send(&mut self, payload: &[u8], start_no_ack: bool) -> io::Result<()> {
        if payload.len() > PACKET_SIZE {
            return Err(io::Error::other("GDB response exceeds PacketSize"));
        }
        let bytes = frame(payload);
        self.reserve(bytes.len())?;
        self.packets.push_back((bytes, start_no_ack));
        Ok(())
    }

    fn acknowledge(&mut self, positive: bool) -> io::Result<()> {
        if self.no_ack {
            return Ok(());
        }
        if positive {
            self.awaiting_ack = false;
        } else if let Some(bytes) = self.last_frame.clone() {
            // Re-send exactly the encoded bytes, not a re-escaped payload.
            self.reserve(bytes.len())?;
            self.outgoing.push_back(Outgoing {
                bytes,
                offset: 0,
                start_no_ack: false,
            });
        }
        Ok(())
    }

    fn poll(&mut self) -> io::Result<Vec<Event>> {
        let mut bytes = [0; PACKET_SIZE];
        match self.stream.read(&mut bytes) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "GDB disconnected",
            )),
            Ok(count) => Ok(self.receiver.feed(&bytes[..count])),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        // Both work and storage are bounded even for a malicious/slow peer.
        let mut budget = QUEUE_LIMIT;
        loop {
            if self.outgoing.is_empty() && !self.awaiting_ack {
                if let Some((bytes, start_no_ack)) = self.packets.pop_front() {
                    self.last_frame = Some(bytes.clone());
                    self.awaiting_ack = !self.no_ack;
                    self.outgoing.push_back(Outgoing {
                        bytes,
                        offset: 0,
                        start_no_ack,
                    });
                }
            }
            let Some(front) = self.outgoing.front_mut() else {
                return Ok(());
            };
            if budget == 0 {
                return Ok(());
            }
            let end = front.bytes.len().min(front.offset + budget);
            match self.stream.write(&front.bytes[front.offset..end]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "GDB socket write returned zero",
                    ))
                }
                Ok(count) => {
                    front.offset += count;
                    budget -= count;
                    self.queued_bytes -= count;
                    if front.offset == front.bytes.len() {
                        let finished = self.outgoing.pop_front().unwrap();
                        if finished.start_no_ack {
                            self.no_ack = true;
                            self.awaiting_ack = false;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    fn finish(
        &mut self,
        code: io::Result<i32>,
        output: &ConsoleOutput,
        exit_signal: &AtomicI32,
    ) -> io::Result<i32> {
        // Console errors, including a racing PASS enqueue failure, must precede the exit reply.
        let result = code.and_then(|code| output.drain(exit_signal).map(|()| code));
        if let Some(code) = interrupted(exit_signal) {
            return Ok(code);
        }
        self.send(
            if matches!(result, Ok(0)) {
                b"W00"
            } else {
                b"W01"
            },
            false,
        )?;
        self.drain(exit_signal)?;
        // A signal during the terminal ACK wait must not turn into guest success.
        match interrupted(exit_signal) {
            Some(code) => Ok(code),
            None => result,
        }
    }

    fn drain(&mut self, exit_signal: &AtomicI32) -> io::Result<()> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        loop {
            self.flush()?;
            if self.outgoing.is_empty() && self.packets.is_empty() && !self.awaiting_ack {
                return Ok(());
            }
            if exit_signal.load(Ordering::Relaxed) != 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "GDB response drain timed out",
                ));
            }
            // ACKs for older replies may be needed before a final W/OK can go out.
            for event in self.poll()? {
                match event {
                    Event::Ack => self.acknowledge(true)?,
                    Event::Nak => self.acknowledge(false)?,
                    Event::BadPacket if !self.no_ack => self.control(b'-')?,
                    Event::Packet(_) if !self.no_ack => self.control(b'+')?,
                    _ => {}
                }
            }
            thread::park_timeout(IDLE);
        }
    }
}

// Read only FlatMemory: page-table walks must never trigger MMIO or mutate A/D.
fn pte_at(ram: &FlatMemory, addr: u64) -> DebugResult<u32> {
    let addr = u32::try_from(addr).map_err(|_| ())?;
    if u64::from(addr) + 4 > 1u64 << 32 {
        return Err(());
    }
    let bytes: [u8; 4] = ram
        .slice(addr, 4)
        .map_err(|_| ())?
        .try_into()
        .map_err(|_| ())?;
    Ok(u32::from_le_bytes(bytes))
}

fn debug_translate(hart: &Hart, ram: &FlatMemory, va: u32) -> DebugResult<u32> {
    let satp = hart.csrs.read_raw(CSR_SATP);
    // Debug access uses current privilege, deliberately ignoring MPRV/PMP.
    if hart.priv_mode == PRIV_M || satp >> 31 == 0 {
        return Ok(va);
    }
    let vpn = [(va >> 12) & 0x3ff, va >> 22];
    let mut table = u64::from(satp & 0x3f_ffff) << 12;
    for level in (0..=1).rev() {
        let pte = pte_at(ram, table + u64::from(vpn[level]) * 4)?;
        if pte & 1 == 0 || (pte & 2 == 0 && pte & 4 != 0) {
            return Err(());
        }
        let ppn = u64::from(pte >> 10);
        if pte & (2 | 8) != 0 {
            if level == 1 && ppn & 0x3ff != 0 {
                return Err(());
            }
            let pa = if level == 1 {
                ((ppn >> 10) << 22) | u64::from(va & 0x3f_ffff)
            } else {
                (ppn << 12) | u64::from(va & 0xfff)
            };
            // Sv32 produces a 34-bit PA; this simulator has only 32-bit RAM addresses.
            return u32::try_from(pa).map_err(|_| ());
        }
        // U/A/D are reserved in non-leaf Sv32 entries, unlike leaf permissions.
        if level == 0 || pte & (0x10 | 0x40 | 0x80) != 0 {
            return Err(());
        }
        table = ppn << 12;
    }
    Err(())
}

fn memory_plan(
    hart: &Hart,
    ram: &FlatMemory,
    addr: u32,
    len: usize,
) -> DebugResult<Vec<(u32, usize)>> {
    if len > PACKET_SIZE || u64::from(addr) + len as u64 > 1u64 << 32 {
        return Err(());
    }
    let mut plan = Vec::new();
    let mut consumed = 0;
    if len == 0 {
        let pa = debug_translate(hart, ram, addr)?;
        ram.slice(pa, 0).map_err(|_| ())?;
    }
    while consumed < len {
        let va = (u64::from(addr) + consumed as u64) as u32;
        let count = (len - consumed).min(4096 - (va & 0xfff) as usize);
        let pa = debug_translate(hart, ram, va)?;
        if u64::from(pa) + count as u64 > 1u64 << 32 {
            return Err(());
        }
        ram.slice(pa, count).map_err(|_| ())?;
        plan.push((pa, count));
        consumed += count;
    }
    Ok(plan)
}

fn read_memory(hart: &Hart, ram: &FlatMemory, addr: u32, len: usize) -> DebugResult<Vec<u8>> {
    // Reads are hex-encoded in the reply; binary writes use the full packet bound.
    if len > MEMORY_READ_LIMIT {
        return Err(());
    }
    let plan = memory_plan(hart, ram, addr, len)?;
    let mut result = Vec::with_capacity(len);
    for (pa, count) in plan {
        result.extend_from_slice(ram.slice(pa, count).map_err(|_| ())?);
    }
    Ok(result)
}

fn write_memory(hart: &mut Hart, ram: &mut FlatMemory, addr: u32, bytes: &[u8]) -> DebugResult<()> {
    let plan = memory_plan(hart, ram, addr, bytes.len())?;
    // Snapshot the entire mapping before writes that may change page tables.
    let mut consumed = 0;
    for (pa, count) in plan {
        ram.load(pa, &bytes[consumed..consumed + count])
            .map_err(|_| ())?;
        consumed += count;
    }
    if !bytes.is_empty() {
        hart.reservation = None;
    }
    Ok(())
}

fn register_width(reg: usize) -> DebugResult<usize> {
    match reg {
        0..=32 | 65 => Ok(4),
        33..=64 => Ok(8),
        _ => Err(()),
    }
}

fn read_register(hart: &Hart, reg: usize) -> DebugResult<Vec<u8>> {
    match reg {
        0..=31 => Ok(hart.regs.get(reg as u8).to_le_bytes().to_vec()),
        32 => Ok(hart.pc.to_le_bytes().to_vec()),
        33..=64 => Ok(hart.fregs.get((reg - 33) as u8).to_le_bytes().to_vec()),
        65 => Ok((hart.csrs.read_raw(CSR_FCSR) & 0xff).to_le_bytes().to_vec()),
        _ => Err(()),
    }
}

fn write_register(hart: &mut Hart, reg: usize, bytes: &[u8]) -> DebugResult<()> {
    if bytes.len() != register_width(reg)? {
        return Err(());
    }
    if (33..=64).contains(&reg) {
        hart.fregs.set(
            (reg - 33) as u8,
            u64::from_le_bytes(bytes.try_into().map_err(|_| ())?),
        );
    } else {
        let value = u32::from_le_bytes(bytes.try_into().map_err(|_| ())?);
        match reg {
            0..=31 => hart.regs.set(reg as u8, value),
            32 => hart.pc = value,
            65 => hart.csrs.write_raw(CSR_FCSR, value & 0xff),
            _ => return Err(()),
        }
    }
    Ok(())
}

fn all_registers(hart: &Hart) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(REGISTER_BYTES);
    for reg in 0..REGISTER_COUNT {
        bytes.extend(read_register(hart, reg).unwrap());
    }
    hex(&bytes)
}

fn write_all_registers(hart: &mut Hart, encoded: &[u8]) -> DebugResult<()> {
    let bytes = unhex(encoded)?;
    if bytes.len() != REGISTER_BYTES {
        return Err(());
    }
    let mut offset = 0;
    for reg in 0..REGISTER_COUNT {
        let width = register_width(reg)?;
        write_register(hart, reg, &bytes[offset..offset + width])?;
        offset += width;
    }
    Ok(())
}

fn target_xml() -> Vec<u8> {
    let integer_names = [
        "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4",
        "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4",
        "t5", "t6",
    ];
    let fp_names = [
        "ft0", "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7", "fs0", "fs1", "fa0", "fa1", "fa2",
        "fa3", "fa4", "fa5", "fa6", "fa7", "fs2", "fs3", "fs4", "fs5", "fs6", "fs7", "fs8", "fs9",
        "fs10", "fs11", "ft8", "ft9", "ft10", "ft11",
    ];
    let mut xml = String::from("<?xml version=\"1.0\"?><!DOCTYPE target SYSTEM \"gdb-target.dtd\"><target version=\"1.0\"><architecture>riscv:rv32</architecture><feature name=\"org.gnu.gdb.riscv.cpu\">");
    for (reg, name) in integer_names.iter().enumerate() {
        let kind = if reg == 2 { "data_ptr" } else { "int" };
        xml.push_str(&format!("<reg name=\"{name}\" bitsize=\"32\" regnum=\"{reg}\" type=\"{kind}\" group=\"general\"/>"));
    }
    xml.push_str("<reg name=\"pc\" bitsize=\"32\" regnum=\"32\" type=\"code_ptr\" group=\"general\"/></feature><feature name=\"org.gnu.gdb.riscv.fpu\">");
    for (index, name) in fp_names.iter().enumerate() {
        let reg = index + 33;
        xml.push_str(&format!("<reg name=\"{name}\" bitsize=\"64\" regnum=\"{reg}\" type=\"ieee_double\" group=\"float\"/>"));
    }
    xml.push_str("<reg name=\"fcsr\" bitsize=\"32\" regnum=\"65\" type=\"int\" group=\"float\"/></feature></target>");
    xml.into_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Stopped,
    Continue,
    Step,
}

enum Command {
    Reply(Vec<u8>),
    NoAck,
    Resume(Mode, Option<u32>),
    Detach,
    Kill,
}

struct Debugger {
    mode: Mode,
    stop: &'static [u8],
    breakpoints: BTreeSet<(u8, u32, u32)>,
    xml: Vec<u8>,
    // ELF relocation is fixed at load time, independent of entry and current PC.
    load_base: u32,
}

fn thread_id(bytes: &[u8]) -> bool {
    matches!(bytes, b"-1" | b"0" | b"1")
}

impl Debugger {
    fn new(load_base: u32) -> Self {
        Self {
            mode: Mode::Stopped,
            stop: b"S05",
            breakpoints: BTreeSet::new(),
            xml: target_xml(),
            load_base,
        }
    }

    fn command(&mut self, packet: &[u8], hart: &mut Hart, ram: &mut FlatMemory) -> Command {
        match self.parse_command(packet, hart, ram) {
            Ok(command) => command,
            Err(()) => Command::Reply(b"E01".to_vec()),
        }
    }

    fn parse_command(
        &mut self,
        packet: &[u8],
        hart: &mut Hart,
        ram: &mut FlatMemory,
    ) -> DebugResult<Command> {
        let reply = |bytes: &[u8]| Ok(Command::Reply(bytes.to_vec()));
        if packet == b"?" {
            return reply(self.stop);
        }
        if packet == b"qSupported" || packet.starts_with(b"qSupported:") {
            return reply(b"PacketSize=1000;qXfer:features:read+;QStartNoAckMode+");
        }
        if packet == b"QStartNoAckMode" {
            return Ok(Command::NoAck);
        }
        if let Some(request) = packet.strip_prefix(b"qXfer:features:read:") {
            let (annex, range) = split(request, b':')?;
            if annex != b"target.xml" {
                return reply(b"");
            }
            let (offset, count) = split(range, b',')?;
            let offset = usize::try_from(number(offset)?).map_err(|_| ())?;
            let count = usize::try_from(number(count)?)
                .map_err(|_| ())?
                .min(PACKET_SIZE - 1);
            if count == 0 {
                return Err(());
            }
            if offset >= self.xml.len() {
                return reply(b"l");
            }
            let end = offset + count.min(self.xml.len() - offset);
            let mut result = vec![if end == self.xml.len() { b'l' } else { b'm' }];
            result.extend_from_slice(&self.xml[offset..end]);
            return Ok(Command::Reply(result));
        }
        match packet {
            b"qC" => return reply(b"QC1"),
            b"qfThreadInfo" => return reply(b"m1"),
            b"qsThreadInfo" => return reply(b"l"),
            b"qAttached" | b"qAttached:1" => return reply(b"1"),
            b"qOffsets" => {
                let base = self.load_base;
                return reply(format!("Text={base:x};Data={base:x};Bss={base:x}").as_bytes());
            }
            b"qSymbol::" => return reply(b"OK"),
            b"vCont?" => return reply(b"vCont;c;s"),
            b"D" | b"D;1" => return Ok(Command::Detach),
            b"k" => return Ok(Command::Kill),
            b"g" => return Ok(Command::Reply(all_registers(hart))),
            _ => {}
        }
        if let Some(actions) = packet.strip_prefix(b"vCont;") {
            if actions.is_empty() {
                return Err(());
            }
            let mut selected = None;
            for action in actions.split(|&byte| byte == b';') {
                let (kind, id) = match action.iter().position(|&byte| byte == b':') {
                    Some(index) => (&action[..index], Some(&action[index + 1..])),
                    None => (action, None),
                };
                let mode = match kind {
                    b"c" => Mode::Continue,
                    b"s" => Mode::Step,
                    _ => return reply(b""),
                };
                let matches = match id {
                    None | Some(b"-1") => true,
                    Some(id) => matches!(address(id)?, 0 | 1),
                };
                if matches && selected.is_none() {
                    selected = Some(mode);
                }
            }
            let mode = if self.mode == Mode::Stopped {
                selected.unwrap_or(Mode::Stopped)
            } else {
                self.mode
            };
            return Ok(Command::Resume(mode, None));
        }
        let Some((&first, rest)) = packet.split_first() else {
            return reply(b"");
        };
        match first {
            b'H' => {
                if rest.len() < 2 || !matches!(rest[0], b'g' | b'c') || !thread_id(&rest[1..]) {
                    return Err(());
                }
                reply(b"OK")
            }
            b'T' => {
                if rest != b"1" {
                    return Err(());
                }
                reply(b"OK")
            }
            b'G' => {
                write_all_registers(hart, rest)?;
                reply(b"OK")
            }
            b'p' => {
                let reg = usize::try_from(number(rest)?).map_err(|_| ())?;
                Ok(Command::Reply(hex(&read_register(hart, reg)?)))
            }
            b'P' => {
                let (reg, value) = split(rest, b'=')?;
                let reg = usize::try_from(number(reg)?).map_err(|_| ())?;
                write_register(hart, reg, &unhex(value)?)?;
                reply(b"OK")
            }
            b'm' => {
                let (addr, len) = memory_request(rest)?;
                Ok(Command::Reply(hex(&read_memory(hart, ram, addr, len)?)))
            }
            b'M' | b'X' => {
                let (range, data) = split(rest, b':')?;
                let (addr, len) = memory_request(range)?;
                let data = if first == b'M' {
                    unhex(data)?
                } else {
                    data.to_vec()
                };
                if data.len() != len {
                    return Err(());
                }
                write_memory(hart, ram, addr, &data)?;
                reply(b"OK")
            }
            b'c' | b's' => {
                let addr = if rest.is_empty() {
                    None
                } else {
                    Some(address(rest)?)
                };
                Ok(Command::Resume(
                    if first == b'c' {
                        Mode::Continue
                    } else {
                        Mode::Step
                    },
                    addr,
                ))
            }
            b'Z' | b'z' => {
                let (kind, range) = split(rest, b',')?;
                let kind = number(kind)?;
                if kind > 1 {
                    return reply(b"");
                }
                let (addr, width) = split(range, b',')?;
                let addr = address(addr)?;
                let width = address(width)?;
                // RV32GC has IALIGN=16: even a 4-byte instruction can start at PC%4=2.
                if addr & 1 != 0
                    || !matches!(width, 2 | 4)
                    || u64::from(addr) + u64::from(width) > 1u64 << 32
                {
                    return Err(());
                }
                let point = (kind as u8, addr, width);
                if first == b'Z' {
                    if self.breakpoints.len() >= BREAKPOINT_LIMIT
                        && !self.breakpoints.contains(&point)
                    {
                        return Err(());
                    }
                    self.breakpoints.insert(point);
                } else {
                    self.breakpoints.remove(&point);
                }
                reply(b"OK")
            }
            _ => reply(b""),
        }
    }

    fn before_step(&self, hart: &Hart, bus: &Bus) -> bool {
        if self.mode == Mode::Continue
            && self.breakpoints.iter().any(|&(_, addr, _)| addr == hart.pc)
        {
            return true;
        }
        // Look ahead in RAM only so EBREAK stops cannot cause MMIO side effects.
        matches!(hart.fetch_inst(&bus.ram), Ok((0x0010_0073, _)))
    }

    fn stopped(&mut self, reason: &'static [u8]) {
        self.mode = Mode::Stopped;
        self.stop = reason;
    }
}

fn interrupted(exit_signal: &AtomicI32) -> Option<i32> {
    let signal = exit_signal.load(Ordering::Relaxed);
    if signal == 0 {
        None
    } else {
        eprintln!("Interrupted by signal {signal}");
        Some(128 + signal)
    }
}

fn step(hart: &mut Hart, bus: &mut Bus, cycles: &mut u64) {
    bus.tick(*cycles);
    hart.mtime = *cycles;
    hart.step(bus, bus.pending_interrupts());
    *cycles += 1;
}

fn completion(
    hart: &Hart,
    bus: &Bus,
    cycles: u64,
    max_cycles: u64,
    tohost: Option<u32>,
    output: &ConsoleOutput,
) -> io::Result<Option<i32>> {
    if let Some(addr) = tohost {
        let value = bus.read32(addr).unwrap_or(0);
        if value == 1 {
            output.writer.enqueue(PASS_OUTPUT)?;
            return Ok(Some(0));
        }
        if value != 0 {
            eprintln!("FAIL: test case {} (tohost=0x{value:08x})", value >> 1);
            return Ok(Some(1));
        }
    }
    if cycles >= max_cycles {
        eprintln!("TIMEOUT: exceeded {max_cycles} cycles");
        eprintln!(
            "  pc=0x{:08x}  priv={}  cycle={}",
            hart.pc, hart.priv_mode, hart.cycle
        );
        return Ok(Some(1));
    }
    Ok(None)
}

fn detached(
    hart: &mut Hart,
    bus: &mut Bus,
    cycles: &mut u64,
    max_cycles: u64,
    tohost: Option<u32>,
    exit_signal: &AtomicI32,
    output: &ConsoleOutput,
) -> io::Result<i32> {
    loop {
        if let Some(code) = interrupted(exit_signal) {
            return Ok(code);
        }
        // Like the original loop, tohost is inspected only after an actual step.
        if *cycles >= max_cycles {
            let code = completion(hart, bus, *cycles, max_cycles, None, output)?.unwrap();
            return output.finish(code, exit_signal);
        }
        if !output.ready(tohost)? {
            thread::park_timeout(IDLE);
            continue;
        }
        step(hart, bus, cycles);
        if let Some(code) = completion(hart, bus, *cycles, max_cycles, tohost, output)? {
            return output.finish(code, exit_signal);
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "keep ELF load state explicit")]
fn session(
    hart: &mut Hart,
    bus: &mut Bus,
    load_base: u32,
    stream: TcpStream,
    max_cycles: u64,
    tohost: Option<u32>,
    exit_signal: &AtomicI32,
    output: &ConsoleOutput,
) -> io::Result<i32> {
    let mut connection = Connection::new(stream)?;
    let mut debugger = Debugger::new(load_base);
    let mut cycles = 0;
    loop {
        if let Some(code) = interrupted(exit_signal) {
            return Ok(code);
        }
        output.writer.state.check()?;
        for event in connection.poll()? {
            match event {
                Event::Ack => connection.acknowledge(true)?,
                Event::Nak => connection.acknowledge(false)?,
                Event::BadPacket => {
                    if !connection.no_ack {
                        connection.control(b'-')?;
                    }
                }
                Event::Interrupt => {
                    debugger.stopped(b"S02");
                    connection.send(debugger.stop, false)?;
                }
                Event::Packet(packet) => {
                    if !connection.no_ack {
                        connection.control(b'+')?;
                    }
                    match debugger.command(&packet, hart, &mut bus.ram) {
                        Command::Reply(bytes) => connection.send(&bytes, false)?,
                        Command::NoAck => connection.send(b"OK", true)?,
                        Command::Resume(mode, addr) => {
                            if let Some(addr) = addr {
                                hart.pc = addr;
                            }
                            debugger.mode = mode;
                        }
                        Command::Detach => {
                            connection.send(b"OK", false)?;
                            connection.drain(exit_signal)?;
                            drop(connection);
                            return detached(
                                hart,
                                bus,
                                &mut cycles,
                                max_cycles,
                                tohost,
                                exit_signal,
                                output,
                            );
                        }
                        Command::Kill => return Ok(0),
                    }
                }
            }
        }
        connection.flush()?;
        if debugger.mode == Mode::Stopped {
            thread::park_timeout(IDLE);
            continue;
        }
        // Keep network polling inexpensive but bound Ctrl-C latency to 128 steps.
        for _ in 0..128 {
            if let Some(code) = interrupted(exit_signal) {
                return Ok(code);
            }
            if cycles >= max_cycles {
                let code = completion(hart, bus, cycles, max_cycles, None, output).map(|_| 1);
                return connection.finish(code, output, exit_signal);
            }
            if debugger.before_step(hart, bus) {
                debugger.stopped(b"S05");
                connection.send(debugger.stop, false)?;
                break;
            }
            if !output.ready(tohost)? {
                thread::park_timeout(IDLE);
                break;
            }
            step(hart, bus, &mut cycles);
            match completion(hart, bus, cycles, max_cycles, tohost, output) {
                Ok(Some(code)) => return connection.finish(Ok(code), output, exit_signal),
                Err(error) => return connection.finish(Err(error), output, exit_signal),
                Ok(None) => {}
            }
            if debugger.mode == Mode::Step {
                debugger.stopped(b"S05");
                connection.send(debugger.stop, false)?;
                break;
            }
        }
    }
}

// The caller owns signal, terminal and disk cleanup guards.
#[expect(clippy::too_many_arguments, reason = "keep ELF load state explicit")]
pub fn run(
    hart: &mut Hart,
    bus: &mut Bus,
    load_base: u32,
    port: u16,
    max_cycles: u64,
    tohost: Option<u32>,
    exit_signal: &AtomicI32,
    output: &ConsoleOutput,
) -> i32 {
    let result = (|| -> io::Result<i32> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        eprintln!(
            "GDB listening on 127.0.0.1:{}",
            listener.local_addr()?.port()
        );
        loop {
            if let Some(code) = interrupted(exit_signal) {
                return Ok(code);
            }
            output.writer.state.check()?;
            match listener.accept() {
                Ok((stream, _)) => {
                    drop(listener);
                    return session(
                        hart,
                        bus,
                        load_base,
                        stream,
                        max_cycles,
                        tohost,
                        exit_signal,
                        output,
                    );
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    thread::park_timeout(IDLE)
                }
                Err(error) => return Err(error),
            }
        }
    })();
    match result {
        Ok(code) => code,
        Err(error) => {
            if let Some(code) = interrupted(exit_signal) {
                return code;
            }
            eprintln!("GDB error: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvsim_core::cpu::{PRIV_S, PRIV_U};
    use rvsim_core::csr::{CSR_MSTATUS, MSTATUS_MPRV};
    use rvsim_mem::clint::Clint;
    use rvsim_mem::plic::Plic;
    use rvsim_mem::uart::Uart;

    const BASE: u32 = 0x8000_0000;

    fn vm() -> (Hart, FlatMemory) {
        let mut hart = Hart::new(BASE);
        hart.priv_mode = PRIV_S;
        hart.csrs.write_raw(CSR_SATP, (1 << 31) | (BASE >> 12));
        let mut ram = FlatMemory::new(0x8000, BASE);
        // VA 0x40000000 -> second-level table -> RAM+0x2000.
        ram.write32(BASE + 256 * 4, ((BASE + 0x1000) >> 12) << 10 | 1)
            .unwrap();
        ram.write32(BASE + 0x1000, ((BASE + 0x2000) >> 12) << 10 | 9)
            .unwrap();
        (hart, ram)
    }

    fn response(command: Command) -> Vec<u8> {
        match command {
            Command::Reply(bytes) => bytes,
            _ => panic!("expected reply"),
        }
    }

    #[test]
    fn fragmented_coalesced_and_escaped_packets() {
        let mut rx = Receiver::default();
        let payload = b"X80000000,8:$#}*\x00\x03+-";
        let encoded = frame(payload);
        let mut result = Vec::new();
        for byte in encoded {
            result.extend(rx.feed(&[byte]));
        }
        assert_eq!(result, vec![Event::Packet(payload.to_vec())]);
        let mut bytes = frame(b"qC");
        bytes.extend_from_slice(b"+-\x03");
        bytes.extend(frame(b"?"));
        assert_eq!(
            rx.feed(&bytes),
            vec![
                Event::Packet(b"qC".to_vec()),
                Event::Ack,
                Event::Nak,
                Event::Interrupt,
                Event::Packet(b"?".to_vec())
            ]
        );
    }

    #[test]
    fn bad_checksums_and_size_limits_recover() {
        let mut rx = Receiver::default();
        assert_eq!(
            rx.feed(b"$qC#00$qC#zz"),
            vec![Event::BadPacket, Event::BadPacket]
        );
        assert_eq!(
            rx.feed(&frame(&vec![b'x'; PACKET_SIZE])),
            vec![Event::Packet(vec![b'x'; PACKET_SIZE])]
        );
        assert_eq!(
            rx.feed(&frame(&vec![b'x'; PACKET_SIZE + 1])),
            vec![Event::BadPacket]
        );
        assert_eq!(
            rx.feed(&frame(&vec![b'}'; PACKET_SIZE + 1])),
            vec![Event::BadPacket]
        );
        assert!(rx.raw.len() <= WIRE_LIMIT);
        assert_eq!(
            rx.feed(b"$lost$qC#b4"),
            vec![Event::BadPacket, Event::Packet(b"qC".to_vec())]
        );
        assert_eq!(unescape(b"unfinished}"), Err(()));
    }

    #[test]
    fn numeric_and_memory_boundaries() {
        assert_eq!(number(b"ffffffffffffffff"), Ok(u64::MAX));
        for bytes in [b"".as_slice(), b"10000000000000000", b"-1", b"0x10", b"1,2"] {
            assert_eq!(number(bytes), Err(()));
        }
        assert_eq!(memory_request(b"ffffffff,1"), Ok((u32::MAX, 1)));
        assert_eq!(memory_request(b"80000000,801"), Ok((BASE, 2049)));
        assert_eq!(memory_request(b"80000000,1000"), Ok((BASE, PACKET_SIZE)));
        for request in [
            b"ffffffff,2".as_slice(),
            b"80000000,1001",
            b"100000000,0",
            b"0,ffffffffffffffff",
            b"1,1,1",
        ] {
            assert_eq!(memory_request(request), Err(()));
        }
        assert_eq!(unhex(b"01zz"), Err(()));
        assert_eq!(unhex(b"001"), Err(()));
    }

    #[test]
    fn binary_memory_writes_use_full_packet_size_but_reads_stay_bounded() {
        let mut hart = Hart::new(BASE);
        let mut ram = FlatMemory::new(0x8000, BASE);
        let mut debugger = Debugger::new(0);
        let addr = BASE + 0x1000;
        let header_len = format!("X{addr:x},801:").len();
        let max_len = PACKET_SIZE - header_len;
        for len in [2048, 2049, max_len] {
            for pattern in [b"A".as_slice(), b"$#}*", b"$#}*\x00\x03\xff\x80"] {
                let bytes: Vec<_> = pattern.iter().copied().cycle().take(len).collect();
                let mut packet = format!("X{addr:x},{len:x}:").into_bytes();
                packet.extend_from_slice(&bytes);
                assert_eq!(packet.len(), header_len + len);
                let mut rx = Receiver::default();
                assert_eq!(
                    rx.feed(&frame(&packet)),
                    vec![Event::Packet(packet.clone())]
                );
                assert_eq!(
                    response(debugger.command(&packet, &mut hart, &mut ram)),
                    b"OK"
                );
                assert_eq!(ram.slice(addr, len).unwrap(), bytes);
                for (index, chunk) in bytes.chunks(PACKET_SIZE / 2).enumerate() {
                    let request = format!(
                        "m{:x},{:x}",
                        addr + (index * (PACKET_SIZE / 2)) as u32,
                        chunk.len()
                    );
                    let reply = response(debugger.command(request.as_bytes(), &mut hart, &mut ram));
                    assert_eq!(reply, hex(chunk));
                    assert!(reply.len() <= PACKET_SIZE);
                }
            }
        }
        assert_eq!(
            response(debugger.command(b"m80001000,801", &mut hart, &mut ram)),
            b"E01"
        );
        let stable = ram.slice(addr, max_len).unwrap().to_vec();
        for pattern in [b"A".as_slice(), b"$#}*"] {
            let mut packet = format!("X{addr:x},{:x}:", max_len + 1).into_bytes();
            packet.extend(pattern.iter().copied().cycle().take(max_len + 1));
            assert_eq!(packet.len(), PACKET_SIZE + 1);
            let mut rx = Receiver::default();
            assert_eq!(rx.feed(&frame(&packet)), vec![Event::BadPacket]);
            assert_eq!(ram.slice(addr, max_len).unwrap(), stable);
        }
    }

    #[test]
    fn debug_sv32_ignores_leaf_permissions_and_ad() {
        let (mut hart, mut ram) = vm();
        for privilege in [PRIV_S, PRIV_U] {
            ram.load(BASE + 0x2000, &[1, 2, 3]).unwrap();
            hart.priv_mode = privilege;
            assert_eq!(read_memory(&hart, &ram, 0x4000_0000, 3), Ok(vec![1, 2, 3]));
            write_memory(&mut hart, &mut ram, 0x4000_0001, &[4]).unwrap();
            assert_eq!(ram.read32(BASE + 0x1000).unwrap() & 0xc0, 0);
        }
        hart.priv_mode = PRIV_M;
        hart.csrs.write_raw(CSR_MSTATUS, MSTATUS_MPRV);
        assert_eq!(
            debug_translate(&hart, &ram, BASE + 0x2000),
            Ok(BASE + 0x2000)
        );
        hart.priv_mode = PRIV_S;
        hart.csrs.write_raw(CSR_SATP, 0);
        assert_eq!(
            read_memory(&hart, &ram, BASE + 0x2000, 3),
            Ok(vec![1, 4, 3])
        );
    }

    #[test]
    fn sv32_invalid_pte_superpage_and_34_bit_pa() {
        let (hart, mut ram) = vm();
        let root = BASE + 256 * 4;
        for flags in [0, 5, 0x11, 0x41, 0x81] {
            ram.write32(root, ((BASE + 0x1000) >> 12) << 10 | flags)
                .unwrap();
            assert_eq!(debug_translate(&hart, &ram, 0x4000_0123), Err(()));
        }
        ram.write32(root, (BASE >> 12) << 10 | 3).unwrap();
        assert_eq!(debug_translate(&hart, &ram, 0x4000_2123), Ok(BASE + 0x2123));
        ram.write32(root, ((BASE + 0x1000) >> 12) << 10 | 3)
            .unwrap();
        assert_eq!(debug_translate(&hart, &ram, 0x4000_0123), Err(()));
        ram.write32(root, (0x10_0000 << 10) | 3).unwrap();
        assert_eq!(debug_translate(&hart, &ram, 0x4000_0123), Err(()));
        let (mut hart, mut ram) = vm();
        ram.write32(BASE + 0x1000, (0x10_0000 << 10) | 9).unwrap();
        assert_eq!(debug_translate(&hart, &ram, 0x4000_0123), Err(()));
        hart.csrs.write_raw(CSR_SATP, (1 << 31) | 0x10_0000);
        assert_eq!(debug_translate(&hart, &ram, 0x4000_0123), Err(()));
    }

    #[test]
    fn memory_writes_are_atomic_and_ram_only() {
        let (mut hart, mut ram) = vm();
        ram.load(BASE + 0x2ffe, &[0xaa, 0xbb]).unwrap();
        hart.reservation = Some(BASE + 0x2000);
        assert_eq!(
            write_memory(&mut hart, &mut ram, 0x4000_0ffe, &[1, 2, 3]),
            Err(())
        );
        assert_eq!(ram.slice(BASE + 0x2ffe, 2).unwrap(), &[0xaa, 0xbb]);
        assert_eq!(hart.reservation, Some(BASE + 0x2000));
        ram.write32(BASE + 0x1004, ((BASE + 0x5000) >> 12) << 10 | 3)
            .unwrap();
        write_memory(&mut hart, &mut ram, 0x4000_0ffe, &[1, 2, 3]).unwrap();
        assert_eq!(ram.slice(BASE + 0x2ffe, 2).unwrap(), &[1, 2]);
        assert_eq!(ram.read8(BASE + 0x5000), Ok(3));
        assert_eq!(hart.reservation, None);
        hart.priv_mode = PRIV_M;
        assert_eq!(
            write_memory(&mut hart, &mut ram, BASE + 0x7fff, &[4, 5]),
            Err(())
        );
        assert_eq!(ram.read8(BASE + 0x7fff), Ok(0));
        assert_eq!(read_memory(&hart, &ram, 0x1000_0000, 1), Err(()));
        assert_eq!(
            write_memory(&mut hart, &mut ram, u32::MAX, &[1, 2]),
            Err(())
        );
    }

    #[test]
    fn large_memory_writes_preflight_all_mappings_and_ram() {
        let (mut hart, mut ram) = vm();
        let addr = 0x4000_0800;
        let bytes = vec![b'A'; 2049];
        ram.load(BASE + 0x2800, &[0x5a; 2048]).unwrap();
        hart.reservation = Some(BASE + 0x2800);
        // The last byte is on a missing page, then on a page mapped to MMIO.
        for pte in [0, (0x1000_0000 >> 12) << 10 | 3] {
            ram.write32(BASE + 0x1004, pte).unwrap();
            assert_eq!(write_memory(&mut hart, &mut ram, addr, &bytes), Err(()));
            assert_eq!(ram.slice(BASE + 0x2800, 2048).unwrap(), &[0x5a; 2048]);
            assert_eq!(hart.reservation, Some(BASE + 0x2800));
        }
        ram.write32(BASE + 0x1004, ((BASE + 0x5000) >> 12) << 10 | 3)
            .unwrap();
        write_memory(&mut hart, &mut ram, addr, &bytes).unwrap();
        assert_eq!(ram.slice(BASE + 0x2800, 2048).unwrap(), &[b'A'; 2048]);
        assert_eq!(ram.read8(BASE + 0x5000), Ok(b'A'));
        assert_eq!(hart.reservation, None);

        hart.priv_mode = PRIV_M;
        hart.reservation = Some(BASE + 0x7800);
        ram.load(BASE + 0x7800, &[0x5a; 2048]).unwrap();
        for (addr, len) in [
            (BASE + 0x7800, 2049), // One byte beyond RAM.
            (BASE + 0x7800, PACKET_SIZE + 1),
            (u32::MAX - 2047, 2049), // Address overflow.
        ] {
            assert_eq!(
                write_memory(&mut hart, &mut ram, addr, &vec![b'A'; len]),
                Err(())
            );
            assert_eq!(ram.slice(BASE + 0x7800, 2048).unwrap(), &[0x5a; 2048]);
            assert_eq!(hart.reservation, Some(BASE + 0x7800));
        }
    }

    #[test]
    fn register_roundtrip_and_malformed_writes_are_atomic() {
        let mut hart = Hart::new(BASE);
        let mut ram = FlatMemory::new(32, BASE);
        let mut debugger = Debugger::new(0);
        assert_eq!(
            response(debugger.command(b"P0=ffffffff", &mut hart, &mut ram)),
            b"OK"
        );
        assert_eq!(hart.regs.get(0), 0);
        assert_eq!(
            response(debugger.command(b"P21=8877665544332211", &mut hart, &mut ram)),
            b"OK"
        );
        assert_eq!(hart.fregs.get(0), 0x1122_3344_5566_7788);
        assert_eq!(
            response(debugger.command(b"p21", &mut hart, &mut ram)),
            b"8877665544332211"
        );
        assert_eq!(
            response(debugger.command(b"P41=ffffffff", &mut hart, &mut ram)),
            b"OK"
        );
        assert_eq!(hart.csrs.read_raw(CSR_FCSR), 0xff);
        let encoded = all_registers(&hart);
        assert_eq!(encoded.len(), REGISTER_BYTES * 2);
        let mut other = Hart::new(0);
        write_all_registers(&mut other, &encoded).unwrap();
        assert_eq!(all_registers(&other), encoded);
        let mut malformed = encoded.clone();
        *malformed.last_mut().unwrap() = b'z';
        assert_eq!(write_all_registers(&mut hart, &malformed), Err(()));
        assert_eq!(all_registers(&hart), encoded);
        for packet in [
            b"P20=01".as_slice(),
            b"P42=00000000",
            b"p10000000000000000",
            b"G00",
            b"M80000000,2:01zz",
            b"X80000000,2:a",
        ] {
            assert_eq!(
                response(debugger.command(packet, &mut hart, &mut ram)),
                b"E01"
            );
        }
        assert_eq!(ram.slice(BASE, 32).unwrap(), &[0; 32]);
    }

    #[test]
    fn q_offsets_use_load_base_independently_of_pc() {
        for load_base in [0, BASE, 0x8123_4000, u32::MAX] {
            let mut hart = Hart::new(BASE + 0x40);
            let mut ram = FlatMemory::new(32, BASE);
            let mut debugger = Debugger::new(load_base);
            let expected = format!("Text={load_base:x};Data={load_base:x};Bss={load_base:x}");
            for pc in [BASE + 0x40, BASE + 0x44, BASE + 0x80] {
                let packet = format!("P20={}", String::from_utf8(hex(&pc.to_le_bytes())).unwrap());
                assert_eq!(
                    response(debugger.command(packet.as_bytes(), &mut hart, &mut ram)),
                    b"OK"
                );
                assert_eq!(
                    response(debugger.command(b"qOffsets", &mut hart, &mut ram)),
                    expected.as_bytes()
                );
                assert_eq!(hart.pc, pc);
                assert_eq!(hart.cycle, 0);
                assert_eq!(ram.slice(BASE, 32).unwrap(), &[0; 32]);
            }
        }
    }

    #[test]
    fn handshake_xml_and_resume_parsing() {
        let mut hart = Hart::new(BASE);
        let mut ram = FlatMemory::new(32, BASE);
        let mut debugger = Debugger::new(0);
        for (packet, expected) in [
            (b"qC".as_slice(), b"QC1".as_slice()),
            (b"Hg0", b"OK"),
            (b"Hc-1", b"OK"),
            (b"T2", b"E01"),
            (b"vMustReplyEmpty", b""),
            (b"qXfer:features:read:missing:0,10", b""),
        ] {
            assert_eq!(
                response(debugger.command(packet, &mut hart, &mut ram)),
                expected
            );
        }
        let mut xml = Vec::new();
        loop {
            let packet = format!("qXfer:features:read:target.xml:{:x},37", xml.len());
            let reply = response(debugger.command(packet.as_bytes(), &mut hart, &mut ram));
            xml.extend_from_slice(&reply[1..]);
            if reply[0] == b'l' {
                break;
            }
        }
        assert_eq!(xml, debugger.xml);
        let xml = String::from_utf8(xml).unwrap();
        assert!(xml.contains("<architecture>riscv:rv32</architecture>"));
        assert_eq!(xml.matches("<reg ").count(), REGISTER_COUNT);
        assert!(matches!(
            debugger.command(b"s80000002", &mut hart, &mut ram),
            Command::Resume(Mode::Step, Some(0x8000_0002))
        ));
        assert!(matches!(
            debugger.command(b"vCont;s:1;c", &mut hart, &mut ram),
            Command::Resume(Mode::Step, None)
        ));
        assert!(matches!(
            debugger.command(b"vCont;c:2", &mut hart, &mut ram),
            Command::Resume(Mode::Stopped, None)
        ));
        for (packet, expected) in [
            (b"vCont;c;s:1".as_slice(), Mode::Continue),
            (b"vCont;s;c:1", Mode::Step),
            (b"vCont;c:-1;s:1", Mode::Continue),
            (b"vCont;s:1;c:-1", Mode::Step),
            (b"vCont;c:2;s:1", Mode::Step),
        ] {
            assert!(matches!(
                debugger.command(packet, &mut hart, &mut ram),
                Command::Resume(mode, None) if mode == expected
            ));
        }
        debugger.mode = Mode::Continue;
        assert!(matches!(
            debugger.command(b"vCont;s", &mut hart, &mut ram),
            Command::Resume(Mode::Continue, None)
        ));
    }

    #[test]
    fn logical_breakpoints_step_over_but_continue_does_not() {
        let mut hart = Hart::new(BASE + 2);
        let ram = FlatMemory::new(32, BASE);
        let mut bus = Bus::new(
            ram,
            Clint::new(),
            Plic::new(),
            Uart::with_sink(Box::new(io::sink())),
        );
        // A 4-byte instruction at a 2-byte-aligned address is legal with C.
        bus.ram
            .load(BASE + 2, &0x0010_0093u32.to_le_bytes())
            .unwrap();
        let mut debugger = Debugger::new(0);
        assert_eq!(
            response(debugger.command(b"Z0,80000002,4", &mut hart, &mut bus.ram)),
            b"OK"
        );
        assert_eq!(
            response(debugger.command(b"Z1,80000003,2", &mut hart, &mut bus.ram)),
            b"E01"
        );
        debugger.mode = Mode::Continue;
        assert!(debugger.before_step(&hart, &bus));
        assert_eq!(hart.cycle, 0);
        assert_eq!(bus.ram.read32(BASE + 2), Ok(0x0010_0093));
        debugger.stopped(b"S05");
        debugger.mode = Mode::Continue;
        assert!(debugger.before_step(&hart, &bus));
        debugger.mode = Mode::Step;
        assert!(!debugger.before_step(&hart, &bus));
        let mut cycles = 0;
        step(&mut hart, &mut bus, &mut cycles);
        assert_eq!(hart.pc, BASE + 6);
        assert_eq!(hart.regs.get(1), 1);
        assert_eq!(cycles, 1);
        bus.ram.load(BASE + 6, &0x9002u16.to_le_bytes()).unwrap();
        assert!(debugger.before_step(&hart, &bus));
        bus.ram
            .load(BASE + 6, &0x0010_0073u32.to_le_bytes())
            .unwrap();
        assert!(debugger.before_step(&hart, &bus));
        assert_eq!(hart.cycle, 1);
    }

    #[test]
    fn socket_ack_nak_retransmission_and_no_ack_transition() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        let mut connection = Connection::new(server).unwrap();
        connection.control(b'+').unwrap();
        connection.send(b"first", false).unwrap();
        connection.send(b"second", false).unwrap();
        connection.flush().unwrap();
        let mut received = vec![0; 1 + frame(b"first").len()];
        client.read_exact(&mut received).unwrap();
        let mut expected = vec![b'+'];
        expected.extend(frame(b"first"));
        assert_eq!(received, expected);
        connection.acknowledge(false).unwrap();
        connection.flush().unwrap();
        let mut received = vec![0; frame(b"first").len()];
        client.read_exact(&mut received).unwrap();
        assert_eq!(received, frame(b"first"));
        connection.acknowledge(true).unwrap();
        connection.flush().unwrap();
        let mut received = vec![0; frame(b"second").len()];
        client.read_exact(&mut received).unwrap();
        assert_eq!(received, frame(b"second"));
        connection.acknowledge(true).unwrap();
        connection.control(b'+').unwrap();
        connection.send(b"OK", true).unwrap();
        connection.flush().unwrap();
        let mut received = vec![0; 1 + frame(b"OK").len()];
        client.read_exact(&mut received).unwrap();
        assert!(connection.no_ack);
        connection.send(b"one", false).unwrap();
        connection.send(b"two", false).unwrap();
        connection.flush().unwrap();
        let mut received = vec![0; frame(b"one").len() + frame(b"two").len()];
        client.read_exact(&mut received).unwrap();
        let mut expected = frame(b"one");
        expected.extend(frame(b"two"));
        assert_eq!(received, expected);
        assert_eq!(connection.queued_bytes, 0);
    }
}
