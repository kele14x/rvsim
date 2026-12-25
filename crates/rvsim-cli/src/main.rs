use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod gdb;

use goblin::elf::{header, Elf};
use rvsim_core::cpu::Hart;
use rvsim_core::mem::Memory;
use rvsim_mem::bus::Bus;
use rvsim_mem::clint::Clint;
use rvsim_mem::flat::FlatMemory;
use rvsim_mem::plic::Plic;
use rvsim_mem::uart::Uart;
use rvsim_mem::virtio_blk::VirtioBlk;

static EXIT_SIGNAL: AtomicI32 = AtomicI32::new(0);
const LINUX_BOOT_MARKER: &[u8] = b"RVSIM_LINUX_BOOT_OK";

struct SmokeConsole {
    stdout: io::Stdout,
    reached: Arc<AtomicBool>,
    marker: &'static [u8],
    failed: Option<(&'static [u8], Arc<AtomicBool>)>,
    line: Vec<u8>,
}

impl Write for SmokeConsole {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.stdout.write(bytes)?;
        for &byte in &bytes[..written] {
            if byte == b'\n' {
                if self.line.strip_suffix(b"\r").unwrap_or(&self.line) == self.marker {
                    self.reached.store(true, Ordering::Relaxed);
                }
                if let Some((prefix, failed)) = &self.failed {
                    if self.line.strip_prefix(*prefix).is_some_and(|suffix| {
                        suffix.is_empty() || suffix.starts_with(b" ") || suffix == b"\r"
                    }) {
                        failed.store(true, Ordering::Relaxed);
                    }
                }
                self.line.clear();
            } else if self.line.len()
                < if self.failed.is_some() {
                    128
                } else {
                    self.marker.len() + 2
                }
            {
                self.line.push(byte);
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdout.flush()
    }
}

extern "C" fn request_exit(signal: libc::c_int) {
    EXIT_SIGNAL.store(signal, Ordering::Relaxed);
}

struct SignalGuard {
    original: Vec<(libc::c_int, libc::sigaction)>,
}

impl SignalGuard {
    fn install() -> std::io::Result<Self> {
        EXIT_SIGNAL.store(0, Ordering::Relaxed);
        let mut guard = Self {
            original: Vec::new(),
        };
        for signal in [libc::SIGINT, libc::SIGTERM] {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = request_exit as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                let mut original = std::mem::zeroed();
                if libc::sigaction(signal, &action, &mut original) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                guard.original.push((signal, original));
            }
        }
        Ok(guard)
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, original) in &self.original {
            unsafe {
                libc::sigaction(*signal, original, std::ptr::null_mut());
            }
        }
    }
}

struct TermiosGuard {
    original: libc::termios,
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

fn set_minimal_raw_mode() -> Option<TermiosGuard> {
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) != 0 {
            return None;
        }
        let original = termios;
        // Disable canonical mode (line buffering) and echo, but keep:
        // - ISIG: signal generation (Ctrl-C → SIGINT)
        // - OPOST: output post-processing (\n → \r\n)
        termios.c_lflag &= !(libc::ICANON | libc::ECHO);
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios) != 0 {
            return None;
        }
        Some(TermiosGuard { original })
    }
}

const RAM_BASE: u32 = 0x8000_0000;
const RAM_SIZE: usize = 256 * 1024 * 1024; // 256 MB
/// Default DTB load address: 32 MiB into RAM. Sits comfortably above any
/// reasonable kernel image and below the rest of usable RAM, matching how
/// real boards typically lay out the previous-stage handoff.
const DEFAULT_DTB_ADDR: u32 = 0x8220_0000;

/// Default load base for static-PIE firmware (ELF type ET_DYN). OpenSBI's
/// generic platform expects to be placed here (FW_TEXT_START), then self-
/// relocates to wherever the previous stage put it.
const DEFAULT_PIE_BASE: u32 = 0x8000_0000;

/// Default kernel load address — OpenSBI fw_jump expects the payload here.
const DEFAULT_KERNEL_ADDR: u32 = 0x8040_0000;

/// Default cycle limit — enough for a full Linux boot without hanging forever.
const DEFAULT_MAX_CYCLES: u64 = 1_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskMode {
    ReadOnly,
    Writable,
    Ephemeral,
}

struct DiskArgs {
    path: String,
    mode: DiskMode,
}

struct DiskCopy(PathBuf);

