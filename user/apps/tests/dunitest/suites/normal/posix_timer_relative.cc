#include <gtest/gtest.h>

#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

namespace {

// Use kernel timer IDs, not libc's opaque timer_t representation.
class PosixTimerRelative : public testing::TestWithParam<clockid_t> {
  protected:
    void SetUp() override {
        sigemptyset(&signals_);
        sigaddset(&signals_, SIGUSR1);
        sigaddset(&signals_, SIGALRM);
        ASSERT_EQ(0, sigprocmask(SIG_BLOCK, &signals_, &old_mask_));
        blocked_ = true;
    }

    void TearDown() override {
        if (id_ >= 0) {
            const long result = syscall(SYS_timer_delete, id_);
            EXPECT_EQ(0, result) << strerror(errno);
            // Do not unblock a potentially live timer after a cleanup failure.
            if (result != 0) {
                return;
            }
            id_ = -1;
        }
        if (blocked_) {
            // Deletion need not discard an already pending SI_TIMER signal.
            if (Drain()) {
                EXPECT_EQ(0, sigprocmask(SIG_SETMASK, &old_mask_, nullptr));
            }
        }
    }

    long Create(sigevent* event) {
        return syscall(SYS_timer_create, GetParam(), event, &id_);
    }

    long Set(const itimerspec& value) {
        return syscall(SYS_timer_settime, id_, 0, &value, nullptr);
    }

    int Wait(siginfo_t* info, long milliseconds = 2000) {
        const timespec limit = {milliseconds / 1000,
                                (milliseconds % 1000) * 1000000};
        // No unbounded EINTR retries: an unrelated signal is a test failure.
        return sigtimedwait(&signals_, info, &limit);
    }

    bool Drain() {
        const timespec zero = {};
        siginfo_t info = {};
        // Only two ordinary signals are used; allow bounded EINTR retries.
        for (int attempt = 0; attempt < 8; ++attempt) {
            if (sigtimedwait(&signals_, &info, &zero) >= 0) {
                continue;
            }
            if (errno == EAGAIN) {
                return true;
            }
            if (errno != EINTR) {
                ADD_FAILURE() << "signal drain: " << strerror(errno);
                return false;
            }
        }
        ADD_FAILURE() << "signal drain did not finish within its bound";
        return false;
    }

    int id_ = -1;

  private:
    sigset_t signals_ = {};
    sigset_t old_mask_ = {};
    bool blocked_ = false;
};

TEST_P(PosixTimerRelative, NoneLifecycle) {
    sigevent event = {};
    event.sigev_notify = SIGEV_NONE;
    ASSERT_EQ(0, Create(&event)) << strerror(errno);
    itimerspec current = {};
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    EXPECT_EQ(0, current.it_value.tv_sec);
    EXPECT_EQ(0, current.it_value.tv_nsec);
    EXPECT_EQ(0, current.it_interval.tv_sec);
    EXPECT_EQ(0, current.it_interval.tv_nsec);

    itimerspec value = {};
    value.it_value.tv_sec = 60;
    value.it_interval.tv_sec = 2;
    ASSERT_EQ(0, Set(value));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    EXPECT_GE(current.it_value.tv_sec, 0);
    EXPECT_LE(current.it_value.tv_sec, 60);
    EXPECT_GE(current.it_value.tv_nsec, 0);
    EXPECT_LT(current.it_value.tv_nsec, 1000000000L);
    EXPECT_TRUE(current.it_value.tv_sec > 0 || current.it_value.tv_nsec > 0);
    EXPECT_EQ(2, current.it_interval.tv_sec);
    EXPECT_EQ(0, current.it_interval.tv_nsec);

    value = {};
    ASSERT_EQ(0, Set(value));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    // Linux may retain the old expiry for SIGEV_NONE after disarming;
    // assert zero remaining time on the signal-delivering timer below instead.
    EXPECT_EQ(0, current.it_interval.tv_sec);
    EXPECT_EQ(0, current.it_interval.tv_nsec);
    const int deleted = id_;
    ASSERT_EQ(0, syscall(SYS_timer_delete, id_));
    id_ = -1;
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_timer_gettime, deleted, &current));
    EXPECT_EQ(EINVAL, errno);
}

