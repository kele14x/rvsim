use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BASE: u32 = 0x8000_0000;
const RAM_END: u32 = 0x9000_0000;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(2);
static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rvsim-gdb-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        // Cleanup must not cause a second panic while unwinding a failed test.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn elf32(entry_offset: u32, tohost: bool) -> Vec<u8> {
    elf32_image(entry_offset, tohost, false)
}

fn elf32_image(entry_offset: u32, tohost: bool, pie: bool) -> Vec<u8> {
    let base = if pie { 0 } else { BASE };
    let mut elf = vec![0; 0x3a0];
    elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put16(&mut elf, 16, if pie { 3 } else { 2 });
    put16(&mut elf, 18, 243);
    put32(&mut elf, 20, 1);
    put32(&mut elf, 24, base + entry_offset);
    put32(&mut elf, 28, 52);
    put32(&mut elf, 32, 0x300);
    put32(&mut elf, 36, 5); // EF_RISCV_RVC | EF_RISCV_FLOAT_ABI_DOUBLE
    for (offset, value) in [(40, 52), (42, 32), (44, 1), (46, 40), (48, 4)] {
        put16(&mut elf, offset, value);
    }
    for (offset, value) in [
        (52, 1),
        (56, 0x100),
        (60, base),
        (64, base),
        (68, 0x100),
        (72, 0x100),
        (76, 7),
        (80, 0x1000),
    ] {
        put32(&mut elf, offset, value);
    }
    for (offset, instruction) in [
        (0x00, 0x0070_0093), // addi x1,x0,7
        (0x04, 0x00b0_0113), // addi x2,x0,11
        (0x08, 0x0020_81b3), // add x3,x1,x2
        (0x10, 0x0010_0073), // ebreak
        (0x14, 0x0000_006f), // jal x0,0
        (0x40, 0x0000_0217), // auipc x4,0
        (0x44, 0x0010_0293), // addi x5,x0,1
        (0x48, 0x0a52_2023), // sw x5,0xa0(x4): tohost at BASE+0xe0
        (0x4c, 0x0000_006f),
        (0x60, 0x0010_0073), // standalone ebreak
        (0x64, 0x0013_0313), // addi x6,x6,1
        (0x68, 0x0000_006f),
        (0x80, 0x0012_8293), // addi x5,x5,1
        (0x84, 0xffdf_f06f), // jal x0,-4
    ] {
        put32(&mut elf, 0x100 + offset, instruction);
    }
    put16(&mut elf, 0x10c, 0x0185); // c.addi x3,1
    put16(&mut elf, 0x10e, 0x9186); // c.add x3,x1
    elf[0x1c0..0x1d0].fill(0xa5);
    elf[0x240..0x248].copy_from_slice(b"\0tohost\0");
    if tohost {
        put32(&mut elf, 0x210, 1); // st_name
        put32(&mut elf, 0x214, base + 0xe0);
        put32(&mut elf, 0x218, 8);
        elf[0x21c] = 0x11; // global object
        put16(&mut elf, 0x21e, 1);
    }
    let text = 0x328;
    for (offset, value) in [
        (4, 1),
        (8, 7),
        (12, base),
        (16, 0x100),
        (20, 0x100),
        (32, 4),
    ] {
        put32(&mut elf, text + offset, value);
    }
    let symbols = 0x350;
    for (offset, value) in [
        (4, 2),
        (16, 0x200),
        (20, 32),
        (24, 3),
        (28, 1),
        (32, 4),
        (36, 16),
    ] {
        put32(&mut elf, symbols + offset, value);
    }
    let strings = 0x378;
    for (offset, value) in [(4, 3), (16, 0x240), (20, 8), (32, 1)] {
        put32(&mut elf, strings + offset, value);
    }
    elf
}

fn log(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(file) = File::open(path) {
        // Regular files, not pipes: reads cannot wait for a child to close stdout.
        let _ = file.take(1024 * 1024).read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

struct OutputPipe {
    reader: File,
    // Observe POLLOUT, or prefill stdout while the guest is stopped.
    writer: File,
}

impl OutputPipe {
    fn new() -> Self {
        let mut descriptors = [-1; 2];
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let reader = unsafe { File::from_raw_fd(descriptors[0]) };
        let writer = unsafe { File::from_raw_fd(descriptors[1]) };
        for file in [&reader, &writer] {
            assert_ne!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }
        let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_ne!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            -1
        );
        Self { reader, writer }
    }

    fn pending(&self) -> usize {
        let mut count: libc::c_int = 0;
        assert_eq!(
            unsafe { libc::ioctl(self.reader.as_raw_fd(), libc::FIONREAD, &mut count) },
            0
        );
        usize::try_from(count).unwrap()
    }

    fn wait_full(&self) -> usize {
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut previous = 0;
        let mut unchanged_since = Instant::now();
        loop {
            let pending = self.pending();
            if pending != previous {
                previous = pending;
                unchanged_since = Instant::now();
            }
            let mut descriptor = libc::pollfd {
                fd: self.writer.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            assert_ne!(unsafe { libc::poll(&mut descriptor, 1, 0) }, -1);
            assert_eq!(descriptor.revents & (libc::POLLERR | libc::POLLNVAL), 0);
            // A fixed delay cannot establish pipe fullness without observing backpressure.
            if pending >= 4096
                && descriptor.revents & libc::POLLOUT == 0
                && unchanged_since.elapsed() >= Duration::from_millis(100)
            {
                return pending;
            }
            assert!(
                Instant::now() < deadline,
                "UART stdout PIPE never filled ({pending} bytes)"
            );
            thread::sleep(POLL);
        }
    }

    fn prefill(&mut self) -> usize {
        // The child shares these flags; restore blocking writes before resuming it.
        let fd = self.writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            -1
        );
        let mut count = 0;
        let mut chunk = 4096;
        let bytes = [b'A'; 4096];
        loop {
            match self.writer.write(&bytes[..chunk]) {
                Ok(0) => panic!("stdout prefill returned zero"),
                Ok(written) => count += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && chunk > 1 => chunk = 1,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => panic!("stdout prefill: {error}"),
            }
            assert!(count <= 4 * 1024 * 1024, "stdout PIPE never filled");
        }
        assert_ne!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, -1);
        assert_eq!(self.pending(), count);
        assert_eq!(self.wait_full(), count);
        count
    }

    fn read_bytes(&mut self, expected: usize) -> Vec<u8> {
        assert!(expected <= 4 * 1024 * 1024, "unbounded stdout backlog");
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut bytes = vec![0; expected];
        let mut read = 0;
        while read < expected {
            assert!(
                Instant::now() < deadline,
                "stdout bytes lost: {read}/{expected}"
            );
            match self.reader.read(&mut bytes[read..]) {
                Ok(0) => panic!("stdout PIPE closed prematurely"),
                Ok(count) => read += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => panic!("stdout PIPE read: {error}"),
            }
        }
        bytes
    }

    fn drain_guest_bytes(&mut self, expected: usize) {
        assert!(
            self.read_bytes(expected).iter().all(|byte| *byte == b'A'),
            "non-guest UART bytes"
        );
        assert_eq!(self.pending(), 0, "duplicated UART bytes");
    }
}

struct Simulator {
    child: Child,
    directory: TestDirectory,
    port: Option<u16>,
    output_pipe: Option<OutputPipe>,
}

impl Simulator {
    fn spawn(entry: u32, tohost: bool, arguments: &[&str]) -> Self {
        Self::spawn_with_output(entry, tohost, arguments, false)
    }

    fn spawn_with_output(entry: u32, tohost: bool, arguments: &[&str], piped: bool) -> Self {
        Self::spawn_elf(&elf32(entry, tohost), arguments, piped)
    }

