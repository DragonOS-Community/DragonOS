#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <unistd.h>

#include <sstream>
#include <string>
#include <vector>

namespace {

bool read_file(const char* path, std::string* out) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return false;
    }

    out->clear();
    char buf[1024];
    ssize_t n = 0;
    while ((n = read(fd, buf, sizeof(buf))) > 0) {
        out->append(buf, static_cast<size_t>(n));
    }

    const int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return n >= 0;
}

std::vector<std::string> split_whitespace(const std::string& input) {
    std::istringstream stream(input);
    std::vector<std::string> out;
    std::string token;
    while (stream >> token) {
        out.push_back(token);
    }
    return out;
}

std::vector<std::string> kernel_param_tokens(const std::string& cmdline) {
    std::vector<std::string> out;
    for (const std::string& token : split_whitespace(cmdline)) {
        if (token == "--") {
            break;
        }
        out.push_back(token);
    }
    return out;
}

std::vector<std::string> init_arg_tokens_from_kernel_cmdline(const std::string& cmdline) {
    std::vector<std::string> out;
    bool after_double_dash = false;
    for (const std::string& token : split_whitespace(cmdline)) {
        if (after_double_dash) {
            out.push_back(token);
            continue;
        }
        if (token == "--") {
            after_double_dash = true;
        }
    }
    return out;
}

std::vector<std::string> split_nul(const std::string& input) {
    std::vector<std::string> out;
    size_t start = 0;
    while (start < input.size()) {
        const size_t end = input.find('\0', start);
        const size_t len = (end == std::string::npos) ? input.size() - start : end - start;
        if (len != 0) {
            out.push_back(input.substr(start, len));
        }
        if (end == std::string::npos) {
            break;
        }
        start = end + 1;
    }
    return out;
}

bool contains_token(const std::vector<std::string>& tokens, const std::string& token) {
    for (const std::string& candidate : tokens) {
        if (candidate == token) {
            return true;
        }
    }
    return false;
}

bool has_prefix_token(const std::vector<std::string>& tokens, const std::string& prefix) {
    for (const std::string& candidate : tokens) {
        if (candidate.rfind(prefix, 0) == 0) {
            return true;
        }
    }
    return false;
}

bool has_init_parameter(const std::vector<std::string>& kernel_tokens) {
    return has_prefix_token(kernel_tokens, "init=");
}

}  // namespace

TEST(KernelCmdlineCompat, LinuxKnownBareParametersDoNotReachInitArgv) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    std::string init_cmdline;
    ASSERT_TRUE(read_file("/proc/1/cmdline", &init_cmdline))
        << "read /proc/1/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::vector<std::string> kernel_tokens = kernel_param_tokens(kernel_cmdline);
    const std::vector<std::string> init_argv = split_nul(init_cmdline);
    const std::vector<std::string> linux_bare_params = {
        "no_timer_check",
        "no-timer-check",
        "noreplace-smp",
        "noreplace_smp",
        "quiet",
    };

    bool saw_target_param = false;
    for (const std::string& param : linux_bare_params) {
        if (!contains_token(kernel_tokens, param)) {
            continue;
        }
        saw_target_param = true;
        EXPECT_FALSE(contains_token(init_argv, param))
            << param << " leaked into /proc/1/cmdline";
    }

    if (!saw_target_param) {
        GTEST_SKIP() << "kernel cmdline does not contain CubeSandbox Linux bare parameters";
    }
}

TEST(KernelCmdlineCompat, AgentDottedParametersStayOutOfInitArgv) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    std::string init_cmdline;
    ASSERT_TRUE(read_file("/proc/1/cmdline", &init_cmdline))
        << "read /proc/1/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::vector<std::string> kernel_tokens = kernel_param_tokens(kernel_cmdline);
    const std::vector<std::string> init_argv = split_nul(init_cmdline);
    const std::vector<std::string> agent_prefixes = {
        "agent.debug_console",
        "agent.debug_console_vport=",
        "agent.log=",
        "agent.log_vport=",
    };

    bool saw_agent_param = false;
    for (const std::string& prefix : agent_prefixes) {
        if (!has_prefix_token(kernel_tokens, prefix)) {
            continue;
        }
        saw_agent_param = true;
        EXPECT_FALSE(has_prefix_token(init_argv, prefix))
            << prefix << " leaked into /proc/1/cmdline";
    }

    if (!saw_agent_param) {
        GTEST_SKIP() << "kernel cmdline does not contain CubeSandbox agent dotted parameters";
    }
}

