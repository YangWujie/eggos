K=kernel
U=user

RUST_TARGET = riscv64gc-unknown-none-elf
CARGO = cargo
TARGET_DIR = target/$(RUST_TARGET)/release
KERNEL_LIB = $(TARGET_DIR)/libxv6_kernel.a
MKFS = target/release/mkfs

ASM_OBJS = \
  $K/entry.o \
  $K/swtch.o \
  $K/trampoline.o \
  $K/kernelvec.o

# riscv64-unknown-elf- or riscv64-linux-gnu-
# perhaps in /opt/riscv/bin
#TOOLPREFIX = 

# Try to infer the correct TOOLPREFIX if not set
ifndef TOOLPREFIX
TOOLPREFIX := $(shell if riscv64-unknown-elf-objdump -i 2>&1 | grep 'elf64-big' >/dev/null 2>&1; \
	then echo 'riscv64-unknown-elf-'; \
	elif riscv64-elf-objdump -i 2>&1 | grep 'elf64-big' >/dev/null 2>&1; \
	then echo 'riscv64-elf-'; \
	elif riscv64-none-elf-objdump -i 2>&1 | grep 'elf64-big' >/dev/null 2>&1; \
	then echo 'riscv64-none-elf-'; \
	elif riscv64-linux-gnu-objdump -i 2>&1 | grep 'elf64-big' >/dev/null 2>&1; \
	then echo 'riscv64-linux-gnu-'; \
	elif riscv64-unknown-linux-gnu-objdump -i 2>&1 | grep 'elf64-big' >/dev/null 2>&1; \
	then echo 'riscv64-unknown-linux-gnu-'; \
	else echo "***" 1>&2; \
	echo "*** Error: Couldn't find a riscv64 version of GCC/binutils." 1>&2; \
	echo "*** To turn off this error, run 'gmake TOOLPREFIX= ...'." 1>&2; \
	echo "***" 1>&2; exit 1; fi)
endif

QEMU = qemu-system-riscv64
MIN_QEMU_VERSION = 7.2

CC = $(TOOLPREFIX)gcc
LD = $(TOOLPREFIX)ld
OBJDUMP = $(TOOLPREFIX)objdump

# Deterministic builds.
DETFLAGS = -ffile-prefix-map=$(CURDIR)=.

LDFLAGS = -z max-page-size=4096

.PHONY: fmt fmt-check clippy test-host test-qemu test-quick test-stress test check clean qemu qemu-gdb check-qemu-version print-gdbport

