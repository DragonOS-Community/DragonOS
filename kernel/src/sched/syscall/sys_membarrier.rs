//! Linux `membarrier(2)` system call (`kernel/sched/membarrier.c`).

use alloc::vec::Vec;
use system_error::SystemError;

use crate::{
    arch::{
        interrupt::{ipi::membarrier_sync, TrapFrame},
        syscall::nr::SYS_MEMBARRIER,
    },
    mm::ucontext::AddressSpace,
    syscall::table::{FormattedSyscallParam, Syscall},
};

// Linux <uapi/linux/membarrier.h> commands.
const MEMBARRIER_CMD_QUERY: i32 = 0;
const MEMBARRIER_CMD_GLOBAL: i32 = 1 << 0;
const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
const MEMBARRIER_CMD_GET_REGISTRATIONS: i32 = 1 << 9;

const MEMBARRIER_CMD_BITMASK: usize = (MEMBARRIER_CMD_GLOBAL
    | MEMBARRIER_CMD_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_GET_REGISTRATIONS) as usize;

pub struct SysMembarrier;

impl Syscall for SysMembarrier {
    fn num_args(&self) -> usize {
        3
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let cmd = args[0] as i32;
        let flags = args[1] as u32;

        // Only MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ (not yet advertised) accepts flags.
        if flags != 0 {
            return Err(SystemError::EINVAL);
        }

        match cmd {
            MEMBARRIER_CMD_QUERY => Ok(MEMBARRIER_CMD_BITMASK),
            MEMBARRIER_CMD_GET_REGISTRATIONS => {
                Ok(AddressSpace::current()?.membarrier_state() as usize)
            }
            MEMBARRIER_CMD_GLOBAL | MEMBARRIER_CMD_GLOBAL_EXPEDITED => {
                // Cover a superset of the registered targets without caching
                // mm registration state on every scheduler context switch.
                membarrier_sync();
                Ok(0)
            }
            MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
            | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED => {
                // Snapshot the mm and release the PCB's irqsave guard before
                // taking the broadcast mutex. Only completed registrations are visible.
                let mm = AddressSpace::current()?;
                let bit = cmd as u8;
                if mm.membarrier_state() & bit == 0 {
                    if mm.user_count() > 1 {
                        membarrier_sync();
                    }
                    mm.register_membarrier_state(bit);
                }
                Ok(0)
            }
            MEMBARRIER_CMD_PRIVATE_EXPEDITED => {
                let mm = AddressSpace::current()?;
                if mm.membarrier_state() & MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED as u8 == 0 {
                    return Err(SystemError::EPERM);
                }
                // CLONE_VM increments the count before making the child runnable.
                if mm.user_count() > 1 {
                    membarrier_sync();
                }
                Ok(0)
            }
            _ => Err(SystemError::EINVAL),
        }
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("cmd", format!("{:#x}", args[0] as i32)),
            FormattedSyscallParam::new("flags", format!("{:#x}", args[1] as u32)),
            FormattedSyscallParam::new("cpu_id", format!("{}", args[2] as i32)),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_MEMBARRIER, SysMembarrier);
