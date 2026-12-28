#!/usr/bin/env python3
"""Check native x86 SMP shutdown after PID 1 exits in a disposable QEMU guest.

Run with python3 tools/testing/check_fatal_stop.py bin/kernel/kernel.elf.
PVM uses a spin loop instead of HLT and is outside this test.
Requires KVM, a static C toolchain, QEMU and mkfs.ext4 on the host.
"""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile
import time


def check(kernel, directory):
    log = directory / 'serial'
    log.write_bytes(b'')
    command = [
        'qemu-system-x86_64', '-M', 'q35,accel=kvm,hpet=off', '-cpu', 'host',
        '-smp', '4', '-m', '1G', '-nodefaults', '-display', 'none', '-no-reboot',
        '-monitor', 'stdio', '-serial', f'file:{log}',
        '-device', 'virtio-serial', '-chardev', 'null,id=c',
        '-device', 'virtconsole,chardev=c', '-device', 'virtio-rng-pci',
        '-kernel', kernel, '-append', 'root=/dev/vda rw console=/dev/hvc0 init=/init',
        '-drive', f'file={directory / "root.img"},format=raw,if=virtio,snapshot=on',
    ]
    with tempfile.TemporaryFile() as monitor, subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=monitor) as vm:
        try:
            deadline = time.monotonic() + 30
            diagnostic = (b'[emergency-stop] Kernel Panic Occurred. '
                          b'Attempted to kill init! exitcode=0x00002a00')
            while diagnostic not in log.read_bytes():
                if vm.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError('missing PID 1 exit diagnostic')
                time.sleep(0.05)
            # Allow pending IPIs and IRQ-disabled TLB waiters to observe the stop.
            time.sleep(0.3)
            vm.stdin.write(b'info registers -a\n')
            vm.stdin.flush()
            time.sleep(1)
            vm.communicate(b'info registers -a\nquit\n', timeout=10)
            monitor.seek(0)
            output = monitor.read()
        finally:
            if vm.poll() is None:
                vm.kill()

    if log.read_bytes().count(diagnostic) != 1:
        raise RuntimeError('expected one PID 1 exit diagnostic')
    cpus = re.findall(rb'RIP=(\w+) RFL=(\w+).*HLT=(\d)', output)
    if len(cpus) != 8 or any(int(flags, 16) & 0x200 or halt != b'1'
                             for _, flags, halt in cpus[-4:]):
        raise RuntimeError(f'expected four halted CPUs with IRQs disabled, got {cpus}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        root = directory / 'root'
        for name in ('bin', 'dev', 'etc', 'proc', 'root', 'sys', 'tmp'):
            (root / name).mkdir(parents=True)
        subprocess.run(['cc', '-static', '-x', 'c', '-', '-o', root / 'init'],
                       input=b'#include <unistd.h>\nint main(void) { _exit(42); }\n',
                       check=True)
        subprocess.run(['mkfs.ext4', '-q', '-F', '-d', root, directory / 'root.img',
                        '64M'], check=True)
        # The exit must overlap a remote shootdown to exercise the polling path.
        for _ in range(8):
            check(args.kernel, directory)
        print('PASS: all four CPUs halted after init exit in eight boots')


if __name__ == '__main__':
    main()
