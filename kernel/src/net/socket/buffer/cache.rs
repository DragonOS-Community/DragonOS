//! Keep at most one pair of byte buffers mapped between short connections.
//! A cached buffer owns its actual receipt on the permanent root account.
//! Only the outer socket wrapper may offer storage back to this cache.

use super::{heap, SockAccount, SockBufferBody};
use crate::{
    arch::mm::LockedFrameAllocator,
    libs::spinlock::SpinLock,
    mm::{allocation::task_context, allocator::watermark::ZonePressureSnapshot},
};
use alloc::sync::Arc;
use core::alloc::Layout;

mod fixed;
pub(super) use fixed::{fixed_charge, try_fixed};

pub(super) const MAX_BYTES: usize = 128 * 1024;
const SLOTS: usize = 2;

type Buffer = SockBufferBody<u8>;

struct Entry {
    buffer: Buffer,
    known_zero: bool,
}

struct Cache {
    owner: Option<Arc<SockAccount>>,
    buffers: [Option<Entry>; SLOTS],
    pending: usize,
    generation: usize,
}

static CACHE: Pool = Pool::new();

struct Pool(SpinLock<Cache>);

impl Pool {
    const fn new() -> Self {
        Self(SpinLock::new(Cache {
            owner: None,
            buffers: [None, None],
            pending: 0,
            generation: 0,
        }))
    }

    fn take(&self, target: &Arc<SockAccount>, len: usize) -> Option<Buffer> {
        if len > MAX_BYTES
            || heap::HeapPlan::preferred(Layout::array::<u8>(len).ok()?) != heap::HeapPlan::Virtual
        {
            return None;
        }
        let Entry {
            mut buffer,
            known_zero,
        } = {
            let mut cache = self.0.lock_irqsave();
            if cache.owner.is_none() {
                // Prepare the permanent stock on demand, never during destruction.
                drop(cache);
                let root = crate::cgroup::cgroup_root_node().memory_account();
                let owner = Arc::try_new(SockAccount::prepare(&root).ok()?).ok()?;
                self.0
                    .lock_irqsave()
                    .owner
                    .get_or_insert_with(|| owner.clone());
                return None;
            }
            cache
                .buffers
                .iter_mut()
                .find(|b| b.as_ref().is_some_and(|b| b.buffer.storage.len() == len))?
                .take()?
        };
        let receipt = buffer.charge.as_mut().expect("cached buffer receipt");
        SockAccount::transfer_birth_receipts(&mut [receipt], target).ok()?;
        if !known_zero {
            buffer.storage.fill(0);
        }
        Some(buffer)
    }

    fn offer(&self, buffer: &mut Buffer, has_headroom: impl FnOnce() -> bool) {
        self.offer_inner(buffer, false, has_headroom);
    }

    fn offer_inner(
        &self,
        buffer: &mut Buffer,
        known_zero: bool,
        has_headroom: impl FnOnce() -> bool,
    ) {
        if buffer.storage.len() > MAX_BYTES
            || !heap::is_virtual(buffer.storage.as_ptr().cast_mut())
            || !task_context()
        {
            return;
        }
        let (owner, generation, retired) = {
            let mut cache = self.0.lock_irqsave();
            let Some(owner) = cache.owner.clone() else {
                return;
            };
            let retired = if cache.pending + cache.buffers.iter().flatten().count() >= SLOTS {
                // Keep the last pair even when RX and TX have different sizes.
                // An identical full pool needs no replacement.
                if cache.pending != 0
                    || cache
                        .buffers
                        .iter()
                        .flatten()
                        .all(|b| b.buffer.storage.len() == buffer.storage.len())
                {
                    return;
                }
                cache.buffers[0].take()
            } else {
                None
            };
            cache.pending += 1;
            (owner, cache.generation, retired)
        };
        drop(retired);
        // Do not nest pool, buddy, or charge locks. A concurrent drain invalidates
        // publication even when it races the transfer to the root account.
        let receipt = buffer.charge.as_mut().expect("live buffer receipt");
        let admitted =
            has_headroom() && SockAccount::transfer_birth_receipts(&mut [receipt], &owner).is_ok();
        let mut cache = self.0.lock_irqsave();
        cache.pending -= 1;
        if admitted && cache.generation == generation {
            // Publish newest last, preserving the order of surviving entries.
            let slots = &mut cache.buffers;
            let hole = slots
                .iter()
                .position(Option::is_none)
                .expect("reserved buffer slot");
            slots[hole..].rotate_left(1);
            slots[SLOTS - 1] = Some(Entry {
                known_zero,
                buffer: Buffer {
                    storage: core::mem::take(&mut buffer.storage),
                    charge: buffer.charge.take(),
                },
            });
        }
    }