    fn spawn_elf(elf: &[u8], arguments: &[&str], piped: bool) -> Self {
        let directory = TestDirectory::new();
        let firmware = directory.write("guest.elf", elf);
        directory.write("disk.raw", &[0; 512]);
        let output_pipe = piped.then(OutputPipe::new);
        let stdout = output_pipe.as_ref().map_or_else(
            || Stdio::from(File::create(directory.0.join("stdout")).unwrap()),
            |pipe| Stdio::from(pipe.writer.try_clone().unwrap()),
        );
        let stderr = File::create(directory.0.join("stderr")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rvsim-cli"));
        command
            .arg(firmware)
            .args(["--max-cycles", "18446744073709551615"])
            .env_remove("RVSIM_TRACE")
            .env_remove("RVSIM_SBI_LOG")
            .env_remove("RVSIM_UART_TRACE")
            .env("TMPDIR", &directory.0)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        for argument in arguments {
            if *argument == "@disk" {
                command.arg(directory.0.join("disk.raw"));
            } else {
                command.arg(argument);
            }
        }
        // Establish ownership immediately after spawn, before any fallible wait.
        Self {
            child: command.spawn().unwrap(),
            directory,
            port: None,
            output_pipe,
        }
    }

    fn start(entry: u32, tohost: bool, extra: &[&str]) -> Self {
        let mut arguments = vec!["--gdb", "0"];
        arguments.extend_from_slice(extra);
        let mut simulator = Self::spawn(entry, tohost, &arguments);
        simulator.listening_port();
        simulator
    }

    fn stdout(&self) -> String {
        log(&self.directory.0.join("stdout"))
    }

    fn stderr(&self) -> String {
        log(&self.directory.0.join("stderr"))
    }

    fn listening_port(&mut self) -> u16 {
        if let Some(port) = self.port {
            return port;
        }
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            let stderr = self.stderr();
            for line in stderr.lines() {
                if let Some(port) = line.strip_prefix("GDB listening on 127.0.0.1:") {
                    let port: u16 = port.parse().expect("numeric actual GDB port");
                    assert_ne!(port, 0, "--gdb 0 must report the allocated port");
                    self.port = Some(port);
                    return port;
                }
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("CLI exited before listening: {status}\nstderr: {stderr}");
            }
            assert!(Instant::now() < deadline, "no GDB listening line: {stderr}");
            thread::sleep(POLL);
        }
    }

    fn connect(&mut self) -> Rsp {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.listening_port()));
        let stream = TcpStream::connect_timeout(&address, IO_TIMEOUT).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_nonblocking(true).unwrap();
        Rsp { stream, ack: true }
    }

    fn wait(&mut self) -> ExitStatus {
        self.wait_with_timeout(PROCESS_TIMEOUT)
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "CLI did not exit within {timeout:?}\nstdout: {}\nstderr: {}",
                self.stdout(),
                self.stderr()
            );
            thread::sleep(POLL);
        }
    }

    fn assert_alive(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "guest should be paused, not exited: {}",
            self.stderr()
        );
    }

    fn sigterm(&mut self) {
        // libc is already a CLI dependency; no shell or external kill utility.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
    }

    fn assert_pass(&mut self) {
        let status = self.wait();
        assert!(status.success(), "{status}: {}", self.stderr());
        assert_eq!(self.stdout().trim(), "PASS");
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!(
                "GDB child stdout: {}\nGDB child stderr: {}",
                self.stdout(),
                self.stderr()
            );
        }
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                thread::sleep(POLL);
            }
        }
        // TestDirectory then removes all guest/log files, including on panic.
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        write!(&mut text, "{byte:02x}").unwrap();
    }
    text
}

fn unhex(bytes: &[u8]) -> Vec<u8> {
    assert_eq!(bytes.len() % 2, 0, "odd hex response: {bytes:?}");
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for byte in payload {
        if matches!(*byte, b'$' | b'#' | b'}' | b'*') {
            encoded.push(b'}');
            encoded.push(*byte ^ 0x20);
        } else {
            encoded.push(*byte);
        }
    }
    let checksum = encoded
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    let mut packet = vec![b'$'];
    packet.extend_from_slice(&encoded);
    packet.extend_from_slice(format!("#{checksum:02x}").as_bytes());
    packet
}

#[derive(Debug, PartialEq)]
enum Event {
    Ack(bool),
    Packet(Vec<u8>),
}

struct Rsp {
    stream: TcpStream,
    ack: bool,
}

impl Rsp {
    fn write_until(&mut self, mut bytes: &[u8], deadline: Instant) {
        while !bytes.is_empty() {
            assert!(Instant::now() < deadline, "RSP write deadline exceeded");
            match self.stream.write(bytes) {
                Ok(0) => panic!("RSP socket closed during write"),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => panic!("RSP write: {error}"),
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.write_until(bytes, Instant::now() + IO_TIMEOUT);
    }

    fn byte(&mut self, deadline: Instant) -> u8 {
        let mut byte = [0];
        loop {
            assert!(Instant::now() < deadline, "RSP read deadline exceeded");
            match self.stream.read(&mut byte) {
                Ok(0) => panic!("RSP socket closed before expected response"),
                Ok(_) => return byte[0],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => panic!("RSP read: {error}"),
            }
        }
    }

    fn event_until(&mut self, deadline: Instant) -> Event {
        match self.byte(deadline) {
            b'+' => Event::Ack(true),
            b'-' => Event::Ack(false),
            b'$' => {
                let mut encoded = Vec::new();
                loop {
                    let byte = self.byte(deadline);
                    if byte == b'#' {
                        break;
                    }
                    encoded.push(byte);
                    assert!(encoded.len() <= 1024 * 1024, "oversized RSP response");
                }
                let checksum = [self.byte(deadline), self.byte(deadline)];
                let received = unhex(&checksum)[0];
                let expected = encoded.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
                assert_eq!(received, expected, "bad server checksum: {encoded:?}");
                let mut decoded = Vec::new();
                let mut index = 0;
                while index < encoded.len() {
                    match encoded[index] {
                        b'}' => {
                            index += 1;
                            assert!(index < encoded.len(), "truncated RSP escape");
                            decoded.push(encoded[index] ^ 0x20);
                        }
                        b'*' => {
                            index += 1;
                            assert!(index < encoded.len(), "truncated RSP run length");
                            let previous = *decoded.last().expect("RLE needs preceding byte");
                            let count = encoded[index].checked_sub(29).expect("invalid RLE");
                            decoded.extend(std::iter::repeat_n(previous, usize::from(count)));
                        }
                        byte => decoded.push(byte),
                    }
                    index += 1;
                }
                Event::Packet(decoded)
            }
            byte => panic!("unexpected RSP framing byte: {byte:#x}"),
        }
    }

    fn event(&mut self) -> Event {
        self.event_until(Instant::now() + IO_TIMEOUT)
    }

    fn send(&mut self, payload: &[u8]) {
        self.write(&frame(payload));
        if self.ack {
            assert_eq!(self.event(), Event::Ack(true), "command ACK: {payload:?}");
        }
    }

    fn receive_unacked(&mut self) -> Vec<u8> {
        let Event::Packet(reply) = self.event() else {
            panic!("expected an RSP packet, not an ACK");
        };
        reply
    }

    fn receive(&mut self) -> Vec<u8> {
        let reply = self.receive_unacked();
        if self.ack {
            self.write(b"+");
        }
        reply
    }

    fn command(&mut self, command: &str) -> Vec<u8> {
        self.send(command.as_bytes());
        self.receive()
    }

    fn ok(&mut self, command: &str) {
        assert_eq!(self.command(command), b"OK", "{command}");
    }

    fn error(&mut self, command: &[u8]) {
        self.send(command);
        assert_error(&self.receive());
    }

    fn no_ack(&mut self) {
        self.ok("QStartNoAckMode");
        self.ack = false;
        // The next read must be '$', not '+', proving no-ACK really took effect.
        assert_stop(&self.command("?"), 5);
    }

    fn register(&mut self, number: u32) -> Vec<u8> {
        unhex(&self.command(&format!("p{number:x}")))
    }

    fn u32_register(&mut self, number: u32) -> u32 {
        let value: [u8; 4] = self
            .register(number)
            .try_into()
            .expect("RV32 register width");
        u32::from_le_bytes(value)
    }

    fn set_u32(&mut self, number: u32, value: u32) {
        self.ok(&format!("P{number:x}={}", hex(&value.to_le_bytes())));
    }

    fn memory(&mut self, address: u32, length: usize) -> Vec<u8> {
        unhex(&self.command(&format!("m{address:x},{length:x}")))
    }

    fn write_memory(&mut self, address: u32, bytes: &[u8]) {
        self.ok(&format!("M{address:x},{:x}:{}", bytes.len(), hex(bytes)));
    }

    fn quiet(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        let mut byte = [0];
        while Instant::now() < deadline {
            match self.stream.peek(&mut byte) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(0) => panic!("running/paused connection closed unexpectedly"),
                Ok(_) => panic!("unexpected unsolicited response: {byte:?}"),
                Err(error) => panic!("RSP peek: {error}"),
            }
        }
    }

    fn xml(&mut self, chunk: usize) -> String {
        let mut xml = Vec::new();
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "target.xml transfer deadline");
            let reply = self.command(&format!(
                "qXfer:features:read:target.xml:{:x},{chunk:x}",
                xml.len()
            ));
            assert!(!reply.is_empty(), "missing qXfer XML support");
            assert!(matches!(reply[0], b'm' | b'l'), "XML reply: {reply:?}");
            assert!(reply.len() - 1 <= chunk, "qXfer exceeded requested length");
            xml.extend_from_slice(&reply[1..]);
            assert!(xml.len() <= 65536, "unbounded target XML");
            if reply[0] == b'l' {
                break;
            }
            assert!(reply.len() > 1, "qXfer made no progress");
        }
        assert_eq!(
            self.command(&format!(
                "qXfer:features:read:target.xml:{:x},11",
                xml.len()
            )),
            b"l",
            "transfer at EOF must terminate"
        );
        String::from_utf8(xml).unwrap()
    }
}

