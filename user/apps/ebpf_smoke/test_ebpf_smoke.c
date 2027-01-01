// SPDX-License-Identifier: GPL-2.0
// eBPF capability smoke test for DragonOS.
//
// Exercises the eBPF surface that agentrace (eBPF-based agent observability)
// depends on, using only raw syscalls (no libbpf/aya), so failures map
// 1:1 onto kernel capabilities:
//
//   T1  map ops            : HASH / ARRAY / PERCPU_ARRAY / LRU_HASH
//   T2  prog load          : minimal prog + map-fd relocation + helper call
//   T3  tracepoint         : attach syscalls/sys_enter_openat, count hits
//   T4  uprobe             : attach to own binary's target fn, capture rdi arg
//   T5  perf event output  : PERF_EVENT_ARRAY + mmap ring sample read-back
//
// Build: x86_64-linux-musl-gcc -static -no-pie -O2

#define _GNU_SOURCE
#include <elf.h>
#include <sys/auxv.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <setjmp.h>
#include <sched.h>
#include <sys/epoll.h>
#include <sys/wait.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

/* ---------------- uapi (subset of linux/bpf.h + perf_event.h) ------------- */

#define BPF_MAP_CREATE 0
#define BPF_MAP_LOOKUP_ELEM 1
#define BPF_MAP_UPDATE_ELEM 2
#define BPF_MAP_DELETE_ELEM 3
#define BPF_MAP_GET_NEXT_KEY 4

#define BPF_PROG_LOAD 5

#define BPF_MAP_TYPE_HASH 1
#define BPF_MAP_TYPE_ARRAY 2
#define BPF_MAP_TYPE_PERCPU_ARRAY 6
#define BPF_MAP_TYPE_PERF_EVENT_ARRAY 4
#define BPF_MAP_TYPE_LRU_HASH 9

#define BPF_PROG_TYPE_KPROBE 2
#define BPF_PROG_TYPE_TRACEPOINT 5

#define BPF_ANY 0
#define BPF_NOEXIST 1

union bpf_attr_map {
    struct {
        uint32_t map_type;
        uint32_t key_size;
        uint32_t value_size;
        uint32_t max_entries;
        uint32_t map_flags;
        uint32_t inner_map_fd;
        uint32_t numa_node;
        char padding[112 - 28];
    } map;
    struct {
        uint32_t map_fd;
        uint64_t key;
        uint64_t value;
        uint64_t flags;
        char padding[112 - 28];
    } elem;
    struct {
        uint32_t prog_type;
        uint32_t insn_cnt;
        uint64_t insns;
        uint64_t license;
        uint32_t log_level;
        uint32_t log_size;
        uint64_t log_buf;
        uint32_t kern_version;
        uint32_t prog_flags;
        char padding[112 - 48];
    } prog;
};

static char g_log_buf[1 << 16];

static int bpf_syscall(int cmd, union bpf_attr_map *attr)
{
    return (int)syscall(__NR_bpf, cmd, attr, sizeof(*attr));
}

/* ---------------- eBPF instruction encoding ---------------- */

struct bpf_insn {
    uint8_t code;
    uint8_t dst_reg : 4;
    uint8_t src_reg : 4;
    int16_t off;
    int32_t imm;
};

#define BPF_ALU64_K(OP) (0x07 | (OP)) /* add imm */
#define BPF_MOV64_X 0xbf
#define BPF_MOV64_K 0xb7
#define BPF_ALU64_ADD_K 0x07
#define BPF_LDX_DW 0x79
#define BPF_STX_DW 0x7b
#define BPF_ST_DW 0x7a
#define BPF_JMP_K 0x05
#define BPF_JEQ_K 0x15
#define BPF_JEQ_X 0x1d
#define BPF_JNE_K 0x55
#define BPF_CALL 0x85
#define BPF_EXIT 0x95
#define BPF_LD_IMM64_DW 0x18

#define REG_OFF(name) (__builtin_offsetof(struct regs_layout, name))

/* x86_64 pt_regs order used by DragonOS KProbeContext (== Linux user_pt_regs) */
struct regs_layout {
    uint64_t r15, r14, r13, r12, rbp, rbx;
    uint64_t r11, r10, r9, r8;
    uint64_t rax, rcx, rdx, rsi, rdi;
    uint64_t orig_rax, rip, cs, eflags, rsp, ss;
};

#define PT_REGS_PARM1_OFF REG_OFF(rdi) /* 112 */
#define PT_REGS_RC_OFF REG_OFF(rax)    /* 80 */

/* emit `rD = imm64` as two slots */
#define LD_IMM64(D, IMM)                                                        \
    { .code = BPF_LD_IMM64_DW, .dst_reg = D, .src_reg = 0, .off = 0,            \
      .imm = (int32_t)((uint64_t)(IMM) & 0xffffffff) },                         \
    { .code = 0, .dst_reg = 0, .src_reg = 0, .off = 0,                          \
      .imm = (int32_t)(((uint64_t)(IMM)) >> 32) }

/* Tracepoint programs can run for other tasks on the same CPU. Filter
 * before touching shared state, leaving the matching pid_tgid in R0. */
static uint64_t current_pid_tgid(void)
{
    return ((uint64_t)getpid() << 32) | (uint32_t)syscall(__NR_gettid);
}

#define REQUIRE_CURRENT_THREAD(id)                                              \
    { .code = BPF_CALL, .imm = 14 },                                            \
    LD_IMM64(1, id),                                                            \
    { .code = BPF_JEQ_X, .dst_reg = 0, .src_reg = 1, .off = 2 },                 \
    { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },                             \
    { .code = BPF_EXIT }

/* emit `r1 = map_fd` pseudo load (src_reg = BPF_PSEUDO_MAP_FD = 1) */
#define LD_MAP_FD(D, FD)                                                        \
    { .code = BPF_LD_IMM64_DW, .dst_reg = D, .src_reg = 1, .off = 0,            \
      .imm = (FD) },                                                            \
    { .code = 0, .dst_reg = 0, .src_reg = 0, .off = 0, .imm = 0 }

/* ---------------- helpers ---------------- */

static int g_failures;
static int g_passes;

static void report(int ok, const char *name, const char *detail)
{
    /* printk sideband via syslog(2) SYSLOG_ACTION_WRITE: the console log
     * channel stays reliable even when the tty eats userspace output. */
    {
        char line[160];
        int n = snprintf(line, sizeof(line), "[SMOKE] %s %s%s%s",
                         ok ? "PASS" : "FAIL", name, detail ? ": " : "",
                         detail ? detail : "");
        if (n > 0) {
            long rc = syscall(103 /* SYS_syslog */, 5 /* ACTION_WRITE */, line,
                              (size_t)n);
            (void)rc;
        }
    }
    /* The file sideband is block-buffered; flush so a kernel panic cannot
     * eat the last reported step. */
    fflush(stdout);
    if (ok) {
        g_passes++;
        printf("  [PASS] %s%s%s\n", name, detail ? ": " : "", detail ? detail : "");
    } else {
        g_failures++;
        printf("  [FAIL] %s%s%s (errno=%d %s)\n", name, detail ? ": " : "",
               detail ? detail : "", errno, strerror(errno));
    }
}

static int map_create(uint32_t type, uint32_t key_size, uint32_t value_size,
                      uint32_t max_entries)
{
    union bpf_attr_map attr = {0};
    attr.map.map_type = type;
    attr.map.key_size = key_size;
    attr.map.value_size = value_size;
    attr.map.max_entries = max_entries;
    return bpf_syscall(BPF_MAP_CREATE, &attr);
}

static int map_update(int fd, const void *key, const void *value, uint64_t flags)
{
    union bpf_attr_map attr = {0};
    attr.elem.map_fd = fd;
    attr.elem.key = (uint64_t)(uintptr_t)key;
    attr.elem.value = (uint64_t)(uintptr_t)value;
    attr.elem.flags = flags;
    return bpf_syscall(BPF_MAP_UPDATE_ELEM, &attr);
}

static int map_lookup(int fd, const void *key, void *value)
{
    union bpf_attr_map attr = {0};
    attr.elem.map_fd = fd;
    attr.elem.key = (uint64_t)(uintptr_t)key;
    attr.elem.value = (uint64_t)(uintptr_t)value;
    return bpf_syscall(BPF_MAP_LOOKUP_ELEM, &attr);
}

static int map_delete(int fd, const void *key)
{
    union bpf_attr_map attr = {0};
    attr.elem.map_fd = fd;
    attr.elem.key = (uint64_t)(uintptr_t)key;
    return bpf_syscall(BPF_MAP_DELETE_ELEM, &attr);
}

