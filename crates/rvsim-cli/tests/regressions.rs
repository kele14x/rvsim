use std::fs;
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rvsim-regression-{}-{}",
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
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn put16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn elf32(address: u32, pie: bool, tohost: bool, report_pass: bool) -> Vec<u8> {
    let mut data = vec![0; 0x2a0];
    data[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put16(&mut data, 16, if pie { 3 } else { 2 });
    put16(&mut data, 18, 243);
    put32(&mut data, 20, 1);
    put32(&mut data, 24, address);
    put32(&mut data, 28, 52);
    put32(&mut data, 32, 0x200);
    put16(&mut data, 40, 52);
    put16(&mut data, 42, 32);
    put16(&mut data, 44, 1);
    put16(&mut data, 46, 40);
    put16(&mut data, 48, 4);
    for (offset, value) in [
        (52, 1),
        (56, 0x100),
        (60, address),
        (64, address),
        (68, 64),
        (72, 64),
        (76, 7),
        (80, 0x1000),
    ] {
        put32(&mut data, offset, value);
    }
    let code: &[u32] = if report_pass {
        &[0x00000097, 0x00100113, 0x0220a023, 0x0000006f]
    } else {
        &[0x0000006f]
    };
    for (index, instruction) in code.iter().enumerate() {
        put32(&mut data, 0x100 + index * 4, *instruction);
    }
    let text = 0x200 + 40;
    put32(&mut data, text + 4, 1);
    put32(&mut data, text + 8, 7);
    put32(&mut data, text + 12, address);
    put32(&mut data, text + 16, 0x100);
    put32(&mut data, text + 20, 64);
    put32(&mut data, text + 32, 4);
    let symbols = 0x200 + 80;
    for (offset, value) in [
        (4, 2),
        (16, 0x140),
        (20, 32),
        (24, 3),
        (28, 1),
        (32, 4),
        (36, 16),
    ] {
        put32(&mut data, symbols + offset, value);
    }
    let strings = 0x200 + 120;
    put32(&mut data, strings + 4, 3);
    put32(&mut data, strings + 16, 0x180);
    put32(&mut data, strings + 20, 8);
    put32(&mut data, strings + 32, 1);
    data[0x180..0x188].copy_from_slice(b"\0tohost\0");
    if tohost {
        put32(&mut data, 0x150, 1);
        put32(&mut data, 0x154, address + 32);
        put32(&mut data, 0x158, 8);
        data[0x15c] = 0x11;
        put16(&mut data, 0x15e, 1);
    }
    data
}

fn simulator(path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rvsim-cli"));
    command.arg(path).args(["--max-cycles", "32"]);
    command
        .env_remove("RVSIM_TRACE")
        .env_remove("RVSIM_SBI_LOG")
        .env_remove("RVSIM_UART_TRACE");
    command
}

fn assert_pass(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "PASS");
}

#[test]
fn fixed_and_pie_tohost_addresses_report_pass() {
    let directory = TestDirectory::new();
    for (address, pie) in [(0x80000000, false), (0, true)] {
        let path = directory.write("program.elf", &elf32(address, pie, true, true));
        assert_pass(simulator(&path).output().unwrap());
        if pie {
            assert_pass(
                simulator(&path)
                    .args(["--load-base", "0x81000000"])
                    .output()
                    .unwrap(),
            );
        }
    }
}

#[test]
fn disk_modes_require_explicit_exclusive_arguments_and_valid_existing_images() {
    let directory = TestDirectory::new();
    let firmware = directory.write("program.elf", &elf32(0x80000000, false, true, true));
    let bytes = vec![0x5a; 512];
    let disk = directory.write("disk.raw", &bytes);
    let disk_path = disk.to_str().unwrap();
    for arguments in [
        vec!["--disk"],
        vec!["--disk-ro"],
        vec!["--disk-rw"],
        vec!["--disk", disk_path, "--disk-ro", disk_path],
        vec!["--disk-ro", disk_path, "--disk", disk_path],
        vec!["--disk-rw", disk_path, "--disk", disk_path],
        vec!["--disk-rw", disk_path, "--disk-rw", disk_path],
        vec!["--disk-ro", disk_path, "--disk-ro", disk_path],
        vec!["--disk-rw", disk_path, "--linux-smoke", "1"],
        vec!["--disk", disk_path, "--linux-smoke", "1"],
        vec!["--disk", disk_path, "--storage-smoke", "1"],
        vec!["--disk-rw", disk_path, "--storage-smoke", "1"],
        vec!["--disk", disk_path, "--rootfs-smoke", "1"],
    ] {
        let output = simulator(&firmware).args(&arguments).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert_eq!(fs::read(&disk).unwrap(), bytes);
    }
    for option in ["--disk", "--disk-ro", "--disk-rw"] {
        let output = simulator(&firmware)
            .arg(option)
            .arg(&disk)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{option}: {stderr}");
        assert_eq!(fs::read(&disk).unwrap(), bytes);
        if option == "--disk" {
            let copy = stderr
                .lines()
                .find_map(|line| line.strip_prefix("Disk copy: "))
                .unwrap_or_else(|| panic!("{option}: missing disk copy path: {stderr}"));
            let copy = PathBuf::from(copy);
            assert_ne!(copy, disk);
            assert!(
                !copy.exists(),
                "disk copy should be removed on exit: {}",
                copy.display()
            );
        } else {
            assert!(!stderr.contains("Disk copy:"));
        }
    }
    for (option, mode) in [
        ("--disk-ro", "read-only"),
        ("--disk-rw", "writable"),
        ("--disk", "temporary-copy"),
    ] {
        let missing = directory.0.join(format!("missing-{mode}.raw"));
        let output = simulator(&firmware)
            .arg(option)
            .arg(&missing)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{option}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("Failed to open {mode} disk")),
            "{option}: {stderr}"
        );
        assert!(!missing.exists());
        for length in [0, 511, 513] {
            let invalid =
                directory.write(&format!("invalid-{mode}-{length}.raw"), &vec![0xa5; length]);
            let output = simulator(&firmware)
                .arg(option)
                .arg(&invalid)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{option} {length}");
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains(&format!("Failed to open {mode} disk")));
            assert_eq!(fs::read(&invalid).unwrap(), vec![0xa5; length]);
        }
    }
}

