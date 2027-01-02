//! System call handler for the get_mempolicy system call.

use crate::arch::{interrupt::TrapFrame, syscall::nr::SYS_GET_MEMPOLICY, MMArch};
use crate::mm::{ucontext::AddressSpace, MemoryManagementArch, VirtAddr, VirtRegion};
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use alloc::vec::Vec;
use core::mem::size_of;
use system_error::SystemError;

use crate::syscall::user_buffer::UserBuffer;

const MPOL_F_NODE: usize = 1;
const MPOL_F_ADDR: usize = 2;
const MPOL_F_MEMS_ALLOWED: usize = 4;

/// ## get_mempolicy系统调用
///
/// 获取进程的NUMA内存策略
///
/// ## 参数
///
/// - `policy`: 用于返回内存策略模式的用户空间指针
/// - `nmask`: 用于返回节点掩码的用户空间指针  
/// - `maxnode`: nmask指向的位图中的最大节点数
/// - `addr`: 要查询策略的内存地址（当flags包含MPOL_F_ADDR时使用）
/// - `flags`: 控制行为的标志位
///
/// ## 返回值
///
/// 成功时返回0，失败时返回错误码
pub struct SysGetMempolicy;

impl Syscall for SysGetMempolicy {
    /// Returns the number of arguments this syscall takes.
    fn num_args(&self) -> usize {
        5
    }

    /// Handles the get_mempolicy system call.
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let policy_ptr = VirtAddr::new(Self::policy(args));
        let nmask_ptr = VirtAddr::new(Self::nmask(args));
        let maxnode = Self::maxnode(args);
        let addr = VirtAddr::new(Self::addr(args));
        let flags = Self::flags(args);

        if !nmask_ptr.is_null() && maxnode == 0 {
            return Err(SystemError::EINVAL);
        }
        if flags & !(MPOL_F_NODE | MPOL_F_ADDR | MPOL_F_MEMS_ALLOWED) != 0 {
            return Err(SystemError::EINVAL);
        }

        let allowed = flags == MPOL_F_MEMS_ALLOWED;
        if !allowed {
            if flags & MPOL_F_MEMS_ALLOWED != 0 {
                return Err(SystemError::EINVAL);
            }
            if flags & MPOL_F_ADDR != 0 {
                Self::check_mapping(addr)?;
            } else if !addr.is_null() || flags & MPOL_F_NODE != 0 {
                // Without an address, a node query requires interleave policy.
                return Err(SystemError::EINVAL);
            }
        }

        // In a single-node guest, both MPOL_DEFAULT and node zero are 0.
        // Linux also initializes the policy output for MPOL_F_MEMS_ALLOWED.
        if !policy_ptr.is_null() {
            UserBuffer::new_protected(policy_ptr.as_ptr::<i32>(), size_of::<i32>(), true)?
                .write_one(0, &0i32)?;
        }
        if !nmask_ptr.is_null() {
            Self::write_mask(nmask_ptr, maxnode, u64::from(allowed))?;
        }
        Ok(0)
    }

    /// Formats the syscall arguments for display/debugging purposes.
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("policy", format!("{:#x}", Self::policy(args))),
            FormattedSyscallParam::new("nmask", format!("{:#x}", Self::nmask(args))),
            FormattedSyscallParam::new("maxnode", format!("{}", Self::maxnode(args))),
            FormattedSyscallParam::new("addr", format!("{:#x}", Self::addr(args))),
            FormattedSyscallParam::new("flags", format!("{:#x}", Self::flags(args))),
        ]
    }
}

impl SysGetMempolicy {
    fn policy(args: &[usize]) -> usize {
        args[0]
    }
    fn nmask(args: &[usize]) -> usize {
        args[1]
    }
    fn maxnode(args: &[usize]) -> usize {
        args[2]
    }
    fn addr(args: &[usize]) -> usize {
        args[3]
    }
    fn flags(args: &[usize]) -> usize {
        args[4]
    }

    fn check_mapping(addr: VirtAddr) -> Result<(), SystemError> {
        let current_as = AddressSpace::current()?;
        let page = VirtAddr::new(addr.data() & !MMArch::PAGE_OFFSET_MASK);
        let as_guard =
            current_as.read_guard_no_reservation_conflict(VirtRegion::new(page, MMArch::PAGE_SIZE));

        if as_guard.mappings.contains(addr).is_none() {
            return Err(SystemError::EFAULT);
        }
        Ok(())
    }

    fn write_mask(addr: VirtAddr, maxnode: usize, mask: u64) -> Result<(), SystemError> {
        // Linux copy_nodes_to_user rounds maxnode - 1 up to a 64-bit word.
        let bytes = (maxnode - 1).div_ceil(64) * size_of::<u64>();
        if bytes == 0 {
            return Ok(());
        }
        if bytes > MMArch::PAGE_SIZE {
            return Err(SystemError::EINVAL);
        }
        let mut out = UserBuffer::new_protected(addr.as_ptr::<u64>(), bytes, true)?;
        // Clear the unused words before publishing the first word.
        out.clear_range(size_of::<u64>(), bytes - size_of::<u64>())?;
        out.write_one(0, &mask)
    }
}

syscall_table_macros::declare_syscall!(SYS_GET_MEMPOLICY, SysGetMempolicy);
