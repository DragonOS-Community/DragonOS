#include <gtest/gtest.h>
#include <sys/syscall.h>

#include <atomic>
#include <chrono>
#include <future>
#include <string>
#include <thread>
#include <vector>

#include "fuse_gtest_common.h"

namespace {
using namespace std::chrono_literals;
constexpr uint32_t kParallelDirops = 1u << 18;

enum class DirectoryRequest { Lookup, Readdir, Readdirplus };

void check_directory_requests(bool parallel, DirectoryRequest operation) {
    const bool second_lookup = operation == DirectoryRequest::Lookup;
    const bool plus = operation == DirectoryRequest::Readdirplus;
    char directory[] = "/tmp/fuse_dirops_XXXXXX";
    ASSERT_NE(nullptr, mkdtemp(directory));
    int fd = open("/dev/fuse", O_RDWR | O_NONBLOCK);
    if (fd < 0) {
        int error = errno;
        rmdir(directory);
        FAIL() << "open /dev/fuse: " << strerror(error);
    }
    std::string options = "fd=" + std::to_string(fd) + ",rootmode=040755,user_id=0,group_id=0";
    if (mount("none", directory, "fuse", 0, options.c_str()) < 0) {
        int error = errno;
        close(fd);
        rmdir(directory);
        FAIL() << "mount FUSE: " << strerror(error);
    }

    fuse_daemon_args args{};
    args.fd = fd;
    volatile int initialized = 0;
    args.init_done = &initialized;
    args.init_out_flags_override = FUSE_INIT_EXT | FUSE_MAX_PAGES |
        (parallel ? kParallelDirops : 0) | (plus ? FUSE_DO_READDIRPLUS : 0);
    simplefs_init(&args.fs);
    std::promise<uint64_t> lookup_id;
    std::promise<uint32_t> second_request;
    auto held = lookup_id.get_future();
    auto observed = second_request.get_future();
    std::atomic<bool> stop{false};
    std::thread daemon([&] {
        std::vector<unsigned char> buf(FUSE_TEST_BUF_SIZE);
        bool recorded = false;
        while (!stop.load()) {
            pollfd pfd{fd, POLLIN, 0};
            int ready = poll(&pfd, 1, 50);
            if (ready == 0 || (ready < 0 && errno == EINTR)) continue;
            if (ready < 0) break;
            ssize_t n = read(fd, buf.data(), buf.size());
            if (n < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            if (n <= 0) break;
            auto* header = reinterpret_cast<fuse_in_header*>(buf.data());
            if (header->opcode == FUSE_LOOKUP &&
                strcmp(reinterpret_cast<const char*>(header + 1), "held") == 0) {
                lookup_id.set_value(header->unique);
                continue;
            }
            const bool requested_lookup = header->opcode == FUSE_LOOKUP &&
                strcmp(reinterpret_cast<const char*>(header + 1), "other") == 0;
            const bool requested_readdir =
                header->opcode == FUSE_READDIR || header->opcode == FUSE_READDIRPLUS;
            if (!recorded && (second_lookup ? requested_lookup : requested_readdir)) {
                second_request.set_value(header->opcode);
                recorded = true;
            }
            fuse_handle_one(&args, buf.data(), n);
            if (header->opcode == FUSE_DESTROY) break;
        }
    });

    int dir = open(directory, O_RDONLY | O_DIRECTORY);
    EXPECT_GE(dir, 0);
    std::future<int> lookup;
    std::future<long> reader;
    if (dir >= 0) {
        lookup = std::async(std::launch::async, [dir] {
            struct stat st{};
            return fstatat(dir, "held", &st, 0) < 0 ? errno : 0;
        });
        if (held.wait_for(5s) == std::future_status::ready) {
            uint64_t unique = held.get();
            std::promise<void> starting;
            auto started = starting.get_future();
            reader = std::async(std::launch::async,
                [dir, second_lookup, start = std::move(starting)]() mutable -> long {
                    start.set_value();
                    if (second_lookup) {
                        struct stat st{};
                        return fstatat(dir, "other", &st, 0) < 0 ? errno : 0;
                    }
                    char entries[4096];
                    return syscall(SYS_getdents64, dir, entries, sizeof(entries));
                });
            started.wait();
            EXPECT_EQ(parallel, observed.wait_for(parallel ? 5s : 300ms) == std::future_status::ready);
            EXPECT_EQ(0, fuse_write_reply(fd, unique, -ENOENT, nullptr, 0));
            EXPECT_EQ(std::future_status::ready, reader.wait_for(5s));
        } else {
            ADD_FAILURE() << "LOOKUP did not reach the daemon";
        }
        EXPECT_EQ(std::future_status::ready, lookup.wait_for(5s));
    }

    bool clients_done = (!lookup.valid() || lookup.wait_for(0s) == std::future_status::ready) &&
                        (!reader.valid() || reader.wait_for(0s) == std::future_status::ready);
    if (clients_done) {
        if (dir >= 0) close(dir);
        EXPECT_EQ(0, umount2(directory, MNT_DETACH));
    }

    // Stop device reads before closing the last FUSE handle. This also
    // aborts pending client requests on timeout or a failed daemon reply.
    stop.store(true);
    daemon.join();
    close(fd);
    if (lookup.valid()) { EXPECT_EQ(ENOENT, lookup.get()); }
    if (reader.valid()) {
        const long result = reader.get();
        if (second_lookup) {
            EXPECT_EQ(ENOENT, result);
        } else {
            EXPECT_GT(result, 0);
        }
        if (observed.wait_for(0s) == std::future_status::ready) {
            const uint32_t opcode = second_lookup ? FUSE_LOOKUP :
                (plus ? FUSE_READDIRPLUS : FUSE_READDIR);
            EXPECT_EQ(opcode, observed.get());
        } else {
            ADD_FAILURE() << "second operation completed without a daemon request";
        }
    }
    if (!clients_done) {
        if (dir >= 0) close(dir);
        EXPECT_EQ(0, umount2(directory, MNT_DETACH));
    }
    EXPECT_EQ(0, rmdir(directory));
}

TEST(FuseDirectoryRequests, LookupSerializesReaddir) { check_directory_requests(false, DirectoryRequest::Readdir); }
TEST(FuseDirectoryRequests, LookupSerializesReaddirplus) { check_directory_requests(false, DirectoryRequest::Readdirplus); }
TEST(FuseDirectoryRequests, ParallelReaddir) { check_directory_requests(true, DirectoryRequest::Readdir); }
TEST(FuseDirectoryRequests, ParallelReaddirplus) { check_directory_requests(true, DirectoryRequest::Readdirplus); }
TEST(FuseDirectoryRequests, SerializedDistinctLookups) {
    check_directory_requests(false, DirectoryRequest::Lookup);
}
TEST(FuseDirectoryRequests, ParallelDistinctLookups) {
    check_directory_requests(true, DirectoryRequest::Lookup);
}
}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
