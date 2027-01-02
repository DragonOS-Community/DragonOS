#include <gtest/gtest.h>

#include <errno.h>
#include <linux/securebits.h>
#include <pthread.h>
#include <sys/ptrace.h>
#include <vector>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sched.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <string.h>
#include <sys/wait.h>

#include "cap_common.h"

#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif

#ifndef CLONE_NEWPID
#define CLONE_NEWPID 0x20000000
#endif

template <typename T>
static T* bad_user_ptr(uintptr_t addr) {
    return reinterpret_cast<T*>(addr);
}

static void expect_capset_eperm_after_drop(uint64_t next_effective, uint64_t next_permitted,
                                           uint64_t next_inheritable) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        cap_user_data_t zero[2];
        fill_caps_v3(0, 0, 0, zero);
        int drop_errno = capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, zero);
        if (drop_errno != 0) {
            _exit(2);
        }

        cap_user_data_t next[2];
        fill_caps_v3(next_effective, next_permitted, next_inheritable, next);
        int set_errno = capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, next);
        _exit(set_errno == EPERM ? 0 : 3);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

static void signal_child_and_expect_success(int pipe_fd, pid_t child) {
    const char done = 'x';
    EXPECT_EQ(1, write(pipe_fd, &done, 1));
    close(pipe_fd);

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(CapGet, CurrentPidVersionV1V2V3) {
    cap_user_data_t data_v1[_LINUX_CAPABILITY_U32S_1] = {};
    EXPECT_EQ(0, capget_errno(_LINUX_CAPABILITY_VERSION_1, 0, data_v1));

    cap_user_data_t data_v2[_LINUX_CAPABILITY_U32S_2] = {};
    EXPECT_EQ(0, capget_errno(_LINUX_CAPABILITY_VERSION_2, 0, data_v2));

    cap_user_data_t data_v3[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(0, capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, data_v3));
}

TEST(CapGet, InvalidVersionProbe) {
    cap_user_header_t hdr = {.version = 0xDEADBEEFu, .pid = 0};
    int ret = syscall(SYS_capget, &hdr, nullptr);
    EXPECT_EQ(0, ret) << "errno=" << errno << " (" << strerror(errno) << ")";
    EXPECT_EQ(_LINUX_CAPABILITY_VERSION_3, hdr.version);
}

TEST(CapGet, InvalidVersionWritebackPreservesChildCowHeader) {
    void* mapping = mmap(nullptr, getpagesize(), PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, mapping) << "mmap failed: errno=" << errno << " (" << strerror(errno)
                                   << ")";
    auto* hdr = static_cast<cap_user_header_t*>(mapping);
    hdr->version = 0xDEADBEEFu;
    hdr->pid = 0;

    int sync_pipe[2];
    ASSERT_EQ(0, pipe(sync_pipe));

    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        close(sync_pipe[1]);
        char done = 0;
        if (read(sync_pipe[0], &done, 1) != 1) {
            _exit(2);
        }
        close(sync_pipe[0]);
        _exit(hdr->version == 0xDEADBEEFu ? 0 : 3);
    }

    close(sync_pipe[0]);
    errno = 0;
    int ret = syscall(SYS_capget, hdr, nullptr);
    int saved_errno = errno;

    EXPECT_EQ(0, ret) << "errno=" << saved_errno << " (" << strerror(saved_errno) << ")";
    EXPECT_EQ(_LINUX_CAPABILITY_VERSION_3, hdr->version);
    signal_child_and_expect_success(sync_pipe[1], child);
    munmap(mapping, getpagesize());
}

TEST(CapGet, InvalidVersionWithData) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(EINVAL, capget_errno(0xCAFEBABEu, 0, data));
}

TEST(CapGet, NegativePid) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(EINVAL, capget_errno(_LINUX_CAPABILITY_VERSION_3, -1, data));
}

TEST(CapGet, NullDataptrWithValidVersion) {
    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
    errno = 0;
    int ret = syscall(SYS_capget, &hdr, nullptr);
    EXPECT_EQ(0, ret) << "errno=" << errno << " (" << strerror(errno) << ")";
}

TEST(CapGet, NullDataptrReturnsBeforePidRead) {
    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = -1};
    errno = 0;
    int ret = syscall(SYS_capget, &hdr, nullptr);
    EXPECT_EQ(0, ret) << "errno=" << errno << " (" << strerror(errno) << ")";
}

