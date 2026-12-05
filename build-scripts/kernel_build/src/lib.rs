#[macro_use]
extern crate lazy_static;
extern crate cc;

mod cfiles;
mod constant;
mod kconfig;
mod utils;
mod version_gen;

fn pvm_enabled() -> bool {
    std::env::var_os("CARGO_FEATURE_PVM").is_some()
}

/// 运行构建
pub fn run() {
    use crate::utils::cargo_handler::{CargoHandler, TargetArch};

    assert!(
        !pvm_enabled() || CargoHandler::target_arch() == TargetArch::X86_64,
        "the pvm feature requires x86_64"
    );
    println!("cargo:rustc-link-search=src");

    crate::cfiles::CFilesBuilder::build();
    crate::kconfig::KConfigBuilder::build();
    crate::version_gen::generate_version();
}
