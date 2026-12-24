    .text
    .globl _start
_start:
    .option push
    .option norelax
    lla gp, __global_pointer$
    .option pop
    li s3, 1
    li a7, 172
    ecall
    li t0, 1
    bne a0, t0, fail
    li s3, 2
    lla a0, root
    li a1, 88
    lla a2, filesystem
    li a7, 43
    ecall
    bltz a0, fail
    lla t0, filesystem
    lw t1, 0(t0)
    li t2, 0xef53
    bne t1, t2, fail
    lw t1, 64(t0)
    andi t1, t1, 1
    beqz t1, fail
    li s3, 3
    li a0, -100
    lla a1, disk
    li a2, 0
    li a3, 0
    li a7, 56
    ecall
    bltz a0, fail
    mv s0, a0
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
    li s3, 4
    li a0, -100
    lla a1, filename
    li a2, 0
    li a3, 0
    li a7, 56
    ecall
    bltz a0, fail
    mv s0, a0
    li s3, 5
    lla s1, buffer
    li s2, 0
read_more:
    mv a0, s0
    add a1, s1, s2
    li a2, 64
    sub a2, a2, s2
    li a7, 63
    ecall
    bltz a0, fail
    beqz a0, verify_length
    add s2, s2, a0
    li t0, 64
    bgeu s2, t0, fail
    j read_more
verify_length:
    li t0, 21
    bne s2, t0, fail
    li s3, 6
    lla t1, expected
verify:
    lbu t2, 0(s1)
    lbu t3, 0(t1)
    bne t2, t3, fail
    addi s1, s1, 1
    addi t1, t1, 1
    addi t0, t0, -1
    bnez t0, verify
    mv a0, s0
    li a7, 57
    ecall
    li a0, 1
    lla a1, buffer
    li a2, 21
    li a7, 64
    ecall
    lla a1, success
    li a2, 16
    j report
fail:
    li t0, 48
    add t0, t0, s3
    lla t1, failure_stage
    sb t0, 0(t1)
    lla a1, failure
    li a2, 26
report:
    li a0, 1
    li a7, 64
    ecall
1:  li a7, 124
    ecall
    j 1b

    .section .rodata
root:
    .asciz "/"
disk:
    .asciz "/dev/vda"
filename:
    .asciz "/hello.txt"
expected:
    .ascii "Hello from /dev/vda!\n"
success:
    .ascii "RVSIM_ROOTFS_OK\n"
    .data
failure:
    .ascii "RVSIM_ROOTFS_FAIL stage="
failure_stage:
    .ascii "0\n"

    .bss
    .balign 16
filesystem:
    .space 88
buffer:
    .space 64
readonly:
    .space 4
