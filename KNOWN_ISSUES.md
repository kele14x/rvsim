# Known issues

Remaining findings from the review of commit `0e71242`.

- **Source checked:** `2752d25`, on 2026-12-25.
- **Scope:** Disk-persistence test harness; two P2 issues and one P3 issue remain open.
- **Verification:** The source locations and unresolved behavior were checked. Reproduction notes below are from the prior review and were not rerun for this documentation update.
- **Status:** Documentation only; no implementation fixes are included.

The reviewed P1 write-through durability issue is fixed in `2752d25`: successful OUT requests synchronize the backing file before completion when FLUSH is not negotiated, and synchronization failures return IOERR.

## P2 — Persistence content verification is not byte-exact

- **Location:** [tests/initramfs/disk-persistence.py:141–142](tests/initramfs/disk-persistence.py#L141), `persistence()`.
- **Problem:** The second boot compares `$(cat /persist.txt)` with the expected text and checks the file length separately. BusyBox ash command substitution discards NUL bytes and trailing newlines.
- **Impact:** A file containing the expected payload followed by NUL instead of newline can pass both checks despite corrupted contents. The image hash check does not prevent this false positive: it only checks that the second boot leaves the already-written image unchanged.
- **Review reproduction:** Both checks accepted `PAYLOAD + NUL`, which has the same length as the required `PAYLOAD + newline`.
- **Suggested fix:** Compare bytes directly against a freshly generated expected file, or verify a guest-side checksum against the host-computed checksum. Ensure the required BusyBox applet is available.
- **Required regression:** Accept the correct payload with its newline; reject an equal-length payload with NUL replacing that newline, as well as truncated or altered contents.

## P2 — Simulator wrapper descendants can survive cleanup

- **Location:** [tests/initramfs/disk-persistence.py:47–54](tests/initramfs/disk-persistence.py#L47) and [93–102](tests/initramfs/disk-persistence.py#L93), `SerialGuest` process startup and cleanup.
- **Problem:** The simulator starts in a new session, but cleanup sends SIGINT and, if needed, SIGKILL only to the immediate child PID. It does not clean up descendants when a configurable simulator wrapper forks another process, including when the wrapper has already exited. Serial draining is also unbounded.
- **Impact:** Descendants may remain running after a test or timeout and may retain the PTY or disk file. A descendant continuously producing output can prevent cleanup from finishing.
- **Review reproduction:** A disposable fake simulator forked a child; that descendant remained alive after context cleanup completed. The reproduction explicitly terminated the leaked process afterward.
- **Suggested fix:** Terminate only the owned process group, including remaining members after the leader exits, with bounded escalation and bounded serial draining. Do not signal unrelated host processes.
- **Required regression:** Use an owned wrapper/descendant fixture to verify cleanup after success, failure, timeout, and early wrapper exit, including a continuously writing descendant.

## P3 — Success markers can bypass an expired deadline

- **Location:** [tests/initramfs/disk-persistence.py:69–80](tests/initramfs/disk-persistence.py#L69), `SerialGuest.wait()`.
- **Problem:** Marker matching returns success before checking the monotonic deadline.
- **Impact:** Buffered output containing a complete marker may be accepted after the per-boot timeout has expired, for example after scheduling or serial-logging delays.
- **Review reproduction:** `wait()` accepted a complete marker with its deadline set ten seconds in the past.
- **Suggested fix:** Check deadline expiration before accepting a success marker, maintaining the existing per-boot timeout policy.
- **Required regression:** Reject a matching marker when the deadline is already expired; accept it within the deadline and retain serial logs on timeout.
