use crate::arch::syscall::nr::SYS_PRLIMIT64;
use crate::syscall::table::FormattedSyscallParam;
use crate::syscall::table::Syscall;
use crate::{
    process::{
        resource::{RLimit64, RLimitID},
        ProcessManager, RawPid,
    },
    syscall::user_buffer::UserBuffer,
};
use alloc::vec::Vec;
use system_error::SystemError;

use crate::arch::interrupt::TrapFrame;
pub struct SysPrlimit64;

impl SysPrlimit64 {
    fn pid(args: &[usize]) -> RawPid {
        RawPid::new(args[0])
    }

    fn resource(args: &[usize]) -> usize {
        args[1]
    }

    fn new_limit(args: &[usize]) -> *const RLimit64 {
        args[2] as *const RLimit64
    }

    fn old_limit(args: &[usize]) -> *mut RLimit64 {
        args[3] as *mut RLimit64
    }
}

impl Syscall for SysPrlimit64 {
    fn num_args(&self) -> usize {
        4
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let pid = Self::pid(args);
        let resource = Self::resource(args);
        let new_limit = Self::new_limit(args);
        let old_limit = Self::old_limit(args);

        do_prlimit64(
            pid,
            resource,
            (!new_limit.is_null()).then_some(new_limit),
            (!old_limit.is_null()).then_some(old_limit),
        )
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("pid", format!("{:#x}", Self::pid(args).data())),
            FormattedSyscallParam::new("resource", format!("{:#x}", Self::resource(args))),
            FormattedSyscallParam::new(
                "new_limit",
                format!("{:#x}", Self::new_limit(args) as usize),
            ),
            FormattedSyscallParam::new(
                "old_limit",
                format!("{:#x}", Self::old_limit(args) as usize),
            ),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_PRLIMIT64, SysPrlimit64);

/// Read or update a resource limit, optionally returning its previous value.
/// Only prlimit64 treats null as omitted. Legacy calls pass their
/// mandatory buffer as Some even when its address is null.
pub(super) fn do_prlimit64(
    pid: RawPid,
    resource: usize,
    new_limit: Option<*const RLimit64>,
    old_limit: Option<*mut RLimit64>,
) -> Result<usize, SystemError> {
    // Linux copies the input before looking up the task or validating the resource.
    let new_value = if let Some(ptr) = new_limit {
        let reader =
            UserBuffer::new_protected(ptr.cast_mut(), core::mem::size_of::<RLimit64>(), true)?;
        Some(reader.read_one::<RLimit64>(0)?)
    } else {
        None
    };

    let target = if pid.data() == 0 {
        ProcessManager::current_pcb()
    } else {
        ProcessManager::find_task_by_vpid(pid).ok_or(SystemError::ESRCH)?
    };

    let resource = RLimitID::try_from(resource)?;
    let old_value = if let Some(value) = new_value {
        target.set_rlimit(resource, value)?
    } else {
        target.get_rlimit(resource)
    };

    // Even a range error on copyout must leave the serialized update in place.
    if let Some(ptr) = old_limit {
        let mut writer = UserBuffer::new_protected(ptr, core::mem::size_of::<RLimit64>(), true)?;
        writer.write_one(0, &old_value)?;
    }

    Ok(0)
}
