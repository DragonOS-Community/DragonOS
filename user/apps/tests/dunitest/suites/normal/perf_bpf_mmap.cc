// perf BPF-output mmap backing lifecycle and publication regression tests.

#include <gtest/gtest.h>

#include <errno.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <cstdint>
#include <cstring>
#include <string>

namespace {

class FdGuard {
  public:
    explicit FdGuard(int fd = -1) : fd_(fd) {}
    ~FdGuard() {
        if (fd_ >= 0) close(fd_);
    }
    int Get() const { return fd_; }

  private:
    int fd_;
};

std::string Error() {
    return std::to_string(errno) + " (" + std::strerror(errno) + ")";
}

int OpenBpfOutputEvent() {
    struct perf_event_attr attr {};
    attr.type = PERF_TYPE_SOFTWARE;
    attr.size = sizeof(attr);
    attr.config = PERF_COUNT_SW_BPF_OUTPUT;
    attr.sample_type = PERF_SAMPLE_RAW;
    return static_cast<int>(
        syscall(SYS_perf_event_open, &attr, -1, 0, -1, 0));
}

void* Map(int fd, size_t length) {
    return mmap(nullptr, length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
}

// Without a mapping there is no ring to read the state of.
TEST(PerfBpfMmap, PollBeforeMmapReportsHangup) {
    const size_t length = 2 * static_cast<size_t>(sysconf(_SC_PAGESIZE));
    FdGuard fd(OpenBpfOutputEvent());
    ASSERT_GE(fd.Get(), 0) << Error();

    struct pollfd event {fd.Get(), POLLIN, 0};
    ASSERT_EQ(poll(&event, 1, 0), 1) << Error();
    EXPECT_EQ(event.revents, POLLHUP);

    void* ring = Map(fd.Get(), length);
    ASSERT_NE(ring, MAP_FAILED) << Error();
    EXPECT_EQ(poll(&event, 1, 0), 0) << Error();
    EXPECT_EQ(event.revents, 0);
    FdGuard ep(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(ep.Get(), 0);
    epoll_event ready = {};
    ready.events = EPOLLIN;
    ASSERT_EQ(epoll_ctl(ep.Get(), EPOLL_CTL_ADD, fd.Get(), &ready), 0);
    EXPECT_EQ(epoll_wait(ep.Get(), &ready, 1, 0), 0);
    ASSERT_EQ(munmap(ring, length), 0) << Error();
    ASSERT_EQ(epoll_wait(ep.Get(), &ready, 1, 0), 1) << Error();
    EXPECT_NE(ready.events & EPOLLHUP, 0U);
    ASSERT_EQ(poll(&event, 1, 0), 1) << Error();
    EXPECT_EQ(event.revents, POLLHUP);
}

TEST(PerfBpfMmap, LastSplitMappingReleasesRingAndAllowsNewGeometry) {
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    FdGuard fd(OpenBpfOutputEvent());
    ASSERT_GE(fd.Get(), 0) << Error();
    auto* ring = static_cast<uint8_t*>(Map(fd.Get(), page * 3));
    ASSERT_NE(ring, MAP_FAILED) << Error();
    void* alias = Map(fd.Get(), page * 3);
    ASSERT_NE(alias, MAP_FAILED) << Error();
    ring[page * 2] = 42;
    ASSERT_EQ(munmap(ring + page, page), 0) << Error();
    ASSERT_EQ(munmap(alias, page * 3), 0) << Error();
    ASSERT_EQ(munmap(ring, page), 0) << Error();
    struct pollfd event {fd.Get(), POLLIN, 0};
    EXPECT_EQ(poll(&event, 1, 0), 0) << Error();
    EXPECT_EQ(ring[page * 2], 42);
    ASSERT_EQ(munmap(ring + page * 2, page), 0) << Error();
    ASSERT_EQ(poll(&event, 1, 0), 1) << Error();
    EXPECT_EQ(event.revents, POLLHUP);

    auto* next = static_cast<uint8_t*>(Map(fd.Get(), page * 5));
    ASSERT_NE(next, MAP_FAILED) << Error();
    EXPECT_EQ(next[page * 2], 0);
    EXPECT_EQ(poll(&event, 1, 0), 0) << Error();
    EXPECT_EQ(munmap(next, page * 5), 0) << Error();
}

TEST(PerfBpfMmap, ExplicitChildMappingKeepsRingUntilExit) {
    const size_t length = 2 * static_cast<size_t>(sysconf(_SC_PAGESIZE));
    FdGuard fd(OpenBpfOutputEvent());
    ASSERT_GE(fd.Get(), 0) << Error();
    auto* ring = static_cast<uint8_t*>(Map(fd.Get(), length));
    ASSERT_NE(ring, MAP_FAILED) << Error();
    ring[length - 1] = 42;
    int gate[2], ready[2];
    ASSERT_EQ(pipe(gate), 0);
    ASSERT_EQ(pipe(ready), 0);
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        close(gate[1]);
        close(ready[0]);
        unsigned char resident = 0;
        if (mincore(ring, length / 2, &resident) != -1 || errno != ENOMEM) _exit(1);
        auto* child_ring = static_cast<uint8_t*>(Map(fd.Get(), length));
        if (child_ring == MAP_FAILED) _exit(2);
        if (write(ready[1], "r", 1) != 1) _exit(3);
        char byte;
        if (read(gate[0], &byte, 1) != 0) _exit(4);
        _exit(child_ring[length - 1] == 42 ? 0 : 5);
    }
    close(gate[0]);
    close(ready[1]);
    char byte;
    EXPECT_EQ(read(ready[0], &byte, 1), 1);
    close(ready[0]);
    EXPECT_EQ(munmap(ring, length), 0) << Error();
    struct pollfd event {fd.Get(), POLLIN, 0};
    EXPECT_EQ(poll(&event, 1, 0), 0) << Error();
    close(gate[1]);
    int status = 0;
    ASSERT_EQ(waitpid(child, &status, 0), child);
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(WEXITSTATUS(status), 0);
    ASSERT_EQ(poll(&event, 1, 0), 1) << Error();
    EXPECT_EQ(event.revents, POLLHUP);
}

TEST(PerfBpfMmap, GeometrySharingAndFailedRequestIsolation) {
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    FdGuard fd(OpenBpfOutputEvent());
    ASSERT_GE(fd.Get(), 0) << Error();
    struct stat before {};
    ASSERT_EQ(fstat(fd.Get(), &before), 0) << Error();
    EXPECT_EQ(before.st_size, 0);

    // Four total pages means three data pages, which is not a power of two.
    errno = 0;
    EXPECT_EQ(Map(fd.Get(), page * 4), MAP_FAILED);
    EXPECT_EQ(errno, EINVAL) << Error();

    const size_t length = page * 3;  // metadata + two data pages
    auto* first = static_cast<uint8_t*>(Map(fd.Get(), length));
    ASSERT_NE(first, MAP_FAILED) << Error();
    auto* metadata = reinterpret_cast<perf_event_mmap_page*>(first);
    EXPECT_EQ(metadata->data_offset, page);
    EXPECT_EQ(metadata->data_size, page * 2);
    struct stat after {};
    ASSERT_EQ(fstat(fd.Get(), &after), 0) << Error();
    EXPECT_EQ(after.st_size, 0);

    auto* second = static_cast<uint8_t*>(Map(fd.Get(), length));
    ASSERT_NE(second, MAP_FAILED) << Error();
    first[page + 128] = 0x5a;
    EXPECT_EQ(second[page + 128], 0x5a);

    // A valid but different geometry must not replace the live backing.
    errno = 0;
    EXPECT_EQ(Map(fd.Get(), page * 5), MAP_FAILED);
    EXPECT_EQ(errno, EINVAL) << Error();
    EXPECT_EQ(metadata->data_offset, page);
    EXPECT_EQ(second[page + 128], 0x5a);

    EXPECT_EQ(munmap(second, length), 0) << Error();
    EXPECT_EQ(munmap(first, length), 0) << Error();
}

TEST(PerfBpfMmap, ConcurrentSameGeometryPublishesOneBacking) {
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const size_t length = page * 3;
    FdGuard fd(OpenBpfOutputEvent());
    ASSERT_GE(fd.Get(), 0) << Error();

    int start_pipe[2];
    int ready_pipe[2];
    ASSERT_EQ(pipe(start_pipe), 0) << Error();
    ASSERT_EQ(pipe(ready_pipe), 0) << Error();
    const pid_t child = fork();
    ASSERT_GE(child, 0) << Error();
    if (child == 0) {
        close(start_pipe[1]);
        close(ready_pipe[0]);
        char byte = 0;
        if (read(start_pipe[0], &byte, 1) != 1) _exit(2);
        void* mapping = Map(fd.Get(), length);
        if (mapping == MAP_FAILED) _exit(3);
        if (write(ready_pipe[1], "r", 1) != 1) _exit(4);
        if (read(start_pipe[0], &byte, 1) != 1) _exit(5);
        const auto* bytes = static_cast<volatile uint8_t*>(mapping);
        if (bytes[page + 256] != 0xa5) _exit(6);
        if (munmap(mapping, length) != 0) _exit(7);
        _exit(0);
    }

    close(start_pipe[0]);
    close(ready_pipe[1]);
    ASSERT_EQ(write(start_pipe[1], "s", 1), 1);
    void* parent_mapping = Map(fd.Get(), length);
    ASSERT_NE(parent_mapping, MAP_FAILED) << Error();
    char byte = 0;
    ASSERT_EQ(read(ready_pipe[0], &byte, 1), 1);
    static_cast<volatile uint8_t*>(parent_mapping)[page + 256] = 0xa5;
    ASSERT_EQ(write(start_pipe[1], "v", 1), 1);
    int status = 0;
    ASSERT_EQ(waitpid(child, &status, 0), child);
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(WEXITSTATUS(status), 0);
    EXPECT_EQ(munmap(parent_mapping, length), 0) << Error();
    close(start_pipe[1]);
    close(ready_pipe[0]);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