fn assert_error(reply: &[u8]) {
    assert!(
        reply.len() >= 3 && reply[0] == b'E' && reply[1..3].iter().all(u8::is_ascii_hexdigit),
        "expected RSP error, got {:?}",
        String::from_utf8_lossy(reply)
    );
}

fn assert_stop(reply: &[u8], signal: u8) {
    assert!(reply.len() >= 3, "short stop response: {reply:?}");
    assert!(matches!(reply[0], b'S' | b'T'), "not a stop: {reply:?}");
    assert_eq!(unhex(&reply[1..3]), [signal], "stop response: {reply:?}");
    if reply[0] == b'S' {
        assert_eq!(reply.len(), 3);
    }
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let after = tag.split_once(&format!("{name}="))?.1;
    let quote = after.chars().next()?;
    assert!(matches!(quote, '\'' | '"'), "invalid XML attribute: {tag}");
    after[1..].split_once(quote).map(|(value, _)| value)
}

fn register_layout(xml: &str) -> BTreeMap<u32, usize> {
    assert!(xml.contains("riscv:rv32"), "wrong architecture: {xml}");
    let mut layout = BTreeMap::new();
    let mut next = 0;
    for after in xml.split("<reg ").skip(1) {
        let tag = after.split_once('>').expect("unterminated register XML").0;
        let number = attribute(tag, "regnum").map_or(next, |value| value.parse().unwrap());
        let bits: usize = attribute(tag, "bitsize").expect("bitsize").parse().unwrap();
        assert_eq!(bits % 8, 0);
        assert!(
            layout.insert(number, bits / 8).is_none(),
            "duplicate regnum"
        );
        if number == 32 {
            assert_eq!(attribute(tag, "name"), Some("pc"));
        }
        if number == 65 {
            assert_eq!(attribute(tag, "name"), Some("fcsr"));
        }
        next = number + 1;
    }
    for number in 0..=32 {
        assert_eq!(layout.get(&number), Some(&4), "RV32 x/pc register {number}");
    }
    if layout.contains_key(&33) {
        for number in 33..=64 {
            assert_eq!(layout.get(&number), Some(&8), "FP64 register {number}");
        }
        assert_eq!(layout.get(&65), Some(&4), "fcsr65 width");
        assert_eq!(layout.len(), 66, "unexpected target registers: {xml}");
    } else {
        assert_eq!(layout.len(), 33, "partial FP declaration: {xml}");
    }
    layout
}

fn kill_debugger(rsp: &mut Rsp, simulator: &mut Simulator) {
    // RSP k has no reply. Even an ACK is optional if the target closes promptly.
    rsp.write(&frame(b"k"));
    let status = simulator.wait();
    assert!(
        status.success(),
        "k should exit normally: {status}: {}",
        simulator.stderr()
    );
}

#[test]
fn gdb_arguments_are_decimal_u16_unique_and_exclusive_with_every_smoke() {
    let mut invalid = vec![vec!["--gdb"], vec!["--gdb", "0", "--gdb", "0"]];
    for port in [
        "",
        "-1",
        "+1",
        "65536",
        "4294967296",
        "0x1234",
        "1.0",
        "1e2",
        "1_000",
        " 1",
        "1 ",
        "１２",
        "NaN",
    ] {
        invalid.push(vec!["--gdb", port]);
    }
    for smoke in ["--linux-smoke", "--storage-smoke", "--rootfs-smoke"] {
        invalid.push(vec!["--gdb", "0", smoke, "1", "--disk-ro", "@disk"]);
        invalid.push(vec![smoke, "1", "--disk-ro", "@disk", "--gdb", "0"]);
    }
    for arguments in invalid {
        let mut simulator = Simulator::spawn(0x80, false, &arguments);
        assert_eq!(
            simulator.wait().code(),
            Some(2),
            "arguments: {arguments:?}\n{}",
            simulator.stderr()
        );
        assert!(!simulator.stderr().contains("GDB listening on"));
    }
}

