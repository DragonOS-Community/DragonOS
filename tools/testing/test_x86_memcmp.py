"""Check the native kernel byte comparator against unsigned byte ordering."""

from pathlib import Path
import platform
import subprocess
import tempfile
import unittest


@unittest.skipUnless(platform.machine() == "x86_64", "native x86_64 code")
class MemoryCompareTest(unittest.TestCase):
    def test_first_difference_and_page_boundary(self):
        source = Path(__file__).resolve().parents[2] / "kernel/src/arch/x86_64/asm/memory.S"
        probe = r"""
#include <assert.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

char X86_ERMS;
extern int __wrap_memcmp(const void *, const void *, size_t);

static unsigned char *end_of_page(void) {
    size_t page = sysconf(_SC_PAGESIZE);
    unsigned char *p = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(p != MAP_FAILED);
    assert(mprotect(p + page, page, PROT_NONE) == 0);
    return p + page;
}

int main(void) {
    unsigned char *a = end_of_page(), *b = end_of_page();
    for (size_t n = 0; n <= 65; ++n) {
        for (size_t pad = 0; pad < 8; ++pad) {
            unsigned char *x = a - n, *y = b - n - pad;
            if (n) {
                memset(x, 0x01, n);
                memset(y, 0x01, n);
            }
            assert(__wrap_memcmp(x, y, n) == 0);
            for (size_t i = 0; i < n; ++i) {
                y[i] = 0xff;
                if (i + 1 < n) y[i + 1] = 0;
                assert(__wrap_memcmp(x, y, n) == -254);
                assert(__wrap_memcmp(y, x, n) == 254);
                y[i] = 0x01;
                if (i + 1 < n) y[i + 1] = 0x01;
            }
        }
    }
}
"""
        with tempfile.TemporaryDirectory() as directory:
            exe = Path(directory) / "test-compare"
            subprocess.run(
                ["cc", "-O2", "-D__real_memcpy=memcpy", "-D__real_memset=memset",
                 str(source), "-x", "c", "-", "-o", str(exe)],
                input=probe, text=True, check=True,
            )
            subprocess.run([exe], check=True)


if __name__ == "__main__":
    unittest.main()
