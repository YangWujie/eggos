K=kernel
U=user

OBJS = \
  $K/entry.o \
  $K/libkernel_rust.a \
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
OBJCOPY = $(TOOLPREFIX)objcopy
OBJDUMP = $(TOOLPREFIX)objdump

# Rust toolchain for freestanding riscv64 user programs.
RUSTC = rustc
RUST_TARGET = riscv64gc-unknown-none-elf
RUSTFLAGS = --target=$(RUST_TARGET) --edition=2021 -O -C panic=abort -C relocation-model=static
KERNEL_RUSTFLAGS = --target=$(RUST_TARGET) --edition=2021 -O -C panic=abort \
	-C relocation-model=static -C code-model=medium

# Deterministic builds.
DETFLAGS = -ffile-prefix-map=$(CURDIR)=.

CFLAGS = -Wall -Werror -Wno-unknown-attributes -O -fno-omit-frame-pointer -ggdb -gdwarf-2
CFLAGS += $(DETFLAGS)
CFLAGS += -march=rv64gc
CFLAGS += -std=gnu99
CFLAGS += -MD
CFLAGS += -mcmodel=medany
CFLAGS += -ffreestanding
CFLAGS += -fno-common -nostdlib
CFLAGS += -fno-delete-null-pointer-checks
CFLAGS += -fno-builtin-strncpy -fno-builtin-strncmp -fno-builtin-strlen -fno-builtin-memset
CFLAGS += -fno-builtin-memmove -fno-builtin-memcmp -fno-builtin-log -fno-builtin-bzero
CFLAGS += -fno-builtin-strchr -fno-builtin-exit -fno-builtin-malloc -fno-builtin-putc
CFLAGS += -fno-builtin-free
CFLAGS += -fno-builtin-memcpy -Wno-main
CFLAGS += -fno-builtin-printf -fno-builtin-fprintf -fno-builtin-vprintf
CFLAGS += -I.
CFLAGS += $(shell $(CC) -fno-stack-protector -E -x c /dev/null >/dev/null 2>&1 && echo -fno-stack-protector)

# Disable PIE when possible (for Ubuntu 16.10 toolchain)
ifneq ($(shell $(CC) -dumpspecs 2>/dev/null | grep -e '[^f]no-pie'),)
CFLAGS += -fno-pie -no-pie
endif
ifneq ($(shell $(CC) -dumpspecs 2>/dev/null | grep -e '[^f]nopie'),)
CFLAGS += -fno-pie -nopie
endif

LDFLAGS = -z max-page-size=4096

$K/kernel: $(OBJS) $K/kernel.ld
	$(LD) $(LDFLAGS) -T $K/kernel.ld -o $K/kernel $(OBJS) 
	$(OBJDUMP) -S $K/kernel > $K/kernel.asm
	$(OBJDUMP) -t $K/kernel | sed '1,/SYMBOL TABLE/d; s/ .* / /; /^$$/d' > $K/kernel.sym

$K/%.o: $K/%.S
	$(CC) -march=rv64gc -g $(DETFLAGS) -c -o $@ $<

# trampoline.S includes these headers.
$K/trampoline.o: $K/riscv.h $K/memlayout.h

KERNEL_RUST_SRCS = $(wildcard $K/*.rs $K/*/*.rs)

$K/libkernel_rust.a: $(KERNEL_RUST_SRCS) shared/layout.rs shared/abi.rs
	$(RUSTC) $(KERNEL_RUSTFLAGS) --crate-type=staticlib --crate-name=kernel_rust -o $@ $K/lib.rs

