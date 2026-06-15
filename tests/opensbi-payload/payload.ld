/*
 * payload.ld — Linker script for the OpenSBI payload.
 *
 * Places .text at FW_JUMP_ADDR (0x80400000) so OpenSBI's fw_jump
 * lands at the entry point after firmware initialization.
 */

OUTPUT_ARCH(riscv)
ENTRY(_start)

SECTIONS
{
    . = 0x80400000;

    .text : {
        *(.text .text.*)
    }

    .rodata : {
        *(.rodata .rodata.*)
    }

    .data : {
        *(.data .data.*)
        *(.sdata .sdata.*)
    }

    .bss : {
        __bss_start = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        __bss_end = .;
    }
}