TEST(CapGet, InvalidUserPointersReturnEfault) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};

    errno = 0;
    int ret = syscall(SYS_capget, bad_user_ptr<cap_user_header_t>(0xdeadbeef), data);
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EFAULT, errno);

    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
    errno = 0;
    ret = syscall(SYS_capget, &hdr, bad_user_ptr<cap_user_data_t>(0xcafebabe));
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EFAULT, errno);
}

TEST(CapGet, PidNotExist) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(ESRCH, capget_errno(_LINUX_CAPABILITY_VERSION_3, 999999, data));
}

TEST(CapGet, NonZeroPidReturnsTargetCred) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";

    if (child == 0) {
        cap_user_data_t zeros[2];
        fill_caps_v3(0, 0, 0, zeros);
        cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
        if (syscall(SYS_capset, &hdr, zeros) != 0) {
            _exit(1);
        }
        sleep(2);
        _exit(0);
    }

    sleep(1);
    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = child};
    cap_user_data_t data[2] = {};
    ASSERT_EQ(0, syscall(SYS_capget, &hdr, data))
        << "capget(pid=" << child << ") failed: errno=" << errno << " (" << strerror(errno)
        << ")";

    EXPECT_EQ(0u, data[0].effective);
    EXPECT_EQ(0u, data[0].permitted);
    EXPECT_EQ(0u, data[0].inheritable);
    EXPECT_EQ(0u, data[1].effective);
    EXPECT_EQ(0u, data[1].permitted);
    EXPECT_EQ(0u, data[1].inheritable);

    int status = 0;
    EXPECT_EQ(child, waitpid(child, &status, 0));
}

TEST(CapGet, NonZeroPidBasicSuccess) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";

    if (child == 0) {
        _exit(0);
    }

    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = child};
    cap_user_data_t data[2] = {};
    EXPECT_EQ(0, syscall(SYS_capget, &hdr, data))
        << "capget(pid=" << child << ") failed: errno=" << errno << " (" << strerror(errno)
        << ")";

    int status = 0;
    EXPECT_EQ(child, waitpid(child, &status, 0));
}

TEST(CapGet, DataWritePreservesChildCowPage) {
    void* mapping = mmap(nullptr, getpagesize(), PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, mapping) << "mmap failed: errno=" << errno << " (" << strerror(errno)
                                   << ")";
    auto* data = static_cast<cap_user_data_t*>(mapping);
    const cap_user_data_t sentinel[2] = {
        {.effective = 0xA5A5A5A5u, .permitted = 0x5A5A5A5Au, .inheritable = 0x13579BDFu},
        {.effective = 0x2468ACE0u, .permitted = 0x11223344u, .inheritable = 0x55667788u},
    };
    memcpy(data, sentinel, sizeof(sentinel));

    int sync_pipe[2];
    ASSERT_EQ(0, pipe(sync_pipe));

    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        close(sync_pipe[1]);
        char done = 0;
        if (read(sync_pipe[0], &done, 1) != 1) {
            _exit(2);
        }
        close(sync_pipe[0]);
        _exit(memcmp(data, sentinel, sizeof(sentinel)) == 0 ? 0 : 3);
    }

    close(sync_pipe[0]);
    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
    errno = 0;
    int ret = syscall(SYS_capget, &hdr, data);
    int saved_errno = errno;

    EXPECT_EQ(0, ret) << "errno=" << saved_errno << " (" << strerror(saved_errno) << ")";
    EXPECT_NE(0, memcmp(data, sentinel, sizeof(sentinel)));
    signal_child_and_expect_success(sync_pipe[1], child);
    munmap(mapping, getpagesize());
}

TEST(CapSet, EffectiveMustBeSubsetOfPermitted) {
    cap_user_data_t data[2];
    fill_caps_v3(0x1ull, 0x0ull, 0x0ull, data);
    EXPECT_EQ(EPERM, capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, data));
}

