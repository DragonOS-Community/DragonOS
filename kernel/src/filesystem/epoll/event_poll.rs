use crate::{
    arch::ipc::signal::Signal,
    filesystem::vfs::{
        file::{File, FileFlags},
        FilePrivateData,
    },
    libs::{
        mutex::{Mutex, MutexGuard},
        prepared_queue::Queue,
        rbtree::RBTree,
        spinlock::{SpinLock, SpinLockGuard},
        wait_queue::{LockedWaiters, WaitDeadline, WaitTimeout, Waiter},
    },
    process::{CurrentTask, ProcessManager},
    time::PosixTimeSpec,
};
use core::{
    fmt::Debug,
    sync::atomic::{fence, Ordering},
};

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

use super::{fs::EPollInode, EPollCtlOption, EPollEvent, EPollEventType, EPollItem};

use super::epitem::{ReadyNode, ReadyQueue, RegistrationOrigin, SourceRegistration};

// Only nested insertions can create a cycle. Serialize their check and commit.
static NESTED_ADD: Mutex<()> = Mutex::new(());

/// Linux ep->lock boundary. Ready/overflow nodes are charged and prepared
/// at registration birth; callbacks neither allocate nor acquire ep->mtx.
pub(crate) struct ReadyState {
    ready_list: ReadyQueue,
    ovflist: Option<ReadyQueue>,
    epoll_wq: LockedWaiters,
    // Published only while this epoll is watched by another instance.
    observers: Option<Weak<EPollItemList>>,
}

impl ReadyState {
    /// The owning ready lock also serializes membership and spare ownership.
    fn enqueue(rs: &mut SpinLockGuard<'_, Self>, item: &Arc<EPollItem>) -> bool {
        let overflow = rs.ovflist.is_some();
        let links = item.ready_links(rs);
        let queued = if overflow {
            &mut links.overflow
        } else {
            &mut links.ready
        };
        if *queued {
            return false;
        }
        *queued = true;
        let mut node = links
            .spare
            .pop_node()
            .expect("at most one ready and one overflow node");
        node.value_mut().item = Arc::downgrade(item);
        match rs.ovflist.as_mut() {
            Some(queue) => queue.push_node(node),
            None => rs.ready_list.push_node(node),
        }
        true
    }
}

fn retire_ready_queue(mut queue: ReadyQueue) {
    while let Some(node) = queue.pop_node() {
        drop(node.into_value());
    }
}

impl Drop for ReadyState {
    fn drop(&mut self) {
        retire_ready_queue(core::mem::take(&mut self.ready_list));
        if let Some(queue) = self.ovflist.take() {
            retire_ready_queue(queue);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct EPollKey {
    open_file_id: usize,
    fd: i32,
}

impl EPollKey {
    pub(super) fn new(file: &File, fd: i32) -> Self {
        Self {
            open_file_id: file.open_file_id(),
            fd,
        }
    }
}

impl Debug for ReadyState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReadyState")
            .field("ready_list_len", &self.ready_list.len())
            .field("ovflist_active", &self.ovflist.is_some())
            .finish()
    }
}

/// 内核的Epoll对象结构体，当用户创建一个Epoll时，内核就会创建一个该类型对象
/// 它对应一个epfd
///
/// ## 双锁设计（对标 Linux 6.6 `struct eventpoll`）
///
/// - **外层 Mutex**（`LockedEventPoll` / `Arc<Mutex<EventPoll>>`）：保护 `ep_items`
///   红黑树及结构性修改。由 `epoll_ctl`、`ep_send_events` 扫描阶段持有。可睡眠。
///
/// - **内层 SpinLock**（`ready_state`）：保护 `ready_list`、`ovflist`、`epoll_wq`。
///   使用 `lock_irqsave`，hardirq 安全。由回调路径 `wakeup_epoll` 以及
///   `ep_start_scan`/`ep_done_scan` 短暂持有。
#[derive(Debug)]
pub struct EventPoll {
    /// 维护所有添加进来的socket的红黑树（由外层 Mutex 保护）
    ep_items: RBTree<EPollKey, Arc<EPollItem>>,
    /// 就绪状态（由内层 irqsave SpinLock 保护）
    ready_state: Arc<SpinLock<ReadyState>>,
    /// 监听本 epollfd 的 epitems（用于支持 epoll 嵌套：epollfd 被加入另一个 epoll）
    poll_epitems: Arc<EPollItemList>,
    self_ref: Option<Weak<Mutex<EventPoll>>>,
}

impl EventPoll {
    pub const EP_MAX_EVENTS: u32 = u32::MAX / (core::mem::size_of::<EPollEvent>() as u32);
    /// 用于获取inode中的epitem队列
    pub const ADD_EPOLLITEM: u32 = 0x7965;

    fn new() -> Self {
        Self {
            ep_items: RBTree::new(),
            ready_state: Arc::new(SpinLock::new(ReadyState {
                ready_list: Queue::new(),
                ovflist: None,
                epoll_wq: LockedWaiters::new(),
                observers: None,
            })),
            poll_epitems: Arc::new(EPollItemList::default()),
            self_ref: None,
        }
    }

    // The instance mutex serializes first publication and last removal.
    // An event queued before publication is observed by ADD's initial poll.
    pub(super) fn add_observer(&mut self, item: Arc<EPollItem>) {
        let first = self.poll_epitems.is_empty();
        self.poll_epitems.add(item);
        if first {
            self.ready_state.lock_irqsave().observers = Some(Arc::downgrade(&self.poll_epitems));
        }
    }

