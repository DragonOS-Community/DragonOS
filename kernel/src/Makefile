SUBDIR_ROOTS := .
DIRS := . $(shell find $(SUBDIR_ROOTS) -type d)
GARBAGE_PATTERNS := *.o *.s~ *.s *.S~ *.c~ *.h~ kernel
GARBAGE := $(foreach DIR,$(DIRS),$(addprefix $(DIR)/,$(GARBAGE_PATTERNS)))

DIR_LIB=libs
lib_patterns := *.a
LIB_FILES := $(foreach DIR,$(DIR_LIB),$(addprefix $(DIR)/,$(lib_patterns)))


# unwind/backtrace related
UNWIND_ENABLE ?= yes

ifeq ($(ARCH), loongarch64)
	UNWIND_ENABLE = no
endif

CFLAGS_UNWIND =
LDFLAGS_UNWIND =
RUSTFLAGS_UNWIND =
ifeq ($(UNWIND_ENABLE), yes)
	CFLAGS_UNWIND = -funwind-tables
	LDFLAGS_UNWIND = --eh-frame-hdr
	RUSTFLAGS +=  -Cforce-unwind-tables -Clink-arg=-Wl,eh_frame.ld -Cpanic=unwind
endif

LDFLAGS_X86_64 = -z noexecstack

CFLAGS = $(GLOBAL_CFLAGS) -fno-pie $(CFLAGS_UNWIND) -I $(shell pwd) -I $(shell pwd)/include

ifeq ($(ARCH), x86_64)
	CFLAGS +=  -I $(shell pwd)/arch/x86_64/include
else ifeq ($(ARCH), riscv64)
	CFLAGS +=  -I $(shell pwd)/arch/riscv64/include -I $(shell pwd)/arch/riscv64/
endif

export ASFLAGS := --64

LD_LIST := ""


kernel_subdirs := debug

# Nix environment doesn't support rustup-style toolchain selection
# TOOLCHAIN is exported from kernel/Makefile, fallback to default if not set
ifeq ($(USING_DRAGONOS_NIX_ENV),1)
TOOLCHAIN ?=
else
TOOLCHAIN ?= +nightly-2026-02-24
endif

include ../features.mk
kernel_rust_build = DRAGONOS_ACTUAL_BUILD=1 RUSTFLAGS="$(RUSTFLAGS)" INITRAM_PATH="$(INITRAM_PATH)" cargo $(TOOLCHAIN) $(CARGO_ZBUILD) build --release --target $(TARGET_JSON) $(kernel_feature_args)
skip_link_recipe = $(strip $(foreach flag,n q t,$(findstring $(flag),$(firstword -$(MAKEFLAGS)))))

ifneq ($(pvm_build),)
ifneq ($(ARCH),x86_64)
$(error The pvm feature requires ARCH=x86_64)
endif
override CARGO_TARGET_DIR := $(abspath ../target/pvm)
export CARGO_TARGET_DIR
override RUSTFLAGS += -Ccode-model=large -Crelocation-model=pic
endif

.PHONY: kernel_rust
kernel_rust:
	$(if $(pvm_build),$(error The PVM archive must be built in the PVM link transaction))
	$(kernel_rust_build)


all: kernel
ifneq ($(pvm_build),)
	$(MAKE) __link_pvm_x86_64_kernel
else ifeq ($(ARCH), x86_64)
	$(MAKE) __link_x86_64_kernel
else ifeq ($(ARCH), riscv64)
	rm -f ./debug/kallsyms.o
	$(MAKE) __link_riscv64_kernel
else ifeq ($(ARCH), loongarch64)
	rm -f ./debug/kallsyms.o
	$(MAKE) __link_loongarch64_kernel
else
	$(error Unknown ARCH: $(ARCH))
endif

	@echo "Kernel Build Done."

ECHO:
	@echo "$@"

