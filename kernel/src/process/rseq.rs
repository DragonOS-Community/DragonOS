//! Restartable Sequences (rseq) 机制实现
//!
//! rseq 是一套用户态"可重启临界区"协议，允许用户态代码在进入一个短临界区时
//! 使用 per-CPU 数据结构进行高效操作。内核保证在返回用户态前对临界区进行修正。
//!
//! # 设计原则
//!
//! - **高内聚**: 所有 rseq 相关逻辑都封装在此模块中
//! - **低耦合**: 通过 trait 和清晰的接口与其他模块交互
//! - **类型安全**: 使用 newtype 模式封装用户空间地址和偏移量
//! - **错误处理**: 使用 Result 类型和专门的错误枚举
//!
//! 参考: Linux 6.6.21 kernel/rseq.c

#[cfg(feature = "sched_selftest")]
pub(crate) mod selftest;

use core::sync::atomic::{AtomicU32, Ordering};

use system_error::SystemError;

use crate::{
    libs::rwlock::RwLock,
    mm::VirtAddr,
    process::{CurrentTask, ProcessControlBlock, ProcessFlags, ProcessManager},
    smp::core::smp_get_processor_id,
};

// ============================================================================
// 常量定义
// ============================================================================

/// The original rseq structure size (including padding) is 32 bytes.
pub const ORIG_RSEQ_SIZE: u32 = 32;

/// rseq 结构的对齐要求
pub const RSEQ_ALIGN: u32 = 32;

/// CPU ID 未初始化状态
pub const RSEQ_CPU_ID_UNINITIALIZED: i32 = -1;

/// CPU ID 注册失败状态
#[allow(dead_code)]
pub const RSEQ_CPU_ID_REGISTRATION_FAILED: i32 = -2;

// ============================================================================
// 标志位定义
// ============================================================================

bitflags! {
    /// sys_rseq flags 参数
    pub struct RseqFlags: i32 {
        /// 反注册 rseq
        const UNREGISTER = 1 << 0;
    }

    /// rseq_cs 的 flags 字段（已废弃，但需要检测）
    pub struct RseqCsFlags: u32 {
        /// 抢占时不重启
        const NO_RESTART_ON_PREEMPT = 1 << 0;
        /// 信号递送时不重启
        const NO_RESTART_ON_SIGNAL = 1 << 1;
        /// 迁移时不重启
        const NO_RESTART_ON_MIGRATE = 1 << 2;
    }

    /// rseq 事件掩码（用于记录需要重启的事件）
    pub struct RseqEventMask: u32 {
        /// 抢占事件
        const PREEMPT = 1 << 0;
        /// 信号事件
        const SIGNAL = 1 << 1;
        /// 迁移事件
        const MIGRATE = 1 << 2;
    }
}

// ============================================================================
// 用户态 ABI 结构定义（与 Linux uapi 兼容）
// ============================================================================

/// 用户态 struct rseq 结构体的字段偏移量
mod rseq_offsets {
    pub const CPU_ID_START: usize = 0;
    pub const CPU_ID: usize = 4;
    pub const RSEQ_CS: usize = 8;
    pub const FLAGS: usize = 16;
    pub const NODE_ID: usize = 20;
    pub const MM_CID: usize = 24;
}

/// 用户态 struct rseq_cs（临界区描述符）
#[repr(C, align(32))]
#[derive(Debug, Clone, Copy, Default)]
pub struct RseqCs {
    /// 版本号，必须为 0
    pub version: u32,
    /// 标志位
    pub flags: u32,
    /// 临界区起始 IP
    pub start_ip: u64,
    /// 从 start_ip 开始的偏移量，表示临界区结束位置
    pub post_commit_offset: u64,
    /// 中止时跳转的地址
    pub abort_ip: u64,
}

impl RseqCs {
    /// 检查 IP 是否在此临界区内
    #[inline]
    pub fn contains_ip(&self, ip: u64) -> bool {
        // ip >= start_ip && ip < start_ip + post_commit_offset
        // 等价于：ip - start_ip < post_commit_offset（使用 wrapping_sub 避免溢出）
        ip.wrapping_sub(self.start_ip) < self.post_commit_offset
    }

