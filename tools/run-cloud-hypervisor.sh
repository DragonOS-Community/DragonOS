#!/usr/bin/env bash
set -euo pipefail

die() {
    printf 'Cloud Hypervisor: %s\n' "$*" >&2
    exit 1
}

arch=$1
kernel=$2
disk=${CLOUD_HYPERVISOR_DISK_IMAGE:-bin/disk-image-x86_64.img}
cmdline=${CLOUD_HYPERVISOR_CMDLINE:-'console=ttyS0 rw init=/bin/busybox init AUTO_TEST=none'}

[[ "$arch" == x86_64 && $(uname -s) == Linux && $(uname -m) == x86_64 ]] ||
    die 'This target requires ARCH=x86_64 on an x86_64 Linux host.'
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] ||
    die 'Read/write access to /dev/kvm is required.'
[[ -f "$kernel" && -r "$kernel" ]] || die "Kernel not found: $kernel. Build it with make kernel first."
[[ -f "$disk" && -r "$disk" && -w "$disk" ]] ||
    die "Writable disk image not found: $disk. Prepare the rootfs first."
# The disk option is a comma-separated configuration string.
[[ "$disk" != *,* ]] || die 'The disk image path cannot contain a comma.'

version=v55.0
sha256=ce7133bf535ed5a4e2a63ea1f26025445a5b1241f73ddfb81ff2fbcb2e803a59
binary=${CLOUD_HYPERVISOR_BIN:-bin/cloud-hypervisor/$version/cloud-hypervisor-static}

verify_binary() {
    local digest
    digest=$(sha256sum < "$1") || return 1
    [[ ${digest%% *} == "$sha256" ]]
}

if [[ -z ${CLOUD_HYPERVISOR_BIN:-} && ! -e "$binary" ]]; then
    mkdir -p "$(dirname "$binary")"
    download=$(mktemp "${binary}.XXXXXX")
    trap 'unlink "$download"' EXIT
    printf 'Downloading Cloud Hypervisor %s...\n' "$version" >&2
    curl --fail --location --silent --show-error \
        "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/$version/cloud-hypervisor-static" \
        --output "$download"
    verify_binary "$download" || die "Invalid checksum for the downloaded $version binary."
    chmod +x "$download"
    mv -T "$download" "$binary"
    trap - EXIT
fi

[[ -f "$binary" && -x "$binary" ]] || die "Executable not found: $binary"
binary=$(realpath -- "$binary")
verify_binary "$binary" || die "Checksum mismatch: $binary is not the official $version x86_64 binary."

exec "$binary" \
    --cpus boot=2 \
    --memory size=2G \
    --kernel "$kernel" \
    --disk "path=$disk,image_type=raw" \
    --serial tty --console off \
    --cmdline "$cmdline"