#[test]
fn killed_simulator_keeps_the_temporary_disk_copy_for_debugging() {
    let directory = TestDirectory::new();
    let firmware = directory.write("loop.elf", &elf32(0x80000000, false, false, false));
    let disk = directory.write("disk.raw", &[0x5a; 512]);
    let mut child = simulator(&firmware)
        .args(["--max-cycles", "18446744073709551615", "--disk"])
        .arg(&disk)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let mut copy = None;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(path) = line.trim().strip_prefix("Disk copy: ") {
            copy = Some(PathBuf::from(path));
            break;
        }
        line.clear();
    }
    let Some(copy) = copy else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("simulator did not report a disk copy");
    };
    assert!(copy.exists());
    child.kill().unwrap();
    child.wait().unwrap();
    let kept = copy.exists();
    if kept {
        fs::remove_file(&copy).unwrap();
    }
    assert!(kept, "killing the simulator should keep the disk copy");
    assert_eq!(fs::read(&disk).unwrap(), [0x5a; 512]);
}

#[test]
fn invalid_elf_segment_ranges_fail_without_panicking() {
    let directory = TestDirectory::new();
    for (offset, value, message) in [
        (56, 0xfffffff0, "beyond ELF file"),
        (68, 65, "file size exceeds memory size"),
        (64, 0x7fffffff, "does not fit in RAM"),
        (64, 0x8ffffff0, "does not fit in RAM"),
        (72, 0x10000001, "does not fit in RAM"),
    ] {
        let mut data = elf32(0x80000000, false, true, true);
        put32(&mut data, offset, value);
        let path = directory.write("invalid.elf", &data);
        let output = simulator(&path).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
    let path = directory.write("overflow.elf", &elf32(0x80000000, true, false, false));
    let output = simulator(&path)
        .args(["--load-base", "0x80000000"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not fit in RAM"));
}

#[test]
fn out_of_range_and_undefined_tohost_symbols_are_not_aliased() {
    let directory = TestDirectory::new();
    let mut data = elf32(0x80000000, false, true, true);
    put32(&mut data, 0x154, 0x8fffffff);
    let path = directory.write("bad-symbol.elf", &data);
    let output = simulator(&path).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid tohost symbol"));
    put32(&mut data, 0x154, 0x80000020);
    put16(&mut data, 0x15e, 0);
    let path = directory.write("undefined-symbol.elf", &data);
    let output = simulator(&path).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("symbol not found"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("TIMEOUT"));
}

#[test]
fn raw_payload_uses_companion_elf_symbols_without_loading_it() {
    let directory = TestDirectory::new();
    let mut firmware = elf32(0x80000000, false, false, false);
    put32(&mut firmware, 0x100, 0x804000b7);
    put32(&mut firmware, 0x104, 0x00008067);
    let firmware = directory.write("firmware.elf", &firmware);
    let mut payload = elf32(0x80400000, false, true, true);
    let raw = directory.write("payload.bin", &payload[0x100..0x140]);
    payload[0x100..0x140].fill(0);
    let symbols = directory.write("payload.elf", &payload);
    assert_pass(
        simulator(&firmware)
            .arg("--kernel")
            .arg(raw)
            .arg("--tohost-elf")
            .arg(symbols)
            .output()
            .unwrap(),
    );
}

#[test]
fn linux_smoke_requires_a_complete_marker_line_and_reports_steps() {
    let directory = TestDirectory::new();
    for (line, expected_steps) in [
        (b"RVSIM_LINUX_BOOT_OK\n".as_slice(), Some(101)),
        (b"RVSIM_LINUX_BOOT_OK\r\n".as_slice(), Some(106)),
        (b"RVSIM_LINUX_BOOT_OK extra\n".as_slice(), None),
        (b"RVSIM_LINUX_BOOT_OK".as_slice(), None),
    ] {
        let mut firmware = elf32(0x80000000, false, false, false);
        for (index, instruction) in [
            0x100002b7, 0x00000317, 0x02030313, 0x00034383, 0x00038863, 0x00728023, 0x00130313,
            0xff1ff06f, 0x0000006f,
        ]
        .into_iter()
        .enumerate()
        {
            put32(&mut firmware, 0x100 + index * 4, instruction);
        }
        firmware[0x124..0x124 + line.len()].copy_from_slice(line);
        let path = directory.write("console.elf", &firmware);
        let output = simulator(&path)
            .args(["--linux-smoke", "5", "--max-cycles", "160"])
            .output()
            .unwrap();
        assert_eq!(output.stdout, line);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(steps) = expected_steps {
            assert!(output.status.success(), "{stderr}");
            assert!(stderr.contains(&format!("reached after {steps} steps in ")));
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert!(stderr.contains("TIMEOUT: exceeded 160 cycles"), "{stderr}");
        }
    }
}

#[test]
fn linux_smoke_times_out_even_if_tohost_indicates_success() {
    let directory = TestDirectory::new();
    let path = directory.write("tohost.elf", &elf32(0x80000000, false, true, true));
    let output = simulator(&path)
        .args(["--linux-smoke", "1", "--max-cycles", "1000000000"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("TIMEOUT: Linux /init marker not reached within 1 s"),
        "{stderr}"
    );
}

#[test]
fn storage_smoke_requires_its_own_complete_marker_and_preserves_disk() {
    let directory = TestDirectory::new();
    let disk = directory.write("disk.raw", &[0x5a; 512]);
    for (line, pass) in [
        (b"RVSIM_STORAGE_OK\n".as_slice(), true),
        (b"RVSIM_STORAGE_OK\r\n".as_slice(), true),
        (b"RVSIM_STORAGE_OK extra\n".as_slice(), false),
        (b"RVSIM_STORAGE_OK".as_slice(), false),
        (b"RVSIM_LINUX_BOOT_OK\n".as_slice(), false),
        (b"RVSIM_STORAGE_FAIL stage=4\n".as_slice(), false),
        (b"RVSIM_STORAGE_FAIL\r\n".as_slice(), false),
    ] {
        let mut firmware = elf32(0x80000000, false, false, false);
        for (index, instruction) in [
            0x100002b7, 0x00000317, 0x02030313, 0x00034383, 0x00038863, 0x00728023, 0x00130313,
            0xff1ff06f, 0x0000006f,
        ]
        .into_iter()
        .enumerate()
        {
            put32(&mut firmware, 0x100 + index * 4, instruction);
        }
        firmware[0x124..0x124 + line.len()].copy_from_slice(line);
        let path = directory.write("console.elf", &firmware);
        let output = simulator(&path)
            .args(["--storage-smoke", "5", "--max-cycles", "160", "--disk-ro"])
            .arg(&disk)
            .output()
            .unwrap();
        assert_eq!(output.stdout, line);
        assert_eq!(
            output.status.success(),
            pass,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if pass {
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("PASS: Linux /dev/vda verification reached after "));
        } else if line.starts_with(b"RVSIM_STORAGE_FAIL") {
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("FAIL: Linux /dev/vda verification failed after "));
        }
        assert_eq!(fs::read(&disk).unwrap(), [0x5a; 512]);
    }
}

#[test]
fn storage_smoke_rejects_invalid_arguments_images_and_times_out() {
    let directory = TestDirectory::new();
    let firmware = directory.write("loop.elf", &elf32(0x80000000, false, true, true));
    for args in [
        vec!["--disk"],
        vec!["--storage-smoke", "0"],
        vec!["--storage-smoke", "1"],
        vec!["--storage-smoke", "1", "--linux-smoke", "1"],
    ] {
        let output = simulator(&firmware).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    for name in ["empty.raw", "short.raw", "missing.raw"] {
        let disk = if name == "missing.raw" {
            directory.0.join(name)
        } else {
            directory.write(name, if name == "empty.raw" { &[] } else { &[1] })
        };
        let output = simulator(&firmware)
            .arg("--disk-ro")
            .arg(disk)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("Failed to open read-only disk"));
    }
    let disk = directory.write("valid.raw", &[0; 512]);
    let output = simulator(&firmware)
        .args([
            "--storage-smoke",
            "1",
            "--max-cycles",
            "1000000000",
            "--disk-ro",
        ])
        .arg(&disk)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("TIMEOUT: Linux /dev/vda verification marker not reached within 1 s"));
}

#[test]
fn rootfs_smoke_requires_its_own_complete_marker() {
    let directory = TestDirectory::new();
    let disk = directory.write("rootfs.raw", &[0x5a; 512]);
    for (line, pass, failed) in [
        (b"RVSIM_ROOTFS_OK\n".as_slice(), true, false),
        (b"RVSIM_ROOTFS_OK\r\n".as_slice(), true, false),
        (b"RVSIM_ROOTFS_OK extra\n".as_slice(), false, false),
        (b"RVSIM_ROOTFS_OK".as_slice(), false, false),
        (b"prefix RVSIM_ROOTFS_OK\n".as_slice(), false, false),
        (b"RVSIM_STORAGE_OK\n".as_slice(), false, false),
        (b"RVSIM_LINUX_BOOT_OK\n".as_slice(), false, false),
        (b"RVSIM_ROOTFS_FAIL stage=3\n".as_slice(), false, true),
        (b"RVSIM_ROOTFS_FAIL\r\n".as_slice(), false, true),
        (b"RVSIM_ROOTFS_FAILX\n".as_slice(), false, false),
        (b"RVSIM_STORAGE_FAIL stage=3\n".as_slice(), false, false),
    ] {
        let mut firmware = elf32(0x80000000, false, false, false);
        for (index, instruction) in [
            0x100002b7, 0x00000317, 0x02030313, 0x00034383, 0x00038863, 0x00728023, 0x00130313,
            0xff1ff06f, 0x0000006f,
        ]
        .into_iter()
        .enumerate()
        {
            put32(&mut firmware, 0x100 + index * 4, instruction);
        }
        firmware[0x124..0x124 + line.len()].copy_from_slice(line);
        let path = directory.write("console.elf", &firmware);
        let output = simulator(&path)
            .args(["--rootfs-smoke", "5", "--max-cycles", "192", "--disk-ro"])
            .arg(&disk)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.stdout, line);
        assert_eq!(output.status.success(), pass, "{stderr}");
        assert!(
            stderr.contains(if pass {
                "PASS: Linux disk-root /sbin/init reached after "
            } else if failed {
                "FAIL: Linux disk-root /sbin/init failed after "
            } else {
                "TIMEOUT: exceeded 192 cycles"
            }),
            "{stderr}"
        );
        assert_eq!(fs::read(&disk).unwrap(), [0x5a; 512]);
    }
}

#[test]
fn rootfs_smoke_rejects_invalid_arguments_and_ignores_tohost() {
    let directory = TestDirectory::new();
    let firmware = directory.write("loop.elf", &elf32(0x80000000, false, true, true));
    for args in [
        vec!["--rootfs-smoke"],
        vec!["--rootfs-smoke", "0"],
        vec!["--rootfs-smoke", "-1"],
        vec!["--rootfs-smoke", "invalid"],
        vec!["--rootfs-smoke", "1"],
        vec!["--rootfs-smoke", "1", "--linux-smoke", "1"],
        vec!["--rootfs-smoke", "1", "--storage-smoke", "1"],
    ] {
        assert_eq!(
            simulator(&firmware)
                .args(args)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
    }
    let disk = directory.write("rootfs.raw", &[0; 512]);
    let output = simulator(&firmware)
        .args([
            "--rootfs-smoke",
            "1",
            "--max-cycles",
            "1000000000",
            "--disk-ro",
        ])
        .arg(&disk)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("TIMEOUT: Linux disk-root /sbin/init marker not reached within 1 s"));
    assert_eq!(fs::read(&disk).unwrap(), [0; 512]);
}

#[test]
fn rootfs_make_target_selects_separate_artifacts_and_checks_integrity() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = directory.write("fake-cargo", b"#!/bin/sh\nprintf '%s\\n' \"$@\" >\"$TEST_ARGS\"\nprintf '%s\\n' \"$TEST_RESULT\"\nif [ \"$TEST_MUTATE\" = 1 ]; then printf x >>\"$TEST_DISK\"; fi\nexit \"$TEST_STATUS\"\n");
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let disk = directory.write("rootfs.raw", &[0; 512]);
    let log = directory.0.join("rootfs.log");
    let args_file = directory.0.join("args.txt");
    for (result, status, mutate, pass) in [
        (
            "PASS: Linux disk-root /sbin/init reached after 42 steps in 1.000 s",
            "0",
            "0",
            true,
        ),
        (
            "PASS: Linux /dev/vda verification reached after 42 steps in 1.000 s",
            "0",
            "0",
            false,
        ),
        ("RVSIM_ROOTFS_FAIL stage=6", "1", "0", false),
        (
            "PASS: Linux disk-root /sbin/init reached after 42 steps in 1.000 s",
            "0",
            "1",
            false,
        ),
    ] {
        let output = Command::new("make")
            .current_dir(&root)
            .arg("rootfs-smoke")
            .arg(format!("CARGO={}", cargo.display()))
            .arg(format!("ROOTFS_SMOKE_ARTIFACTS={}", directory.0.display()))
            .arg(format!("ROOTFS_DISK={}", disk.display()))
            .arg(format!("ROOTFS_SMOKE_LOG={}", log.display()))
            .env("TEST_RESULT", result)
            .env("TEST_STATUS", status)
            .env("TEST_MUTATE", mutate)
            .env("TEST_DISK", &disk)
            .env("TEST_ARGS", &args_file)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), pass, "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("overriding commands"));
        let args = fs::read_to_string(&args_file).unwrap();
        assert!(args.contains("\n--rootfs-smoke\n120\n"));
        assert!(!args.contains("--storage-smoke"));
        for name in ["fw_jump.elf", "rootfs.dtb", "Image"] {
            assert!(args.contains(&directory.0.join(name).display().to_string()));
        }
        let saved = fs::read_to_string(&log).unwrap();
        assert!(saved.starts_with(result));
        assert!(saved.contains(if mutate == "1" {
            "FAIL: backing image SHA-256 changed"
        } else {
            "PASS: backing image SHA-256 unchanged: "
        }));
    }
}

