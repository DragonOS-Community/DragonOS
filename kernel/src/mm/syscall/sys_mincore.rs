use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_MINCORE;
use crate::arch::MMArch;
use crate::libs::align::page_align_up;
use crate::mm::allocator::page_frame::VirtPageFrame;
use crate::mm::ucontext::AddressSpace;
use crate::mm::{access_ok, MemoryManagementArch};
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_buffer::UserBuffer;
use system_error::SystemError;

use crate::mm::VirtAddr;
use alloc::vec::Vec;

pub struct SysMincoreHandle;

impl Syscall for SysMincoreHandle {
    fn num_args(&self) -> usize {
        3
    }

    /// ## mincore系统调用
    ///
    /// ## 参数
    ///
    /// - `start_vaddr`：起始地址(已经对齐到页)
    /// - `len`：需要遍历的长度
    /// - `vec`：用户空间的vec指针
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let start_vaddr = VirtAddr::new(Self::start_vaddr(args));
        let len = Self::len(args);
        let vec = Self::vec(args);
        // 未对齐返回 EINVAL，而不是触发 panic
        if !start_vaddr.check_aligned(MMArch::PAGE_SIZE) {
            return Err(SystemError::EINVAL);
        }

        if access_ok(start_vaddr, len).is_err() {
            return Err(SystemError::ENOMEM);
        }
        let page_count = page_align_up(len) >> MMArch::PAGE_SHIFT;
        // Only check the address range up front. A later fault must not
        // suppress a completed prefix or take priority over an unmapped input.
        access_ok(VirtAddr::new(vec), page_count).map_err(|_| SystemError::EFAULT)?;
        if page_count == 0 {
            return Ok(0);
        }
        // Publishing a result can fault in a later mapping of the query.
        // Preserve Linux's VMA-by-VMA order when the vector overlaps it.
        let single_vma =
            vec < start_vaddr.data() + page_align_up(len) && vec + page_count > start_vaddr.data();
        let mm = AddressSpace::current()?;
        let start_frame = VirtPageFrame::new(start_vaddr);
        let mut local = [0u8; 256];
        let mut large = Vec::new();
        // Early publication within a Linux batch could change the reported
        // residency of the output pages. Only overlapping queries need it.
        let residency = if single_vma && page_count > local.len() {
            let size = page_count.min(MMArch::PAGE_SIZE);
            large
                .try_reserve_exact(size)
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            large.resize(size, 0);
            large.as_mut_slice()
        } else {
            &mut local[..]
        };
        let mut offset = 0;
        while offset < page_count {
            let limit = (page_count - offset).min(residency.len());
            let count = mm.mincore_wait(
                start_frame.next_by(offset),
                &mut residency[..limit],
                single_vma,
            )?;
            let mut output = UserBuffer::new_protected((vec + offset) as *mut u8, count, true)?;
            if output.write_prefix_to_user(0, &residency[..count])? != count {
                return Err(SystemError::EFAULT);
            }
            offset += count;
        }
        return Ok(0);
    }

    /// Formats the syscall arguments for display/debugging purposes.
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("start_vaddr", format!("{:#x}", Self::start_vaddr(args))),
            FormattedSyscallParam::new("len", format!("{:#x}", Self::len(args))),
            FormattedSyscallParam::new("vec", format!("{:#x}", Self::vec(args))),
        ]
    }
}

impl SysMincoreHandle {
    /// Extracts the start_vaddr argument from syscall parameters.
    fn start_vaddr(args: &[usize]) -> usize {
        args[0]
    }
    /// Extracts the len argument from syscall parameters.
    fn len(args: &[usize]) -> usize {
        args[1]
    }
    /// Extracts the
    fn vec(args: &[usize]) -> usize {
        args[2]
    }
}

syscall_table_macros::declare_syscall!(SYS_MINCORE, SysMincoreHandle);