    /// 验证临界区描述符的合法性
    pub fn validate(&self, user_end: usize) -> Result<(), RseqError> {
        // 版本必须为 0
        if self.version > 0 {
            return Err(RseqError::InvalidVersion);
        }

        // 地址必须在用户空间
        if self.start_ip as usize >= user_end
            || self.start_ip.saturating_add(self.post_commit_offset) as usize >= user_end
            || self.abort_ip as usize >= user_end
        {
            return Err(RseqError::InvalidAddress);
        }

        // 检查溢出
        if self.start_ip.checked_add(self.post_commit_offset).is_none() {
            return Err(RseqError::Overflow);
        }

        // 确保 abort_ip 不在临界区内
        let abort_offset = self.abort_ip.wrapping_sub(self.start_ip);
        if abort_offset < self.post_commit_offset {
            return Err(RseqError::AbortIpInCriticalSection);
        }

        Ok(())
    }
}

// ============================================================================
// rseq 错误类型
// ============================================================================

/// rseq 操作可能产生的错误
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RseqError {
    /// 无效的版本号
    InvalidVersion,
    /// 无效的地址
    InvalidAddress,
    /// 地址计算溢出
    Overflow,
    /// abort_ip 在临界区内
    AbortIpInCriticalSection,
    /// 签名不匹配
    SignatureMismatch,
    /// 无效的标志位
    InvalidFlags,
    /// 用户内存访问失败
    UserAccessFault,
    /// 已经注册
    AlreadyRegistered,
    /// 未注册
    NotRegistered,
    /// 参数不匹配
    ParameterMismatch,
}

impl From<RseqError> for SystemError {
    fn from(err: RseqError) -> Self {
        match err {
            RseqError::InvalidVersion
            | RseqError::InvalidAddress
            | RseqError::Overflow
            | RseqError::AbortIpInCriticalSection
            | RseqError::InvalidFlags
            | RseqError::ParameterMismatch => SystemError::EINVAL,
            RseqError::SignatureMismatch => SystemError::EPERM,
            RseqError::UserAccessFault => SystemError::EFAULT,
            RseqError::AlreadyRegistered => SystemError::EBUSY,
            RseqError::NotRegistered => SystemError::EINVAL,
        }
    }
}

// ============================================================================
// 用户空间内存访问辅助
// ============================================================================

/// 用户空间 rseq 结构的访问器
///
/// 封装对用户态 rseq 结构的读写操作，确保类型安全和错误处理
struct UserRseqAccess {
    base: VirtAddr,
}

impl UserRseqAccess {
    fn new(base: VirtAddr) -> Self {
        Self { base }
    }

