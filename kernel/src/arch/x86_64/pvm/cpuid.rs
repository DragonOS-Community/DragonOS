use core::arch::asm;

use x86::cpuid::CpuIdResult;

pub(in crate::arch::x86_64) fn cpuid(leaf: u32, subleaf: u32) -> CpuIdResult {
    let (eax, ebx, ecx, edx);
    unsafe {
        asm!(
            "push rbx",
            ".byte 0x0f, 0x01, 0x3c, 0x25, 0x50, 0x56, 0x4d, 0xff",
            "cpuid",
            "mov {output:e}, ebx",
            "pop rbx",
            inlateout("eax") leaf => eax,
            inlateout("ecx") subleaf => ecx,
            lateout("edx") edx,
            output = lateout(reg) ebx,
            options(preserves_flags),
        );
    }
    CpuIdResult { eax, ebx, ecx, edx }
}
