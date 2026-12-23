KERNEL_EBPF ?= 1
KERNEL_FEATURES ?=
comma := ,
kernel_features := $(strip $(subst $(comma), ,$(KERNEL_FEATURES)))
kernel_feature_args := $(if $(kernel_features),--features "$(kernel_features)")
ifeq ($(KERNEL_EBPF),0)
ifneq ($(filter ebpf default dragonos_kernel/ebpf dragonos_kernel/default,$(kernel_features)),)
$(error KERNEL_EBPF=0 conflicts with an explicit ebpf or default feature)
endif
kernel_feature_args := --no-default-features --features "$(strip base $(kernel_features))"
else ifneq ($(KERNEL_EBPF),1)
$(error KERNEL_EBPF must be 0 or 1)
endif
pvm_build := $(filter pvm dragonos_kernel/pvm,$(kernel_features))