impl Drop for DiskCopy {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            eprintln!(
                "Warning: failed to remove disk copy {}: {}",
                self.0.display(),
                error
            );
        }
    }
}

struct CliArgs {
    elf_path: String,
    dtb_path: Option<String>,
    dtb_addr: u32,
    hartid: u32,
    load_base: Option<u32>,
    kernel_path: Option<String>,
    kernel_addr: u32,
    tohost_elf: Option<String>,
    max_cycles: Option<u64>,
    linux_smoke: Option<Duration>,
    storage_smoke: Option<Duration>,
    rootfs_smoke: Option<Duration>,
    disk: Option<DiskArgs>,
    gdb_port: Option<u16>,
}

fn parse_args() -> CliArgs {
    let mut elf_path: Option<String> = None;
    let mut dtb_path: Option<String> = None;
    let mut dtb_addr: u32 = DEFAULT_DTB_ADDR;
    let mut hartid: u32 = 0;
    let mut load_base: Option<u32> = None;
    let mut kernel_path: Option<String> = None;
    let mut kernel_addr: u32 = DEFAULT_KERNEL_ADDR;
    let mut max_cycles: Option<u64> = None;
    let mut tohost_elf: Option<String> = None;
    let mut linux_smoke = None;
    let mut storage_smoke = None;
    let mut rootfs_smoke = None;
    let mut disk: Option<DiskArgs> = None;
    let mut gdb_port = None;

    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dtb" => {
                dtb_path = Some(iter.next().unwrap_or_else(|| {
                    eprintln!("--dtb requires a path");
                    process::exit(2);
                }));
            }
            "--dtb-addr" => {
                let v = iter.next().unwrap_or_else(|| {
                    eprintln!("--dtb-addr requires a hex/decimal address");
                    process::exit(2);
                });
                dtb_addr = parse_u32(&v).unwrap_or_else(|| {
                    eprintln!("--dtb-addr: cannot parse '{}' as u32", v);
                    process::exit(2);
                });
            }
            "--hartid" => {
                let v = iter.next().unwrap_or_else(|| {
                    eprintln!("--hartid requires a number");
                    process::exit(2);
                });
                hartid = parse_u32(&v).unwrap_or_else(|| {
                    eprintln!("--hartid: cannot parse '{}' as u32", v);
                    process::exit(2);
                });
            }
            "--load-base" => {
                let v = iter.next().unwrap_or_else(|| {
                    eprintln!("--load-base requires an address");
                    process::exit(2);
                });
                load_base = Some(parse_u32(&v).unwrap_or_else(|| {
                    eprintln!("--load-base: cannot parse '{}' as u32", v);
                    process::exit(2);
                }));
            }
            "--kernel" => {
                kernel_path = Some(iter.next().unwrap_or_else(|| {
                    eprintln!("--kernel requires a path");
                    process::exit(2);
                }));
            }
            "--kernel-addr" => {
                let v = iter.next().unwrap_or_else(|| {
                    eprintln!("--kernel-addr requires an address");
                    process::exit(2);
                });
                kernel_addr = parse_u32(&v).unwrap_or_else(|| {
                    eprintln!("--kernel-addr: cannot parse '{}' as u32", v);
                    process::exit(2);
                });
            }
            "--tohost-elf" => {
                tohost_elf = Some(iter.next().unwrap_or_else(|| {
                    eprintln!("--tohost-elf requires a payload ELF path");
                    process::exit(2);
                }));
            }
            "--max-cycles" => {
                let v = iter.next().unwrap_or_else(|| {
                    eprintln!("--max-cycles requires a number");
                    process::exit(2);
                });
                max_cycles = Some(v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("--max-cycles: cannot parse '{}' as u64", v);
                    process::exit(2);
                }));
            }
            "--gdb" => {
                if gdb_port.is_some() {
                    eprintln!("--gdb accepts exactly one port");
                    process::exit(2);
                }
                gdb_port = Some(
                    iter.next()
                        .filter(|value| {
                            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                        })
                        .and_then(|value| value.parse::<u16>().ok())
                        .unwrap_or_else(|| {
                            eprintln!("--gdb requires a decimal TCP port (0-65535)");
                            process::exit(2);
                        }),
                );
            }
            "--linux-smoke" => {
                linux_smoke = Some(
                    iter.next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|&seconds| seconds > 0)
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| {
                            eprintln!("--linux-smoke requires a positive timeout in seconds");
                            process::exit(2);
                        }),
                );
            }
            "--storage-smoke" => {
                storage_smoke = Some(
                    iter.next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|&seconds| seconds > 0)
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| {
                            eprintln!("--storage-smoke requires a positive timeout in seconds");
                            process::exit(2);
                        }),
                );
            }
            "--rootfs-smoke" => {
                rootfs_smoke = Some(
                    iter.next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|&seconds| seconds > 0)
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| {
                            eprintln!("--rootfs-smoke requires a positive timeout in seconds");
                            process::exit(2);
                        }),
                );
            }
            "--disk" | "--disk-ro" | "--disk-rw" => {
                if disk.is_some() {
                    eprintln!("--disk, --disk-ro and --disk-rw accept exactly one disk image");
                    process::exit(2);
                }
                let mode = match arg.as_str() {
                    "--disk-ro" => DiskMode::ReadOnly,
                    "--disk-rw" => DiskMode::Writable,
                    _ => DiskMode::Ephemeral,
                };
                let path = iter.next().unwrap_or_else(|| {
                    eprintln!("{arg} requires a raw image path");
                    process::exit(2);
                });
                disk = Some(DiskArgs { path, mode });
            }
            "-h" | "--help" => {
                print_usage();
                process::exit(0);
            }
            other if other.starts_with('-') => {
                eprintln!("unknown flag: {}", other);
                print_usage();
                process::exit(2);
            }
            _ => {
                if elf_path.is_some() {
                    eprintln!("multiple ELF arguments not supported");
                    process::exit(2);
                }
                elf_path = Some(arg);
            }
        }
    }

    let elf_path = elf_path.unwrap_or_else(|| {
        print_usage();
        process::exit(1);
    });

    if gdb_port.is_some()
        && (linux_smoke.is_some() || storage_smoke.is_some() || rootfs_smoke.is_some())
    {
        eprintln!("--gdb cannot be used with smoke modes");
        process::exit(2);
    }
    if linux_smoke.is_some() && storage_smoke.is_some() {
        eprintln!("--linux-smoke and --storage-smoke are mutually exclusive");
        process::exit(2);
    }
    if rootfs_smoke.is_some() && (linux_smoke.is_some() || storage_smoke.is_some()) {
        eprintln!("--rootfs-smoke is mutually exclusive with other smoke modes");
        process::exit(2);
    }
    if disk
        .as_ref()
        .is_some_and(|disk| disk.mode != DiskMode::ReadOnly)
        && (linux_smoke.is_some() || storage_smoke.is_some() || rootfs_smoke.is_some())
    {
        eprintln!("--disk and --disk-rw cannot be used with read-only smoke tests; use --disk-ro");
        process::exit(2);
    }
    if storage_smoke.is_some() && disk.is_none() {
        eprintln!("--storage-smoke requires --disk-ro");
        process::exit(2);
    }
    if rootfs_smoke.is_some() && disk.is_none() {
        eprintln!("--rootfs-smoke requires --disk-ro");
        process::exit(2);
    }

    CliArgs {
        elf_path,
        dtb_path,
        dtb_addr,
        hartid,
        load_base,
        kernel_path,
        kernel_addr,
        tohost_elf,
        max_cycles,
        linux_smoke,
        storage_smoke,
        rootfs_smoke,
        disk,
        gdb_port,
    }
}