static int prog_load(uint32_t type, const struct bpf_insn *insns, size_t cnt)
{
    char license[] = "GPL";
    union bpf_attr_map attr = {0};
    attr.prog.prog_type = type;
    attr.prog.insn_cnt = cnt;
    attr.prog.insns = (uint64_t)(uintptr_t)insns;
    attr.prog.license = (uint64_t)(uintptr_t)license;
    attr.prog.log_level = 1;
    attr.prog.log_size = sizeof(g_log_buf);
    attr.prog.log_buf = (uint64_t)(uintptr_t)g_log_buf;
    return bpf_syscall(BPF_PROG_LOAD, &attr);
}

/* ---------------- perf_event uapi subset ---------------- */

struct perf_event_attr_x {
    uint32_t type_;
    uint32_t size;
    uint64_t config;
    union {
        uint64_t sample_period;
        uint64_t sample_freq;
    };
    uint64_t sample_type;
    uint64_t read_format;
    uint64_t bits1; /* flag bits incl. disabled at bit 0, contiguous */
    uint32_t wakeup_events; /* union wakeup_watermark */
    uint32_t bp_type;
    union {
        uint64_t bp_addr;
        uint64_t kprobe_func;
        uint64_t uprobe_path;
        uint64_t config1; /* uprobe path / kprobe symbol ptr */
    };
    union {
        uint64_t bp_len;
        uint64_t kprobe_addr;
        uint64_t probe_offset;
        uint64_t config2; /* probe offset */
    };
    uint64_t branch_sample_type;
    uint64_t sample_regs_user;
    uint32_t sample_stack_user;
    int32_t clockid;
    uint64_t sample_regs_intr;
    uint32_t aux_watermark;
    uint16_t sample_max_stack;
    uint16_t reserved2;
    uint32_t aux_sample_size;
    uint32_t reserved3;
    uint64_t sig_data;
};

#define PERF_IOC_ENABLE _IO('$', 0)
#define PERF_IOC_DISABLE _IO('$', 1)
#define PERF_IOC_SET_BPF _IOW('$', 8, uint32_t)

static int perf_event_open_x(struct perf_event_attr_x *attr, pid_t pid, int cpu,
                             int group_fd, unsigned long flags)
{
    return (int)syscall(__NR_perf_event_open, attr, pid, cpu, group_fd, flags);
}

static int read_file_u64(const char *path, uint64_t *out)
{
    char buf[64];
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0)
        return -1;
    buf[n] = '\0';
    *out = strtoull(buf, NULL, 0);
    return 0;
}

/* ---------------- T1: maps ---------------- */

static void test_maps(void)
{
    printf("T1: map operations\n");

    /* HASH: update / lookup / delete */
    {
        int fd = map_create(BPF_MAP_TYPE_HASH, 4, 8, 16);
        if (fd < 0) {
            report(0, "BPF_MAP_TYPE_HASH create", NULL);
        } else {
            report(1, "BPF_MAP_TYPE_HASH create", NULL);
            uint32_t key = 42;
            uint64_t val = 0x1122334455667788ULL, got = 0;
            report(map_update(fd, &key, &val, BPF_ANY) == 0, "hash update", NULL);
            report(map_lookup(fd, &key, &got) == 0 && got == val, "hash lookup",
                   NULL);
            report(map_delete(fd, &key) == 0, "hash delete", NULL);
            report(map_lookup(fd, &key, &got) != 0, "hash lookup after delete",
                   NULL);
            close(fd);
        }
    }

    /* ARRAY */
    {
        int fd = map_create(BPF_MAP_TYPE_ARRAY, 4, 8, 4);
        report(fd >= 0, "BPF_MAP_TYPE_ARRAY create", NULL);
        if (fd >= 0) {
            uint32_t key = 3;
            uint64_t val = 7, got = 0;
            report(map_update(fd, &key, &val, BPF_ANY) == 0 &&
                       map_lookup(fd, &key, &got) == 0 && got == 7,
                   "array update+lookup", NULL);
            close(fd);
        }
    }

    /* PERCPU_ARRAY (agentrace scratch map) */
    {
        int fd = map_create(BPF_MAP_TYPE_PERCPU_ARRAY, 4, 64, 1);
        report(fd >= 0, "BPF_MAP_TYPE_PERCPU_ARRAY create", NULL);
        if (fd >= 0)
            close(fd);
    }

    /* LRU_HASH (tcpsniff conn cache) */
    {
        int fd = map_create(BPF_MAP_TYPE_LRU_HASH, 8, 1, 64);
        report(fd >= 0, "BPF_MAP_TYPE_LRU_HASH create", NULL);
        if (fd >= 0) {
            uint64_t key = 0xdeadbeef;
            uint8_t val = 1;
            report(map_update(fd, &key, &val, BPF_ANY) == 0, "lru update", NULL);
            close(fd);
        }
    }
}

/* ---------------- T2: prog load ---------------- */

static int load_minimal_kprobe(void)
{
    const struct bpf_insn minimal[] = {
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };
    return prog_load(BPF_PROG_TYPE_KPROBE, minimal,
                     sizeof(minimal) / sizeof(minimal[0]));
}

static void test_prog_load(void)
{
    printf("T2: BPF_PROG_LOAD\n");

    int fd = load_minimal_kprobe();
    report(fd >= 0, "minimal prog load", NULL);
    if (fd >= 0)
        close(fd);

    /* map fd relocation + helper: ktime_get_ns() stored to array[0] */
    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, 8, 1);
    if (mfd < 0) {
        report(0, "helper prog (no array map)", NULL);
        return;
    }
    struct bpf_insn with_helper[] = {
        /* r7 = bpf_ktime_get_ns() */
        { .code = BPF_CALL, .imm = 5 },
        { .code = BPF_MOV64_X, .dst_reg = 7, .src_reg = 0 },
        /* key = 0 on stack */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0 },
        /* r1 = map; r2 = &key; call lookup */
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 }, /* map_lookup_elem */
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 2 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };
    size_t cnt = sizeof(with_helper) / sizeof(with_helper[0]);
    fd = prog_load(BPF_PROG_TYPE_KPROBE, with_helper, cnt);
    report(fd >= 0, "prog with map-fd relocation + ktime helper", NULL);
    if (fd >= 0)
        close(fd);

    /* bogus map fd must fail relocation */
    struct bpf_insn badfd[] = {
        LD_MAP_FD(1, 12345),
        { .code = BPF_EXIT },
    };
    fd = prog_load(BPF_PROG_TYPE_KPROBE, badfd,
                   sizeof(badfd) / sizeof(badfd[0]));
    report(fd < 0, "bogus map fd rejected", NULL);
    close(mfd);
}

/* ---------------- T3: tracepoint ---------------- */

/* Some libcs use SYS_open for open(), which never triggers sys_enter_openat. */
static void trigger_openat(void)
{
    int fd = openat(AT_FDCWD, "/bin/busybox", O_RDONLY);
    if (fd >= 0)
        close(fd);
}

static void test_tracepoint(void)
{
    printf("T3: tracepoint attach (syscalls/sys_enter_openat)\n");

    uint64_t tp_id;
    if (read_file_u64(
            "/sys/kernel/debug/tracing/events/syscalls/sys_enter_openat/id",
            &tp_id) != 0) {
        report(0, "read tracepoint id", NULL);
        return;
    }

    struct {
        uint64_t hits;
        uint64_t filename;
        uint64_t mode;
    } sample = {0};
    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, sizeof(sample), 1);
    if (mfd < 0) {
        report(0, "tp counter map", NULL);
        return;
    }

    /* Capture the filename and last argument of Linux's sys_enter_openat. */
    const uint64_t task = current_pid_tgid();
    struct bpf_insn prog[] = {
        { .code = BPF_LDX_DW, .dst_reg = 6, .src_reg = 1, .off = 24 },
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 1, .off = 40 },
        REQUIRE_CURRENT_THREAD(task),
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 6 },
        { .code = BPF_LDX_DW, .dst_reg = 1, .src_reg = 0, .off = 0 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 1, .imm = 1 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 1 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 6, .off = 8 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 16 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "tp prog load", NULL);
        close(mfd);
        return;
    }

    struct perf_event_attr_x attr = {0};
    attr.type_ = 2 /* PERF_TYPE_TRACEPOINT */;
    attr.size = sizeof(attr);
    attr.config = tp_id;
    attr.bits1 = 1; /* disabled */
    int evfd = perf_event_open_x(&attr, 0, -1, -1, 0);
    if (evfd < 0) {
        report(0, "perf_event_open(tracepoint)", NULL);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "perf_event_open(tracepoint)", NULL);

    /* A rejected attachment must leave the event available for the correct type. */
    int wrong = load_minimal_kprobe();
    report(wrong >= 0 && ioctl(evfd, PERF_IOC_SET_BPF, wrong) < 0 && errno == EINVAL,
           "tracepoint rejects KPROBE program", NULL);
    if (wrong >= 0)
        close(wrong);

    /* The event-specific record size becomes known at attachment. */
    struct bpf_insn wide[] = {
        { .code = BPF_LDX_DW, .dst_reg = 0, .src_reg = 1, .off = 128 },
        { .code = BPF_EXIT },
    };
    int wide_fd = prog_load(BPF_PROG_TYPE_TRACEPOINT, wide,
                            sizeof(wide) / sizeof(wide[0]));
    report(wide_fd >= 0 && ioctl(evfd, PERF_IOC_SET_BPF, wide_fd) < 0 && errno == EACCES,
           "tracepoint checks the fixed record size at attachment", NULL);
    if (wide_fd >= 0)
        close(wide_fd);

    if (ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0) {
        report(0, "PERF_EVENT_IOC_SET_BPF", NULL);
        close(evfd);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "PERF_EVENT_IOC_SET_BPF", NULL);
    ioctl(evfd, PERF_IOC_ENABLE, 0);

    /* Pass mode explicitly even though a read-only open ignores it. */
    const char path[] = "/bin/busybox";
    int fd = syscall(__NR_openat, AT_FDCWD, path, O_RDONLY, 0600L);
    ioctl(evfd, PERF_IOC_DISABLE, 0);
    if (fd >= 0)
        close(fd);

    uint32_t key = 0;
    report(map_lookup(mfd, &key, &sample) == 0 && sample.hits > 0,
           "tracepoint counter incremented", NULL);
    report(sample.filename == (uintptr_t)path && sample.mode == 0600,
           "sys_enter_openat filename and mode", NULL);
    close(evfd);
    close(pfd);
    close(mfd);
}

