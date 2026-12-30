//! Restartable writes to private pages in the new executable image.

use core::arch::global_asm;

// Keep each faulting instruction at a unique address. A failed access
// follows the ordinary exception table fixup and returns the uncopied count.
global_asm!(
    ".pushsection .text.exec_write,\"ax\",@progbits",
    ".macro image_write name, instruction",
    ".global \\name",
    ".type \\name,@function",
    "\\name:",
    "mov rcx, rdx",
    ".ifc \\instruction,stosb",
    "xor eax, eax",
    ".endif",
    ".global \\name\\()_site",
    "\\name\\()_site:",
    "rep \\instruction",
    "1: mov rax, rcx",
    "ret",
    ".size \\name, . - \\name",
    ".pushsection __ex_table,\"a\"",
    ".balign 8",
    ".quad \\name\\()_site - .",
    ".quad 1b - . + 8",
    ".popsection",
    ".endm",
    "image_write exec_copy_bytes, movsb",
    "image_write exec_fill_bytes, stosb",
    ".purgem image_write",
    ".popsection",
);

unsafe extern "C" {
    pub(super) static exec_copy_bytes_site: u8;
    pub(super) static exec_fill_bytes_site: u8;
    pub(crate) fn exec_copy_bytes(dst: *mut u8, src: *const u8, len: usize) -> usize;
    pub(crate) fn exec_fill_bytes(dst: *mut u8, unused: usize, len: usize) -> usize;
}

pub(super) fn is_image_write(ip: usize) -> bool {
    ip == (&raw const exec_copy_bytes_site) as usize
        || ip == (&raw const exec_fill_bytes_site) as usize
}
