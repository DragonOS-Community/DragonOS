use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::mem::MaybeUninit;

use device_output_buffer::BufferError;
use log::{debug, info, warn};
use system_error::SystemError;
use virtio_drivers::{
    transport::{DeviceStatus, Transport},
    Error as VirtioError, PAGE_SIZE,
};

use crate::filesystem::page_cache::PageCacheReadDmaReservation;
use crate::{
    arch::MMArch,
    driver::virtio::{
        transport::VirtIOTransport, virtio_drivers_error_to_system_error,
        virtio_fs::VirtioFsInstance,
    },
    mm::{MemoryManagementArch, VirtAddr},
    process::{kthread::KernelThreadClosure, kthread::KernelThreadMechanism},
    time::{sleep::nanosleep, PosixTimeSpec},
};

use super::super::{
    conn::{FuseConn, FuseReplyCapacitySource, FuseReplyContract, FuseRequest},
    protocol::{
        fuse_pack_struct, fuse_read_struct, FuseInHeader, FuseOutHeader, FuseWriteIn, FUSE_DESTROY,
        FUSE_FORGET, FUSE_INTERRUPT, FUSE_READ, FUSE_WRITE,
    },
    stats, trace,
};
use super::{
    queue::{create_queue, wait_transport_reset_complete, VirtioFsQueue},
    reply::{DeviceOutputBuffer, ResponseBufferPool, VirtioFsReplyStorage},
    VIRTIOFS_MAX_REQUEST_SIZE,
};
use crate::filesystem::fuse::reply::FuseReply;

const FUSE_HEADER_OVERHEAD: usize = 4;
const FUSE_MAX_MAX_PAGES: usize = 256;
const VIRTIOFS_POLL_NS: i64 = 1_000_000;
const VIRTIOFS_PUMP_BUDGET: usize = 64;
const VIRTIOFS_COMPLETE_BUDGET: usize = 64;
const VIRTIOFS_HIPRIO_COMPLETE_BUDGET: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueKind {
    Hiprio,
    Request(usize),
}

/// Publishes one transport completion before retiring its inflight gauge on
/// every return path following a successful `pop_used`.
struct InflightStatsRetireGuard {
    kind: stats::VirtioFsQueueKind,
    used_len: usize,
    noreply: bool,
    completion_published: bool,
}

impl InflightStatsRetireGuard {
    fn new(kind: stats::VirtioFsQueueKind, used_len: usize, noreply: bool) -> Self {
        Self {
            kind,
            used_len,
            noreply,
            completion_published: false,
        }
    }

    fn publish_completion(&mut self) {
        if !self.completion_published {
            stats::on_virtiofs_completed(self.used_len, self.noreply);
            self.completion_published = true;
        }
    }
}

impl Drop for InflightStatsRetireGuard {
    fn drop(&mut self) {
        self.publish_completion();
        stats::on_virtiofs_inflight_remove(self.kind, 1);
    }
}

#[derive(Debug)]
struct PendingReq {
    req: Arc<FuseRequest>,
    unique: u64,
    opcode: u32,
    noreply: bool,
    queue: QueueKind,
}

#[derive(Debug)]
struct InflightReq {
    pending: Option<PendingReq>,
    output: Option<VirtioFsOutput>,
    retained_capacity: Option<usize>,
    descriptor_live: bool,
}

#[derive(Debug)]
enum VirtioFsOutput {
    Contiguous(DeviceOutputBuffer),
    ReadPages {
        header: DeviceOutputBuffer,
        target: Arc<PageCacheReadDmaReservation>,
    },
}

/// One bridge-thread-local descriptor-list backing, prepared before activation.
/// The backing is never read as static references. Each operation initializes
/// and borrows only a short-lived prefix tied to its exact output owner.
struct OutputDmaSlices {
    slots: Vec<MaybeUninit<&'static mut [u8]>>,
}

impl OutputDmaSlices {
    fn try_new(max_pages: usize) -> Result<Self, SystemError> {
        if max_pages == 0 || max_pages > FUSE_MAX_MAX_PAGES {
            return Err(SystemError::EINVAL);
        }
        let count = max_pages + 1; // Response header followed by candidate pages.
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(count)
            .map_err(|_| SystemError::ENOMEM)?;
        slots.resize_with(count, MaybeUninit::uninit);
        Ok(Self { slots })
    }

    fn max_pages(&self) -> usize {
        self.slots.len() - 1
    }

    fn borrow_slots(&mut self) -> &mut [MaybeUninit<&mut [u8]>] {
        // SAFETY: MaybeUninit has the same layout for both reference lifetimes.
        // No old contents are read, and no static reference is ever constructed.
        // Exclusive access to the backing lasts until the returned view ends.
        unsafe { core::slice::from_raw_parts_mut(self.slots.as_mut_ptr().cast(), self.slots.len()) }
    }
}

/// # Safety
/// Every slot must contain a valid, distinct slice borrowed for this view.
unsafe fn initialized_output_slices<'a>(
    slots: &'a mut [MaybeUninit<&'a mut [u8]>],
) -> &'a mut [&'a mut [u8]] {
    // SAFETY: The caller initialized this complete prefix. MaybeUninit has the
    // same layout as its payload; the backing cannot be reused during the view.
    unsafe { core::slice::from_raw_parts_mut(slots.as_mut_ptr().cast(), slots.len()) }
}

impl VirtioFsOutput {
    fn writable_len(&self) -> usize {
        match self {
            Self::Contiguous(rsp) => rsp.writable_len(),
            Self::ReadPages { header, target } => header.writable_len() + target.payload_capacity(),
        }
    }

    unsafe fn dma_slices<'a>(
        &'a mut self,
        scratch: &'a mut OutputDmaSlices,
        submission: bool,
    ) -> Result<&'a mut [&'a mut [u8]], SystemError> {
        let count = match self {
            Self::Contiguous(_) => 1,
            Self::ReadPages { target, .. } => target
                .page_count()
                .checked_add(1)
                .ok_or(SystemError::EINVAL)?,
        };
        if count > scratch.slots.len() {
            return Err(SystemError::EINVAL);
        }
        let slots = scratch.borrow_slots();
        match self {
            Self::Contiguous(rsp) => {
                let slice = if submission {
                    unsafe { rsp.submission_dma_slice(response_buffer_virt_to_phys) }
                } else {
                    unsafe { rsp.retirement_dma_slice(response_buffer_virt_to_phys) }
                }
                .map_err(|_| SystemError::EIO)?;
                slots[0].write(slice);
            }
            Self::ReadPages { header, target } => {
                let descriptors = target.descriptors();
                if descriptors.len() != count - 1 {
                    return Err(SystemError::EIO);
                }
                let header = if submission {
                    unsafe { header.submission_dma_slice(response_buffer_virt_to_phys) }
                } else {
                    unsafe { header.retirement_dma_slice(response_buffer_virt_to_phys) }
                }
                .map_err(|_| SystemError::EIO)?;
                slots[0].write(header);
                for (slot, descriptor) in slots[1..count].iter_mut().zip(descriptors) {
                    // SAFETY: the reservation exclusively owns mapping-invisible candidate pages;
                    // their recorded direct-map address and full-page length remain fixed until
                    // this exact descriptor is retired.
                    slot.write(unsafe {
                        core::slice::from_raw_parts_mut(
                            descriptor.vaddr().data() as *mut u8,
                            descriptor.len(),
                        )
                    });
                }
            }
        }
        // SAFETY: Every member of this prefix was initialized above, and each
        // reference remains borrowed from the exact output owner for 'a. The
        // shared lifetime also prevents scratch reuse until queue access ends.
        Ok(unsafe { initialized_output_slices(&mut slots[..count]) })
    }
}

impl InflightReq {
    fn new(
        pending: PendingReq,
        output: Option<VirtioFsOutput>,
        retained_capacity: Option<usize>,
    ) -> Self {
        Self {
            pending: Some(pending),
            output,
            retained_capacity,
            descriptor_live: false,
        }
    }

    fn pending(&self) -> &PendingReq {
        self.pending
            .as_ref()
            .expect("inflight request must own pending metadata")
    }

    fn mark_submitted(&mut self) {
        // Queue acceptance is the DMA ownership commit point. From here on Drop must quarantine
        // every owner even if an internal state assertion unexpectedly fails.
        self.descriptor_live = true;
        if let Some(output) = self.output.as_mut() {
            match output {
                VirtioFsOutput::Contiguous(rsp) => rsp.mark_submitted(),
                VirtioFsOutput::ReadPages { header, target } => {
                    header.mark_submitted();
                    target
                        .mark_submitted()
                        .expect("direct-read target must remain Prepared until queue acceptance");
                }
            }
        }
    }

    fn mark_completed(&mut self) {
        debug_assert!(self.descriptor_live);
        self.descriptor_live = false;
    }

    unsafe fn mark_reset_retired_after_detach(&mut self) -> Result<(), BufferError> {
        debug_assert!(self.descriptor_live);
        if let Some(output) = self.output.as_mut() {
            match output {
                VirtioFsOutput::Contiguous(rsp) => unsafe { rsp.retire_after_reset_and_detach()? },
                VirtioFsOutput::ReadPages { header, target } => {
                    unsafe { header.retire_after_reset_and_detach()? };
                    target
                        .mark_reset_retired()
                        .map_err(|_| BufferError::InvalidState)?;
                    let _ = target.rollback(SystemError::EIO);
                }
            }
        }
        self.descriptor_live = false;
        Ok(())
    }
}

impl Drop for InflightReq {
    fn drop(&mut self) {
        if !self.descriptor_live {
            return;
        }
        // A live descriptor references both the request and optional response allocation. If a
        // future error path drops the token owner without a successful pop or reset detach, leak
        // both owners rather than freeing DMA-visible memory.
        if let Some(pending) = self.pending.take() {
            core::mem::forget(pending);
        }
        if let Some(output) = self.output.take() {
            if let VirtioFsOutput::ReadPages { target, .. } = &output {
                let _ = target.detach_mapping_for_quarantine();
            }
            core::mem::forget(output);
        }
        stats::on_virtiofs_dma_owner_quarantined();
    }
}

