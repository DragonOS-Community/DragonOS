//! Page-level VMA source identities. Splits replace an existing logical
//! mapping's payload, while ordinary mapping births add a distinct lineage.
//! Page state/statistics and all accounting remain in `mm::page`.
use super::{ucontext::LockedVMA, MemoryManagementArch, VirtAddr};
use crate::arch::MMArch;
use alloc::sync::Arc;
use core::mem;
use hashbrown::{hash_map::Entry, HashMap};

/// One managed PFN has one virtual address in each source VMA.
#[derive(Debug, Clone)]
pub(crate) struct PageMapping {
    pub(crate) vma: Arc<LockedVMA>,
    // Page addresses are aligned. Keep the lock contribution local to the
    // mapping so splitting or moving an entry cannot separate the two.
    address_and_lock: usize,
}

impl PageMapping {
    const MLOCKED: usize = 1;

    pub(crate) fn page_address(&self) -> VirtAddr {
        VirtAddr::new(self.address_and_lock & !Self::MLOCKED)
    }

    fn mlocked(&self) -> bool {
        self.address_and_lock & Self::MLOCKED != 0
    }
}

impl core::ops::Deref for PageMapping {
    type Target = LockedVMA;

    fn deref(&self) -> &Self::Target {
        &self.vma
    }
}

impl AsRef<LockedVMA> for PageMapping {
    fn as_ref(&self) -> &LockedVMA {
        &self.vma
    }
}

#[derive(Debug)]
pub(super) struct PageVmaSet {
    entries: Entries,
    mlocked: usize,
}

#[derive(Debug)]
enum Entries {
    Empty,
    One(PageMapping),
    Two(PageMapping, PageMapping),
    Many(HashMap<u64, PageMapping>),
}

impl PageVmaSet {
    pub(super) fn new() -> Self {
        Self {
            entries: Entries::Empty,
            mlocked: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        match &self.entries {
            Entries::Empty => 0,
            Entries::One(_) => 1,
            Entries::Two(_, _) => 2,
            Entries::Many(vmas) => vmas.len(),
        }
    }

    /// Borrow the inline or hashed payload without allocating under the Page lock.
    pub(super) fn iter(&self) -> impl Iterator<Item = &PageMapping> {
        let inline = match &self.entries {
            Entries::One(first) => [Some(first), None],
            Entries::Two(first, second) => [Some(first), Some(second)],
            _ => [None, None],
        };
        let hashed = match &self.entries {
            Entries::Many(vmas) => Some(vmas.values()),
            _ => None,
        };
        inline
            .into_iter()
            .flatten()
            .chain(hashed.into_iter().flatten())
    }

    pub(super) fn contains(&self, vma: &LockedVMA) -> bool {
        match &self.entries {
            Entries::Empty => false,
            Entries::One(existing) => existing.as_ref() == vma,
            Entries::Two(first, second) => first.as_ref() == vma || second.as_ref() == vma,
            Entries::Many(vmas) => vmas
                .get(&vma.lineage_id())
                .is_some_and(|existing| existing.id() == vma.id()),
        }
    }

    pub(super) fn insert(&mut self, vma: Arc<LockedVMA>, address: VirtAddr, mlocked: bool) -> bool {
        assert!(address.data().is_multiple_of(MMArch::PAGE_SIZE));
        let entry = PageMapping {
            vma,
            address_and_lock: address.data() | usize::from(mlocked),
        };
        let inserted = self.entries.insert(entry);
        if inserted && mlocked {
            self.mlocked += 1;
        }
        inserted
    }

    pub(super) fn has_mlocked(&self) -> bool {
        self.mlocked != 0
    }

    pub(super) fn set_mlocked(&mut self, vma: &LockedVMA, locked: bool) -> bool {
        let Some(entry) = self.entries.get_mut(vma) else {
            return false;
        };
        if entry.mlocked() == locked {
            return false;
        }
        if locked {
            entry.address_and_lock |= PageMapping::MLOCKED;
            self.mlocked += 1;
        } else {
            entry.address_and_lock &= !PageMapping::MLOCKED;
            self.mlocked -= 1;
        }
        true
    }

    /// Splitting preserves the physical mapping: replace its identity in the
    /// existing slot, without growing a hash table or transient map count.
    pub(super) fn replace_for_split(&mut self, old: &LockedVMA, new: Arc<LockedVMA>) -> bool {
        assert_eq!(old.lineage_id(), new.lineage_id());
        if let Some(slot) = self.entries.get_mut(old) {
            // The split caller pins old for the entire transaction, so this
            // cannot destroy a VMA body beneath the page lock.
            slot.vma = new;
            true
        } else {
            false
        }
    }

    /// The caller pins this VMA and retires an empty heap backing outside
    /// resource locks. No other live source may be taken out of this set.
    pub(super) fn remove_deferred(
        &mut self,
        vma: &LockedVMA,
    ) -> (bool, Option<HashMap<u64, PageMapping>>) {
        let (locked, retired) = self.entries.remove(vma);
        if locked == Some(true) {
            self.mlocked -= 1;
        }
        (locked.is_some(), retired)
    }
}

impl Entries {
    fn get_mut(&mut self, vma: &LockedVMA) -> Option<&mut PageMapping> {
        match self {
            Self::Empty => None,
            Self::One(existing) if existing.id() == vma.id() => Some(existing),
            Self::Two(first, _) if first.id() == vma.id() => Some(first),
            Self::Two(_, second) if second.id() == vma.id() => Some(second),
            Self::Many(vmas) => vmas
                .get_mut(&vma.lineage_id())
                .filter(|existing| existing.id() == vma.id()),
            _ => None,
        }
    }