    /// 读取 u32 值
    unsafe fn read_u32(&self, offset: usize) -> Result<u32, RseqError> {
        let mut bytes = [0u8; 4];
        crate::syscall::user_access::copy_from_user_protected(&mut bytes, self.base + offset)
            .map_err(|_| RseqError::UserAccessFault)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    /// 读取 u64 值
    unsafe fn read_u64(&self, offset: usize) -> Result<u64, RseqError> {
        let mut bytes = [0u8; 8];
        crate::syscall::user_access::copy_from_user_protected(&mut bytes, self.base + offset)
            .map_err(|_| RseqError::UserAccessFault)?;
        Ok(u64::from_ne_bytes(bytes))
    }

    unsafe fn write_scalar<const N: usize>(
        &self,
        offset: usize,
        bytes: [u8; N],
    ) -> Result<(), RseqError> {
        let address = self.base + offset;
        crate::syscall::user_access::copy_to_user_protected(address, &bytes)
            .map(|_| ())
            .or_else(|_| Self::retry_write(address, &bytes))
    }

    // The first store after fork can need a COW page. Exception fixup loses
    // the fault reason, so revalidate the mapping and fault it in outside
    // the registration lock. Only replay an idempotent scalar store.
    #[cold]
    fn retry_write<const N: usize>(address: VirtAddr, bytes: &[u8; N]) -> Result<(), RseqError> {
        use crate::arch::ipc::signal::Signal;
        use crate::mm::ucontext::AddressSpace;
        use crate::syscall::user_access::{PreparedUserWrite, UserWriteCommitError};

        let mm = AddressSpace::current().map_err(|_| RseqError::UserAccessFault)?;
        loop {
            let write =
                PreparedUserWrite::prepare(&mm, address).map_err(|_| RseqError::UserAccessFault)?;
            match write.write(bytes) {
                Ok(()) => return Ok(()),
                Err(UserWriteCommitError::System(_)) => return Err(RseqError::UserAccessFault),
                // A concurrent fork can write-protect the leaf again.
                Err(UserWriteCommitError::RefaultRequired) => drop(write),
            }
            if Signal::oom_fatal_signal_pending(&crate::process::ProcessManager::current_pcb()) {
                return Err(RseqError::UserAccessFault);
            }
            crate::sched::cond_resched();
        }
    }

    unsafe fn write_u32(&self, offset: usize, value: u32) -> Result<(), RseqError> {
        self.write_scalar(offset, value.to_ne_bytes())
    }

    unsafe fn write_u64(&self, offset: usize, value: u64) -> Result<(), RseqError> {
        self.write_scalar(offset, value.to_ne_bytes())
    }

    /// 读取 rseq_cs 指针并获取描述符
    unsafe fn read_rseq_cs(&self, sig: u32, user_end: usize) -> Result<Option<RseqCs>, RseqError> {
        let rseq_cs_ptr = self.read_u64(rseq_offsets::RSEQ_CS)?;

        // 如果为 0，表示不在临界区
        if rseq_cs_ptr == 0 {
            return Ok(None);
        }

        // 验证指针在用户空间
        if rseq_cs_ptr as usize >= user_end {
            return Err(RseqError::InvalidAddress);
        }

        // 读取 rseq_cs 结构
        let cs_access = UserRseqAccess::new(VirtAddr::new(rseq_cs_ptr as usize));
        let rseq_cs = RseqCs {
            version: cs_access.read_u32(0)?,
            flags: cs_access.read_u32(4)?,
            start_ip: cs_access.read_u64(8)?,
            post_commit_offset: cs_access.read_u64(16)?,
            abort_ip: cs_access.read_u64(24)?,
        };

        // 验证描述符
        rseq_cs.validate(user_end)?;

        // 验证签名
        if rseq_cs.abort_ip < 4 {
            return Err(RseqError::InvalidAddress);
        }
        let sig_addr = VirtAddr::new((rseq_cs.abort_ip - 4) as usize);
        let mut sig_bytes = [0u8; 4];
        crate::syscall::user_access::copy_from_user_protected(&mut sig_bytes, sig_addr)
            .map_err(|_| RseqError::UserAccessFault)?;
        let read_sig = u32::from_ne_bytes(sig_bytes);

        if read_sig != sig {
            log::warn!(
                "rseq: signature mismatch! expected 0x{:x}, got 0x{:x} (pid={})",
                sig,
                read_sig,
                ProcessManager::current_pid().data()
            );
            return Err(RseqError::SignatureMismatch);
        }

        Ok(Some(rseq_cs))
    }

    /// 清除 rseq_cs 指针
    unsafe fn clear_rseq_cs(&self) -> Result<(), RseqError> {
        self.write_u64(rseq_offsets::RSEQ_CS, 0)
    }

    /// 更新 CPU 和节点 ID
    unsafe fn update_cpu_node_id(
        &self,
        cpu_id: u32,
        node_id: u32,
        mm_cid: u32,
    ) -> Result<(), RseqError> {
        self.write_u32(rseq_offsets::CPU_ID_START, cpu_id)?;
        self.write_u32(rseq_offsets::CPU_ID, cpu_id)?;
        self.write_u32(rseq_offsets::NODE_ID, node_id)?;
        self.write_u32(rseq_offsets::MM_CID, mm_cid)?;
        Ok(())
    }

    /// 重置为未初始化状态
    unsafe fn reset(&self) -> Result<(), RseqError> {
        self.write_u32(rseq_offsets::CPU_ID_START, 0)?;
        self.write_u32(rseq_offsets::CPU_ID, RSEQ_CPU_ID_UNINITIALIZED as u32)?;
        self.write_u32(rseq_offsets::NODE_ID, 0)?;
        self.write_u32(rseq_offsets::MM_CID, 0)?;
        Ok(())
    }

    /// 读取用户态 flags
    unsafe fn read_flags(&self) -> Result<u32, RseqError> {
        self.read_u32(rseq_offsets::FLAGS)
    }
}

// ============================================================================
// 每线程的 rseq 注册状态
// ============================================================================

/// 每线程的 rseq 注册状态
///
/// 这个结构体存储在 PCB 中，记录线程的 rseq 注册信息。
/// 设计为不可变配置 + 原子事件掩码的组合，以减少锁竞争。
#[derive(Debug)]
pub struct RseqState {
    /// 注册信息（不可变部分，通过替换整体来修改）
    registration: RwLock<Option<RseqRegistration>>,
    /// 事件掩码（原子操作，无需锁）
    events: AtomicU32,
}

/// rseq 注册信息
#[derive(Debug, Clone, Copy)]
struct RseqRegistration {
    /// 用户态 struct rseq 的地址
    ptr: VirtAddr,
    /// 注册的 rseq 结构长度
    len: u32,
    /// 注册的签名值
    sig: u32,
}

impl Default for RseqState {
    fn default() -> Self {
        Self::new()
    }
}

impl RseqState {
    // The scheduler only needs registration presence, never the user address.
    const REGISTERED: u32 = 1 << 31;