#[test]
fn rootfs_disk_builder_populates_init_without_overwriting_images() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let init = directory.write("init", b"test init executable");
    let tools = directory.write(
        "fake-e2fsprogs",
        br#"#!/usr/bin/env python3
import os
from pathlib import Path
import sys
with open(os.environ['TEST_TOOL_LOG'], 'a') as log:
    log.write('\n'.join(sys.argv[1:]) + '\n')
if '-d' in sys.argv:
    root = Path(sys.argv[sys.argv.index('-d') + 1])
    assert (root / 'sbin/init').read_bytes() == Path(os.environ['TEST_INIT']).read_bytes()
    assert (root / 'sbin/init').stat().st_mode & 0o777 == 0o755
    assert (root / 'hello.txt').read_bytes() == b'Hello from /dev/vda!\n'
    for name in ['dev', 'proc', 'sys', 'sbin']:
        assert (root / name).is_dir()
        assert (root / name).stat().st_mode & 0o777 == 0o755
        assert (root / name).stat().st_mtime == 1700000000
"#,
    );
    fs::set_permissions(&tools, fs::Permissions::from_mode(0o700)).unwrap();
    let disk = directory.0.join("rootfs.raw");
    let tool_log = directory.0.join("tools.log");
    let generate = || {
        Command::new("make")
            .current_dir(&root)
            .arg("rootfs-disk")
            .arg(format!("ROOTFS_INIT={}", init.display()))
            .arg(format!("ROOTFS_DISK={}", disk.display()))
            .arg(format!("MKE2FS={}", tools.display()))
            .arg(format!("DEBUGFS={}", tools.display()))
            .env("TEST_INIT", &init)
            .env("TEST_TOOL_LOG", &tool_log)
            .output()
            .unwrap()
    };
    let output = generate();
    assert!(output.status.success(), "{output:?}");
    let bytes = fs::read(&disk).unwrap();
    assert_eq!(bytes.len(), 16 * 1024 * 1024);
    let calls = fs::read_to_string(&tool_log).unwrap();
    assert!(calls.contains("set_inode_field /sbin/init uid 0"));
    assert!(calls.contains("set_inode_field /dev crtime 1700000000"));
    assert!(!generate().status.success());
    assert_eq!(fs::read(&disk).unwrap(), bytes);
    assert_eq!(fs::read_to_string(&tool_log).unwrap(), calls);
    let missing_disk = directory.0.join("missing-init.raw");
    let output = Command::new("python3")
        .current_dir(&root)
        .args(["-I", "tests/initramfs/storage-disk.py", "create"])
        .arg(&missing_disk)
        .arg("--init")
        .arg(directory.0.join("missing-init"))
        .arg("--mke2fs")
        .arg(&tools)
        .arg("--debugfs")
        .arg(&tools)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!missing_disk.exists());
}

