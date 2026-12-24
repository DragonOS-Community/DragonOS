// perf_event_open(2) on the kprobe PMU: the lookup of the symbol to probe.

#include <gtest/gtest.h>

#include <errno.h>
#include <linux/bpf.h>
#include <linux/perf_event.h>
#include <sched.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <cstdint>
#include <cstring>
#include <fstream>

namespace {

constexpr char kKprobeTypePath[] = "/sys/bus/event_source/devices/kprobe/type";

int OpenKprobe(uint32_t type, const char* symbol) {
    struct perf_event_attr attr {};
    attr.type = type;
    attr.size = sizeof(attr);
    attr.config1 = reinterpret_cast<uintptr_t>(symbol);
    return static_cast<int>(
        syscall(SYS_perf_event_open, &attr, -1, 0, -1, PERF_FLAG_FD_CLOEXEC));
}

// The kernel searches its whole symbol table for the name, and must stop at
// the end of the table.
TEST(PerfKprobeSymbol, UnknownSymbolIsReportedAsAnError) {
    uint32_t type = 0;
    std::ifstream(kKprobeTypePath) >> type;
    ASSERT_NE(type, 0U) << "cannot read " << kKprobeTypePath;

    errno = 0;
    EXPECT_EQ(OpenKprobe(type, "dunitest_no_such_kernel_symbol"), -1);
    EXPECT_EQ(errno, ENOENT) << std::strerror(errno);
}

#if defined(__x86_64__)
constexpr char kEntry[] = "dragonos_kernel::syscall::Syscall::handle";

TEST(PerfKprobeSymbol, UndeclaredTextIsNotAnEntrySite) {
    uint32_t type = 0;
    std::ifstream(kKprobeTypePath) >> type;
    ASSERT_NE(type, 0U);
    EXPECT_EQ(OpenKprobe(type, "syscall_handler"), -1);
    EXPECT_EQ(errno, EOPNOTSUPP);
}

struct Fd {
    int value;
    ~Fd() {
        if (value >= 0) close(value);
    }
};

TEST(PerfKprobeSymbol, DeclaredEntryDeliversOnlyEnabledCalls) {
    uint32_t type = 0;
    std::ifstream(kKprobeTypePath) >> type;
    ASSERT_NE(type, 0U);
    struct perf_event_attr attr {};
    attr.type = type;
    attr.size = sizeof(attr);
    attr.config1 = reinterpret_cast<uintptr_t>(kEntry);
    attr.disabled = 1;
    Fd event{static_cast<int>(syscall(SYS_perf_event_open, &attr, 0, -1, -1, 0))};
    ASSERT_GE(event.value, 0) << std::strerror(errno);

    struct Sample {
        uint64_t hits;
        uint64_t arguments;
        uint64_t ss;
    } sample{};
    union bpf_attr create {};
    create.map_type = BPF_MAP_TYPE_ARRAY;
    create.key_size = sizeof(uint32_t);
    create.value_size = sizeof(sample);
    create.max_entries = 1;
    Fd map{static_cast<int>(syscall(SYS_bpf, BPF_MAP_CREATE, &create, sizeof(create)))};
    ASSERT_GE(map.value, 0) << std::strerror(errno);

    // Syscall::handle exports the number in RSI, slice length in RCX and
    // the stack selector in the final word of the x86-64 pt_regs record.
    const bpf_insn code[] = {
        {BPF_LDX | BPF_DW | BPF_MEM, 2, 1, 104, 0},
        {BPF_JMP | BPF_JNE | BPF_K, 2, 0, 14, SYS_getpid},
        {BPF_LDX | BPF_DW | BPF_MEM, 6, 1, 88, 0},
        {BPF_LDX | BPF_DW | BPF_MEM, 7, 1, 160, 0},
        {BPF_ST | BPF_DW | BPF_MEM, 10, 0, -8, 0},
        {BPF_LD | BPF_DW | BPF_IMM, 1, BPF_PSEUDO_MAP_FD, 0, map.value},
        {},
        {BPF_ALU64 | BPF_MOV | BPF_X, 2, 10, 0, 0},
        {BPF_ALU64 | BPF_ADD | BPF_K, 2, 0, 0, -8},
        {BPF_JMP | BPF_CALL, 0, 0, 0, BPF_FUNC_map_lookup_elem},
        {BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 5, 0},
        {BPF_LDX | BPF_DW | BPF_MEM, 1, 0, 0, 0},
        {BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, 1},
        {BPF_STX | BPF_DW | BPF_MEM, 0, 1, 0, 0},
        {BPF_STX | BPF_DW | BPF_MEM, 0, 6, 8, 0},
        {BPF_STX | BPF_DW | BPF_MEM, 0, 7, 16, 0},
        {BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0},
        {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
    };
    union bpf_attr load {};
    load.prog_type = BPF_PROG_TYPE_KPROBE;
    load.insns = reinterpret_cast<uintptr_t>(code);
    load.insn_cnt = sizeof(code) / sizeof(code[0]);
    load.license = reinterpret_cast<uintptr_t>("GPL");
    Fd prog{static_cast<int>(syscall(SYS_bpf, BPF_PROG_LOAD, &load, sizeof(load)))};
    ASSERT_GE(prog.value, 0) << std::strerror(errno);
    ASSERT_EQ(ioctl(event.value, PERF_EVENT_IOC_SET_BPF, prog.value), 0);
    EXPECT_EQ(ioctl(event.value, PERF_EVENT_IOC_SET_BPF, prog.value), -1);
    EXPECT_EQ(errno, EEXIST);
    syscall(SYS_getpid);
    ASSERT_EQ(ioctl(event.value, PERF_EVENT_IOC_ENABLE, 0), 0);
    syscall(SYS_getpid);
    ASSERT_EQ(ioctl(event.value, PERF_EVENT_IOC_DISABLE, 0), 0);
    syscall(SYS_getpid);

    uint32_t key = 0;
    union bpf_attr lookup {};
    lookup.map_fd = map.value;
    lookup.key = reinterpret_cast<uintptr_t>(&key);
    lookup.value = reinterpret_cast<uintptr_t>(&sample);
    ASSERT_EQ(syscall(SYS_bpf, BPF_MAP_LOOKUP_ELEM, &lookup, sizeof(lookup)), 0);
    EXPECT_EQ(sample.hits, 1U);
    EXPECT_EQ(sample.arguments, 6U);
    EXPECT_EQ(sample.ss, 0x10U);  // Native x86-64 kernel data selector.

    // On the two-CPU guest, the union of these disjoint subscriptions
    // must report each invocation exactly once, whichever CPU runs it.
    cpu_set_t allowed{};
    ASSERT_EQ(sched_getaffinity(0, sizeof(allowed), &allowed), 0);
    if (CPU_COUNT(&allowed) == 2 && CPU_ISSET(0, &allowed) && CPU_ISSET(1, &allowed)) {
        Fd first{static_cast<int>(syscall(SYS_perf_event_open, &attr, 0, 0, -1, 0))};
        Fd second{static_cast<int>(syscall(SYS_perf_event_open, &attr, 0, 1, -1, 0))};
        for (int fd : {first.value, second.value}) {
            ASSERT_GE(fd, 0);
            ASSERT_EQ(ioctl(fd, PERF_EVENT_IOC_SET_BPF, prog.value), 0);
            ASSERT_EQ(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0), 0);
        }
        constexpr int kCalls = 32;
        for (int i = 0; i < kCalls; ++i) syscall(SYS_getpid);
        ASSERT_EQ(syscall(SYS_bpf, BPF_MAP_LOOKUP_ELEM, &lookup, sizeof(lookup)), 0);
        EXPECT_EQ(sample.hits, 1U + kCalls);
    }
}
#endif

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