$(kernel_subdirs): ECHO
	$(MAKE) -C $@ all CFLAGS="$(CFLAGS)" ASFLAGS="$(ASFLAGS)"  kernel_root_path="$(shell pwd)"

kernel: $(kernel_subdirs) $(if $(pvm_build),,kernel_rust)

__link_riscv64_kernel:
	@echo "Linking kernel..."
	$(LD) -b elf64-littleriscv -z muldefs $(LDFLAGS_UNWIND) -o kernel ../target/riscv64gc-unknown-none-elf/release/libdragonos_kernel.a -T arch/riscv64/link.ld --no-relax
# 生成kallsyms
	current_dir=$(pwd)

	@dbg='debug';for x in $$dbg; do \
		cd $$x;\
		$(MAKE) generate_kallsyms kernel_root_path="$(shell pwd)"||exit 1;\
		cd ..;\
	done

# 重新链接
	@echo "Re-Linking kernel..."
	@echo $(shell find . -name "*.o")
	$(LD) -b elf64-littleriscv -z muldefs $(LDFLAGS_UNWIND) -o kernel ../target/riscv64gc-unknown-none-elf/release/libdragonos_kernel.a ./debug/kallsyms.o  -T arch/riscv64/link.ld --no-relax
	@echo "Generating kernel ELF file..."

ifeq ($(UNWIND_ENABLE), yes)
	$(OBJCOPY) -I elf64-littleriscv -O elf64-littleriscv kernel ../../bin/kernel/kernel.elf
else
	$(OBJCOPY) -I elf64-littleriscv -O elf64-littleriscv -R ".eh_frame" kernel ../../bin/kernel/kernel.elf
endif
	@rm kernel
	$(MAKE) __dragon_stub PAYLOAD_ELF="$(shell pwd)/../../bin/kernel/kernel.elf"



X86_KERNEL_ELF := $(abspath ../../bin/kernel/kernel.elf)
X86_KERNEL_ARCHIVE := ../target/x86_64-unknown-none/release/libdragonos_kernel.a
X86_KERNEL_LDS := arch/x86_64/link.lds
X86_KERNEL_LDFLAGS := -b elf64-x86-64 -z muldefs $(LDFLAGS_X86_64) $(LDFLAGS_UNWIND) --no-relax
X86_KERNEL_LDFLAGS += --wrap=memcpy --wrap=memset --wrap=memcmp
PVM_KERNEL_ELF := $(abspath ../../bin/kernel/pvm/kernel.elf)
PVM_BUILD_LOCK := $(abspath ../../bin/kernel/pvm/.build.lock)
PVM_KERNEL_ARCHIVE := $(CARGO_TARGET_DIR)/x86_64-unknown-none/release/libdragonos_kernel.a
PVM_BOOTSTRAP_TARGET := $(CARGO_TARGET_DIR)/bootstrap
PVM_TOOLS_TARGET := $(CARGO_TARGET_DIR)/tools
PVM_KERNEL_LDS := arch/x86_64/pvm/link.lds
PVM_KERNEL_LDFLAGS := -pie --no-dynamic-linker --no-relax --gc-sections -z text -z noexecstack $(LDFLAGS_UNWIND)
READELF ?= readelf