    pub(super) fn remove_observer(&mut self, item: &Arc<EPollItem>) -> Result<(), SystemError> {
        self.poll_epitems.remove(item)?;
        if self.poll_epitems.is_empty() {
            self.ready_state.lock_irqsave().observers = None;
        }
        Ok(())
    }

    /// ## 创建epoll对象, 并将其加入到当前进程的fd_table中
    ///
    /// ### 参数
    /// - flags: 创建的epoll文件的FileMode
    ///
    /// ### 返回值
    /// - 成功则返回Ok(fd)，否则返回Err
    pub fn create_epoll(flags: FileFlags) -> Result<usize, SystemError> {
        let ep_file = Self::create_epoll_file(flags)?;
        let cloexec = flags.contains(FileFlags::O_CLOEXEC);

        let current_pcb = ProcessManager::current_pcb();
        let fd_table = current_pcb.fd_table();
        let ep_file = Arc::try_new(ep_file).map_err(|_| SystemError::ENOMEM)?;
        let fd = File::recover_io(|| {
            fd_table.alloc_fd_arc(
                ep_file.clone(),
                cloexec,
                current_pcb.nofile_soft_limit(),
                &crate::cgroup::memory::object_for_task(&current_pcb),
            )
        })?;

        Ok(fd as usize)
    }

    /// ## 创建epoll文件
    pub fn create_epoll_file(flags: FileFlags) -> Result<File, SystemError> {
        if !flags.difference(FileFlags::O_CLOEXEC).is_empty() {
            return Err(SystemError::EINVAL);
        }

        // 创建epoll
        let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
        let epoll = Self::do_create_epoll();

        // 创建epoll的inode对象
        let epoll_inode = EPollInode::new(epoll.clone());

        let mut ep_file = File::new_prepared_recovering(
            epoll_inode,
            FileFlags::O_RDWR | (flags & FileFlags::O_CLOEXEC),
            storage,
        )?;

        // 设置ep_file的FilePrivateData
        ep_file.private_data = Mutex::new(FilePrivateData::EPoll(EPollPrivateData { epoll }));
        Ok(ep_file)
    }

    fn do_create_epoll() -> LockedEventPoll {
        let epoll = LockedEventPoll(Arc::new(Mutex::new(EventPoll::new())));
        epoll.0.lock().self_ref = Some(Arc::downgrade(&epoll.0));
        epoll
    }