    fn drain_under_pressure(&self, pressure: ZonePressureSnapshot) -> bool {
        pressure.total_deficit() != 0 && self.drain()
    }

    /// Release outside the spin lock so normal teardown can synchronize mappings.
    fn drain(&self) -> bool {
        let old = {
            let mut cache = self.0.lock_irqsave();
            cache.generation = cache.generation.wrapping_add(1);
            core::mem::take(&mut cache.buffers)
        };
        let released = old.iter().any(Option::is_some);
        drop(old);
        released
    }
}

pub(super) fn take(target: &Arc<SockAccount>, len: usize) -> Option<Buffer> {
    CACHE.take(target, len)
}
pub(super) fn offer(buffer: &mut Buffer) {
    CACHE.offer(buffer, has_headroom)
}

fn has_headroom() -> bool {
    LockedFrameAllocator::pressure_snapshot().total_deficit() == 0
}
pub(crate) fn drain_under_pressure(pressure: ZonePressureSnapshot) -> bool {
    task_context() && CACHE.drain_under_pressure(pressure)
}

pub(crate) fn drain() -> bool {
    task_context() && CACHE.drain()
}

#[cfg(all(
    feature = "mm_selftest",
    any(target_arch = "x86_64", target_arch = "riscv64")
))]
pub(crate) fn selftest() -> bool {
    use crate::cgroup::memory::accounting::{MemoryAccount, MemoryPolicy};
    use core::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0x0299_2000_0000_0000);
    fn run() -> Option<bool> {
        let root = MemoryAccount::new(NEXT.fetch_add(1, Ordering::Relaxed), None).ok()?;
        let leaf =
            MemoryAccount::new(NEXT.fetch_add(1, Ordering::Relaxed), Some(root.clone())).ok()?;
        let stock = Arc::new(SockAccount::prepare(&leaf).ok()?);
        let pool = Pool::new();
        pool.0.lock_irqsave().owner = Some(Arc::new(SockAccount::prepare(&root).ok()?));
        let len = 4 * <crate::arch::MMArch as crate::mm::MemoryManagementArch>::PAGE_SIZE + 17;
        let allocate = |len| {
            let layout = Layout::array::<u8>(len).ok()?;
            let (plan, mut receipt) = heap::socket_plan(&stock, layout).ok()?;
            let storage = heap::zeroed_socket_bytes(plan, len, &mut receipt).ok()?;
            Some(Buffer {
                storage,
                charge: Some(receipt),
            })
        };
        let mut buffer = allocate(len)?;
        let address = buffer.storage.as_ptr();
        buffer.storage.fill(0x71);
        let pages = leaf.current_pages();
        pool.offer(&mut buffer, || false);
        if buffer.charge.is_none() || leaf.current_pages() != pages {
            return Some(false);
        }
        pool.offer(&mut buffer, || true);
        if buffer.charge.is_some()
            || pages == 0
            || leaf.current_pages() != 0
            || root.current_pages() != pages
            || pool.take(&stock, len - 1).is_some()
        {
            return Some(false);
        }
        if pool.drain_under_pressure(ZonePressureSnapshot::default()) {
            return Some(false);
        }
        let mut reused = pool.take(&stock, len)?;
        if reused.storage.as_ptr() != address
            || reused.storage.iter().any(|b| *b != 0)
            || leaf.current_pages() != pages
            || root.current_pages() != pages
        {
            return Some(false);
        }
        pool.offer(&mut reused, || true);
        if reused.charge.is_some() {
            return Some(false);
        }
        let creator = super::ObjectAccount::new_for_selftest(&leaf).ok()?;
        let mut owner = super::try_owned_buffer_with(
            &stock,
            &creator,
            len,
            || pool.take(&stock, len),
            heap::zeroed_socket_bytes,
        )
        .ok()?;
        if owner.as_ref().as_ref().as_ptr() != address {
            return Some(false);
        }
        let data = owner.as_mut().as_mut();
        data[0] = 0x13;
        data[len - 1] = 0x37;
        let live = owner
            .as_mut()
            .as_any_mut()
            .downcast_mut::<super::SockBuffer<u8>>()?;
        pool.offer(&mut live.body, || true);
        if live.body.charge.is_some() {
            return Some(false);
        }
        drop(owner);
        let peer =
            MemoryAccount::new(NEXT.fetch_add(1, Ordering::Relaxed), Some(root.clone())).ok()?;
        let target = Arc::new(SockAccount::prepare(&peer).ok()?);
        let mut transferred = pool.take(&target, len)?;
        if transferred.storage.as_ptr() != address
            || transferred.storage.iter().any(|b| *b != 0)
            || peer.current_pages() != pages
            || leaf.current_pages() != 0
        {
            return Some(false);
        }
        pool.offer(&mut transferred, || true);
        if transferred.charge.is_some() || peer.current_pages() != 0 {
            return Some(false);
        }
        let mut second = allocate(len)?;
        let mut excess = allocate(len)?;
        // One slot is occupied, the other reserved by this return.
        pool.offer(&mut second, || {
            pool.offer(&mut excess, || true);
            true
        });
        if excess.charge.is_none() {
            return Some(false);
        }
        pool.offer(&mut excess, || true);
        if second.charge.is_some()
            || excess.charge.is_none()
            || !pool.drain_under_pressure(ZonePressureSnapshot {
                normal_deficit: 1,
                ..Default::default()
            })
            || pool.drain()
        {
            return Some(false);
        }
        pool.offer(&mut excess, || {
            // Pressure in either zone must invalidate an in-flight return
            // even when there is no published buffer to release yet.
            pool.drain_under_pressure(ZonePressureSnapshot {
                dma32_deficit: 1,
                ..Default::default()
            });
            true
        });
        if excess.charge.is_none() || pool.drain() {
            return Some(false);
        }
        drop(excess);
        // A spare slot accommodates a different size without eviction.
        let mut a = allocate(len)?;
        let mut b = allocate(len - 1)?;
        pool.offer(&mut a, || true);
        pool.offer(&mut b, || true);
        for size in [len, len - 1, len, len - 1] {
            let mut hit = pool.take(&stock, size)?;
            if hit.storage.len() != size {
                return Some(false);
            }
            pool.offer(&mut hit, || true);
        }
        // Fill both slots with the new size, then switch back as a pair.
        let mut other = allocate(len - 1)?;
        pool.offer(&mut other, || true);
        if other.charge.is_some() || pool.take(&stock, len).is_some() {
            return Some(false);
        }
        let mut bytes = 0;
        for _ in 0..2 {
            let mut next = allocate(len)?;
            bytes += next.charge.as_ref()?.bytes();
            pool.offer(&mut next, || true);
            if next.charge.is_some() {
                return Some(false);
            }
        }
        // A socket stock rounds the aggregate of its receipts once.
        let page_size = <crate::arch::MMArch as crate::mm::MemoryManagementArch>::PAGE_SIZE;
        if root.current_pages() != bytes.div_ceil(page_size as u64)
            || pool.take(&stock, len - 1).is_some()
        {
            return Some(false);
        }
        // Start each switch with two old buffers. Take both new sizes
        // before returning either so a single hit cannot mask a miss.
        for pair in [[len - 1, len], [len, len - 1], [len - 1, len - 2]] {
            for size in pair {
                pool.offer(&mut allocate(size)?, || true);
            }
            let rx = pool.take(&stock, pair[0])?;
            let tx = pool.take(&stock, pair[1])?;
            if rx.storage.len() != pair[0] || tx.storage.len() != pair[1] {
                return Some(false);
            }
            for _ in 0..2 {
                pool.offer(&mut allocate(len)?, || true);
            }
        }
        // A drain during replacement must revoke the pending publication.
        let mut racing = allocate(len - 1)?;
        let mut drained = false;
        pool.offer(&mut racing, || {
            drained = pool.drain();
            true
        });
        if !drained || racing.charge.is_none() || pool.drain() {
            return Some(false);
        }
        drop(racing);
        if root.current_pages() != 0 {
            return Some(false);
        }
        if !fixed::selftest(&pool, &stock, &target, &creator)? || root.current_pages() != 0 {
            return Some(false);
        }
        let mut last = allocate(len)?;
        pool.offer(&mut last, || true);
        if last.charge.is_some() {
            return Some(false);
        }
        leaf.set_policy(MemoryPolicy {
            max: Some(0),
            ..MemoryPolicy::default()
        });
        Some(
            pool.take(&stock, len).is_none()
                && root.current_pages() == 0
                && leaf.current_pages() == 0,
        )
    }
    run().unwrap_or(false)
}
