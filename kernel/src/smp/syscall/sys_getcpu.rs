//! SYS_GETCPU 系统调用实现
//!
//! 获取当前线程运行的 CPU 编号和 NUMA 节点编号。
//! DragonOS 不支持 NUMA，因此所有 CPU 返回节点 0。

use alloc::vec::Vec;
use system_error::SystemError;

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_GETCPU;
use crate::mm::VirtAddr;
use crate::smp::core::smp_get_processor_id;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::write_one_to_user_protected;

pub struct SysGetcpu;

impl Syscall for SysGetcpu {
    fn num_args(&self) -> usize {
        3
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let cpu = args[0];
        let node = args[1];
        // Linux attempts both optional stores in order, even if the first faults.
        // SAFETY: both outputs are initialized u32 values. The scalar helper
        // checks the user range and protects each copy with the exception table.
        let mut fault = false;
        unsafe {
            if cpu != 0 {
                let id = smp_get_processor_id().data();
                fault = write_one_to_user_protected(VirtAddr::new(cpu), &id).is_err();
            }
            if node != 0 {
                fault |= write_one_to_user_protected(VirtAddr::new(node), &0u32).is_err();
            }
        }
        if fault {
            return Err(SystemError::EFAULT);
        }
        Ok(0)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("cpu", format!("0x{:x}", args[0])),
            FormattedSyscallParam::new("node", format!("0x{:x}", args[1])),
            FormattedSyscallParam::new("cache", format!("0x{:x}", args[2])),
        ]
    }
}

// 注册系统调用
syscall_table_macros::declare_syscall!(SYS_GETCPU, SysGetcpu);
