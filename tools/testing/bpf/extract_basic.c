// SPDX-License-Identifier: GPL-2.0-only
// Compile the upstream initializers with their own instruction macros. Only
// static cases without fixups or external file descriptors are supported.
#include <stdio.h>
#include <string.h>
#include "tools/include/linux/filter.h"

static const struct sample {
    const char *description;
    struct bpf_insn insns[BPF_MAXINSNS];
    enum bpf_prog_type prog_type;
    enum { UNDEF, ACCEPT, REJECT } result, result_unpriv;
    int retval;
    const char *errstr, *errstr_unpriv;
} cases[] = {
#include "tools/testing/selftests/bpf/verifier/basic_instr.c"
#include "tools/testing/selftests/bpf/verifier/dead_code.c"
};

int main(int argc, char **argv)
{
    const struct sample *test = NULL;
    if (argc != 2)
        return 1;

    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
        if (strcmp(cases[i].description, argv[1]))
            continue;
        if (test) {
            fprintf(stderr, "Duplicate sample: %s\n", argv[1]);
            return 1;
        }
        test = &cases[i];
    }
    // A zero prog_type defaults to SOCKET_FILTER in test_verifier.c.
    if (!test || test->prog_type || test->result != ACCEPT) {
        fprintf(stderr, "Missing or incompatible sample: %s\n", argv[1]);
        return 1;
    }

    // Follow probe_filter_length() in test_verifier.c.
    size_t count = BPF_MAXINSNS;
    while (count > 1 && !test->insns[count - 1].code && !test->insns[count - 1].imm)
        --count;
    printf("%d\n", test->retval);
    for (size_t i = 0; i < count; ++i) {
        const struct bpf_insn *insn = &test->insns[i];
        printf("      Insn(0x%02x, %u, %u, %d, %d),\n", insn->code,
               insn->dst_reg, insn->src_reg, insn->off, insn->imm);
    }
    return 0;
}