TEST(CapSet, VersionPaths) {
    // capset changes the caller's credentials permanently. Keep later tests
    // independent of this version-compatibility check.
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
    cap_user_data_t data_v1[_LINUX_CAPABILITY_U32S_1] = {};
    if (capset_errno(_LINUX_CAPABILITY_VERSION_1, 0, data_v1) != 0) _exit(1);

    cap_user_data_t data_v2[_LINUX_CAPABILITY_U32S_2] = {};
    if (capset_errno(_LINUX_CAPABILITY_VERSION_2, 0, data_v2) != 0) _exit(2);

    cap_user_data_t data_v3[_LINUX_CAPABILITY_U32S_3] = {};
    _exit(capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, data_v3) == 0 ? 0 : 3);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(CapSet, InvalidVersionWithData) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(EINVAL, capset_errno(0xCAFEBABEu, 0, data));
}

TEST(CapSet, InvalidVersionWritesBackKernelVersion) {
    cap_user_header_t hdr = {.version = 0xCAFEBABEu, .pid = 0};
    errno = 0;
    int ret = syscall(SYS_capset, &hdr, bad_user_ptr<cap_user_data_t>(0xcafebabe));
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(_LINUX_CAPABILITY_VERSION_3, hdr.version);
}

TEST(CapSet, InvalidVersionWritebackPreservesChildCowHeader) {
    void* mapping = mmap(nullptr, getpagesize(), PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, mapping) << "mmap failed: errno=" << errno << " (" << strerror(errno)
                                   << ")";
    auto* hdr = static_cast<cap_user_header_t*>(mapping);
    hdr->version = 0xCAFEBABEu;
    hdr->pid = 0;

    int sync_pipe[2];
    ASSERT_EQ(0, pipe(sync_pipe));

    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        close(sync_pipe[1]);
        char done = 0;
        if (read(sync_pipe[0], &done, 1) != 1) {
            _exit(2);
        }
        close(sync_pipe[0]);
        _exit(hdr->version == 0xCAFEBABEu ? 0 : 3);
    }

    close(sync_pipe[0]);
    errno = 0;
    int ret = syscall(SYS_capset, hdr, bad_user_ptr<cap_user_data_t>(0xcafebabe));
    int saved_errno = errno;

    EXPECT_EQ(-1, ret);
    EXPECT_EQ(EINVAL, saved_errno);
    EXPECT_EQ(_LINUX_CAPABILITY_VERSION_3, hdr->version);
    signal_child_and_expect_success(sync_pipe[1], child);
    munmap(mapping, getpagesize());
}

TEST(CapSet, InvalidUserPointersReturnEfault) {
    errno = 0;
    int ret = syscall(SYS_capset, nullptr, nullptr);
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EFAULT, errno);

    errno = 0;
    ret = syscall(SYS_capset, bad_user_ptr<cap_user_header_t>(0xdeadbeef),
                  bad_user_ptr<cap_user_data_t>(0xcafebabe));
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EFAULT, errno);

    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
    errno = 0;
    ret = syscall(SYS_capset, &hdr, bad_user_ptr<cap_user_data_t>(0xcafebabe));
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EFAULT, errno);
}

TEST(CapSet, NegativePid) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(EPERM, capset_errno(_LINUX_CAPABILITY_VERSION_3, -1, data));
}

TEST(CapSet, NonCurrentPid) {
    cap_user_data_t data[_LINUX_CAPABILITY_U32S_3] = {};
    EXPECT_EQ(EPERM, capset_errno(_LINUX_CAPABILITY_VERSION_3, 999999, data));
}

TEST(CapSet, NonCurrentPidReturnsEpermBeforeDataRead) {
    cap_user_header_t hdr = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 999999};
    errno = 0;
    int ret = syscall(SYS_capset, &hdr, bad_user_ptr<cap_user_data_t>(0xcafebabe));
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EPERM, errno);
}