#[derive(Debug, Default)]
struct QueueBlockState {
    blocked: bool,
    completion_seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplyCreditBlockedHead {
    token: u16,
    required_capacity: usize,
}

fn response_buffer_virt_to_phys(vaddr: usize) -> Option<usize> {
    // SAFETY: DeviceOutputBuffer retains an explicit PhysicalBox allocation.
    // Its stable slab/buddy backing belongs to the architecture direct map.
    unsafe { MMArch::virt_2_phys(VirtAddr::new(vaddr)) }.map(|paddr| paddr.data())
}

fn cleanup_created_queues(
    transport: &mut VirtIOTransport,
    hiprio_idx: u16,
    request_indices: &[u16],
) -> bool {
    transport.set_status(DeviceStatus::empty());
    if !wait_transport_reset_complete(transport) {
        return false;
    }

    core::iter::once(hiprio_idx)
        .chain(request_indices.iter().copied())
        .all(|idx| transport.retire_reset_queue(idx))
}

fn put_transport_after_start_failure(
    instance: &Arc<VirtioFsInstance>,
    session_id: u64,
    mut transport: VirtIOTransport,
    hiprio_vq: VirtioFsQueue,
    request_vqs: Vec<VirtioFsQueue>,
    hiprio_idx: u16,
    request_indices: &[u16],
) {
    if cleanup_created_queues(&mut transport, hiprio_idx, request_indices) {
        drop(hiprio_vq);
        drop(request_vqs);
        transport.set_status(DeviceStatus::FAILED);
        instance.put_transport_after_session(transport);
    } else {
        warn!(
            "virtiofs bridge: device or queue reset did not complete during start failure cleanup tag='{}' dev={:?}; keep transport unavailable",
            instance.tag(),
            instance.dev_id()
        );
        core::mem::forget(transport);
        core::mem::forget(hiprio_vq);
        core::mem::forget(request_vqs);
        if !instance.release_session_without_transport(session_id) {
            warn!(
                "virtiofs bridge: failed to release quarantined start session id={} tag='{}' dev={:?}",
                session_id,
                instance.tag(),
                instance.dev_id()
            );
        }
    }
}

fn reset_transport_after_start_failure(
    instance: &Arc<VirtioFsInstance>,
    session_id: u64,
    mut transport: VirtIOTransport,
) {
    transport.set_status(DeviceStatus::empty());
    if wait_transport_reset_complete(&transport) {
        transport.set_status(DeviceStatus::FAILED);
        instance.put_transport_after_session(transport);
    } else {
        warn!(
            "virtiofs bridge: device reset did not complete during start failure tag='{}' dev={:?}; keep transport unavailable",
            instance.tag(),
            instance.dev_id()
        );
        core::mem::forget(transport);
        if !instance.release_session_without_transport(session_id) {
            warn!(
                "virtiofs bridge: failed to release quarantined start session id={} tag='{}' dev={:?}",
                session_id,
                instance.tag(),
                instance.dev_id()
            );
        }
    }
}

struct VirtioFsBridgeContext {
    instance: Arc<VirtioFsInstance>,
    conn: Arc<FuseConn>,
    session_id: u64,
    irq_wake_enabled: bool,
    transport: Option<VirtIOTransport>,
    hiprio_vq: Option<VirtioFsQueue>,
    request_vqs: Vec<VirtioFsQueue>,
    hiprio_pending: VecDeque<PendingReq>,
    request_pending: Vec<VecDeque<PendingReq>>,
    hiprio_inflight: BTreeMap<u16, InflightReq>,
    request_inflight: Vec<BTreeMap<u16, InflightReq>>,
    response_pool: ResponseBufferPool,
    output_slices: OutputDmaSlices,
    next_request_slot: usize,
    next_completion_slot: usize,
    hiprio_blocked: QueueBlockState,
    request_blocked: Vec<QueueBlockState>,
    hiprio_reply_blocked: Option<ReplyCreditBlockedHead>,
    request_reply_blocked: Vec<Option<ReplyCreditBlockedHead>>,
}

impl VirtioFsBridgeContext {
    fn release_unsubmitted_output(pool: &ResponseBufferPool, output: Option<VirtioFsOutput>) {
        match output {
            Some(VirtioFsOutput::Contiguous(rsp)) => {
                pool.release(rsp, true);
            }
            Some(VirtioFsOutput::ReadPages { header, .. }) => {
                pool.release(header, true);
            }
            None => {}
        }
    }

    fn poll_pause() {
        let _ = nanosleep(PosixTimeSpec::new(0, VIRTIOFS_POLL_NS));
    }

    fn has_internal_pending(&self) -> bool {
        !self.hiprio_pending.is_empty() || self.request_pending.iter().any(|q| !q.is_empty())
    }

    fn has_inflight(&self) -> bool {
        !self.hiprio_inflight.is_empty() || self.request_inflight.iter().any(|m| !m.is_empty())
    }

    fn has_completion_available(&self) -> bool {
        let hiprio = self.hiprio_vq.as_ref().is_some_and(|queue| {
            queue.can_pop()
                && !self.hiprio_reply_blocked.is_some_and(|blocked| {
                    queue
                        .peek_used()
                        .is_some_and(|token| token == blocked.token)
                })
        });
        hiprio
            || self.request_vqs.iter().enumerate().any(|(slot, queue)| {
                queue.can_pop()
                    && !self.request_reply_blocked.get(slot).is_some_and(|blocked| {
                        blocked.is_some_and(|blocked| {
                            queue
                                .peek_used()
                                .is_some_and(|token| token == blocked.token)
                        })
                    })
            })
    }

    fn reply_blocked_mut(
        &mut self,
        kind: QueueKind,
    ) -> Result<&mut Option<ReplyCreditBlockedHead>, SystemError> {
        match kind {
            QueueKind::Hiprio => Ok(&mut self.hiprio_reply_blocked),
            QueueKind::Request(slot) => self
                .request_reply_blocked
                .get_mut(slot)
                .ok_or(SystemError::EINVAL),
        }
    }

    fn clear_reply_credit_blocked(&mut self) {
        self.hiprio_reply_blocked = None;
        for blocked in &mut self.request_reply_blocked {
            *blocked = None;
        }
    }

    fn has_reply_credit_blocked(&self) -> bool {
        self.hiprio_reply_blocked.is_some()
            || self.request_reply_blocked.iter().any(Option::is_some)
    }

    fn has_queue_full_blocked(&self) -> bool {
        self.hiprio_blocked.blocked || self.request_blocked.iter().any(|state| state.blocked)
    }

    fn can_pump_high_priority(&self) -> bool {
        !self.hiprio_blocked.blocked
    }

    fn has_unblocked_request_slot(&self) -> bool {
        Self::has_unblocked_request_slot_in(&self.request_blocked, self.request_vqs.len())
    }

    fn has_unblocked_request_slot_in(
        request_blocked: &[QueueBlockState],
        request_queue_count: usize,
    ) -> bool {
        (0..request_queue_count).any(|slot| {
            request_blocked
                .get(slot)
                .is_some_and(|state| !state.blocked)
        })
    }

    fn block_state_mut(&mut self, kind: QueueKind) -> Result<&mut QueueBlockState, SystemError> {
        match kind {
            QueueKind::Hiprio => Ok(&mut self.hiprio_blocked),
            QueueKind::Request(slot) => self
                .request_blocked
                .get_mut(slot)
                .ok_or(SystemError::EINVAL),
        }
    }

    fn mark_queue_full_blocked(&mut self, kind: QueueKind) -> Result<(), SystemError> {
        let state = self.block_state_mut(kind)?;
        if !state.blocked {
            stats::on_virtiofs_queue_full_blocked();
        }
        state.blocked = true;
        state.completion_seen = false;
        Ok(())
    }

    fn mark_queue_completion_seen(&mut self, kind: QueueKind) {
        if let Ok(state) = self.block_state_mut(kind) {
            if state.blocked {
                state.completion_seen = true;
            }
        }
    }

    fn push_pending_back(&mut self, pending: PendingReq) -> Result<(), SystemError> {
        match pending.queue {
            QueueKind::Hiprio => self.hiprio_pending.push_back(pending),
            QueueKind::Request(slot) => self
                .request_pending
                .get_mut(slot)
                .ok_or(SystemError::EINVAL)?
                .push_back(pending),
        }
        Ok(())
    }

    fn push_pending_front(&mut self, pending: PendingReq) -> Result<(), SystemError> {
        match pending.queue {
            QueueKind::Hiprio => self.hiprio_pending.push_front(pending),
            QueueKind::Request(slot) => self
                .request_pending
                .get_mut(slot)
                .ok_or(SystemError::EINVAL)?
                .push_front(pending),
        }
        Ok(())
    }

    fn pop_pending_front(&mut self, kind: QueueKind) -> Result<Option<PendingReq>, SystemError> {
        Ok(match kind {
            QueueKind::Hiprio => self.hiprio_pending.pop_front(),
            QueueKind::Request(slot) => self
                .request_pending
                .get_mut(slot)
                .ok_or(SystemError::EINVAL)?
                .pop_front(),
        })
    }

    fn queue_can_retry(&self, kind: QueueKind) -> Result<bool, SystemError> {
        let state = match kind {
            QueueKind::Hiprio => &self.hiprio_blocked,
            QueueKind::Request(slot) => {
                self.request_blocked.get(slot).ok_or(SystemError::EINVAL)?
            }
        };
        Ok(!state.blocked || state.completion_seen)
    }

    fn request_inflight_contains_unique(&self, unique: u64) -> bool {
        self.request_inflight
            .iter()
            .any(|map| map.values().any(|req| req.pending().unique == unique))
    }

    fn hiprio_pending_submit_ready(&self, pending: &PendingReq) -> bool {
        if pending.opcode != FUSE_INTERRUPT {
            return true;
        }

        let target_unique = FuseConn::interrupt_target_unique(pending.unique);
        self.conn.has_processing_request(target_unique)
            && self.request_inflight_contains_unique(target_unique)
    }

