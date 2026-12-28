#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <unistd.h>

#include <string>

namespace {

constexpr const char* kSelftestPath = "/sys/kernel/debug/timekeeping/selftest";

std::string ReadAll(int fd) {
    std::string output;
    char buffer[127];
    for (;;) {
        const ssize_t count = read(fd, buffer, sizeof(buffer));
        if (count == 0) {
            break;
        }
        if (count < 0) {
            ADD_FAILURE() << "read(" << kSelftestPath << ") failed: errno=" << errno;
            break;
        }
        output.append(buffer, static_cast<size_t>(count));
    }
    return output;
}

}  // namespace

TEST(TimekeepingSelftest, KernelPureAndTransactionalChecksPass) {
    const int fd = open(kSelftestPath, O_RDONLY | O_CLOEXEC);
    ASSERT_GE(fd, 0) << "open(" << kSelftestPath << ") failed: errno=" << errno;
    const std::string report = ReadAll(fd);
    ASSERT_EQ(0, close(fd));

    ASSERT_FALSE(report.empty());
    EXPECT_EQ(0u, report.find("status=ok\n")) << report;
    EXPECT_EQ(std::string::npos, report.find("=fail\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.wrap_24=ok\n")) << report;
    for (const char* name : {"jiffies_phase_elapsed", "jiffies_fallback_gate",
                             "jiffies_phase_overflow", "jiffies_source_handoff",
                             "jiffies_unstable_handoff"}) {
        EXPECT_NE(std::string::npos,
                  report.find(std::string("timekeeping.") + name + "=ok\n"))
            << report;
    }
    EXPECT_NE(std::string::npos, report.find("timekeeping.switch_continuity=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.settimeofday_domains=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.mixed_preempt_balance=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.lock_preempt_balance=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.bh_preempt_balance=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.irq_lock_preempt_balance=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.irq_guard_transfer=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.ticket_fifo=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.upgrader_reader_limit=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("rwlock.pending_blocks_new_owners=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("kvm_allocator.staged_success=ok\n")) << report;
    for (const char* name : {"sched_clock", "rq_wait", "rq_bounded", "rq_reset", "usage_balance",
                             "usage_reset_with_balance", "zero_limit_observes_reset",
                             "irq_balance", "partial_tick", "nested_tick", "idle_usage", "independent_consumers"}) {
        EXPECT_NE(std::string::npos,
                  report.find(std::string("virtual_time.") + name + "=ok\n"))
            << report;
    }
#if defined(__x86_64__)
    EXPECT_NE(std::string::npos,
              report.find("timekeeping.tsc_reference_window=ok\n"))
        << report;
    EXPECT_NE(std::string::npos,
              report.find("timekeeping.apic_calibration_window=ok\n"))
        << report;
    EXPECT_NE(std::string::npos,
              report.find("timekeeping.clockevent_route=ok\n"))
        << report;
    EXPECT_NE(std::string::npos,
              report.find("timekeeping.timer_notification=ok\n"))
        << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.deadline_device_bounds=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.pvclock_resume_anchor=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.tsc_deadline_conversion=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.backward_delta_boundaries=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("timekeeping.backward_read_zero_elapsed=ok\n")) << report;
    EXPECT_NE(std::string::npos,
              report.find("timekeeping.backward_forward_fraction_progress=ok\n"))
        << report;
    EXPECT_NE(std::string::npos, report.find("virtual_time.kvm_steal_reader=ok\n")) << report;
    EXPECT_NE(std::string::npos, report.find("virtual_time.kvm_shutdown_states=ok\n")) << report;
#endif
    EXPECT_NE(std::string::npos,
              report.find("kvm_allocator.mapping_failure_releases_frame=ok\n"))
        << report;
    // The isolated timer queue fixture is compiled only for mm_selftest.
    // Regular production kernels retain the existing selftest report shape.
    if (report.find("timer.queue_frontier=") != std::string::npos) {
        EXPECT_NE(std::string::npos, report.find("timer.queue_frontier=ok\n")) << report;
    }
    EXPECT_NE(std::string::npos, report.find("summary_fail=0\n")) << report;
}

TEST(TimekeepingSelftest, ReportIsPerOpenSnapshotAndReadOnly) {
    const int first = open(kSelftestPath, O_RDONLY | O_CLOEXEC);
    ASSERT_GE(first, 0);
    const std::string first_report = ReadAll(first);
    ASSERT_EQ(0, close(first));

    const int second = open(kSelftestPath, O_RDONLY | O_CLOEXEC);
    ASSERT_GE(second, 0);
    const std::string second_report = ReadAll(second);
    ASSERT_EQ(0, close(second));
    EXPECT_EQ(first_report, second_report);

    const int writable = open(kSelftestPath, O_WRONLY | O_CLOEXEC);
    ASSERT_GE(writable, 0) << "root open for callback test failed: errno=" << errno;
    errno = 0;
    EXPECT_EQ(-1, write(writable, "x", 1));
    EXPECT_EQ(EPERM, errno);
    EXPECT_EQ(0, close(writable));
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
