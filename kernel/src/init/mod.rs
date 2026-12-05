use crate::libs::rwlock::RwLock;

use self::boot::BootParams;
pub mod boot;
pub mod cmdline;
pub mod cmdline_compat;
#[allow(clippy::module_inception)]
pub mod init;
pub mod initcall;
pub mod initial_kthread;
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
pub mod kexec;
#[allow(dead_code)]
pub mod version_info {
    include!(concat!(env!("OUT_DIR"), "/version_info.rs"));
}

#[cfg(feature = "initram")]
pub mod initram;

/// 启动参数
static BOOT_PARAMS: RwLock<BootParams> = RwLock::new(BootParams::new());

#[inline(always)]
pub fn boot_params() -> &'static RwLock<BootParams> {
    &BOOT_PARAMS
}

#[inline(never)]
fn init_intertrait() {
    intertrait::init_caster_map();
}

pub fn initramfs_enabled() -> bool {
    #[cfg(feature = "initram")]
    unsafe {
        self::initram::__INIT_ROOT_ENABLED
    }
    #[cfg(not(feature = "initram"))]
    false
}
