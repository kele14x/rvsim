import argparse
import hashlib
import math
import os
from pathlib import Path
import selectors
import signal
import shutil
import stat
import subprocess
import sys
import time


MODES = {
    "linux": (b"RVSIM_LINUX_BOOT_OK", None, "Linux /init"),
    "net": (b"RVSIM_NET_OK", b"RVSIM_NET_FAIL", "Linux virtio-net ARP and ping"),
    "storage": (b"RVSIM_STORAGE_OK", b"RVSIM_STORAGE_FAIL", "Linux /dev/vda verification"),
    "rootfs": (b"RVSIM_ROOTFS_OK", b"RVSIM_ROOTFS_FAIL", "Linux disk-root /sbin/init"),
}
CLEANUP_TIMEOUT = 2


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def signal_group(child, sig):
    try:
        os.killpg(child.pid, sig)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        if sig != 0:
            raise
        return True


def read_output(selector, log, timeout):
    output = []
    for key, _ in selector.select(timeout):
        data = os.read(key.fd, 65536)
        if data:
            log.write(data)
            log.flush()
            if key.data == "stdout":
                output.append(data)
        else:
            selector.unregister(key.fileobj)
            key.fileobj.close()
    return output


def stop(child, selector, log):
    forced = False
    try:
        try:
            signal_group(child, signal.SIGTERM)
        except PermissionError:
            # Darwin can report EPERM for a group whose last member is exiting.
            child.wait(timeout=CLEANUP_TIMEOUT)
        deadline = time.monotonic() + CLEANUP_TIMEOUT
        while True:
            child.poll()
            if not signal_group(child, 0):
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                forced = True
                break
            read_output(selector, log, min(remaining, 0.05))
    finally:
        signal_group(child, signal.SIGKILL)
        child.wait(timeout=CLEANUP_TIMEOUT)
        for _ in range(16):
            read_output(selector, log, 0)
        for key in list(selector.get_map().values()):
            selector.unregister(key.fileobj)
            key.fileobj.close()
    if forced:
        raise RuntimeError("Simulator process group required forced termination")


def smoke(args, log):
    marker, failure, label = MODES[args.mode]
    command = args.command + [str(args.firmware), "--kernel", str(args.kernel),
                              "--dtb", str(args.dtb), "--max-cycles", str(2**64 - 1)]
    if args.disk is not None:
        command += ["--disk-ro", str(args.disk)]
    if args.mode == "net":
        command += ["--net"]
    environment = os.environ.copy()
    for key in ("RVSIM_TRACE", "RVSIM_SBI_LOG", "RVSIM_UART_TRACE"):
        environment.pop(key, None)
    start = time.monotonic()
    deadline = start + args.timeout
    line = bytearray()
    oversized = False
    with selectors.DefaultSelector() as selector:
        child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, start_new_session=True, env=environment)
        try:
            selector.register(child.stdout, selectors.EVENT_READ, "stdout")
            selector.register(child.stderr, selectors.EVENT_READ, "stderr")
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f"TIMEOUT: {label} marker not reached within {args.timeout:g} s")
                reached = False
                for data in read_output(selector, log, min(remaining, 0.1)):
                    for byte in data:
                        if byte == 10:
                            complete = bytes(line).removesuffix(b"\r")
                            if failure is not None and (complete == failure or complete.startswith(failure + b" ")):
                                raise RuntimeError(f"{label} failed: {complete.decode(errors='replace')}")
                            reached |= not oversized and complete == marker
                            line.clear()
                            oversized = False
                        elif len(line) < 128:
                            line.append(byte)
                        else:
                            oversized = True
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"TIMEOUT: {label} marker not reached within {args.timeout:g} s")
                status = child.poll()
                if status is not None and status != 0:
                    raise RuntimeError(f"Simulator exited unexpectedly: {status}")
                if reached:
                    elapsed = time.monotonic() - start
                    break
                if status is not None and not selector.get_map():
                    raise RuntimeError(f"Simulator exited before {marker.decode()}: {status}")
        finally:
            stop(child, selector, log)
    log.write(f"PASS: {label} reached in {elapsed:.3f} s\n".encode())


def interrupted(sig, frame):
    raise InterruptedError(f"Interrupted by signal {sig}")


def main():
    parser = argparse.ArgumentParser(description="Verify guest UART smoke markers and enforce a host deadline")
    parser.add_argument("--mode", choices=MODES, required=True)
    for name in ("firmware", "kernel", "dtb", "log"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--disk", type=Path, help="read-only backing image (required for storage/rootfs)")
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("command", nargs=argparse.REMAINDER, help="simulator command prefix after --")
    args = parser.parse_args()
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be a positive finite number")
    if args.mode in ("storage", "rootfs") and args.disk is None:
        parser.error(f"--mode {args.mode} requires --disk")
    if args.command[:1] == ["--"]:
        args.command.pop(0)
    if not args.command:
        parser.error("a simulator command is required after --")
    try:
        inputs = []
        for name in ("firmware", "kernel", "dtb", "disk"):
            path = getattr(args, name)
            if path is None:
                continue
            path = path.resolve(strict=True)
            if not path.is_file():
                raise ValueError(f"{name} must be a regular file")
            setattr(args, name, path)
            inputs.append(path.stat())
        executable = shutil.which(args.command[0])
        if executable is not None:
            inputs.append(Path(executable).stat())
        args.log = args.log.absolute()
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
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupted)
    result = 0
    with log:
        before = None
        try:
            if args.disk is not None:
                before = sha256(args.disk)
            smoke(args, log)
        except (OSError, RuntimeError, TimeoutError, subprocess.TimeoutExpired) as error:
            log.write(f"FAIL: {error}\n".encode())
            result = 1
        finally:
            if before is not None:
                try:
                    after = sha256(args.disk)
                    if before != after:
                        raise RuntimeError("backing image SHA-256 changed")
                    log.write(f"PASS: backing image SHA-256 unchanged: {after}\n".encode())
                except (OSError, RuntimeError) as error:
                    log.write(f"FAIL: {error}\n".encode())
                    result = 1
    _, _, label = MODES[args.mode]
    print(f"{'PASS' if result == 0 else 'FAIL'}: {label}")
    print(f"Serial log: {args.log}")
    return result


if __name__ == "__main__":
    sys.exit(main())