    fn pop_ready_hiprio_pending(&mut self) -> Result<Option<PendingReq>, SystemError> {
        if !self.queue_can_retry(QueueKind::Hiprio)? {
            return Ok(None);
        }

        let mut index = 0usize;
        while index < self.hiprio_pending.len() {
            let (opcode, unique) = {
                let pending = self.hiprio_pending.get(index).ok_or(SystemError::EINVAL)?;
                (pending.opcode, pending.unique)
            };

            if opcode == FUSE_INTERRUPT {
                let target_unique = FuseConn::interrupt_target_unique(unique);
                if !self.conn.has_processing_request(target_unique) {
                    self.hiprio_pending.remove(index);
                    stats::on_fuse_requests_aborted(1);
                    continue;
                }
            }

            if self
                .hiprio_pending
                .get(index)
                .is_some_and(|pending| self.hiprio_pending_submit_ready(pending))
            {
                return self
                    .hiprio_pending
                    .remove(index)
                    .map(Some)
                    .ok_or(SystemError::EINVAL);
            }

            index += 1;
        }

        Ok(None)
    }

    fn destroy_barrier_ready(&self, unique: u64) -> bool {
        let request_pending_has_other = self.request_pending.iter().any(|queue| {
            queue
                .iter()
                .any(|pending| pending.opcode != FUSE_DESTROY || pending.unique != unique)
        });
        Self::destroy_barrier_ready_state(
            self.conn.has_pending_requests(),
            !self.hiprio_pending.is_empty(),
            !self.hiprio_inflight.is_empty(),
            self.request_inflight.iter().any(|map| !map.is_empty()),
            request_pending_has_other,
        )
    }

    fn destroy_barrier_ready_state(
        conn_has_pending: bool,
        hiprio_has_pending: bool,
        hiprio_has_inflight: bool,
        request_has_inflight: bool,
        request_pending_has_other: bool,
    ) -> bool {
        !(conn_has_pending
            || hiprio_has_pending
            || hiprio_has_inflight
            || request_has_inflight
            || request_pending_has_other)
    }

    fn pop_pending_for_submit(
        &mut self,
        kind: QueueKind,
    ) -> Result<Option<PendingReq>, SystemError> {
        if matches!(kind, QueueKind::Hiprio) {
            return self.pop_ready_hiprio_pending();
        }
        if !self.queue_can_retry(kind)? {
            return Ok(None);
        }
        if let QueueKind::Request(slot) = kind {
            let pending = self
                .request_pending
                .get(slot)
                .ok_or(SystemError::EINVAL)?
                .front();
            if pending.is_some_and(|pending| {
                pending.opcode == FUSE_DESTROY && !self.destroy_barrier_ready(pending.unique)
            }) {
                return Ok(None);
            }
        }
        self.pop_pending_front(kind)
    }

    fn queue_index(&self, kind: QueueKind) -> Result<u16, SystemError> {
        match kind {
            QueueKind::Hiprio => Ok(self.instance.hiprio_queue_index()),
            QueueKind::Request(slot) => self
                .instance
                .request_queue_index_by_slot(slot)
                .ok_or(SystemError::EINVAL),
        }
    }

    fn trace_queue_fields(kind: QueueKind) -> (u8, u16) {
        match kind {
            QueueKind::Hiprio => (trace::VIRTIOFS_QUEUE_HIPRIO, 0),
            QueueKind::Request(slot) => (trace::VIRTIOFS_QUEUE_REQUEST, slot as u16),
        }
    }

    fn take_inflight(&mut self, kind: QueueKind, token: u16) -> Result<InflightReq, SystemError> {
        match kind {
            QueueKind::Hiprio => self.hiprio_inflight.remove(&token).ok_or(SystemError::EIO),
            QueueKind::Request(slot) => self
                .request_inflight
                .get_mut(slot)
                .ok_or(SystemError::EINVAL)?
                .remove(&token)
                .ok_or(SystemError::EIO),
        }
    }

    fn put_back_inflight(
        &mut self,
        kind: QueueKind,
        token: u16,
        inflight: InflightReq,
    ) -> Result<(), SystemError> {
        let replaced = match kind {
            QueueKind::Hiprio => self.hiprio_inflight.insert(token, inflight),
            QueueKind::Request(slot) => self
                .request_inflight
                .get_mut(slot)
                .ok_or(SystemError::EINVAL)?
                .insert(token, inflight),
        };
        debug_assert!(replaced.is_none());
        Ok(())
    }

    fn complete_request_with_negative_errno(conn: &Arc<FuseConn>, unique: u64, errno: i32) {
        if unique == 0 {
            return;
        }
        if errno <= -512 || errno >= 0 {
            warn!(
                "virtiofs bridge: invalid internal completion errno={} unique={}",
                errno, unique
            );
            return;
        }
        let out_hdr = FuseOutHeader {
            len: core::mem::size_of::<FuseOutHeader>() as u32,
            error: errno,
            unique,
        };
        let payload = fuse_pack_struct(&out_hdr);
        match conn.write_reply(payload) {
            Ok(_) => {}
            Err(SystemError::ENOENT) => {
                debug!(
                    "virtiofs bridge: late internal completion ignored unique={} errno={}",
                    unique, errno
                );
            }
            Err(e) => {
                warn!(
                    "virtiofs bridge: internal completion failed unique={} errno={} err={:?}",
                    unique, errno, e
                );
            }
        }
    }

    fn complete_request_with_error(&self, unique: u64, err: SystemError) {
        Self::complete_request_with_negative_errno(&self.conn, unique, err.to_posix_errno());
    }

    fn terminate_pending_with_error(&self, pending: &PendingReq, err: SystemError) {
        if !pending.noreply {
            self.conn.mark_pending_outcome_unknown(pending.unique);
            self.complete_request_with_error(pending.unique, err);
        }
        if pending.opcode == FUSE_DESTROY {
            self.conn.abort();
        }
    }

    fn terminate_pending_not_submitted(&self, pending: &PendingReq, err: SystemError) {
        if !pending.noreply {
            let _ = self
                .conn
                .complete_pending_never_submitted(pending.unique, err);
        }
        if pending.opcode == FUSE_DESTROY {
            self.conn.abort();
        }
    }

    fn reply_matches_expected_unique(data: &[u8], expected_unique: u64) -> bool {
        matches!(
            fuse_read_struct::<FuseOutHeader>(data),
            Ok(header) if header.unique == expected_unique
        )
    }

    fn choose_unblocked_request_slot_in(
        next_request_slot: &mut usize,
        request_blocked: &[QueueBlockState],
        request_queue_count: usize,
    ) -> Result<usize, SystemError> {
        if request_queue_count == 0 {
            return Err(SystemError::ENODEV);
        }

        for offset in 0..request_queue_count {
            let slot = (*next_request_slot + offset) % request_queue_count;
            let state = request_blocked.get(slot).ok_or(SystemError::EINVAL)?;
            if !state.blocked {
                *next_request_slot = (slot + 1) % request_queue_count;
                return Ok(slot);
            }
        }

        Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
    }

    fn pump_ordinary_requests(&mut self) -> Result<usize, SystemError> {
        let mut pumped = 0usize;
        for _ in 0..VIRTIOFS_PUMP_BUDGET {
            // Keep the rotation unchanged until a request is actually queued.
            let mut next_request_slot = self.next_request_slot;
            let slot = match Self::choose_unblocked_request_slot_in(
                &mut next_request_slot,
                &self.request_blocked,
                self.request_vqs.len(),
            ) {
                Ok(slot) => slot,
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => break,
                Err(e) => return Err(e),
            };

            let req = match self
                .conn
                .dequeue_virtiofs_ordinary_request(VIRTIOFS_MAX_REQUEST_SIZE)
            {
                Ok(req) => req,
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => break,
                Err(e) => return Err(e),
            };
            let opcode = req.opcode();
            let unique = req.unique();
            let noreply = matches!(req.reply_contract(), FuseReplyContract::NoReply);
            debug_assert!(!matches!(opcode, FUSE_FORGET | FUSE_INTERRUPT));
            self.push_pending_back(PendingReq {
                req,
                unique,
                opcode,
                noreply,
                queue: QueueKind::Request(slot),
            })?;
            self.next_request_slot = next_request_slot;
            pumped += 1;
        }
        stats::on_virtiofs_pump_batch(pumped);
        Ok(pumped)
    }

    fn pump_high_priority_requests(&mut self) -> Result<usize, SystemError> {
        let mut pumped = 0usize;
        for _ in 0..VIRTIOFS_PUMP_BUDGET {
            let req = match self
                .conn
                .dequeue_virtiofs_high_priority_request(VIRTIOFS_MAX_REQUEST_SIZE)
            {
                Ok(req) => req,
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => break,
                Err(e) => return Err(e),
            };
            let opcode = req.opcode();
            let unique = req.unique();
            let noreply = matches!(req.reply_contract(), FuseReplyContract::NoReply);
            debug_assert!(matches!(opcode, FUSE_FORGET | FUSE_INTERRUPT));
            self.push_pending_back(PendingReq {
                req,
                unique,
                opcode,
                noreply,
                queue: QueueKind::Hiprio,
            })?;
            pumped += 1;
        }
        stats::on_virtiofs_pump_batch(pumped);
        Ok(pumped)
    }

    fn pump_available_requests(&mut self) -> Result<usize, SystemError> {
        let mut pumped = 0usize;
        if self.can_pump_high_priority() && self.conn.has_pending_high_priority_requests() {
            pumped += self.pump_high_priority_requests()?;
        }
        if self.has_unblocked_request_slot() && self.conn.has_pending_ordinary_requests() {
            pumped += self.pump_ordinary_requests()?;
        }
        Ok(pumped)
    }