/* ---------------- T4: uprobe ---------------- */

__attribute__((noinline, used)) static int uprobe_target(int x)
{
    /* keep the call frame real so the probe sees rdi = x */
    volatile int y = x + 1;
    return y * 2;
}

/* Translate a runtime function address to its file offset using the program
 * headers mapped in memory (auxv AT_PHDR). The binary is static non-PIE, so
 * the runtime address equals the link-time vaddr. Avoids reading
 * /proc/self/exe (procfs pread is not reliable on DragonOS). */
static int func_addr_to_file_off(uintptr_t func_addr, uint64_t *file_off)
{
    uintptr_t phdr_addr = getauxval(AT_PHDR);
    if (phdr_addr == 0)
        return -1;
    Elf64_Phdr *ph = (Elf64_Phdr *)phdr_addr;
    /* phnum unknown from auxv alone; PT_LOAD entries come first in practice,
     * stop at the first non-PT_LOAD after having seen one. */
    int seen_load = 0;
    for (int i = 0; i < 64; i++) {
        uint32_t p_type = ph[i].p_type;
        if (p_type == 1 /* PT_LOAD */) {
            seen_load = 1;
            if (func_addr >= ph[i].p_vaddr &&
                func_addr < ph[i].p_vaddr + ph[i].p_filesz) {
                *file_off = (uint64_t)(func_addr - ph[i].p_vaddr +
                                       ph[i].p_offset);
                return 0;
            }
        } else if (seen_load) {
            break;
        }
    }
    return -1;
}

static void test_uprobe(void)
{
    printf("T4: uprobe attach (self binary, uprobe_target)\n");

    uint64_t uprobe_type;
    if (read_file_u64("/sys/bus/event_source/devices/uprobe/type",
                      &uprobe_type) != 0) {
        report(0, "read uprobe PMU type", NULL);
        return;
    }

    uint64_t file_off;
    if (func_addr_to_file_off((uintptr_t)&uprobe_target, &file_off) != 0) {
        report(0, "resolve uprobe_target file offset", NULL);
        return;
    }
    printf("    uprobe_target at file offset %#lx\n", (unsigned long)file_off);

    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, 16, 1);
    if (mfd < 0) {
        report(0, "uprobe arg map", NULL);
        return;
    }

    /* Compare the first argument read directly and through bpf_probe_read. */
    struct bpf_insn prog[] = {
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 1 }, /* r6 = ctx */
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 6,
          .off = PT_REGS_PARM1_OFF }, /* r7 = rdi */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 7 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 0 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 0 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 1, .imm = 8 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 6 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 3, .imm = PT_REGS_PARM1_OFF },
        { .code = BPF_CALL, .imm = 4 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_KPROBE, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "uprobe prog load", NULL);
        close(mfd);
        return;
    }

    struct perf_event_attr_x attr = {0};
    attr.type_ = (uint32_t)uprobe_type;
    attr.size = sizeof(attr);
    attr.config = 0;
    attr.config1 = (uint64_t)(uintptr_t)"/proc/self/exe";
    attr.config2 = file_off;
    attr.bits1 = 1; /* disabled */

    int evfd = perf_event_open_x(&attr, 0 /* current process */, -1, -1, 0);
    if (evfd < 0) {
        report(0, "perf_event_open(uprobe)", NULL);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "perf_event_open(uprobe)", NULL);

    if (ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0) {
        report(0, "uprobe PERF_EVENT_IOC_SET_BPF", NULL);
        close(evfd);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "uprobe PERF_EVENT_IOC_SET_BPF", NULL);
    ioctl(evfd, PERF_IOC_ENABLE, 0);

    int ret = uprobe_target(1234);
    (void)ret;

    uint32_t key = 0;
    uint64_t args[2] = {0};
    int found = map_lookup(mfd, &key, args) == 0;
    report(found && args[0] == 1234, "uprobe captured rdi arg", NULL);
    report(found && args[1] == 1234, "bpf_probe_read copied rdi", NULL);

    ioctl(evfd, PERF_IOC_DISABLE, 0);
    close(evfd);
    close(pfd);
    close(mfd);
}

/* ---------------- T5: perf event output ---------------- */

#ifndef PERF_TYPE_SOFTWARE
#define PERF_TYPE_SOFTWARE 1
#endif
#ifndef PERF_COUNT_SW_BPF_OUTPUT
#define PERF_COUNT_SW_BPF_OUTPUT 10
#endif
#ifndef PERF_SAMPLE_RAW
#define PERF_SAMPLE_RAW (1 << 10)
#endif
#ifndef PERF_RECORD_SAMPLE
#define PERF_RECORD_SAMPLE 9
#endif