#[test]
fn busybox_disk_builder_populates_read_only_userspace_without_overwriting_images() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let busybox = directory.write("busybox", b"test static BusyBox executable");
    let tools = directory.write(
        "fake-e2fsprogs",
        br#"#!/usr/bin/env python3
import os
from pathlib import Path
import sys
with open(os.environ['TEST_TOOL_LOG'], 'a') as log:
    log.write('\n'.join(sys.argv[1:]) + '\n')
if '-d' in sys.argv:
    root = Path(sys.argv[sys.argv.index('-d') + 1])
    assert (root / 'bin/busybox').read_bytes() == Path(os.environ['TEST_BUSYBOX']).read_bytes()
    assert (root / 'bin/busybox').stat().st_mode & 0o777 == 0o755
    assert os.readlink(root / 'sbin/init') == '../bin/busybox'
    for name in ['sh', 'mount', 'ls', 'cat', 'touch', 'blockdev']:
        assert os.readlink(root / 'bin' / name) == 'busybox'
    assert 'ttyS0::respawn:-/bin/sh' in (root / 'etc/inittab').read_text()
    startup = root / 'etc/init.d/rcS'
    assert startup.stat().st_mode & 0o777 == 0o755
    assert 'mount -t proc' in startup.read_text()
    assert 'mount -t sysfs' in startup.read_text()
    assert 'mode=1777 tmpfs /tmp' in startup.read_text()
    assert 'mode=0755 tmpfs /run' in startup.read_text()
    assert 'remount' not in startup.read_text()
    assert 'rvsim# ' in (root / 'etc/profile').read_text()
    assert (root / 'hello.txt').read_bytes() == b'Hello from /dev/vda!\n'
    assert (root / 'tmp').stat().st_mode & 0o7777 == 0o1777
    for path in root.rglob('*'):
        assert path.lstat().st_mtime == 1700000000
"#,
    );
    fs::set_permissions(&tools, fs::Permissions::from_mode(0o700)).unwrap();
    let disk = directory.0.join("busybox.raw");
    let tool_log = directory.0.join("tools.log");
    let generate = || {
        Command::new("make")
            .current_dir(&root)
            .arg("busybox-rootfs-disk")
            .arg(format!("BUSYBOX_ROOTFS_BINARY={}", busybox.display()))
            .arg(format!("BUSYBOX_ROOTFS_DISK={}", disk.display()))
            .arg(format!("MKE2FS={}", tools.display()))
            .arg(format!("DEBUGFS={}", tools.display()))
            .env("TEST_BUSYBOX", &busybox)
            .env("TEST_TOOL_LOG", &tool_log)
            .output()
            .unwrap()
    };
    let output = generate();
    assert!(output.status.success(), "{output:?}");
    let bytes = fs::read(&disk).unwrap();
    assert_eq!(bytes.len(), 16 * 1024 * 1024);
    let calls = fs::read_to_string(&tool_log).unwrap();
    assert!(calls.contains("set_inode_field /sbin/init uid 0"));
    assert!(calls.contains("set_inode_field /etc/init.d/rcS crtime 1700000000"));
    assert!(!generate().status.success());
    assert_eq!(fs::read(&disk).unwrap(), bytes);
    assert_eq!(fs::read_to_string(&tool_log).unwrap(), calls);
    for arguments in [
        vec!["--busybox", "missing-busybox"],
        vec!["--busybox", "missing-busybox", "--init", "missing-init"],
    ] {
        let missing_disk = directory.0.join("missing-busybox.raw");
        let output = Command::new("python3")
            .current_dir(&root)
            .args(["-I", "tests/initramfs/storage-disk.py", "create"])
            .arg(&missing_disk)
            .args(arguments)
            .arg("--mke2fs")
            .arg(&tools)
            .arg("--debugfs")
            .arg(&tools)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!missing_disk.exists());
    }
}

