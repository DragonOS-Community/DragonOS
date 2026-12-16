//! Accounted epoll registration entity; event ABI and readiness stay in their modules.
use super::{
    event_poll::{EPollItemList, EPollKey, EventPoll, ReadyState},
    EPollEvent, EPollEventType,
};
use crate::{
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
        owned::OwnedBox,
    },
    filesystem::{poll::PollFlags, vfs::file::File},
    libs::{
        mutex::Mutex,
        prepared_queue::{Node, Queue},
        rbtree::PreparedNode,
        spinlock::SpinLock,
    },
    mm::allocation::MemoryAllocationError,
};
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use system_error::SystemError;

/// Source registrations are bounded by pipe read + write and File close tracking.
const SOURCE_LINKS: usize = 3;
static NEXT_REGISTRATION_ID: AtomicU64 = AtomicU64::new(1);

/// Receipt follows each physical node, including detached retirement queues.
#[derive(Debug)]
pub(crate) struct Registration {
    pub(crate) item: Weak<EPollItem>,
    // Only published source nodes hold a strong owner. File's final-close
    // drain must remain able to unregister even if epoll closes concurrently.
    // Unpublished/returned nodes (owned by the item itself) never hold this pin.
    pub(crate) published_pin: Option<Arc<EPollItem>>,
    _charge: ObjectCharge,
}
pub(crate) type SourceNode = PreparedNode<u64, Registration>;
pub(crate) type ReadyNode = Box<Node<Registration>>;
pub(crate) type ReadyQueue = Queue<Registration>;

// These receipts move out of their nodes before destruction. Keep the nodes
// within the default heap's synchronous direct policy; large owners use the
// explicit receipt-transfer helpers instead.
const _: () = {
    let source = SourceNode::allocation_layout();
    let ready = Node::<Registration>::allocation_layout();
    assert!(!crate::mm::allocator::heap::HeapPlan::prefers_virtual_layout(source));
    assert!(!crate::mm::allocator::heap::HeapPlan::prefers_virtual_layout(ready));
};

#[derive(Debug)]
pub(crate) struct RegistrationLinks {
    sources: [Option<SourceNode>; SOURCE_LINKS],
    pub(crate) spare: ReadyQueue,
    // Access only with this item's owning ReadyState lock held.
    pub(crate) ready: bool,
    pub(crate) overflow: bool,
}

impl RegistrationLinks {
    fn prepare(creator: &Arc<ObjectAccount>, id: u64) -> Result<Self, MemoryAllocationError> {
        let mut links = Self {
            sources: core::array::from_fn(|_| None),
            spare: Queue::new(),
            ready: false,
            overflow: false,
        };
        for slot in &mut links.sources {
            let charge = creator.try_charge_allocation(
                KernelByteKind::SlabUnreclaimable,
                SourceNode::allocation_layout(),
            )?;
            *slot = Some(
                SourceNode::try_new(
                    id,
                    Registration {
                        item: Weak::new(),
                        published_pin: None,
                        _charge: charge,
                    },
                )
                .map_err(|_| SystemError::ENOMEM)?,
            );
        }
        for _ in 0..2 {
            let charge = creator.try_charge_allocation(
                KernelByteKind::SlabUnreclaimable,
                Node::<Registration>::allocation_layout(),
            )?;
            links.spare.push_node(Node::try_new(Registration {
                item: Weak::new(),
                published_pin: None,
                _charge: charge,
            })?);
        }
        Ok(links)
    }
}

impl Drop for RegistrationLinks {
    fn drop(&mut self) {
        for slot in &mut self.sources {
            if let Some(node) = slot.take() {
                drop(node.into_pair());
            }
        }
        while let Some(node) = self.spare.pop_node() {
            drop(node.into_value());
        }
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

#[derive(Debug)]
pub struct EPollItemData {
    pub(crate) registration_id: u64,
    pub(crate) links: SpinLock<RegistrationLinks>,
    /// 对应的Epoll
    pub(super) epoll: Weak<Mutex<EventPoll>>,
    /// 直接引用 EventPoll 的 ready_state，使回调路径绕过外层 Mutex。
    /// 对标 Linux 中 ep_poll_callback 仅获取 ep->lock 而不获取 ep->mtx 的设计。
    pub(super) ready_state: Weak<SpinLock<ReadyState>>,
    /// 直接引用 EventPoll 的 poll_epitems，使嵌套 epoll 的向上传播无需获取外层 Mutex。
    pub(super) poll_epitems: Weak<EPollItemList>,
    // IRQ callbacks only inspect the mask. The owning EventPoll mutex
    // serializes MOD and delivery, including access to the user cookie.
    interest: AtomicU32,
    user_data: AtomicU64,
    /// 对应的文件
    pub(super) file: Weak<File>,
    pub(super) key: EPollKey,
    /// Whether callbacks may still publish this registration to the ready list.
    pub(super) active: AtomicBool,
}

impl EPollItem {
    pub(super) fn try_new(
        creator: &Arc<ObjectAccount>,
        epoll: Weak<Mutex<EventPoll>>,
        ready_state: Weak<SpinLock<ReadyState>>,
        poll_epitems: Weak<EPollItemList>,
        key: EPollKey,
        events: EPollEvent,
        file: Weak<File>,
    ) -> Result<Arc<Self>, MemoryAllocationError> {
        let registration_id = NEXT_REGISTRATION_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::EOVERFLOW)?;
        let links = RegistrationLinks::prepare(creator, registration_id)?;
        let body = OwnedBox::<EPollItemData>::prepare(creator, KernelByteKind::SlabUnreclaimable)?
            .try_allocate()
            .map_err(|_| SystemError::ENOMEM)?;
        let data = body.init(EPollItemData {
            registration_id,
            links: SpinLock::new(links),
            epoll,
            ready_state,
            poll_epitems,
            key,
            interest: AtomicU32::new(events.events),
            user_data: AtomicU64::new(events.data),
            file,
            active: AtomicBool::new(true),
        });
        Arc::try_new(Self { data }).map_err(|_| SystemError::ENOMEM.into())
    }

    pub(crate) fn take_source_node(self: &Arc<Self>) -> SourceNode {
        let mut links = self.links.lock_irqsave();
        let mut node = links
            .sources
            .iter_mut()
            .find_map(Option::take)
            .expect("registration source count exceeds prepared pipe+File bound");
        node.value_mut().item = Arc::downgrade(self);
        node.value_mut().published_pin = Some(self.clone());
        node
    }

    pub(crate) fn return_source_node(&self, mut node: SourceNode) {
        // Retire the published strong pin only after releasing links. A spare
        // node must never hold a strong reference back to its own item.
        let published_pin = node.value_mut().published_pin.take();
        let mut links = self.links.lock_irqsave();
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

    /// ## 通过epoll_item来执行绑定文件的poll方法，并获取到感兴趣的事件
    ///
    /// 返回与用户注册的事件掩码相交的就绪事件
    pub(super) fn ep_item_poll(&self, interest: EPollEventType) -> EPollEventType {
        let Some(file) = self.file.upgrade() else {
            return EPollEventType::empty();
        };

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
