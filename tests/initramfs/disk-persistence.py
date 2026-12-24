import argparse
import hashlib
import math
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import termios
import time


PAYLOAD = "rvsim writable disk survives reboot"
PAYLOAD_SHA256 = hashlib.sha256((PAYLOAD + "\n").encode()).hexdigest()
CLEANUP_TIMEOUT = 10


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


class SerialGuest:
    def __init__(self, args, disk, writable, log):
        self.args = args
        self.disk = disk
        self.writable = writable
        self.log = log
        self.transcript = bytearray()
        self.child = None

    def __enter__(self):
        self.master, self.slave = pty.openpty()
        self.original = termios.tcgetattr(self.slave)
        self.deadline = time.monotonic() + self.args.timeout
        environment = os.environ.copy()
        for key in ("RVSIM_TRACE", "RVSIM_SBI_LOG", "RVSIM_UART_TRACE"):
            environment.pop(key, None)
        try:
            self.child = subprocess.Popen(
                [str(self.args.simulator), str(self.args.firmware),
                 "--kernel", str(self.args.kernel), "--dtb", str(self.args.dtb),
                 "--disk-rw" if self.writable else "--disk-ro", str(self.disk),
                 "--max-cycles", str(2**64 - 1)],
                stdin=self.slave, stdout=self.slave, stderr=self.slave,
                start_new_session=True, env=environment,
            )
        except BaseException:
            os.close(self.master)
            os.close(self.slave)
            raise
        return self

    def read(self):
        data = os.read(self.master, 65536)
        if not data:
            raise RuntimeError("Serial terminal closed unexpectedly")
        self.transcript.extend(data)
        self.log.write(data)
        self.log.flush()

    def wait(self, pattern, offset=0):
        while True:
            remaining = self.deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"TIMEOUT: waiting for {pattern!r}")
            text = bytes(self.transcript[offset:]).replace(b"\r", b"")
            if re.search(rb"^RVSIM_PERSIST_FAIL$", text, re.MULTILINE):
                raise RuntimeError("Guest persistence verification failed")
            if re.search(pattern, text, re.MULTILINE):
                if time.monotonic() >= self.deadline:
                    raise TimeoutError(f"TIMEOUT: waiting for {pattern!r}")
                return
            if self.child.poll() is not None:
                raise RuntimeError(f"Simulator exited unexpectedly: {self.child.returncode}")
            if select.select([self.master], [], [], min(remaining, 0.5))[0]:
                self.read()

    def command(self, command, marker):
        offset = len(self.transcript)
        text = f"if {command}; then printf '\\n{marker}\\n'; else printf '\\nRVSIM_PERSIST_FAIL\\n'; fi\n"
        os.write(self.master, text.encode())
        self.wait(b"^" + marker.encode() + rb"\n[\s\S]*?rvsim# ", offset)

    def signal_group(self, sig):
        try:
            os.killpg(self.child.pid, sig)
            return True
        except ProcessLookupError:
            return False
        except PermissionError:
            if sig != 0:
                raise
            # A denied signal-0 probe still means the process group exists.
            return True

    def __exit__(self, kind, error, traceback):
        forced = False
        try:
            try:
                self.signal_group(signal.SIGINT)
                deadline = time.monotonic() + CLEANUP_TIMEOUT
                reads = 16
                while True:
                    self.child.poll()
                    if not self.signal_group(0):
                        break
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        forced = True
                        break
                    if select.select([self.master] if reads else [], [], [], min(remaining, 0.05))[0]:
                        self.read()
                        reads -= 1
            finally:
                self.signal_group(signal.SIGKILL)
                self.child.wait(timeout=CLEANUP_TIMEOUT)
            for _ in range(16):
                if not select.select([self.master], [], [], 0)[0]:
                    break
                self.read()
            if termios.tcgetattr(self.slave) != self.original:
                raise RuntimeError("Simulator did not restore host terminal attributes")
            if forced:
                self.log.write(b"Cleanup: simulator process group required forced termination\n")
                if kind is None:
                    raise RuntimeError("Simulator required forced termination")
        finally:
            os.close(self.master)
            os.close(self.slave)