fn parse_u32(s: &str) -> Option<u32> {
    if let Some(stripped) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(stripped, 16).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

fn print_usage() {
    eprintln!("Usage: rvsim [options] <elf-binary>");
    eprintln!();
    eprintln!("  --dtb <path>          Load a Flattened Device Tree blob and pass its");
    eprintln!("                        address in a1 at boot (a0 = hartid).");
    eprintln!(
        "  --dtb-addr <addr>     Where to place the DTB in RAM (default 0x{:08x}).",
        DEFAULT_DTB_ADDR
    );
    eprintln!("  --hartid <n>          Value passed in a0 at boot (default 0).");
    eprintln!("  --load-base <addr>    Override load base for PIE/DYN ELFs");
    eprintln!(
        "                        (default 0x{:08x}; ignored for fixed-address ELFs).",
        DEFAULT_PIE_BASE
    );
    eprintln!("  --kernel <path>       Load a raw kernel image (e.g. Linux Image) at");
    eprintln!("                        --kernel-addr for OpenSBI fw_jump to boot.");
    eprintln!(
        "  --kernel-addr <addr>  Where to load the kernel (default 0x{:08x}).",
        DEFAULT_KERNEL_ADDR
    );
    eprintln!("  --tohost-elf <path>   Read tohost from the raw payload's companion ELF.");
    eprintln!("  --max-cycles <n>      Maximum simulation cycles (default 1B).");
    eprintln!("  --gdb <port>          Wait paused for GDB on 127.0.0.1 (0 picks a free port).");
    eprintln!("  --linux-smoke <sec>   Pass on UART line RVSIM_LINUX_BOOT_OK before timeout.");
    eprintln!("  --disk <path>         Attach a writable copy of a raw disk image. The");
    eprintln!("                        copy is made in the temp dir and deleted on exit.");
    eprintln!("  --disk-ro <path>      Attach a read-only raw virtio-blk disk image.");
    eprintln!("  --disk-rw <path>      Attach a writable image directly; modifies the host");
    eprintln!("                        file. Use a disposable copy, not your original image.");
    eprintln!("  --storage-smoke <sec> Pass on UART line RVSIM_STORAGE_OK before timeout.");
    eprintln!("  --rootfs-smoke <sec>  Pass on UART line RVSIM_ROOTFS_OK before timeout.");
}

fn load_segments(
    ram: &mut FlatMemory,
    elf: &Elf<'_>,
    data: &[u8],
    base: u32,
) -> Result<(), String> {
    if elf.is_64 || !elf.little_endian || elf.header.e_machine != header::EM_RISCV {
        return Err("expected a little-endian RV32 ELF".to_string());
    }
    for ph in &elf.program_headers {
        if ph.p_type != goblin::elf::program_header::PT_LOAD {
            continue;
        }
        if ph.p_filesz > ph.p_memsz {
            return Err("segment file size exceeds memory size".to_string());
        }
        let start = usize::try_from(ph.p_offset).map_err(|_| "segment file offset is too large")?;
        let size = usize::try_from(ph.p_filesz).map_err(|_| "segment file size is too large")?;
        let end = start
            .checked_add(size)
            .ok_or("segment file range overflows")?;
        let bytes = data
            .get(start..end)
            .ok_or("segment extends beyond ELF file")?;
        let address = ph
            .p_paddr
            .checked_add(u64::from(base))
            .ok_or("segment address overflows")?;
        let memory_end = address
            .checked_add(ph.p_memsz)
            .ok_or("segment memory range overflows")?;
        if address < u64::from(RAM_BASE) || memory_end > u64::from(RAM_BASE) + RAM_SIZE as u64 {
            return Err("segment does not fit in RAM".to_string());
        }
        let address = u32::try_from(address).map_err(|_| "segment address exceeds RV32")?;
        ram.load(address, bytes)
            .map_err(|_| "segment does not fit in RAM")?;
    }
    Ok(())
}

fn find_tohost(elf: &Elf<'_>, base: u32) -> Result<Option<u32>, String> {
    let Some(symbol) = elf.syms.iter().find(|symbol| {
        symbol.st_shndx != goblin::elf::section_header::SHN_UNDEF as usize
            && elf.strtab.get_at(symbol.st_name) == Some("tohost")
    }) else {
        return Ok(None);
    };
    let relocation = if symbol.st_shndx == goblin::elf::section_header::SHN_ABS as usize {
        0
    } else {
        base
    };
    let address = symbol
        .st_value
        .checked_add(u64::from(relocation))
        .ok_or("tohost address overflows")?;
    let end = address.checked_add(4).ok_or("tohost range overflows")?;
    if address < u64::from(RAM_BASE)
        || end > u64::from(RAM_BASE) + RAM_SIZE as u64
        || address & 3 != 0
    {
        return Err("tohost does not name an aligned word in RAM".to_string());
    }
    Ok(Some(
        u32::try_from(address).map_err(|_| "tohost address exceeds RV32")?,
    ))
}

fn main() {
    let args = parse_args();
    process::exit(run(args));
}

fn run(args: CliArgs) -> i32 {
    let smoke = args
        .linux_smoke
        .or(args.storage_smoke)
        .or(args.rootfs_smoke)
        .map(|timeout| (Instant::now(), timeout, Arc::new(AtomicBool::new(false))));
    let smoke_failed = Arc::new(AtomicBool::new(false));
    let smoke_label = if args.rootfs_smoke.is_some() {
        "Linux disk-root /sbin/init"
    } else if args.storage_smoke.is_some() {
        "Linux /dev/vda verification"
    } else {
        "Linux /init"
    };
    let elf_data = fs::read(&args.elf_path).unwrap_or_else(|e| {
        eprintln!("Failed to read {}: {}", args.elf_path, e);
        process::exit(1);
    });

    let elf = Elf::parse(&elf_data).unwrap_or_else(|e| {
        eprintln!("Failed to parse ELF: {}", e);
        process::exit(1);
    });

    let ram = FlatMemory::new(RAM_SIZE, RAM_BASE);
    let rx_queue = Arc::new(Mutex::new(VecDeque::new()));
    let mut gdb_output = None;
    let serial: Box<dyn Write + Send> = match &smoke {
        Some((_, _, reached)) => Box::new(SmokeConsole {
            stdout: io::stdout(),
            reached: reached.clone(),
            marker: if args.rootfs_smoke.is_some() {
                b"RVSIM_ROOTFS_OK"
            } else if args.storage_smoke.is_some() {
                b"RVSIM_STORAGE_OK"
            } else {
                LINUX_BOOT_MARKER
            },
            failed: if args.rootfs_smoke.is_some() {
                Some((b"RVSIM_ROOTFS_FAIL", smoke_failed.clone()))
            } else {
                args.storage_smoke
                    .map(|_| (b"RVSIM_STORAGE_FAIL".as_slice(), smoke_failed.clone()))
            },
            line: Vec::new(),
        }),
        None if args.gdb_port.is_some() => {
            let (writer, output) = gdb::console();
            gdb_output = Some(output);
            writer
        }
        None => Box::new(io::stdout()),
    };
    let uart = Uart::new(serial, rx_queue.clone());
    // Declared before `bus` so the bus drops (closing the copy) before the
    // temporary file is removed.
    let mut disk_copy: Option<DiskCopy> = None;
    let disk = match &args.disk {
        Some(disk) => {
            let opened: io::Result<VirtioBlk> = match disk.mode {
                DiskMode::ReadOnly => VirtioBlk::open(&disk.path),
                DiskMode::Writable => VirtioBlk::open_writable(&disk.path),
                DiskMode::Ephemeral => VirtioBlk::open_ephemeral(&disk.path).map(|(blk, copy)| {
                    eprintln!("Disk copy: {}", copy.display());
                    disk_copy = Some(DiskCopy(copy));
                    blk
                }),
            };
            match opened {
                Ok(blk) => Some(blk),
                Err(error) => {
                    let mode = match disk.mode {
                        DiskMode::ReadOnly => "read-only",
                        DiskMode::Writable => "writable",
                        DiskMode::Ephemeral => "temporary-copy",
                    };
                    eprintln!("Failed to open {mode} disk {}: {error}", disk.path);
                    return 1;
                }
            }
        }
        None => None,
    };
    let mut bus = Bus::new(ram, Clint::new(), Plic::new(), uart);
    bus.virtio_blk = disk;

    // For PIE firmware (ET_DYN, e.g. OpenSBI fw_jump.elf), p_paddr is a
    // *relative* offset — the previous stage chooses the load base. Default
    // to FW_TEXT_START. Fixed-address ELFs (ET_EXEC, e.g. riscv-tests) are
    // loaded verbatim.
    let is_pie = elf.header.e_type == header::ET_DYN;
    let load_base: u32 = if is_pie {
        args.load_base.unwrap_or(DEFAULT_PIE_BASE)
    } else {
        if let Some(b) = args.load_base {
            eprintln!("Warning: --load-base 0x{:08x} ignored (ELF is not PIE)", b);
        }
        0
    };

    if let Err(error) = load_segments(&mut bus.ram, &elf, &elf_data, load_base) {
        eprintln!("Failed to load ELF: {}", error);
        return 1;
    }

    // Load raw kernel image first (before DTB), so the DTB can overwrite
    // the tail of the kernel if they overlap in memory.
    if let Some(path) = &args.kernel_path {
        let kernel = match fs::read(path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("Failed to read kernel {}: {}", path, e);
                return 1;
            }
        };
        if bus.ram.load(args.kernel_addr, &kernel).is_err() {
            eprintln!(
                "Kernel does not fit in RAM: addr=0x{:08x} len=0x{:x} ram=[0x{:08x},0x{:08x})",
                args.kernel_addr,
                kernel.len(),
                RAM_BASE,
                RAM_BASE as u64 + RAM_SIZE as u64
            );
            return 1;
        }
        eprintln!(
            "Loaded kernel ({} bytes) at 0x{:08x}",
            kernel.len(),
            args.kernel_addr
        );
    }

    // DTB loaded after kernel so it wins if they overlap.
    let dtb_loaded_at: Option<u32> = if let Some(path) = &args.dtb_path {
        let dtb = match fs::read(path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Failed to read DTB {}: {}", path, e);
                return 1;
            }
        };
        if bus.ram.load(args.dtb_addr, &dtb).is_err() {
            eprintln!(
                "DTB does not fit in RAM: addr=0x{:08x} len=0x{:x} ram=[0x{:08x},0x{:08x})",
                args.dtb_addr,
                dtb.len(),
                RAM_BASE,
                RAM_BASE as u64 + RAM_SIZE as u64
            );
            return 1;
        }
        Some(args.dtb_addr)
    } else {
        None
    };

    let tohost_result = if smoke.is_some() {
        Ok(None)
    } else if let Some(path) = &args.tohost_elf {
        fs::read(path)
            .map_err(|error| format!("cannot read {}: {}", path, error))
            .and_then(|data| {
                let payload = Elf::parse(&data).map_err(|error| error.to_string())?;
                let base = if payload.header.e_type == header::ET_DYN {
                    args.kernel_addr
                } else {
                    0
                };
                find_tohost(&payload, base)?
                    .ok_or_else(|| "payload ELF has no defined tohost symbol".to_string())
                    .map(Some)
            })
    } else {
        find_tohost(&elf, load_base)
    };
    let tohost_addr = match tohost_result {
        Ok(address) => address,
        Err(error) => {
            eprintln!("Invalid tohost symbol: {}", error);
            return 1;
        }
    };

    if smoke.is_none() && tohost_addr.is_none() && dtb_loaded_at.is_none() {
        // Only warn for riscv-tests-style binaries; a real kernel boot won't have tohost.
        eprintln!("Warning: 'tohost' symbol not found in ELF");
    }

    let entry = match elf
        .entry
        .checked_add(u64::from(load_base))
        .and_then(|value| u32::try_from(value).ok())
    {
        Some(entry) => entry,
        None => {
            eprintln!("ELF entry address exceeds RV32 address space");
            return 1;
        }
    };
    let _signal_guard = match SignalGuard::install() {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("Failed to install signal handlers: {}", error);
            return 1;
        }
    };
    let _termios_guard = if args.kernel_path.is_some() && smoke.is_none() {
        let guard = set_minimal_raw_mode();
        let rq = rx_queue.clone();
        thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 1];
            while stdin.read(&mut buf).unwrap_or(0) > 0 {
                rq.lock().unwrap().push_back(buf[0]);
            }
        });
        guard
    } else {
        None
    };
    let mut hart = Hart::new(entry);

    // Standard RISC-V boot handoff: a0 = hartid, a1 = dtb pointer (or 0 if absent).
    // The "previous stage" here is the simulator itself; we set the regs that
    // OpenSBI / a Linux kernel head expects.
    hart.regs.set(10, args.hartid);
    hart.regs.set(11, dtb_loaded_at.unwrap_or(0));

    let max_cycles: u64 = args.max_cycles.unwrap_or(DEFAULT_MAX_CYCLES);
    if let Some(port) = args.gdb_port {
        return gdb::run(
            &mut hart,
            &mut bus,
            load_base,
            port,
            max_cycles,
            tohost_addr,
            &EXIT_SIGNAL,
            gdb_output.as_ref().unwrap(),
        );
    }
    let trace = std::env::var("RVSIM_TRACE").is_ok();
    let sbi_log = std::env::var("RVSIM_SBI_LOG").is_ok();
    let mut cycle_count: u64 = 0;
    let mut last_pcs: [u32; 8] = [0; 8];
    let mut pc_idx: usize = 0;
    for _ in 0..max_cycles {
        let signal = EXIT_SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            eprintln!("Interrupted by signal {}", signal);
            return 128 + signal;
        }
        bus.tick(cycle_count);
        hart.mtime = cycle_count;
        let pending = bus.pending_interrupts();
        if trace {
            eprintln!(
                "pc=0x{:08x} priv={} mstatus=0x{:08x} mip=0x{:x} mie=0x{:x}",
                hart.pc,
                hart.priv_mode,
                hart.csrs.read_raw(rvsim_core::csr::CSR_MSTATUS),
                hart.csrs.read_raw(rvsim_core::csr::CSR_MIP),
                hart.csrs.read_raw(rvsim_core::csr::CSR_MIE)
            );
        }
        let prev_priv = hart.priv_mode;
        let a6 = hart.regs.get(6);
        let a7 = hart.regs.get(7);
        let a0 = hart.regs.get(10);
        let a1 = hart.regs.get(11);
        let ecall_pc = hart.pc;
        last_pcs[pc_idx] = hart.pc;
        pc_idx = (pc_idx + 1) & 7;
        hart.step(&mut bus, pending);
        cycle_count += 1;
        if let Some((start, timeout, marker)) = &smoke {
            let reached = marker.load(Ordering::Relaxed);
            let failed = smoke_failed.load(Ordering::Relaxed);
            if reached || failed || cycle_count & 0xfff == 0 {
                let elapsed = start.elapsed();
                if failed {
                    eprintln!(
                        "FAIL: {smoke_label} failed after {cycle_count} steps in {:.3} s",
                        elapsed.as_secs_f64()
                    );
                    return 1;
                }
                if elapsed >= *timeout {
                    eprintln!(
                        "TIMEOUT: {smoke_label} marker not reached within {} s ({} steps)",
                        timeout.as_secs(),
                        cycle_count
                    );
                    return 1;
                }
                if reached {
                    eprintln!(
                        "PASS: {smoke_label} reached after {} steps in {:.3} s",
                        cycle_count,
                        elapsed.as_secs_f64()
                    );
                    return 0;
                }
            }
        }
        if sbi_log && prev_priv == 1 && hart.priv_mode == 3 {
            eprintln!(
                "[{}] SBI ecall @ 0x{:08x}: eid=0x{:08x} fid=0x{:08x} a0=0x{:08x} a1=0x{:08x}",
                cycle_count, ecall_pc, a7, a6, a0, a1
            );
        }

        // Check tohost after each step
        if let Some(addr) = tohost_addr {
            let val = bus.read32(addr).unwrap_or(0);
            if val != 0 {
                if val == 1 {
                    println!("PASS");
                    return 0;
                } else {
                    let test_num = val >> 1;
                    eprintln!("FAIL: test case {} (tohost=0x{:08x})", test_num, val);
                    return 1;
                }
            }
        }
    }

    eprintln!("TIMEOUT: exceeded {} cycles", max_cycles);
    eprintln!(
        "  pc=0x{:08x}  priv={}  cycle={}",
        hart.pc, hart.priv_mode, hart.cycle
    );
    eprintln!(
        "  mstatus=0x{:08x}  mip=0x{:08x}  mie=0x{:08x}",
        hart.csrs.read_raw(rvsim_core::csr::CSR_MSTATUS),
        hart.csrs.read_raw(rvsim_core::csr::CSR_MIP),
        hart.csrs.read_raw(rvsim_core::csr::CSR_MIE)
    );
    eprintln!(
        "  mideleg=0x{:08x}  sepc=0x{:08x}  scause=0x{:08x}",
        hart.csrs.read_raw(rvsim_core::csr::CSR_MIDELEG),
        hart.csrs.read_raw(rvsim_core::csr::CSR_SEPC),
        hart.csrs.read_raw(rvsim_core::csr::CSR_SCAUSE)
    );
    eprint!("  last PCs:");
    for i in 0..8 {
        eprint!(" 0x{:08x}", last_pcs[(pc_idx + i) & 7]);
    }
    eprintln!();
    let dump_start = hart.pc & !0xF;
    eprint!("  bytes at 0x{:08x}:", dump_start);
    for off in 0..32u32 {
        let va = dump_start.wrapping_add(off);
        match hart.translate(&bus, va, rvsim_core::mmu::AccessType::Fetch) {
            Ok(pa) => match bus.read8(pa) {
                Ok(b) => eprint!(" {:02x}", b),
                Err(_) => eprint!(" ??"),
            },
            Err(_) => eprint!(" ??"),
        }
    }
    eprintln!();
    1
}
