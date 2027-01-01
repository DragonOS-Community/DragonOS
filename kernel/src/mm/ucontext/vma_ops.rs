use super::*;
#[cfg(target_arch = "x86_64")]
use crate::mm::page::PageEntry;
#[cfg(target_arch = "x86_64")]
use ::uprobe::UPROBE_INSN_COPY_SIZE;

/// The byte break and page mapping extent have different units. Keep the
/// conversion in one place for reservation waits and the actual VMA commit.
pub(super) struct BrkChange {
    pub(super) old_end: VirtAddr,
    pub(super) new_end: VirtAddr,
    pub(super) region: Option<VirtRegion>,
}

pub(super) struct PreparedMunmap {
    plans: Vec<MunmapVmaPlan>,
    locked_vm_after_commit: usize,
    rollback_notifications: VmaCloseNotifications,
}

impl PreparedMunmap {
    pub(super) fn affected_ranges(&self) -> Vec<VirtRegion> {
        self.plans.iter().map(|plan| plan.intersection).collect()
    }

    pub(super) fn rollback(self) -> VmaCloseNotifications {
        let mut notifications = self.rollback_notifications;
        for plan in self.plans {
            plan.split_lifecycle.rollback_into(&mut notifications);
        }
        notifications
    }

    pub(super) fn locked_vm_after_commit(&self) -> usize {
        self.locked_vm_after_commit
    }
}

pub(super) struct PreparedMprotect {
    plans: Vec<MprotectVmaPlan>,
    rollback_notifications: VmaCloseNotifications,
    terminal_error: Option<SystemError>,
}

impl PreparedMprotect {
    /// Every planned VMA mutation must be checked against the kernel-owned XOL
    /// mapping, independently of whether uprobe eligibility changes.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn validation_ranges(&self) -> Vec<VirtRegion> {
        self.plans.iter().map(|plan| plan.intersection).collect()
    }

    /// Only protection changes which enter the uprobe installation domain
    /// require reconciliation. Linux rejects a currently writable VMA for a
    /// new installation, but deliberately keeps an already installed site
    /// discoverable after mprotect adds WRITE. Since mprotect preserves the
    /// mapping and breakpoint page, withdrawing that site would incorrectly
    /// disable an existing probe.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn uprobe_affected_ranges(&self) -> Vec<VirtRegion> {
        self.plans
            .iter()
            .filter(|plan| {
                !super::uprobe::valid_probe_vma_flags(plan.old_vm_flags)
                    && super::uprobe::valid_probe_vma_flags(plan.new_vm_flags)
            })
            .map(|plan| plan.intersection)
            .collect()
    }

    pub(super) fn rollback(self) -> VmaCloseNotifications {
        let mut notifications = self.rollback_notifications;
        for plan in self.plans {
            plan.split_lifecycle.rollback_into(&mut notifications);
        }
        notifications
    }
}

pub(super) struct PreparedMadviseDontNeed {
    actions: Vec<(Arc<LockedVMA>, VirtRegion)>,
    terminal_error: Option<SystemError>,
}

#[cfg(target_arch = "x86_64")]
pub(super) struct MadviseUprobePublication {
    vmas: Vec<MadviseUprobeVmaPublication>,
}

#[cfg(target_arch = "x86_64")]
struct MadviseUprobeVmaPublication {
    vma: Arc<LockedVMA>,
    advised_region: VirtRegion,
    original_execute: bool,
    pte_publication: Option<(VirtRegion, bool)>,
}

impl PreparedMadviseDontNeed {
    pub(super) fn affected_ranges(&self) -> Vec<VirtRegion> {
        self.actions.iter().map(|(_, region)| *region).collect()
    }

    /// Keep refaulted DONTNEED pages non-executable until the replacement
    /// breakpoint page is ready. Existing present pages remain executable and
    /// armed until the zap itself commits; the temporary default applies only
    /// to pages faulted by the locked reconciliation which follows that zap.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn defer_uprobe_execute(&self, mm: &Arc<AddressSpace>) -> MadviseUprobePublication {
        if !super::uprobe::has_active_consumers() {
            return MadviseUprobePublication { vmas: Vec::new() };
        }
        let mut vmas: Vec<MadviseUprobeVmaPublication> = Vec::new();
        for (vma, region) in &self.actions {
            if vmas.iter().any(|current| Arc::ptr_eq(&current.vma, vma)) {
                continue;
            }
            let mut guard = vma.lock();
            let vm_flags = *guard.vm_flags();
            if !vm_flags.contains(VmFlags::VM_EXEC) {
                continue;
            }
            let Some(file) = guard.vm_file() else {
                continue;
            };
            let Some(file_start) = guard.backing_page_offset().and_then(|pgoff| {
                pgoff.checked_mul(MMArch::PAGE_SIZE).and_then(|start| {
                    start.checked_add(region.start().data() - guard.region().start().data())
                })
            }) else {
                continue;
            };
            if !super::uprobe::requires_exec_publication_barrier(
                mm,
                &file,
                vm_flags,
                file_start,
                region.size(),
            ) {
                continue;
            }
            let original_execute = guard.flags().has_execute();
            guard.set_entry_execute(false);
            vmas.push(MadviseUprobeVmaPublication {
                vma: vma.clone(),
                advised_region: *region,
                original_execute,
                pte_publication: None,
            });
        }
        MadviseUprobePublication { vmas }
    }
}

#[cfg(target_arch = "x86_64")]
impl MadviseUprobePublication {
    pub(super) fn publish(self, inner: &mut InnerAddressSpace, mm: &Arc<AddressSpace>) {
        if self.vmas.is_empty() {
            return;
        }
        let mut tlb = MmuGather::gather(mm);
        let mapper = &mut inner.user_mapper.utable;
        let mut vmas = self.vmas;
        for publication in &mut vmas {
            let mut guard = publication.vma.lock();
            let restore =
                publication.original_execute && guard.vm_flags().contains(VmFlags::VM_EXEC);
            let vma_region = *guard.region();
            guard.set_entry_execute(restore);
            let prefix = publication
                .advised_region
                .start()
                .data()
                .saturating_sub(UPROBE_INSN_COPY_SIZE - 1)
                & !(MMArch::PAGE_SIZE - 1);
            let suffix = publication
                .advised_region
                .end()
                .data()
                .checked_add(UPROBE_INSN_COPY_SIZE - 1)
                .map(page_align_up)
                .unwrap_or(publication.advised_region.end().data());
            let start = VirtAddr::new(core::cmp::max(prefix, vma_region.start().data()));
            let end = VirtAddr::new(core::cmp::min(suffix, vma_region.end().data()));
            publication.pte_publication = Some((VirtRegion::new(start, end - start), restore));
        }
        {
            let _pt_edit = mm.page_table_edit();
            for publication in vmas {
                let Some((region, restore)) = publication.pte_publication else {
                    continue;
                };
                let mut address = region.start();
                while address < region.end() {
                    if let Some((paddr, flags)) = mapper.translate(address) {
                        if flags.has_execute() != restore {
                            let table = mapper
                                .get_table(address, 0)
                                .expect("present madvise publication must have a leaf table");
                            let index = table
                                .index_of(address)
                                .expect("present madvise publication must have a leaf index");
                            unsafe {
                                table.set_entry(
                                    index,
                                    PageEntry::new(paddr, flags.set_execute(restore)),
                                );
                            }
                            tlb.accumulate_range(address);
                        }
                    }
                    address += MMArch::PAGE_SIZE;
                }
            }
        }
        tlb.finish();
    }
}