.PHONY: __link_pvm_x86_64_kernel
__link_pvm_x86_64_kernel:
	$(if $(pvm_build),,$(error The PVM linker requires the pvm feature))
	+@set -eu; \
	$(if $(skip_link_recipe),exit 0;) \
	output="$(PVM_KERNEL_ELF)"; \
	mkdir -p "$$(dirname "$$output")" "$(dir $(PVM_BUILD_LOCK))"; \
	exec 9>"$(PVM_BUILD_LOCK)"; \
	flock -x 9; \
	work=$$(mktemp -d "$$output.link.XXXXXX"); \
	trap 'find "$$work" -depth -delete' EXIT; \
	trap 'exit 1' HUP INT TERM; \
	$(MAKE) -C ../../build-scripts all CARGO_TARGET_DIR="$(PVM_TOOLS_TARGET)" RUSTFLAGS=; \
	$(kernel_rust_build); \
	RUSTFLAGS="-C relocation-model=pic -Z plt=yes" cargo $(TOOLCHAIN) build --release --locked \
		-Z build-std=core,compiler_builtins -Z build-std-features=compiler-builtins-mem \
		--manifest-path ../crates/pvm-bootstrap/Cargo.toml --target x86_64-unknown-none \
		--target-dir "$(PVM_BOOTSTRAP_TARGET)"; \
	$(LD) -r --gc-sections -u pvm_boot_main -u pvm_boot_reject \
		"$(PVM_BOOTSTRAP_TARGET)/x86_64-unknown-none/release/libpvm_bootstrap.a" -o "$$work/early.o"; \
	$(OBJCOPY) --strip-debug --prefix-alloc-sections=.pvm.early \
		--keep-global-symbol=pvm_boot_main --keep-global-symbol=pvm_boot_reject \
		"$$work/early.o" "$$work/pvm-early.o"; \
	$(NM) -u "$$work/pvm-early.o" > "$$work/pvm-early.undefined"; \
	if test -s "$$work/pvm-early.undefined"; then cat "$$work/pvm-early.undefined" >&2; exit 1; fi; \
	$(READELF) -rW "$$work/pvm-early.o" > "$$work/pvm-early.relocs"; \
	awk '/R_X86_64_/ && $$3 != "R_X86_64_PC32" && $$3 != "R_X86_64_PLT32" { print > "/dev/stderr"; invalid=1 } END { exit invalid }' "$$work/pvm-early.relocs"; \
	$(LD) $(PVM_KERNEL_LDFLAGS) -T "$(PVM_KERNEL_LDS)" -o "$$work/initial.elf" "$$work/pvm-early.o" "$(PVM_KERNEL_ARCHIVE)"; \
	$(MAKE) -C debug generate_kallsyms kernel_root_path="$(CURDIR)" KALLSYMS_ELF="$$work/initial.elf" KALLSYMS_BASE="$$work/kallsyms" KALLSYMS_FLAGS=--relative KALLSYMS_GEN="$(PVM_TOOLS_TARGET)/release/gen_kallsyms"; \
	$(LD) $(PVM_KERNEL_LDFLAGS) -T "$(PVM_KERNEL_LDS)" -o "$$work/final.elf" "$$work/pvm-early.o" "$(PVM_KERNEL_ARCHIVE)" "$$work/kallsyms.o"; \
	for pass in initial final; do \
		$(NM) --defined-only -n "$$work/$$pass.elf" > "$$work/$$pass.nm"; \
		awk '$$3 == "_text" { text=1 } text && $$2 ~ /^[TtWw]$$/ && $$3 !~ /^kallsyms_/; $$3 == "_etext" { text=0 }' "$$work/$$pass.nm" > "$$work/$$pass.text"; \
		test -s "$$work/$$pass.text"; \
	done; \
	if ! cmp -s "$$work/initial.text" "$$work/final.text"; then echo "PVM text symbols changed during kallsyms relink" >&2; diff -u "$$work/initial.text" "$$work/final.text" | head -40 >&2; exit 1; fi; \
	LC_ALL=C $(READELF) -hWr "$$work/final.elf" > "$$work/final.elfinfo"; \
	awk '/Type:[[:space:]]+EXEC/ { executable=1 } /R_X86_64_/ { relocations++; if ($$3 != "R_X86_64_RELATIVE" || $$2 !~ /^0*8$$/) { if (!invalid) print > "/dev/stderr"; invalid=1 } } END { if (!executable || !relocations || invalid) { print "Unexpected PVM ELF type or dynamic relocations" > "/dev/stderr"; exit 1 } }' "$$work/final.elfinfo"; \
	mv -f "$$work/final.elf" "$$output"

