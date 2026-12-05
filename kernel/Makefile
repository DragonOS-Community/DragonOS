# 导入环境变量
include ./env.mk
include features.mk

# Nix environment doesn't support rustup-style toolchain selection
ifeq ($(USING_DRAGONOS_NIX_ENV),1)
export TOOLCHAIN =
else
export TOOLCHAIN := +nightly-2026-02-24
endif

# export ARCH ?= x86_64
# 如果是x86_64, 则使用x86_64-unknown-none.json作为target
ifeq ($(ARCH), x86_64)
	export TARGET_JSON=arch/x86_64/x86_64-unknown-none.json
else ifeq ($(ARCH), riscv64)
	export TARGET_JSON=arch/riscv64/riscv64gc-unknown-none-elf.json
else ifeq ($(ARCH), loongarch64)
	export TARGET_JSON=arch/loongarch64/loongarch64-unknown-none.json
else
	$(error "Unsupported ARCH: $(ARCH)")
endif

export CARGO_ZBUILD=-Zjson-target-spec -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem

.PHONY: ECHO
ECHO:
	@echo "$@"

all:
ifeq ($(pvm_build),)
	$(MAKE) -C ../build-scripts all
endif
	$(MAKE) -C src all ARCH=$(ARCH) || (sh -c "echo 内核编译失败" && exit 1)


clean:
	$(MAKE) -C src clean ARCH=$(ARCH)

.PHONY: fmt
fmt:
	RUSTFLAGS="$(RUSTFLAGS)" cargo fmt --all $(FMT_CHECK)
ifeq ($(ARCH), x86_64)
	RUSTFLAGS="$(RUSTFLAGS)" cargo $(TOOLCHAIN) clippy -Zbuild-std=core,alloc,compiler_builtins --target x86_64-unknown-none
	RUSTFLAGS="$(RUSTFLAGS)" cargo $(TOOLCHAIN) clippy -Zbuild-std=core,alloc,compiler_builtins --all-features --target x86_64-unknown-none
endif


.PHONY: check
check: ECHO
	$(MAKE) -C src check ARCH=$(ARCH)

test:
# 测试内核库
	RUSTFLAGS="$(RUSTFLAGS)" cargo $(TOOLCHAIN) test --workspace --exclude dragonos_kernel
