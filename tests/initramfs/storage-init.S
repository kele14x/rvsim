    .text
    .globl _start
_start:
    li s3, 1
    lla a0, devtmpfs
    lla a1, devdir
    lla a2, devtmpfs
    li a3, 0
    li a4, 0
    li a7, 40
    ecall
    bltz a0, fail
    li s3, 2
    li a0, -100
    lla a1, disk
    li a2, 0
    li a3, 0
    li a7, 56
    ecall
    bltz a0, fail
    mv s0, a0
    lla s1, buffer
    li s2, 0
read_more:
    li s3, 3
    mv a0, s0
    add a1, s1, s2
    li a2, 4096
    sub a2, a2, s2
    li a7, 63
    ecall
    blez a0, fail
    add s2, s2, a0
    li t0, 4096
    bltu s2, t0, read_more
    li s3, 4
    li t0, 0
verify:
    li t1, 37
    mul t1, t0, t1
    addi t1, t1, 11
    srli t2, t0, 9
    xor t1, t1, t2
    andi t1, t1, 255
    add t2, s1, t0
    lbu t2, 0(t2)
    bne t1, t2, fail
    addi t0, t0, 1
    bltu t0, s2, verify
    li s3, 5
    mv a0, s0
    li a1, 0x125e
    lla a2, readonly
    li a7, 29
    ecall
    bltz a0, fail
    lla t0, readonly
    lw t0, 0(t0)
    li t1, 1
    bne t0, t1, fail
    mv a0, s0
    li a7, 57
    ecall
    lla a1, success
    li a2, 17
    j report
fail:
    li t0, 48
    add t0, t0, s3
    lla t1, failure_stage
    sb t0, 0(t1)
    lla a1, failure
    li a2, 27
report:
    li a0, 1
    li a7, 64
    ecall
1:  li a7, 124
    ecall
    j 1b

    .section .rodata
devtmpfs:
    .asciz "devtmpfs"
devdir:
    .asciz "/dev"
disk:
    .asciz "/dev/vda"
success:
    .ascii "RVSIM_STORAGE_OK\n"
    .data
failure:
    .ascii "RVSIM_STORAGE_FAIL stage="
failure_stage:
    .ascii "0\n"

    .bss
    .balign 16
buffer:
    .space 4096
readonly:
    .space 4
