// perf_event_open(2) on the kprobe PMU: the lookup of the symbol to probe.

#include <gtest/gtest.h>

#include <errno.h>
#include <linux/perf_event.h>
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

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