static void test_perf_event_output(void)
{
    printf("T5: bpf_perf_event_output channel\n");

    /* possible cpu count: probe by creating the perf array map */
    int mfd = -1;
    int ncpu = 0;
    for (int cand = 1; cand <= 8; cand++) {
        mfd = map_create(BPF_MAP_TYPE_PERF_EVENT_ARRAY, 4, 4, cand);
        if (mfd >= 0) {
            ncpu = cand;
            break;
        }
    }
    if (mfd < 0) {
        report(0, "BPF_MAP_TYPE_PERF_EVENT_ARRAY create", NULL);
        return;
    }
    report(1, "BPF_MAP_TYPE_PERF_EVENT_ARRAY create", NULL);
    printf("    possible cpus = %d\n", ncpu);

    struct perf_event_attr_x attr = {0};
    attr.type_ = PERF_TYPE_SOFTWARE;
    attr.size = sizeof(attr);
    attr.config = PERF_COUNT_SW_BPF_OUTPUT;
    attr.sample_type = PERF_SAMPLE_RAW;
    attr.bits1 = 0;
    int evfd = perf_event_open_x(&attr, -1, 0, -1, 0);
    if (evfd < 0) {
        report(0, "perf_event_open(SW BPF_OUTPUT)", NULL);
        close(mfd);
        return;
    }
    report(1, "perf_event_open(SW BPF_OUTPUT)", NULL);

    uint32_t cpu0 = 0, val = (uint32_t)evfd;
    if (map_update(mfd, &cpu0, &val, BPF_ANY) != 0) {
        report(0, "perf array map_update(cpu0, evfd)", NULL);
        close(evfd);
        close(mfd);
        return;
    }
    report(1, "perf array map_update(cpu0, evfd)", NULL);

    /* mmap ring: 1 metadata page + 1 data page */
    void *ring = mmap(NULL, 2 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED, evfd, 0);
    if (ring == MAP_FAILED) {
        report(0, "mmap perf ring", NULL);
        close(evfd);
        close(mfd);
        return;
    }

    char path[64];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", mfd);
    int reopened = open(path, O_RDONLY);
    report(reopened < 0 && errno == ENXIO, "perf array rejects a pathname reopen", NULL);
    if (reopened >= 0)
        close(reopened);

    int map_path = open(path, O_PATH);
    report(map_path >= 0 && map_update(map_path, &cpu0, &val, BPF_ANY) < 0 && errno == EBADF,
           "path-only descriptor cannot update a map", NULL);
    if (map_path >= 0)
        close(map_path);
    snprintf(path, sizeof(path), "/proc/self/fd/%d", evfd);
    int event_path = open(path, O_PATH);
    report(event_path >= 0 && map_update(mfd, &cpu0, &event_path, BPF_ANY) < 0 && errno == EBADF,
           "path-only descriptor cannot supply a perf event", NULL);
    if (event_path >= 0)
        close(event_path);

    /* Reuse the fd and try a failed replacement. The original ring must
     * still receive the sample below.
     */
    report(dup2(mfd, evfd) == evfd && map_update(mfd, &cpu0, &val, BPF_ANY) < 0 &&
               errno == EBADF,
           "perf array rejects a reused non-perf fd", NULL);

    /* prog: bpf_perf_event_output(ctx, map, flags=0 -> cpu index 0, &magic32, 4):
     *   *(u32*)(r10-4) = 0xfeedface; r1 = ctx, r2 = map, r3 = 0,
     *   r4 = r10-4, r5 = 4, call helper 25, r0 = 0; exit.
     * Fixed index 0 instead of BPF_F_CURRENT_CPU: 2 possible cpus, and the
     * perf event is opened on cpu 0 only.
     */
    struct bpf_insn p[] = {
        { .code = 0x62 /* BPF_ST | BPF_MEM | BPF_W */, .dst_reg = 10,
          .off = -4, .imm = (int32_t)0xfeedface },
        LD_MAP_FD(2, mfd),
        { .code = BPF_MOV64_K, .dst_reg = 3, .imm = 0 },
        { .code = BPF_MOV64_X, .dst_reg = 4, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 4, .imm = -4 },
        { .code = BPF_MOV64_K, .dst_reg = 5, .imm = 4 },
        { .code = BPF_CALL, .imm = 25 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, p,
                        sizeof(p) / sizeof(p[0]));
    if (pfd < 0) {
        report(0, "perf-output prog load", NULL);
        munmap(ring, 2 * 4096);
        close(evfd);
        close(mfd);
        return;
    }

    /* attach to the openat tracepoint so we have a trigger context */
    uint64_t tp_id;
    struct perf_event_attr_x tattr = {0};
    int tevfd = -1;
    if (read_file_u64(
            "/sys/kernel/debug/tracing/events/syscalls/sys_enter_openat/id",
            &tp_id) == 0) {
        tattr.type_ = 2;
        tattr.size = sizeof(tattr);
        tattr.config = tp_id;
        tattr.bits1 = 1;
        tevfd = perf_event_open_x(&tattr, -1, 0, -1, 0);
        if (tevfd >= 0) {
            ioctl(tevfd, PERF_IOC_SET_BPF, pfd);
            ioctl(tevfd, PERF_IOC_ENABLE, 0);
        }
    }

    /* The trigger event is attached to CPU 0. Restore the test runner's
     * affinity before moving on to other smoke sections. */
    cpu_set_t saved, cpu;
    CPU_ZERO(&cpu);
    CPU_SET(0, &cpu);
    int pinned = sched_getaffinity(0, sizeof(saved), &saved) == 0 &&
                 sched_setaffinity(0, sizeof(cpu), &cpu) == 0;
    report(pinned, "run perf trigger on its attached CPU", NULL);
    trigger_openat();

    /* Acquire the producer's publication before inspecting the first sample. */
    uint8_t *meta = ring;
    uint64_t head = __atomic_load_n((uint64_t *)(meta + 1024), __ATOMIC_ACQUIRE);
    uint64_t *tail = (uint64_t *)(meta + 1032);
    uint64_t start = __atomic_load_n(tail, __ATOMIC_RELAXED);
    int ok = start == 0 && head >= 16 && head <= 4096;
    if (ok) {
        uint8_t *base = meta + 4096;
        uint32_t type_, ssize, magic;
        uint16_t rsize;
        memcpy(&type_, base, sizeof(type_));
        memcpy(&rsize, base + 6, sizeof(rsize));
        memcpy(&ssize, base + 8, sizeof(ssize));
        memcpy(&magic, base + 12, sizeof(magic));
        printf("    ring: type=%u rsize=%u ssize=%u magic=%#x\n", type_, rsize,
               ssize, magic);
        ok = type_ == PERF_RECORD_SAMPLE && rsize == 16 && ssize == 4 &&
             magic == 0xfeedface;
        if (ok)
            __atomic_store_n(tail, rsize, __ATOMIC_RELEASE);
    }
    report(ok, "perf output sample received", NULL);
    if (ok && pinned) {
        /* One page holds 256 of the 16-byte records. Fill it and drop one
         * more sample, then release the page and check the next publication. */
        for (int i = 0; i < 257; ++i)
            trigger_openat();
        head = __atomic_load_n((uint64_t *)(meta + 1024), __ATOMIC_ACQUIRE);
        int full = head == 16 + 4096;
        report(full, "perf ring stops at capacity", NULL);
        if (full) {
            __atomic_store_n(tail, head, __ATOMIC_RELEASE);
            trigger_openat();
            uint64_t end = __atomic_load_n((uint64_t *)(meta + 1024), __ATOMIC_ACQUIRE);
            int resumed = end == head + 24 + 16;
            if (resumed) {
                const uint8_t *base = meta + 4096 + 16;
                uint32_t lost_type, sample_type, value;
                uint64_t lost_count;
                memcpy(&lost_type, base, sizeof(lost_type));
                memcpy(&lost_count, base + 16, sizeof(lost_count));
                memcpy(&sample_type, base + 24, sizeof(sample_type));
                memcpy(&value, base + 36, sizeof(value));
                resumed = lost_type == 2 && lost_count == 1 &&
                          sample_type == PERF_RECORD_SAMPLE && value == 0xfeedface;
                __atomic_store_n(tail, end, __ATOMIC_RELEASE);
            }
            report(resumed, "perf lost record precedes resumed sample", NULL);
        }
    }
    if (pinned)
        report(sched_setaffinity(0, sizeof(saved), &saved) == 0,
               "restore perf trigger affinity", NULL);

    if (tevfd >= 0) {
        ioctl(tevfd, PERF_IOC_DISABLE, 0);
        close(tevfd);
    }
    close(pfd);
    munmap(ring, 2 * 4096);
    close(evfd);
    close(mfd);
}

/* ---------------- T6: new helpers (pid_tgid/uid_gid/comm/probe_read_user) ---------------- */

/* Look up an array slot in place. Each caller checks R0 before use. */
#define LOOKUP_TP_SLOT(FD, KEY)                                               \
    { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = KEY },              \
    LD_MAP_FD(1, FD),                                                         \
    { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },                     \
    { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },                     \
    { .code = BPF_CALL, .imm = 1 }

static void check_user_str(int mfd, const char *src, int64_t result,
                           const char *expected, const char *name)
{
    uint32_t key = 5;
    struct {
        int64_t addr_or_ret;
        char buf[8];
    } slot = {.addr_or_ret = (intptr_t)src};
    memset(slot.buf, 0x55, sizeof(slot.buf));
    if (map_update(mfd, &key, &slot, BPF_ANY) != 0) {
        report(0, name, "initialize string slot");
        return;
    }
    trigger_openat();
    /* Linux can zero the rest of the last word but never copies trailing junk. */
    size_t len = result < 0 ? sizeof(slot.buf) : strlen(expected) + 1;
    report(map_lookup(mfd, &key, &slot) == 0 && slot.addr_or_ret == result &&
           memcmp(slot.buf, expected, len) == 0 &&
           !memchr(slot.buf, '!', sizeof(slot.buf)), name, NULL);
}

static void test_user_strings(int mfd)
{
    size_t page = getpagesize();
    char *src = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (src == MAP_FAILED || mprotect(src + page, page, PROT_NONE) != 0) {
        report(0, "prepare user string boundary", NULL);
        if (src != MAP_FAILED)
            munmap(src, 2 * page);
        return;
    }
    memcpy(src, "ok\0!!!!!", 8);
    check_user_str(mfd, src, 3, "ok", "user string stops at NUL");
    check_user_str(mfd, src + 2, 0, "", "empty user string");
    memcpy(src, "12345678", 8);
    check_user_str(mfd, src, 8, "1234567", "truncated user string");

    char *tail = src + page - 7;
    memcpy(tail, "abcdef", 7);
    check_user_str(mfd, tail, 7, "abcdef", "user string ends at page boundary");
    tail[6] = 'g';
    check_user_str(mfd, tail, -EFAULT, (const char[8]){0},
                   "user string fault clears the whole buffer");
    munmap(src, 2 * page);
}

/* Follow the calling task across CPUs. The program filters its own hits. */
static int attach_openat(int pfd)
{
    uint64_t tp_id;
    if (read_file_u64(
            "/sys/kernel/debug/tracing/events/syscalls/sys_enter_openat/id",
            &tp_id) != 0)
        return -1;
    struct perf_event_attr_x attr = {0};
    attr.type_ = 2;
    attr.size = sizeof(attr);
    attr.config = tp_id;
    attr.bits1 = 1;
    int evfd = perf_event_open_x(&attr, 0, -1, -1, 0);
    if (evfd < 0)
        return -1;
    if (ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0 ||
        ioctl(evfd, PERF_IOC_ENABLE, 0) != 0) {
        close(evfd);
        return -1;
    }
    return evfd;
}

/* ARRAY slots (16 bytes each): [0] pid_tgid, [1] uid_gid and update result,
 * [2] probe_read_user dst, [3] user src addr, [4] comm, [5] string probe. */
static void test_current_helpers(void)
{
    printf("T6: current-task helpers + bpf_probe_read_user\n");

    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, 16, 6);
    if (mfd < 0) {
        report(0, "helper scratch map", NULL);
        return;
    }

    /* magic buffer in user memory to be read by bpf_probe_read_user */
    static const uint64_t magic_src = 0xCAFEBABEDEADBEEFULL;
    uint32_t k3 = 3;
    uint64_t src_addr[2] = {(uint64_t)(uintptr_t)&magic_src, 0};
    /* Root's uid/gid can match the default zero-filled array element. */
    uint32_t k1 = 1;
    uint64_t sentinel[2] = {UINT64_MAX, UINT64_MAX};
    if (map_update(mfd, &k3, src_addr, BPF_ANY) != 0 ||
        map_update(mfd, &k1, sentinel, BPF_ANY) != 0) {
        report(0, "initialize helper scratch map", NULL);
        close(mfd);
        return;
    }

    const uint64_t task = current_pid_tgid();
    struct bpf_insn prog[] = {
        REQUIRE_CURRENT_THREAD(task),
        /* Both scalar updates copy a full 16-byte value. */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -16, .imm = 0 },
        /* Store the pid_tgid returned by the filter at r10-24. */
        { .code = BPF_STX_DW, .dst_reg = 10, .src_reg = 0, .off = -24 },
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 3, .imm = -24 },
        { .code = BPF_MOV64_K, .dst_reg = 4, .imm = BPF_ANY },
        { .code = BPF_CALL, .imm = 2 },
        /* A failed insert must preserve m[0]. Save the signed result in m[1]. */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -24, .imm = 0 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 3, .imm = -24 },
        { .code = BPF_MOV64_K, .dst_reg = 4, .imm = BPF_NOEXIST },
        { .code = BPF_CALL, .imm = 2 },
        { .code = BPF_STX_DW, .dst_reg = 10, .src_reg = 0, .off = -16 },
        /* m[1] = bpf_get_current_uid_gid(): value at r10-24, key 1 */
        { .code = BPF_CALL, .imm = 15 },
        { .code = BPF_STX_DW, .dst_reg = 10, .src_reg = 0, .off = -24 },
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 1 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 3, .imm = -24 },
        { .code = BPF_MOV64_K, .dst_reg = 4, .imm = BPF_ANY },
        { .code = BPF_CALL, .imm = 2 },
        /* r7 = m[3] (user src addr); r1 = m[2] dst; r2 = 8; r3 = r7;
         * call bpf_probe_read_user(112), then fall through to the comm path */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 3 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 12 },
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 0, .off = 0 },
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 2 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 4 },
        /* bpf_probe_read_user(dst=r0, size=8, src=r7) */
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 7 },
        { .code = BPF_CALL, .imm = 112 },
        /* comm path: m[4] slot as dst */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 4 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 3 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 16 },
        { .code = BPF_CALL, .imm = 16 }, /* bpf_get_current_comm */
        /* m[5]: replace the source address with the signed helper result. */
        LOOKUP_TP_SLOT(mfd, 5),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 7 },
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 0 },
        { .code = BPF_LDX_DW, .dst_reg = 3, .src_reg = 6, .off = 0 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 6 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 1, .imm = 8 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 8 },
        { .code = BPF_CALL, .imm = 114 }, /* bpf_probe_read_user_str */
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 0, .off = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "helper prog load", NULL);
        close(mfd);
        return;
    }

    int evfd = attach_openat(pfd);
    if (evfd < 0) {
        report(0, "helper prog attach", NULL);
        close(pfd);
        close(mfd);
        return;
    }

    /* Each string case triggers the same openat event in this process. */
    test_user_strings(mfd);
    ioctl(evfd, PERF_IOC_DISABLE, 0);
    close(evfd);
    close(pfd);

    uint64_t val[2];
    uint32_t k = 0;
    uint64_t expect = ((uint64_t)getpid() << 32) | (uint64_t)getpid();
    report(map_lookup(mfd, &k, val) == 0 && val[0] == expect,
           "bpf_get_current_pid_tgid", NULL);

    expect = ((uint64_t)getgid() << 32) | (uint64_t)getuid();
    int read_uid = map_lookup(mfd, &k1, val);
    report(read_uid == 0 && val[0] == expect, "bpf_get_current_uid_gid", NULL);
    report(read_uid == 0 && val[1] == (uint64_t)-EEXIST,
           "array update helper returns -EEXIST", NULL);

    k = 2;
    report(map_lookup(mfd, &k, val) == 0 && val[0] == magic_src,
           "bpf_probe_read_user", NULL);

    k = 4;
    char comm[17] = {0};
    report(map_lookup(mfd, &k, comm) == 0 &&
           strncmp(comm, "test_ebpf_smoke", 15) == 0,
           "bpf_get_current_comm", comm);

    close(mfd);
}