    fn submit_one_pending(&mut self, kind: QueueKind) -> Result<bool, SystemError> {
        if !self.conn.is_connected() {
            return Ok(false);
        }
        let queue_idx = self.queue_index(kind)?;
        if self.transport.is_none() {
            return Err(SystemError::EIO);
        }
        match kind {
            QueueKind::Hiprio => {
                if self.hiprio_vq.is_none() {
                    return Err(SystemError::EIO);
                }
            }
            QueueKind::Request(slot) => {
                if slot >= self.request_vqs.len()
                    || slot >= self.request_inflight.len()
                    || slot >= self.request_blocked.len()
                {
                    return Err(SystemError::EINVAL);
                }
            }
        }

        let pending = match self.pop_pending_for_submit(kind)? {
            Some(p) => p,
            None => return Ok(false),
        };
        let retry_after_completion = {
            let state = self.block_state_mut(kind)?;
            state.blocked.then_some(state.completion_seen)
        };
        if let Some(after_completion) = retry_after_completion {
            stats::on_virtiofs_queue_full_retry(after_completion);
        }
        let (queue_kind, queue_slot) = Self::trace_queue_fields(kind);
        let trace_unique = pending.unique;
        let trace_opcode = pending.opcode;
        let req_len = pending.req.bytes().len();
        let read_requested_bytes = if trace_opcode == FUSE_READ {
            match pending.req.reply_contract() {
                FuseReplyContract::Reply {
                    capacity: Some(capacity),
                } => capacity
                    .bytes
                    .checked_sub(core::mem::size_of::<FuseOutHeader>()),
                _ => None,
            }
        } else {
            None
        };
        let write_requested_bytes =
            if trace_opcode == FUSE_WRITE && stats::write_request_stats_enabled() {
                pending
                    .req
                    .bytes()
                    .get(core::mem::size_of::<FuseInHeader>()..)
                    .and_then(|payload| fuse_read_struct::<FuseWriteIn>(payload).ok())
                    .map(|input| input.size as usize)
            } else {
                None
            };
        let queue_size = match kind {
            QueueKind::Hiprio => self.hiprio_vq.as_ref().ok_or(SystemError::EIO)?.size(),
            QueueKind::Request(slot) => self
                .request_vqs
                .get(slot)
                .ok_or(SystemError::EINVAL)?
                .size(),
        };
        let direct_target = pending.req.read_pages_destination().filter(|target| {
            target.page_count() <= self.output_slices.max_pages()
                && 2usize
                    .checked_add(target.page_count())
                    .is_some_and(|descriptors| descriptors <= queue_size)
        });
        let direct_selected = direct_target.is_some();
        let track_direct_read_stats = pending.req.tracks_direct_read_stats();
        let (mut output, retained_capacity, fallback) = match pending.req.reply_contract() {
            FuseReplyContract::NoReply => (None, None, false),
            FuseReplyContract::Reply { capacity } => {
                let capacity = match capacity {
                    Some(capacity) => capacity,
                    None => {
                        self.terminate_pending_not_submitted(&pending, SystemError::EIO);
                        return Ok(true);
                    }
                };
                let output_capacity = if direct_target.is_some() {
                    core::mem::size_of::<FuseOutHeader>()
                } else {
                    capacity.bytes
                };
                let rsp = match self.response_pool.acquire(
                    pending.opcode,
                    output_capacity,
                    response_buffer_virt_to_phys,
                ) {
                    Ok(rsp) => rsp,
                    Err(e) => {
                        self.terminate_pending_not_submitted(&pending, e);
                        return Ok(true);
                    }
                };
                let output = if let Some(target) = direct_target {
                    VirtioFsOutput::ReadPages {
                        header: rsp,
                        target: target.clone(),
                    }
                } else {
                    VirtioFsOutput::Contiguous(rsp)
                };
                let retained = matches!(output, VirtioFsOutput::Contiguous(_))
                    .then_some(capacity.retained_bytes);
                let fallback = (pending.req.read_pages_destination().is_some() && !direct_selected)
                    || matches!(capacity.source, FuseReplyCapacitySource::ExplicitFallback);
                (Some(output), retained, fallback)
            }
        };

        let (token, should_notify) = {
            let mut dma_outputs = if let Some(output_ref) = output.as_mut() {
                match unsafe { output_ref.dma_slices(&mut self.output_slices, true) } {
                    Ok(outputs) => Some(outputs),
                    Err(error) => {
                        Self::release_unsubmitted_output(&self.response_pool, output.take());
                        self.terminate_pending_not_submitted(&pending, error);
                        return Ok(true);
                    }
                }
            } else {
                None
            };

            match kind {
                QueueKind::Hiprio => {
                    let queue = self.hiprio_vq.as_mut().ok_or(SystemError::EIO)?;
                    let token = if let Some(outputs) = dma_outputs.as_mut() {
                        let inputs = [pending.req.bytes()];
                        // SAFETY: The request contains a non-empty FuseInHeader, and the reply
                        // contract makes `rsp_buf` at least a non-empty FuseOutHeader. On success,
                        // only their owners and independent metadata are moved/read before notification;
                        // neither buffer's contents are accessed again until `pop_used` succeeds or
                        // reset completes and `detach_unused` succeeds. On error no descriptor was
                        // accepted.
                        unsafe { queue.add(&inputs, outputs) }
                    } else {
                        let inputs = [pending.req.bytes()];
                        let mut outputs: [&mut [u8]; 0] = [];
                        // SAFETY: The request contains a non-empty FuseInHeader; the output slice
                        // list is empty for this no-reply request. On success, only its owner and
                        // independent metadata are moved/read before notification; the request contents
                        // are not accessed again until `pop_used` succeeds or reset completes and
                        // `detach_unused` succeeds. On error no descriptor was accepted.
                        unsafe { queue.add(&inputs, &mut outputs) }
                    };
                    (token, queue.should_notify())
                }
                QueueKind::Request(slot) => {
                    let queue = self.request_vqs.get_mut(slot).ok_or(SystemError::EINVAL)?;
                    let token = if let Some(outputs) = dma_outputs.as_mut() {
                        let inputs = [pending.req.bytes()];
                        // SAFETY: The request contains a non-empty FuseInHeader, and the reply
                        // contract makes `rsp_buf` at least a non-empty FuseOutHeader. On success,
                        // only their owners and independent metadata are moved/read before notification;
                        // neither buffer's contents are accessed again until `pop_used` succeeds or
                        // reset completes and `detach_unused` succeeds. On error no descriptor was
                        // accepted.
                        unsafe { queue.add(&inputs, outputs) }
                    } else {
                        let inputs = [pending.req.bytes()];
                        let mut outputs: [&mut [u8]; 0] = [];
                        // SAFETY: The request contains a non-empty FuseInHeader; the output slice
                        // list is empty for this no-reply request. On success, only its owner and
                        // independent metadata are moved/read before notification; the request contents
                        // are not accessed again until `pop_used` succeeds or reset completes and
                        // `detach_unused` succeeds. On error no descriptor was accepted.
                        unsafe { queue.add(&inputs, &mut outputs) }
                    };
                    (token, queue.should_notify())
                }
            }
        };

        let token = match token {
            Ok(token) => token,
            Err(VirtioError::QueueFull) => {
                Self::release_unsubmitted_output(&self.response_pool, output.take());
                stats::on_virtiofs_queue_full(kind.stats_kind());
                self.mark_queue_full_blocked(kind)?;
                let (queue_kind, queue_slot) = Self::trace_queue_fields(kind);
                trace::trace_virtiofs_queue_retry(
                    pending.unique,
                    pending.opcode,
                    queue_kind,
                    queue_slot,
                    trace::VIRTIOFS_RETRY_QUEUE_FULL,
                );
                self.push_pending_front(pending)?;
                return Ok(false);
            }
            Err(VirtioError::NotReady) => {
                Self::release_unsubmitted_output(&self.response_pool, output.take());
                stats::on_virtiofs_not_ready();
                stats::on_virtiofs_submit_error();
                let se = virtio_drivers_error_to_system_error(VirtioError::NotReady);
                warn!(
                    "virtiofs bridge: queue not ready opcode={} unique={} queue={:?} err={:?}",
                    pending.opcode, pending.unique, kind, se
                );
                self.terminate_pending_not_submitted(&pending, se);
                return Ok(true);
            }
            Err(e) => {
                Self::release_unsubmitted_output(&self.response_pool, output.take());
                stats::on_virtiofs_submit_error();
                let se = virtio_drivers_error_to_system_error(e);
                warn!(
                    "virtiofs bridge: submit failed opcode={} unique={} queue={:?} err={:?}",
                    pending.opcode, pending.unique, kind, se
                );
                self.terminate_pending_not_submitted(&pending, se);
                return Ok(true);
            }
        };

        let mut inflight = InflightReq::new(pending, output, retained_capacity);
        inflight.mark_submitted();
        if let Some(output) = inflight.output.as_ref() {
            stats::on_virtiofs_response_submitted(trace_opcode, output.writable_len(), fallback);
        }
        // Transfer the observable owner without a zero-owner interval. The
        // inflight map insertion below is local to this locked bridge state.
        stats::on_virtiofs_inflight_add(kind.stats_kind());
        inflight.pending().req.stats_mark_transport_owned();
        let replaced = match kind {
            QueueKind::Hiprio => self.hiprio_inflight.insert(token, inflight),
            QueueKind::Request(slot) => self.request_inflight[slot].insert(token, inflight),
        };
        debug_assert!(replaced.is_none());
        stats::on_virtiofs_submitted(trace_opcode, req_len);
        if let Some(requested_bytes) = write_requested_bytes {
            stats::on_virtiofs_write_requested(requested_bytes);
        }
        if let Some(requested_bytes) = read_requested_bytes {
            stats::on_virtiofs_read_requested(
                requested_bytes,
                requested_bytes.div_ceil(MMArch::PAGE_SIZE),
            );
            if direct_selected && track_direct_read_stats {
                stats::on_virtiofs_direct_read_requested(requested_bytes);
            }
        }

        let retry_succeeded = {
            let state = self
                .block_state_mut(kind)
                .expect("queue kind was validated before virtqueue submission");
            if state.blocked {
                state.blocked = false;
                state.completion_seen = false;
                stats::on_virtiofs_queue_full_unblocked();
                true
            } else {
                false
            }
        };
        if retry_succeeded {
            stats::on_virtiofs_queue_full_retry_success();
        }

        if should_notify {
            self.transport
                .as_mut()
                .expect("transport was validated before virtqueue submission")
                .notify(queue_idx);
        }

        trace::trace_virtiofs_submit(
            trace_unique,
            trace_opcode,
            queue_kind,
            queue_slot,
            token,
            req_len as u64,
        );
        self.conn.mark_request_sent(trace_unique);
        Ok(true)
    }