TEST(CapSet, PidNamespaceUsesCallerVpid) {
    pid_t outer = fork();
    ASSERT_GE(outer, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (outer == 0) {
        if (unshare(CLONE_NEWPID) != 0) {
            if (errno != EPERM || unshare(CLONE_NEWUSER | CLONE_NEWPID) != 0) {
                _exit((errno == EPERM || errno == EACCES) ? 77 : 2);
            }
        }

        int pid_pipe[2];
        if (pipe(pid_pipe) != 0) {
            _exit(3);
        }

        pid_t init_child = fork();
        if (init_child < 0) {
            _exit(4);
        }
        if (init_child == 0) {
            close(pid_pipe[1]);
            pid_t outer_pid = 0;
            if (read(pid_pipe[0], &outer_pid, sizeof(outer_pid)) !=
                static_cast<ssize_t>(sizeof(outer_pid))) {
                _exit(10);
            }
            close(pid_pipe[0]);

            const pid_t self_vpid = getpid();
            if (self_vpid != 1 || outer_pid <= 1) {
                _exit(11);
            }

            cap_user_data_t current[2] = {};
            if (capget_errno(_LINUX_CAPABILITY_VERSION_3, self_vpid, current) != 0) {
                _exit(12);
            }

            // Outer-namespace PID must be rejected with EPERM inside a child PID namespace.
            if (capset_errno(_LINUX_CAPABILITY_VERSION_3, outer_pid, current) != EPERM) {
                _exit(13);
            }

            // Caller's own virtual PID (1) must be accepted.
            cap_user_data_t zero[2];
            fill_caps_v3(0, 0, 0, zero);
            if (capset_errno(_LINUX_CAPABILITY_VERSION_3, self_vpid, zero) != 0) {
                _exit(14);
            }

            cap_user_data_t after[2] = {};
            if (capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, after) != 0 ||
                cap_effective_u64(after) != 0 || cap_permitted_u64(after) != 0 ||
                cap_inheritable_u64(after) != 0) {
                _exit(15);
            }

            // A non-init child in the same PID namespace must match its own vpid, not PID 1.
            pid_t grandchild = fork();
            if (grandchild < 0) {
                _exit(16);
            }
            if (grandchild == 0) {
                const pid_t gc_vpid = getpid();
                if (gc_vpid <= 1) {
                    _exit(20);
                }
                if (capset_errno(_LINUX_CAPABILITY_VERSION_3, 1, zero) != EPERM) {
                    _exit(21);
                }
                if (capset_errno(_LINUX_CAPABILITY_VERSION_3, gc_vpid, zero) != 0) {
                    _exit(22);
                }
                _exit(0);
            }

            int gc_status = 0;
            if (waitpid(grandchild, &gc_status, 0) != grandchild || !WIFEXITED(gc_status) ||
                WEXITSTATUS(gc_status) != 0) {
                _exit(17);
            }
            _exit(0);
        }

        close(pid_pipe[0]);
        if (write(pid_pipe[1], &init_child, sizeof(init_child)) !=
            static_cast<ssize_t>(sizeof(init_child))) {
            _exit(5);
        }
        close(pid_pipe[1]);

        int child_status = 0;
        if (waitpid(init_child, &child_status, 0) != init_child || !WIFEXITED(child_status)) {
            _exit(6);
        }
        _exit(WEXITSTATUS(child_status));
    }

    int status = 0;
    ASSERT_EQ(outer, waitpid(outer, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "status=" << status;
    if (WEXITSTATUS(status) == 77) {
        GTEST_SKIP() << "CLONE_NEWPID unavailable";
    }
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(CapSet, ThreadUsesCallerTidNotTgid) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        struct ThreadResult {
            int code;
        } result = {1};

        pthread_t worker;
        auto fn = [](void* arg) -> void* {
            auto* res = static_cast<ThreadResult*>(arg);
            const pid_t tgid = getpid();
            const pid_t tid = static_cast<pid_t>(syscall(SYS_gettid));
            if (tid <= 0 || tid == tgid) {
                res->code = 2;
                return nullptr;
            }
            cap_user_data_t zero[2];
            fill_caps_v3(0, 0, 0, zero);
            if (capset_errno(_LINUX_CAPABILITY_VERSION_3, tgid, zero) != EPERM) {
                res->code = 3;
                return nullptr;
            }
            if (capset_errno(_LINUX_CAPABILITY_VERSION_3, tid, zero) != 0) {
                res->code = 4;
                return nullptr;
            }
            res->code = 0;
            return nullptr;
        };

        if (pthread_create(&worker, nullptr, fn, &result) != 0) {
            _exit(5);
        }
        if (pthread_join(worker, nullptr) != 0) {
            _exit(6);
        }
        _exit(result.code);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(CapSet, PermittedNotIncrease) {
    // 子进程先降权到 pP=0，再尝试提升 pP(bit0)，应触发 EPERM
    expect_capset_eperm_after_drop(0, 1, 0);
}

TEST(CapSet, InheritableBounds) {
    // 子进程先降权到 pI=0,pP=0，再尝试提升 pI(bit0)，应触发 EPERM
    expect_capset_eperm_after_drop(0, 0, 1);
}

static uint64_t current_permitted_caps() {
    cap_user_data_t data[2] = {};
    int err = capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, data);
    if (err != 0) {
        return 0;
    }
    return cap_permitted_u64(data);
}

TEST(PrctlKeepCaps, GetOptionNumberLinuxCompatible) {
    errno = 0;
    long ret = syscall(SYS_prctl, 7, 0, 0, 0, 0);
    ASSERT_NE(-1, ret) << "prctl(PR_GET_KEEPCAPS=7) failed: errno=" << errno << " ("
                       << strerror(errno) << ")";
    EXPECT_TRUE(ret == 0 || ret == 1) << "unexpected PR_GET_KEEPCAPS value: " << ret;
}

TEST(PrctlKeepCaps, SetRejectsInvalidValue) {
    errno = 0;
    long ret = syscall(SYS_prctl, PR_SET_KEEPCAPS, 2, 0, 0, 0);
    ASSERT_EQ(-1, ret);
    EXPECT_EQ(EINVAL, errno);
}

TEST(PrctlKeepCaps, SetuidDropWithoutKeepCapsClearsPermitted) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        // 仅在 root 场景验证；非 root 环境下跳过（退出码 0）。
        if (geteuid() != 0) {
            _exit(0);
        }

        if (syscall(SYS_prctl, PR_SET_KEEPCAPS, 0, 0, 0, 0) != 0) {
            _exit(2);
        }

        if (setuid(1000) != 0) {
            _exit(3);
        }

        uint64_t p = current_permitted_caps();
        _exit(p == 0 ? 0 : 4);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(PrctlKeepCaps, SetuidDropWithKeepCapsRetainsPermitted) {
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";
    if (child == 0) {
        // 仅在 root 场景验证；非 root 环境下跳过（退出码 0）。
        if (geteuid() != 0) {
            _exit(0);
        }

        if (syscall(SYS_prctl, PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0) {
            _exit(2);
        }

        cap_user_data_t before[2] = {};
        int before_err = capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, before);
        if (before_err != 0) {
            _exit(6);
        }

        if (setuid(1000) != 0) {
            _exit(3);
        }

        cap_user_data_t data[2] = {};
        int err = capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, data);
        if (err != 0) {
            _exit(4);
        }

        uint64_t p_before = cap_permitted_u64(before);
        uint64_t p = cap_permitted_u64(data);
        uint64_t e = cap_effective_u64(data);
        // Linux 语义：keepcaps 保留 permitted；euid 0->non0 会清除 effective。
        _exit((p == p_before && e == 0) ? 0 : 5);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(PrctlKeepCaps, UserNamespaceInstallClearsKeepCaps) {
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (prctl(PR_SET_KEEPCAPS, 1) != 0) _exit(2);
        pid_t grandchild = fork();
        if (grandchild < 0) _exit(3);
        if (grandchild == 0) _exit(prctl(PR_GET_KEEPCAPS) == 1 ? 0 : 4);
        int status = 0;
        if (waitpid(grandchild, &status, 0) != grandchild || !WIFEXITED(status) ||
            WEXITSTATUS(status) != 0) _exit(5);
        errno = 0;
        execl("/does-not-exist-dkc015", "does-not-exist-dkc015", nullptr);
        if (errno != ENOENT || prctl(PR_GET_KEEPCAPS) != 1) _exit(8);
        if (unshare(CLONE_NEWUSER) != 0) _exit(6);
        _exit(prctl(PR_GET_KEEPCAPS) == 0 ? 0 : 7);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(PrctlKeepCaps, SuccessfulExecClearsKeepCaps) {
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (prctl(PR_SET_KEEPCAPS, 1) != 0) _exit(2);
        execl("/proc/self/exe", "capability_test", "--check-keepcaps-exec", nullptr);
        _exit(3);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

namespace {

constexpr int kChown = 0;
constexpr uint64_t kChownBit = 1ULL << kChown;
constexpr uint64_t kKillBit = 1ULL << 5;

int check_exec_caps(const char* scenario) {
    cap_user_data_t caps[2] = {};
    if (capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, caps) != 0) return 20;
    const int bits = prctl(PR_GET_SECUREBITS, 0, 0, 0, 0);
    if (bits < 0 || (bits & SECBIT_KEEP_CAPS) || !(bits & SECBIT_KEEP_CAPS_LOCKED)) return 21;
    const int ambient = prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, kChown, 0, 0);
    const auto permitted = cap_permitted_u64(caps);
    const auto effective = cap_effective_u64(caps);
    if (strcmp(scenario, "bounding") == 0) {
        return ((permitted | effective) & kChownBit) == 0 && ambient == 0 ? 0 : 22;
    }
    if (strcmp(scenario, "nnp") == 0) {
        if (prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1) return 23;
        return permitted == kKillBit && effective == kKillBit && ambient == 0 ? 0 : 24;
    }
    const bool nonroot = strcmp(scenario, "nonroot") == 0;
    if (geteuid() != (nonroot ? 1000u : 0u)) return 25;
    if (!nonroot && !(bits & SECBIT_NOROOT)) return 26;
    const bool raised = strcmp(scenario, "cleared") != 0;
    if (ambient != static_cast<int>(raised)) return 27;
    if (cap_inheritable_u64(caps) != kChownBit) return 28;
    const uint64_t expected = raised ? kChownBit : 0;
    return permitted == expected && effective == expected ? 0 : 29;
}

void run_exec_caps(const char* scenario) {
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        const bool bounding = strcmp(scenario, "bounding") == 0;
        const bool nnp = strcmp(scenario, "nnp") == 0;
        const bool nonroot = strcmp(scenario, "nonroot") == 0;
        int bits = SECBIT_KEEP_CAPS | SECBIT_KEEP_CAPS_LOCKED;
        if (nonroot) bits |= SECBIT_NO_SETUID_FIXUP;
        else if (!bounding && !nnp) bits |= SECBIT_NOROOT;
        if (prctl(PR_SET_SECUREBITS, bits, 0, 0, 0) != 0) _exit(1);
        if (prctl(PR_SET_KEEPCAPS, 0, 0, 0, 0) != -1 || errno != EPERM) _exit(2);
        if (prctl(PR_SET_SECUREBITS, bits & ~SECBIT_KEEP_CAPS_LOCKED, 0, 0, 0) != -1 ||
            errno != EPERM) _exit(3);
        if (prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) != 0) _exit(4);
        if (bounding && prctl(PR_CAPBSET_DROP, kChown, 0, 0, 0) != 0) _exit(5);
        if (nnp && prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) _exit(6);
        if (nonroot && setuid(1000) != 0) _exit(7);

        // The new image must derive its effective set, not reuse the old one.
        cap_user_data_t caps[2];
        const uint64_t retained = nnp ? kKillBit : kChownBit | kKillBit;
        fill_caps_v3(0, retained, (nnp || bounding) ? 0 : kChownBit, caps);
        if (capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, caps) != 0) _exit(8);
        if (nnp || bounding) {
            if (prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, kChown, 0, 0) != -1 ||
                errno != EPERM) _exit(9);
        } else {
            if (prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, kChown, 0, 0) != 0) _exit(10);
            if (strcmp(scenario, "cleared") == 0 &&
                prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, kChown, 0, 0) != 0) _exit(11);
        }
        const int before = prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, kChown, 0, 0);
        execl("/does-not-exist-ambient", "missing", nullptr);
        if (errno != ENOENT || prctl(PR_GET_SECUREBITS, 0, 0, 0, 0) != bits ||
            prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, kChown, 0, 0) != before) _exit(12);
        if (capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, caps) != 0 ||
            cap_permitted_u64(caps) != retained || cap_effective_u64(caps) != 0) _exit(13);
        execl("/proc/self/exe", "capability_test", "--check-exec-caps", scenario, nullptr);
        _exit(14);
    }
    int status = 0;
    ASSERT_EQ(waitpid(child, &status, 0), child);
    ASSERT_TRUE(WIFEXITED(status)) << status;
    EXPECT_EQ(WEXITSTATUS(status), 0);
}

