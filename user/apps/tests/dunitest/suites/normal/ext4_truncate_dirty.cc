#define EXT4_TRUNCATE_MODE 0
#include "ext4_truncate_delalloc_test.h"

namespace {

TEST(Ext4TruncateDirty, QueuedWritebackRespectsNewEof) {
    Deadline deadline;
    dunitest::LoopExt4 fs;
    ASSERT_NO_FATAL_FAILURE(fs.SetUp());
    ASSERT_NO_FATAL_FAILURE(fs.Mount());
    const std::string path = fs.mount_point() + "/queued";
    FdGuard fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_GE(fd.Get(), 0);

    // Start replay without waiting for it. Alternate an edge inside a page
    // with complete removal so the next write also exercises file reuse.
    const std::vector<char> data(256 * 1024, 'x');
    constexpr off_t kEdge = 4099;
    for (int i = 0; i < 8; ++i) {
        const off_t end = i % 2 == 0 ? 0 : kEdge;
        ASSERT_EQ(0, ftruncate(fd.Get(), data.size()));
        ASSERT_EQ(static_cast<ssize_t>(data.size()),
                  pwrite(fd.Get(), data.data(), data.size(), 0));
        ASSERT_EQ(0, sync_file_range(fd.Get(), 0, data.size(), SYNC_FILE_RANGE_WRITE));
        ASSERT_EQ(0, ftruncate(fd.Get(), end)) << strerror(errno);
        ASSERT_EQ(0, fsync(fd.Get()));
        struct stat st = {};
        ASSERT_EQ(0, fstat(fd.Get(), &st));
        ASSERT_EQ(end, st.st_size);
    }

    // Verify the retained prefix on disk, then expose the first discarded byte.
    ASSERT_EQ(0, fd.Close());
    ASSERT_NO_FATAL_FAILURE(fs.Unmount());
    ASSERT_NO_FATAL_FAILURE(fs.Mount());
    fd.Reset(open(path.c_str(), O_RDWR));
    ASSERT_GE(fd.Get(), 0);
    ASSERT_EQ(0, ftruncate(fd.Get(), kEdge + 1));
    char edge[2] = {};
    ASSERT_EQ(2, pread(fd.Get(), edge, sizeof(edge), kEdge - 1));
    EXPECT_EQ('x', edge[0]);
    EXPECT_EQ(0, edge[1]);
}

} // namespace
