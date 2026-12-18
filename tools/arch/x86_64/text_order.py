#!/usr/bin/env python3
"""Generate an optional native x86-64 linker script from first-use samples.

Build a normal kernel first. Provide the original sampled kernel, a file of
hexadecimal instruction pointers in observation order (one per line, adjusted
to link addresses), and the normal kernel for the build being optimized.

    python3 tools/arch/x86_64/text_order.py sampled.elf ips kernel.elf > order.lds
    make kernel X86_KERNEL_LDS="$(realpath order.lds)"

Keep the profile and script local. Regenerate after changing the build.
Omit X86_KERNEL_LDS to return to the default layout.
"""

import argparse
import bisect
from collections import defaultdict
from pathlib import Path
import re
import subprocess
import sys


SCRIPT = Path(__file__).resolve().parents[3] / "kernel/src/arch/x86_64/link.lds"


def symbols(elf):
    with elf.open("rb") as src:
        header = src.read(20)
    if header[:6] != b"\x7fELF\x02\x01" or header[16:] != b"\x02\x00\x3e\x00":
        raise ValueError(f"{elf} is not an x86-64 executable")
    lines = subprocess.check_output(["nm", "-nS", "--", elf], text=True)
    result = defaultdict(list)
    native = False
    for line in lines.splitlines():
        fields = line.split()
        if fields[-1:] == ["_default_kernel_load_base"]:
            native = True
        if len(fields) != 4 or fields[2] not in ("t", "T", "w", "W"):
            continue
        address, size, _, name = fields
        if int(size, 16) and re.fullmatch(r"_R[A-Za-z0-9_]+(?:\.llvm\.[0-9]+)?", name):
            result[int(address, 16)].append((name, int(size, 16)))
    if not native or not result:
        raise ValueError(f"{elf} lacks native kernel symbols")
    return result


def sampled_names(table, lines):
    starts = sorted(table)
    found = {}
    for line in lines:
        ip = int(line, 16)
        index = bisect.bisect_right(starts, ip) - 1
        if index < 0:
            continue
        start = starts[index]
        for name, size in table[start]:
            if ip - start < size:
                found[name] = None
    return list(found)


def demangle(names):
    # Rust crate disambiguators can change even between identical source trees.
    output = subprocess.check_output(
        ["c++filt", "-i", "-s", "rust"], input="\n".join(names), text=True
    )
    return output.splitlines()


def match(sample, target):
    # A target build can fold separate functions into one input section.
    # Any alias may name that section, so order the whole group together.
    entries = [(name, addr) for addr, group in target.items() for name, _ in group]
    keys = demangle([name for name, _ in entries])
    by_name = defaultdict(list)
    for (_, addr), key in zip(entries, keys, strict=True):
        by_name[key].append(addr)
    ordered = dict.fromkeys(addr for key in demangle(sample) for addr in by_name[key])
    return list(dict.fromkeys(name for addr in ordered for name, _ in target[addr]))


def render(script, order):
    anchor = "*(.text.*)"
    if not order or script.count(anchor) != 1:
        raise ValueError("expected matching symbols and one text wildcard")
    sections = "".join(
        f"*(.text.{name} .text.unlikely.{name} .text.hot.{name})\n\t\t"
        for name in order
    )
    return script.replace(anchor, sections + anchor)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("sampled", type=Path)
    parser.add_argument("ips", type=Path)
    parser.add_argument("target", type=Path)
    args = parser.parse_args()
    try:
        with args.ips.open() as lines:
            sample = sampled_names(symbols(args.sampled), lines)
        order = match(sample, symbols(args.target))
        script = render(SCRIPT.read_text(), order)
    except (ValueError, OSError, subprocess.CalledProcessError) as err:
        parser.error(str(err))
    print(
        f"{len(sample)} sampled symbols, {len(order)} target selectors", file=sys.stderr
    )
    sys.stdout.write(script)


if __name__ == "__main__":
    main()
