#include <gtest/gtest.h>

#include <dirent.h>
#include <unistd.h>

#include <cstdint>
#include <cstdlib>
#include <fstream>
#include <string>

namespace {

// Early page tables are used before userspace starts. Check the RAM map
// exported after boot without allocating a fraction of the guest's memory.
constexpr const char* kMemmapDir = "/sys/firmware/memmap";

bool ReadLine(const std::string& path, std::string* line) {
    std::ifstream in(path);
    return static_cast<bool>(std::getline(in, *line));
}

uint64_t MeminfoKiB(const char* key) {
    std::ifstream in("/proc/meminfo");
    std::string name;
    uint64_t value = 0;
    std::string unit;
    while (in >> name >> value) {
        std::getline(in, unit);
        if (name == std::string(key) + ":") {
            return value;
        }
    }
    return 0;
}

TEST(BootMemoryMap, FirmwareMapIsExportedIntact) {
    if (access(kMemmapDir, F_OK) != 0) {
        GTEST_SKIP() << kMemmapDir << " is not provided on this platform";
    }
    DIR* dir = opendir(kMemmapDir);
    ASSERT_NE(nullptr, dir);
    uint64_t ram = 0;
    while (dirent* entry = readdir(dir)) {
        if (entry->d_name[0] == '.') {
            continue;
        }
        const std::string base = std::string(kMemmapDir) + "/" + entry->d_name;
        std::string start, end, type;
        EXPECT_TRUE(ReadLine(base + "/type", &type)) << base;
        if (type != "System RAM") {
            continue;
        }
        EXPECT_TRUE(ReadLine(base + "/start", &start)) << base;
        EXPECT_TRUE(ReadLine(base + "/end", &end)) << base;
        const auto first = strtoull(start.c_str(), nullptr, 0);
        const auto last = strtoull(end.c_str(), nullptr, 0);
        EXPECT_LE(first, last) << base;
        ram += last - first + 1;
    }
    closedir(dir);
    const uint64_t total = MeminfoKiB("MemTotal") * 1024;
    EXPECT_GT(total, 0u);
    EXPECT_LE(total, ram);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
