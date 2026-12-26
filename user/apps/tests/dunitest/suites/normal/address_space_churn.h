#pragma once

#include <gtest/gtest.h>

#include <atomic>
#include <cerrno>
#include <cstring>
#include <sys/mman.h>
#include <thread>

namespace dunitest {

// Each invocation owns its worker, including when a fatal assertion returns
// early or GoogleTest repeats the test in the same process.
class AddressSpaceChurn {
  public:
    AddressSpaceChurn() : worker_(&AddressSpaceChurn::Run, this) {}

    ~AddressSpaceChurn() {
        stop_.store(true, std::memory_order_relaxed);
        worker_.join();
        EXPECT_TRUE(worked_) << "No address-space churn during this invocation";
    }

  private:
    void Run() {
        constexpr size_t kSize = 64 << 20;
        while (!stop_.load(std::memory_order_relaxed)) {
            auto* area = static_cast<char*>(mmap(nullptr, kSize, PROT_READ | PROT_WRITE,
                                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
            ASSERT_NE(MAP_FAILED, area) << strerror(errno);
            for (size_t offset = 0; offset < kSize; offset += 4096) {
                area[offset] = 1;
            }
            ASSERT_EQ(0, munmap(area, kSize)) << strerror(errno);
            worked_ = true;
        }
    }

    std::atomic<bool> stop_{false};
    bool worked_ = false;  // Only read after join.
    std::thread worker_;
};

}  // namespace dunitest