    pub const fn new() -> Self {
        Self {
            registration: RwLock::new(None),
            events: AtomicU32::new(0),
        }
    }

    #[inline]
    pub fn is_registered(&self) -> bool {
        self.events.load(Ordering::Acquire) & Self::REGISTERED != 0
    }

    fn replace(&self, registration: Option<RseqRegistration>, events: RseqEventMask) {
        let mut slot = self.registration.write_irqsave();
        *slot = registration;
        let bits = if registration.is_some() {
            Self::REGISTERED | events.bits()
        } else {
            0
        };
        self.events.store(bits, Ordering::Release);
    }

    // Only the running task changes its registration. A remote migration
    // records the event under the source rq lock before making a queued task
    // runnable elsewhere. Migration of a running task is deferred to switch-out.
    #[inline]
    fn record(&self, event: RseqEventMask) -> bool {
        if !self.is_registered() {
            return false;
        }
        self.events.fetch_or(event.bits(), Ordering::SeqCst);
        true
    }

    #[inline]
    fn fetch_clear_event_mask(&self) -> RseqEventMask {
        let bits = self.events.fetch_and(Self::REGISTERED, Ordering::SeqCst);
        RseqEventMask::from_bits_truncate(bits)
    }
}

// ============================================================================
// rseq 操作 trait
// ============================================================================

/// TrapFrame 需要实现的 rseq 相关操作
pub trait RseqTrapFrame {
    /// Return the logical userspace instruction pointer.
    ///
    /// An architecture may be executing an instruction through a private
    /// emulation/XOL address. In that case rseq must observe the original
    /// instruction address so that preemption and migration still restart a
    /// critical section correctly.
    fn rseq_effective_ip(&self) -> usize;

    /// Redirect userspace execution to an rseq abort handler.
    ///
    /// Implementations must first cancel any in-progress emulation/XOL state
    /// whose later completion could overwrite this redirect.
    fn redirect_rseq_ip(&mut self, ip: usize);
}

// ============================================================================
// 核心业务逻辑
// ============================================================================

/// rseq 子系统
///
/// 提供 rseq 机制的核心操作
pub struct Rseq;

impl Rseq {
    /// 执行 sys_rseq 系统调用
    pub fn syscall(
        rseq_ptr: VirtAddr,
        rseq_len: u32,
        flags: i32,
        sig: u32,
    ) -> Result<usize, SystemError> {
        let flags = RseqFlags::from_bits(flags).ok_or(SystemError::EINVAL)?;
        let pcb = ProcessManager::current_pcb();

        if flags.contains(RseqFlags::UNREGISTER) {
            if flags != RseqFlags::UNREGISTER {
                return Err(SystemError::EINVAL);
            }
            Self::do_unregister(&pcb, rseq_ptr, rseq_len, sig)
        } else if !flags.is_empty() {
            Err(SystemError::EINVAL)
        } else {
            Self::do_register(&pcb, rseq_ptr, rseq_len, sig)
        }
    }

    /// 执行注册
    fn do_register(
        pcb: &ProcessControlBlock,
        rseq_ptr: VirtAddr,
        rseq_len: u32,
        sig: u32,
    ) -> Result<usize, SystemError> {
        use crate::{arch::MMArch, mm::MemoryManagementArch};

        let mut slot = pcb.rseq_state().registration.write_irqsave();

        // 检查是否已注册
        if let Some(reg) = slot.as_ref() {
            if reg.ptr != rseq_ptr || reg.len != rseq_len {
                return Err(SystemError::EINVAL);
            }
            if reg.sig != sig {
                return Err(SystemError::EPERM);
            }
            return Err(SystemError::EBUSY);
        }

        // 验证参数
        if rseq_len < ORIG_RSEQ_SIZE {
            return Err(SystemError::EINVAL);
        }

        // 验证对齐
        // Linux 6.6: 如果 rseq_len == ORIG_RSEQ_SIZE，需要对齐到 ORIG_RSEQ_SIZE；
        // 否则需要对齐到 __alignof__(struct rseq)，即 RSEQ_ALIGN (32 字节)
        let required_align = if rseq_len == ORIG_RSEQ_SIZE {
            ORIG_RSEQ_SIZE as usize
        } else {
            RSEQ_ALIGN as usize
        };

        if !rseq_ptr.check_aligned(required_align) {
            return Err(SystemError::EINVAL);
        }

        // 验证用户地址
        let user_end = MMArch::USER_END_VADDR;
        if rseq_ptr.data() >= user_end.data()
            || rseq_ptr.data() + rseq_len as usize > user_end.data()
        {
            return Err(SystemError::EFAULT);
        }

        // 执行注册
        *slot = Some(RseqRegistration {
            ptr: rseq_ptr,
            len: rseq_len,
            sig,
        });
        pcb.rseq_state()
            .events
            .store(RseqState::REGISTERED, Ordering::Release);
        drop(slot);

        // 设置 NEED_RSEQ 标志
        pcb.flags().insert(ProcessFlags::NEED_RSEQ);

        Ok(0)
    }

