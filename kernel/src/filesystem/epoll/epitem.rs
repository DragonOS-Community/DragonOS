//! Accounted epoll registration entity; event ABI and readiness stay in their modules.
use super::{
    event_poll::{EPollKey, EventPoll, ReadyState},
    EPollEvent, EPollEventType,
};
use crate::{
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
        owned::OwnedBox,
    },
    filesystem::{
        poll::PollFlags,
        vfs::{file::File, FileType},
    },
    libs::{
        mutex::Mutex,
        prepared_queue::{Node, Queue},
        rbtree::PreparedNode,
        spinlock::{SpinLock, SpinLockGuard},
    },
    mm::allocation::MemoryAllocationError,
};
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::cell::UnsafeCell;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use system_error::SystemError;

/// Source registrations are bounded by pipe read + write and File close tracking.
const SOURCE_LINKS: usize = 3;
static NEXT_REGISTRATION_ID: AtomicU64 = AtomicU64::new(1);

/// Receipt follows each physical node, including detached retirement queues.
#[derive(Debug)]
pub(crate) struct Registration<T> {
    pub(crate) item: T,
    charge: ObjectCharge,
}

// Published sources pin the item through final file close. A spare belongs
// to the item itself and must not pin it. Ready nodes never need a strong pin.
pub(crate) type SourceRegistration = Registration<Option<Arc<EPollItem>>>;
type ReadyRegistration = Registration<Weak<EPollItem>>;
pub(crate) type SourceNode = PreparedNode<u64, SourceRegistration>;
pub(crate) type ReadyNode = Box<Node<ReadyRegistration>>;
pub(crate) type ReadyQueue = Queue<ReadyRegistration>;

// These receipts move out of their nodes before destruction. Keep the nodes
// within the default heap's synchronous direct policy; large owners use the
// explicit receipt-transfer helpers instead.
const _: () = {
    let source = SourceNode::allocation_layout();
    let ready = Node::<ReadyRegistration>::allocation_layout();
    assert!(!crate::mm::allocator::heap::HeapPlan::prefers_virtual_layout(source));
    assert!(!crate::mm::allocator::heap::HeapPlan::prefers_virtual_layout(ready));
};

#[derive(Debug)]
struct SourceLinks {
    sources: [Option<SourceNode>; SOURCE_LINKS],
}

impl SourceLinks {
    fn prepare<const N: usize>(
        creator: &Arc<ObjectAccount>,
        id: u64,
    ) -> Result<Self, MemoryAllocationError> {
        const { assert!(N <= SOURCE_LINKS) }
        let mut links = Self {
            sources: core::array::from_fn(|_| None),
        };
        let charges = creator.try_charge_allocations::<N>(
            KernelByteKind::SlabUnreclaimable,
            SourceNode::allocation_layout(),
        )?;
        for (slot, charge) in links.sources.iter_mut().zip(charges) {
            *slot = Some(
                SourceNode::try_new(id, Registration { item: None, charge })
                    .map_err(|_| SystemError::ENOMEM)?,
            );
        }
        Ok(links)
    }
}

impl Drop for SourceLinks {
    fn drop(&mut self) {
        ObjectCharge::release_batch(
            self.sources
                .iter_mut()
                .filter_map(Option::take)
                .map(|node| node.into_pair().1.charge),
        );
    }
}

#[derive(Debug)]
pub(super) struct ReadyLinks {
    pub(super) spare: ReadyQueue,
    pub(super) ready: bool,
    pub(super) overflow: bool,
}

impl Drop for ReadyLinks {
    fn drop(&mut self) {
        ObjectCharge::release_batch(
            core::iter::from_fn(|| self.spare.pop_node()).map(|node| node.into_value().charge),
        );
    }
}

#[derive(Debug)]
struct ReadyMembership {
    owner: Weak<SpinLock<ReadyState>>,
    links: UnsafeCell<ReadyLinks>,
}

// SAFETY: The only shared access to links requires the owning ready guard.
// The weak reference keeps that lock's allocation identity stable.
unsafe impl Sync for ReadyMembership {}

impl ReadyMembership {
    fn prepare(
        creator: &Arc<ObjectAccount>,
        owner: Weak<SpinLock<ReadyState>>,
    ) -> Result<Self, MemoryAllocationError> {
        let mut links = ReadyLinks {
            spare: Queue::new(),
            ready: false,
            overflow: false,
        };
        for charge in creator.try_charge_allocations::<2>(
            KernelByteKind::SlabUnreclaimable,
            Node::<ReadyRegistration>::allocation_layout(),
        )? {
            links.spare.push_node(Node::try_new(Registration {
                item: Weak::new(),
                charge,
            })?);
        }
        Ok(Self {
            owner,
            links: UnsafeCell::new(links),
        })
    }
}

/// EpollItem表示的是Epoll所真正管理的对象
/// 每当用户向Epoll添加描述符时都会注册一个新的EpollItem，EpollItem携带了一些被监听的描述符的必要信息
#[derive(Debug)]
pub struct EPollItem {
    data: OwnedBox<EPollItemData>,
}