#[test]
fn busybox_make_target_selects_interactive_disk_root_without_smoke_options() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = directory.write(
        "fake-cargo",
        b"#!/bin/sh\nprintf '%s\\n' \"$@\" >>\"$TEST_ARGS\"\n",
    );
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let disk = directory.write("busybox.raw", &[0; 512]);
    let args_file = directory.0.join("args.txt");
    let output = Command::new("make")
        .current_dir(&root)
        .arg("busybox-rootfs")
        .arg(format!("CARGO={}", cargo.display()))
        .arg(format!(
            "BUSYBOX_ROOTFS_ARTIFACTS={}",
            directory.0.display()
        ))
        .arg(format!("BUSYBOX_ROOTFS_DISK={}", disk.display()))
        .env("TEST_ARGS", &args_file)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let args = fs::read_to_string(&args_file).unwrap();
    assert!(!args.contains("--rootfs-smoke"));
    assert!(!args.contains("--storage-smoke"));
    assert!(!args.contains("--linux-smoke"));
    assert!(args.contains("\n--max-cycles\n18446744073709551615\n"));
    assert!(args.contains("\n--disk-ro\n"));
    assert!(args.contains(&disk.display().to_string()));
    for name in ["fw_jump.elf", "rootfs.dtb", "Image"] {
        assert!(args.contains(&directory.0.join(name).display().to_string()));
    }
    assert_eq!(fs::read(&disk).unwrap(), [0; 512]);
}

#[test]
fn persistence_harness_uses_disposable_copies_and_preserves_logs_on_all_outcomes() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let simulator = directory.write(
        "fake-simulator",
        br#"#!/usr/bin/env python3
import os
from pathlib import Path
import signal
import sys
signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
args = sys.argv[1:]
mode = '--disk-rw' if '--disk-rw' in args else '--disk-ro'
disk = Path(args[args.index(mode) + 1])
assert disk != Path(os.environ['TEST_BASE'])
assert disk.parent.stat().st_mode & 0o777 == 0o700
assert args[args.index('--max-cycles') + 1] == str(2**64 - 1)
for option, name in [('--kernel', 'Image'), ('--dtb', 'rootfs.dtb')]:
    assert Path(args[args.index(option) + 1]).name == name
assert Path(args[0]).name == 'fw_jump.elf'
with open(os.environ['TEST_COPIES'], 'a') as stream:
    stream.write(str(disk) + '\n')
case = os.environ['TEST_CASE']
if case == 'exit':
    print('EARLY_EXIT', flush=True)
    sys.exit(1)
print('RVSIM_BUSYBOX_READY\nrvsim# ', end='', flush=True)
command = sys.stdin.readline()
if case == 'failure':
    print('\nRVSIM_PERSIST_FAIL\nrvsim# ', end='', flush=True)
elif case == 'timeout':
    print(command + 'rvsim# ', end='', flush=True)
else:
    if mode == '--disk-rw':
        assert 'sync && mount -o remount,ro' in command
        disk.write_bytes(b'x' * 512)
        marker = 'RVSIM_PERSIST_WRITE_OK'
    else:
        assert disk.read_bytes() == b'x' * 512
        assert '/bin/busybox sha256sum /persist.txt' in command
        if case == 'mutate':
            disk.write_bytes(b'y' * 512)
        marker = 'RVSIM_PERSIST_REBOOT_OK'
    print('\n' + marker + '\nrvsim# ', end='', flush=True)
signal.pause()
"#,
    );
    fs::set_permissions(&simulator, fs::Permissions::from_mode(0o700)).unwrap();
    let cargo = directory.write("fake-cargo", b"#!/bin/sh\nexit 0\n");
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["Image", "rootfs.dtb", "fw_jump.elf"] {
        directory.write(name, b"test guest artifact");
    }
    let disk = directory.write("busybox.raw", &[0; 512]);
    let log = directory.0.join("persistence.log");
    let copies = directory.0.join("copies.txt");
    for (case, pass, expected) in [
        ("pass", true, "PASS: writable disk data persisted"),
        ("failure", false, "Guest persistence verification failed"),
        ("timeout", false, "TIMEOUT:"),
        (
            "mutate",
            false,
            "Read-only reboot changed the disposable disk",
        ),
        ("exit", false, "Simulator exited unexpectedly"),
    ] {
        let output = Command::new("make")
            .current_dir(&root)
            .arg("disk-persistence-smoke")
            .arg(format!("CARGO={}", cargo.display()))
            .arg(format!(
                "DISK_PERSISTENCE_SIMULATOR={}",
                simulator.display()
            ))
            .arg(format!(
                "BUSYBOX_ROOTFS_ARTIFACTS={}",
                directory.0.display()
            ))
            .arg(format!("BUSYBOX_ROOTFS_DISK={}", disk.display()))
            .arg(format!("DISK_PERSISTENCE_LOG={}", log.display()))
            .arg("DISK_PERSISTENCE_TIMEOUT=1")
            .env("TEST_BASE", &disk)
            .env("TEST_COPIES", &copies)
            .env("TEST_CASE", case)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), pass, "{case}: {output:?}");
        let saved = fs::read_to_string(&log).unwrap();
        assert!(saved.contains(expected), "{case}: {saved}");
        assert!(saved.contains("PASS: base image SHA-256 unchanged:"));
        assert_eq!(fs::read(&disk).unwrap(), [0; 512]);
        for path in fs::read_to_string(&copies).unwrap().lines() {
            assert!(!Path::new(path).exists(), "Disposable copy leaked: {path}");
        }
        if pass {
            let paths = fs::read_to_string(&copies).unwrap();
            let paths: Vec<_> = paths.lines().collect();
            assert_eq!(paths.len(), 2);
            assert_eq!(paths[0], paths[1]);
            assert!(saved.contains("PASS: read-only reboot image SHA-256 unchanged:"));
        }
    }
}

