FROM ubuntu:26.04

# QEMU 8.2 TCG does not implement guest ICEBP. Use Ubuntu's QEMU 10 package.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        bridge-utils dnsmasq-base iproute2 iptables ipxe-qemu make procps qemu-system-x86 sudo \
    && rm -rf /var/lib/apt/lists/*

COPY --chmod=0755 run.sh /usr/local/bin/run-dunitest-icebp
ENTRYPOINT ["/usr/local/bin/run-dunitest-icebp"]
