use core::ops::Range;

use system_error::SystemError;

use crate::{
    libs::{
        rbtree::{PreparedNode, RBTree},
        spinlock::SpinLock,
    },
    KERNEL_ALLOCATOR,
};

use super::{page::EntryFlags, MMArch, MemoryManagementArch, PhysAddr, VirtAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MappingKind {
    Mmio { pat_index: usize },
    Linear,
}

impl MappingKind {
    pub(super) fn mmio(flags: EntryFlags<MMArch>) -> Self {
        let data = flags.data();
        let pat = usize::from(data & MMArch::ENTRY_FLAG_HUGE_PAGE != 0);
        let pcd = usize::from(data & MMArch::ENTRY_FLAG_CACHE_DISABLE != 0);
        let pwt = usize::from(data & MMArch::ENTRY_FLAG_WRITE_THROUGH != 0);
        Self::Mmio {
            pat_index: (pat << 2) | (pcd << 1) | pwt,
        }
    }

    fn permits_alias(self, other: Self) -> bool {
        matches!((self, other), (Self::Mmio { pat_index: left }, Self::Mmio { pat_index: right }) if left == right)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Mapping {
    pub(super) paddr: PhysAddr,
    pub(super) length: usize,
    pub(super) va_length: usize,
    kind: MappingKind,
}

impl Mapping {
    pub(super) fn new(
        paddr: PhysAddr,
        length: usize,
        va_length: usize,
        kind: MappingKind,
    ) -> Result<Self, SystemError> {
        if length == 0
            || length > va_length
            || !length.is_multiple_of(MMArch::PAGE_SIZE)
            || !paddr.check_aligned(MMArch::PAGE_SIZE)
        {
            return Err(SystemError::EINVAL);
        }
        let end = paddr
            .data()
            .checked_add(length)
            .ok_or(SystemError::EOVERFLOW)?;
        if end > MMArch::ENTRY_ADDRESS_SIZE {
            return Err(SystemError::ERANGE);
        }
        Ok(Self {
            paddr,
            length,
            va_length,
            kind,
        })
    }

    pub(super) fn extent(self) -> Range<usize> {
        self.paddr.data()..self.paddr.data() + self.length
    }

    fn conflicts(self, other: Self) -> bool {
        let left = self.extent();
        let right = other.extent();
        left.start < right.end && right.start < left.end && !self.kind.permits_alias(other.kind)
    }
}

static MAPPINGS: SpinLock<RBTree<VirtAddr, Mapping>> = SpinLock::new(RBTree::new());

pub(super) fn reserve(vaddr: VirtAddr, mapping: Mapping) -> Result<(), SystemError> {
    let node = unsafe {
        PreparedNode::try_new_with(vaddr, mapping, |layout| {
            KERNEL_ALLOCATOR.alloc_metadata(layout)
        })
    }
    .map_err(|_| SystemError::ENOMEM)?;
    let mut records = MAPPINGS.lock_irqsave();
    if records.get(&vaddr).is_some()
        || records
            .iter()
            .any(|(_, existing)| mapping.conflicts(*existing))
    {
        return Err(SystemError::EBUSY);
    }
    records.insert_prepared(node);
    Ok(())
}

pub(super) fn get(vaddr: VirtAddr) -> Option<Mapping> {
    MAPPINGS.lock_irqsave().get(&vaddr).copied()
}

pub(super) fn release(vaddr: VirtAddr) {
    let node = MAPPINGS
        .lock_irqsave()
        .extract(&vaddr)
        .expect("device physical reservation disappeared");
    drop(node);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_cache_or_linear_aliases_are_rejected_in_both_directions() {
        let mmio = |pat_index| MappingKind::Mmio { pat_index };
        let mapping =
            |paddr, length, kind| Mapping::new(PhysAddr::new(paddr), length, length, kind).unwrap();
        let original = mapping(0x2000, 0x2000, mmio(3));
        assert!(!original.conflicts(mapping(0x3000, 0x2000, mmio(3))));
        assert!(!original.conflicts(mapping(0x4000, 0x1000, MappingKind::Linear)));
        for kind in [MappingKind::Linear, mmio(0)] {
            let overlapping = mapping(0x3000, 0x2000, kind);
            assert!(original.conflicts(overlapping));
            assert!(overlapping.conflicts(original));
        }
    }
}
