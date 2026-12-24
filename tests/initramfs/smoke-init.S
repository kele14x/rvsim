    .text
    .globl _start
_start:
    li a0, 1
    lla a1, marker
    lla a2, marker_end
    sub a2, a2, a1
    li a7, 64
    ecall
1:  li a7, 124
    ecall
    j 1b

    .section .rodata
marker:
    .ascii "RVSIM_LINUX_BOOT_OK\n"
marker_end:
