#include <gtest/gtest.h>

#include <errno.h>
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include <cstdint>
#include <initializer_list>
#include <vector>

namespace {

// When several signals are pending and not blocked, the kernel takes the
// lowest-numbered one first. These cases put signals pending across the whole
// 64-bit signal set (including bit 0, bits 31/32 and bit 63) and check the order
// in which they are taken, both by rt_sigtimedwait and by handler delivery.
//
// Raw system calls are used for the mask and the wait so that signals 32 and 33,
// which glibc reserves for itself, can be tested too.

using KernelSigset = uint64_t;

KernelSigset Bit(int signal) {
    return KernelSigset{1} << (signal - 1);
}

KernelSigset SetOf(std::initializer_list<int> signals) {
    KernelSigset set = 0;
    for (int signal : signals) {
        set |= Bit(signal);
    }
    return set;
}

constexpr KernelSigset kAll = ~KernelSigset{0};

int SetMask(int how, KernelSigset set, KernelSigset* old) {
    return static_cast<int>(syscall(SYS_rt_sigprocmask, how, &set, old, sizeof(KernelSigset)));
}

// Takes one pending signal of `set` without waiting; -1 with EAGAIN if none.
int TakeOne(KernelSigset set) {
    siginfo_t info;
    const timespec zero = {};
    return static_cast<int>(syscall(SYS_rt_sigtimedwait, &set, &info, &zero, sizeof(KernelSigset)));
}

void RaiseToThread(int signal) {
    ASSERT_EQ(0, syscall(SYS_tgkill, getpid(), gettid(), signal)) << "signal " << signal;
}

void RaiseToProcess(int signal) {
    ASSERT_EQ(0, kill(getpid(), signal)) << "signal " << signal;
}

std::vector<int> TakeAll(KernelSigset set) {
    std::vector<int> taken;
    for (int i = 0; i < 128; ++i) {
        const int signal = TakeOne(set);
        if (signal < 0) {
            EXPECT_EQ(EAGAIN, errno);
            break;
        }
        taken.push_back(signal);
    }
    return taken;
}

// Signals that are neither synchronous (Linux takes those first) nor used for
// job control, so the expected order is plain ascending order.
const std::vector<int> kShuffled = {64, 12, 34, 1, 33, 10, 63, 32, 15, 40};
const std::vector<int> kAscending = {1, 10, 12, 15, 32, 33, 34, 40, 63, 64};

class SignalDequeueOrder : public ::testing::Test {
  protected:
    void SetUp() override {
        ASSERT_EQ(0, SetMask(SIG_BLOCK, kAll, &saved_));
        TakeAll(kAll);
    }

    void TearDown() override {
        TakeAll(kAll);
        SetMask(SIG_SETMASK, saved_, nullptr);
    }

    KernelSigset saved_ = 0;
};

TEST_F(SignalDequeueOrder, ThreadSignalsAreTakenLowestFirst) {
    for (int signal : kShuffled) {
        RaiseToThread(signal);
    }
    EXPECT_EQ(kAscending, TakeAll(kAll));
}

TEST_F(SignalDequeueOrder, ProcessSignalsAreTakenLowestFirst) {
    for (int signal : kShuffled) {
        RaiseToProcess(signal);
    }
    EXPECT_EQ(kAscending, TakeAll(kAll));
}

TEST_F(SignalDequeueOrder, SingleSignalAtEachWordBoundary) {
    for (int signal : {1, 31, 32, 33, 63, 64}) {
        RaiseToThread(signal);
        EXPECT_EQ(signal, TakeOne(kAll)) << "signal " << signal;
        EXPECT_EQ(-1, TakeOne(kAll));
    }
}

TEST_F(SignalDequeueOrder, OnlySignalsOfTheWaitSetAreConsidered) {
    for (int signal : {10, 12, 40, 64}) {
        RaiseToThread(signal);
    }
    EXPECT_EQ((std::vector<int>{40, 64}), TakeAll(SetOf({40, 64})));
    EXPECT_EQ(12, TakeOne(SetOf({12, 64})));
    EXPECT_EQ((std::vector<int>{10}), TakeAll(kAll));
}

TEST_F(SignalDequeueOrder, QueuedRealtimeSignalsKeepTheirOrder) {
    for (int signal : {50, 35, 50, 35}) {
        RaiseToThread(signal);
    }
    EXPECT_EQ((std::vector<int>{35, 35, 50, 50}), TakeAll(kAll));
}

int delivered[16];
volatile sig_atomic_t delivered_count = 0;

void Record(int signal) {
    if (delivered_count < 16) {
        delivered[delivered_count] = signal;
        delivered_count = delivered_count + 1;
    }
}

TEST_F(SignalDequeueOrder, HandlersRunLowestFirst) {
    const std::vector<int> signals = {12, 10, 64, 34, 40};
    struct sigaction action = {};
    action.sa_handler = Record;
    // Block every signal while a handler runs, so that each handler returns
    // before the next signal is taken: the run order is then the take order.
    sigfillset(&action.sa_mask);
    struct sigaction old_actions[5];
    for (size_t i = 0; i < signals.size(); ++i) {
        ASSERT_EQ(0, sigaction(signals[i], &action, &old_actions[i]));
    }
    delivered_count = 0;
    for (int signal : signals) {
        RaiseToThread(signal);
    }
    KernelSigset old = 0;
    ASSERT_EQ(0, SetMask(SIG_UNBLOCK, SetOf({10, 12, 34, 40, 64}), &old));
    ASSERT_EQ(0, SetMask(SIG_SETMASK, old, nullptr));
    for (size_t i = 0; i < signals.size(); ++i) {
        sigaction(signals[i], &old_actions[i], nullptr);
    }
    ASSERT_EQ(5, delivered_count);
    EXPECT_EQ((std::vector<int>{10, 12, 34, 40, 64}), std::vector<int>(delivered, delivered + 5));
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
