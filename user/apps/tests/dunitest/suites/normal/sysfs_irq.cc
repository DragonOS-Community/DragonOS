#include <gtest/gtest.h>

#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <string>
#include <thread>
#include <vector>

namespace {
std::vector<std::string> ListNames(const std::string& path) {
    std::vector<std::string> names;
    DIR* dir = opendir(path.c_str());
    if (!dir) {
        ADD_FAILURE() << path;
        return names;
    }
    while (auto* entry = readdir(dir)) {
        if (entry->d_name[0] != '.') names.emplace_back(entry->d_name);
    }
    closedir(dir);
    std::sort(names.begin(), names.end());
    return names;
}

TEST(SysfsIrq, AttributesSurviveConcurrentFirstLookup) {
    const std::string root = "/sys/kernel/irq";
    const auto irqs = ListNames(root);
    ASSERT_FALSE(irqs.empty());
    const auto dir = root + "/" + irqs.front();
    // Reading the attribute directory would instantiate the files first.
    pthread_barrier_t start;
    ASSERT_EQ(0, pthread_barrier_init(&start, nullptr, 2));
    const auto path = dir + "/type";
    struct stat first {}, second {};
    auto lookup = [&](struct stat* result) {
        pthread_barrier_wait(&start);
        int fd = open(path.c_str(), O_RDONLY | O_CLOEXEC);
        ASSERT_GE(fd, 0);
        EXPECT_EQ(0, fstat(fd, result));
        char buf[32];
        EXPECT_GT(read(fd, buf, sizeof(buf)), 0);
        EXPECT_EQ(0, close(fd));
    };
    std::thread reader(lookup, &first);
    lookup(&second);
    reader.join();
    EXPECT_EQ(0, pthread_barrier_destroy(&start));
    EXPECT_EQ(first.st_ino, second.st_ino);
    const auto names = ListNames(dir);
    for (const char* name : {"actions", "chip_name", "hwirq", "name", "type", "wakeup"}) {
        EXPECT_EQ(1, std::count(names.begin(), names.end(), name)) << name;
    }

    EXPECT_EQ(names, ListNames(dir));
}
}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