TEST(PrctlSecurebits, OrdinaryExecUsesAmbientAndHonorsRestrictions) {
    if (getuid() != 0 || geteuid() != 0) GTEST_SKIP() << "requires root";
    const int original = prctl(PR_GET_SECUREBITS, 0, 0, 0, 0);
    ASSERT_GE(original, 0);
    for (const auto* scenario : {"nonroot", "noroot", "cleared", "nnp", "bounding"}) {
        SCOPED_TRACE(scenario);
        run_exec_caps(scenario);
        EXPECT_EQ(prctl(PR_GET_SECUREBITS, 0, 0, 0, 0), original);
    }
}

int exec_with_empty_caps(void* arg) {
    const auto* scenario = static_cast<const char*>(arg);
    cap_user_data_t caps[2] = {};
    if (capset_errno(_LINUX_CAPABILITY_VERSION_3, 0, caps) != 0) _exit(31);
    if (!strcmp(scenario, "traced") && ptrace(PTRACE_TRACEME, 0, nullptr, nullptr)) _exit(32);
    if (!strcmp(scenario, "sibling")) {
        pthread_t thread;
        if (pthread_create(&thread, nullptr, [](void*) -> void* {
            for (;;) pause();
        }, nullptr)) _exit(33);
    }
    execl("/proc/self/exe", "capability_test", "--check-exec-context", scenario, nullptr);
    _exit(34);
}