    /// 执行反注册
    fn do_unregister(
        pcb: &ProcessControlBlock,
        rseq_ptr: VirtAddr,
        rseq_len: u32,
        sig: u32,
    ) -> Result<usize, SystemError> {
        let slot = pcb.rseq_state().registration.read_irqsave();

        let reg = slot.as_ref().ok_or(SystemError::EINVAL)?;

        // 验证参数匹配
        if reg.ptr != rseq_ptr {
            return Err(SystemError::EINVAL);
        }
        if reg.len != rseq_len {
            return Err(SystemError::EINVAL);
        }
        if reg.sig != sig {
            return Err(SystemError::EPERM);
        }

        let ptr = reg.ptr;
        drop(slot);

        // 重置用户态结构
        let access = UserRseqAccess::new(ptr);
        unsafe { access.reset() }.map_err(|_| SystemError::EFAULT)?;

        // 清除注册
        clear_registration(pcb);

        Ok(0)
    }

    /// 处理 notify-resume
    ///
    /// 在返回用户态前调用，执行 IP 修正和 cpu_id 更新
    ///
    /// The user-return caller consumes NEED_RSEQ before calling with IRQs
    /// enabled. Never clear it here: a preemption/migration during user access
    /// requires another pass, including when called from signal delivery.
    pub(crate) fn handle_notify_resume<F: RseqTrapFrame>(
        current: &CurrentTask,
        frame: Option<&mut F>,
    ) -> Result<(), ()> {
        use crate::{arch::MMArch, mm::MemoryManagementArch};

        let pcb = current.pcb();

        // 如果进程正在退出，直接返回
        if pcb.flags().contains(ProcessFlags::EXITING) {
            return Ok(());
        }

        let (ptr, sig) = {
            let slot = pcb.rseq_state().registration.read_irqsave();
            match slot.as_ref() {
                Some(reg) => (reg.ptr, reg.sig),
                None => {
                    return Ok(());
                }
            }
        };

        let access = UserRseqAccess::new(ptr);
        let user_end = MMArch::USER_END_VADDR.data();

        // 如果有 frame，执行 IP 修正
        if let Some(frame) = frame {
            if let Err(e) = Self::ip_fixup(frame, &access, sig, user_end, pcb) {
                log::debug!("rseq ip_fixup failed: {:?}", e);
                let _ = crate::ipc::signal::force_kernel_signal_to_current(
                    crate::arch::ipc::signal::Signal::SIGSEGV,
                );
                return Err(());
            }
        }

        // 更新 cpu_id 等字段
        let cpu_id = smp_get_processor_id().data() as u32;
        #[cfg(feature = "sched_selftest")]
        selftest::after_cpu_id_capture(pcb);
        if let Err(_e) = unsafe { access.update_cpu_node_id(cpu_id, 0, 0) } {
            // log::debug!("rseq update_cpu_node_id failed: {:?}", e);
            let _ = crate::ipc::signal::force_kernel_signal_to_current(
                crate::arch::ipc::signal::Signal::SIGSEGV,
            );
            return Err(());
        }

        Ok(())
    }