impl InnerAddressSpace {
    /// Unmap a region in the process's address space
    ///
    /// # Parameters
    ///
    /// - `start_page`: the starting page frame
    /// - `page_count`: the number of page frames to unmap
    ///
    /// # Errors
    ///
    /// - `EINVAL`: invalid argument
    /// - `ENOMEM`: out of memory
    /// - `EFAULT`: VMA state is invalid
    pub(super) fn munmap_collect(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,

        creator: &Arc<ObjectAccount>,
    ) -> Result<VmaCloseNotifications, VmaOpFailure> {
        let prepared = self.prepare_munmap(start_page, page_count, creator)?;
        Ok(self.commit_munmap(prepared))
    }

    pub(super) fn prepare_munmap(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,

        creator: &Arc<ObjectAccount>,
    ) -> Result<PreparedMunmap, VmaOpFailure> {
        defer!({
            compiler_fence(Ordering::SeqCst);
        });

        // Get the VMAs associated with the unmap operation (the user-specified region may span multiple VMAs)
        let region_to_unmap = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let vmas_related: Vec<Arc<LockedVMA>> = self.mappings.conflicts(region_to_unmap);

        let mut notifications = VmaCloseNotifications::default();
        notifications.prepare_split_retirement(vmas_related.len())?;
        let mut plans: Vec<MunmapVmaPlan> = Vec::with_capacity(vmas_related.len());
        let mut locked_vm_after_commit = self.locked_vm;

        // Iterate over each related VMA, split the current VMA into possibly three segments, then delete the segment that intersects with the target range.
        // Diagram: for each VMA that intersects region_to_unmap, split it into three segments (before / intersection / after) along the intersection,
        // then unmap only the intersection segment; before/after are re-inserted into mappings.
        //
        //          cur_vma.region (original VMA)
        //      [------------------------------]
        //                region_to_unmap
        //            [----------]
        //                 ||
        //                 \/
        //      before         intersection          after
        //   [--------]      [----------]         [--------]
        //      keep            unmap                keep
        //
        // Note: the user-specified region_to_unmap may span multiple VMAs, so each related VMA must be processed individually.
        //
        // Phase 1 only does validation and SysV split side pre-open, without modifying mappings. This way if a later
        // VMA's open_vma fails due to RMID/reference limits, the earlier VMAs will not have already been removed.
        for cur_vma in vmas_related {
            let (original_region, intersection, locked) = {
                let guard = cur_vma.lock();
                let original_region = *guard.region();
                let Some(intersection) = original_region.intersect(&region_to_unmap) else {
                    for plan in plans {
                        plan.split_lifecycle.rollback_into(&mut notifications);
                    }
                    return Err(VmaOpFailure {
                        err: SystemError::EFAULT.into(),
                        notifications,
                    });
                };
                (
                    original_region,
                    intersection,
                    guard.vm_flags().contains(VmFlags::VM_LOCKED),
                )
            };
            let locked_vm_after_unmap = if locked {
                let Some(next_locked_vm) =
                    locked_vm_after_commit.checked_sub(intersection.size() >> MMArch::PAGE_SHIFT)
                else {
                    for plan in plans {
                        plan.split_lifecycle.rollback_into(&mut notifications);
                    }
                    return Err(VmaOpFailure {
                        err: SystemError::EFAULT.into(),
                        notifications,
                    });
                };
                locked_vm_after_commit = next_locked_vm;
                Some(locked_vm_after_commit)
            } else {
                None
            };

            let split_lifecycle = match cur_vma.prepare_split_lifecycle(intersection, creator) {
                Ok(lifecycle) => lifecycle,
                Err(failure) => {
                    for plan in plans {
                        plan.split_lifecycle.rollback_into(&mut notifications);
                    }
                    let err = failure.rollback_into(&mut notifications);
                    return Err(VmaOpFailure { err, notifications });
                }
            };

            plans.push(MunmapVmaPlan {
                original_region,
                intersection,
                locked_vm_after_unmap,
                split_lifecycle,
            });
        }

        Ok(PreparedMunmap {
            plans,
            locked_vm_after_commit,
            rollback_notifications: notifications,
        })
    }

    pub(super) fn commit_munmap(&mut self, mut prepared: PreparedMunmap) -> VmaCloseNotifications {
        defer!({
            compiler_fence(Ordering::SeqCst);
        });
        let mm = self
            .outer_addr_space()
            .expect("live munmap transaction lost its AddressSpace");
        let mut tlb = MmuGather::gather(&mm);
        let mut notifications = prepared.rollback_notifications;
        prepared.plans.reverse();
        let mut plans = prepared.plans;
        while let Some(mut plan) = plans.pop() {
            let cur_vma = self
                .mappings
                .remove_vma(&plan.original_region)
                .expect("prepared munmap VMA disappeared under AddressSpace::write");
            let (before, after) = {
                let _pt_edit = mm.page_table_edit();
                let split_result = cur_vma
                    .extract(
                        plan.intersection,
                        &self.user_mapper.utable,
                        &mut plan.split_lifecycle,
                    )
                    .expect("prepared munmap intersection became invalid");
                let before = split_result.prev;
                let after = split_result.after;
                if let Some(locked_vm_after_unmap) = plan.locked_vm_after_unmap {
                    self.locked_vm = locked_vm_after_unmap;
                }
                cur_vma.unmap(&mut self.user_mapper.utable, &mut tlb);
                (before, after)
            };

            if let Some(notification) = Self::collect_vma_close(&cur_vma, plan.intersection) {
                assert!(notifications.vma.len() < notifications.vma.capacity());
                notifications.vma.push(notification);
            }
            if let Some(notification) = Self::collect_sysv_shm_close(&cur_vma) {
                assert!(notifications.sysv.len() < notifications.sysv.capacity());
                notifications.sysv.push(notification);
            }

            if let Some(before) = before {
                self.mappings.insert_vma(before);
            }

            if let Some(after) = after {
                self.mappings.insert_vma(after);
            }
            plan.split_lifecycle.commit();
            // Keep its body/backing alive through shootdown AND until the outer
            // owner releases MM. The prepared 2*N slots cover N originals.
            notifications.retire_vma(cur_vma);
        }

        // Shootdown first, then free physical pages
        tlb.finish();

        notifications
    }

