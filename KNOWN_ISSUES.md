# Known issues

Findings from the review of commit `0e71242`, updated on 2026-12-25.

- **Status:** All three tracked persistence-harness issues are resolved. No open findings remain from that review.
- **Scope:** Harness and regression tests only; virtio-blk and synchronous DMA are unchanged by these fixes.
- **Verification:** The four persistence-harness regression tests pass, including corruption, process cleanup, deadline, disposable-copy, and log-alias checks. The GNU BusyBox two-boot persistence test passes with the checksum comparison, unchanged base-image and read-only reboot hashes, and restored host terminal attributes. A real one-second GNU timeout retains the timeout diagnostic and serial log without changing the base image.

The reviewed P1 write-through durability issue was fixed separately in `2752d25`: successful OUT requests synchronize the backing file before completion when FLUSH is not negotiated, and synchronization failures return IOERR.

## Resolved P2 — Persistence content verification was not byte-exact

- **Location:** [tests/initramfs/disk-persistence.py](tests/initramfs/disk-persistence.py), `persistence()`.
- **Previous behavior:** Shell substitution discarded NUL bytes and trailing newlines. Replacing the required payload newline with NUL could pass the string and length checks.
- **Fix:** Compare `/bin/busybox sha256sum /persist.txt` with the host-computed SHA-256 of the exact payload including its newline. Only the ASCII checksum output passes through shell substitution. The GNU BusyBox fixture has `CONFIG_SHA256SUM=y`; no image rebuild or new applet symlink is required.
- **Regression:** Accept correct bytes; reject NUL replacing the newline, truncation, altered bytes, and an extra newline. Exercise the actual generated checksum comparison through a shell.

## Resolved P2 — Simulator wrapper descendants could survive cleanup

- **Location:** [tests/initramfs/disk-persistence.py](tests/initramfs/disk-persistence.py), `SerialGuest.signal_group()` and `SerialGuest.__exit__()`.
- **Previous behavior:** Cleanup targeted only the immediate PID, leaving wrapper descendants running. Continuous serial output could make draining unbounded.
- **Fix:** Signal the owned process group created by `start_new_session=True`, including remaining members after the leader exits. Allow bounded graceful shutdown, then send SIGKILL and reap the immediate child with a timeout. Limit serial draining to 16 reads during graceful cleanup and 16 afterward. Preserve an existing test failure or timeout when forced termination is needed; an otherwise successful test fails if forced termination is required.
- **Regression:** Real owned wrapper/descendant processes cover success, guest failure, timeout, early wrapper exit, ignored SIGINT, and continuous output. Verify descendants stop, the leader is reaped, logs remain, and an unrelated sentinel process is untouched. A continuously readable mocked PTY verifies the final drain limit.
- **Boundary:** Cleanup covers the owned process group, not descendants that deliberately detach into another session or group.

## Resolved P3 — Success markers could bypass an expired deadline

- **Location:** [tests/initramfs/disk-persistence.py](tests/initramfs/disk-persistence.py), `SerialGuest.wait()`.
- **Previous behavior:** Marker matching returned success before checking the per-boot monotonic deadline.
- **Fix:** Check expiration before scanning output and again immediately before accepting a matching marker. The per-boot timeout policy is unchanged.
- **Regression:** Accept a buffered marker within the deadline; reject one at an expired deadline or when time expires during matching. Existing timeout tests continue to preserve serial logs and the base image.

Regression coverage is in [crates/rvsim-cli/tests/regressions.rs](crates/rvsim-cli/tests/regressions.rs).
