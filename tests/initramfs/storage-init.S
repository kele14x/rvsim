    .text
    .globl _start
_start:
    .option push
    .option norelax
    lla gp, __global_pointer$
    .option pop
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
    li s3, 3
    li a0, -100
    lla a1, mountdir
    li a2, 0755
    li a7, 34
    ecall
    bltz a0, fail
    li s3, 4
    lla a0, disk
    lla a1, mountdir
    lla a2, ext4
    li a3, 1
    li a4, 0
    li a7, 40
    ecall
    bltz a0, fail
    li s3, 5
    li a0, -100
    lla a1, filename
    li a2, 0
    li a3, 0
    li a7, 56
    ecall
    bltz a0, fail
    mv s0, a0
    li s3, 6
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
    li s3, 7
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
mountdir:
    .asciz "/mnt"
ext4:
    .asciz "ext4"
filename:
    .asciz "/mnt/hello.txt"
expected:
    .ascii "Hello from /dev/vda!\n"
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
    .space 64
readonly:
    .space 4