#[test]
fn persistence_harness_checks_exact_bytes_and_enforces_marker_deadlines() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .args(["-I", "-c"])
        .arg(
            r#"import hashlib
import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import time
from types import SimpleNamespace
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('persistence', sys.argv[1])
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)
root = Path(sys.argv[2])
base = root / 'base.raw'
base.write_bytes(bytes(512))
file = root / 'persist.txt'
checksum = root / 'checksum.py'
checksum.write_text('import hashlib, sys\nfrom pathlib import Path\nprint(hashlib.sha256(Path(sys.argv[1]).read_bytes()).hexdigest() + "  /persist.txt")\n')
expected = (harness.PAYLOAD + '\n').encode()
assert harness.PAYLOAD_SHA256 == hashlib.sha256(expected).hexdigest()
commands = []

class FakeGuest:
    def __init__(self, args, disk, writable, log):
        self.disk = disk
        self.writable = writable
    def __enter__(self):
        return self
    def __exit__(self, *args):
        return False
    def wait(self, *args):
        pass
    def command(self, command, marker):
        if self.writable:
            self.disk.write_bytes(b'x' * 512)
            return
        commands.append(command)
        check = next(part.strip() for part in command.split('&&') if '/bin/busybox sha256sum' in part)
        check = check.replace('/bin/busybox sha256sum /persist.txt', f'{sys.executable} {checksum} {file}')
        result = subprocess.run(['/bin/sh', '-c', check], capture_output=True)
        if result.returncode:
            raise RuntimeError('Guest persistence verification failed')

args = SimpleNamespace(disk=base)
for data, valid in [(expected, True), (expected[:-1] + b'\0', False),
                    (expected[:-1], False), (b'X' + expected[1:], False),
                    (expected + b'\n', False)]:
    file.write_bytes(data)
    log = io.BytesIO()
    with patch.object(harness, 'SerialGuest', FakeGuest):
        try:
            harness.persistence(args, log)
        except RuntimeError as error:
            assert not valid and 'verification failed' in str(error), error
        else:
            assert valid, repr(data)
    assert base.read_bytes() == bytes(512)
assert len(commands) == 5

guest = harness.SerialGuest(SimpleNamespace(), base, False, io.BytesIO())
guest.child = SimpleNamespace(poll=lambda: None)
guest.transcript.extend(b'RVSIM_PERSIST_REBOOT_OK\nrvsim# ')
pattern = rb'^RVSIM_PERSIST_REBOOT_OK\n[\s\S]*?rvsim# '
for readings, expired in [([100, 100], False), ([101], True), ([100, 102], True)]:
    guest.deadline = 101
    with patch.object(harness.time, 'monotonic', side_effect=readings):
        try:
            guest.wait(pattern)
        except TimeoutError as error:
            assert expired and 'TIMEOUT:' in str(error), error
        else:
            assert not expired, readings
guest.master, guest.slave = harness.pty.openpty()
guest.original = harness.termios.tcgetattr(guest.slave)
guest.child = SimpleNamespace(pid=1, poll=lambda: 0, wait=lambda **kwargs: 0)
with patch.object(harness.os, 'killpg', side_effect=PermissionError(1, 'Operation not permitted')):
    assert guest.signal_group(0)
    try:
        guest.signal_group(harness.signal.SIGKILL)
    except PermissionError:
        pass
    else:
        raise AssertionError('Real signaling permission errors must not be ignored')
reads = []
def drain_read():
    reads.append(1)
    assert len(reads) <= 16, 'Serial draining was unbounded'
with patch.object(guest, 'signal_group', return_value=False), \
     patch.object(harness.select, 'select', return_value=([guest.master], [], [])), \
     patch.object(guest, 'read', side_effect=drain_read):
    guest.__exit__(None, None, None)