#[test]
fn handshake_chunked_target_xml_threads_and_no_ack() {
    let mut simulator = Simulator::start(0x40, true, &[]);
    // A pass fixture proves the simulator waits even before a debugger connects.
    simulator.assert_alive();
    assert!(simulator.stdout().is_empty());
    let mut rsp = simulator.connect();
    rsp.quiet(Duration::from_millis(30));
    assert_stop(&rsp.command("?"), 5);
    assert_eq!(rsp.u32_register(32), BASE + 0x40);
    assert_eq!(rsp.u32_register(5), 0);
    let supported = String::from_utf8(rsp.command("qSupported:qXfer:features:read+")).unwrap();
    for feature in ["qXfer:features:read+", "QStartNoAckMode+"] {
        assert!(
            supported.split(';').any(|item| item == feature),
            "{supported}"
        );
    }
    let packet_size = supported
        .split(';')
        .find_map(|item| item.strip_prefix("PacketSize="))
        .expect("PacketSize");
    assert!(usize::from_str_radix(packet_size, 16).unwrap() > 0);
    let xml = rsp.xml(17);
    let layout = register_layout(&xml);
    assert_eq!(rsp.xml(511), xml, "chunk size changed XML");
    assert_eq!(
        unhex(&rsp.command("g")).len(),
        layout.values().sum::<usize>()
    );
    assert_eq!(rsp.command("qfThreadInfo"), b"m1");
    assert_eq!(rsp.command("qsThreadInfo"), b"l");
    assert_eq!(rsp.command("qC"), b"QC1");
    for command in ["Hg0", "Hg1", "Hc1", "Hc-1", "T1"] {
        rsp.ok(command);
    }
    assert_error(&rsp.command("T2"));
    assert!(rsp.command("qRvsimUnknownProbe").is_empty());
    let actions = String::from_utf8(rsp.command("vCont?")).unwrap();
    assert!(actions.split(';').any(|action| action == "s"), "{actions}");
    assert!(actions.split(';').any(|action| action == "c"), "{actions}");
    rsp.no_ack();
    assert_eq!(rsp.command("qC"), b"QC1");
    assert!(rsp.command("qRvsimUnknownProbe").is_empty());
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn q_offsets_are_zero_for_fixed_elf_even_with_ignored_load_base() {
    for extra in [vec![], vec!["--load-base", "0x81234000"]] {
        let mut simulator = Simulator::start(0x40, false, &extra);
        let mut rsp = simulator.connect();
        assert_stop(&rsp.command("?"), 5);
        assert_eq!(rsp.command("qOffsets"), b"Text=0;Data=0;Bss=0");
        assert_eq!(rsp.u32_register(32), BASE + 0x40);
        assert_eq!(rsp.u32_register(4), 0, "guest must start paused");
        assert_eq!(rsp.memory(BASE + 0x40, 4), 0x0000_0217u32.to_le_bytes());
        assert_stop(&rsp.command("s"), 5);
        assert_eq!(rsp.u32_register(32), BASE + 0x44);
        assert_eq!(rsp.u32_register(4), BASE + 0x40);
        assert_eq!(rsp.command("qOffsets"), b"Text=0;Data=0;Bss=0");
        if !extra.is_empty() {
            assert!(simulator.stderr().contains("ignored (ELF is not PIE)"));
        }
        kill_debugger(&mut rsp, &mut simulator);
    }
}

#[test]
fn q_offsets_match_pie_load_base_not_entry_or_current_pc() {
    for (load_base, extra) in [
        (BASE, vec![]),
        (0x8123_4000, vec!["--load-base", "0x81234000"]),
    ] {
        for entry in [0, 0x40] {
            let elf = elf32_image(entry, false, true);
            let mut arguments = vec!["--gdb", "0"];
            arguments.extend_from_slice(&extra);
            let mut simulator = Simulator::spawn_elf(&elf, &arguments, false);
            let mut rsp = simulator.connect();
            let offsets = format!("Text={load_base:x};Data={load_base:x};Bss={load_base:x}");
            assert_stop(&rsp.command("?"), 5);
            assert_eq!(rsp.command("qOffsets"), offsets.as_bytes());
            assert_eq!(rsp.u32_register(32), load_base + entry);
            assert_eq!(rsp.u32_register(1), 0, "guest must start paused");
            assert_eq!(rsp.u32_register(4), 0, "guest must start paused");
            assert_eq!(rsp.memory(load_base, 0x18), elf[0x100..0x118]);
            assert_eq!(rsp.memory(load_base + 0xc0, 16), [0xa5; 16]);
            assert_stop(&rsp.command("s"), 5);
            assert_eq!(rsp.u32_register(32), load_base + entry + 4);
            if entry == 0 {
                assert_eq!(rsp.u32_register(1), 7);
            } else {
                assert_eq!(rsp.u32_register(4), load_base + entry);
            }
            assert_eq!(rsp.command("qOffsets"), offsets.as_bytes());

            rsp.set_u32(32, load_base + 0x80);
            assert_eq!(rsp.command("qOffsets"), offsets.as_bytes());
            rsp.ok(&format!("Z0,{:x},4", load_base + 0x84));
            assert_stop(&rsp.command("c"), 5);
            assert_eq!(rsp.u32_register(32), load_base + 0x84);
            assert_eq!(rsp.u32_register(5), 1);
            assert_eq!(rsp.command("qOffsets"), offsets.as_bytes());
            assert_eq!(rsp.memory(load_base + 0x80, 8), elf[0x180..0x188]);
            kill_debugger(&mut rsp, &mut simulator);
        }
    }
}

#[test]
fn register_packets_round_trip_integer_pc_and_declared_fp64() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    let layout = register_layout(&rsp.xml(127));
    let initial = unhex(&rsp.command("g"));
    assert_eq!(initial.len(), layout.values().sum::<usize>());
    let mut offset = 0;
    for (&number, &width) in &layout {
        assert_eq!(
            rsp.register(number),
            initial[offset..offset + width],
            "p{number:x} vs g"
        );
        offset += width;
    }
    assert_eq!(rsp.u32_register(32), BASE);
    for number in 0..32 {
        rsp.set_u32(number, 0x1020_3000 + number);
        assert_eq!(
            rsp.u32_register(number),
            if number == 0 { 0 } else { 0x1020_3000 + number }
        );
    }
    rsp.set_u32(32, BASE + 0xc);
    assert_eq!(rsp.u32_register(32), BASE + 0xc); // p20/P20, not decimal 20
    if layout.contains_key(&33) {
        for number in 33..=64 {
            let value = (0x3ff0_1234_5678_0000u64 + u64::from(number)).to_le_bytes();
            rsp.ok(&format!("P{number:x}={}", hex(&value)));
            assert_eq!(rsp.register(number), value, "FP P/p {number}");
        }
        rsp.set_u32(65, 0x21);
        assert_eq!(rsp.u32_register(65), 0x21);
    }
    let mut expected = Vec::new();
    for (&number, &width) in &layout {
        let value = match number {
            0 => 0xdead_beef,
            1..=31 => 0x5060_7000 + u64::from(number),
            32 => u64::from(BASE + 8),
            33..=64 => 0x4000_9876_5432_0000 + u64::from(number),
            65 => 0x40,
            _ => unreachable!(),
        };
        expected.extend_from_slice(&value.to_le_bytes()[..width]);
    }
    rsp.ok(&format!("G{}", hex(&expected)));
    expected[..4].fill(0); // x0 ignores writes in both P and G.
    assert_eq!(unhex(&rsp.command("g")), expected);
    offset = 0;
    for (&number, &width) in &layout {
        assert_eq!(rsp.register(number), expected[offset..offset + width]);
        offset += width;
    }
    let stable = rsp.command("g");
    let mut poisoned = expected.clone();
    poisoned[4..8].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    for malformed in [
        format!("G{}", hex(&poisoned[..poisoned.len() - 1])),
        format!("G{}00", hex(&poisoned)),
        format!("G{}zz", hex(&poisoned[..poisoned.len() - 1])),
        "P1=1122".into(),
        "P1=1122334455".into(),
        "P1=112233zz".into(),
        "Pffff=00000000".into(),
    ] {
        rsp.error(malformed.as_bytes());
        assert_eq!(
            rsp.command("g"),
            stable,
            "partial register write: {malformed}"
        );
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn ram_hex_binary_writes_and_errors_are_preflighted_atomically() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    let address = BASE + 0xc0;
    assert_eq!(rsp.memory(address, 16), [0xa5; 16]);
    let binary = [0, b'$', b'#', b'}', b'*', 3, 0xff, 0x80];
    rsp.ok(&format!("M{address:x},8:{}", hex(&binary)));
    assert_eq!(rsp.memory(address, 8), binary);
    let mut packet = format!("X{:x},8:", address + 8).into_bytes();
    packet.extend_from_slice(&binary);
    rsp.send(&packet);
    assert_eq!(rsp.receive(), b"OK");
    let stable = [binary, binary].concat();
    assert_eq!(rsp.memory(address, 16), stable);
    let last = RAM_END - 16;
    let code = rsp.memory(BASE, 0x18);
    rsp.ok(&format!("M{last:x},10:{}", hex(&[0x5a; 16])));
    for malformed in [
        format!("M{address:x},4:0102"),
        format!("M{address:x},2:010203"),
        format!("M{address:x},4:010203zz"),
        format!("M{address:x},10000000:01"),
        format!("M{address:x},100000000:01"),
        format!("M{address:x},fffffffffffffffff:01"),
        format!("M{:x},4:01020304", RAM_END - 2),
        "Mffffffff,2:0102".into(),
        "M100000000,1:01".into(),
        "M7fffffff,2:0102".into(),
        "M10000000,1:41".into(),      // UART, not RAM
        "M2000000,4:01020304".into(), // CLINT
        "Mc000000,4:01020304".into(), // PLIC
        "M800000c0,4".into(),
        "M800000c0,-1:01".into(),
    ] {
        rsp.error(malformed.as_bytes());
        assert_eq!(
            rsp.memory(address, 16),
            stable,
            "partial M write: {malformed}"
        );
        assert_eq!(
            rsp.memory(last, 16),
            [0x5a; 16],
            "end-of-RAM partial write: {malformed}"
        );
        assert_eq!(
            rsp.memory(BASE, code.len()),
            code,
            "start-of-RAM partial M: {malformed}"
        );
        assert!(
            simulator.stdout().is_empty(),
            "invalid M reached UART: {malformed}"
        );
    }
    for (header, bytes) in [
        (format!("X{address:x},4:"), vec![1, 2]),
        (format!("X{address:x},2:"), vec![1, 2, 3]),
        (format!("X{address:x},10000000:"), vec![1]),
        (format!("X{address:x},100000000:"), vec![1]),
        (format!("X{:x},4:", RAM_END - 2), vec![1, 2, 3, 4]),
        ("Xffffffff,2:".into(), vec![1, 2]),
        ("X7fffffff,2:".into(), vec![1, 2]),
        ("X100000000,1:".into(), vec![1]),
        ("X10000000,1:".into(), vec![b'A']),
        ("X2000000,4:".into(), vec![1, 2, 3, 4]),
        ("Xc000000,4:".into(), vec![1, 2, 3, 4]),
    ] {
        let mut packet = header.as_bytes().to_vec();
        packet.extend(bytes);
        rsp.error(&packet);
        assert_eq!(rsp.memory(address, 16), stable, "partial X write: {header}");
        assert_eq!(
            rsp.memory(last, 16),
            [0x5a; 16],
            "end-of-RAM partial X: {header}"
        );
        assert_eq!(
            rsp.memory(BASE, code.len()),
            code,
            "start-of-RAM partial X: {header}"
        );
        assert!(
            simulator.stdout().is_empty(),
            "invalid X reached UART: {header}"
        );
    }
    for malformed in [
        "m10000000,1",
        "m2000000,4",
        "mc000000,4",
        "m7fffffff,2",
        "m90000000,1",
        "m8ffffffe,4",
        "mffffffff,2",
        "m100000000,1",
        "m80000000,100000000",
        "m80000000,10000000",
        "m80000000,fffffffffffffffff",
        "m80000000,-1",
        "m80000000",
        "mzz,1",
    ] {
        rsp.error(malformed.as_bytes());
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn binary_memory_writes_use_full_negotiated_packet_size_and_keep_limits() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    let supported = String::from_utf8(rsp.command("qSupported")).unwrap();
    let packet_size = supported
        .split(';')
        .find_map(|item| item.strip_prefix("PacketSize="))
        .map(|size| usize::from_str_radix(size, 16).unwrap())
        .expect("PacketSize");
    assert_eq!(packet_size, 4096);
    let address = BASE + 0x1000;
    let read_limit = packet_size / 2;
    let header_len = format!("X{address:x},{:x}:", read_limit + 1).len();
    let max_len = packet_size - header_len;
    for len in [2048, 2049, max_len] {
        for pattern in [b"A".as_slice(), b"$#}*", b"$#}*\x00\x03\xff\x80"] {
            let bytes: Vec<_> = pattern.iter().copied().cycle().take(len).collect();
            let mut packet = format!("X{address:x},{len:x}:").into_bytes();
            packet.extend_from_slice(&bytes);
            assert_eq!(packet.len(), header_len + len);
            rsp.send(&packet);
            assert_eq!(rsp.receive(), b"OK", "X length {len}");
            for (index, chunk) in bytes.chunks(read_limit).enumerate() {
                let reply = rsp.command(&format!(
                    "m{:x},{:x}",
                    address + (index * read_limit) as u32,
                    chunk.len()
                ));
                assert_eq!(unhex(&reply), chunk);
                assert!(reply.len() <= packet_size);
            }
        }
    }
    rsp.error(format!("m{address:x},{:x}", read_limit + 1).as_bytes());
    let stable: Vec<_> = (0..max_len)
        .map(|index| b"$#}*\x00\x03\xff\x80"[index % 8])
        .collect();
    for pattern in [b"A".as_slice(), b"$#}*"] {
        let mut packet = format!("X{address:x},{:x}:", max_len + 1).into_bytes();
        packet.extend(pattern.iter().copied().cycle().take(max_len + 1));
        assert_eq!(packet.len(), packet_size + 1);
        rsp.write(&frame(&packet));
        assert_eq!(rsp.event(), Event::Ack(false), "oversized X must be NAKed");
        assert_eq!(rsp.command("qC"), b"QC1", "recover after oversized X");
        for (index, chunk) in stable.chunks(read_limit).enumerate() {
            assert_eq!(
                rsp.memory(address + (index * read_limit) as u32, chunk.len()),
                chunk,
                "oversized X partially changed RAM"
            );
        }
    }
    let last = RAM_END - read_limit as u32;
    let mut seed = format!("X{last:x},{read_limit:x}:").into_bytes();
    seed.extend(vec![0x5a; read_limit]);
    rsp.send(&seed);
    assert_eq!(rsp.receive(), b"OK");
    for address in [last, u32::MAX - read_limit as u32 + 1] {
        let mut packet = format!("X{address:x},{:x}:", read_limit + 1).into_bytes();
        packet.extend(vec![b'A'; read_limit + 1]);
        assert!(packet.len() <= packet_size);
        rsp.error(&packet);
        assert_eq!(rsp.memory(last, read_limit), vec![0x5a; read_limit]);
    }
    assert!(simulator.stdout().is_empty(), "invalid X reached MMIO");
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn checksum_nak_response_retransmission_fragmentation_and_coalescing() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    let mut corrupt = frame(b"P1=78563412");
    let last = corrupt.len() - 1;
    corrupt[last] = if corrupt[last] == b'0' { b'1' } else { b'0' };
    rsp.write(&corrupt);
    assert_eq!(rsp.event(), Event::Ack(false), "bad checksum must be NAKed");
    assert_eq!(rsp.u32_register(1), 0, "bad checksum must not execute P");
    rsp.set_u32(1, 0x1234_5678); // valid retransmission
    rsp.send(b"p1");
    let first = rsp.event(); // Do not ACK the response yet.
    assert_eq!(first, Event::Packet(b"78563412".to_vec()));
    rsp.write(b"-");
    assert_eq!(rsp.event(), first, "NAK must retransmit the previous reply");
    rsp.write(b"+");
    let packet = frame(b"qC");
    let deadline = Instant::now() + IO_TIMEOUT;
    rsp.write_until(&packet[..2], deadline);
    rsp.quiet(Duration::from_millis(20)); // force an incomplete first receive
    for byte in &packet[2..packet.len() - 1] {
        rsp.write_until(&[*byte], deadline);
    }
    rsp.quiet(Duration::from_millis(20)); // checksum itself is also fragmented
    rsp.write_until(&packet[packet.len() - 1..], deadline);
    assert_eq!(rsp.event(), Event::Ack(true));
    assert_eq!(rsp.receive(), b"QC1");
    let mut packets = frame(b"qRvsimUnknownProbe");
    packets.extend(frame(b"p1"));
    rsp.write(&packets);
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut acknowledgements = 0;
    let mut replies = Vec::new();
    while acknowledgements < 2 || replies.len() < 2 {
        match rsp.event_until(deadline) {
            Event::Ack(true) => acknowledgements += 1,
            Event::Ack(false) => panic!("valid coalesced packet NAKed"),
            Event::Packet(reply) => {
                replies.push(reply);
                rsp.write_until(b"+", deadline);
            }
        }
    }
    assert_eq!(acknowledgements, 2);
    assert_eq!(replies, [Vec::new(), b"78563412".to_vec()]);
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn rv32_and_rvc_single_step_and_resume_pc_arguments() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    assert_eq!(rsp.u32_register(32), BASE);
    assert_eq!(rsp.u32_register(1), 0);
    assert_stop(&rsp.command("s"), 5);
    assert_eq!(rsp.u32_register(1), 7);
    assert_eq!(rsp.u32_register(32), BASE + 4);
    assert_stop(&rsp.command("vCont;s"), 5);
    assert_eq!(rsp.u32_register(2), 11);
    assert_eq!(rsp.u32_register(32), BASE + 8);
    rsp.set_u32(32, BASE + 0x80);
    assert_stop(&rsp.command(&format!("s{:x}", BASE + 8)), 5);
    assert_eq!(rsp.u32_register(3), 18);
    assert_eq!(rsp.u32_register(32), BASE + 0xc);
    assert_stop(&rsp.command("s"), 5);
    assert_eq!(rsp.u32_register(3), 19);
    assert_eq!(rsp.u32_register(32), BASE + 0xe);
    assert_stop(&rsp.command("vCont;s:1"), 5);
    assert_eq!(rsp.u32_register(3), 26);
    assert_eq!(rsp.u32_register(32), BASE + 0x10);
    rsp.ok(&format!("Z0,{:x},4", BASE + 0x80));
    assert_stop(&rsp.command(&format!("c{:x}", BASE + 0x80)), 5);
    assert_eq!(rsp.u32_register(32), BASE + 0x80);
    assert_eq!(
        rsp.u32_register(5),
        0,
        "cPC must stop before breakpoint instruction"
    );
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn logical_software_and_hardware_breakpoints_do_not_patch_code_and_step_over() {
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    let original = rsp.memory(BASE, 0x18);
    for kind in [0, 1] {
        for (offset, length, before, after, next) in [(8, 4, 0, 18, 12), (12, 2, 18, 19, 14)] {
            for number in 1..=3 {
                rsp.set_u32(number, 0);
            }
            rsp.set_u32(32, BASE);
            let breakpoint = format!("{kind},{:x},{length}", BASE + offset);
            rsp.ok(&format!("Z{breakpoint}"));
            assert_eq!(rsp.memory(BASE, original.len()), original, "Z patched code");
            let resume = if kind == 0 { "c" } else { "vCont;c:1" };
            assert_stop(&rsp.command(resume), 5);
            assert_eq!(
                rsp.u32_register(32),
                BASE + offset,
                "stop must precede execution"
            );
            assert_eq!(rsp.u32_register(3), before);
            assert_stop(&rsp.command("s"), 5);
            assert_eq!(
                rsp.u32_register(32),
                BASE + next,
                "s must cross active breakpoint"
            );
            assert_eq!(rsp.u32_register(3), after);
            rsp.ok(&format!("z{breakpoint}"));
            assert_eq!(rsp.memory(BASE, original.len()), original, "z patched code");
            rsp.set_u32(32, BASE);
            rsp.set_u32(3, 0);
            // Reach a later stop, proving the deleted breakpoint no longer fires.
            rsp.ok(&format!("Z0,{:x},4", BASE + 0x10));
            assert_stop(&rsp.command("vCont;c"), 5);
            assert_eq!(rsp.u32_register(32), BASE + 0x10);
            assert_eq!(rsp.u32_register(3), 26);
            rsp.ok(&format!("z0,{:x},4", BASE + 0x10));
            assert_eq!(rsp.memory(BASE, original.len()), original);
        }
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn asynchronous_ctrl_c_stops_running_guest_and_allows_register_edits_and_resume() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    for resume in ["c", "vCont;c"] {
        rsp.send(resume.as_bytes()); // Resume ACK only; stop reply is asynchronous.
        rsp.quiet(Duration::from_millis(30));
        rsp.write(&[3]);
        assert_stop(&rsp.receive(), 2);
        simulator.assert_alive();
        assert_stop(&rsp.command("?"), 2);
        let pc = rsp.u32_register(32);
        assert!(
            [BASE + 0x80, BASE + 0x84].contains(&pc),
            "interrupted PC {pc:#x}"
        );
        assert_ne!(
            rsp.u32_register(5),
            0,
            "continue did not execute guest loop"
        );
        rsp.set_u32(5, 0);
        rsp.set_u32(32, BASE + 0x80);
        assert_eq!(rsp.u32_register(5), 0);
        assert_eq!(rsp.u32_register(32), BASE + 0x80);
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn regression_vcont_leftmost_continue_wins_including_unknown_threads() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    for command in [
        "vCont;c;s:1",
        "vCont;c:-1;s:1",
        "vCont;s:2;c:1",
        "vCont;c;c:1",
    ] {
        rsp.set_u32(32, BASE + 0x80);
        rsp.set_u32(5, 0);
        rsp.send(command.as_bytes());
        rsp.quiet(Duration::from_millis(50));
        rsp.write(&[3]);
        assert_stop(&rsp.receive(), 2);
        assert_ne!(rsp.u32_register(5), 0, "{command} did not continue");
        simulator.assert_alive();
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn regression_vcont_leftmost_step_wins_including_unknown_threads() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    for command in [
        "vCont;s;c:1",
        "vCont;s:1;c:-1",
        "vCont;c:2;s:1",
        "vCont;s:1;s:-1",
    ] {
        rsp.set_u32(32, BASE + 0x80);
        rsp.set_u32(5, 0);
        assert_stop(&rsp.command(command), 5);
        assert_eq!(rsp.u32_register(32), BASE + 0x84, "{command}");
        assert_eq!(rsp.u32_register(5), 1, "{command}");
        rsp.quiet(Duration::from_millis(30));
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn regression_running_guest_ignores_second_vcont_step() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    rsp.send(b"c");
    rsp.quiet(Duration::from_millis(30));
    rsp.send(b"vCont;s");
    rsp.quiet(Duration::from_millis(50));
    rsp.write(&[3]);
    assert_stop(&rsp.receive(), 2);
    assert_ne!(rsp.u32_register(5), 0);
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn regression_no_ack_ignores_bare_ack_and_nak_without_reordering() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    rsp.no_ack();
    assert_eq!(rsp.command("qC"), b"QC1");
    for byte in *b"+-" {
        rsp.write(&[byte]);
        rsp.quiet(Duration::from_millis(50));
        assert_eq!(rsp.command("qfThreadInfo"), b"m1");
        assert_eq!(rsp.command("qC"), b"QC1");
    }
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn guest_ebreak_stops_at_original_pc_without_trap_redirection() {
    let mut simulator = Simulator::start(0x60, false, &[]);
    let mut rsp = simulator.connect();
    for resume in ["c", "s", "vCont;c", "vCont;s"] {
        rsp.set_u32(32, BASE + 0x60);
        assert_stop(&rsp.command(resume), 5);
        assert_eq!(
            rsp.u32_register(32),
            BASE + 0x60,
            "EBREAK advanced/trapped PC"
        );
        assert_eq!(rsp.u32_register(6), 0);
    }
    // The debugger can explicitly skip EBREAK and continue stepping.
    rsp.set_u32(32, BASE + 0x64);
    assert_stop(&rsp.command("s"), 5);
    assert_eq!(rsp.u32_register(6), 1);
    assert_eq!(rsp.u32_register(32), BASE + 0x68);
    kill_debugger(&mut rsp, &mut simulator);
}

#[test]
fn tohost_pass_reports_w00_and_cycle_limit_reports_w01_then_exits() {
    let mut simulator = Simulator::start(0x40, true, &[]);
    let mut rsp = simulator.connect();
    assert_eq!(rsp.u32_register(32), BASE + 0x40);
    assert_eq!(rsp.command("c"), b"W00");
    simulator.assert_pass();

    let mut simulator = Simulator::start(0x40, true, &[]);
    let mut rsp = simulator.connect();
    rsp.write_memory(BASE + 0xe0, &3u32.to_le_bytes());
    assert_eq!(rsp.command("c"), b"W01");
    assert_eq!(simulator.wait().code(), Some(1));
    assert!(simulator.stderr().contains("FAIL: test case 1"));
    assert!(!simulator.stdout().contains("PASS"));

    let mut simulator = Simulator::start(0x80, false, &["--max-cycles", "8"]);
    let mut rsp = simulator.connect();
    assert_eq!(rsp.command("vCont;c"), b"W01");
    let status = simulator.wait();
    assert!(!status.success(), "cycle limit exited successfully");
    assert!(!simulator.stdout().contains("PASS"));
}

#[test]
fn detach_returns_ok_disables_breakpoints_and_runs_to_pass_without_disconnect() {
    let mut simulator = Simulator::start(0x40, true, &[]);
    let mut rsp = simulator.connect();
    rsp.ok(&format!("Z0,{:x},4", BASE + 0x40));
    rsp.ok(&format!("Z1,{:x},4", BASE + 0x44));
    rsp.ok("D");
    // Keep the socket open: detach itself, not EOF, must release the guest.
    simulator.assert_pass();
    drop(rsp);
}

#[test]
fn debugger_kill_is_successful_but_disconnect_stopped_or_running_is_failure() {
    let mut simulator = Simulator::start(0x80, false, &[]);
    let mut rsp = simulator.connect();
    kill_debugger(&mut rsp, &mut simulator);
    for running in [false, true] {
        let mut simulator = Simulator::start(0x80, false, &[]);
        let mut rsp = simulator.connect();
        assert_stop(&rsp.command("?"), 5);
        if running {
            rsp.send(b"c");
            rsp.quiet(Duration::from_millis(30));
        }
        rsp.stream.shutdown(Shutdown::Both).unwrap();
        drop(rsp);
        assert!(
            !simulator.wait().success(),
            "disconnect must fail (running={running})"
        );
    }
}

#[test]
fn sigterm_terminates_while_waiting_for_connection_stopped_and_running() {
    for state in ["waiting", "stopped", "running"] {
        let mut simulator = Simulator::start(0x80, false, &[]);
        let mut connection = if state == "waiting" {
            None
        } else {
            Some(simulator.connect())
        };
        if let Some(rsp) = connection.as_mut() {
            assert_stop(&rsp.command("?"), 5);
            if state == "running" {
                rsp.send(b"c");
                rsp.quiet(Duration::from_millis(30));
            }
        }
        simulator.assert_alive();
        simulator.sigterm();
        let status = simulator.wait();
        assert!(
            !status.success(),
            "SIGTERM should not report guest success ({state})"
        );
        drop(connection);
    }
}

#[test]
fn sv32_supervisor_debug_memory_translates_without_leaf_side_effects_and_is_atomic() {
    const VA: u32 = 0x4000_0000;
    let root = BASE + 0x1000;
    let level2 = BASE + 0x2000;
    let code = BASE + 0x3000;
    let data = BASE + 0x5000;
    let alias = VA + 0x2000;
    let leaves = [(code >> 2) | 0x4b, (data >> 2) | 0x09, (level2 >> 2) | 0xc7];
    let table: Vec<u8> = leaves.iter().flat_map(|pte| pte.to_le_bytes()).collect();
    let mut simulator = Simulator::start(0, false, &[]);
    let mut rsp = simulator.connect();
    rsp.write_memory(root + (VA >> 22) * 4, &((level2 >> 2) | 1).to_le_bytes());
    rsp.write_memory(level2, &table);
    rsp.write_memory(code, &0x0000_006fu32.to_le_bytes()); // jal x0,0
    rsp.write_memory(code + 0xff8, &[0x11; 8]);
    rsp.write_memory(BASE + 0x4000, &[0x66; 8]);
    rsp.write_memory(data, &[0x22; 8]);

    let setup = [
        (0x180u32, 0x8000_0000 | (root >> 12)),            // satp
        (0x3b0, (BASE >> 2) | ((RAM_END - BASE) / 8 - 1)), // pmpaddr0: RAM NAPOT
        (0x3a0, 0x1f),                                     // pmpcfg0: RWX
        (0x300, 1 << 11),                                  // mstatus.MPP=S
        (0x341, VA),                                       // mepc
    ];
    let mut instructions = Vec::new();
    for (index, &(csr, value)) in setup.iter().enumerate() {
        let register = index as u32 + 1;
        rsp.set_u32(register, value);
        instructions.extend_from_slice(&((csr << 20) | (register << 15) | 0x1073).to_le_bytes());
    }
    instructions.extend_from_slice(&0x3020_0073u32.to_le_bytes()); // mret
    rsp.write_memory(BASE, &instructions);
    for index in 0..setup.len() {
        assert_stop(&rsp.command("s"), 5);
        assert_eq!(rsp.u32_register(32), BASE + (index as u32 + 1) * 4);
    }
    assert_eq!(rsp.memory(BASE, instructions.len()), instructions);
    assert_eq!(rsp.memory(level2, table.len()), table);
    assert_eq!(rsp.memory(data, 8), [0x22; 8]);
    rsp.error(format!("m{VA:x},4").as_bytes());
    rsp.write_memory(data + 8, &[0x33; 4]);
    assert_eq!(rsp.memory(data + 8, 4), [0x33; 4]);

    assert_stop(&rsp.command("s"), 5);
    assert_eq!(rsp.u32_register(32), VA);
    assert_stop(&rsp.command("s"), 5);
    assert_eq!(
        rsp.u32_register(32),
        VA,
        "S-mode must execute the mapped loop"
    );
    assert_eq!(rsp.memory(VA, 4), 0x0000_006fu32.to_le_bytes());
    rsp.write_memory(VA + 0x100, &[0x44; 4]);
    assert_eq!(rsp.memory(VA + 0x100, 4), [0x44; 4]);
    assert_eq!(rsp.memory(VA + 0x1008, 4), [0x33; 4]);
    rsp.write_memory(VA + 0x1008, &[0x55; 4]);
    assert_eq!(rsp.memory(VA + 0x1008, 4), [0x55; 4]);
    assert_eq!(rsp.memory(alias, table.len()), table);
    rsp.error(format!("m{BASE:x},4").as_bytes());
    rsp.error(format!("M{BASE:x},4:deadbeef").as_bytes());

    let cross = VA + 0xff8;
    let original = [[0x11; 8], [0x22; 8]].concat();
    assert_eq!(
        rsp.memory(cross, 16),
        original,
        "noncontiguous physical pages"
    );
    rsp.write_memory(alias + 4, &0u32.to_le_bytes());
    let mut invalid_table = table.clone();
    invalid_table[4..8].fill(0);
    assert_eq!(rsp.memory(alias, table.len()), invalid_table);
    rsp.error(format!("m{cross:x},10").as_bytes());
    let replacement: Vec<u8> = (0x80..0x90).collect();
    rsp.error(format!("M{cross:x},10:{}", hex(&replacement)).as_bytes());
    assert_eq!(rsp.memory(cross, 8), original[..8], "partial hex write");
    let mut binary = format!("X{cross:x},10:").into_bytes();
    binary.extend_from_slice(&replacement);
    rsp.error(&binary);
    assert_eq!(rsp.memory(cross, 8), original[..8], "partial binary write");
    assert_eq!(rsp.memory(alias, table.len()), invalid_table);

    rsp.write_memory(alias + 4, &leaves[1].to_le_bytes());
    assert_eq!(rsp.memory(cross, 16), original, "failed writes changed RAM");
    rsp.write_memory(cross, &replacement);
    assert_eq!(rsp.memory(cross, 16), replacement);
    assert_eq!(rsp.memory(cross, 8), replacement[..8]);
    assert_eq!(rsp.memory(VA + 0x1000, 8), replacement[8..]);
    assert_eq!(
        rsp.memory(alias, table.len()),
        table,
        "debug access changed PTE flags"
    );
    binary.truncate(binary.len() - replacement.len());
    binary.extend_from_slice(&original);
    rsp.send(&binary);
    assert_eq!(rsp.receive(), b"OK");
    assert_eq!(rsp.memory(cross, 16), original);
    assert_eq!(rsp.memory(alias, table.len()), table);
    kill_debugger(&mut rsp, &mut simulator);
}

fn ephemeral_copy(simulator: &Simulator) -> PathBuf {
    let stderr = simulator.stderr();
    let copies: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("Disk copy: "))
        .collect();
    assert_eq!(copies.len(), 1, "expected one owned copy: {stderr}");
    let copy = PathBuf::from(copies[0]);
    assert!(
        copy.starts_with(&simulator.directory.0),
        "copy escaped owned TMPDIR: {}",
        copy.display()
    );
    assert_ne!(copy, simulator.directory.0.join("disk.raw"));
    copy
}

fn assert_ephemeral_disk_cleaned(simulator: &Simulator, copy: &Path) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let hash = |bytes: &[u8]| {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        hasher.finish()
    };
    assert!(!copy.exists(), "ephemeral copy leaked: {}", copy.display());
    let original = fs::read(simulator.directory.0.join("disk.raw")).unwrap();
    assert_eq!(
        hash(&original),
        hash(&[0; 512]),
        "backing disk hash changed"
    );
    assert_eq!(original, [0; 512], "backing disk bytes changed");
}

fn uart_pipe_guest() -> (Simulator, Rsp, PathBuf) {
    let mut simulator =
        Simulator::spawn_with_output(0x80, false, &["--gdb", "0", "--disk", "@disk"], true);
    simulator.listening_port();
    let copy = ephemeral_copy(&simulator);
    assert_eq!(fs::read(&copy).unwrap(), [0; 512]);
    let mut rsp = simulator.connect();
    // The stopped PC distinguishes counted stores that have not yet executed.
    let code: Vec<_> = [
        0x0012_8293u32, // addi x5,x5,1
        0x0020_8023,    // sb x2,0(x1)
        0xff9f_f06f,    // jal x0,-8
    ]
    .iter()
    .flat_map(|instruction| instruction.to_le_bytes())
    .collect();
    rsp.write_memory(BASE + 0xa0, &code);
    rsp.set_u32(1, 0x1000_0000); // UART THR
    rsp.set_u32(2, u32::from(b'A'));
    rsp.set_u32(5, 0);
    rsp.set_u32(32, BASE + 0xa0);
    assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), 0);
    (simulator, rsp, copy)
}

#[test]
fn regression_uart_full_pipe_ctrl_c_and_lossless_resume() {
    let (mut simulator, mut rsp, copy) = uart_pipe_guest();
    let mut drained = 0;
    for _ in 0..2 {
        rsp.send(b"c");
        let pending = simulator.output_pipe.as_ref().unwrap().wait_full();
        // Deliberately no stdout reader until the debugger has stopped the CPU.
        rsp.write(&[3]);
        assert_stop(&rsp.receive(), 2);
        simulator.assert_alive();
        let pc = rsp.u32_register(32);
        assert!([BASE + 0xa0, BASE + 0xa4, BASE + 0xa8].contains(&pc));
        let counted = rsp.u32_register(5) as usize;
        let produced = counted - usize::from(pc == BASE + 0xa4);
        assert!(produced >= drained + pending, "UART loop failed to resume");
        simulator
            .output_pipe
            .as_mut()
            .unwrap()
            .drain_guest_bytes(produced - drained);
        drained = produced;
        rsp.quiet(Duration::from_millis(30));
        assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), 0);
    }
    kill_debugger(&mut rsp, &mut simulator);
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

#[test]
fn regression_uart_full_pipe_sigterm_is_bounded_and_cleans_disk() {
    let (mut simulator, mut rsp, copy) = uart_pipe_guest();
    rsp.send(b"c");
    simulator.output_pipe.as_ref().unwrap().wait_full();
    simulator.sigterm();
    assert_eq!(
        simulator.wait_with_timeout(Duration::from_secs(3)).code(),
        Some(128 + libc::SIGTERM)
    );
    // Do not drain stdout to help shutdown: it must work under actual pressure.
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

fn final_pass_pipe_guest() -> (Simulator, Rsp, PathBuf, usize) {
    let mut simulator =
        Simulator::spawn_with_output(0x40, true, &["--gdb", "0", "--disk", "@disk"], true);
    simulator.listening_port();
    let copy = ephemeral_copy(&simulator);
    let mut rsp = simulator.connect();
    assert_stop(&rsp.command("s"), 5);
    assert_stop(&rsp.command("s"), 5);
    assert_eq!(
        rsp.u32_register(32),
        BASE + 0x48,
        "next step writes tohost PASS"
    );
    let filled = simulator.output_pipe.as_mut().unwrap().prefill();
    (simulator, rsp, copy, filled)
}

#[test]
fn regression_final_pass_full_stdout_reports_w01_with_ack_and_no_ack() {
    for no_ack in [false, true] {
        let (mut simulator, mut rsp, copy, filled) = final_pass_pipe_guest();
        if no_ack {
            rsp.no_ack();
        }
        rsp.send(b"c");
        assert_eq!(
            rsp.receive_unacked(),
            b"W01",
            "blocked PASS reported success"
        );
        assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), filled);
        if !no_ack {
            simulator.assert_alive();
            assert!(
                copy.exists(),
                "console failure skipped the terminal ACK wait"
            );
            rsp.write(b"-");
            assert_eq!(rsp.receive_unacked(), b"W01", "NAK changed the exit status");
            simulator.assert_alive();
            rsp.write(b"+");
        }
        assert_eq!(
            simulator.wait_with_timeout(Duration::from_secs(3)).code(),
            Some(1)
        );
        assert!(simulator
            .stderr()
            .contains("GDB error: GDB console drain timed out"));
        assert_ephemeral_disk_cleaned(&simulator, &copy);
    }
}

#[test]
fn regression_final_pass_full_stdout_sigterm_interrupts_console_drain() {
    let (mut simulator, mut rsp, copy, filled) = final_pass_pipe_guest();
    rsp.send(b"s");
    // Do not read stdout to aid shutdown while final PASS output is pending.
    rsp.quiet(Duration::from_millis(100));
    assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), filled);
    simulator.assert_alive();
    simulator.sigterm();
    assert_eq!(
        simulator
            .wait_with_timeout(Duration::from_millis(750))
            .code(),
        Some(128 + libc::SIGTERM)
    );
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

#[test]
fn regression_final_pass_stdout_released_during_drain_is_lossless() {
    let (mut simulator, mut rsp, copy, filled) = final_pass_pipe_guest();
    rsp.send(b"s");
    rsp.quiet(Duration::from_millis(100));
    assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), filled);
    assert_eq!(
        simulator.output_pipe.as_mut().unwrap().read_bytes(filled),
        vec![b'A'; filled]
    );
    assert_eq!(rsp.receive(), b"W00");
    assert!(simulator
        .wait_with_timeout(Duration::from_secs(3))
        .success());
    let pipe = simulator.output_pipe.as_mut().unwrap();
    assert_eq!(pipe.read_bytes(5), b"PASS\n");
    assert_eq!(pipe.pending(), 0, "duplicated final stdout");
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