    fn submit_pending(&mut self) -> Result<bool, SystemError> {
        let mut progressed = false;
        while self.submit_one_pending(QueueKind::Hiprio)? {
            progressed = true;
        }
        if !self.conn.is_connected() {
            return Ok(progressed);
        }

        for slot in 0..self.request_vqs.len() {
            while self.submit_one_pending(QueueKind::Request(slot))? {
                progressed = true;
            }
            if !self.conn.is_connected() {
                break;
            }
        }
        Ok(progressed)
    }

    fn pop_one_used(&mut self, kind: QueueKind) -> Result<bool, SystemError> {
        let token = match kind {
            QueueKind::Hiprio => {
                let queue = self.hiprio_vq.as_mut().ok_or(SystemError::EIO)?;
                if !queue.can_pop() {
                    return Ok(false);
                }
                queue.peek_used().ok_or(SystemError::EIO)?
            }
            QueueKind::Request(slot) => {
                let queue = self.request_vqs.get_mut(slot).ok_or(SystemError::EINVAL)?;
                if !queue.can_pop() {
                    return Ok(false);
                }
                queue.peek_used().ok_or(SystemError::EIO)?
            }
        };

        let response_capacity = match kind {
            QueueKind::Hiprio => {
                self.hiprio_inflight
                    .get(&token)
                    .and_then(|req| match req.output.as_ref() {
                        Some(VirtioFsOutput::Contiguous(rsp)) => Some(
                            rsp.allocation_len()
                                .max(req.retained_capacity.unwrap_or_default()),
                        ),
                        _ => None,
                    })
            }
            QueueKind::Request(slot) => self
                .request_inflight
                .get(slot)
                .and_then(|map| map.get(&token))
                .and_then(|req| match req.output.as_ref() {
                    Some(VirtioFsOutput::Contiguous(rsp)) => Some(
                        rsp.allocation_len()
                            .max(req.retained_capacity.unwrap_or_default()),
                    ),
                    _ => None,
                }),
        };
        let reservation = if let Some(required_capacity) = response_capacity {
            match self.response_pool.reserve(required_capacity) {
                Some(reservation) => {
                    *self.reply_blocked_mut(kind)? = None;
                    Some(reservation)
                }
                None => {
                    let blocked = ReplyCreditBlockedHead {
                        token,
                        required_capacity,
                    };
                    let state = self.reply_blocked_mut(kind)?;
                    if *state != Some(blocked) {
                        stats::on_virtiofs_reply_credit_blocked();
                        *state = Some(blocked);
                    }
                    return Ok(false);
                }
            }
        } else {
            None
        };

        let mut inflight = self.take_inflight(kind, token)?;
        let pending = inflight
            .pending
            .take()
            .expect("inflight request must own pending metadata");
        let inputs = [pending.req.bytes()];
        let used_len_res = if let Some(output) = inflight.output.as_mut() {
            let outputs = match unsafe { output.dma_slices(&mut self.output_slices, false) } {
                Ok(outputs) => outputs,
                Err(_) => {
                    let unique = pending.unique;
                    inflight.pending = Some(pending);
                    self.put_back_inflight(kind, token, inflight)?;
                    warn!(
                        "virtiofs bridge: response DMA identity changed unique={} token={} queue={:?}",
                        unique, token, kind
                    );
                    return Err(SystemError::EIO);
                }
            };
            // SAFETY: The stateful response buffer reconstructed the exact virtual address and
            // length recorded at add, and `req_owner` references the same immutable FuseRequest.
            // On error the complete token owner is restored to the inflight map.
            match kind {
                QueueKind::Hiprio => unsafe {
                    self.hiprio_vq
                        .as_mut()
                        .expect("hiprio queue was validated before taking its inflight owner")
                        .pop_used(token, &inputs, outputs)
                },
                QueueKind::Request(slot) => unsafe {
                    self.request_vqs
                        .get_mut(slot)
                        .expect("request queue was validated before taking its inflight owner")
                        .pop_used(token, &inputs, outputs)
                },
            }
            .map_err(virtio_drivers_error_to_system_error)
        } else {
            let mut outputs: [&mut [u8]; 0] = [];
            // SAFETY: This no-reply request is owned by the token-indexed InflightReq and the
            // request address/length are unchanged from add.
            match kind {
                QueueKind::Hiprio => unsafe {
                    self.hiprio_vq
                        .as_mut()
                        .expect("hiprio queue was validated before taking its inflight owner")
                        .pop_used(token, &inputs, &mut outputs)
                },
                QueueKind::Request(slot) => unsafe {
                    self.request_vqs
                        .get_mut(slot)
                        .expect("request queue was validated before taking its inflight owner")
                        .pop_used(token, &inputs, &mut outputs)
                },
            }
            .map_err(virtio_drivers_error_to_system_error)
        };

        let used_len = match used_len_res {
            Ok(v) => v as usize,
            Err(e) => {
                stats::on_virtiofs_pop_used_error();
                let unique = pending.unique;
                inflight.pending = Some(pending);
                self.put_back_inflight(kind, token, inflight)?;
                warn!(
                    "virtiofs bridge: pop_used failed unique={} token={} queue={:?} err={:?}",
                    unique, token, kind, e
                );
                return Err(e);
            }
        };
        inflight.mark_completed();

        let unique = pending.unique;
        let opcode = pending.opcode;
        let noreply = pending.noreply;
        let mut inflight_stats_retire =
            InflightStatsRetireGuard::new(kind.stats_kind(), used_len, noreply);

        let (queue_kind, queue_slot) = Self::trace_queue_fields(kind);
        trace::trace_virtiofs_complete(
            unique,
            opcode,
            queue_kind,
            queue_slot,
            token,
            used_len as u64,
        );

        if noreply {
            inflight_stats_retire.publish_completion();
            return Ok(true);
        }

        let output = inflight
            .output
            .take()
            .expect("reply-bearing inflight request must own output storage");
        if let VirtioFsOutput::ReadPages { mut header, target } = output {
            let capacity = core::mem::size_of::<FuseOutHeader>() + target.payload_capacity();
            let request_reply_capacity = match pending.req.reply_contract() {
                FuseReplyContract::Reply {
                    capacity: Some(capacity),
                } => capacity.bytes,
                _ => 0,
            };
            stats::on_virtiofs_response_completed(opcode, capacity, used_len);
            if target.mark_completed().is_err()
                || used_len < core::mem::size_of::<FuseOutHeader>()
                || used_len > capacity
                || used_len > request_reply_capacity
                || unsafe { header.complete_after_pop(core::mem::size_of::<FuseOutHeader>()) }
                    .is_err()
            {
                let _ = target.rollback(SystemError::EIO);
                self.terminate_pending_with_error(&pending, SystemError::EIO);
                self.response_pool.release(header, false);
                return Ok(true);
            }
            let header_bytes = header
                .initialized_prefix()
                .expect("direct header completion initialized the fixed header");
            let out = match fuse_read_struct::<FuseOutHeader>(header_bytes) {
                Ok(out) => out,
                Err(_) => {
                    let _ = target.rollback(SystemError::EIO);
                    self.terminate_pending_with_error(&pending, SystemError::EIO);
                    self.response_pool.release(header, true);
                    return Ok(true);
                }
            };
            let valid_error = out.error <= 0 && out.error > -512;
            if out.unique != unique || out.len as usize != used_len || !valid_error {
                let _ = target.rollback(SystemError::EIO);
                self.terminate_pending_with_error(&pending, SystemError::EIO);
                self.response_pool.release(header, true);
                return Ok(true);
            }
            let payload_len = used_len - core::mem::size_of::<FuseOutHeader>();
            if out.error != 0 && payload_len != 0 {
                let _ = target.rollback(SystemError::EIO);
                self.terminate_pending_with_error(&pending, SystemError::EIO);
            } else if out.error != 0 {
                let _ = target.rollback(SystemError::EIO);
                Self::complete_request_with_negative_errno(&self.conn, unique, out.error);
            } else if self
                .conn
                .complete_read_pages_direct(unique, payload_len)
                .is_err()
            {
                let _ = target.rollback(SystemError::EIO);
            }
            inflight_stats_retire.publish_completion();
            self.response_pool.release(header, true);
            return Ok(true);
        }
        let VirtioFsOutput::Contiguous(mut rsp_buf) = output else {
            unreachable!()
        };
        let reservation =
            reservation.expect("contiguous completion reserved retention capacity before pop_used");
        let capacity = rsp_buf.writable_len();
        stats::on_virtiofs_response_completed(opcode, capacity, used_len);
        // SAFETY: pop_used succeeded for this exact token and DMA identity, so the descriptor is
        // retired before the device-written prefix becomes readable or releasable.
        if unsafe { rsp_buf.complete_after_pop(used_len) }.is_err() {
            inflight_stats_retire.publish_completion();
            self.terminate_pending_with_error(&pending, SystemError::EIO);
            self.response_pool.release(rsp_buf, false);
            return Ok(true);
        }
        if capacity > used_len {
            stats::on_virtiofs_response_buffer_waste(capacity - used_len);
        }
        inflight_stats_retire.publish_completion();

        // A backend may ignore INTERRUPT. The original request still owns
        // its completion, and a nonempty interrupt reply follows normal validation.
        if opcode == FUSE_INTERRUPT && used_len == 0 {
            self.response_pool.release(rsp_buf, true);
            return Ok(true);
        }

        if opcode == FUSE_DESTROY && used_len == 0 {
            let reusable = match self.conn.complete_destroy_without_reply(unique) {
                Ok(()) => true,
                Err(e) => {
                    warn!(
                        "virtiofs bridge: zero-length DESTROY completion failed unique={} err={:?}",
                        unique, e
                    );
                    self.terminate_pending_with_error(&pending, SystemError::EIO);
                    false
                }
            };
            self.response_pool.release(rsp_buf, reusable);
            return Ok(true);
        }

        let reply = rsp_buf
            .initialized_prefix()
            .expect("completion established the initialized response prefix");
        if !Self::reply_matches_expected_unique(reply, unique) {
            warn!(
                "virtiofs bridge: reply unique mismatch or short header expected={} opcode={} used_len={}",
                unique, opcode, used_len
            );
            self.terminate_pending_with_error(&pending, SystemError::EIO);
            self.response_pool.release(rsp_buf, true);
            return Ok(true);
        }

        let storage = match VirtioFsReplyStorage::from_completed(rsp_buf, reservation, 0..used_len)
        {
            Ok(storage) => storage,
            Err(_) => {
                self.terminate_pending_with_error(&pending, SystemError::EIO);
                return Ok(true);
            }
        };
        let owned_reply = FuseReply::from_virtiofs(storage);
        match self.conn.write_owned_reply(owned_reply) {
            Ok(_) => {}
            Err(SystemError::ENOENT) if opcode != FUSE_DESTROY => {}
            Err(e) => {
                // Linux virtio-fs always ends a completed request from the used ring.
                // Keep that behavior here: fail this unique instead of exiting bridge loop.
                let completion_err = if e == SystemError::EINVAL {
                    SystemError::EIO
                } else {
                    e.clone()
                };
                warn!(
                    "virtiofs bridge: write_reply failed unique={} opcode={} err={:?}, complete with {:?}",
                    unique, opcode, e, completion_err
                );
                self.terminate_pending_with_error(&pending, completion_err);
            }
        }
        Ok(true)
    }

