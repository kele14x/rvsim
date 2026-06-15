/*
 * hello.S — Minimal bare-metal payload for OpenSBI fw_jump.
 *
 * Prints "Hello from rvsim!" to the UART and writes 1 to `tohost`
 * so the simulator exits with PASS.
 *
 * Assembled with the RV32 toolchain and linked at FW_JUMP_ADDR
 * (0x80400000) so OpenSBI lands here after firmware init.
 */

    .section .text
    .globl _start

_start:
    /* Load UART base address into t0 */
    lui     t0, 0x10000         /* t0 = 0x10000000 (UART0 base) */

    /* Print the message byte-by-byte */
    la      t1, message

1:  lbu     t2, 0(t1)           /* Load next byte */
    beqz    t2, done            /* NUL terminator → exit loop */

    /* Wait until UART TX FIFO is empty (LSR bit 5 = THRE) */
2:  lbu     t3, 5(t0)           /* Read LSR (offset 5) */
    andi    t3, t3, 0x20        /* Mask bit 5 */
    beqz    t3, 2b              /* Spin while not ready */

    /* Write character to THR (offset 0) */
    sb      t2, 0(t0)

    addi    t1, t1, 1           /* Advance to next character */
    j       1b

done:
    /* Write 1 to `tohost` so rvsim exits with PASS */
    la      t0, tohost
    li      t1, 1
    sw      t1, 0(t0)

    /* Fallback infinite loop if simulator doesn't exit */
3:  j       3b

    .section .rodata
message:
    .asciz "Hello from rvsim!\r\n"

    .section .data
    .globl tohost
    .globl fromhost
    .align 3
tohost:
    .quad 0
fromhost:
    .quad 0