/* ---------------- T7: new tracepoints ---------------- */

#ifndef __NR_execve
#define __NR_execve 59
#endif

/* Clear earlier observations so stage D must see all three events again. */
static int reset_tp_value(int mfd, uint32_t key)
{
    int64_t record[16] = {-1, -1};
    return map_update(mfd, &key, record, BPF_ANY) == 0;
}

static int saw_execve_exit(int mfd, int64_t expected)
{
    uint32_t key = 1;
    int64_t record[16];
    return map_lookup(mfd, &key, record) == 0 &&
           record[0] == __NR_execve && record[1] == expected;
}

static void test_new_tracepoints(void)
{
    printf("T7: sys_enter/exit_execve + sys_enter_write + sched_process_exit\n");

    /* single map: [0]=enter_execve filename strings (2 x 64B),
     * [1]=exit id and ret, [2]=write count, [3]=exit pid, [4]=enter id */
    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, 128, 5);
    if (mfd < 0) {
        report(0, "tp scratch map", NULL);
        return;
    }

    /* Read ctx->args[0] with both bpf_probe_read_user_str and Aya's
     * fallback bpf_probe_read_str, one per half of m[0]. */
    struct bpf_insn p_enter[] = {
        /* BPF r1-r5 are clobbered by every helper call; the ctx must be
         * saved to a callee-saved register before reading fields later. */
        { .code = BPF_MOV64_X, .dst_reg = 8, .src_reg = 1 },
        { .code = 0x61 /* BPF_LDX|BPF_MEM|BPF_W */, .dst_reg = 7,
          .src_reg = 1, .off = 8 },
        LOOKUP_TP_SLOT(mfd, 4),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 1 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 0 },
        /* filename ptr = ctx->args[0] @16, via the saved ctx in r8 */
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 8, .off = 16 },
        LOOKUP_TP_SLOT(mfd, 0),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 10 },
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 0 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 64 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 7 },
        { .code = BPF_CALL, .imm = 114 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 6 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 1, .imm = 64 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 64 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 7 },
        { .code = BPF_CALL, .imm = 45 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };
    /* exit_execve: syscall number at offset 8, return value at offset 16. */
    struct bpf_insn p_exit[] = {
        { .code = BPF_LDX_DW, .dst_reg = 6, .src_reg = 1, .off = 8 },
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 1, .off = 16 },
        LOOKUP_TP_SLOT(mfd, 1),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 2 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 6, .off = 0 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 8 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };
    /* enter_write: m[2] = ctx->args[2] (count) */
    struct bpf_insn p_write[] = {
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 1, .off = 32 },
        LOOKUP_TP_SLOT(mfd, 2),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 1 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    /* sched_process_exit (fixed layout: comm[16]@8, pid i32@24, prio@28):
     * m[3] = ctx->pid */
    struct bpf_insn p_exit_ev[] = {
        { .code = 0x61 /* LDX W */, .dst_reg = 7, .src_reg = 1, .off = 24 },
        LOOKUP_TP_SLOT(mfd, 3),
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 1 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    /* Staged attach: each program is attached, triggered, and checked alone
     * so that a kernel panic names the offending program in the sideband
     * log, then all three run concurrently. */
    static const char *id_paths[3] = {
        "/sys/kernel/debug/tracing/events/syscalls/sys_enter_execve/id",
        "/sys/kernel/debug/tracing/events/syscalls/sys_exit_execve/id",
        "/sys/kernel/debug/tracing/events/syscalls/sys_enter_write/id",
    };
    const struct bpf_insn *progs[3] = { p_enter, p_exit, p_write };
    size_t cnts[3] = {
        sizeof(p_enter) / sizeof(p_enter[0]),
        sizeof(p_exit) / sizeof(p_exit[0]),
        sizeof(p_write) / sizeof(p_write[0]),
    };

    int evfds[3] = {-1, -1, -1};
    for (int i = 0; i < 3; i++) {
        uint64_t id;
        if (read_file_u64(id_paths[i], &id) != 0) {
            printf("    missing event: %s\n", id_paths[i]);
            evfds[i] = -1;
            continue;
        }
        int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, progs[i], cnts[i]);
        if (pfd < 0) {
            evfds[i] = -1;
            continue;
        }
        struct perf_event_attr_x attr = {0};
        attr.type_ = 2;
        attr.size = sizeof(attr);
        attr.config = id;
        attr.bits1 = 1;
        int evfd = perf_event_open_x(&attr, -1, 0, -1, 0);
        if (evfd < 0 || ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0) {
            close(pfd);
            evfds[i] = -1;
            continue;
        }
        /* Enable per-stage so each program runs strictly alone first. */
        evfds[i] = evfd;
        close(pfd);
    }

    int64_t val[16];
    uint32_t k;
    char wbuf[777];

    /* ---- Stage A: write tp alone ---- */
    if (evfds[2] < 0) {
        report(0, "stageA attach sys_enter_write", NULL);
    } else {
        ioctl(evfds[2], PERF_IOC_ENABLE, 0);
        memset(wbuf, 'x', sizeof(wbuf));
        ssize_t wr = write(2, wbuf, 777);
        (void)wr;
        k = 2;
        report(map_lookup(mfd, &k, val) == 0 && val[0] == 777,
               "stageA sys_enter_write count", NULL);
        ioctl(evfds[2], PERF_IOC_DISABLE, 0);
        close(evfds[2]);
        evfds[2] = -1;
    }

    /* ---- Stage B: exit_execve tp alone ---- */
    if (evfds[1] < 0) {
        report(0, "stageB attach sys_exit_execve", NULL);
    } else {
        /* A failed exec checks the signed return value without replacing us. */
        ioctl(evfds[1], PERF_IOC_ENABLE, 0);
        char *argv[] = {"", NULL};
        int rc = execve("", argv, NULL);
        int err = errno;
        report(rc == -1 && saw_execve_exit(mfd, -err),
               "stageB sys_exit_execve id and negative errno", NULL);
        ioctl(evfds[1], PERF_IOC_DISABLE, 0);
        close(evfds[1]);
        evfds[1] = -1;
    }

    /* ---- Stage C: enter_execve tp alone ---- */
    if (evfds[0] < 0) {
        report(0, "stageC attach sys_enter_execve", NULL);
    } else {
        ioctl(evfds[0], PERF_IOC_ENABLE, 0);
        pid_t child = fork();
        if (child == 0) {
            char *argv[] = {"/bin/busybox", NULL};
            execve("/bin/busybox", argv, NULL);
            _exit(127);
        }
        int wstatus = 0;
        waitpid(child, &wstatus, 0);
        k = 4;
        report(map_lookup(mfd, &k, val) == 0 && val[0] == __NR_execve,
               "stageC sys_enter_execve id field", NULL);
        k = 0;
        char fname[129] = {0};
        report(map_lookup(mfd, &k, fname) == 0 && strcmp(fname, "/bin/busybox") == 0,
               "stageC sys_enter_execve filename", fname);
        report(strcmp(fname + 64, "/bin/busybox") == 0,
               "stageC bpf_probe_read_str filename", fname + 64);
        ioctl(evfds[0], PERF_IOC_DISABLE, 0);
        close(evfds[0]);
        evfds[0] = -1;
    }

    /* ---- Stage D: all three concurrently ---- */
    int ok = 1;
    for (int i = 0; i < 3; i++) {
        uint64_t id;
        if (read_file_u64(id_paths[i], &id) != 0) {
            ok = 0;
            continue;
        }
        int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, progs[i], cnts[i]);
        if (pfd < 0) {
            ok = 0;
            continue;
        }
        struct perf_event_attr_x attr = {0};
        attr.type_ = 2;
        attr.size = sizeof(attr);
        attr.config = id;
        attr.bits1 = 1;
        int evfd = perf_event_open_x(&attr, -1, 0, -1, 0);
        if (evfd < 0 || ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0) {
            ok = 0;
            close(pfd);
            continue;
        }
        ioctl(evfd, PERF_IOC_ENABLE, 0);
        evfds[i] = evfd;
        close(pfd);
    }
    report(ok, "stageD attach all 3 concurrently", NULL);
    if (ok && (!reset_tp_value(mfd, 1) || !reset_tp_value(mfd, 2) ||
               !reset_tp_value(mfd, 4))) {
        report(0, "reset stageD tracepoint values", NULL);
        ok = 0;
    }
    if (ok) {
        pid_t child = fork();
        if (child == 0) {
            char *argv[] = {"/bin/busybox", NULL};
            execve("/bin/busybox", argv, NULL);
            _exit(127);
        }
        int wstatus = 0;
        waitpid(child, &wstatus, 0);

        /* Write last: the write tp is system-wide, and the child's own
         * writes would overwrite m[2] if ours came first. */
        memset(wbuf, 'w', sizeof(wbuf));
        ssize_t wr = write(2, wbuf, sizeof(wbuf));
        /* Snapshot the write before report() flushes stdout. */
        k = 2;
        int saw_write = wr == sizeof(wbuf) && map_lookup(mfd, &k, val) == 0 &&
                        val[0] == sizeof(wbuf);
        report(saw_write, "stageD sys_enter_write count", NULL);

        k = 4;
        report(map_lookup(mfd, &k, val) == 0 && val[0] == __NR_execve,
               "stageD sys_enter_execve id field", NULL);
        report(saw_execve_exit(mfd, 0),
               "stageD sys_exit_execve id and ret==0", NULL);
    }
    for (int i = 0; i < 3; i++) {
        if (evfds[i] >= 0) {
            ioctl(evfds[i], PERF_IOC_DISABLE, 0);
            close(evfds[i]);
        }
    }

    /* ---- Stage E: sched_process_exit (fixed-layout comm[16]@8, pid@24) ---- */
    uint64_t sched_id;
    if (read_file_u64(
            "/sys/kernel/debug/tracing/events/sched/sched_process_exit/id",
            &sched_id) != 0) {
        report(0, "stageE read sched_process_exit id", NULL);
        close(mfd);
        return;
    }
    int pfd5 = prog_load(BPF_PROG_TYPE_TRACEPOINT, p_exit_ev,
                         sizeof(p_exit_ev) / sizeof(p_exit_ev[0]));
    if (pfd5 < 0) {
        report(0, "stageE prog load", NULL);
        close(mfd);
        return;
    }
    struct perf_event_attr_x attr5 = {0};
    attr5.type_ = 2;
    attr5.size = sizeof(attr5);
    attr5.config = sched_id;
    attr5.bits1 = 1;
    int evfd5 = perf_event_open_x(&attr5, -1, 0, -1, 0);
    if (evfd5 < 0 || ioctl(evfd5, PERF_IOC_SET_BPF, pfd5) != 0) {
        report(0, "stageE attach sched_process_exit", NULL);
        if (evfd5 >= 0)
            close(evfd5);
        close(pfd5);
        close(mfd);
        return;
    }
    ioctl(evfd5, PERF_IOC_ENABLE, 0);
    pid_t child5 = fork();
    if (child5 == 0) {
        char *argv[] = {"/bin/busybox", NULL};
        execve("/bin/busybox", argv, NULL);
        _exit(127);
    }
    int ws5 = 0;
    waitpid(child5, &ws5, 0);
    ioctl(evfd5, PERF_IOC_DISABLE, 0);
    close(evfd5);
    close(pfd5);
    k = 3;
    report(map_lookup(mfd, &k, val) == 0 && val[0] == child5,
           "stageE sched_process_exit pid", NULL);

    close(mfd);
}