    fn drain_completions(&mut self) -> Result<usize, SystemError> {
        let mut completed = 0usize;
        let mut hiprio_completed = 0usize;
        while hiprio_completed < VIRTIOFS_HIPRIO_COMPLETE_BUDGET
            && completed < VIRTIOFS_COMPLETE_BUDGET
            && self.pop_one_used(QueueKind::Hiprio)?
        {
            hiprio_completed += 1;
            completed += 1;
        }
        if hiprio_completed != 0 {
            self.mark_queue_completion_seen(QueueKind::Hiprio);
        }

        let queue_count = self.request_vqs.len();
        while queue_count != 0 && completed < VIRTIOFS_COMPLETE_BUDGET {
            let start = self.next_completion_slot % queue_count;
            self.next_completion_slot = (start + 1) % queue_count;
            let mut round_progress = false;
            for offset in 0..queue_count {
                if completed == VIRTIOFS_COMPLETE_BUDGET {
                    break;
                }
                let slot = (start + offset) % queue_count;
                if self.pop_one_used(QueueKind::Request(slot))? {
                    self.mark_queue_completion_seen(QueueKind::Request(slot));
                    completed += 1;
                    round_progress = true;
                }
            }
            if !round_progress {
                break;
            }
        }

        stats::on_virtiofs_complete_batch(completed);
        Ok(completed)
    }

    fn bridge_wait_exit_reason(
        &self,
        conn: &FuseConn,
        events: u32,
    ) -> Option<stats::VirtioFsBridgeWaitExit> {
        if !conn.is_connected() {
            return Some(stats::VirtioFsBridgeWaitExit::Disconnect);
        }

        let teardown_event = events & stats::VirtioFsBridgeWakeSource::Teardown.bit() != 0;
        if teardown_event {
            return Some(stats::VirtioFsBridgeWaitExit::Teardown);
        }

        let reply_released = events & stats::VirtioFsBridgeWakeSource::ReplyReleased.bit() != 0;
        if reply_released {
            return Some(stats::VirtioFsBridgeWaitExit::Completion);
        }

        if self.has_completion_available() {
            return Some(stats::VirtioFsBridgeWaitExit::Completion);
        }

        if self.can_pump_high_priority() && conn.has_pending_high_priority_requests() {
            return Some(stats::VirtioFsBridgeWaitExit::RequestPending);
        }
        if self.has_unblocked_request_slot() && conn.has_pending_ordinary_requests() {
            return Some(stats::VirtioFsBridgeWaitExit::RequestPending);
        }

        let disconnect_event = events & stats::VirtioFsBridgeWakeSource::Disconnect.bit() != 0;
        if disconnect_event {
            return Some(stats::VirtioFsBridgeWaitExit::Disconnect);
        }

        let known_events = stats::VirtioFsBridgeWakeSource::Request.bit()
            | stats::VirtioFsBridgeWakeSource::Completion.bit()
            | stats::VirtioFsBridgeWakeSource::Teardown.bit()
            | stats::VirtioFsBridgeWakeSource::Disconnect.bit()
            | stats::VirtioFsBridgeWakeSource::ReplyReleased.bit();
        if events & !known_events != 0 {
            return Some(stats::VirtioFsBridgeWaitExit::Spurious);
        }

        None
    }

    fn wait_for_event(&mut self) {
        if !self.irq_wake_enabled {
            if self.has_reply_credit_blocked() {
                // Polling itself guarantees the retry. Do not leave the release gate armed or
                // every later consumer Drop would signal a WaitQueue nobody is sleeping on.
                self.response_pool.clear_credit_waiting();
                self.clear_reply_credit_blocked();
            }
            stats::on_virtiofs_idle_sleep(VIRTIOFS_POLL_NS);
            Self::poll_pause();
            return;
        }

        let conn = self.conn.clone();
        if trace::virtiofs_bridge_wait_enter_enabled() {
            trace::trace_virtiofs_bridge_wait_enter(
                self.has_internal_pending() as u8,
                self.has_inflight() as u8,
                self.has_completion_available() as u8,
                self.has_queue_full_blocked() as u8,
            );
        }
        stats::on_virtiofs_bridge_wait();
        let reason = conn.wait_bridge_until(|events| self.bridge_wait_exit_reason(&conn, events));
        let events = conn.take_bridge_wake_events();
        if events & stats::VirtioFsBridgeWakeSource::ReplyReleased.bit() != 0 {
            if self.has_reply_credit_blocked() {
                stats::on_virtiofs_reply_credit_blocked_wake();
            }
            self.response_pool.clear_credit_waiting();
            self.clear_reply_credit_blocked();
        }
        stats::on_virtiofs_bridge_wait_exit(reason);
        trace::trace_virtiofs_bridge_wait_exit(reason.trace_id(), events);
    }

    fn drain_pending_reply_uniques(&mut self, need_reply: &mut Vec<u64>) {
        while let Some(req) = self.hiprio_pending.pop_front() {
            if !req.noreply {
                need_reply.push(req.unique);
            }
        }

        for pending_q in &mut self.request_pending {
            while let Some(req) = pending_q.pop_front() {
                if !req.noreply {
                    need_reply.push(req.unique);
                }
            }
        }
    }

    fn collect_inflight_reply_uniques(&self, need_reply: &mut Vec<u64>) {
        for (_, req) in self.hiprio_inflight.iter() {
            if !req.pending().noreply {
                need_reply.push(req.pending().unique);
            }
        }

        for inflight_map in &self.request_inflight {
            for (_, req) in inflight_map.iter() {
                if !req.pending().noreply {
                    need_reply.push(req.pending().unique);
                }
            }
        }
    }

    fn complete_unfinished(
        conn: &Arc<FuseConn>,
        err: SystemError,
        never_submitted: Vec<u64>,
        outcome_unknown: Vec<u64>,
    ) {
        let failed = never_submitted.len() + outcome_unknown.len();
        let errno = err.to_posix_errno();
        for unique in never_submitted {
            let _ = conn.complete_pending_never_submitted(unique, err.clone());
        }
        for unique in outcome_unknown {
            conn.mark_pending_outcome_unknown(unique);
            Self::complete_request_with_negative_errno(conn, unique, errno);
        }
        stats::on_virtiofs_fail_unfinished(failed);
    }

    fn fail_unfinished_preserving_inflight_dma(&mut self, err: SystemError) {
        let mut never_submitted = Vec::new();
        let mut outcome_unknown = Vec::new();
        self.drain_pending_reply_uniques(&mut never_submitted);
        self.collect_inflight_reply_uniques(&mut outcome_unknown);
        Self::complete_unfinished(&self.conn, err, never_submitted, outcome_unknown);
    }

    fn fail_all_unfinished(&mut self, err: SystemError) {
        let mut never_submitted = Vec::new();
        let mut outcome_unknown = Vec::new();
        self.drain_pending_reply_uniques(&mut never_submitted);
        self.collect_inflight_reply_uniques(&mut outcome_unknown);

        let hiprio_inflight_count = self.hiprio_inflight.len();
        self.hiprio_inflight.clear();
        stats::on_virtiofs_inflight_remove(stats::VirtioFsQueueKind::Hiprio, hiprio_inflight_count);

        let mut request_inflight_count = 0usize;
        for inflight_map in &mut self.request_inflight {
            request_inflight_count += inflight_map.len();
            inflight_map.clear();
        }
        stats::on_virtiofs_inflight_remove(
            stats::VirtioFsQueueKind::Request,
            request_inflight_count,
        );
        Self::complete_unfinished(&self.conn, err, never_submitted, outcome_unknown);
    }

    fn clear_queue_full_blocked_stats(&mut self) {
        if self.hiprio_blocked.blocked {
            self.hiprio_blocked.blocked = false;
            self.hiprio_blocked.completion_seen = false;
            stats::on_virtiofs_queue_full_unblocked();
        }

        for state in &mut self.request_blocked {
            if state.blocked {
                state.blocked = false;
                state.completion_seen = false;
                stats::on_virtiofs_queue_full_unblocked();
            }
        }
    }

    fn detach_inflight_descriptors_for_queue(
        queue: &mut VirtioFsQueue,
        inflight: &mut BTreeMap<u16, InflightReq>,
        kind: QueueKind,
        scratch: &mut OutputDmaSlices,
    ) -> bool {
        let mut all_detached = true;
        for (token, req) in inflight.iter_mut() {
            let req_owner = req.pending().req.clone();
            let inputs = [req_owner.bytes()];
            let result = if let Some(output) = req.output.as_mut() {
                let outputs = match unsafe { output.dma_slices(scratch, false) } {
                    Ok(outputs) => outputs,
                    Err(_) => {
                        all_detached = false;
                        stats::on_virtiofs_detach_failure();
                        warn!(
                            "virtiofs bridge: response DMA identity changed during reset token={} queue={:?} unique={}",
                            token,
                            kind,
                            req.pending().unique
                        );
                        continue;
                    }
                };
                // SAFETY: The caller invokes this only after the device reset completed, so the
                // device can no longer access the queue. The stateful buffer reconstructed the
                // exact virtual address and length recorded for this token.
                unsafe { queue.detach_unused(*token, &inputs, outputs) }
            } else {
                let mut outputs: [&mut [u8]; 0] = [];
                // SAFETY: Same as above; this request had no device-writable response buffer.
                unsafe { queue.detach_unused(*token, &inputs, &mut outputs) }
            };

            match result {
                Ok(()) => {
                    // SAFETY: reset preceded this drain and detach_unused just succeeded for the
                    // exact request/response DMA identity owned by this token.
                    if unsafe { req.mark_reset_retired_after_detach() }.is_err() {
                        all_detached = false;
                        stats::on_virtiofs_detach_failure();
                    }
                }
                Err(e) => {
                    all_detached = false;
                    stats::on_virtiofs_detach_failure();
                    warn!(
                        "virtiofs bridge: failed to detach inflight descriptor token={} queue={:?} unique={} err={:?}",
                        token,
                        kind,
                        req.pending().unique,
                        e
                    );
                }
            }
        }
        all_detached
    }