TEST_P(PosixTimerRelative, OneShotSignalPayload) {
    sigevent event = {};
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = SIGUSR1;
    event.sigev_value.sival_int = 0x12345;
    ASSERT_EQ(0, Create(&event)) << strerror(errno);
    itimerspec value = {};
    value.it_value.tv_nsec = 20000000;
    ASSERT_EQ(0, Set(value));
    siginfo_t info = {};
    ASSERT_EQ(SIGUSR1, Wait(&info)) << strerror(errno);
    EXPECT_EQ(SIGUSR1, info.si_signo);
    EXPECT_EQ(SI_TIMER, info.si_code);
    EXPECT_EQ(event.sigev_value.sival_int, info.si_value.sival_int);
}

TEST_P(PosixTimerRelative, PeriodicSignalAndDisarm) {
    sigevent event = {};
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = SIGUSR1;
    ASSERT_EQ(0, Create(&event)) << strerror(errno);
    itimerspec value = {};
    value.it_value.tv_nsec = 20000000;
    value.it_interval = value.it_value;
    ASSERT_EQ(0, Set(value));
    for (int i = 0; i < 2; ++i) {
        siginfo_t info = {};
        ASSERT_EQ(SIGUSR1, Wait(&info)) << strerror(errno);
        EXPECT_EQ(SI_TIMER, info.si_code);
    }
    value = {};
    ASSERT_EQ(0, Set(value));
    itimerspec current = {};
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    EXPECT_EQ(0, current.it_value.tv_sec);
    EXPECT_EQ(0, current.it_value.tv_nsec);
    EXPECT_EQ(0, current.it_interval.tv_sec);
    EXPECT_EQ(0, current.it_interval.tv_nsec);
    ASSERT_TRUE(Drain());
    siginfo_t info = {};
    errno = 0;
    EXPECT_EQ(-1, Wait(&info, 100));
    EXPECT_EQ(EAGAIN, errno);
}

TEST_P(PosixTimerRelative, DefaultNotification) {
    ASSERT_EQ(0, Create(nullptr)) << strerror(errno);
    itimerspec value = {};
    value.it_value.tv_nsec = 20000000;
    ASSERT_EQ(0, Set(value));
    siginfo_t info = {};
    ASSERT_EQ(SIGALRM, Wait(&info)) << strerror(errno);
    EXPECT_EQ(SIGALRM, info.si_signo);
    EXPECT_EQ(SI_TIMER, info.si_code);
}

INSTANTIATE_TEST_SUITE_P(Clocks, PosixTimerRelative,
                        testing::Values(CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME));

class PosixTimerAbsolute : public PosixTimerRelative {
  protected:
    bool AlarmPending() {
        sigset_t pending = {};
        for (int i = 0; i < 1000; ++i) {
            if (sigpending(&pending) != 0) return false;
            if (sigismember(&pending, SIGALRM)) return true;
            usleep(1000);
        }
        return false;
    }
};

TEST_P(PosixTimerAbsolute, SilentTimerSwitchesDomainAndPreservesOldValue) {
    sigevent event = {};
    event.sigev_notify = SIGEV_NONE;
    ASSERT_EQ(0, Create(&event));
    itimerspec value = {}, old = {};
    value.it_value.tv_sec = 60;
    ASSERT_EQ(0, Set(value));
    ASSERT_EQ(0, clock_gettime(GetParam(), &value.it_value));
    value.it_value.tv_sec += 30;
    // Linux only tests the TIMER_ABSTIME bit.
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME | 8, &value, &old));
    EXPECT_GT(old.it_value.tv_sec, 50);
    EXPECT_LE(old.it_value.tv_sec, 60);
    value.it_value.tv_nsec = 1000000000;
    errno = 0;
    ASSERT_EQ(-1, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    ASSERT_EQ(EINVAL, errno);
    value.it_value = {60, 0};
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, 0, &value, &old));
    EXPECT_GT(old.it_value.tv_sec, 20);
    EXPECT_LE(old.it_value.tv_sec, 30);

    value.it_value = {0, 1};
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &old));
    EXPECT_EQ(0, old.it_value.tv_sec);
    EXPECT_EQ(0, old.it_value.tv_nsec);
}