#define BPF_MAP_TYPE_RINGBUF 27

/* ---------------- T8: ringbuf map and output helpers ---------------- */

static void test_ringbuf(void)
{
    printf("T8: BPF_MAP_TYPE_RINGBUF + bpf_ringbuf_reserve/submit\n");

    const uint32_t data_sz = 16 * 4096;
    int mfd = map_create(BPF_MAP_TYPE_RINGBUF, 0, 0, data_sz);
    if (mfd < 0) {
        report(0, "BPF_MAP_TYPE_RINGBUF create", NULL);
        return;
    }
    report(1, "BPF_MAP_TYPE_RINGBUF create", NULL);

    void *bad = mmap(NULL, 4096 + 2 * data_sz, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 4096);
    report(bad == MAP_FAILED, "ringbuf producer rejects writable mmap", NULL);
    if (bad != MAP_FAILED) munmap(bad, 4096 + 2 * data_sz);
    bad = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, mfd, 0);
    report(bad == MAP_FAILED, "ringbuf rejects private mmap", NULL);
    if (bad != MAP_FAILED) munmap(bad, 4096);

    /* mmap consumer page at offset 0 */
    volatile uint64_t *consumer = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                       MAP_SHARED, mfd, 0);
    /* mmap [pos page + data ring] at offset PAGE (libbpf layout) */
    volatile uint8_t *producer_area =
        mmap(NULL, 4096 + 2 * data_sz, PROT_READ, MAP_SHARED, mfd, 4096);
    if (consumer == MAP_FAILED || producer_area == MAP_FAILED) {
        report(0, "ringbuf mmap", NULL);
        close(mfd);
        return;
    }
    report(1, "ringbuf mmap (consumer + producer areas)", NULL);
    report(mprotect((void *)producer_area, 4096, PROT_READ | PROT_WRITE) == -1,
           "ringbuf producer rejects mprotect upgrade", NULL);
    void *expanded = mremap((void *)consumer, 4096, 8192, MREMAP_MAYMOVE);
    report(expanded == MAP_FAILED, "ringbuf consumer rejects mremap expansion", NULL);
    if (expanded != MAP_FAILED) consumer = expanded;
    int epfd = epoll_create1(0);
    struct epoll_event interest = { .events = EPOLLIN, .data.fd = mfd };
    int epoll_ok = epfd >= 0 && epoll_ctl(epfd, EPOLL_CTL_ADD, mfd, &interest) == 0;
    report(epoll_ok, "ringbuf supports epoll registration", NULL);
    volatile uint64_t *producer_pos = (volatile uint64_t *)producer_area;
    const uint8_t *data = (const uint8_t *)producer_area + 4096;

    /* prog: reserve(map=r1, size=r2=16, flags=r3=0) -> r0; if r0==0 skip;
     * *(u64*)r0 = magic; *(u64*)(r0+8) = pid_tgid; submit(data=r1=r0, r2=0) */
    const uint64_t task = current_pid_tgid();
    struct bpf_insn prog[] = {
        REQUIRE_CURRENT_THREAD(task),
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 16 },
        { .code = BPF_MOV64_K, .dst_reg = 3, .imm = 0 },
        { .code = BPF_CALL, .imm = 131 }, /* bpf_ringbuf_reserve */
        /* Skip submit on NULL. LD_IMM64 occupies two instruction slots. */
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 9 },
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 0 },
        LD_IMM64(7, 0x9e37beefULL),
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 7, .off = 0 },
        { .code = BPF_CALL, .imm = 14 }, /* pid_tgid */
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 0, .off = 8 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 6 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 0 },
        { .code = BPF_CALL, .imm = 132 }, /* bpf_ringbuf_submit */
        /* Discard a second reservation and copy a distinct stack payload. */
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 8 },
        { .code = BPF_MOV64_K, .dst_reg = 3, .imm = 0 },
        { .code = BPF_CALL, .imm = 131 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 3 },
        { .code = BPF_MOV64_X, .dst_reg = 1, .src_reg = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 2, .imm = 0 },
        { .code = BPF_CALL, .imm = 133 }, /* bpf_ringbuf_discard */
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0x1234 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_MOV64_K, .dst_reg = 3, .imm = 8 },
        { .code = BPF_MOV64_K, .dst_reg = 4, .imm = 0 },
        { .code = BPF_CALL, .imm = 130 }, /* bpf_ringbuf_output */
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "ringbuf prog load", NULL);
        close(mfd);
        return;
    }

    int evfd = attach_openat(pfd);
    if (evfd < 0) {
        report(0, "ringbuf prog attach", NULL);
        close(pfd);
        close(mfd);
        return;
    }

    /* Each trigger produces three records without wrapping the ring. */
    const int triggers = 32;
    for (int i = 0; i < triggers; i++)
        trigger_openat();
    ioctl(evfd, PERF_IOC_DISABLE, 0);
    close(evfd);
    close(pfd);

    if (epoll_ok) {
        struct epoll_event event;
        report(epoll_wait(epfd, &event, 1, 0) == 1 && (event.events & EPOLLIN),
               "ringbuf epoll reports committed events", NULL);
    }
    if (epfd >= 0) close(epfd);
    report(memcmp((const void *)data, (const void *)(data + data_sz), data_sz) == 0,
           "ringbuf second data half aliases the first", NULL);

    /* consume: walk records from consumer_pos to producer_pos */
    uint64_t cons = *consumer;
    uint64_t prod = *producer_pos;
    printf("    ring: consumer=%llu producer=%llu\n",
           (unsigned long long)cons, (unsigned long long)prod);

    int submitted = 0, discarded = 0, copied = 0;
    while (cons < prod) {
        uint64_t off = cons % data_sz;
        uint32_t hdr = *(const uint32_t *)(data + off);
        uint32_t len = hdr & ((1u << 30) - 1);
        if (hdr & (1u << 31) /* BUSY */) {
            printf("    stuck on BUSY record at off=%llu\n",
                   (unsigned long long)off);
            break;
        }
        uint64_t total = 8 + ((len + 7) & ~7u);
        if (hdr & (1u << 30) /* DISCARD */) {
            discarded += len == 8;
        } else if (len == 8) {
            copied += *(const uint64_t *)(data + off + 8) == 0x1234;
        } else if (len == 16) {
            uint64_t m0 = *(const uint64_t *)(data + off + 8);
            uint64_t m1 = *(const uint64_t *)(data + off + 16);
            submitted += m0 == 0x9e37beefULL && m1 == task;
        }
        cons += total;
        *consumer = cons; /* publish consumed position */
    }
    report(submitted == triggers, "ringbuf record received and consumed", NULL);
    report(discarded == triggers, "ringbuf discarded reservations", NULL);
    report(copied == triggers && cons == prod, "ringbuf copied stack payloads", NULL);
    size_t mapped_len = 4096 + 2 * data_sz;
    void *destination = mmap(NULL, mapped_len, PROT_NONE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    void *moved = destination == MAP_FAILED ? MAP_FAILED :
        mremap((void *)producer_area, mapped_len, mapped_len,
               MREMAP_MAYMOVE | MREMAP_FIXED, destination);
    report(moved != MAP_FAILED, "ringbuf equal-size mremap preserves backing", NULL);
    if (moved != MAP_FAILED) {
        producer_area = moved;
        data = (const uint8_t *)producer_area + 4096;
    } else if (destination != MAP_FAILED) {
        munmap(destination, mapped_len);
    }
    void *middle = (void *)(producer_area + 4096);
    int split_ok = mprotect(middle, 4096, PROT_NONE) == 0 &&
                   mprotect(middle, 4096, PROT_READ) == 0;
    report(split_ok, "ringbuf mprotect split preserves aliases", NULL);
    close(mfd);
    pid_t alias_child = fork();
    if (alias_child == 0) {
        _exit(memcmp((const void *)data, (const void *)(data + data_sz), data_sz) == 0
                  ? 0 : 72);
    }
    int alias_status = 0;
    pid_t alias_wait = alias_child > 0 ? waitpid(alias_child, &alias_status, 0) : -1;
    report(alias_wait > 0 && WIFEXITED(alias_status) && WEXITSTATUS(alias_status) == 0,
           "ringbuf fork preserves aliases after fd close", NULL);
    report(munmap((void *)(data + data_sz), data_sz) == 0 && data[8] == 0xef,
           "ringbuf partial unmap retains the other alias", NULL);
    munmap((void *)consumer, expanded == MAP_FAILED ? 4096 : 8192);
    munmap((void *)producer_area, 4096 + data_sz);
}