tags: $(OBJS)
	etags kernel/*.S kernel/*.rs kernel/*/*.rs mkfs/*.rs

# ---------------------------------------------------------------------------
# Rust user runtime and programs.
# ---------------------------------------------------------------------------

RUST_SRCS = \
	$U/runtime/lib.rs \
	$U/runtime/sys.rs \
	$U/runtime/mem.rs \
	$U/runtime/ulib.rs

RUSTLIB = $U/runtime/libxv6user.rlib
RUSTSTATIC = $U/runtime/libxv6user.a

$(RUSTLIB): $(RUST_SRCS) shared/abi.rs shared/layout.rs
	$(RUSTC) $(RUSTFLAGS) --crate-type=rlib --crate-name=xv6user -o $@ $U/runtime/lib.rs

$(RUSTSTATIC): $(RUST_SRCS) shared/abi.rs shared/layout.rs
	$(RUSTC) $(RUSTFLAGS) --crate-type=staticlib --crate-name=xv6user -o $@ $U/runtime/lib.rs

RUSTPROGS=\
	$U/_cat\
	$U/_echo\
	$U/_forktest\
	$U/_grep\
	$U/_init\
	$U/_kill\
	$U/_ln\
	$U/_ls\
	$U/_mkdir\
	$U/_rm\
	$U/_sh\
	$U/_stressfs\
	$U/_grind\
	$U/_wc\
	$U/_zombie\
	$U/_logstress\
	$U/_forphan\
	$U/_dorphan\
	$U/_sync\
	$U/_hello_rust

RUSTOBJS = $(patsubst $U/_%,$U/%.o,$(RUSTPROGS))

$(RUSTOBJS): $U/%.o: $U/%.rs $(RUSTLIB)
	$(RUSTC) $(RUSTFLAGS) --crate-type=lib --emit=obj --extern xv6user=$(RUSTLIB) -o $@ $<

$(RUSTPROGS): $U/_%: $U/%.o $(RUSTLIB) $(RUSTSTATIC) $U/user.ld
	$(LD) $(LDFLAGS) --gc-sections -s --start-group -e start -T $U/user.ld \
		-o $@ $< $(RUSTLIB) $(RUSTSTATIC) --end-group
	$(OBJDUMP) -S $@ > $U/$*.asm
	$(OBJDUMP) -t $@ | sed '1,/SYMBOL TABLE/d; s/ .* / /; /^$$/d' > $U/$*.sym

# usertests is Rust too now.
$U/usertests.o: $U/usertests.rs $(RUSTLIB)
	$(RUSTC) $(RUSTFLAGS) --crate-type=lib --emit=obj --extern xv6user=$(RUSTLIB) -o $@ $U/usertests.rs

$U/_usertests: $U/usertests.o $(RUSTLIB) $(RUSTSTATIC) $U/user.ld
	$(LD) $(LDFLAGS) --gc-sections -s --start-group -e start -T $U/user.ld \
		-o $@ $< $(RUSTLIB) $(RUSTSTATIC) --end-group
	$(OBJDUMP) -S $@ > $U/usertests.asm
	$(OBJDUMP) -t $@ | sed '1,/SYMBOL TABLE/d; s/ .* / /; /^$$/d' > $U/usertests.sym

mkfs/mkfs: mkfs/mkfs.rs shared/layout.rs
	$(RUSTC) --edition=2021 -O -o $@ $<

# Prevent deletion of intermediate files, e.g. cat.o, after first build, so
# that disk image changes after first build are persistent until clean.  More
# details:
# http://www.gnu.org/software/make/manual/html_node/Chained-Rules.html
.PRECIOUS: %.o

UPROGS = $(RUSTPROGS) $U/_usertests

fs.img: mkfs/mkfs README $(UPROGS)
	mkfs/mkfs fs.img README $(UPROGS)

-include kernel/*.d user/*.d

clean: 
	rm -f *.tex *.dvi *.idx *.aux *.log *.ind *.ilg \
	*/*.o */*.d */*.asm */*.sym \
	$U/runtime/*.rlib $U/runtime/*.a $U/runtime/*.o \
	$K/kernel $K/libkernel_rust.a fs.img \
	mkfs/mkfs .gdbinit \
	$(UPROGS)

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

.PHONY: fmt
fmt:
	rustfmt --edition 2021 $(wildcard kernel/*.rs kernel/*/*.rs shared/*.rs user/*.rs user/runtime/*.rs mkfs/*.rs)