TEST_P(PosixTimerAbsolute, PastPeriodicDeadlineAccountsForMissedPeriods) {
    ASSERT_EQ(0, Create(nullptr));
    itimerspec value = {};
    ASSERT_EQ(0, clock_gettime(GetParam(), &value.it_value));
    value.it_interval.tv_nsec = 20000000;
    // Let several periods elapse before setting the timer.
    ASSERT_EQ(0, usleep(80000));
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    siginfo_t info = {};
    ASSERT_EQ(SIGALRM, Wait(&info));
    EXPECT_EQ(SI_TIMER, info.si_code);
    EXPECT_GE(info.si_overrun, 3);
    EXPECT_EQ(info.si_overrun, syscall(SYS_timer_getoverrun, id_));
    ASSERT_EQ(SIGALRM, Wait(&info));
    // A zero value disarms even with a nonzero interval.
    value.it_value = {};
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &value));
    EXPECT_EQ(0, value.it_value.tv_sec);
    EXPECT_EQ(0, value.it_value.tv_nsec);
    EXPECT_EQ(0, value.it_interval.tv_nsec);
    ASSERT_TRUE(Drain());
    EXPECT_EQ(-1, Wait(&info, 60));
    EXPECT_EQ(EAGAIN, errno);
}

TEST_P(PosixTimerAbsolute, PendingSignalCannotRearmReplacement) {
    ASSERT_EQ(0, Create(nullptr));
    itimerspec value = {};
    value.it_value.tv_nsec = 1;
    value.it_interval.tv_nsec = 20000000;
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    ASSERT_TRUE(AlarmPending());
    value = {};
    value.it_value.tv_sec = 30;
    ASSERT_EQ(0, Set(value));
    siginfo_t info = {};
    ASSERT_EQ(SIGALRM, Wait(&info));
    EXPECT_EQ(0, info.si_overrun);
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &value));
    EXPECT_GT(value.it_value.tv_sec, 20);
    EXPECT_LE(value.it_value.tv_sec, 30);
    EXPECT_EQ(0, value.it_interval.tv_nsec);
}

TEST_P(PosixTimerAbsolute, ReadingOldSettingAdvancesPendingPeriod) {
    ASSERT_EQ(0, Create(nullptr));
    enum Read { None, Gettime, OldSetting };
    for (Read read : {None, Gettime, OldSetting}) {
        SCOPED_TRACE(read);
        itimerspec value = {}, current = {};
        value.it_interval.tv_sec = 30;
        ASSERT_EQ(0, clock_gettime(GetParam(), &value.it_value));
        ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
        ASSERT_TRUE(AlarmPending());
        if (read == Gettime) {
            ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
        }
        ASSERT_EQ(0, clock_gettime(GetParam(), &value.it_value));
        ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value,
                             read == OldSetting ? &current : nullptr));
        if (read != None) {
            EXPECT_GT(current.it_value.tv_sec, 0);
        }
        // The second arm projects a period once it has submitted its signal.
        for (int attempt = 0; attempt < 1000; ++attempt) {
            ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
            if (current.it_value.tv_sec > 0) break;
            usleep(1000);
        }
        ASSERT_GT(current.it_value.tv_sec, 0);
        siginfo_t info = {};
        ASSERT_EQ(SIGALRM, Wait(&info));
        const int missed = read == None ? 0 : 1;
        EXPECT_EQ(missed + 1, info.si_overrun);  // Plus the coalesced signal.
        EXPECT_EQ(missed, syscall(SYS_timer_getoverrun, id_));
    }
}

