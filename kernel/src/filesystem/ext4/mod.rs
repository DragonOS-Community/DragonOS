mod acl;
// 完全不考虑性能的实现
pub mod filesystem;
pub mod gendisk;
pub mod inode;

pub(super) mod journal;

// The portable ext4 library links these hooks only in the DragonOS kernel.
#[no_mangle]
extern "Rust" fn __dragonos_ext4_preempt_disable() {
    crate::process::ProcessManager::preempt_disable();
}

#[no_mangle]
extern "Rust" fn __dragonos_ext4_preempt_enable() {
    crate::process::ProcessManager::preempt_enable();
}

#[no_mangle]
extern "Rust" fn __dragonos_ext4_spin_wait(lock_addr: usize) {
    crate::libs::spinlock_hook::run(lock_addr);
}
