KERNEL_FEATURES ?=
comma := ,
kernel_features := $(strip $(subst $(comma), ,$(KERNEL_FEATURES)))
kernel_feature_args := $(if $(kernel_features),--features "$(kernel_features)")
pvm_build := $(filter pvm dragonos_kernel/pvm,$(kernel_features))