// Changing CLOCK_REALTIME affects the whole machine. Only opt in on an
// isolated DragonOS guest, and restore the old offset even on assertion failure.
TEST_P(PosixTimerAbsolute, GuestClockStepOnlyMovesAbsoluteRealtime) {
    const char* enabled = getenv("DUNITEST_POSIX_CLOCK_SET");
    utsname os = {};
    if (!enabled || strcmp(enabled, "1") || uname(&os) || !strstr(os.release, "-dragonos")) {
        GTEST_SKIP() << "requires an isolated guest with DUNITEST_POSIX_CLOCK_SET=1";
    }

    auto now = [](clockid_t clock) {
        timespec ts = {};
        EXPECT_EQ(0, clock_gettime(clock, &ts));
        return int64_t(ts.tv_sec) * 1000000000 + ts.tv_nsec;
    };
    auto at = [](int64_t ns) { return timespec{ns / 1000000000, ns % 1000000000}; };
    const int64_t offset = now(CLOCK_REALTIME) - now(CLOCK_MONOTONIC);
    auto step = [&](int seconds) {
        timespec ts = at(now(CLOCK_MONOTONIC) + offset + int64_t(seconds) * 1000000000);
        return clock_settime(CLOCK_REALTIME, &ts);
    };
    struct Restore {
        decltype(step)& set;
        ~Restore() { EXPECT_EQ(0, set(0)); }
    } restore{step};

    ASSERT_EQ(0, Create(nullptr));
    itimerspec value = {}, current = {};
    value.it_value.tv_sec = 30;
    ASSERT_EQ(0, Set(value));
    ASSERT_EQ(0, step(-60));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    EXPECT_GT(current.it_value.tv_sec, 20);
    EXPECT_LE(current.it_value.tv_sec, 30);

    value.it_value = at(now(GetParam()) + 30000000000LL);
    value.it_interval.tv_sec = 20;
    ASSERT_EQ(0, syscall(SYS_timer_settime, id_, TIMER_ABSTIME, &value, nullptr));
    ASSERT_EQ(0, step(-120));
    ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
    const int expected = GetParam() == CLOCK_REALTIME ? 90 : 30;
    EXPECT_GT(current.it_value.tv_sec, expected - 10);
    EXPECT_LE(current.it_value.tv_sec, expected);
    ASSERT_EQ(0, step(0));
    siginfo_t info = {};
    if (GetParam() == CLOCK_REALTIME) {
        ASSERT_TRUE(AlarmPending());
        // Two expirations at -30 and -10. gettime advances to +10.
        ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
        EXPECT_LE(current.it_value.tv_sec, 10);
        ASSERT_EQ(0, step(-60));
        ASSERT_EQ(0, syscall(SYS_timer_gettime, id_, &current));
        EXPECT_GT(current.it_value.tv_sec, 60);
        EXPECT_LE(current.it_value.tv_sec, 70);
        ASSERT_EQ(SIGALRM, Wait(&info));
        EXPECT_EQ(1, info.si_overrun);
    } else {
        EXPECT_EQ(-1, Wait(&info, 100));
        EXPECT_EQ(EAGAIN, errno);
    }
}

INSTANTIATE_TEST_SUITE_P(Clocks, PosixTimerAbsolute,
                        testing::Values(CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME));

TEST(PosixTimerClock, GettimeChecksTimerBeforeOutput) {
    int id = -1;
    ASSERT_EQ(0, syscall(SYS_timer_create, CLOCK_MONOTONIC, nullptr, &id));
    EXPECT_EQ(-1, syscall(SYS_timer_gettime, id, nullptr));
    EXPECT_EQ(EFAULT, errno);
    ASSERT_EQ(0, syscall(SYS_timer_delete, id));
    EXPECT_EQ(-1, syscall(SYS_timer_gettime, id, nullptr));
    EXPECT_EQ(EINVAL, errno);
}

TEST(PosixTimerClock, CreateValidatesInputBeforeClockAndOutput) {
    void* unreadable = mmap(nullptr, sizeof(sigevent), PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, unreadable);
    int id = -1;
    EXPECT_EQ(-1, syscall(SYS_timer_create, INT32_MAX, unreadable, &id));
    EXPECT_EQ(EFAULT, errno);
    ASSERT_EQ(0, munmap(unreadable, sizeof(sigevent)));

    sigevent event = {};
    event.sigev_notify = -1;
    EXPECT_EQ(-1, syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, nullptr));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, syscall(SYS_timer_create, CLOCK_MONOTONIC_RAW, &event, nullptr));
    EXPECT_EQ(EOPNOTSUPP, errno);
}

TEST(PosixTimerClock, UnsupportedClock) {
    sigevent event = {};
    event.sigev_notify = SIGEV_NONE;
    for (clockid_t clock : {CLOCK_MONOTONIC_RAW, CLOCK_REALTIME_COARSE, CLOCK_MONOTONIC_COARSE}) {
        SCOPED_TRACE(clock);
        int id = -1;
        const long result = syscall(SYS_timer_create, clock, &event, &id);
        const int error = errno;
        if (result == 0) {
            EXPECT_EQ(0, syscall(SYS_timer_delete, id));
        }
        EXPECT_EQ(-1, result);
        EXPECT_EQ(EOPNOTSUPP, error);
    }
}

}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
