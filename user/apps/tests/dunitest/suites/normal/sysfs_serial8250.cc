// The serial8250 platform device and its driver must be linked to each other
// and to the platform bus in sysfs.

#include <gtest/gtest.h>

#include <errno.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include <string>

namespace {

constexpr char kBus[] = "/sys/bus/platform";
constexpr char kDevice[] = "/sys/devices/platform/serial8250";
constexpr char kDriver[] = "/sys/bus/platform/drivers/serial8250";

std::string RealPath(const std::string& path) {
    char resolved[PATH_MAX];
    if (realpath(path.c_str(), resolved) == nullptr) {
        return path + ": " + strerror(errno);
    }
    return resolved;
}

bool IsDirectory(const char* path) {
    struct stat st = {};
    return lstat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

}  // namespace

TEST(SysfsSerial8250, DeviceAndDriverAreRegistered) {
    EXPECT_TRUE(IsDirectory(kBus));
    EXPECT_TRUE(IsDirectory(kDevice));
    EXPECT_TRUE(IsDirectory(kDriver));
}

TEST(SysfsSerial8250, DeviceLinksToBusAndDriver) {
    const std::string device = kDevice;
    EXPECT_EQ(RealPath(device + "/subsystem"), kBus);
    EXPECT_EQ(RealPath(device + "/driver"), kDriver);
}

TEST(SysfsSerial8250, BusAndDriverLinkToDevice) {
    EXPECT_EQ(RealPath(std::string(kBus) + "/devices/serial8250"), kDevice);
    EXPECT_EQ(RealPath(std::string(kDriver) + "/serial8250"), kDevice);
}

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