SHARED_SRCS = $(wildcard Cargo.toml Cargo.lock .cargo/config.toml shared/Cargo.toml shared/*.rs)
KERNEL_SRCS = $(SHARED_SRCS) $(wildcard kernel/Cargo.toml kernel/*.rs kernel/*/*.rs kernel/*/*/*.rs) $K/page_consts.h
USER_SRCS = $(SHARED_SRCS) $(wildcard user/Cargo.toml user/build.rs user/user.ld user/*.rs user/runtime/Cargo.toml user/runtime/*.rs)
MKFS_SRCS = $(SHARED_SRCS) $(wildcard mkfs/Cargo.toml mkfs/*.rs)

$(KERNEL_LIB): $(KERNEL_SRCS)
	$(CARGO) build --release --target $(RUST_TARGET) -p xv6-kernel

$K/kernel: $(ASM_OBJS) $(KERNEL_LIB) $K/kernel.ld
	$(LD) $(LDFLAGS) -T $K/kernel.ld -o $K/kernel $K/entry.o $(KERNEL_LIB) $K/swtch.o $K/trampoline.o $K/kernelvec.o
	$(OBJDUMP) -S $K/kernel > $K/kernel.asm
	$(OBJDUMP) -t $K/kernel | sed '1,/SYMBOL TABLE/d; s/ .* / /; /^$$/d' > $K/kernel.sym

$K/%.o: $K/%.S
	$(CC) -march=rv64gc -g $(DETFLAGS) -c -o $@ $<

# entry.S and trampoline.S include these headers.
$K/entry.o: $K/page_consts.h
$K/trampoline.o: $K/memlayout.h $K/page_consts.h

tags: $(ASM_OBJS)
	etags kernel/*.S kernel/*.rs kernel/*/*.rs kernel/*/*/*.rs shared/*.rs mkfs/*.rs

# ---------------------------------------------------------------------------
# Rust user programs and mkfs (built via Cargo workspace).
# ---------------------------------------------------------------------------

USER_BINS = \
	cat \
	echo \
	forktest \
	grep \
	init \
	kill \
	ln \
	ls \
	mkdir \
	rm \
	sh \
	stressfs \
	grind \
	wc \
	zombie \
	logstress \
	forphan \
	dorphan \
	sync \
	hello_rust \
	usertests

UPROGS = $(addprefix $U/_,$(USER_BINS))
USER_STAMP = $(TARGET_DIR)/.user.stamp

$(USER_STAMP): $(USER_SRCS)
	$(CARGO) build --release --target $(RUST_TARGET) -p xv6-user
	touch $@

$(UPROGS): $U/_%: $(USER_STAMP)
	cp $(TARGET_DIR)/$* $@
	$(OBJDUMP) -S $@ > $U/$*.asm
	$(OBJDUMP) -t $@ | sed '1,/SYMBOL TABLE/d; s/ .* / /; /^$$/d' > $U/$*.sym

$(MKFS): $(MKFS_SRCS)
	$(CARGO) build --release -p mkfs

fs.img: $(MKFS) README $(UPROGS)
	$(MKFS) fs.img README $(UPROGS)

clean:
	rm -f *.tex *.dvi *.idx *.aux *.log *.ind *.ilg \
	*/*.o */*.d */*.asm */*.sym \
	$U/runtime/*.rlib $U/runtime/*.a $U/runtime/*.o \
	$K/kernel $K/libkernel_rust.a fs.img \
	mkfs/mkfs .gdbinit \
	$(UPROGS)
	$(CARGO) clean

# try to generate a unique GDB port
GDBPORT = $(shell expr `id -u` % 5000 + 25000)
# QEMU's gdb stub command line changed in 0.11
QEMUGDB = $(shell if $(QEMU) -help | grep -q '^-gdb'; \
	then echo "-gdb tcp::$(GDBPORT)"; \
	else echo "-s -p $(GDBPORT)"; fi)
ifndef CPUS
CPUS := 3
endif

QEMUOPTS = -machine virt -bios none -kernel $K/kernel -m 128M -smp $(CPUS) -nographic
QEMUOPTS += -global virtio-mmio.force-legacy=false
QEMUOPTS += -drive file=fs.img,if=none,format=raw,id=x0
QEMUOPTS += -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0

qemu: check-qemu-version $K/kernel fs.img
	$(QEMU) $(QEMUOPTS)

.gdbinit: .gdbinit.tmpl-riscv
	sed "s/:1234/:$(GDBPORT)/" < $^ > $@

qemu-gdb: $K/kernel .gdbinit fs.img
	@echo "*** Now run 'gdb' in another window." 1>&2
	$(QEMU) $(QEMUOPTS) -S $(QEMUGDB)

print-gdbport:
	@echo $(GDBPORT)

QEMU_VERSION := $(shell $(QEMU) --version | head -n 1 | sed -E 's/^QEMU emulator version ([0-9]+\.[0-9]+)\..*/\1/')
check-qemu-version:
	@if [ "$(shell echo "$(QEMU_VERSION) >= $(MIN_QEMU_VERSION)" | bc)" -eq 0 ]; then \
		echo "ERROR: Need qemu version >= $(MIN_QEMU_VERSION)"; \
		exit 1; \
	fi

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --target $(RUST_TARGET) -p xv6-kernel -p xv6user -p xv6-user -- -D warnings
	$(CARGO) clippy -p xv6-shared -p mkfs -- -D warnings

test-host:
	$(CARGO) test -p xv6-shared -p mkfs

test-qemu: $K/kernel fs.img
	python3 test-xv6.py usertests
	python3 test-xv6.py crash
	python3 test-xv6.py console

test-quick: test-host $K/kernel fs.img
	python3 test-xv6.py -q usertests
	python3 test-xv6.py console

test: test-host test-qemu

test-stress: $K/kernel fs.img
	python3 test-xv6.py grind
	CPUS=1 python3 test-xv6.py -q usertests
	CPUS=4 python3 test-xv6.py -q usertests

check: fmt-check clippy test