impl core::ops::Deref for EPollItem {
    type Target = EPollItemData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RegistrationOrigin {
    User,
    PollAdapter,
}

#[derive(Debug)]
pub struct EPollItemData {
    pub(crate) registration_id: u64,
    sources: SpinLock<SourceLinks>,
    /// 对应的Epoll
    pub(super) epoll: Weak<Mutex<EventPoll>>,
    /// 直接引用 EventPoll 的 ready_state，使回调路径绕过外层 Mutex。
    /// 对标 Linux 中 ep_poll_callback 仅获取 ep->lock 而不获取 ep->mtx 的设计。
    membership: ReadyMembership,
    // IRQ callbacks only inspect the mask. The owning EventPoll mutex
    // serializes MOD and delivery, including access to the user cookie.
    interest: AtomicU32,
    user_data: AtomicU64,
    /// 对应的文件
    pub(super) file: Weak<File>,
    pub(super) key: EPollKey,
    /// Whether callbacks may still publish this registration to the ready list.
    pub(super) active: AtomicBool,
    pub(super) origin: RegistrationOrigin,
}

impl EPollItem {
    pub(super) fn try_new(
        creator: &Arc<ObjectAccount>,
        epoll: Weak<Mutex<EventPoll>>,
        ready_state: Weak<SpinLock<ReadyState>>,
        key: EPollKey,
        events: EPollEvent,
        file: &Arc<File>,
        origin: RegistrationOrigin,
    ) -> Result<Arc<Self>, MemoryAllocationError> {
        let registration_id = NEXT_REGISTRATION_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::EOVERFLOW)?;
        // File close tracking always needs one node. Only a pipe can
        // register both read and write sources on the same description.
        let sources = if file.file_type() == FileType::Pipe {
            SourceLinks::prepare::<SOURCE_LINKS>(creator, registration_id)?
        } else {
            SourceLinks::prepare::<2>(creator, registration_id)?
        };
        let membership = ReadyMembership::prepare(creator, ready_state)?;
        let body = OwnedBox::<EPollItemData>::prepare(creator, KernelByteKind::SlabUnreclaimable)?
            .try_allocate()
            .map_err(|_| SystemError::ENOMEM)?;
        let data = body.init(EPollItemData {
            registration_id,
            sources: SpinLock::new(sources),
            epoll,
            membership,
            key,
            interest: AtomicU32::new(events.events),
            user_data: AtomicU64::new(events.data),
            file: Arc::downgrade(file),
            active: AtomicBool::new(true),
            origin,
        });
        Arc::try_new(Self { data }).map_err(|_| SystemError::ENOMEM.into())
    }

    pub(super) fn ready_state(&self) -> Option<Arc<SpinLock<ReadyState>>> {
        self.membership.owner.upgrade()
    }

    pub(super) fn ready_links<'a>(
        &'a self,
        guard: &'a mut SpinLockGuard<'_, ReadyState>,
    ) -> &'a mut ReadyLinks {
        assert!(guard.holds(self.membership.owner.as_ptr()));
        // SAFETY: The owner check excludes every other lock. The exclusive
        // guard borrow prevents a second access until this borrow ends.
        unsafe { &mut *self.membership.links.get() }
    }

    pub(crate) fn take_source_node(self: &Arc<Self>) -> SourceNode {
        let mut links = self.sources.lock_irqsave();
        let mut node = links
            .sources
            .iter_mut()
            .find_map(Option::take)
            .expect("registration source count exceeds prepared pipe+File bound");
        node.value_mut().item = Some(self.clone());
        node
    }

    pub(crate) fn return_source_node(&self, mut node: SourceNode) {
        // Retire the published strong pin only after releasing links. A spare
        // node must never hold a strong reference back to its own item.
        let published_pin = node.value_mut().item.take();
        let mut links = self.sources.lock_irqsave();
        *links
            .sources
            .iter_mut()
            .find(|node| node.is_none())
            .expect("source node returned twice") = Some(node);
        drop(links);
        drop(published_pin);
    }

    pub fn epoll(&self) -> Weak<Mutex<EventPoll>> {
        self.epoll.clone()
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn deactivate(&self) {
        self.active.store(false, Ordering::Relaxed);
    }

    pub(super) fn interest(&self) -> EPollEventType {
        EPollEventType::from_bits_truncate(self.interest.load(Ordering::Acquire))
    }

    /// Caller holds the owning EventPoll mutex throughout delivery.
    pub(super) fn user_data(&self) -> u64 {
        self.user_data.load(Ordering::Relaxed)
    }

    /// Called under the owning EventPoll mutex, before polling the source.
    pub(super) fn modify(&self, event: &EPollEvent) {
        self.user_data.store(event.data, Ordering::Relaxed);
        self.interest.store(event.events, Ordering::Release);
        // Pair with dispatch_notifications. Either this poll must see the
        // source change or its callback must see the new interest mask.
        fence(Ordering::SeqCst);
    }

    /// Only successful delivery under the EventPoll mutex consumes ONESHOT.
    pub(super) fn disable_oneshot(&self, registered: EPollEventType) {
        self.interest.store(
            registered
                .intersection(EPollEventType::EP_PRIVATE_BITS)
                .bits(),
            Ordering::Release,
        );
    }

    pub fn file(&self) -> Weak<File> {
        self.file.clone()
    }

    pub(crate) fn key(&self) -> EPollKey {
        self.key
    }

    /// Poll a file pinned by the caller across the instance lock.
    pub(super) fn ep_item_poll(file: &File, interest: EPollEventType) -> EPollEventType {
        let ready = if file.is_always_ready() {
            Self::default_poll_mask()
        } else {
            match file.poll() {
                Ok(events) => EPollEventType::from_bits_truncate(events as u32),
                Err(_) => return EPollEventType::empty(),
            }
        };
        ready.intersection(interest)
    }

    /// 返回默认的poll掩码，用于不支持poll的普通文件
    ///
    /// 对应Linux内核的 DEFAULT_POLLMASK (POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM)
    #[inline]
    pub(super) fn default_poll_mask() -> EPollEventType {
        PollFlags::DEFAULT_POLLMASK.into()
    }
}
