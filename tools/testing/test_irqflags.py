"""Check x86 IRQ compiler barriers without executing privileged instructions."""

from pathlib import Path
import subprocess
import unittest


class IrqFlagsTest(unittest.TestCase):
    def test_interrupt_handler_can_observe_each_store(self):
        kernel = Path(__file__).resolve().parents[2] / "kernel"
        # Use a raw pointer because an exclusive reference would let LLVM
        # assume that no interrupt handler can access the same location.
        probe = r"""
#![no_std]
#[path = "src/arch/x86_64/asm/irqflags.rs"]
mod irqflags;

#[no_mangle]
pub unsafe fn probe(shared: *mut u64) {
    *shared = 1;
    let flags = irqflags::local_irq_save();
    *shared = 2;
    irqflags::local_irq_restore(flags);
    *shared = 3;
}
"""
        ir = subprocess.check_output(
            ["rustc", "--edition=2021", "--crate-type=lib", "--target=x86_64-unknown-linux-gnu",
             "-O", "--emit=llvm-ir", "-o", "-", "-"],
            input=probe, text=True, cwd=kernel,
        )
        self.assertRegex(ir, r"(?s)store i64 1,.*cli.*store i64 2,.*popfq.*store i64 3,")


if __name__ == "__main__":
    unittest.main()