    pub(super) fn detach_sysv_shm(
        &mut self,
        addr: VirtAddr,
    ) -> Result<VmaCloseNotifications, SystemError> {
        if !addr.check_aligned(MMArch::PAGE_SIZE) {
            return Err(SystemError::EINVAL);
        }

        let mut attach_file = None;
        let mut attach_id = None;
        let mut segment_size = 0usize;
        let mut targets: Vec<Arc<LockedVMA>> = Vec::new();

        for vma in self.mappings.iter_vmas_starting_at(addr) {
            let (region, pgoff, sysv, file) = {
                let guard = vma.lock();
                (
                    *guard.region(),
                    guard.backing_page_offset(),
                    guard.sysv_shm(),
                    guard.vm_file(),
                )
            };
            if !targets.is_empty()
                && region.start().data().saturating_sub(addr.data()) >= segment_size
            {
                break;
            }
            let Some(sysv) = sysv else {
                continue;
            };
            if region.start() < addr {
                continue;
            }
            let Some(pgoff) = pgoff else {
                continue;
            };

            if file.is_none() {
                continue;
            };
            let expected_pgoff = (region.start().data() - addr.data()) >> MMArch::PAGE_SHIFT;
            let first_match = attach_file.is_none();
            if first_match {
                if pgoff != expected_pgoff {
                    continue;
                }
                segment_size = page_align_up(sysv.size());
                attach_id = Some(sysv.attach_id());
                attach_file = file;
            } else {
                if region.end().data().saturating_sub(addr.data()) > segment_size {
                    break;
                }
                if attach_id != Some(sysv.attach_id()) {
                    continue;
                }
                if pgoff != expected_pgoff {
                    continue;
                }
                let Some(expected_file) = attach_file.as_ref() else {
                    continue;
                };
                let Some(file) = file else {
                    continue;
                };
                if !Arc::ptr_eq(&file, expected_file) {
                    continue;
                }
            }
            targets.push(vma.clone());
        }

        if targets.is_empty() {
            return Err(SystemError::EINVAL);
        }

        let locked_pages = targets.iter().try_fold(0usize, |acc, target| {
            let guard = target.lock();
            if guard.vm_flags().contains(VmFlags::VM_LOCKED) {
                acc.checked_add(guard.region().size() >> MMArch::PAGE_SHIFT)
                    .ok_or(SystemError::EOVERFLOW)
            } else {
                Ok(acc)
            }
        })?;
        let new_locked_vm = self.locked_vm.checked_sub(locked_pages).ok_or_else(|| {
            error!(
                "shmdt locked_vm accounting underflow: locked_vm={}, pages={}",
                self.locked_vm, locked_pages
            );
            debug_assert!(
                false,
                "shmdt locked_vm accounting underflow: locked_vm={}, pages={}",
                self.locked_vm, locked_pages
            );
            SystemError::EFAULT
        })?;

        let mm = self.outer_addr_space().ok_or(SystemError::EFAULT)?;
        let _pt_edit = mm.page_table_edit();
        let mut tlb = MmuGather::gather(&mm);
        let mut notifications = VmaCloseNotifications::default();

        for target in targets {
            let region = *target.lock().region();
            let vma = self
                .mappings
                .remove_vma(&region)
                .ok_or(SystemError::EFAULT)?;
            if let Some(notification) = Self::collect_vma_close(&vma, region) {
                notifications.vma.push(notification);
            }
            if let Some(notification) = Self::collect_sysv_shm_close(&vma) {
                notifications.sysv.push(notification);
            }
            vma.unmap(&mut self.user_mapper.utable, &mut tlb);
        }
        self.locked_vm = new_locked_vm;
        tlb.finish();

        Ok(notifications)
    }

    pub(super) fn collect_sysv_shm_close(vma: &Arc<LockedVMA>) -> Option<Arc<SysVShmAttach>> {
        vma.lock().sysv_shm()
    }

    pub(super) fn notify_sysv_shm_close(notification: Arc<SysVShmAttach>) {
        notification.close_vma();
    }

    pub(crate) fn notify_close_notifications(notifications: VmaCloseNotifications) {
        for notification in notifications.vma {
            Self::notify_vma_close(notification);
        }
        for notification in notifications.sysv {
            Self::notify_sysv_shm_close(notification);
        }
    }

    pub(super) fn collect_vma_close(
        vma: &Arc<LockedVMA>,
        region: VirtRegion,
    ) -> Option<VmaCloseNotification> {
        let (file, vm_flags) = {
            let guard = vma.lock();
            let file = guard.vm_file()?;
            (file, *guard.vm_flags())
        };

        Some(VmaCloseNotification {
            file,
            region,
            vm_flags,
        })
    }

    pub(super) fn notify_vma_close(notification: VmaCloseNotification) {
        notification.file.with_io_fs(|fs| {
            fs.vma_close(
                &notification.file,
                notification.region,
                notification.vm_flags,
            )
        });
    }