TEST(PrctlSecurebits, ExecDistinguishesExternalFsUsersAndTracerCredentials) {
    if (getuid() != 0 || geteuid() != 0 || prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 0 ||
        prctl(PR_GET_SECUREBITS, 0, 0, 0, 0) != 0 ||
        prctl(PR_CAPBSET_READ, kChown, 0, 0, 0) != 1) GTEST_SKIP() << "requires ordinary root";
    std::vector<char> stack(256 * 1024);
    for (const auto* scenario : {"private", "external", "sibling", "traced"}) {
        SCOPED_TRACE(scenario);
        const int flags = SIGCHLD | (!strcmp(scenario, "external") ? CLONE_FS : 0);
        const pid_t child = clone(exec_with_empty_caps, stack.data() + stack.size(), flags,
                                  const_cast<char*>(scenario));
        ASSERT_GT(child, 0);
        int status = 0;
        ASSERT_EQ(child, waitpid(child, &status, 0));
        if (WIFSTOPPED(status)) {
            EXPECT_EQ(SIGTRAP, WSTOPSIG(status));
            ASSERT_EQ(0, ptrace(PTRACE_CONT, child, nullptr, nullptr));
            ASSERT_EQ(child, waitpid(child, &status, 0));
        }
        EXPECT_EQ(0, status);
    }
}

