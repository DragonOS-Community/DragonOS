#include <gtest/gtest.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <pthread.h>
#include <sys/wait.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#if defined(__x86_64__)
#include <asm/prctl.h>

namespace {

constexpr size_t kPageSize = 4096;
constexpr size_t kChurnSize = 64 << 20;
constexpr int kRounds = 20000;

std::atomic<bool> g_stop_churn{false};

struct ParentFsState {
    unsigned long base;
    unsigned long selector_after_clone;
};

static_assert(offsetof(ParentFsState, selector_after_clone) == 8);

__attribute__((naked, noinline)) long CloneWithNonzeroFsSelector(const uint64_t*, ParentFsState*) {
    asm volatile("mov %rdi, %r8\n\t"
                 "mov %rsi, %r9\n\t"
                 "mov $0x2b, %eax\n\t"
                 "mov %ax, %fs\n\t"
                 "mov $0x80011, %edi\n\t"
                 "xor %esi, %esi\n\t"
                 "xor %edx, %edx\n\t"
                 "xor %r10d, %r10d\n\t"
                 "mov $56, %eax\n\t"
                 "syscall\n\t"
                 "test %rax, %rax\n\t"
                 "jz 1f\n\t"
                 "mov %rax, %r10\n\t"
                 "mov %fs, %dx\n\t"
                 "mov %dx, 8(%r9)\n\t"
                 "mov $158, %eax\n\t"
                 "mov $0x1002, %edi\n\t"
                 "mov (%r9), %rsi\n\t"
                 "syscall\n\t"
                 "test %rax, %rax\n\t"
                 "jnz 3f\n\t"
                 "mov %r10, %rax\n\t"
                 "ret\n\t"
                 "1: mov $11, %edi\n\t"
                 "mov %fs, %dx\n\t"
                 "test %dx, %dx\n\t"
                 "jnz 2f\n\t"
                 "mov $12, %edi\n\t"
                 "cmpq $0x12345678, %fs:0\n\t"
                 "jne 2f\n\t"
                 "xor %edi, %edi\n\t"
                 "2: mov $60, %eax\n\t"
                 "syscall\n\t"
                 "3: ud2");
}

TEST(ArchPrctlFault, CloneSetTlsClearsInheritedFsSelector) {
    ParentFsState parent = {};
    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_GET_FS, &parent.base));

    const uint64_t child_base = 0x12345678;
    const long child = CloneWithNonzeroFsSelector(&child_base, &parent);
    ASSERT_GT(child, 0) << "raw clone result";

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    EXPECT_EQ(0x2bUL, parent.selector_after_clone);
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status)) << "child FS selector (11) or base (12) is incorrect";

    unsigned long actual_base = 0;
    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_GET_FS, &actual_base));
    EXPECT_EQ(parent.base, actual_base);
}

TEST(ArchPrctlFault, UserGsBaseSurvivesSyscallsAndSleep) {
    unsigned long original = 0;
    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_GET_GS, &original));

    const unsigned long marker = 0x12345678UL;
    const auto base = reinterpret_cast<unsigned long>(&marker);
    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_SET_GS, base));

    for (int round = 0; round < 2; ++round) {
        unsigned long actual = 0;
        const long result = syscall(SYS_arch_prctl, ARCH_GET_GS, &actual);
        EXPECT_EQ(0, result);
        EXPECT_EQ(base, actual);
        if (result != 0 || actual != base) {
            break;
        }
        unsigned long value;
        asm volatile("movq %%gs:0, %0" : "=r"(value) : : "memory");
        EXPECT_EQ(marker, value);
        if (round == 0) {
            EXPECT_EQ(0, usleep(1000));
        }
    }

    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_SET_GS, original));
}

void* ChurnAddressSpace(void*) {
    while (!g_stop_churn.load()) {
        auto* area = static_cast<char*>(mmap(nullptr, kChurnSize, PROT_READ | PROT_WRITE,
                                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
        if (area == MAP_FAILED) {
            continue;
        }
        for (size_t offset = 0; offset < kChurnSize; offset += kPageSize) {
            area[offset] = 1;
        }
        munmap(area, kChurnSize);
    }
    return nullptr;
}

TEST(ArchPrctlFault, ResultStoreFaultsWhileAddressSpaceIsContended) {
    long expected = 0;
    ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_GET_FS, &expected));

    pthread_t churn;
    ASSERT_EQ(0, pthread_create(&churn, nullptr, ChurnAddressSpace, nullptr));

    for (int round = 0; round < kRounds; round++) {
        auto* result = static_cast<long*>(mmap(nullptr, kPageSize, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
        ASSERT_NE(MAP_FAILED, result);
        ASSERT_EQ(0, syscall(SYS_arch_prctl, ARCH_GET_FS, result));
        EXPECT_EQ(expected, *result);
        munmap(result, kPageSize);
    }

    g_stop_churn.store(true);
    pthread_join(churn, nullptr);
}

}  // namespace
#endif

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
