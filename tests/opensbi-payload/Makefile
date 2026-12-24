# Build the OpenSBI "hello world" payload.
#
CROSS_COMPILE ?= riscv32-unknown-linux-gnu-
CC      := $(CROSS_COMPILE)gcc
OBJCOPY := $(CROSS_COMPILE)objcopy

CFLAGS  := -march=rv32gc -mabi=ilp32d -nostdlib -fno-builtin -Wall
LDFLAGS := -nostdlib -static -T payload.ld

SRC   := hello.S
ELF   := ../opensbi-bin/hello.elf
BIN   := ../opensbi-bin/hello.bin

.PHONY: all clean

all: $(ELF) $(BIN)

$(ELF): $(SRC) payload.ld
	@mkdir -p ../opensbi-bin
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $(SRC)

$(BIN): $(ELF)
	$(OBJCOPY) -O binary $< $@

clean:
	rm -f $(ELF) $(BIN)