    /// ## epoll_ctl的具体实现
    ///
    /// 根据不同的op对epoll文件进行增删改
    ///
    /// ### 参数
    /// - ep_file: epoll文件
    /// - op: 对应的操作
    /// - dstfd: 操作对应的文件描述符
    /// - dst_file: 操作对应的文件(与dstfd对应)
    /// - epds: 从用户态传入的event，若op为EpollCtlAdd，则对应注册的监听事件，若op为EPollCtlMod，则对应更新的事件，删除操作不涉及此字段
    /// - nonblock: 定义这次操作是否为非阻塞（有可能其他地方占有EPoll的锁）
    fn do_epoll_ctl(
        ep_file: Arc<File>,
        op: EPollCtlOption,
        dstfd: i32,
        dst_file: Arc<File>,
        mut epds: EPollEvent,
        nonblock: bool,
        origin: RegistrationOrigin,
    ) -> Result<usize, SystemError> {
        // 检查是否允许 EPOLLWAKEUP
        if op != EPollCtlOption::Del {
            epds.events &= !EPollEventType::EPOLLWAKEUP.bits();
        }

        // Public epoll always reports ERR and HUP. The private poll adapter
        // supplies its own mask because select subscribes by direction.
        if op != EPollCtlOption::Del && origin == RegistrationOrigin::User {
            epds.events |= EPollEventType::EPOLLERR.bits() | EPollEventType::EPOLLHUP.bits();
        }

        let events = EPollEventType::from_bits_truncate(epds.events);

        // 检查获取到的两个文件的正确性
        // 首先是不能自己嵌套自己
        // 然后ep_file必须是epoll文件
        if Arc::ptr_eq(&ep_file, &dst_file) || !Self::is_epoll_file(&ep_file) {
            return Err(SystemError::EINVAL);
        }

        if op != EPollCtlOption::Del && events.contains(EPollEventType::EPOLLEXCLUSIVE) {
            // epoll独占模式下不允许EpollCtlMod
            if op == EPollCtlOption::Mod {
                return Err(SystemError::EINVAL);
            }

            // 不支持嵌套的独占唤醒
            if op == EPollCtlOption::Add && Self::is_epoll_file(&dst_file)
                || epds.events & !EPollEventType::EPOLLEXCLUSIVE_OK_BITS.bits() != 0
            {
                return Err(SystemError::EINVAL);
            }
        }

        // 从 FilePrivateData 获取到 epoll（注意：不能持有 private_data 锁跨越 loop check，
        // 否则在遍历到自身 epoll 文件时会二次加锁导致自旋死锁）。
        let epoll_data = {
            let guard = ep_file.private_data.lock();
            match &*guard {
                FilePrivateData::EPoll(d) => d.clone(),
                _ => return Err(SystemError::EINVAL),
            }
        };

        // Keep allocation recovery outside graph serialization. Drop the file
        // data guard before walking the graph or waiting on another instance.
        let nested = if op == EPollCtlOption::Add && origin == RegistrationOrigin::User {
            match &*dst_file.private_data.lock() {
                FilePrivateData::EPoll(d) => Some(d.epoll.clone()),
                _ => None,
            }
        } else {
            None
        };
        let validate = || -> Result<_, SystemError> {
            let Some(dst) = nested.as_ref() else {
                return Ok(None);
            };
            let guard = if nonblock {
                NESTED_ADD
                    .try_lock()
                    .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
            } else {
                NESTED_ADD.lock()
            };
            Self::ep_loop_check(&epoll_data.epoll, dst, nonblock)?;
            Ok(Some(guard))
        };
        // Invalid graphs must fail before charging the registration. Recheck
        // at commit because another ADD can run during allocation recovery.
        drop(validate()?);
        let key = EPollKey::new(&dst_file, dstfd);
        let candidate = if op == EPollCtlOption::Add {
            // Linux validates the target's poll operation before epitem
            // allocation. Do not replace these errors with quota ENOMEM.
            if dst_file.is_always_ready() {
                return Err(SystemError::EPERM);
            }
            if !dst_file.supports_poll() {
                return Err(SystemError::ENOSYS);
            }
            let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
            loop {
                let ready_state = {
                    let guard = if nonblock {
                        epoll_data
                            .epoll
                            .0
                            .try_lock()
                            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
                    } else {
                        epoll_data.epoll.0.lock()
                    };
                    // Existing registrations must fail before birth/charge.
                    if guard.ep_items.get(&key).is_some() {
                        return Err(SystemError::EEXIST);
                    }
                    Arc::downgrade(&guard.ready_state)
                };
                let creator =
                    crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
                match EPollItem::try_new(
                    &creator,
                    Arc::downgrade(&epoll_data.epoll.0),
                    ready_state,
                    key,
                    epds,
                    &dst_file,
                    origin,
                ) {
                    Ok(item) => break Some(item),
                    // The failed entity and all its receipts already dropped;
                    // this is outside source/private/IRQ resource guards.
                    Err(error) => error.recover(&mut recovery)?,
                }
            }
        } else {
            None
        };
        let graph = validate()?;
        // Pins outlive the commit guard on every error/rollback path. In
        // particular DEL must not free an accounted body under the mutex.
        let mut retired = None;
        let notify_nested = {
            let mut epoll_guard = {
                if nonblock {
                    // 如果设置非阻塞，则尝试获取一次锁
                    if let Ok(guard) = epoll_data.epoll.0.try_lock() {
                        guard
                    } else {
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                } else {
                    epoll_data.epoll.0.lock()
                }
            };

            let notify_nested = match op {
                EPollCtlOption::Add => {
                    if epoll_guard.ep_items.contains_key(&key) {
                        return Err(SystemError::EEXIST);
                    }
                    Self::ep_insert(
                        &mut epoll_guard,
                        &dst_file,
                        candidate.as_ref().expect("ADD has prepared candidate"),
                    )?
                }
                EPollCtlOption::Del => {
                    let item = epoll_guard
                        .ep_items
                        .remove(&key)
                        .ok_or(SystemError::ENOENT)?;
                    Self::deactivate_and_remove_ready(&epoll_guard, &item);
                    let _ = dst_file.remove_epitem(&item);
                    retired = Some(item);
                    false
                }
                EPollCtlOption::Mod => {
                    let item = epoll_guard.ep_items.get(&key).ok_or(SystemError::ENOENT)?;
                    // Existing exclusive registrations cannot be modified.
                    if item.interest().contains(EPollEventType::EPOLLEXCLUSIVE) {
                        return Err(SystemError::EINVAL);
                    }
                    Self::ep_modify(&epoll_guard, item, &dst_file, &epds)?
                }
            };

            if notify_nested {
                Some(epoll_guard.poll_epitems.clone())
            } else {
                None
            }
        };
        drop(graph);
        drop(retired);
        drop(candidate);

        if let Some(poll_epitems) = notify_nested {
            let _ = Self::wakeup_epoll(
                poll_epitems.as_ref(),
                EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM,
            );
        }

        Ok(0)
    }

    pub fn epoll_ctl_with_epfd(
        epfd: i32,
        op: EPollCtlOption,
        dstfd: i32,
        epds: EPollEvent,
        nonblock: bool,
    ) -> Result<usize, SystemError> {
        let current_pcb = ProcessManager::current_pcb();
        let fd_table = current_pcb.fd_table();
        let fd_table_guard = fd_table.read();

        // 获取epoll和对应fd指向的文件
        let ep_file = fd_table_guard
            .get_file_by_fd(epfd)
            .ok_or(SystemError::EBADF)?;
        let dst_file = fd_table_guard
            .get_file_by_fd(dstfd)
            .ok_or(SystemError::EBADF)?;

        drop(fd_table_guard);

        Self::do_epoll_ctl(
            ep_file,
            op,
            dstfd,
            dst_file,
            epds,
            nonblock,
            RegistrationOrigin::User,
        )
    }

    // A private poll/select observer has no user-visible incoming edges.
    pub(in crate::filesystem) fn register_poll_adapter(
        ep_file: Arc<File>,
        dstfd: i32,
        epds: EPollEvent,
    ) -> Result<usize, SystemError> {
        let current_pcb = ProcessManager::current_pcb();
        let fd_table = current_pcb.fd_table();
        let fd_table_guard = fd_table.read();
        let dst_file = fd_table_guard
            .get_file_by_fd(dstfd)
            .ok_or(SystemError::EBADF)?;

        drop(fd_table_guard);

        Self::do_epoll_ctl(
            ep_file,
            EPollCtlOption::Add,
            dstfd,
            dst_file,
            epds,
            false,
            RegistrationOrigin::PollAdapter,
        )
    }

    pub(crate) fn epoll_wait(
        epfd: i32,
        max_events: i32,
        deadline: Option<WaitDeadline>,
        output: &mut dyn FnMut(usize, &EPollEvent) -> Result<(), SystemError>,
    ) -> Result<usize, SystemError> {
        let task = CurrentTask::capture();
        let fd_table = task.pcb().fd_table();
        let fd_table_guard = fd_table.read();

        // 获取epoll文件
        let ep_file = fd_table_guard
            .get_file_by_fd(epfd)
            .ok_or(SystemError::EBADF)?;

        drop(fd_table_guard);
        Self::wait_with_output(&task, ep_file, max_events, deadline, output)
    }

    /// Internal poll adapter; deadline is already absolute CLOCK_MONOTONIC.
    pub(crate) fn epoll_wait_with_file(
        ep_file: Arc<File>,
        epoll_event: &mut [EPollEvent],
        max_events: i32,
        deadline: Option<WaitDeadline>,
    ) -> Result<usize, SystemError> {
        if max_events <= 0 || epoll_event.len() < max_events as usize {
            return Err(SystemError::EINVAL);
        }
        Self::wait_with_output(
            &CurrentTask::capture(),
            ep_file,
            max_events,
            deadline,
            &mut |index, event| {
                epoll_event[index] = *event;
                Ok(())
            },
        )
    }

    /// Convert a valid relative timeout once; zero remains the polling sentinel.
    pub(crate) fn timeout_to_deadline(timeout: PosixTimeSpec) -> WaitDeadline {
        if timeout.is_empty() {
            WaitDeadline::POLL
        } else {
            WaitDeadline::after_ns(timeout.to_ktime_ns())
        }
    }

    /// Shared wait engine. The deadline is absolute CLOCK_MONOTONIC.
    fn wait_with_output(
        task: &CurrentTask,
        ep_file: Arc<File>,
        max_events: i32,
        deadline: Option<WaitDeadline>,
        output: &mut dyn FnMut(usize, &EPollEvent) -> Result<(), SystemError>,
    ) -> Result<usize, SystemError> {
        let current_pcb = task.pcb();

        // 确保是epoll file
        if !Self::is_epoll_file(&ep_file) {
            return Err(SystemError::EINVAL);
        }

        // 从epoll文件获取到epoll
        let mut epolldata = None;
        if let FilePrivateData::EPoll(epoll_data) = &*ep_file.private_data.lock() {
            epolldata = Some(epoll_data.clone())
        }
        if let Some(epoll_data) = epolldata {
            let epoll = epoll_data.epoll.clone();

            // 获取 ready_state 的 Arc，用于后续不需要外层 Mutex 的操作
            let rs_arc = {
                let ep_guard = epoll.0.lock();
                ep_guard.ready_state.clone()
            };

            let mut timeout = deadline == Some(WaitDeadline::POLL);
            // 判断epoll上有没有就绪事件（仅需 SpinLock）
            let mut available = Self::ep_events_available_rs(&rs_arc);
            // Allocate lazily after the ready/zero-timeout fast paths. Reuse
            // the same Waker and timer even when a notified item is no longer ready.
            let mut wait_pair = None;
            let mut timer: Option<WaitTimeout> = None;
            let mut wait_result = Ok(());

            loop {
                if available {
                    // A terminating waiter must leave the edge for a sibling.
                    // An in-flight scan hands off its own remaining events.
                    if current_pcb.has_pending_signal_fast()
                        && Signal::oom_fatal_signal_pending(current_pcb)
                    {
                        let mut rs = rs_arc.lock_irqsave();
                        if !rs.ready_list.is_empty() {
                            rs.epoll_wq.wake_one(false);
                        }
                        return Err(SystemError::EINTR);
                    }
                    let sent = Self::ep_send_events(epoll.clone(), output, max_events)?;
                    if sent != 0 {
                        return Ok(sent);
                    }
                }

                // A concurrent event wins over interruption. Preserve the
                // signal result if a competing scanner consumed the event.
                if let Err(error) = wait_result {
                    return Err(error);
                }
                // 如果超时
                if timeout {
                    return Ok(0);
                }

                // 如果有未处理且未被屏蔽的信号则返回错误
                if current_pcb.has_pending_signal_fast()
                    && current_pcb.has_pending_not_masked_signal()
                {
                    // Linux epoll_wait(2): interrupted by signal handler -> EINTR.
                    // Returning ERESTARTSYS would cause userspace to restart the syscall
                    // (SA_RESTART), which breaks gVisor's UnblockWithSignal expectation.
                    return Err(SystemError::EINTR);
                }

                if deadline.is_some_and(WaitDeadline::reached) {
                    return Ok(0);
                }

                // 自旋等待一段时间（仅需 SpinLock）
                available = {
                    let mut ret = false;
                    for _ in 0..50 {
                        if Self::ep_events_available_rs(&rs_arc) {
                            ret = true;
                            break;
                        }
                    }
                    if !ret {
                        ret = Self::ep_events_available_rs(&rs_arc);
                    }
                    ret
                };

                if available {
                    continue;
                }

                let (waiter, waker) =
                    wait_pair.get_or_insert_with(|| Waiter::new_pair_for_task(task));
                if timer.is_none() {
                    if let Some(deadline) = deadline {
                        timer = Some(WaitTimeout::start(deadline, waker)?);
                    }
                }
                if timer.as_ref().is_some_and(WaitTimeout::fired)
                    || deadline.is_some_and(WaitDeadline::reached)
                {
                    timeout = true;
                    available = Self::ep_events_available_rs(&rs_arc);
                    continue;
                }
                {
                    // 注册前再次检查，避免错过事件（仅需 SpinLock）
                    let mut rs = rs_arc.lock_irqsave();
                    if Self::ready_state_has_events(&rs) {
                        available = true;
                        // 不注册，直接继续
                    } else {
                        rs.epoll_wq.register_waker(waker.clone());
                    }
                }

                if available {
                    continue;
                }

                wait_result = match waiter.wait_interruptible_for(task) {
                    Err(SystemError::ERESTARTSYS) => Err(SystemError::EINTR),
                    other => other,
                };

                {
                    // 清理 waker（仅需 SpinLock）
                    let mut rs = rs_arc.lock_irqsave();
                    rs.epoll_wq.remove_waker(waker);
                    available = Self::ready_state_has_events(&rs);
                }

                timeout = timer.as_ref().is_some_and(WaitTimeout::fired);
            }
        } else {
            panic!("An epoll file does not have the corresponding private information");
        }
    }

    /// 通过 ready_state Arc 检查是否有就绪事件（不需要外层 Mutex）
    fn ep_events_available_rs(rs_arc: &Arc<SpinLock<ReadyState>>) -> bool {
        let rs = rs_arc.lock_irqsave();
        Self::ready_state_has_events(&rs)
    }

    #[inline]
    fn ready_state_has_events(rs: &ReadyState) -> bool {
        !rs.ready_list.is_empty() || rs.ovflist.is_some()
    }

    /// ep_start_scan: transfer existing nodes without allocation.
    fn ep_start_scan(&self) -> ReadyQueue {
        let mut rs = self.ready_state.lock_irqsave();
        let stolen = core::mem::take(&mut rs.ready_list);
        rs.ovflist = Some(Queue::new());
        stolen
    }

    /// ep_done_scan: overflow callbacks survive, but duplicate nodes return to
    /// the registration. The caller holds ep->mtx, so each live registration
    /// is pinned by ep_items throughout the short ready-state critical section.
    fn ep_done_scan(&self, mut remaining: ReadyQueue, mut delivered_lt: ReadyQueue) {
        let mut retired = Queue::new();
        {
            let mut rs = self.ready_state.lock_irqsave();
            let mut overflow = rs.ovflist.take().expect("matching ep_start_scan");
            while let Some(node) = overflow.pop_node() {
                let Some(item) = node.value().item.upgrade() else {
                    retired.push_node(node);
                    continue;
                };
                let links = item.ready_links(&mut rs);
                links.overflow = false;
                if links.ready {
                    links.spare.push_node(node);
                } else {
                    links.ready = true;
                    rs.ready_list.push_node(node);
                }
            }
            // Linux ep_done_scan puts unprocessed txlist first, concurrent
            // overflow next, and already-delivered LT entries last. Continuous
            // callbacks must not starve the unprocessed tail at maxevents=1.
            rs.ready_list.append(&mut delivered_lt);
            remaining.append(&mut rs.ready_list);
            rs.ready_list = remaining;
            if !rs.ready_list.is_empty() {
                // Pass remaining level-triggered or unscanned events on.
                rs.epoll_wq.wake_one(false);
            }
        }
        retire_ready_queue(retired);
    }

    fn recycle_scanned(&self, item: &Arc<EPollItem>, node: ReadyNode) {
        let mut rs = self.ready_state.lock_irqsave();
        let links = item.ready_links(&mut rs);
        links.ready = false;
        links.spare.push_node(node);
    }

    fn ep_send_events(
        epoll: LockedEventPoll,
        output: &mut dyn FnMut(usize, &EPollEvent) -> Result<(), SystemError>,
        max_events: i32,
    ) -> Result<usize, SystemError> {
        // File::drop may unlink another registration on this instance.
        // Keep scan pins outside the guard's lifetime, including on faults.
        let mut inline = [const { None }; 8];
        let mut slots = inline.iter_mut();
        let mut extra = Vec::new();
        let mut failed_pin = None;
        let ep_guard = epoll.0.lock();
        let mut res = 0;
        let mut pending = ep_guard.ep_start_scan();
        let mut delivered_lt = Queue::new();
        let mut error = None;
        while res < max_events as usize {
            let Some(node) = pending.pop_node() else {
                break;
            };
            let Some(epitem) = node.value().item.upgrade() else {
                drop(node.into_value());
                continue;
            };
            let Some(file) = epitem.file.upgrade() else {
                ep_guard.recycle_scanned(&epitem, node);
                continue;
            };
            // Reserve before polling. Even a stale readiness check can hold
            // the last file reference. Only the detached list needs pins.
            let file = if let Some(slot) = slots.next() {
                slot.insert(file)
            } else {
                if extra.try_reserve(1).is_err() {
                    failed_pin = Some(file);
                    pending.push_front_node(node);
                    error = Some(SystemError::ENOMEM);
                    break;
                }
                extra.push(file);
                extra.last().unwrap()
            };
            let registered = epitem.interest();
            let revents = EPollItem::ep_item_poll(file, registered);
            if revents.is_empty() {
                ep_guard.recycle_scanned(&epitem, node);
                continue;
            }
            let is_oneshot = registered.contains(EPollEventType::EPOLLONESHOT);
            let is_edge = registered.contains(EPollEventType::EPOLLET);
            let event = EPollEvent {
                events: revents.bits,
                data: epitem.user_data(),
            };
            if let Err(err) = output(res, &event) {
                // Fault must not consume ET/ONESHOT or rotate this entry.
                pending.push_front_node(node);
                error = Some(err);
                break;
            }
            res += 1;
            if is_oneshot {
                epitem.disable_oneshot(registered);
            }
            if is_oneshot || is_edge {
                ep_guard.recycle_scanned(&epitem, node);
            } else {
                delivered_lt.push_node(node);
            }
        }
        ep_guard.ep_done_scan(pending, delivered_lt);
        drop(ep_guard);
        drop(failed_pin);
        if res == 0 {
            if let Some(err) = error {
                return Err(err);
            }
        }
        Ok(res)
    }

    // ### 查看文件是否为epoll文件
    fn is_epoll_file(file: &Arc<File>) -> bool {
        if let FilePrivateData::EPoll(_) = *file.private_data.lock() {
            return true;
        }
        return false;
    }

    fn ep_insert(
        epoll_guard: &mut MutexGuard<EventPoll>,
        dst_file: &File,
        epitem: &Arc<EPollItem>,
    ) -> Result<bool, SystemError> {
        // 检查文件是否为"总是就绪"类型（不支持poll的普通文件/目录）
        let is_always_ready = dst_file.is_always_ready();

        // Linux 语义：epoll 不允许监听普通文件与目录（这些对象的 I/O 不会阻塞且通常不实现 poll），返回 EPERM。
        // 参考: epoll(7) / gVisor epoll_test::RegularFiles
        if is_always_ready {
            return Err(SystemError::EPERM);
        }

        // 不支持poll的非普通文件，返回错误
        if !dst_file.supports_poll() && !is_always_ready {
            return Err(SystemError::ENOSYS);
        }

        // EPOLLWAKEUP 用于电源管理，暂时不支持
        let interest = epitem.interest();
        if interest.contains(EPollEventType::EPOLLWAKEUP) {
            return Err(SystemError::ENOSYS);
        }

        epoll_guard.ep_items.insert(epitem.key(), epitem.clone());

        // 先将 epitem 添加到目标文件的 epoll_items 中，这样之后的 notify/wakeup_epoll
        // 才能找到并唤醒这个 epitem。
        if let Err(e) = dst_file.add_epitem(epitem.clone()) {
            // 如果添加失败，需要清理 ep_items 中已插入的项
            epoll_guard.ep_items.remove(&epitem.key());
            return Err(e);
        }

        // 现在检查文件是否已经有事件发生。
        let event = EPollItem::ep_item_poll(dst_file, interest);
        let mut notify_nested = false;
        if !event.is_empty() {
            let mut rs = epoll_guard.ready_state.lock_irqsave();
            let was_empty = rs.ready_list.is_empty();
            if ReadyState::enqueue(&mut rs, epitem) {
                notify_nested = was_empty && rs.observers.is_some();
                rs.epoll_wq.wake_one(false);
            }
        }

        Ok(notify_nested)
    }

    /// Remove an epoll item when the referenced file is being released.
    ///
    /// This is the DragonOS equivalent of Linux `eventpoll_release_file()`,
    /// called from the file cleanup path rather than from `epoll_ctl(DEL)`.
    pub fn release_file_epitem(epitem: &Arc<EPollItem>) {
        let Some(epoll) = epitem.epoll().upgrade() else {
            return;
        };
        let mut epoll = epoll.lock();
        let key = epitem.key();
        let Some(current) = epoll.ep_items.get(&key).cloned() else {
            return;
        };
        if !Arc::ptr_eq(&current, epitem) {
            return;
        }

        epoll.ep_items.remove(&key);
        Self::deactivate_and_remove_ready(&epoll, &current);
    }

    fn deactivate_and_remove_ready(epoll: &EventPoll, epitem: &Arc<EPollItem>) {
        let retired = {
            let mut rs = epoll.ready_state.lock_irqsave();
            epitem.deactivate();
            // DEL and final file release hold the instance mutex throughout.
            // A scan must have merged its overflow queue before we get here.
            debug_assert!(rs.ovflist.is_none());
            if !core::mem::take(&mut epitem.ready_links(&mut rs).ready) {
                return;
            }
            rs.ready_list
                .extract_if(|registration| registration.item.as_ptr() == Arc::as_ptr(epitem))
        };
        retire_ready_queue(retired);
    }

    /// ## 修改已经注册的监听事件
    ///
    /// ### 参数
    /// - epoll_guard: EventPoll的锁
    /// - epitem: 需要修改的描述符对应的epitem
    /// - event: 新的事件
    fn ep_modify(
        epoll_guard: &EventPoll,
        epitem: &Arc<EPollItem>,
        dst_file: &File,
        event: &EPollEvent,
    ) -> Result<bool, SystemError> {
        epitem.modify(event);
        let event =
            EPollItem::ep_item_poll(dst_file, EPollEventType::from_bits_truncate(event.events));
        let mut notify_nested = false;
        if !event.is_empty() {
            let mut rs = epoll_guard.ready_state.lock_irqsave();
            let was_empty = rs.ready_list.is_empty();
            if ReadyState::enqueue(&mut rs, epitem) {
                notify_nested = was_empty && rs.observers.is_some();
                rs.epoll_wq.wake_one(false);
            }
        }
        // TODO:处理EPOLLWAKEUP，目前不支持

        Ok(notify_nested)
    }

    /// ### 判断epoll是否有就绪item（由外层 Mutex 保护的调用路径使用）
    pub fn ep_events_available(&self) -> bool {
        let rs = self.ready_state.lock_irqsave();
        Self::ready_state_has_events(&rs)
    }

    /// Linux 语义：epoll 嵌套需要进行 loop/depth 检查（失败返回 ELOOP）。
    ///
    /// 对齐 Linux 6.6：EP_MAX_NESTS = 4。
    fn ep_loop_check(
        src: &LockedEventPoll,
        to: &LockedEventPoll,
        nonblock: bool,
    ) -> Result<(), SystemError> {
        let upstream = Self::nesting_depth(src, 0, None, nonblock)?;
        Self::nesting_depth(to, upstream + 1, Some(src), nonblock)?;
        Ok(())
    }

    // With NESTED_ADD held, removals can only shorten paths. Walk parents
    // from the source, then descendants from the target, rejecting a return
    // to the source even when the resulting cycle would be short.
    fn nesting_depth(
        root: &LockedEventPoll,
        initial: usize,
        forbidden: Option<&LockedEventPoll>,
        nonblock: bool,
    ) -> Result<usize, SystemError> {
        const EP_MAX_NESTS: usize = 4;
        let mut longest = initial;
        let mut visited = BTreeMap::new();
        let mut stack = Vec::new();
        stack.push((root.clone(), initial));

        while let Some((cur, depth)) = stack.pop() {
            if depth > EP_MAX_NESTS || forbidden.is_some_and(|src| Arc::ptr_eq(&cur.0, &src.0)) {
                return Err(SystemError::ELOOP);
            }
            // Keep addresses stable across close. A shared vertex reached by
            // a longer path must propagate the larger depth to its children.
            let key = Arc::as_ptr(&cur.0) as usize;
            let (_, seen) = visited
                .entry(key)
                .or_insert_with(|| (Arc::downgrade(&cur.0), None));
            if seen.is_some_and(|previous| previous >= depth) {
                continue;
            }
            *seen = Some(depth);
            longest = longest.max(depth);

            let guard = if nonblock {
                cur.0
                    .try_lock()
                    .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
            } else {
                cur.0.lock()
            };
            if forbidden.is_none() {
                let parents = guard.poll_epitems.clone();
                drop(guard);
                let mut after = 0;
                loop {
                    // Only copy a weak handle with interrupts masked.
                    let parent = {
                        let items = parents.items.lock_irqsave();
                        let Some((&id, registration)) = items.upper_bound(&after) else {
                            break;
                        };
                        after = id;
                        let item = registration.item.as_ref().expect("published observer");
                        if item.origin == RegistrationOrigin::PollAdapter {
                            continue;
                        }
                        item.epoll()
                    };
                    if let Some(parent) = parent.upgrade() {
                        stack.push((LockedEventPoll(parent), depth + 1));
                    }
                }
            } else {
                let children: Vec<_> = guard.ep_items.values().cloned().collect();
                drop(guard);
                for item in children {
                    let Some(file) = item.file().upgrade() else {
                        continue;
                    };
                    let data = file.private_data.lock();
                    if let FilePrivateData::EPoll(child) = &*data {
                        let child = child.epoll.clone();
                        drop(data);
                        stack.push((child, depth + 1));
                    }
                }
            }
        }
        Ok(longest)
    }

    /// Processes notifications from files that support epoll.
    ///
    /// Like Linux `ep_poll_callback()`, this path never acquires the outer
    /// sleeping `Mutex<EventPoll>`. Registration and ready-state locks use
    /// irqsave discipline. Source and ready nodes were prepared before
    /// registration publication; the callback path performs no allocation.
    pub fn wakeup_epoll(
        epitems: &EPollItemList,
        pollflags: EPollEventType,
    ) -> Result<(), SystemError> {
        Self::wakeup_epoll_with_hint(epitems, pollflags, false)
    }

    pub(crate) fn wakeup_epoll_with_hint(
        epitems: &EPollItemList,
        pollflags: EPollEventType,
        sync: bool,
    ) -> Result<(), SystemError> {
        Self::dispatch_notifications(epitems, pollflags, false, sync)
    }

    /// A source broadcast (e.g. the last pipe endpoint closing) must visit
    /// every exclusive registration, independently of callback wake success.
    pub fn wakeup_epoll_all(
        epitems: &EPollItemList,
        pollflags: EPollEventType,
    ) -> Result<(), SystemError> {
        Self::dispatch_notifications(epitems, pollflags, true, false)
    }

    fn dispatch_notifications(
        epitems: &EPollItemList,
        pollflags: EPollEventType,
        broadcast: bool,
        sync: bool,
    ) -> Result<(), SystemError> {
        let items = epitems.items.lock_irqsave();
        let Some((&through, last)) = items.get_last() else {
            return Ok(());
        };
        // Pair with MOD's publication before it polls the source.
        fence(Ordering::SeqCst);
        if items.len() == 1 {
            let selected = last.select(pollflags, None);
            drop(items);
            if let Some((item, events)) = selected {
                let handoff = sync && !events.contains(EPollEventType::EPOLLEXCLUSIVE);
                Self::notify_epitem(&item, events, pollflags, handoff);
            }
            return Ok(());
        }
        drop(items);

        // Visit ordinary registrations before exclusive ones. Bound each
        // IRQ-off section to one lookup, even when nothing matches.
        for exclusive in [false, true] {
            let mut after = 0;
            while after < through {
                let items = epitems.items.lock_irqsave();
                let Some((&id, registration)) = items.upper_bound(&after) else {
                    break;
                };
                if id > through {
                    break;
                }
                let selected = registration.select(pollflags, Some(exclusive));
                drop(items);
                let handoff = sync && !exclusive && after == 0 && id == through;
                after = id;
                if let Some((item, events)) = selected {
                    if Self::notify_epitem(&item, events, pollflags, handoff) && !broadcast {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Publish a selected registration outside the source lock. Only an
    /// exclusive callback that wakes a waiter can consume a wake quota.
    fn notify_epitem(
        epitem: &Arc<EPollItem>,
        ep_events: EPollEventType,
        pollflags: EPollEventType,
        sync: bool,
    ) -> bool {
        let Some(rs_arc) = epitem.ready_state() else {
            return false;
        };

        let (consumed, observers) = {
            // 仅获取 SpinLock（irqsave）— hardirq-safe
            let mut rs = rs_arc.lock_irqsave();
            if !epitem.is_active() {
                return false;
            }

            ReadyState::enqueue(&mut rs, epitem);

            // Waiters on one epoll instance are exclusive regardless of
            // how this instance registered on the source wait queue.
            let observers = rs.observers.as_ref().and_then(Weak::upgrade);
            let woken = rs.epoll_wq.wake_one(sync && observers.is_none());
            let consumed = if ep_events.contains(EPollEventType::EPOLLEXCLUSIVE)
                && !pollflags.contains(EPollEventType::POLLFREE)
            {
                // ep_poll_callback's ewake: combined IN|OUT does not stop
                // source traversal, and an absent/cancelled waiter costs no quota.
                let direction = pollflags.intersection(EPollEventType::EPOLLINOUT_BITS);
                woken
                    && (direction.is_empty()
                        || direction == EPollEventType::EPOLLIN && ep_events.contains(direction)
                        || direction == EPollEventType::EPOLLOUT && ep_events.contains(direction))
            } else {
                false
            };
            (consumed, observers)
        };

        if let Some(poll_epitems) = observers {
            let _ = Self::wakeup_epoll(
                poll_epitems.as_ref(),
                EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM,
            );
        }
        consumed
    }
}

/// Source registrations, prepared at epoll_ctl birth. Notification never
/// allocates and invokes callbacks only after releasing the source lock.
#[derive(Debug)]
pub struct EPollItemList {
    // Published nodes own the item until explicit source removal, matching
    // Linux waitqueue registration lifetime across File/epoll close races.
    items: SpinLock<RBTree<u64, SourceRegistration>>,
}

impl SourceRegistration {
    /// Borrow the published pin under the source lock. Only matching
    /// callbacks need a reference that survives removal from the source.
    fn select(
        &self,
        pollflags: EPollEventType,
        exclusive: Option<bool>,
    ) -> Option<(Arc<EPollItem>, EPollEventType)> {
        let item = self.item.as_ref().expect("unpublished epoll source node");
        let events = item.interest();
        if exclusive.is_some_and(|pass| pass != events.contains(EPollEventType::EPOLLEXCLUSIVE)) {
            return None;
        }
        if !pollflags.contains(EPollEventType::POLLFREE)
            && (events
                .difference(EPollEventType::EP_PRIVATE_BITS)
                .is_empty()
                || (!pollflags.is_empty() && !pollflags.intersects(events)))
        {
            return None;
        }
        Some((item.clone(), events))
    }
}

impl EPollItemList {
    pub const fn new() -> Self {
        Self {
            items: SpinLock::new(RBTree::new()),
        }
    }

    fn is_empty(&self) -> bool {
        self.items.lock_irqsave().is_empty()
    }

    pub fn add(&self, epitem: Arc<EPollItem>) {
        // All possible source memberships (pipe read/write + File) were
        // prepared and charged before the first publication.
        let mut items = self.items.lock_irqsave();
        if !items.contains_key(&epitem.registration_id) {
            // No links lock is ever held while acquiring a source lock.
            items.insert_prepared(epitem.take_source_node());
        }
    }

    pub fn remove(&self, epitem: &Arc<EPollItem>) -> Result<(), SystemError> {
        let node = self.items.lock_irqsave().extract(&epitem.registration_id);
        match node {
            Some(node) => {
                epitem.return_source_node(node);
                Ok(())
            }
            None => Err(SystemError::ENOENT),
        }
    }

    pub fn take_all(&self) -> EPollItemDrain {
        EPollItemDrain {
            items: core::mem::take(&mut *self.items.lock_irqsave()),
        }
    }
}

impl Default for EPollItemList {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for EPollItemList {
    fn drop(&mut self) {
        drop(self.take_all());
    }
}

/// Detached source storage: free node memory before its charge receipt.
pub struct EPollItemDrain {
    items: RBTree<u64, SourceRegistration>,
}
impl Iterator for EPollItemDrain {
    type Item = Arc<EPollItem>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let id = *self.items.get_first()?.0;
            let (_, mut registration) = self.items.extract(&id).unwrap().into_pair();
            if let Some(item) = registration.item.take() {
                return Some(item);
            }
        }
    }
}
impl Drop for EPollItemDrain {
    fn drop(&mut self) {
        while let Some((&id, _)) = self.items.get_first() {
            drop(self.items.extract(&id).unwrap().into_pair());
        }
    }
}

#[derive(Debug, Clone)]
pub struct LockedEventPoll(pub(super) Arc<Mutex<EventPoll>>);

impl LockedEventPoll {
    pub(super) fn close(&self) {
        let (items, ready) = {
            let mut epoll = self.0.lock();
            let items = core::mem::take(&mut epoll.ep_items);
            for item in items.values() {
                item.deactivate();
            }

            // The instance mutex excludes scans. Synchronize once with any
            // callbacks that saw an active item before detaching the ready queue.
            let mut rs = epoll.ready_state.lock_irqsave();
            debug_assert!(rs.ovflist.is_none());
            (items, core::mem::take(&mut rs.ready_list))
        };

        retire_ready_queue(ready);

        // Dropping the last file reference may call release_file_epitem for
        // another descriptor watching the same file. It must see an empty
        // tree and be able to take the instance mutex.
        for item in items.values() {
            if let Some(file) = item.file().upgrade() {
                let _ = file.remove_epitem(item);
            }
        }
    }
}

/// ### Epoll文件的私有信息
#[derive(Debug, Clone)]
pub struct EPollPrivateData {
    pub(super) epoll: LockedEventPoll,
}