    fn detach_inflight_descriptors_after_reset(&mut self) -> bool {
        let mut all_detached = true;
        if let Some(queue) = self.hiprio_vq.as_mut() {
            all_detached &= Self::detach_inflight_descriptors_for_queue(
                queue,
                &mut self.hiprio_inflight,
                QueueKind::Hiprio,
                &mut self.output_slices,
            );
        }

        for slot in 0..self.request_vqs.len() {
            if let Some(inflight) = self.request_inflight.get_mut(slot) {
                all_detached &= Self::detach_inflight_descriptors_for_queue(
                    &mut self.request_vqs[slot],
                    inflight,
                    QueueKind::Request(slot),
                    &mut self.output_slices,
                );
            }
        }
        all_detached
    }

    fn reset_device_and_unset_queues(&mut self) -> bool {
        let Some(transport) = self.transport.as_mut() else {
            return true;
        };
        transport.set_status(DeviceStatus::empty());
        let hiprio_index = self
            .hiprio_vq
            .as_ref()
            .map(|_| self.instance.hiprio_queue_index());
        let request_indices = (0..self.request_vqs.len())
            .filter_map(|slot| self.instance.request_queue_index_by_slot(slot));
        if !wait_transport_reset_complete(transport)
            || !hiprio_index
                .into_iter()
                .chain(request_indices)
                .all(|idx| transport.retire_reset_queue(idx))
        {
            warn!(
                "virtiofs bridge: device or queue reset did not complete before queue cleanup tag='{}' dev={:?}; keep queues and transport unavailable",
                self.instance.tag(),
                self.instance.dev_id()
            );
            return false;
        }
        if !self.detach_inflight_descriptors_after_reset() {
            warn!(
                "virtiofs bridge: descriptor detach failed after reset tag='{}' dev={:?}; quarantine queues and DMA owners",
                self.instance.tag(),
                self.instance.dev_id()
            );
            return false;
        }

        self.hiprio_vq = None;
        self.request_vqs.clear();
        true
    }

    fn run_loop(&mut self) -> Result<(), SystemError> {
        loop {
            if !self.conn.is_connected() {
                break;
            }
            let mut progressed = false;

            let pump_result = self.pump_available_requests();
            match pump_result {
                Ok(v) => progressed |= v != 0,
                Err(SystemError::ENOTCONN) => {}
                Err(e) => {
                    warn!("virtiofs bridge: read_request failed: {:?}", e);
                    if !self.conn.is_connected() {
                        break;
                    }
                }
            }

            if !self.conn.is_connected() {
                break;
            }
            progressed |= self.submit_pending()?;
            if !self.conn.is_connected() {
                break;
            }

            if !self.irq_wake_enabled {
                if let Some(transport) = self.transport.as_mut() {
                    if transport.ack_interrupt() {
                        stats::on_virtiofs_ack_interrupt();
                    }
                }
            }
            let completed = self.drain_completions()?;
            if !self.conn.is_connected() {
                break;
            }
            if completed != 0 {
                progressed = true;
                progressed |= self.submit_pending()?;
            }
            stats::on_virtiofs_loop_iteration(progressed);

            if !self.conn.is_mounted()
                && !self.conn.has_pending_requests()
                && !self.has_internal_pending()
                && !self.has_inflight()
            {
                break;
            }

            if !progressed {
                self.wait_for_event();
            }
        }

        Ok(())
    }