    /// 执行 IP 修正
    fn ip_fixup<F: RseqTrapFrame>(
        frame: &mut F,
        access: &UserRseqAccess,
        sig: u32,
        user_end: usize,
        pcb: &ProcessControlBlock,
    ) -> Result<(), RseqError> {
        let current_ip = frame.rseq_effective_ip() as u64;

        // 获取 rseq_cs 描述符
        let rseq_cs = match unsafe { access.read_rseq_cs(sig, user_end) }? {
            Some(cs) => cs,
            None => return Ok(()),
        };

        // 检查是否在临界区内
        if !rseq_cs.contains_ip(current_ip) {
            // 不在临界区，lazy clear
            unsafe { access.clear_rseq_cs() }?;
            return Ok(());
        }

        // 在临界区内，检查是否需要重启
        let event_mask = pcb.rseq_state().fetch_clear_event_mask();

        if !Self::need_restart(access, rseq_cs.flags, event_mask)? {
            return Ok(());
        }

        // 需要重启：清除 rseq_cs，修改 IP 为 abort_ip
        unsafe { access.clear_rseq_cs() }?;
        frame.redirect_rseq_ip(rseq_cs.abort_ip as usize);

        Ok(())
    }

    /// 判断是否需要重启
    fn need_restart(
        access: &UserRseqAccess,
        cs_flags: u32,
        event_mask: RseqEventMask,
    ) -> Result<bool, RseqError> {
        // 检查用户态 flags
        let user_flags = unsafe { access.read_flags() }?;

        Self::warn_flags("rseq", user_flags)?;
        Self::warn_flags("rseq_cs", cs_flags)?;

        Ok(!event_mask.is_empty())
    }

    /// 检查并警告已弃用的 flags
    fn warn_flags(name: &str, flags: u32) -> Result<(), RseqError> {
        if flags == 0 {
            return Ok(());
        }

        let no_restart = RseqCsFlags::NO_RESTART_ON_PREEMPT
            | RseqCsFlags::NO_RESTART_ON_SIGNAL
            | RseqCsFlags::NO_RESTART_ON_MIGRATE;
        let no_restart_bits = no_restart.bits();

        let deprecated = flags & no_restart_bits;
        if deprecated != 0 {
            log::warn!(
                "rseq: deprecated flags ({:#x}) in {} ABI structure",
                deprecated,
                name
            );
        }

        let unknown = flags & !no_restart_bits;
        if unknown != 0 {
            log::warn!(
                "rseq: unknown flags ({:#x}) in {} ABI structure",
                unknown,
                name
            );
        }

        // Linux 6.6: 只要有任何 flags（无论是已弃用的还是未知的）就返回错误
        // 参见 kernel/rseq.c 中的 rseq_warn_flags 和 rseq_need_restart
        Err(RseqError::InvalidFlags)
    }

    /// 在抢占/调度切换时调用
    #[inline]
    pub fn on_preempt(pcb: &ProcessControlBlock) {
        if pcb.rseq_state().record(RseqEventMask::PREEMPT) {
            pcb.flags().insert(ProcessFlags::NEED_RSEQ);
        }
    }

    /// 在信号递送时调用
    pub fn on_signal<F: RseqTrapFrame>(frame: &mut F) -> Result<(), ()> {
        let current = CurrentTask::capture();
        if current.pcb().rseq_state().record(RseqEventMask::SIGNAL) {
            return Self::handle_notify_resume(&current, Some(frame));
        }
        Ok(())
    }

    /// 在 CPU 迁移时调用
    #[inline]
    #[allow(dead_code)]
    pub fn on_migrate(pcb: &ProcessControlBlock) {
        if pcb.rseq_state().record(RseqEventMask::MIGRATE) {
            pcb.flags().insert(ProcessFlags::NEED_RSEQ);
        }
    }
}

// ============================================================================
// 进程生命周期钩子
// ============================================================================

/// fork 时处理 rseq 状态
pub fn rseq_fork(child: &ProcessControlBlock, clone_vm: bool) {
    if clone_vm {
        clear_registration(child);
        return;
    }
    let (registration, events) = {
        let parent = ProcessManager::current_pcb();
        let state = parent.rseq_state();
        let slot = state.registration.read_irqsave();
        (
            *slot,
            RseqEventMask::from_bits_truncate(state.events.load(Ordering::SeqCst)),
        )
    };
    child.rseq_state().replace(registration, events);
    if registration.is_some() {
        child.flags().insert(ProcessFlags::NEED_RSEQ);
    }
}

/// exec 时清除 rseq 状态
pub fn rseq_execve(pcb: &ProcessControlBlock) {
    clear_registration(pcb);
}

fn clear_registration(pcb: &ProcessControlBlock) {
    pcb.rseq_state().replace(None, RseqEventMask::empty());
    pcb.flags().remove(ProcessFlags::NEED_RSEQ);
}