#[test]
fn regression_final_pass_stdout_worker_error_reports_w01() {
    let mut simulator = Simulator::spawn_with_output(0x40, true, &["--gdb", "0"], true);
    let mut rsp = simulator.connect();
    assert_stop(&rsp.command("s"), 5);
    assert_stop(&rsp.command("s"), 5);
    // Closing stdout's only reader makes final PASS fail asynchronously.
    drop(simulator.output_pipe.take());
    assert_eq!(rsp.command("s"), b"W01");
    assert_eq!(simulator.wait().code(), Some(1));
    assert!(simulator.stderr().contains("GDB error:"));
}

#[test]
fn regression_cycle_limit_drains_pending_stdout_before_w01() {
    let mut simulator =
        Simulator::spawn_with_output(0x80, false, &["--gdb", "0", "--max-cycles", "1"], true);
    let mut rsp = simulator.connect();
    rsp.write_memory(BASE + 0x80, &0x0020_8023u32.to_le_bytes()); // sb x2,0(x1)
    rsp.set_u32(1, 0x1000_0000);
    rsp.set_u32(2, u32::from(b'A'));
    let filled = simulator.output_pipe.as_mut().unwrap().prefill();
    assert_eq!(rsp.command("c"), b"W01");
    assert_eq!(
        simulator.wait_with_timeout(Duration::from_secs(3)).code(),
        Some(1)
    );
    assert_eq!(simulator.output_pipe.as_ref().unwrap().pending(), filled);
    assert!(simulator.stderr().contains("TIMEOUT: exceeded 1 cycles"));
    assert!(simulator
        .stderr()
        .contains("GDB error: GDB console drain timed out"));
}

