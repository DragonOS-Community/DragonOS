#pragma once

#include <stddef.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace {

#if defined(__x86_64__)
extern "C" {
extern const ptrdiff_t __rseq_offset __attribute__((weak));
extern const unsigned int __rseq_size __attribute__((weak));
}

struct alignas(32) RseqAbi {
    uint32_t cpu_id_start;
    uint32_t cpu_id;
    uint64_t rseq_cs;
    uint32_t flags;
    uint32_t node_id;
    uint32_t mm_cid;
    uint32_t padding;
};
constexpr uint32_t kRseqSignature = 0x53053053;

// Only call after fork: changing the test runner's libc registration would
// invalidate libc's own assumptions about its TLS region.
RseqAbi* RegisterPrivateRseq() {
    if (&__rseq_size != nullptr && &__rseq_offset != nullptr && __rseq_size != 0) {
        void* libc_rseq = static_cast<char*>(__builtin_thread_pointer()) + __rseq_offset;
        if (syscall(SYS_rseq, libc_rseq, sizeof(RseqAbi), 1, kRseqSignature) != 0) {
            return nullptr;
        }
    }
    void* page = mmap(nullptr, 4096, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED) return nullptr;
    auto* rseq = static_cast<RseqAbi*>(page);
    rseq->cpu_id_start = rseq->cpu_id = UINT32_MAX;
    if (syscall(SYS_rseq, rseq, sizeof(*rseq), 0, kRseqSignature) != 0) return nullptr;
    return rseq;
}
#endif

}  // namespace
