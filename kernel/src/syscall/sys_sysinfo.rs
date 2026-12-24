use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_SYSINFO;
use crate::process::ProcessManager;
use crate::sched::loadavg;
use crate::syscall::table::FormattedSyscallParam;
use crate::syscall::table::Syscall;
use crate::syscall::user_buffer::UserBuffer;
use crate::time::uptime_secs;
use alloc::vec::Vec;
use system_error::SystemError;

/// Linux `SI_LOAD_SHIFT`: fixed-point shift used by `sysinfo.loads`.
const SI_LOAD_SHIFT: u32 = 16;

/// 系统信息结构体
/// 这里的Posix的意思指的是对齐Linux的面向用户态的结构体。避免内核态把他混淆使用。
/// 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/include/uapi/linux/sysinfo.h#8
#[derive(Debug, Default, Copy, Clone)]
#[repr(C)]
struct PosixSysInfo {
    uptime: u64,
    loads: [u64; 3],
    totalram: u64,
    freeram: u64,
    sharedram: u64,
    bufferram: u64,
    totalswap: u64,
    freeswap: u64,
    procs: u16,
    pad: u16,
    // Name the alignment holes so that they are copied to userspace as zeros.
    pad1: [u8; 4],
    totalhigh: u64,
    freehigh: u64,
    mem_unit: u32,
    pad2: [u8; 4],
}

const _: () = {
    assert!(core::mem::size_of::<PosixSysInfo>() == 112);
    assert!(core::mem::offset_of!(PosixSysInfo, totalhigh) == 88);
    assert!(core::mem::offset_of!(PosixSysInfo, mem_unit) == 104);
};

/// System call handler for the `sysinfo` syscall
///
/// This handler implements the `Syscall` trait to provide system information.
pub struct SysInfoHandle;

impl SysInfoHandle {
    /// Extracts the info pointer from syscall arguments
    fn info(args: &[usize]) -> *mut PosixSysInfo {
        args[0] as *mut PosixSysInfo
    }
}

impl Syscall for SysInfoHandle {
    /// Returns the number of arguments expected by the `sysinfo` syscall
    fn num_args(&self) -> usize {
        1
    }

    /// Handles the `sysinfo` system call
    ///
    /// Returns system information including uptime, memory statistics, and process count.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: Pointer to SysInfo struct (*mut SysInfo)
    /// * `_frame` - Trap frame (unused)
    ///
    /// # Returns
    /// * `Ok(0)` - Success
    /// * `Err(SystemError)` - Error code if operation fails
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let info = Self::info(args);
        do_sysinfo(info)
    }

    /// Formats the syscall parameters for display/debug purposes
    ///
    /// # Arguments
    /// * `args` - The raw syscall arguments
    ///
    /// # Returns
    /// Vector of formatted parameters with descriptive names
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![FormattedSyscallParam::new(
            "info",
            format!("{:#x}", Self::info(args) as usize),
        )]
    }
}

syscall_table_macros::declare_syscall!(SYS_SYSINFO, SysInfoHandle);

/// Internal implementation of the sysinfo operation
///
/// # Arguments
/// * `info` - Pointer to SysInfo struct to fill
///
/// # Returns
/// * `Ok(0)` - Success
/// * `Err(SystemError)` - Error code if operation fails
fn do_sysinfo(info: *mut PosixSysInfo) -> Result<usize, SystemError> {
    let mut writer = UserBuffer::new_protected(info, core::mem::size_of::<PosixSysInfo>(), true)?;
    let mut sysinfo = PosixSysInfo::default();

    let mem = crate::mm::balloon::managed_usage();

    sysinfo.uptime = uptime_secs();
    // Convert scheduler averages from FSHIFT fractional bits to the sysinfo ABI scale.
    sysinfo.loads = loadavg::get_avenrun(0, SI_LOAD_SHIFT - loadavg::FSHIFT);
    sysinfo.totalram = mem.total().bytes() as u64;
    // Linux reports buddy-allocator free pages here. Free object slots inside
    // resident slab pages are not free physical memory.
    sysinfo.freeram = mem.free().bytes() as u64;
    sysinfo.sharedram = 0;
    sysinfo.bufferram = 0;
    sysinfo.totalswap = 0;
    sysinfo.freeswap = 0;
    sysinfo.procs = ProcessManager::current_pidns().pid_allocated() as u16;
    sysinfo.pad = 0;
    sysinfo.totalhigh = 0;
    sysinfo.freehigh = 0;
    sysinfo.mem_unit = 1;

    writer.write_one(0, &sysinfo)?;

    Ok(0)
}