    fn insert(&mut self, vma: PageMapping) -> bool {
        let address = vma.page_address();
        match self {
            Self::Empty => {
                *self = Self::One(vma);
                true
            }
            Self::One(existing) => {
                if existing.as_ref() == vma.as_ref() {
                    assert_eq!(
                        existing.page_address(),
                        address,
                        "one PFN has one VA per VMA"
                    );
                    false
                } else {
                    assert_ne!(existing.lineage_id(), vma.lineage_id());
                    let Self::One(existing) = mem::replace(self, Self::Empty) else {
                        unreachable!();
                    };
                    *self = Self::Two(existing, vma);
                    true
                }
            }
            Self::Two(first, second) => {
                if let Some(existing) = [&*first, &*second]
                    .into_iter()
                    .find(|entry| entry.id() == vma.id())
                {
                    assert_eq!(
                        existing.page_address(),
                        address,
                        "one PFN has one VA per VMA"
                    );
                    return false;
                }
                assert_ne!(first.lineage_id(), vma.lineage_id());
                assert_ne!(second.lineage_id(), vma.lineage_id());

                // Allocate before taking the inline state so allocation failure cannot discard
                // either existing reverse mapping.
                let mut vmas = HashMap::with_capacity(3);
                let Self::Two(first, second) = mem::replace(self, Self::Empty) else {
                    unreachable!();
                };
                vmas.insert(first.lineage_id(), first);
                vmas.insert(second.lineage_id(), second);
                vmas.insert(vma.lineage_id(), vma);
                *self = Self::Many(vmas);
                true
            }
            Self::Many(vmas) => match vmas.entry(vma.lineage_id()) {
                Entry::Occupied(entry) => {
                    let existing = entry.get();
                    assert_eq!(
                        existing.id(),
                        vma.id(),
                        "one PFN cannot belong to two fragments of the same VMA lineage"
                    );
                    assert_eq!(
                        existing.page_address(),
                        address,
                        "one PFN has one VA per VMA"
                    );
                    false
                }
                Entry::Vacant(entry) => {
                    entry.insert(vma);
                    true
                }
            },
        }
    }

    fn remove(&mut self, vma: &LockedVMA) -> (Option<bool>, Option<HashMap<u64, PageMapping>>) {
        let locked = match self {
            Self::One(entry) if entry.id() == vma.id() => {
                let locked = entry.mlocked();
                *self = Self::Empty;
                locked
            }
            Self::Two(first, second) => {
                let remove_first = first.id() == vma.id();
                if !remove_first && second.id() != vma.id() {
                    return (None, None);
                }
                let Self::Two(first, second) = mem::replace(self, Self::Empty) else {
                    unreachable!();
                };
                let (removed, remaining) = if remove_first {
                    (first, second)
                } else {
                    (second, first)
                };
                *self = Self::One(remaining);
                removed.mlocked()
            }
            Self::Many(vmas) => {
                let Entry::Occupied(entry) = vmas.entry(vma.lineage_id()) else {
                    return (None, None);
                };
                if entry.get().id() != vma.id() {
                    return (None, None);
                }
                let locked = entry.remove().mlocked();
                if vmas.is_empty() {
                    let Self::Many(retired) = mem::replace(self, Self::Empty) else {
                        unreachable!();
                    };
                    return (Some(locked), Some(retired));
                }
                locked
            }
            _ => return (None, None),
        };
        (Some(locked), None)
    }
}