assert len(reads) == 16
print('PASS: exact bytes, deadline, and bounded drain regressions')
"#,
        )
        .arg(root.join("tests/initramfs/disk-persistence.py"))
        .arg(&directory.0)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn persistence_harness_cleans_owned_process_groups_with_bounded_draining() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .args(["-I", "-c"])
        .arg(
            r#"import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location('persistence', sys.argv[1])
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)
harness.CLEANUP_TIMEOUT = 0.5
root = Path(sys.argv[2])
wrapper = root / 'wrapper'
wrapper.write_text('''#!/usr/bin/env python3
import os
from pathlib import Path
import signal
import sys
case = os.environ['TEST_GROUP_CASE']
pidfile = Path(os.environ['TEST_GROUP_PIDS'])
ready_read, ready_write = os.pipe()
descendant = os.fork()
if descendant == 0:
    os.close(ready_read)
    if case in ('stubborn', 'noisy'):
        signal.signal(signal.SIGINT, signal.SIG_IGN)
    else:
        signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
    pidfile.write_text(str(os.getpid()))
    os.write(ready_write, b'1')
    os.close(ready_write)
    if case == 'noisy':
        while True:
            os.write(1, b'x' * 4096)
    signal.pause()
else:
    os.close(ready_write)
    os.read(ready_read, 1)
    os.close(ready_read)
    def stop(*_):
        if case not in ('stubborn', 'noisy'):
            os.waitpid(descendant, 0)
        sys.exit(0)
    if case == 'stubborn':
        signal.signal(signal.SIGINT, signal.SIG_IGN)
    else:
        signal.signal(signal.SIGINT, stop)
    if case == 'exit':
        print('EARLY_EXIT', flush=True)
        sys.exit(1)
    if case == 'failure':
        print('RVSIM_PERSIST_FAIL', flush=True)
    else:
        print('RVSIM_BUSYBOX_READY\\nrvsim# ', end='', flush=True)
    signal.pause()
''')
wrapper.chmod(0o700)
disk = root / 'disposable.raw'
disk.write_bytes(bytes(512))
args = SimpleNamespace(simulator=wrapper, firmware=disk, kernel=disk, dtb=disk, timeout=1)
sentinel = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'])

def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    status = Path(f'/proc/{pid}/stat')
    if status.exists() and status.read_text().split(') ', 1)[1].startswith('Z'):
        return False
    return True

try:
    for case in ('pass', 'failure', 'timeout', 'exit', 'stubborn', 'noisy'):
        pidfile = root / f'{case}.pid'
        os.environ['TEST_GROUP_CASE'] = case
        os.environ['TEST_GROUP_PIDS'] = str(pidfile)
        log_path = root / f'{case}.log'
        guest = None
        started = time.monotonic()
        try:
            with log_path.open('wb') as log:
                with harness.SerialGuest(args, disk, False, log) as guest:
                    if case == 'noisy':
                        guest.wait(rb'NEVER_MATCH')
                    else:
                        guest.wait(rb'^RVSIM_BUSYBOX_READY\n[\s\S]*?rvsim# ')
                        if case == 'timeout':
                            guest.wait(rb'NEVER_MATCH')
        except (RuntimeError, TimeoutError) as error:
            expected = {'failure': 'verification failed', 'timeout': 'TIMEOUT:',
                        'exit': 'exited unexpectedly', 'stubborn': 'forced termination',
                        'noisy': 'TIMEOUT:'}
            assert case in expected and expected[case] in str(error), (case, error)
        else:
            assert case == 'pass', case
        finally:
            if guest is not None:
                descendant = int(pidfile.read_text())
                deadline = time.monotonic() + 2
                while alive(descendant) and time.monotonic() < deadline:
                    time.sleep(0.01)
                leaked = alive(descendant)
                if leaked:
                    os.killpg(guest.child.pid, signal.SIGKILL)
                assert not leaked, f'{case}: descendant leaked'
                assert guest.child.poll() is not None, case
        assert time.monotonic() - started < 4, case
        assert log_path.exists() and log_path.stat().st_size > 0, case
        assert sentinel.poll() is None, 'Unrelated process was terminated'
finally:
    sentinel.kill()
    sentinel.wait(timeout=5)
print('PASS: owned process groups and bounded cleanup')
"#,
        )
        .arg(root.join("tests/initramfs/disk-persistence.py"))
        .arg(&directory.0)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn persistence_harness_rejects_input_log_aliases_and_invalid_timeouts() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let inputs: Vec<_> = [
        "simulator",
        "fw_jump.elf",
        "Image",
        "rootfs.dtb",
        "busybox.raw",
    ]
    .iter()
    .map(|name| directory.write(name, &[0x5a; 512]))
    .collect();
    let command = |log: &Path, timeout: &str| {
        let mut command = Command::new("python3");
        command
            .current_dir(&root)
            .args(["-I", "tests/initramfs/disk-persistence.py"]);
        for (option, path) in ["--simulator", "--firmware", "--kernel", "--dtb", "--disk"]
            .iter()
            .zip(&inputs)
        {
            command.arg(option).arg(path);
        }
        command.arg("--log").arg(log).arg("--timeout").arg(timeout);
        command
    };
    for (index, input) in inputs.iter().enumerate() {
        let hard_link = directory.0.join(format!("hard-link-{index}"));
        fs::hard_link(input, &hard_link).unwrap();
        let symlink = directory.0.join(format!("symlink-{index}"));
        std::os::unix::fs::symlink(input, &symlink).unwrap();
        for log in [input, &hard_link, &symlink] {
            let output = command(log, "1").output().unwrap();
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("input artifact"));
            assert_eq!(fs::read(input).unwrap(), [0x5a; 512]);
        }
    }
    let log = directory.0.join("invalid-timeout.log");
    for timeout in ["0", "-1", "nan", "inf"] {
        let output = command(&log, timeout).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!log.exists());
    }
}