TEST(PrctlSecurebits, AmbientRejectsInvalidArguments) {
    for (int operation : {PR_CAP_AMBIENT_IS_SET, PR_CAP_AMBIENT_RAISE,
                          PR_CAP_AMBIENT_LOWER, PR_CAP_AMBIENT_CLEAR_ALL}) {
        EXPECT_EQ(prctl(PR_CAP_AMBIENT, operation, 0, 1, 0), -1);
        EXPECT_EQ(errno, EINVAL);
    }
    EXPECT_EQ(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 1, 0, 0), -1);
    EXPECT_EQ(errno, EINVAL);
    EXPECT_EQ(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, 64, 0, 0), -1);
    EXPECT_EQ(errno, EINVAL);
}

}  // namespace

int main(int argc, char** argv) {
    if (argc == 3 && !strcmp(argv[1], "--check-exec-context")) {
        cap_user_data_t caps[2] = {};
        if (capget_errno(_LINUX_CAPABILITY_VERSION_3, 0, caps)) return 35;
        const bool restricted = !strcmp(argv[2], "external") || !strcmp(argv[2], "traced");
        if (restricted) return (cap_effective_u64(caps) | cap_permitted_u64(caps)) == 0 ? 0 : 36;
        return (cap_effective_u64(caps) & cap_permitted_u64(caps) & kChownBit) ? 0 : 37;
    }
    if (argc == 3 && strcmp(argv[1], "--check-exec-caps") == 0) {
        return check_exec_caps(argv[2]);
    }
    if (argc == 2 && strcmp(argv[1], "--check-keepcaps-exec") == 0) {
        return prctl(PR_GET_KEEPCAPS) == 0 ? 0 : 1;
    }
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
