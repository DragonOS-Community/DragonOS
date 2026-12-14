#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <atomic>
#include <cstdint>

namespace {

// The kernel accesses user memory with instructions that have an entry in its
// exception table. When such an access faults on an address the task cannot
// use, the fault handler looks the faulting instruction up in that table and
// resumes at its fixup: the system call fails with EFAULT, or retries after
// faulting the page in, and the task keeps running. Each case below reaches a
// different kind of table entry: user copies in both directions, the
// no-page-fault futex read, the futex atomic operation, and clearing a user word.

class UserAccessFixup : public ::testing::Test {
  protected:
    void SetUp() override {
        page_ = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    }

    void* Map(int prot, int flags = MAP_PRIVATE | MAP_ANONYMOUS) {
        void* p = mmap(nullptr, page_, prot, flags, -1, 0);
        EXPECT_NE(MAP_FAILED, p);
        return p;
    }

    // An address no mapping covers.
    void* Unmapped() {
        void* p = Map(PROT_READ | PROT_WRITE);
        EXPECT_EQ(0, munmap(p, page_));
        return p;
    }

    size_t page_ = 4096;
};

TEST_F(UserAccessFixup, CopyToUserFaultReturnsEfault) {
    int fds[2];
    ASSERT_EQ(0, pipe(fds));
    void* none = Map(PROT_NONE);
    void* unmapped = Unmapped();
    for (void* target : {none, unmapped}) {
        ASSERT_EQ(8, write(fds[1], "12345678", 8));
        errno = 0;
        EXPECT_EQ(-1, read(fds[0], target, 8));
        EXPECT_EQ(EFAULT, errno);
        char drain[16];
        // Whether the failed read consumed the bytes does not matter here.
        fcntl(fds[0], F_SETFL, O_NONBLOCK);
        while (read(fds[0], drain, sizeof(drain)) > 0) {
        }
        fcntl(fds[0], F_SETFL, 0);
    }
    munmap(none, page_);
    close(fds[0]);
    close(fds[1]);
}

TEST_F(UserAccessFixup, CopyFromUserFaultReturnsEfault) {
    int fds[2];
    ASSERT_EQ(0, pipe(fds));
    void* none = Map(PROT_NONE);
    void* unmapped = Unmapped();
    for (void* source : {none, unmapped}) {
        errno = 0;
        EXPECT_EQ(-1, write(fds[1], source, 8));
        EXPECT_EQ(EFAULT, errno);
    }
    // The task is still running and the pipe still works.
    ASSERT_EQ(3, write(fds[1], "abc", 3));
    char buffer[3];
    ASSERT_EQ(3, read(fds[0], buffer, 3));
    EXPECT_EQ(0, memcmp(buffer, "abc", 3));
    munmap(none, page_);
    close(fds[0]);
    close(fds[1]);
}

TEST_F(UserAccessFixup, FutexWaitReadsPageNotYetFaultedIn) {
    // The futex word is read with page faults disabled; on a page that is
    // mapped but not yet present that read faults and is fixed up, then the
    // kernel faults the page in and reads the word again.
    auto* word = static_cast<uint32_t*>(Map(PROT_READ | PROT_WRITE));
    const timespec zero = {};
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, 1, &zero, nullptr, 0));
    EXPECT_EQ(EAGAIN, errno);
    EXPECT_EQ(0u, *word);
    munmap(word, page_);
}

TEST_F(UserAccessFixup, FutexWakeOpUpdatesPageNotYetFaultedIn) {
    uint32_t first = 0;
    auto* second = static_cast<uint32_t*>(Map(PROT_READ | PROT_WRITE));
    const int op = FUTEX_OP(FUTEX_OP_ADD, 5, FUTEX_OP_CMP_EQ, 0);
    EXPECT_EQ(0, syscall(SYS_futex, &first, FUTEX_WAKE_OP_PRIVATE, 1, 1, second, op));
    EXPECT_EQ(5u, *second);
    munmap(second, page_);
}

TEST_F(UserAccessFixup, FutexOnUnusableWordReturnsEfault) {
    void* none = Map(PROT_NONE);
    const timespec zero = {};
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_futex, none, FUTEX_WAIT_PRIVATE, 0, &zero, nullptr, 0));
    EXPECT_EQ(EFAULT, errno);
    uint32_t first = 0;
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_futex, &first, FUTEX_WAKE_OP_PRIVATE, 1, 1, none,
                          FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 0)));
    EXPECT_EQ(EFAULT, errno);
    munmap(none, page_);
}

std::atomic<pid_t> exiting_tid{0};

void* ExitWithReadOnlyTidAddress(void* tid_address) {
    syscall(SYS_set_tid_address, tid_address);
    exiting_tid.store(static_cast<pid_t>(syscall(SYS_gettid)));
    syscall(SYS_exit, 0);
    return nullptr;
}

TEST_F(UserAccessFixup, ThreadExitWithReadOnlyClearTidAddressKeepsProcessRunning) {
    // When a thread of a multi-threaded process exits, the kernel clears its
    // clear_child_tid word. Writing a read-only word faults and is fixed up;
    // the rest of the process must keep running.
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        alarm(20);
        auto* word = static_cast<uint32_t*>(
            mmap(nullptr, page_, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0));
        if (word == MAP_FAILED) {
            _exit(10);
        }
        *word = 7;
        if (mprotect(word, page_, PROT_READ) != 0) {
            _exit(11);
        }
        pthread_t thread;
        if (pthread_create(&thread, nullptr, ExitWithReadOnlyTidAddress, word) != 0) {
            _exit(12);
        }
        pid_t tid = 0;
        while ((tid = exiting_tid.load()) == 0) {
            sched_yield();
        }
        // Wait until the thread is gone.
        for (int i = 0; i < 10000; ++i) {
            if (syscall(SYS_tgkill, getpid(), tid, 0) != 0 && errno == ESRCH) {
                _exit(*word == 7 ? 0 : 13);
            }
            usleep(1000);
        }
        _exit(14);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status));
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