/* ---------------- T9: uretprobe (return-value capture) ---------------- */

static volatile int uret_test_mode;
static volatile pid_t uret_forked;
static jmp_buf uret_jump;

__attribute__((noinline, used)) static long uret_target(long x)
{
    if (uret_test_mode == 1) uret_forked = fork();
    if (uret_test_mode == 2) {
        if (x == 200) longjmp(uret_jump, 1);
        if (setjmp(uret_jump) == 0) (void)uret_target(200);
    }
    /* keep the frame real; return a value the BPF side can assert on */
    volatile long y = x + 7;
    return y * 3 + 0x1000;
}

static void test_uretprobe(void)
{
    printf("T9: uretprobe (perf config bit0, trampoline return capture)\n");

    uint64_t uprobe_type;
    if (read_file_u64("/sys/bus/event_source/devices/uprobe/type",
                      &uprobe_type) != 0) {
        report(0, "read uprobe PMU type", NULL);
        return;
    }
    uint64_t file_off;
    if (func_addr_to_file_off((uintptr_t)&uret_target, &file_off) != 0) {
        report(0, "resolve uret_target file offset", NULL);
        return;
    }
    printf("    uret_target at file offset %#lx\n", (unsigned long)file_off);

    /* map[0] = retval (rax); map[1] = rip seen by BPF (trampoline) */
    int mfd = map_create(BPF_MAP_TYPE_ARRAY, 4, 8, 2);
    if (mfd < 0) {
        report(0, "uret map", NULL);
        return;
    }

    struct bpf_insn prog[] = {
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 1 },
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 6, .off = PT_REGS_RC_OFF },
        { .code = BPF_ST_DW, .dst_reg = 10, .off = -8, .imm = 0 },
        LD_MAP_FD(1, mfd),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 1 },
        { .code = BPF_JEQ_K, .dst_reg = 0, .imm = 0, .off = 2 },
        { .code = BPF_STX_DW, .dst_reg = 0, .src_reg = 7, .off = 0 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };

    int pfd = prog_load(BPF_PROG_TYPE_KPROBE, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "uret prog load", NULL);
        close(mfd);
        return;
    }

    struct perf_event_attr_x attr = {0};
    attr.type_ = (uint32_t)uprobe_type;
    attr.size = sizeof(attr);
    attr.config = 1; /* bit0: uretprobe */
    attr.config1 = (uint64_t)(uintptr_t) "/proc/self/exe";
    attr.config2 = file_off;
    attr.bits1 = 1; /* disabled */

    int evfd = perf_event_open_x(&attr, 0, -1, -1, 0);
    if (evfd < 0) {
        report(0, "perf_event_open(uretprobe)", NULL);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "perf_event_open(uretprobe)", NULL);

    if (ioctl(evfd, PERF_IOC_SET_BPF, pfd) != 0) {
        report(0, "uretprobe PERF_EVENT_IOC_SET_BPF", NULL);
        close(evfd);
        close(pfd);
        close(mfd);
        return;
    }
    report(1, "uretprobe PERF_EVENT_IOC_SET_BPF", NULL);
    ioctl(evfd, PERF_IOC_ENABLE, 0);

    /* first call: entry hijack + return through the trampoline */
    long r1 = uret_target(100);
    uint32_t key = 0;
    uint64_t retval = 0;
    map_lookup(mfd, &key, &retval);
    report(r1 == 4417 && retval == 4417, "uretprobe captured retval (rax)",
           NULL);

    /* second call exercises the LIFO reuse of the shared trampoline */
    long r2 = uret_target(200);
    map_lookup(mfd, &key, &retval);
    report(r2 == 4717 && retval == 4717, "uretprobe second hit", NULL);

    pid_t parent = getpid();
    uret_test_mode = 1;
    long fork_result = uret_target(100);
    if (getpid() != parent) _exit(fork_result == 4417 ? 0 : 71);
    uret_test_mode = 0;
    int child_status = 0;
    pid_t waited = uret_forked > 0 ? waitpid(uret_forked, &child_status, 0) : -1;
    report(waited > 0 && WIFEXITED(child_status) && WEXITSTATUS(child_status) == 0,
           "uretprobe fork child preserves return context", NULL);
    uret_test_mode = 2;
    long jump_result = uret_target(100);
    uret_test_mode = 0;
    map_lookup(mfd, &key, &retval);
    report(jump_result == 4417 && retval == 4417,
           "uretprobe prunes longjmp-abandoned inner call", NULL);

    ioctl(evfd, PERF_IOC_DISABLE, 0);
    close(evfd);
    close(pfd);
    close(mfd);
}