__link_x86_64_kernel:
	$(if $(pvm_build),$(error Cannot link a PVM archive with the native linker script))
	+@set -eu; \
	$(if $(skip_link_recipe),exit 0;) \
	output="$(X86_KERNEL_ELF)"; \
	mkdir -p "$$(dirname "$$output")"; \
	work=$$(mktemp -d "$$output.link.XXXXXX"); \
	trap 'rm -rf -- "$$work"' EXIT; \
	trap 'exit 1' HUP INT TERM; \
	echo "Linking kernel..."; \
	$(LD) $(X86_KERNEL_LDFLAGS) -o "$$work/initial.elf" "$(X86_KERNEL_ARCHIVE)" -T "$(X86_KERNEL_LDS)"; \
	$(MAKE) -C debug generate_kallsyms kernel_root_path="$(CURDIR)" KALLSYMS_ELF="$$work/initial.elf" KALLSYMS_BASE="$$work/kallsyms"; \
	echo "Re-Linking kernel..."; \
	$(LD) $(X86_KERNEL_LDFLAGS) -o "$$work/final.elf" "$(X86_KERNEL_ARCHIVE)" "$$work/kallsyms.o" -T "$(X86_KERNEL_LDS)"; \
	$(OBJCOPY) -I elf64-x86-64 -O elf64-x86-64 $(if $(filter yes,$(UNWIND_ENABLE)),,-R .eh_frame) "$$work/final.elf" "$$work/kernel.elf"; \
	mv -f "$$work/kernel.elf" "$$output"


__link_loongarch64_kernel:
	@echo "Linking kernel..."
	$(LD) -b elf64-loongarch -z muldefs $(LDFLAGS_UNWIND) -o kernel $(shell find . -name "*.o") ../target/loongarch64-unknown-none/release/libdragonos_kernel.a -T arch/loongarch64/link.ld --no-relax
# 生成kallsyms
	current_dir=$(pwd)

	@dbg='debug';for x in $$dbg; do \
		cd $$x;\
		$(MAKE) generate_kallsyms kernel_root_path="$(shell pwd)"||exit 1;\
		cd ..;\
	done

# 重新链接
	@echo "Re-Linking kernel..."
	@echo $(shell find . -name "*.o")
	$(LD) -b elf64-loongarch -z muldefs $(LDFLAGS_UNWIND) -o kernel $(shell find . -name "*.o") ../target/loongarch64-unknown-none/release/libdragonos_kernel.a ./debug/kallsyms.o  -T arch/loongarch64/link.ld --no-relax
	@echo "Generating kernel ELF file..."
# 生成内核文件
ifeq ($(UNWIND_ENABLE), yes)
	$(OBJCOPY) -I elf64-loongarch -O elf64-loongarch kernel ../../bin/kernel/kernel.elf
else
	$(OBJCOPY) -I elf64-loongarch -O elf64-loongarch -R ".eh_frame" kernel ../../bin/kernel/kernel.elf
endif
	rm kernel

__dragon_stub:
	@echo "Linking dragon_stub..."
	@mkdir -p $(ROOT_PATH)/bin/sysroot
	PAYLOAD_ELF=$(PAYLOAD_ELF) TARGET_SYSROOT=$(ROOT_PATH)/bin/sysroot $(MAKE) -C $(ROOT_PATH)/kernel/submodules/DragonStub install -j $(NPROCS)


clean:
	@cargo clean
	rm -rf $(GARBAGE)
	@list='$(kernel_subdirs)'; for subdir in $$list; do \
		echo "Clean in dir: $$subdir";\
		cd $$subdir && $(MAKE) clean;\
		cd .. ;\
	done

.PHONY: check
check:
	RUSTFLAGS="$(RUSTFLAGS)" cargo $(TOOLCHAIN) $(CARGO_ZBUILD) check --workspace --message-format=json --target $(TARGET_JSON) $(kernel_feature_args)