    fn finish(&mut self) -> bool {
        let had_dax = self.conn.dax_allocator().is_some();
        if self.irq_wake_enabled {
            self.instance.disable_irq_wake();
        }
        self.clear_queue_full_blocked_stats();
        self.instance.clear_bridge_wake(self.session_id);
        self.response_pool.close();
        if let Err(error) = self.conn.abort_and_revoke_dax() {
            log::error!(
                "virtiofs bridge: DAX cleanup failed before reset; quarantining session id={} tag='{}' dev={:?}: {:?}",
                self.session_id,
                self.instance.tag(),
                self.instance.dev_id(),
                error
            );
            self.fail_unfinished_preserving_inflight_dma(SystemError::ENOTCONN);
            if !self
                .instance
                .release_session_without_transport(self.session_id)
            {
                warn!(
                    "virtiofs bridge: failed to release DAX-quarantined session id={} tag='{}' dev={:?}",
                    self.session_id,
                    self.instance.tag(),
                    self.instance.dev_id()
                );
            }
            return false;
        }
        if !self.reset_device_and_unset_queues() {
            // Idle pooled buffers are not visible to the device. Release them before the
            // reset-timeout quarantine keeps the transport, queues and inflight DMA buffers alive.
            self.fail_unfinished_preserving_inflight_dma(SystemError::ENOTCONN);
            if !self
                .instance
                .release_session_without_transport(self.session_id)
            {
                warn!(
                    "virtiofs bridge: failed to release quarantined session id={} tag='{}' dev={:?}",
                    self.session_id,
                    self.instance.tag(),
                    self.instance.dev_id()
                );
            }
            return false;
        }
        if had_dax {
            stats::on_virtiofs_dax_device_reset();
        }
        self.fail_all_unfinished(SystemError::ENOTCONN);

        if let Some(transport) = self.transport.take() {
            self.instance.put_transport_after_session(transport);
        }

        true
    }
}

impl QueueKind {
    fn stats_kind(self) -> stats::VirtioFsQueueKind {
        match self {
            QueueKind::Hiprio => stats::VirtioFsQueueKind::Hiprio,
            QueueKind::Request(_) => stats::VirtioFsQueueKind::Request,
        }
    }
}

fn virtiofs_bridge_thread_entry(arg: usize) -> i32 {
    // SAFETY: `arg` is produced exactly once by `Box::into_raw` in `start_bridge` and the
    // successful thread creation transfers its sole ownership to this entry point.
    let mut ctx = unsafe { Box::from_raw(arg as *mut VirtioFsBridgeContext) };
    let result = ctx.run_loop();
    if let Err(e) = &result {
        warn!("virtiofs bridge thread exit with error: {:?}", e);
    }
    let safe_to_drop = ctx.finish();
    if !safe_to_drop {
        Box::leak(ctx);
    }
    result.map(|_| 0).unwrap_or_else(|e| e.to_posix_errno())
}

pub(super) fn start_bridge(
    instance: Arc<VirtioFsInstance>,
    conn: Arc<FuseConn>,
) -> Result<u64, SystemError> {
    let (mut transport, session_id) = instance.take_transport_for_session()?;
    if instance.request_queue_count() == 0 {
        warn!(
            "virtiofs bridge: no request queues: tag='{}' dev={:?}",
            instance.tag(),
            instance.dev_id(),
        );
        instance.put_transport_after_session(transport);
        return Err(SystemError::EINVAL);
    }

    debug!(
        "virtiofs bridge: start tag='{}' dev={:?} request_queues={}",
        instance.tag(),
        instance.dev_id(),
        instance.num_request_queues()
    );

    transport.set_status(DeviceStatus::empty());
    transport.set_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER);
    let _device_features = transport.read_device_features();
    transport.write_driver_features(0);
    transport
        .set_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER | DeviceStatus::FEATURES_OK);
    let status = transport.get_status();
    if !status.contains(DeviceStatus::FEATURES_OK) {
        warn!(
            "virtiofs bridge: device rejected features tag='{}' dev={:?} status={:?}",
            instance.tag(),
            instance.dev_id(),
            status
        );
        reset_transport_after_start_failure(&instance, session_id, transport);
        return Err(SystemError::ENODEV);
    }
    transport.set_guest_page_size(PAGE_SIZE as u32);

    let (hiprio_vq, hiprio_device_max, hiprio_size) =
        match create_queue(&mut transport, instance.hiprio_queue_index()) {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "virtiofs bridge: failed to create hiprio queue tag='{}' dev={:?}: {:?}",
                    instance.tag(),
                    instance.dev_id(),
                    e
                );
                reset_transport_after_start_failure(&instance, session_id, transport);
                return Err(e);
            }
        };

    let mut request_vqs = Vec::with_capacity(instance.request_queue_count());
    let mut request_indices = Vec::with_capacity(instance.request_queue_count());
    let mut request_size_min = usize::MAX;
    let mut request_size_max = 0usize;
    let mut device_queue_depth_max = hiprio_device_max;

    for slot in 0..instance.request_queue_count() {
        let idx = match instance.request_queue_index_by_slot(slot) {
            Some(idx) => idx,
            None => {
                put_transport_after_start_failure(
                    &instance,
                    session_id,
                    transport,
                    hiprio_vq,
                    request_vqs,
                    instance.hiprio_queue_index(),
                    &request_indices,
                );
                return Err(SystemError::EINVAL);
            }
        };

        let (vq, device_max, queue_size) = match create_queue(&mut transport, idx) {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "virtiofs bridge: failed to create request queue slot={} idx={} tag='{}' dev={:?}: {:?}",
                    slot,
                    idx,
                    instance.tag(),
                    instance.dev_id(),
                    e
                );
                put_transport_after_start_failure(
                    &instance,
                    session_id,
                    transport,
                    hiprio_vq,
                    request_vqs,
                    instance.hiprio_queue_index(),
                    &request_indices,
                );
                return Err(e);
            }
        };

        request_indices.push(idx);
        request_size_min = core::cmp::min(request_size_min, queue_size);
        request_size_max = core::cmp::max(request_size_max, queue_size);
        device_queue_depth_max = core::cmp::max(device_queue_depth_max, device_max);
        request_vqs.push(vq);
    }

    let Some(sg_limit_pages) = request_size_min.checked_sub(FUSE_HEADER_OVERHEAD) else {
        put_transport_after_start_failure(
            &instance,
            session_id,
            transport,
            hiprio_vq,
            request_vqs,
            instance.hiprio_queue_index(),
            &request_indices,
        );
        return Err(SystemError::EINVAL);
    };
    if sg_limit_pages == 0 {
        put_transport_after_start_failure(
            &instance,
            session_id,
            transport,
            hiprio_vq,
            request_vqs,
            instance.hiprio_queue_index(),
            &request_indices,
        );
        return Err(SystemError::EINVAL);
    }
    let max_pages_limit = core::cmp::min(sg_limit_pages, FUSE_MAX_MAX_PAGES);
    if let Err(e) = conn.set_max_pages_limit(max_pages_limit) {
        put_transport_after_start_failure(
            &instance,
            session_id,
            transport,
            hiprio_vq,
            request_vqs,
            instance.hiprio_queue_index(),
            &request_indices,
        );
        return Err(e);
    }

    let output_slices = match OutputDmaSlices::try_new(max_pages_limit) {
        Ok(slices) => slices,
        Err(error) => {
            put_transport_after_start_failure(
                &instance,
                session_id,
                transport,
                hiprio_vq,
                request_vqs,
                instance.hiprio_queue_index(),
                &request_indices,
            );
            return Err(error);
        }
    };

    stats::on_virtiofs_queue_configured(
        device_queue_depth_max,
        hiprio_size,
        request_vqs.len(),
        request_size_min,
        request_size_max,
        max_pages_limit,
    );

    info!(
        "virtiofs bridge: queue config tag='{}' dev={:?} hiprio_vring={} request_queues={} request_vring_min={} request_vring_max={} sg_limit_pages={}",
        instance.tag(),
        instance.dev_id(),
        hiprio_size,
        request_vqs.len(),
        request_size_min,
        request_size_max,
        max_pages_limit
    );

    transport.finish_init();

    instance.install_bridge_wake(session_id, &conn);
    let irq_wake_enabled = instance.enable_irq_wake();
    let request_queue_count = request_vqs.len();
    let response_pool = ResponseBufferPool::new(&conn);
    let ctx = Box::new(VirtioFsBridgeContext {
        instance,
        conn,
        session_id,
        irq_wake_enabled,
        transport: Some(transport),
        hiprio_vq: Some(hiprio_vq),
        request_pending: core::iter::repeat_with(VecDeque::new)
            .take(request_vqs.len())
            .collect(),
        request_inflight: core::iter::repeat_with(BTreeMap::new)
            .take(request_vqs.len())
            .collect(),
        request_vqs,
        hiprio_pending: VecDeque::new(),
        hiprio_inflight: BTreeMap::new(),
        response_pool,
        output_slices,
        next_request_slot: 0,
        next_completion_slot: 0,
        hiprio_blocked: QueueBlockState::default(),
        request_blocked: core::iter::repeat_with(QueueBlockState::default)
            .take(request_queue_count)
            .collect(),
        hiprio_reply_blocked: None,
        request_reply_blocked: core::iter::repeat_with(|| None)
            .take(request_queue_count)
            .collect(),
    });

    let raw = Box::into_raw(ctx);
    if KernelThreadMechanism::create_and_run(
        KernelThreadClosure::StaticUsizeClosure((
            &(virtiofs_bridge_thread_entry as fn(usize) -> i32),
            raw as usize,
        )),
        String::from("virtiofs-bridge"),
    )
    .is_none()
    {
        // SAFETY: thread creation returned `None`, so ownership of the pointer produced by
        // `Box::into_raw` was not transferred to a bridge thread and is recovered exactly once.
        let mut ctx = unsafe { Box::from_raw(raw) };
        let safe_to_drop = ctx.finish();
        if !safe_to_drop {
            Box::leak(ctx);
        }
        return Err(SystemError::ENOMEM);
    }

    Ok(session_id)
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use system_error::SystemError;

    use crate::filesystem::fuse::{
        conn::{FuseCompletionKind, FuseConn},
        protocol::{FUSE_REMOVEMAPPING, FUSE_SETUPMAPPING},
    };

    use super::{
        initialized_output_slices, OutputDmaSlices, QueueBlockState, VirtioFsBridgeContext,
        FUSE_MAX_MAX_PAGES,
    };

    #[test]
    fn output_slice_backing_reuses_maximum_shape_for_a_different_owner() {
        let mut scratch = OutputDmaSlices::try_new(FUSE_MAX_MAX_PAGES).unwrap();
        let backing = scratch.slots.as_ptr();
        let capacity = scratch.slots.capacity();
        let mut pages = vec![[0u8; 1]; FUSE_MAX_MAX_PAGES + 1];
        {
            let slots = scratch.borrow_slots();
            for (slot, page) in slots.iter_mut().zip(pages.iter_mut()) {
                slot.write(&mut page[..]);
            }
            // SAFETY: The whole maximum-sized list contains disjoint live pages.
            let outputs = unsafe { initialized_output_slices(slots) };
            assert_eq!(outputs.len(), FUSE_MAX_MAX_PAGES + 1);
            for output in outputs {
                output[0] = 37;
            }
        }
        // A later one-slice response replaces only its initialized prefix. Old
        // entries are never read or dropped as references to the previous owner.
        let mut response = [0u8; 16];
        {
            let slots = &mut scratch.borrow_slots()[..1];
            slots[0].write(&mut response);
            // SAFETY: The returned prefix was initialized from this response.
            let outputs = unsafe { initialized_output_slices(slots) };
            assert_eq!(outputs.len(), 1);
            outputs[0][0] = 19;
        }
        assert_eq!(response[0], 19);
        assert!(pages.iter().all(|page| page[0] == 37));
        assert_eq!(scratch.slots.as_ptr(), backing);
        assert_eq!(scratch.slots.capacity(), capacity);
        assert!(OutputDmaSlices::try_new(0).is_err());
        assert!(OutputDmaSlices::try_new(FUSE_MAX_MAX_PAGES + 1).is_err());
    }

    fn block_state(blocked: bool, completion_seen: bool) -> QueueBlockState {
        QueueBlockState {
            blocked,
            completion_seen,
        }
    }

    #[test]
    fn unfinished_completion_preserves_submission_provenance() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        let pending = conn.install_pending_for_test(2, FUSE_REMOVEMAPPING);
        let inflight = conn.install_pending_for_test(4, FUSE_SETUPMAPPING);

        VirtioFsBridgeContext::complete_unfinished(&conn, SystemError::ENOTCONN, vec![2], vec![4]);

        let (result, kind) = pending.wait_result_with_kind().unwrap();
        assert_eq!(result.unwrap_err(), SystemError::ENOTCONN);
        assert_eq!(kind, FuseCompletionKind::NeverSubmitted);
        let (result, kind) = inflight.wait_result_with_kind().unwrap();
        assert_eq!(result.unwrap_err(), SystemError::ENOTCONN);
        assert_eq!(kind, FuseCompletionKind::OutcomeUnknown);
    }

    #[test]
    fn choose_unblocked_request_slot_skips_blocked_slots() {
        let states = vec![
            block_state(true, false),
            block_state(false, false),
            block_state(false, false),
        ];
        let mut next = 0usize;

        assert!(VirtioFsBridgeContext::has_unblocked_request_slot_in(
            &states,
            states.len()
        ));
        assert_eq!(
            VirtioFsBridgeContext::choose_unblocked_request_slot_in(
                &mut next,
                &states,
                states.len()
            )
            .unwrap(),
            1
        );
        assert_eq!(next, 2);
        assert_eq!(
            VirtioFsBridgeContext::choose_unblocked_request_slot_in(
                &mut next,
                &states,
                states.len()
            )
            .unwrap(),
            2
        );
        assert_eq!(next, 0);
        assert_eq!(
            VirtioFsBridgeContext::choose_unblocked_request_slot_in(
                &mut next,
                &states,
                states.len()
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn completion_seen_does_not_accept_new_ordinary_requests() {
        let states = vec![block_state(true, true), block_state(false, false)];
        let mut next = 0usize;

        assert_eq!(
            VirtioFsBridgeContext::choose_unblocked_request_slot_in(
                &mut next,
                &states,
                states.len()
            )
            .unwrap(),
            1
        );
        assert_eq!(next, 0);
    }

    #[test]
    fn all_blocked_request_slots_are_not_pumpable() {
        let states = vec![block_state(true, false), block_state(true, true)];
        let mut next = 0usize;

        assert!(!VirtioFsBridgeContext::has_unblocked_request_slot_in(
            &states,
            states.len()
        ));
        assert!(matches!(
            VirtioFsBridgeContext::choose_unblocked_request_slot_in(
                &mut next,
                &states,
                states.len()
            ),
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
        ));
        assert_eq!(next, 0);
    }

    #[test]
    fn destroy_barrier_waits_for_every_pre_destroy_queue_domain() {
        assert!(VirtioFsBridgeContext::destroy_barrier_ready_state(
            false, false, false, false, false
        ));
        for blocked_domain in 0..5 {
            let mut state = [false; 5];
            state[blocked_domain] = true;
            assert!(!VirtioFsBridgeContext::destroy_barrier_ready_state(
                state[0], state[1], state[2], state[3], state[4]
            ));
        }
    }

    #[test]
    fn reply_header_must_match_inflight_unique() {
        let header = super::FuseOutHeader {
            len: core::mem::size_of::<super::FuseOutHeader>() as u32,
            error: 0,
            unique: 42,
        };
        assert!(VirtioFsBridgeContext::reply_matches_expected_unique(
            super::fuse_pack_struct(&header),
            42
        ));
        assert!(!VirtioFsBridgeContext::reply_matches_expected_unique(
            super::fuse_pack_struct(&header),
            43
        ));
        assert!(!VirtioFsBridgeContext::reply_matches_expected_unique(
            &[],
            42
        ));
    }
}
