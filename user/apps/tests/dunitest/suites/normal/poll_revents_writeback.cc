#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include <cstddef>
#include <cstdint>

namespace {

// poll() and ppoll() copy the results back by writing only the revents field
// of each struct pollfd. fd and events must keep the caller's values, an entry
// with a negative fd gets revents 0, and nothing around the array is touched.

constexpr int kEntries = 5;
constexpr uint64_t kGuard = 0x5aa55aa55aa55aa5ULL;
constexpr short kStale = 0x7a5a;

struct Frame {
    uint64_t before;
    struct pollfd fds[kEntries];
    uint64_t after;
};

class PollReventsWriteback : public ::testing::Test {
  protected:
    void SetUp() override {
        ASSERT_EQ(0, pipe(readable_));
        ASSERT_EQ(1, write(readable_[1], "x", 1));
        ASSERT_EQ(0, pipe(writable_));
        ASSERT_EQ(0, pipe(closed_));
        closed_fd_ = closed_[0];
        close(closed_[0]);
        close(closed_[1]);
    }

    void TearDown() override {
        close(readable_[0]);
        close(readable_[1]);
        close(writable_[0]);
        close(writable_[1]);
    }

    void Fill(Frame* frame) {
        frame->before = kGuard;
        frame->after = kGuard;
        frame->fds[0] = {readable_[0], POLLIN, kStale};
        frame->fds[1] = {writable_[1], POLLOUT, kStale};
        frame->fds[2] = {-1, POLLIN | POLLOUT, kStale};
        frame->fds[3] = {closed_fd_, POLLIN, kStale};
        // Empty pipe: asked for input only, nothing is ready.
        frame->fds[4] = {writable_[0], POLLIN | POLLPRI, kStale};
    }

    void Check(const Frame& frame) {
        EXPECT_EQ(kGuard, frame.before);
        EXPECT_EQ(kGuard, frame.after);

        const int expected_fd[kEntries] = {readable_[0], writable_[1], -1, closed_fd_, writable_[0]};
        const short expected_events[kEntries] = {POLLIN, POLLOUT, POLLIN | POLLOUT, POLLIN, POLLIN | POLLPRI};
        const short expected_revents[kEntries] = {POLLIN, POLLOUT, 0, POLLNVAL, 0};
        for (int i = 0; i < kEntries; ++i) {
            EXPECT_EQ(expected_fd[i], frame.fds[i].fd) << "entry " << i;
            EXPECT_EQ(expected_events[i], frame.fds[i].events) << "entry " << i;
            EXPECT_EQ(expected_revents[i], frame.fds[i].revents) << "entry " << i;
        }
    }

    int readable_[2] = {-1, -1};
    int writable_[2] = {-1, -1};
    int closed_[2] = {-1, -1};
    int closed_fd_ = -1;
};

static_assert(offsetof(struct pollfd, revents) == 6, "Linux struct pollfd layout");

TEST_F(PollReventsWriteback, PollWritesOnlyRevents) {
    Frame frame;
    Fill(&frame);
    EXPECT_EQ(3, poll(frame.fds, kEntries, 0));
    Check(frame);
}

TEST_F(PollReventsWriteback, PpollWritesOnlyRevents) {
    Frame frame;
    Fill(&frame);
    const timespec zero = {};
    sigset_t mask;
    sigemptyset(&mask);
    EXPECT_EQ(3, ppoll(frame.fds, kEntries, &zero, &mask));
    Check(frame);
}

TEST_F(PollReventsWriteback, TimeoutClearsStaleRevents) {
    // Nothing becomes ready: every revents is still written, with 0.
    Frame frame;
    Fill(&frame);
    frame.fds[0] = {writable_[0], POLLIN, kStale};
    frame.fds[1] = {writable_[0], POLLPRI, kStale};
    EXPECT_EQ(0, poll(frame.fds, 2, 10));
    EXPECT_EQ(kGuard, frame.before);
    for (int i = 0; i < 2; ++i) {
        EXPECT_EQ(writable_[0], frame.fds[i].fd);
        EXPECT_EQ(0, frame.fds[i].revents) << "entry " << i;
    }
    EXPECT_EQ(POLLIN, frame.fds[0].events);
    EXPECT_EQ(POLLPRI, frame.fds[1].events);
    // Entries after nfds are not touched.
    EXPECT_EQ(kStale, frame.fds[2].revents);
    EXPECT_EQ(kStale, frame.fds[4].revents);
}

TEST_F(PollReventsWriteback, ArrayEndingAtPageEnd) {
    // The last revents is the last two bytes of a page whose successor is
    // unmapped; writing past it would fault.
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    auto* base = static_cast<char*>(mmap(nullptr, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    ASSERT_EQ(0, munmap(base + page, page));
    auto* fds = reinterpret_cast<struct pollfd*>(base + page - 2 * sizeof(struct pollfd));
    fds[0] = {readable_[0], POLLIN, kStale};
    fds[1] = {writable_[1], POLLOUT, kStale};
    EXPECT_EQ(2, poll(fds, 2, 0));
    EXPECT_EQ(readable_[0], fds[0].fd);
    EXPECT_EQ(POLLIN, fds[0].revents);
    EXPECT_EQ(writable_[1], fds[1].fd);
    EXPECT_EQ(POLLOUT, fds[1].events);
    EXPECT_EQ(POLLOUT, fds[1].revents);
    munmap(base, page);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
