OUTPUT_FORMAT(elf64-x86-64)
OUTPUT_ARCH(i386:x86-64)
ENTRY(pvm_pvh_entry)
EXTERN(pvm_bsp_entry)

PHDRS
{
    boot_rx PT_LOAD FLAGS(5);
    boot_ro PT_LOAD FLAGS(4);
    boot_rw PT_LOAD FLAGS(6);
    image_rx PT_LOAD FLAGS(5);
    image_ro PT_LOAD FLAGS(4);
    image_rw PT_LOAD FLAGS(6);
    unwind PT_GNU_EH_FRAME FLAGS(4);
    pvh PT_NOTE FLAGS(4);
}

SECTIONS
{
    . = pvm_boot_base;
    .pvm.boot.text :
    {
        HIDDEN(pvm_boot_text_start = .);
        KEEP(*(.pvm.boot.text))
        *(.pvm.boot.text.*)
        *(.pvm.early.text .pvm.early.text.*)
        HIDDEN(pvm_boot_text_end = .);
    } :boot_rx

    . = ALIGN(4096);
    .note.pvm.pvh : { KEEP(*(.note.pvm.pvh)) } :boot_ro :pvh
    .pvm.boot.rodata :
    {
        *(.pvm.boot.rodata .pvm.boot.rodata.*)
        *(.pvm.early.rodata .pvm.early.rodata.*)
        . = ALIGN(8);
        HIDDEN(pvm_boot_image_layout = .);
        QUAD(pvm_image_gpa)
        QUAD(pvm_image_ro_gpa)
        QUAD(pvm_image_rw_gpa)
        QUAD(pvm_image_bss_gpa)
        QUAD(pvm_image_end_gpa)
        QUAD(pvm_link_bias)
        QUAD(pvm_rela_start)
        QUAD(pvm_rela_end)
        QUAD(pvm_bsp_entry)
        QUAD(pvm_boot_fixmap_pt - pvm_link_bias)
    } :boot_ro
    .dynsym : { *(.dynsym) } :boot_ro
    .dynstr : { *(.dynstr) } :boot_ro
    .hash : { *(.hash) } :boot_ro
    .gnu.hash : { *(.gnu.hash) } :boot_ro
    .gnu.version : { *(.gnu.version) } :boot_ro
    .gnu.version_d : { *(.gnu.version_d) } :boot_ro
    .gnu.version_r : { *(.gnu.version_r) } :boot_ro
    .rela.dyn : { *(.rela .rela.*) } :boot_ro
    HIDDEN(pvm_rela_start = ADDR(.rela.dyn));
    HIDDEN(pvm_rela_end = ADDR(.rela.dyn) + SIZEOF(.rela.dyn));

    . = ALIGN(4096);
    .pvm.boot.data : { *(.pvm.boot.data .pvm.boot.data.* .pvm.early.data .pvm.early.data.*) } :boot_rw
    .dynamic : { *(.dynamic) } :boot_rw
    .pvm.boot.page_table_pool ALIGN(4096) (NOLOAD) :
    {
        *(.pvm.early.bss.pvm_page_table_pool)
    } :boot_rw
    .pvm.boot.bss (NOLOAD) : { *(.pvm.boot.bss .pvm.boot.bss.* .pvm.early.bss .pvm.early.bss.*) } :boot_rw

    HIDDEN(pvm_image_gpa = ABSOLUTE(ALIGN(., 32768)));
    HIDDEN(pvm_link_bias = 0xffffffff80000000);
    . = pvm_image_gpa + pvm_link_bias;
    .text : AT(ADDR(.text) - pvm_link_bias)
    {
        _text = .;
        HIDDEN(pvm_kallsyms_text_base = .);
        __executable_start = .;
        __text_no_patch_start = .;
        *(.text.no_patch .text.no_patch.* .ltext.no_patch .ltext.no_patch.*)
        __text_no_patch_end = .;
        *(.text .text.* .ltext .ltext.*)
        _etext = .;
        __etext = .;
    } :image_rx

    .rodata ALIGN(4096) : AT(ADDR(.rodata) - pvm_link_bias)
    {
        _rodata = .;
        PROVIDE(kallsyms_address = .);
        PROVIDE(kallsyms_num = .);
        PROVIDE(kallsyms_names_index = .);
        PROVIDE(kallsyms_names = .);
        KEEP(*(.rodata.pvm.kallsyms))
        . = ALIGN(8);
        HIDDEN(pvm_boot_extent_base = .);
        QUAD(pvm_boot_base)
        *(.rodata .rodata.* .lrodata .lrodata.*)
        *(.fixup .gcc_except_table .gcc_except_table.*)
        . = ALIGN(8);
        __start___ex_table = .;
        KEEP(*(__ex_table))
        __stop___ex_table = .;
        _erodata = .;
    } :image_ro
    .eh_frame_hdr : AT(ADDR(.eh_frame_hdr) - pvm_link_bias)
    {
        __eh_frame_hdr_start = .;
        PROVIDE(__GNU_EH_FRAME_HDR = .);
        *(.eh_frame_hdr)
        __eh_frame_hdr_end = .;
    } :image_ro :unwind
    .eh_frame : AT(ADDR(.eh_frame) - pvm_link_bias)
    {
        __eh_frame_start = .;
        *(.eh_frame)
        __eh_frame_end = .;
    } :image_ro
    .sframe : AT(ADDR(.sframe) - pvm_link_bias) { *(.sframe) } :image_ro

    .data ALIGN(4096) : AT(ADDR(.data) - pvm_link_bias)
    {
        _data = .;
        *(.data .data.* .ldata .ldata.*)
    } :image_rw
    .got : AT(ADDR(.got) - pvm_link_bias) { *(.got) } :image_rw
    .got.plt : AT(ADDR(.got.plt) - pvm_link_bias) { *(.got.plt) *(.igot.plt) } :image_rw
    _edata = .;
    .static_keys : AT(ADDR(.static_keys) - pvm_link_bias)
    {
        __start___static_keys = .;
        *(__static_keys)
        __stop___static_keys = .;
    } :image_rw
    .tracepoint : AT(ADDR(.tracepoint) - pvm_link_bias)
    {
        _tracepoint = .;
        *(.tracepoint .tracepoint.*)
        _etracepoint = .;
    } :image_rw
    .syscall_table : AT(ADDR(.syscall_table) - pvm_link_bias)
    {
        _syscall_table = .;
        *(.syscall_table .syscall_table.*)
        _esyscall_table = .;
    } :image_rw
    .bss ALIGN(4096) (NOLOAD) : AT(ADDR(.bss) - pvm_link_bias)
    {
        _bss = .;
        *(.bss .bss.* .lbss .lbss.* COMMON)
        . = ALIGN(4096);
        HIDDEN(pvm_boot_fixmap_pt = .);
        . += 4096;
        _ebss = .;
    } :image_rw
    _end = .;

    HIDDEN(pvm_image_rx_end_gpa = ALIGN(LOADADDR(.text) + SIZEOF(.text), 4096));
    HIDDEN(pvm_image_ro_gpa = LOADADDR(.rodata));
    HIDDEN(pvm_image_rw_gpa = LOADADDR(.data));
    HIDDEN(pvm_image_bss_gpa = LOADADDR(.bss));
    HIDDEN(pvm_image_end_gpa = _end - pvm_link_bias);
    HIDDEN(pvm_bootstrap_pt_pages = 4 + ((pvm_image_end_gpa - 1) >> 30) - (pvm_image_gpa >> 30)
                                      + ((pvm_image_end_gpa - 1) >> 21) - (pvm_image_gpa >> 21));

    .pvm.unsupported : { *(.interp .plt .plt.* .iplt .dynbss .relr.dyn) } :NONE

    ASSERT(pvm_pvh_entry == pvm_boot_base, "PHYS32 entry must start at its fixed load address")
    ASSERT(SIZEOF(.note.pvm.pvh) == 20, "expected exactly one Xen PHYS32 note")
    ASSERT(pvm_boot_main >= pvm_boot_text_start && pvm_boot_main < pvm_boot_text_end,
           "pvm_boot_main must run in the identity-mapped bootstrap")
    ASSERT(pvm_boot_reject >= pvm_boot_text_start && pvm_boot_reject < pvm_boot_text_end,
           "pvm_boot_reject must run in the identity-mapped bootstrap")
    ASSERT(pvm_bsp_entry >= _text && pvm_bsp_entry < _etext,
           "pvm_bsp_entry must run in the relocated kernel image")
    ASSERT(pvm_image_end_gpa < 0x80000000, "PVM image exceeds the link window")
    ASSERT(pvm_bootstrap_pt_pages * 4096 <= SIZEOF(.pvm.boot.page_table_pool),
           "PVM image and boot fixmap exceed the bootstrap page-table pool")
    ASSERT(pvm_image_rx_end_gpa == pvm_image_ro_gpa, "gap between PVM RX and RO pages")
    ASSERT(pvm_image_gpa < pvm_image_ro_gpa && pvm_image_ro_gpa < pvm_image_rw_gpa &&
           pvm_image_rw_gpa <= pvm_image_bss_gpa && pvm_image_bss_gpa <= pvm_image_end_gpa,
           "invalid PVM image segment boundaries")
    ASSERT(pvm_rela_start % 8 == 0, "unaligned ELF64 RELA table")
    ASSERT(__stop___ex_table > __start___ex_table, "missing PVM exception table entries")
    ASSERT((__stop___ex_table - __start___ex_table) % 16 == 0, "invalid PVM exception table size")
    ASSERT((pvm_rela_end - pvm_rela_start) % 24 == 0, "invalid ELF64 RELA table size")
    ASSERT(SIZEOF(.pvm.unsupported) == 0, "unsupported dynamic-linker sections in PVM image")

    /DISCARD/ : { *(.comment .note.GNU-stack .note.gnu.property .pvm.early.eh_frame*) }
}