#[test]
fn storage_make_target_saves_logs_and_fixture_does_not_overwrite_images() {
    let directory = TestDirectory::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = directory.write(
        "fake-cargo",
        b"#!/bin/sh\nprintf '%s\\n' \"$TEST_RESULT\"\nif [ \"$TEST_MUTATE\" = 1 ]; then printf x >>\"$TEST_DISK\"; fi\nexit \"$TEST_STATUS\"\n",
    );
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let disk = directory.write("fixture.raw", &[0; 512]);
    let log = directory.0.join("serial.log");
    for (result, status, mutate, success) in [
        (
            "PASS: Linux /dev/vda verification reached after 42 steps in 1.000 s",
            "0",
            "0",
            true,
        ),
        ("TIMEOUT: fixture", "1", "0", false),
        ("RVSIM_STORAGE_FAIL stage=5", "1", "0", false),
        ("RVSIM_STORAGE_FAIL stage=7", "1", "0", false),
        ("wrong success marker", "0", "0", false),
        (
            "PASS: Linux /dev/vda verification reached after 42 steps in 1.000 s",
            "0",
            "1",
            false,
        ),
        ("TIMEOUT: fixture", "1", "1", false),
    ] {
        let output = Command::new("make")
            .current_dir(&root)
            .arg("storage-smoke")
            .arg(format!("CARGO={}", cargo.display()))
            .arg(format!("STORAGE_SMOKE_LOG={}", log.display()))
            .arg(format!("STORAGE_DISK={}", disk.display()))
            .env("TEST_RESULT", result)
            .env("TEST_STATUS", status)
            .env("TEST_MUTATE", mutate)
            .env("TEST_DISK", &disk)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{output:?}");
        let saved = fs::read_to_string(&log).unwrap();
        assert!(saved.starts_with(&format!("{result}\n")));
        assert!(saved.contains(if mutate == "1" {
            "FAIL: backing image SHA-256 changed"
        } else {
            "PASS: backing image SHA-256 unchanged: "
        }));
    }
    let output = Command::new("make")
        .current_dir(&root)
        .arg("storage-smoke")
        .arg(format!("CARGO={}", cargo.display()))
        .arg(format!(
            "STORAGE_DISK={}",
            directory.0.join("missing.raw").display()
        ))
        .arg(format!("STORAGE_SMOKE_LOG={}", log.display()))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains("disk image must be a regular file"));
    let bytes = fs::read(&disk).unwrap();
    let alias = directory.0.join("image-alias.log");
    fs::hard_link(&disk, &alias).unwrap();
    for alias in [&disk, &alias] {
        let output = Command::new("make")
            .current_dir(&root)
            .arg("storage-smoke")
            .arg(format!("CARGO={}", cargo.display()))
            .arg(format!("STORAGE_DISK={}", disk.display()))
            .arg(format!("STORAGE_SMOKE_LOG={}", alias.display()))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("Refusing to use the backing image as the serial log"));
        assert_eq!(fs::read(&disk).unwrap(), bytes);
    }

    let disk = directory.0.join("ext4.raw");
    let tools = directory.write(
        "fake-e2fsprogs",
        b"#!/bin/sh\nprintf '%s\\n' \"$E2FSPROGS_FAKE_TIME\" \"$@\" >>\"$TEST_TOOL_LOG\"\nexit \"${TEST_TOOL_STATUS:-0}\"\n",
    );
    fs::set_permissions(&tools, fs::Permissions::from_mode(0o700)).unwrap();
    let tool_log = directory.0.join("tools.log");
    let generate = |status| {
        Command::new("make")
            .current_dir(&root)
            .arg("storage-disk")
            .arg(format!("STORAGE_DISK={}", disk.display()))
            .arg(format!("MKE2FS={}", tools.display()))
            .arg(format!("DEBUGFS={}", tools.display()))
            .env("TEST_TOOL_LOG", &tool_log)
            .env("TEST_TOOL_STATUS", status)
            .output()
            .unwrap()
    };
    assert!(!generate("1").status.success());
    assert!(!disk.exists());
    let generated = generate("0");
    assert!(generated.status.success(), "{generated:?}");
    let bytes = fs::read(&disk).unwrap();
    assert_eq!(bytes.len(), 16 * 1024 * 1024);
    let calls = fs::read_to_string(&tool_log).unwrap();
    assert!(calls.contains("1700000000\n-q\n-t\next4\n"));
    assert!(calls.contains("hash_seed=7adeb7d0-6ba8-4f5b-83d6-bebd1649986d"));
    assert!(calls.contains("set_inode_field /hello.txt uid 0"));
    let before = calls;
    assert!(!generate("0").status.success());
    assert_eq!(fs::read(&disk).unwrap(), bytes);
    assert_eq!(fs::read_to_string(&tool_log).unwrap(), before);
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("simulator did not exit within ten seconds");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn termios(fd: &OwnedFd) -> libc::termios {
    unsafe {
        let mut attributes = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd.as_raw_fd(), &mut attributes), 0);
        attributes
    }
}

#[test]
fn signals_restore_terminal_canonical_mode_and_echo() {
    let directory = TestDirectory::new();
    let firmware = directory.write("loop.elf", &elf32(0x80000000, false, false, false));
    let kernel = directory.write("kernel.bin", &[]);
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let (master, slave) = unsafe {
            let mut master = -1;
            let mut slave = -1;
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                0
            );
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        let mut original = termios(&slave);
        original.c_lflag |= libc::ICANON | libc::ECHO;
        unsafe {
            assert_eq!(
                libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &original),
                0
            );
        }
        let mut child = simulator(&firmware)
            .args(["--max-cycles", "1000000000", "--kernel"])
            .arg(&kernel)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while termios(&slave).c_lflag & (libc::ICANON | libc::ECHO) != 0 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("simulator exited before enabling raw input: {status}");
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("simulator did not enable raw input");
            }
            thread::sleep(Duration::from_millis(5));
        }
        unsafe {
            assert_eq!(libc::kill(child.id() as libc::pid_t, signal), 0);
        }
        assert_eq!(wait_for_exit(&mut child).code(), Some(128 + signal));
        assert_eq!(termios(&slave).c_lflag, original.c_lflag);
        drop(master);
    }
}

#[test]
fn empty_isa_suite_fails_but_populated_suite_reports_results() {
    let directory = TestDirectory::new();
    let cargo = directory.write(
        "fake-cargo",
        b"#!/bin/sh\nprintf '%s\\n' \"$TEST_RESULT\"\n",
    );
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let make = |result: &str| {
        Command::new("make")
            .current_dir(&root)
            .args(["-o", "build", "-o", "riscv-tests-build", "riscv-tests"])
            .arg(format!("RISCV_TESTS_BIN_DIR={}", directory.0.display()))
            .arg("RISCV_TEST_SUITES=rv32ui-p")
            .arg(format!("CARGO={}", cargo.display()))
            .env("TEST_RESULT", result)
            .output()
            .unwrap()
    };
    directory.write("rv32ui-p-ignored.dump", b"ignored");
    let output = make("PASS");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no ISA test binaries"));
    directory.write("rv32ui-p-add", b"fixture");
    let output = make("PASS");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("PASS=1 FAIL=0"));
    let output = make("FAIL");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("PASS=0 FAIL=1"));
}