fn terminal_reply_ack_round_trip(
    entry: u32,
    tohost: bool,
    extra: &[&str],
    command: &str,
    expected: &[u8],
) {
    let mut arguments = vec!["--disk", "@disk"];
    arguments.extend_from_slice(extra);
    let mut simulator = Simulator::start(entry, tohost, &arguments);
    let copy = ephemeral_copy(&simulator);
    let mut rsp = simulator.connect();
    rsp.send(command.as_bytes());
    let first = rsp.receive_unacked();
    assert_eq!(first, expected);
    rsp.quiet(Duration::from_millis(40));
    simulator.assert_alive();
    assert!(copy.exists(), "terminal response released disk before ACK");
    if command == "D" {
        assert!(simulator.stdout().is_empty(), "detach ran guest before ACK");
    }
    rsp.write(b"-");
    assert_eq!(rsp.receive_unacked(), first, "terminal NAK changed payload");
    rsp.quiet(Duration::from_millis(40));
    simulator.assert_alive();
    if command == "D" {
        assert!(simulator.stdout().is_empty(), "NAK released detached guest");
    }
    rsp.write(b"+");
    if expected == b"W01" {
        assert!(!simulator
            .wait_with_timeout(Duration::from_secs(3))
            .success());
    } else {
        simulator.assert_pass();
    }
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

#[test]
fn regression_w00_waits_for_ack_and_retransmits_on_nak() {
    terminal_reply_ack_round_trip(0x40, true, &[], "c", b"W00");
}

#[test]
fn regression_w00_sigterm_during_terminal_ack_wait_is_failure() {
    let mut simulator = Simulator::start(0x40, true, &["--disk", "@disk"]);
    let copy = ephemeral_copy(&simulator);
    let mut rsp = simulator.connect();
    rsp.send(b"c");
    assert_eq!(rsp.receive_unacked(), b"W00");
    assert_eq!(simulator.stdout(), "PASS\n");
    simulator.assert_alive();
    simulator.sigterm();
    assert_eq!(
        simulator
            .wait_with_timeout(Duration::from_millis(750))
            .code(),
        Some(128 + libc::SIGTERM)
    );
    assert_ephemeral_disk_cleaned(&simulator, &copy);
}

#[test]
fn regression_w01_waits_for_ack_and_retransmits_on_nak() {
    terminal_reply_ack_round_trip(0x80, false, &["--max-cycles", "8"], "c", b"W01");
}

#[test]
fn regression_detach_ok_waits_for_ack_and_retransmits_before_guest_release() {
    terminal_reply_ack_round_trip(0x40, true, &[], "D", b"OK");
}

#[test]
fn regression_terminal_reply_missing_ack_has_bounded_deadline() {
    for (entry, tohost, extra, command, expected) in [
        (0x40, true, &[][..], "c", &b"W00"[..]),
        (0x80, false, &["--max-cycles", "8"][..], "c", &b"W01"[..]),
        (0x40, true, &[][..], "D", &b"OK"[..]),
    ] {
        let mut simulator = Simulator::start(entry, tohost, extra);
        let mut rsp = simulator.connect();
        rsp.send(command.as_bytes());
        assert_eq!(rsp.receive_unacked(), expected);
        simulator.assert_alive();
        if command == "D" {
            assert!(
                simulator.stdout().is_empty(),
                "detach ran guest without ACK"
            );
        }
        // Without an ACK, the test requires bounded termination rather than a guest result.
        assert!(
            !simulator
                .wait_with_timeout(Duration::from_secs(3))
                .success(),
            "missing ACK must report a transport failure"
        );
        // Keep TCP open throughout: neither EOF nor an ACK can end this wait.
        drop(rsp);
    }
}

#[test]
fn regression_no_ack_terminal_replies_release_without_ack() {
    for (entry, tohost, extra, command, expected) in [
        (0x40, true, &[][..], "c", &b"W00"[..]),
        (0x80, false, &["--max-cycles", "8"][..], "c", &b"W01"[..]),
        (0x40, true, &[][..], "D", &b"OK"[..]),
    ] {
        let mut simulator = Simulator::start(entry, tohost, extra);
        let mut rsp = simulator.connect();
        rsp.no_ack();
        rsp.send(command.as_bytes());
        assert_eq!(rsp.receive_unacked(), expected);
        let status = simulator.wait_with_timeout(Duration::from_secs(3));
        assert_eq!(
            status.success(),
            expected != b"W01",
            "{command}: {expected:?}"
        );
        if expected != b"W01" {
            assert_eq!(simulator.stdout().trim(), "PASS");
        }
        drop(rsp);
    }
}

#[test]
fn ephemeral_disk_sigterm_cleans_copy_while_waiting_or_stopped() {
    for stopped in [false, true] {
        let mut simulator = Simulator::start(0x80, false, &["--disk", "@disk"]);
        let copy = ephemeral_copy(&simulator);
        assert_eq!(fs::read(&copy).unwrap(), [0; 512]);
        let mut connection = stopped.then(|| simulator.connect());
        if let Some(rsp) = connection.as_mut() {
            assert_stop(&rsp.command("?"), 5);
        }
        simulator.assert_alive();
        simulator.sigterm();
        assert!(!simulator.wait().success(), "SIGTERM (stopped={stopped})");
        assert_ephemeral_disk_cleaned(&simulator, &copy);
        drop(connection);
    }
}

#[test]
fn ephemeral_disk_debugger_kill_and_disconnect_clean_copy() {
    for kill in [true, false] {
        let mut simulator = Simulator::start(0x80, false, &["--disk", "@disk"]);
        let copy = ephemeral_copy(&simulator);
        assert_eq!(fs::read(&copy).unwrap(), [0; 512]);
        let mut rsp = simulator.connect();
        assert_stop(&rsp.command("?"), 5);
        if kill {
            kill_debugger(&mut rsp, &mut simulator);
        } else {
            rsp.stream.shutdown(Shutdown::Both).unwrap();
            assert!(!simulator.wait().success(), "disconnect must fail");
        }
        assert_ephemeral_disk_cleaned(&simulator, &copy);
    }
}

#[test]
fn ephemeral_disk_port_bind_failure_cleans_created_copy() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let mut simulator = Simulator::spawn(0x80, false, &["--gdb", &port, "--disk", "@disk"]);
    assert_eq!(simulator.wait().code(), Some(1), "{}", simulator.stderr());
    assert!(!simulator.stderr().contains("GDB listening on"));
    let copy = ephemeral_copy(&simulator);
    assert_ephemeral_disk_cleaned(&simulator, &copy);
    drop(listener);
}