    pub(super) fn mprotect_collect(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        prot_flags: ProtFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), VmaOpFailure> {
        let prepared = self.prepare_mprotect(start_page, page_count, prot_flags, creator)?;
        let (deferred_execute, notifications, terminal_error) = self.commit_mprotect(prepared);
        #[cfg(target_arch = "x86_64")]
        {
            let mm = self
                .outer_addr_space()
                .expect("live mprotect transaction lost its AddressSpace");
            self.publish_mprotect_permissions(&mm, deferred_execute);
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = deferred_execute;
        match terminal_error {
            Some(err) => Err(VmaOpFailure {
                err: err.into(),
                notifications,
            }),
            None => {
                // Only a failed split contributes deferred retirement here.
                debug_assert!(notifications.is_empty());
                Ok(())
            }
        }
    }

    pub(super) fn prepare_mprotect(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        prot_flags: ProtFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<PreparedMprotect, VmaOpFailure> {
        #[cfg(target_arch = "x86_64")]
        let mm = self
            .outer_addr_space()
            .expect("live mprotect transaction lost its AddressSpace");
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let regions = self.mappings.conflicts(region);
        let limits = super::limits::VmExpansionLimits::current();
        let used_bytes = self.vma_usage_bytes();
        let mut projected_data = self.mappings.data_usage_bytes();
        let mut cursor = region.start();
        let mut terminal_error = None;
        let mut plans: Vec<MprotectVmaPlan> = Vec::with_capacity(regions.len());
        let mut rollback_notifications = VmaCloseNotifications::default();
        rollback_notifications.prepare_split_retirement(regions.len())?;
        // Linux commits each VMA in address order before inspecting the next.
        // Prepare that successful prefix first, including its projected DATA
        // usage, then publish it under the same mm write guard.
        for r in &regions {
            let (original_region, old_vm_flags, new_vm_flags, defer_uprobe_execute) = {
                let guard = r.lock();
                let intersection = guard.region().intersect(&region).unwrap();
                if intersection.start() != cursor {
                    terminal_error = Some(SystemError::ENOMEM);
                    break;
                }
                if !guard.can_have_flags(prot_flags) {
                    terminal_error = Some(SystemError::EACCES);
                    break;
                }
                let old_vm_flags = *guard.vm_flags();
                let access_flags = VmFlags::VM_READ | VmFlags::VM_WRITE | VmFlags::VM_EXEC;
                let new_vm_flags = (old_vm_flags & !access_flags) | VmFlags::from(prot_flags);
                if new_vm_flags == old_vm_flags {
                    cursor = intersection.end();
                    continue;
                }
                if let Some(file) = guard.vm_file() {
                    if let Err(err) = file.with_io_fs(|fs| fs.mprotect(old_vm_flags, new_vm_flags))
                    {
                        terminal_error = Some(err);
                        break;
                    }
                }
                // Check the old and new flags with identical AS usage. A
                // protection change cannot itself expand AS, even after its
                // limit was lowered below the already mapped virtual size.
                if new_vm_flags.contains(VmFlags::VM_WRITE)
                    && !limits.allows(
                        used_bytes,
                        projected_data,
                        new_vm_flags,
                        intersection.size(),
                    )
                    && limits.allows(
                        used_bytes,
                        projected_data,
                        old_vm_flags,
                        intersection.size(),
                    )
                {
                    terminal_error = Some(SystemError::ENOMEM);
                    break;
                }
                #[cfg(target_arch = "x86_64")]
                let defer_uprobe_execute = {
                    let old_eligible = super::uprobe::valid_probe_vma_flags(old_vm_flags);
                    let new_eligible = super::uprobe::valid_probe_vma_flags(new_vm_flags);
                    if !old_eligible && new_eligible {
                        if let (Some(file), Some(pgoff)) =
                            (guard.vm_file(), guard.backing_page_offset())
                        {
                            let intersection = guard.region().intersect(&region).unwrap();
                            let file_start =
                                pgoff.checked_mul(MMArch::PAGE_SIZE).and_then(|start| {
                                    start.checked_add(
                                        intersection.start().data() - guard.region().start().data(),
                                    )
                                });
                            file_start.is_some_and(|file_start| {
                                super::uprobe::requires_exec_publication_barrier(
                                    &mm,
                                    &file,
                                    new_vm_flags,
                                    file_start,
                                    intersection.size(),
                                )
                            })
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                #[cfg(not(target_arch = "x86_64"))]
                let defer_uprobe_execute = false;
                (
                    *guard.region(),
                    old_vm_flags,
                    new_vm_flags,
                    defer_uprobe_execute,
                )
            };
            let intersection = original_region.intersect(&region).unwrap();
            let split_lifecycle = match r.prepare_split_lifecycle(intersection, creator) {
                Ok(lifecycle) => lifecycle,
                Err(failure) => {
                    let err = failure.rollback_into(&mut rollback_notifications);
                    if plans.is_empty() {
                        return Err(VmaOpFailure {
                            err,
                            notifications: rollback_notifications,
                        });
                    }
                    terminal_error = Some(err.into_errno());
                    break;
                }
            };
            if old_vm_flags.is_data_mapping() {
                projected_data = projected_data
                    .checked_sub(intersection.size())
                    .expect("mprotect DATA projection underflow");
            }
            if new_vm_flags.is_data_mapping() {
                projected_data = projected_data
                    .checked_add(intersection.size())
                    .expect("mprotect DATA projection exceeds address space");
            }
            cursor = intersection.end();
            plans.push(MprotectVmaPlan {
                original_region,
                intersection,
                #[cfg(target_arch = "x86_64")]
                old_vm_flags,
                #[cfg(target_arch = "x86_64")]
                defer_uprobe_execute,
                new_vm_flags,
                split_lifecycle,
            });
        }

        if terminal_error.is_none() && cursor != region.end() {
            terminal_error = Some(SystemError::ENOMEM);
        }
        Ok(PreparedMprotect {
            plans,
            rollback_notifications,
            terminal_error,
        })
    }

    pub(super) fn commit_mprotect(
        &mut self,
        prepared: PreparedMprotect,
    ) -> (
        Vec<Arc<LockedVMA>>,
        VmaCloseNotifications,
        Option<SystemError>,
    ) {
        let mm = self
            .outer_addr_space()
            .expect("live mprotect transaction lost its AddressSpace");
        let mut tlb = MmuGather::gather(&mm);
        let mapper = &mut self.user_mapper.utable;

        let mut deferred_execute = Vec::new();
        for mut plan in prepared.plans {
            let r = self
                .mappings
                .remove_vma(&plan.original_region)
                .expect("prepared mprotect VMA disappeared under AddressSpace::write");

            let (before, after) = {
                let _pt_edit = mm.page_table_edit();
                let split_result = r
                    .extract(plan.intersection, mapper, &mut plan.split_lifecycle)
                    .expect("prepared mprotect intersection became invalid");

                let mut r_guard = r.lock();
                r_guard.set_vm_flags(plan.new_vm_flags);
                r_guard.set_flags();
                #[cfg(target_arch = "x86_64")]
                if plan.defer_uprobe_execute {
                    // Do not expose either instruction fetch or newly granted
                    // writes until the old breakpoint byte has been withdrawn.
                    // Otherwise RX -> RWX can let a sibling overwrite the site
                    // before withdrawal restores old_instruction[0].
                    r_guard.set_entry_execute(false);
                    r_guard.set_entry_write(false);
                    deferred_execute.push(r.clone());
                }
                let new_flags = r_guard.flags();
                r_guard.remap(new_flags, mapper, &mut tlb);
                (split_result.prev, split_result.after)
            };

            if let Some(before) = before {
                self.mappings.insert_vma(before);
            }
            if let Some(after) = after {
                self.mappings.insert_vma(after);
            }
            self.mappings.insert_vma(r);
            plan.split_lifecycle.commit();
        }

        // Unified shootdown. mprotect does not free physical pages; tlb.finish() mainly flushes the TLB.
        tlb.finish();
        (
            deferred_execute,
            prepared.rollback_notifications,
            prepared.terminal_error,
        )
    }

    /// Publish final PTE permissions only after every matching uprobe has been
    /// withdrawn or installed in the temporarily non-executable/non-writable
    /// mprotect result.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn publish_mprotect_permissions(
        &mut self,
        mm: &Arc<AddressSpace>,
        vmas: Vec<Arc<LockedVMA>>,
    ) {
        if vmas.is_empty() {
            return;
        }
        let mut tlb = MmuGather::gather(mm);
        let mapper = &mut self.user_mapper.utable;
        for vma in vmas {
            let mut guard = vma.lock();
            guard.set_flags();
            let flags = guard.flags();
            guard.remap(flags, mapper, &mut tlb);
        }
        tlb.finish();
    }

    pub fn mprotect(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        prot_flags: ProtFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), MemoryAllocationError> {
        match self.mprotect_collect(start_page, page_count, prot_flags, creator) {
            Ok(()) => Ok(()),
            Err(failure) => {
                Self::notify_close_notifications(failure.notifications);
                Err(failure.err)
            }
        }
    }

    pub(super) fn mincore(
        &self,
        mm: &AddressSpace,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        vec: &mut [u8],
    ) -> Result<(), SystemError> {
        let mapper = &self.user_mapper.utable;

        if self.mappings.contains(start_page.virt_address()).is_none() {
            return Err(SystemError::ENOMEM);
        }

        let mut last_vaddr = start_page.virt_address();
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let mut vmas = self.mappings.conflicts(region);
        // To ensure correct address contiguity checks, iterate in ascending order of start address
        vmas.sort_by_key(|v| v.lock().region().start().data());
        let mut offset = 0;
        for v in vmas {
            let region = *v.lock().region();
            // Ensure adjacent VMAs are contiguous
            if region.start() != last_vaddr && last_vaddr != start_page.virt_address() {
                return Err(SystemError::ENOMEM);
            }
            let start_vaddr = last_vaddr;
            let end_vaddr =
                core::cmp::min(region.end(), start_page.virt_address() + page_count.bytes());
            let page_count_this_vma = (end_vaddr - start_vaddr) >> MMArch::PAGE_SHIFT;
            let result = vec
                .get_mut(offset..offset + page_count_this_vma)
                .ok_or(SystemError::EINVAL)?;
            v.do_mincore(mm, mapper, start_vaddr, result);
            offset += page_count_this_vma;
            last_vaddr = end_vaddr;
        }

        // Verify coverage completeness: if the tail end does not cover the requested range, return ENOMEM
        if last_vaddr != region.end() {
            return Err(SystemError::ENOMEM);
        }

        return Ok(());
    }

    pub fn count_unlocked_pages_for_mlock(
        &self,
        start: VirtAddr,
        len: usize,
    ) -> Result<usize, SystemError> {
        let target = Self::checked_user_region(start, len)?;
        let mut vmas = self.mappings.conflicts(target);
        vmas.sort_by_key(|vma| vma.lock().region().start().data());

        let mut cursor = target.start();
        let mut unlocked_pages = 0usize;
        for vma in vmas {
            let guard = vma.lock();
            let region = *guard.region();
            let Some(intersection) = region.intersect(&target) else {
                continue;
            };
            if intersection.start() > cursor {
                return Err(SystemError::ENOMEM);
            }
            if intersection.end() > cursor {
                if !guard.vm_flags().contains(VmFlags::VM_LOCKED) {
                    unlocked_pages = unlocked_pages
                        .checked_add(intersection.size() >> MMArch::PAGE_SHIFT)
                        .ok_or(SystemError::ENOMEM)?;
                }
                cursor = intersection.end();
            }
            if cursor >= target.end() {
                break;
            }
        }

        if cursor != target.end() {
            return Err(SystemError::ENOMEM);
        }
        Ok(unlocked_pages)
    }

    pub fn count_unlocked_pages_for_mlockall(&self) -> Result<usize, SystemError> {
        let mut unlocked_pages = 0usize;
        for vma in self.mappings.iter_vmas() {
            let guard = vma.lock();
            if !guard.vm_flags().contains(VmFlags::VM_LOCKED) {
                unlocked_pages = unlocked_pages
                    .checked_add(guard.region().size() >> MMArch::PAGE_SHIFT)
                    .ok_or(SystemError::ENOMEM)?;
            }
        }

        Ok(unlocked_pages)
    }

    pub(crate) fn apply_mlockall_current_collect(
        &mut self,
        new_flags: VmFlags,

        creator: &Arc<ObjectAccount>,
    ) -> VmaCloseNotifications {
        let ranges = self
            .mappings
            .iter_vmas()
            .map(|vma| {
                let guard = vma.lock();
                (guard.region().start(), guard.region().size())
            })
            .collect::<Vec<_>>();

        let mut notifications = VmaCloseNotifications::default();
        for (start, len) in ranges {
            if let Err(failure) = self.apply_vma_lock_flags_collect(start, len, new_flags, creator)
            {
                notifications.extend(failure.notifications);
            }
        }

        notifications
    }

    pub fn apply_mlockall_current(
        &mut self,
        new_flags: VmFlags,
        creator: &Arc<ObjectAccount>,
    ) -> Result<(), SystemError> {
        let notifications = self.apply_mlockall_current_collect(new_flags, creator);
        Self::notify_close_notifications(notifications);
        Ok(())
    }

    pub fn set_mlock_future(&mut self, flags: VmFlags) {
        self.mlock_future = flags;
    }

    pub(crate) fn clear_all_vma_lock_flags_collect(
        &mut self,
        creator: &Arc<ObjectAccount>,
    ) -> VmaCloseNotifications {
        self.mlock_future = VmFlags::VM_NONE;
        let ranges = self
            .mappings
            .iter_vmas()
            .filter_map(|vma| {
                let guard = vma.lock();
                if guard
                    .vm_flags()
                    .intersects(VmFlags::VM_LOCKED | VmFlags::VM_LOCKONFAULT)
                {
                    Some((guard.region().start(), guard.region().size()))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        let mut notifications = VmaCloseNotifications::default();
        for (start, len) in ranges {
            if let Err(failure) =
                self.apply_vma_lock_flags_collect(start, len, VmFlags::VM_NONE, creator)
            {
                notifications.extend(failure.notifications);
            }
        }

        notifications
    }

    pub fn clear_all_vma_lock_flags(
        &mut self,
        creator: &Arc<ObjectAccount>,
    ) -> Result<(), SystemError> {
        let notifications = self.clear_all_vma_lock_flags_collect(creator);
        Self::notify_close_notifications(notifications);
        Ok(())
    }

    pub(crate) fn apply_vma_lock_flags_collect(
        &mut self,
        start: VirtAddr,
        len: usize,
        new_flags: VmFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), VmaOpFailure> {
        let target = Self::checked_user_region(start, len)?;
        self.count_unlocked_pages_for_mlock(start, len)?;

        let wants_locked = new_flags.contains(VmFlags::VM_LOCKED);
        let mut vmas = self.mappings.conflicts(target);
        vmas.sort_by_key(|vma| vma.lock().region().start().data());

        let mut notifications = VmaCloseNotifications::default();
        for cur_vma in vmas {
            let (original_region, intersection, old_flags) = {
                let guard = cur_vma.lock();
                (
                    *guard.region(),
                    guard
                        .region()
                        .intersect(&target)
                        .ok_or(SystemError::EFAULT)?,
                    *guard.vm_flags(),
                )
            };
            if old_flags.is_mlock_flag_unsupported() {
                continue;
            }
            let old_locked = old_flags.contains(VmFlags::VM_LOCKED);
            let committed_flags = (old_flags & VmFlags::VM_LOCKED_CLEAR_MASK) | new_flags;
            if committed_flags == old_flags {
                continue;
            }
            let pages = intersection.size() >> MMArch::PAGE_SHIFT;
            let locked_vm_after = if wants_locked && !old_locked {
                Some(
                    self.locked_vm
                        .checked_add(pages)
                        .ok_or(SystemError::ENOMEM)?,
                )
            } else if !wants_locked && old_locked {
                Some(
                    self.locked_vm
                        .checked_sub(pages)
                        .ok_or(SystemError::ENOMEM)?,
                )
            } else {
                None
            };
            if intersection != original_region {
                notifications.prepare_split_retirement(1)?;
            }
            let mut split_lifecycle = match cur_vma.prepare_split_lifecycle(intersection, creator) {
                Ok(lifecycle) => lifecycle,
                Err(failure) => {
                    let err = failure.rollback_into(&mut notifications);
                    return Err(VmaOpFailure { err, notifications });
                }
            };
            let cur_vma = match self.mappings.remove_vma(&original_region) {
                Some(vma) => vma,
                None => {
                    split_lifecycle.rollback_into(&mut notifications);
                    return Err(VmaOpFailure {
                        err: SystemError::EFAULT.into(),
                        notifications,
                    });
                }
            };

            let split_result =
                match cur_vma.extract(intersection, &self.user_mapper.utable, &mut split_lifecycle)
                {
                    Some(split_result) => split_result,
                    None => {
                        self.mappings.insert_vma(cur_vma.clone());
                        split_lifecycle.rollback_into(&mut notifications);
                        return Err(VmaOpFailure {
                            err: SystemError::EFAULT.into(),
                            notifications,
                        });
                    }
                };
            let (before, after) = (split_result.prev, split_result.after);

            {
                let mut guard = cur_vma.lock();
                guard.set_vm_flags(committed_flags);
            }

            if let Some(locked_vm_after) = locked_vm_after {
                self.locked_vm = locked_vm_after;
            }
            self.update_present_page_mlock_refs(
                &cur_vma,
                intersection.start(),
                intersection.end(),
                old_locked,
                wants_locked,
            );

            if let Some(before) = before {
                self.mappings.insert_vma(before);
            }
            if let Some(after) = after {
                self.mappings.insert_vma(after);
            }
            self.mappings.insert_vma(cur_vma);
            split_lifecycle.commit();
        }

        if !wants_locked {
            self.munlock_vma_pages_range(target.start(), target.end())?;
        }

        Ok(())
    }

    pub fn apply_vma_lock_flags(
        &mut self,
        start: VirtAddr,
        len: usize,
        new_flags: VmFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), MemoryAllocationError> {
        match self.apply_vma_lock_flags_collect(start, len, new_flags, creator) {
            Ok(()) => Ok(()),
            Err(failure) => {
                Self::notify_close_notifications(failure.notifications);
                Err(failure.err)
            }
        }
    }

    pub(super) fn checked_user_region(
        start: VirtAddr,
        len: usize,
    ) -> Result<VirtRegion, SystemError> {
        if len == 0 {
            return Err(SystemError::EINVAL);
        }
        if !start.check_aligned(MMArch::PAGE_SIZE) {
            return Err(SystemError::EINVAL);
        }
        let end = start.data().checked_add(len).ok_or(SystemError::EINVAL)?;
        if end > MMArch::USER_END_VADDR.data() {
            return Err(SystemError::EINVAL);
        }
        Ok(VirtRegion::new(start, len))
    }

    fn munlock_vma_pages_range(
        &mut self,
        start: VirtAddr,
        end: VirtAddr,
    ) -> Result<(), SystemError> {
        let mapper = &self.user_mapper.utable;
        let mut vaddr = start;
        while vaddr < end {
            if let Some((paddr, _)) = mapper.translate(vaddr) {
                let page = {
                    let mut page_manager_guard = page_manager_lock();
                    page_manager_guard.get(&paddr)
                };
                if let Some(page) = page {
                    Self::remove_page_unevictable_if_unneeded(&page);
                }
            }
            vaddr = VirtAddr::new(vaddr.data() + MMArch::PAGE_SIZE);
        }
        Ok(())
    }

    pub(crate) fn remove_page_unevictable_if_unneeded(page: &Arc<Page>) {
        let mut page_guard = page.write();
        if !page_guard.flags().contains(PageFlags::PG_UNEVICTABLE)
            || page_guard.has_unevictable_source()
        {
            return;
        }

        page_guard.remove_flags(PageFlags::PG_UNEVICTABLE);
    }

    fn madvise_uses_range_without_vma_split(behavior: MadvFlags) -> bool {
        behavior == MadvFlags::MADV_DONTNEED
            || behavior == MadvFlags::MADV_DONTNEED_LOCKED
            || behavior == MadvFlags::MADV_WILLNEED
            || behavior == MadvFlags::MADV_COLD
            || behavior == MadvFlags::MADV_PAGEOUT
            || behavior == MadvFlags::MADV_FREE
            || behavior == MadvFlags::MADV_POPULATE_READ
            || behavior == MadvFlags::MADV_POPULATE_WRITE
    }

    pub(super) fn prepare_madvise_dontneed(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        behavior: MadvFlags,
    ) -> PreparedMadviseDontNeed {
        debug_assert!(
            behavior == MadvFlags::MADV_DONTNEED || behavior == MadvFlags::MADV_DONTNEED_LOCKED
        );
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let (regions, has_unmapped) = self.mappings.conflicts_with_unmapped(region);
        let mut actions = Vec::with_capacity(regions.len());
        let mut terminal_error = None;

        // Preserve Linux's range-walk partial semantics: an invalid VMA stops
        // the walk, but earlier VMAs remain advised.  Only that committed
        // prefix is exposed to the uprobe withdrawal transaction.
        for vma in regions {
            let guard = vma.lock();
            let vm_flags = *guard.vm_flags();
            if vm_flags.contains(VmFlags::VM_PFNMAP)
                || (behavior == MadvFlags::MADV_DONTNEED && vm_flags.contains(VmFlags::VM_LOCKED))
            {
                terminal_error = Some(SystemError::EINVAL);
                break;
            }
            let intersection = guard.region().intersect(&region).unwrap();
            drop(guard);
            actions.push((vma, intersection));
        }
        if terminal_error.is_none() && has_unmapped {
            terminal_error = Some(SystemError::ENOMEM);
        }
        PreparedMadviseDontNeed {
            actions,
            terminal_error,
        }
    }

    pub(super) fn commit_madvise_dontneed(
        &mut self,
        prepared: PreparedMadviseDontNeed,
    ) -> Result<(), VmaOpFailure> {
        let mm = self
            .outer_addr_space()
            .expect("live madvise transaction lost its AddressSpace");
        let mut tlb = MmuGather::gather(&mm);
        for (vma, intersection) in prepared.actions {
            let _pt_edit = mm.page_table_edit();
            vma.unmap_range(
                intersection,
                &self.user_mapper.utable,
                &mut tlb,
                UnmapMappingMode::EvenCow,
            );
        }
        tlb.finish();
        match prepared.terminal_error {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    }

    pub(super) fn madvise_collect(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        behavior: MadvFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), VmaOpFailure> {
        let mm = self.outer_addr_space().ok_or(SystemError::EFAULT)?;
        let mut tlb = MmuGather::gather(&mm);

        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let (regions, has_unmapped) = self.mappings.conflicts_with_unmapped(region);

        if behavior == MadvFlags::MADV_DONTNEED || behavior == MadvFlags::MADV_DONTNEED_LOCKED {
            let prepared = self.prepare_madvise_dontneed(start_page, page_count, behavior);
            return self.commit_madvise_dontneed(prepared);
        }

        if behavior == MadvFlags::MADV_DOFORK {
            for vma in &regions {
                if vma.lock().vm_flags().contains(VmFlags::VM_IO) {
                    return Err(SystemError::EINVAL.into());
                }
            }
        }
        if behavior == MadvFlags::MADV_REMOVE {
            return if regions.is_empty() {
                Err(SystemError::ENOMEM.into())
            } else {
                Err(SystemError::EINVAL.into())
            };
        }

        if Self::madvise_uses_range_without_vma_split(behavior) {
            for r in regions {
                let _pt_edit = mm.page_table_edit();
                let mapper = &mut self.user_mapper.utable;
                r.do_madvise(behavior, mapper, &mut tlb)
            }
            tlb.finish();
            return if has_unmapped {
                Err(SystemError::ENOMEM.into())
            } else {
                Ok(())
            };
        }

        let mapper = &mut self.user_mapper.utable;
        let mut plans: Vec<MadviseVmaPlan> = Vec::with_capacity(regions.len());
        let mut rollback_notifications = VmaCloseNotifications::default();
        rollback_notifications.prepare_split_retirement(regions.len())?;
        for r in &regions {
            let (original_region, old_flags) = {
                let guard = r.lock();
                (*guard.region(), *guard.vm_flags())
            };
            let new_flags = match r.madvise_updated_flags(behavior) {
                Ok(Some(new_flags)) => new_flags,
                Ok(None) => continue,
                Err(err) => {
                    for plan in plans {
                        plan.split_lifecycle
                            .rollback_into(&mut rollback_notifications);
                    }
                    return Err(VmaOpFailure {
                        err: err.into(),
                        notifications: rollback_notifications,
                    });
                }
            };
            if new_flags == old_flags {
                continue;
            };
            let intersection = original_region.intersect(&region).unwrap();
            let split_lifecycle = match r.prepare_split_lifecycle(intersection, creator) {
                Ok(lifecycle) => lifecycle,
                Err(failure) => {
                    for plan in plans {
                        plan.split_lifecycle
                            .rollback_into(&mut rollback_notifications);
                    }
                    let err = failure.rollback_into(&mut rollback_notifications);
                    return Err(VmaOpFailure {
                        err,
                        notifications: rollback_notifications,
                    });
                }
            };
            plans.push(MadviseVmaPlan {
                original_region,
                intersection,
                split_lifecycle,
            });
        }

        for mut plan in plans {
            let r = match self.mappings.remove_vma(&plan.original_region) {
                Some(vma) => vma,
                None => {
                    plan.split_lifecycle
                        .rollback_into(&mut rollback_notifications);
                    return Err(VmaOpFailure {
                        err: SystemError::EFAULT.into(),
                        notifications: rollback_notifications,
                    });
                }
            };

            let madvise_result: Result<VmaSplitSides, SystemError> = {
                let _pt_edit = mm.page_table_edit();
                let split_result = r
                    .extract(plan.intersection, mapper, &mut plan.split_lifecycle)
                    .expect("Failed to extract VMA");
                r.do_madvise(behavior, mapper, &mut tlb);
                Ok((split_result.prev, split_result.after))
            };
            let (before, after) = match madvise_result {
                Ok(result) => result,
                Err(err) => {
                    self.mappings.insert_vma(r);
                    plan.split_lifecycle
                        .rollback_into(&mut rollback_notifications);
                    return Err(VmaOpFailure {
                        err: err.into(),
                        notifications: rollback_notifications,
                    });
                }
            };
            if let Some(before) = before {
                self.mappings.insert_vma(before);
            }
            if let Some(after) = after {
                self.mappings.insert_vma(after);
            }
            self.mappings.insert_vma(r);
            plan.split_lifecycle.commit();
        }
        tlb.finish();
        if has_unmapped {
            Err(SystemError::ENOMEM.into())
        } else {
            Ok(())
        }
    }

    pub fn madvise(
        &mut self,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        behavior: MadvFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(), MemoryAllocationError> {
        match self.madvise_collect(start_page, page_count, behavior, creator) {
            Ok(()) => Ok(()),
            Err(failure) => {
                Self::notify_close_notifications(failure.notifications);
                Err(failure.err)
            }
        }
    }

    /// Clear the page table entries for file mappings associated with the given inode, preserving the VMA so that future accesses trigger a page fault and handle it according to the latest file size
    pub fn zap_file_mappings(&mut self, inode_id: InodeId) -> Result<(), SystemError> {
        let mut targets: Vec<Arc<LockedVMA>> = Vec::new();
        for vma in self.mappings.iter_vmas() {
            let guard = vma.lock();
            if let Some(file) = guard.vm_file() {
                if file.inode().metadata()?.inode_id == inode_id {
                    targets.push(vma.clone());
                }
            }
        }

        let mm = self.outer_addr_space().ok_or(SystemError::EFAULT)?;
        let _pt_edit = mm.page_table_edit();
        let mut tlb = MmuGather::gather(&mm);
        for vma in targets {
            vma.unmap(&mut self.user_mapper.utable, &mut tlb);
        }
        tlb.finish();
        Ok(())
    }

    /// Create a new user stack
    ///
    /// ## Parameters
    ///
    /// - `size`: the stack size
    pub fn new_user_stack(
        &mut self,
        size: usize,
        creator: Option<&Arc<ObjectAccount>>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Result<(), MemoryAllocationError> {
        assert!(self.user_stack.is_none(), "User stack already exists");
        let stack = UserStack::new(self, None, size, creator, data_account)?;
        self.user_stack = Some(stack);
        return Ok(());
    }

    #[inline(always)]
    pub fn user_stack_mut(&mut self) -> Option<&mut UserStack> {
        return self.user_stack.as_mut();
    }

    /// Unmap all mappings in the user address space
    pub unsafe fn unmap_all(&mut self) {
        #[cfg(target_arch = "riscv64")]
        {
            self.signal_trampoline = None;
        }
        // Two calling scenarios:
        // 1) Explicit call (still has external `Arc<AddressSpace>` references): `outer.upgrade()` returns `Some`,
        //    taking the normal mm-aware shootdown + release path.
        // 2) `Drop for InnerAddressSpace`: at this point `Arc<AddressSpace>` is inside `drop_slow`,
        //    strong-count is already 0, so `Weak::upgrade()` must return `None`. On this path we have already
        //    cleaned up `active_cpus` inside exit/switch_process; no CPU still holds this mm's TLB,
        //    so we use `MmuGather::gather_teardown()`, skipping cross-core shootdown, only tearing down PTEs
        //    and releasing physical pages in INV-3 order ("flush first, release later").
        let mm_arc = self.outer_addr_space();
        let pt_edit = mm_arc.as_ref().map(|mm| mm.page_table_edit());
        let mut tlb = match mm_arc.as_ref() {
            Some(mm) => MmuGather::gather(mm),
            None => MmuGather::gather_teardown(),
        };
        // Full-mm flush (fullmm); no need to accumulate ranges.
        tlb.set_fullmm();
        let unmapped_vmas = self.mappings.take_all_vmas_for_teardown();
        for vma in &unmapped_vmas {
            if vma.mapped() {
                vma.unmap(&mut self.user_mapper.utable, &mut tlb);
            }
        }
        tlb.finish();
        drop(pt_edit);
        // The core has retired all detached PTE/Page/PT owners. Test-only
        // denial stops here; VMA callbacks may legitimately perform FS I/O.
        #[cfg(feature = "mm_selftest")]
        crate::mm::oom::denial::end_victim_core_retirement();
        // The original set retains each VMA and its unchanged file/flags/SysV
        // metadata until every PTE has crossed its TLB barrier. Consume it
        // directly, without another full-MM notification collection.
        for vma in unmapped_vmas {
            let region = *vma.lock().region();
            let file_close = Self::collect_vma_close(&vma, region);
            let sysv_close = Self::collect_sysv_shm_close(&vma);
            drop(vma);
            if let Some(notification) = file_close {
                Self::notify_vma_close(notification);
            }
            if let Some(notification) = sysv_close {
                Self::notify_sysv_shm_close(notification);
            }
        }
    }

    /// Validate a byte request and derive the page extent it would change.
    pub(super) fn brk_change(&self, requested: VirtAddr) -> Result<BrkChange, SystemError> {
        if requested < self.brk_start || requested >= MMArch::USER_END_VADDR {
            return Err(SystemError::ENOMEM);
        }
        let align = |addr: VirtAddr| {
            addr.data()
                .checked_add(MMArch::PAGE_SIZE - 1)
                .map(|end| VirtAddr::new(end & !(MMArch::PAGE_SIZE - 1)))
                .ok_or(SystemError::ENOMEM)
        };
        let old_end = align(self.brk)?;
        let new_end = align(requested)?;
        let region = if old_end < new_end {
            Some(VirtRegion::new(old_end, new_end - old_end))
        } else if new_end < old_end {
            Some(VirtRegion::new(new_end, old_end - new_end))
        } else {
            None
        };
        Ok(BrkChange {
            old_end,
            new_end,
            region,
        })
    }

    /// Linux checks the exact data+heap bytes even for a same-page break
    /// change, and may_expand_vm additionally checks data pages on growth.
    fn check_brk_data_limit(&self, requested: VirtAddr, limit: usize) -> Result<(), SystemError> {
        if limit == usize::MAX {
            return Ok(());
        }
        let heap = requested
            .data()
            .checked_sub(self.brk_start.data())
            .ok_or(SystemError::ENOMEM)?;
        let data = self
            .end_data
            .data()
            .checked_sub(self.start_data.data())
            .ok_or(SystemError::ENOMEM)?;
        if heap.checked_add(data).is_none_or(|bytes| bytes > limit) {
            return Err(SystemError::ENOMEM);
        }
        Ok(())
    }

    /// Commit a byte break after validating limits and changing its page extent.
    /// The caller consumes deferred notifications/population outside the MM lock.
    pub(super) unsafe fn set_brk(
        &mut self,
        requested: VirtAddr,
        data_limit: usize,
        creator: Option<&Arc<ObjectAccount>>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Result<BrkOutcome, MmapFailure> {
        let change = self.brk_change(requested)?;
        self.check_brk_data_limit(requested, data_limit)?;
        let old_brk = self.brk;
        let mut notifications = VmaCloseNotifications::default();
        let mut post_commit_population = None;
        if change.new_end > change.old_end {
            let region = change.region.expect("growing break has a page extent");
            if self.mappings.has_conflict(region) {
                return Err(SystemError::ENOMEM.into());
            }
            self.map_anonymous(
                change.old_end,
                region.size(),
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS | MapFlags::MAP_FIXED_NOREPLACE,
                true,
                false,
                creator,
                data_account,
            )?;
            post_commit_population = self.mappings.contains(change.old_end).and_then(|vma| {
                vma.lock()
                    .vm_flags()
                    .contains(VmFlags::VM_LOCKED)
                    .then(|| (region, Arc::downgrade(&vma)))
            });
        } else if change.new_end < change.old_end {
            let region = change.region.expect("shrinking break has a page extent");
            notifications = self.munmap_collect(
                VirtPageFrame::new(region.start()),
                PageFrameCount::from_bytes(region.size()).unwrap(),
                creator.ok_or(SystemError::EINVAL)?,
            )?;
        }
        // The logical break changes only after the page transaction commits.
        self.brk = requested;
        Ok(BrkOutcome {
            old_brk,
            post_commit_population,
            notifications,
        })
    }

    pub(super) fn find_free_at_prepare(
        &mut self,
        min_vaddr: VirtAddr,
        vaddr: VirtAddr,
        size: usize,
        flags: MapFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<VirtRegion, MemoryAllocationError> {
        self.find_free_at_internal(min_vaddr, vaddr, size, flags, false, creator)
            .map(|(region, _)| region)
            .map_err(|failure| {
                debug_assert!(
                    failure.notifications.is_empty(),
                    "non-collecting find_free_at must not unmap existing VMAs"
                );
                failure.err
            })
    }

    pub(super) fn find_free_at_collect(
        &mut self,
        min_vaddr: VirtAddr,
        vaddr: VirtAddr,
        size: usize,
        flags: MapFlags,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(VirtRegion, VmaCloseNotifications), VmaOpFailure> {
        self.find_free_at_internal(min_vaddr, vaddr, size, flags, true, creator)
    }

    pub(super) fn find_free_at_internal(
        &mut self,
        min_vaddr: VirtAddr,
        vaddr: VirtAddr,
        size: usize,
        flags: MapFlags,
        unmap_fixed: bool,

        creator: &Arc<ObjectAccount>,
    ) -> Result<(VirtRegion, VmaCloseNotifications), VmaOpFailure> {
        // If no address was specified, search for a free virtual memory range in the current process's address space.
        if vaddr == VirtAddr::new(0)
            && !flags.intersects(MapFlags::MAP_FIXED | MapFlags::MAP_FIXED_NOREPLACE)
        {
            let region = self
                .mappings
                .find_free(min_vaddr, size)
                .ok_or(SystemError::ENOMEM)?;
            return Ok((region, VmaCloseNotifications::default()));
        }

        let end = vaddr.data().checked_add(size).ok_or(SystemError::EINVAL)?;
        if size == 0
            || end > MMArch::USER_END_VADDR.data()
            || !vaddr.check_aligned(MMArch::PAGE_SIZE)
        {
            return Err(SystemError::EINVAL.into());
        }

        if vaddr < min_vaddr {
            if flags.intersects(MapFlags::MAP_FIXED | MapFlags::MAP_FIXED_NOREPLACE) {
                check_mmap_min_addr(vaddr, min_vaddr)?;
            } else {
                let region = self
                    .mappings
                    .find_free(min_vaddr, size)
                    .ok_or(SystemError::ENOMEM)?;
                return Ok((region, VmaCloseNotifications::default()));
            }
        }

        // If an address was specified, check whether the specified address is available.
        let requested = VirtRegion::new(vaddr, size);

        if self
            .mappings
            .first_reservation_conflict(requested)
            .is_some()
        {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK.into());
        }

        let has_conflict = self.mappings.has_conflict(requested);
        if has_conflict {
            if flags.contains(MapFlags::MAP_FIXED_NOREPLACE) {
                // If MAP_FIXED_NOREPLACE was specified and the target address cannot be mapped successfully, abort the mapping without adjusting the address
                return Err(SystemError::EEXIST.into());
            }

            if flags.contains(MapFlags::MAP_FIXED) {
                if !unmap_fixed {
                    return Ok((requested, VmaCloseNotifications::default()));
                }
                // Linux mmap_region() unmaps the whole requested range for MAP_FIXED,
                // because the new mapping may overlap more than the first conflicting VMA.
                let notifications = self.munmap_collect(
                    VirtPageFrame::new(requested.start()),
                    PageFrameCount::from_bytes(requested.size()).unwrap(),
                    creator,
                )?;
                return Ok((requested, notifications));
            }

            // If MAP_FIXED was not specified, adjust the address
            let requested = self
                .mappings
                .find_free(min_vaddr, size)
                .ok_or(SystemError::ENOMEM)?;
            return Ok((requested, VmaCloseNotifications::default()));
        }

        return Ok((requested, VmaCloseNotifications::default()));
    }
}

impl Drop for InnerAddressSpace {
    fn drop(&mut self) {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        assert!(
            !self.user_mapper.utable.is_current(),
            "retiring an active PVM address space"
        );
        unsafe {
            self.unmap_all();
        }
        crate::mm::oom::notify_mm_drop(self.mm_id);
    }
}