def persistence(args, log):
    with tempfile.TemporaryDirectory(prefix="rvsim-persistence-") as directory:
        disk = Path(directory) / "disk.raw"
        shutil.copyfile(args.disk, disk)
        disk.chmod(0o600)
        initial = sha256(disk)
        if initial != sha256(args.disk):
            raise RuntimeError("Disposable disk copy differs from the base image")
        log.write(b"=== Boot 1: writable disposable disk ===\n")
        with SerialGuest(args, disk, True, log) as guest:
            guest.wait(rb"^RVSIM_BUSYBOX_READY\n[\s\S]*?rvsim# ")
            guest.command(
                'test "$(blockdev --getro /dev/vda)" = 0 && '
                'mount -o remount,rw / && grep -q " / ext4 rw," /proc/mounts && '
                f"printf '%s\\n' '{PAYLOAD}' >/persist.txt && "
                'printf transient >/tmp/persistence-transient && sync && '
                'mount -o remount,ro / && grep -q " / ext4 ro," /proc/mounts',
                "RVSIM_PERSIST_WRITE_OK",
            )
        written = sha256(disk)
        if written == initial:
            raise RuntimeError("Writable boot did not change the disposable disk")
        log.write(b"=== Boot 2: fresh simulator, read-only disk ===\n")
        try:
            with SerialGuest(args, disk, False, log) as guest:
                guest.wait(rb"^RVSIM_BUSYBOX_READY\n[\s\S]*?rvsim# ")
                guest.command(
                    'test "$(blockdev --getro /dev/vda)" = 1 && '
                    'grep -q " / ext4 ro," /proc/mounts && '
                    f'test "$(/bin/busybox sha256sum /persist.txt)" = "{PAYLOAD_SHA256}  /persist.txt" && '
                    'test ! -e /tmp/persistence-transient',
                    "RVSIM_PERSIST_REBOOT_OK",
                )
        finally:
            if sha256(disk) != written:
                raise RuntimeError("Read-only reboot changed the disposable disk")
            log.write(f"PASS: read-only reboot image SHA-256 unchanged: {written}\n".encode())


def main():
    parser = argparse.ArgumentParser(description="Verify disk writes across two boots using a disposable image copy")
    for name in ("simulator", "firmware", "kernel", "dtb", "disk", "log"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=120, help="maximum seconds per boot (default: 120)")
    args = parser.parse_args()
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be a positive finite number")
    inputs = []
    try:
        for name in ("simulator", "firmware", "kernel", "dtb", "disk"):
            path = getattr(args, name).resolve(strict=True)
            if not path.is_file():
                raise ValueError(f"{name} must be a regular file")
            setattr(args, name, path)
            inputs.append(path.stat())
        args.log = args.log.absolute()
        if args.log.resolve() in (args.simulator, args.firmware, args.kernel, args.dtb, args.disk):
            raise ValueError("Refusing to use an input artifact as the serial log")
        args.log.parent.mkdir(parents=True, exist_ok=True)
        descriptor = os.open(args.log, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
        try:
            metadata = os.fstat(descriptor)
            if not stat.S_ISREG(metadata.st_mode):
                raise ValueError("Serial log must be a regular file")
            if any((metadata.st_dev, metadata.st_ino) == (item.st_dev, item.st_ino) for item in inputs):
                raise ValueError("Refusing to use an input artifact as the serial log")
            os.ftruncate(descriptor, 0)
            log = os.fdopen(descriptor, "wb")
        except BaseException:
            os.close(descriptor)
            raise
    except (OSError, ValueError) as error:
        parser.error(str(error))
    result = 0
    with log:
        before = None
        try:
            before = sha256(args.disk)
            persistence(args, log)
            log.write(b"PASS: writable disk data persisted across a fresh simulator boot\n")
        except (OSError, RuntimeError, TimeoutError) as error:
            log.write(f"FAIL: {error}\n".encode())
            result = 1
        finally:
            if before is not None:
                try:
                    after = sha256(args.disk)
                    if before != after:
                        raise RuntimeError("Base image SHA-256 changed")
                    log.write(f"PASS: base image SHA-256 unchanged: {after}\n".encode())
                except (OSError, RuntimeError) as error:
                    log.write(f"FAIL: {error}\n".encode())
                    result = 1
    print("PASS: writable disk reboot persistence" if result == 0 else "FAIL: writable disk reboot persistence")
    print(f"Serial log: {args.log}")
    return result


if __name__ == "__main__":
    sys.exit(main())