TEST(KernelCmdlineCompat, DoubleDashArgsDoNotRequireInitParameter) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::vector<std::string> kernel_tokens = kernel_param_tokens(kernel_cmdline);
    const std::vector<std::string> init_arg_tokens =
        init_arg_tokens_from_kernel_cmdline(kernel_cmdline);
    constexpr char kAfterDashMarker[] = "dragonos_after_dash_marker";

    if (!contains_token(init_arg_tokens, kAfterDashMarker)) {
        GTEST_SKIP() << "kernel cmdline does not contain the after-dash marker";
    }
    if (has_init_parameter(kernel_tokens)) {
        GTEST_SKIP() << "kernel cmdline contains init=; this case validates default init";
    }

    std::string init_cmdline;
    ASSERT_TRUE(read_file("/proc/1/cmdline", &init_cmdline))
        << "read /proc/1/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";
    const std::vector<std::string> init_argv = split_nul(init_cmdline);

    EXPECT_TRUE(contains_token(init_argv, kAfterDashMarker))
        << kAfterDashMarker << " did not reach init argv";
}

TEST(KernelCmdlineCompat, InitParameterClearsEarlierUnknownBareArgs) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::vector<std::string> kernel_tokens = kernel_param_tokens(kernel_cmdline);
    constexpr char kPreInitMarker[] = "dragonos_pre_init_marker";

    if (!contains_token(kernel_tokens, kPreInitMarker)) {
        GTEST_SKIP() << "kernel cmdline does not contain the pre-init marker";
    }
    if (!has_init_parameter(kernel_tokens)) {
        GTEST_SKIP() << "kernel cmdline does not contain init=";
    }

    std::string init_cmdline;
    ASSERT_TRUE(read_file("/proc/1/cmdline", &init_cmdline))
        << "read /proc/1/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";
    const std::vector<std::string> init_argv = split_nul(init_cmdline);

    EXPECT_FALSE(contains_token(init_argv, kPreInitMarker))
        << kPreInitMarker << " leaked into init argv before init= cleanup";
}

TEST(KernelCmdlineCompat, DoubleDashArgsSurviveInitParameterCleanup) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::vector<std::string> init_arg_tokens =
        init_arg_tokens_from_kernel_cmdline(kernel_cmdline);
    constexpr char kAfterDashMarker[] = "dragonos_after_dash_marker";

    if (!contains_token(init_arg_tokens, kAfterDashMarker)) {
        GTEST_SKIP() << "kernel cmdline does not contain the after-dash marker";
    }

    std::string init_cmdline;
    ASSERT_TRUE(read_file("/proc/1/cmdline", &init_cmdline))
        << "read /proc/1/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";
    const std::vector<std::string> init_argv = split_nul(init_cmdline);

    EXPECT_TRUE(contains_token(init_argv, kAfterDashMarker))
        << kAfterDashMarker << " was removed while handling init=";
}

// A parameter given on the command line must reach the code that reads it.
TEST(KernelCmdlineCompat, ClocksourceParameterSelectsClocksource) {
    std::string kernel_cmdline;
    ASSERT_TRUE(read_file("/proc/cmdline", &kernel_cmdline))
        << "read /proc/cmdline failed: errno=" << errno << " (" << strerror(errno) << ")";

    const std::string prefix = "clocksource=";
    std::string wanted;
    for (const std::string& token : kernel_param_tokens(kernel_cmdline)) {
        if (token.rfind(prefix, 0) == 0) {
            wanted = token.substr(prefix.size());
            break;
        }
    }
    // The clocksource watchdog replaces a source that drifts, as jiffies may.
    if (wanted.empty() || wanted == "jiffies") {
        GTEST_SKIP() << "kernel cmdline does not name a stable clocksource";
    }

    const std::string dir = "/sys/devices/system/clocksource/clocksource0/";
    std::string available;
    std::string current;
    ASSERT_TRUE(read_file((dir + "available_clocksource").c_str(), &available));
    ASSERT_TRUE(read_file((dir + "current_clocksource").c_str(), &current));
    if (!contains_token(split_whitespace(available), wanted)) {
        GTEST_SKIP() << wanted << " is not an available clocksource: " << available;
    }

    EXPECT_EQ(split_whitespace(current), std::vector<std::string>{wanted});
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