/* ---------------- T10: current-CPU scratch and hash helpers ---------------- */

static void test_map_helpers(void)
{
    printf("T10: map helper round trip on one openat event\n");
    struct {
        uint64_t timestamp, copied;
        int64_t removed, missing;
    } result = {0};
    uint32_t key = 0;
    uint64_t value = 1;
    int output = map_create(BPF_MAP_TYPE_ARRAY, 4, sizeof(result), 1);
    int scratch = map_create(BPF_MAP_TYPE_PERCPU_ARRAY, 4, 8, 1);
    int hash = map_create(BPF_MAP_TYPE_HASH, 4, 8, 1);
    if (output < 0 || scratch < 0 || hash < 0 ||
        map_update(hash, &key, &value, BPF_ANY) != 0) {
        report(0, "prepare helper maps", NULL);
        goto out;
    }

    /* All keys are zero at fp-8. Keep the output slot in R6 across calls. */
    const uint64_t task = current_pid_tgid();
    struct bpf_insn prog[] = {
        REQUIRE_CURRENT_THREAD(task),
        LOOKUP_TP_SLOT(output, 0),
        { .code = BPF_JNE_K, .dst_reg = 0, .imm = 0, .off = 1 },
        { .code = BPF_EXIT },
        { .code = BPF_MOV64_X, .dst_reg = 6, .src_reg = 0 },
        { .code = BPF_CALL, .imm = 5 }, /* bpf_ktime_get_ns */
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 0, .off = 0 },
        LD_MAP_FD(1, scratch),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_MOV64_X, .dst_reg = 3, .src_reg = 6 },
        { .code = BPF_MOV64_K, .dst_reg = 4, .imm = BPF_ANY },
        { .code = BPF_CALL, .imm = 2 },
        LOOKUP_TP_SLOT(scratch, 0),
        { .code = BPF_JNE_K, .dst_reg = 0, .imm = 0, .off = 1 },
        { .code = BPF_EXIT },
        { .code = BPF_LDX_DW, .dst_reg = 7, .src_reg = 0, .off = 0 },
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 7, .off = 8 },
        LD_MAP_FD(1, hash),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 3 }, /* bpf_map_delete_elem */
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 0, .off = 16 },
        LD_MAP_FD(1, hash),
        { .code = BPF_MOV64_X, .dst_reg = 2, .src_reg = 10 },
        { .code = BPF_ALU64_ADD_K, .dst_reg = 2, .imm = -8 },
        { .code = BPF_CALL, .imm = 3 },
        { .code = BPF_STX_DW, .dst_reg = 6, .src_reg = 0, .off = 24 },
        { .code = BPF_MOV64_K, .dst_reg = 0, .imm = 0 },
        { .code = BPF_EXIT },
    };
    int pfd = prog_load(BPF_PROG_TYPE_TRACEPOINT, prog,
                        sizeof(prog) / sizeof(prog[0]));
    if (pfd < 0) {
        report(0, "map helper prog load", NULL);
        goto out;
    }
    int evfd = attach_openat(pfd);
    close(pfd);
    if (evfd < 0) {
        report(0, "map helper prog attach", NULL);
        goto out;
    }
    trigger_openat();
    ioctl(evfd, PERF_IOC_DISABLE, 0);
    close(evfd);

    int found = map_lookup(output, &key, &result) == 0;
    report(found && result.timestamp && result.timestamp == result.copied,
           "per-CPU helper round trip of ktime", NULL);
    report(found && result.removed == 0 && result.missing == -ENOENT &&
           map_lookup(hash, &key, &value) < 0 && errno == ENOENT,
           "hash delete helper removes once and returns -ENOENT on retry", NULL);
out:
    if (hash >= 0) close(hash);
    if (scratch >= 0) close(scratch);
    if (output >= 0) close(output);
}

int main(int argc, char **argv)
{
    /* The DragonOS tty intermittently eats output; mirror everything to a
     * file so results survive console drops. */
    int logfd = open("/tmp/smoke.log", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (logfd >= 0) {
        dup2(logfd, 1);
        dup2(logfd, 2);
    }
    /* Optionally run a single section. */
    const char *only = argc > 1 ? argv[1] : NULL;
    printf("=== DragonOS eBPF smoke test (agentrace capability matrix) ===\n");
    if (only) {
        if (strcmp(only, "t4") == 0) {
            test_uprobe();
        } else if (strcmp(only, "t5") == 0) {
            test_perf_event_output();
        } else if (strcmp(only, "t6") == 0) {
            test_current_helpers();
        } else if (strcmp(only, "t7") == 0) {
            test_new_tracepoints();
        } else if (strcmp(only, "t8") == 0) {
            test_ringbuf();
        } else if (strcmp(only, "t9") == 0) {
            test_uretprobe();
        } else if (strcmp(only, "t10") == 0) {
            test_map_helpers();
        }
        printf("=== smoke(section %s): %d passed, %d failed ===\n", only,
               g_passes, g_failures);
        return g_failures ? 1 : 0;
    }
    test_maps();
    test_prog_load();
    test_tracepoint();
    test_uprobe();
    test_perf_event_output();
    test_current_helpers();
    test_new_tracepoints();
    test_ringbuf();
    test_uretprobe();
    test_map_helpers();
    printf("=== smoke: %d passed, %d failed ===\n", g_passes, g_failures);
    return g_failures ? 1 : 0;
}
