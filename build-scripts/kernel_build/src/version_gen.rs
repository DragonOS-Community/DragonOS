use chrono::Utc;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, serde::Serialize)]
struct KernelBuildInfo {
    pub version: String,
    pub release: String,
    pub build_user: String,
    pub build_host: String,
    pub build_time: String,
    pub compiler_info: String,
    pub linker_info: String,
    pub git_commit: String,
    pub git_branch: String,
    pub config_flags: String,
}

pub(super) fn generate_version() {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo did not set OUT_DIR"));
    let version_file = out_dir.join("version_info.rs");

    let build_info = collect_build_info();

    let rust_code = generate_rust_code(&build_info);

    fs::write(&version_file, rust_code).expect("failed to write kernel version information");

    println!("cargo:rerun-if-changed=../");
    println!("cargo:rerun-if-env-changed=DRAGONOS_ACTUAL_BUILD");
}

fn collect_build_info() -> KernelBuildInfo {
    let release = "6.6.21-dragonos".to_string();

    // 检查是否需要更新构建计数
    let is_actual_build = env::var("DRAGONOS_ACTUAL_BUILD").map_or(false, |val| val.trim() == "1");

    // 读取并更新构建计数器
    let build_count = if is_actual_build {
        get_or_update_build_count()
    } else {
        get_build_count(false)
    };

    let build_time = Utc::now().format("%a %b %d %H:%M:%S UTC %Y").to_string();

    let build_user = env::var("USER").unwrap_or_else(|_| "dragonos".to_string());
    let build_host = env::var("HOSTNAME").unwrap_or_else(|_| {
        Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "localhost".to_string())
    });
    let kernel_version = env::var("CARGO_PKG_VERSION").unwrap_or("unknown".to_string());
    let version = format!(
        "#{}-dragonos-{} {}",
        build_count, kernel_version, build_time
    );
    let compiler_info = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.lines().next().unwrap_or("").to_string())
        .unwrap_or_else(|| "rustc (unknown)".to_string());
    let linker_info = Command::new(env::var("LD").unwrap_or_else(|_| "ld".to_string()))
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.lines().next().unwrap_or("").to_string())
        .unwrap_or_else(|| "ld (unknown)".to_string());
    let git_commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // 检查是否有未提交的更改
    let is_dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);

    // 如果有未提交的更改，添加-dirty后缀
    let git_commit = if is_dirty && !git_commit.is_empty() {
        format!("{}-dirty", git_commit)
    } else {
        git_commit
    };
    let git_branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let config_flags = env::var("CONFIG_FLAGS").unwrap_or_else(|_| "".to_string());

    KernelBuildInfo {
        version,
        release,
        build_user,
        build_host,
        build_time,
        compiler_info,
        linker_info,
        git_commit,
        git_branch,
        config_flags,
    }
}

fn generate_rust_code(build_info: &KernelBuildInfo) -> String {
    format!(
        r#"// Auto-generated version information file, do not modify
// Generated at: {}

#[derive(Debug, Clone, Copy)]
pub struct KernelBuildInfo {{
    pub version: &'static str,
    pub release: &'static str,
    pub build_user: &'static str,
    pub build_host: &'static str,
    pub build_time: &'static str,
    pub compiler_info: &'static str,
    pub linker_info: &'static str,
    pub git_commit: &'static str,
    pub git_branch: &'static str,
    pub config_flags: &'static str,
}}

pub static KERNEL_BUILD_INFO: KernelBuildInfo = KernelBuildInfo {{
    version: "{}",
    release: "{}",
    build_user: "{}",
    build_host: "{}",
    build_time: "{}",
    compiler_info: "{}",
    linker_info: "{}",
    git_commit: "{}",
    git_branch: "{}",
    config_flags: "{}",
}};

pub const fn get_kernel_build_info() -> &'static KernelBuildInfo {{
    &KERNEL_BUILD_INFO
}}
"#,
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
        build_info.version,
        build_info.release,
        build_info.build_user,
        build_info.build_host,
        build_info.build_time,
        build_info
            .compiler_info
            .replace('\\', "\\\\")
            .replace('\"', "\\\""),
        build_info
            .linker_info
            .replace('\\', "\\\\")
            .replace('\"', "\\\""),
        build_info.git_commit,
        build_info.git_branch,
        build_info.config_flags
    )
}

/// 获取构建计数器（可选择是否更新）
fn get_build_count(increment: bool) -> u32 {
    let mut file = if increment {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(".build_count")
            .expect("failed to open kernel build counter");
        file.lock().expect("failed to lock kernel build counter");
        file
    } else {
        let file = match File::open(".build_count") {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return 1,
            Err(error) => panic!("failed to open kernel build counter: {error}"),
        };
        file.lock_shared()
            .expect("failed to lock kernel build counter for reading");
        file
    };

    let mut content = String::new();
    file.read_to_string(&mut content)
        .expect("failed to read kernel build counter");
    let next_count = content.trim().parse::<u32>().unwrap_or(0) + 1;
    if increment {
        let value = next_count.to_string();
        file.rewind()
            .expect("failed to rewind kernel build counter");
        file.write_all(value.as_bytes())
            .expect("failed to write kernel build counter");
        file.set_len(value.len() as u64)
            .expect("failed to resize kernel build counter");
    }
    next_count
}

/// 获取或更新构建计数器
fn get_or_update_build_count() -> u32 {
    get_build_count(true)
}
