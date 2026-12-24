use super::Result;
use crate::bpf::map::util::BpfMapUpdateElemFlags as Flags;
use crate::bpf::map::{BpfCallBackFn, BpfMapCommonOps, BpfMapMeta};
use crate::mm::percpu::{PerCpu, PerCpuVar};
use crate::rcu::{call_rcu_raw, RcuHead};
use crate::smp::cpu::ProcessorId;
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::fmt::Debug;
use core::ops::Bound::{Included, Unbounded};
use core::ptr::NonNull;
use system_error::SystemError;

// Allocate callback storage before unlinking a value. Once the mutation
// commits, queueing cannot fail and the callback needs no reference to the map.
#[repr(C)]
struct RetiredValue {
    head: RcuHead,
    bytes: Box<[u8]>,
}

impl RetiredValue {
    fn prepare(value: &HashValue) -> Result<Option<Box<Self>>> {
        if !value.borrowed {
            return Ok(None);
        }
        Box::try_new(Self {
            head: RcuHead::new(),
            bytes: Box::default(),
        })
        .map(Some)
        .map_err(|_| SystemError::ENOMEM)
    }

    fn release(prepared: Option<Box<Self>>, bytes: Box<[u8]>) {
        if let Some(mut entry) = prepared {
            entry.bytes = bytes;
            let head = NonNull::from(Box::leak(entry)).cast::<RcuHead>();
            // SAFETY: head is the first field of the repr(C) allocation.
            // Only reclaim owns this allocation after admission.
            unsafe { call_rcu_raw(head, Self::reclaim) };
        }
    }

    unsafe fn reclaim(head: NonNull<RcuHead>) {
        // SAFETY: release transferred exactly one Box to this callback.
        drop(unsafe { Box::from_raw(head.as_ptr().cast::<Self>()) });
    }
}

// Remember a helper borrow until this version of the value is unlinked.
// Syscall lookups copy under the lock and need no grace period.
#[derive(Debug)]
struct HashValue {
    bytes: Box<[u8]>,
    borrowed: bool,
}

impl HashValue {
    fn copy(src: &[u8]) -> Result<Self> {
        let mut bytes =
            Box::<[u8]>::try_new_uninit_slice(src.len()).map_err(|_| SystemError::ENOMEM)?;
        bytes.write_copy_of_slice(src);
        Ok(Self {
            // SAFETY: the entire allocation was initialized above.
            bytes: unsafe { bytes.assume_init() },
            borrowed: false,
        })
    }
}

#[derive(Debug)]
pub struct BpfHashMap {
    max_entries: usize,
    data: BTreeMap<Vec<u8>, HashValue>,
}

impl BpfHashMap {
    pub fn new(attr: &BpfMapMeta) -> Result<Self> {
        if attr.key_size == 0 || attr.value_size == 0 || attr.max_entries == 0 {
            return Err(SystemError::EINVAL);
        }
        Ok(Self {
            max_entries: attr.max_entries as usize,
            data: BTreeMap::new(),
        })
    }

    fn try_insert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if let Some(old) = self.data.get_mut(key) {
            let replacement = HashValue::copy(value)?;
            let prepared = RetiredValue::prepare(old)?;
            RetiredValue::release(prepared, core::mem::replace(old, replacement).bytes);
            return Ok(());
        }
        let key = copy_key(key)?;
        let value = HashValue::copy(value)?;
        self.data.insert(key, value);
        Ok(())
    }

    fn remove(&mut self, key: &[u8], out: Option<&mut [u8]>) -> Result<()> {
        let value = self.data.get(key).ok_or(SystemError::ENOENT)?;
        let prepared = RetiredValue::prepare(value)?;
        let old = self.data.remove(key).unwrap();
        if let Some(dst) = out {
            dst.copy_from_slice(&old.bytes);
        }
        RetiredValue::release(prepared, old.bytes);
        Ok(())
    }
}

fn copy_key(src: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(src.len())
        .map_err(|_| SystemError::ENOMEM)?;
    bytes.extend_from_slice(src);
    Ok(bytes)
}

impl BpfMapCommonOps for BpfHashMap {
    fn lookup_elem(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        Ok(self.data.get(key).map(|v| v.bytes.as_ref()))
    }

    fn lookup_for_helper(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        Ok(self.data.get_mut(key).map(|v| {
            v.borrowed = true;
            v.bytes.as_ref()
        }))
    }

    fn update_elem(&mut self, key: &[u8], value: &[u8], flags: u64) -> Result<()> {
        // HASH has no BTF spin lock. Only ANY, NOEXIST and EXIST are valid.
        if flags > Flags::BPF_EXIST.bits() {
            return Err(SystemError::EINVAL);
        }
        let full = self.data.len() == self.max_entries;
        if full || flags != Flags::BPF_ANY.bits() {
            let exists = self.data.contains_key(key);
            if exists && flags == Flags::BPF_NOEXIST.bits() {
                return Err(SystemError::EEXIST);
            }
            if !exists && flags == Flags::BPF_EXIST.bits() {
                return Err(SystemError::ENOENT);
            }
            if !exists && full {
                return Err(SystemError::E2BIG);
            }
        }
        self.try_insert(key, value)
    }

    fn delete_elem(&mut self, key: &[u8]) -> Result<()> {
        self.remove(key, None)
    }

    fn for_each_elem(&mut self, cb: BpfCallBackFn, ctx: *const u8, flags: u64) -> Result<u32> {
        if flags != 0 {
            return Err(SystemError::EINVAL);
        }
        let mut total_used = 0;
        for (key, value) in self.data.iter() {
            let res = cb(key, &value.bytes, ctx);
            // return value: 0 - continue, 1 - stop and return
            if res != 0 {
                break;
            }
            total_used += 1;
        }
        Ok(total_used)
    }

    fn lookup_and_delete_elem(&mut self, key: &[u8], value: &mut [u8]) -> Result<()> {
        self.remove(key, Some(value))
    }

    fn get_next_key(&self, key: Option<&[u8]>, next_key: &mut [u8]) -> Result<()> {
        // Seek directly to the cursor. Deleting a previous key must not
        // change the order of the remaining keys during a walk.
        let entry = match key {
            Some(key) => {
                let mut range = self.data.range::<[u8], _>((Included(key), Unbounded));
                match range.next() {
                    Some((found, _)) if found.as_slice() == key => range.next(),
                    // Linux restarts at the first key for an unknown cursor.
                    _ => self.data.first_key_value(),
                }
            }
            None => self.data.first_key_value(),
        };
        let (next, _) = entry.ok_or(SystemError::ENOENT)?;
        next_key.copy_from_slice(next);
        Ok(())
    }
}

/// This is the per-CPU variant of the [BpfHashMap] map type.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/map-type/BPF_MAP_TYPE_PERCPU_HASH/
pub struct PerCpuHashMap {
    per_cpu_maps: PerCpuVar<BpfHashMap>,
}

impl Debug for PerCpuHashMap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PerCpuHashMap")
            .field("maps", &self.per_cpu_maps)
            .finish()
    }
}
impl PerCpuHashMap {
    pub fn new(attr: &BpfMapMeta) -> Result<Self> {
        let num_cpus = PerCpu::MAX_CPU_NUM;
        let mut data = Vec::new();
        data.try_reserve_exact(num_cpus as usize)
            .map_err(|_| SystemError::ENOMEM)?;
        for _ in 0..num_cpus {
            let array_map = BpfHashMap::new(attr)?;
            data.push(array_map);
        }
        let per_cpu_maps = PerCpuVar::new(data).ok_or(SystemError::EINVAL)?;
        Ok(PerCpuHashMap { per_cpu_maps })
    }
}
impl BpfMapCommonOps for PerCpuHashMap {
    fn lookup_elem(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        self.per_cpu_maps.get_mut().lookup_elem(key)
    }
    fn update_elem(&mut self, key: &[u8], value: &[u8], _flags: u64) -> Result<()> {
        // Existence and capacity belong to the shared key set. The current
        // CPU's private table cannot determine either for PERCPU_HASH.
        self.per_cpu_maps.get_mut().try_insert(key, value)
    }
    fn delete_elem(&mut self, key: &[u8]) -> Result<()> {
        // A miss in the current CPU's table does not imply a global miss.
        self.per_cpu_maps.get_mut().data.remove(key);
        Ok(())
    }
    fn for_each_elem(&mut self, cb: BpfCallBackFn, ctx: *const u8, flags: u64) -> Result<u32> {
        self.per_cpu_maps.get_mut().for_each_elem(cb, ctx, flags)
    }
    fn lookup_and_delete_elem(&mut self, key: &[u8], value: &mut [u8]) -> Result<()> {
        self.per_cpu_maps
            .get_mut()
            .lookup_and_delete_elem(key, value)
    }
    fn lookup_percpu_elem(&mut self, key: &[u8], cpu: u32) -> Result<Option<&[u8]>> {
        unsafe {
            self.per_cpu_maps
                .force_get_mut(ProcessorId::new(cpu))
                .lookup_elem(key)
        }
    }
    fn get_next_key(&self, key: Option<&[u8]>, next_key: &mut [u8]) -> Result<()> {
        self.per_cpu_maps.get_mut().get_next_key(key, next_key)
    }
}
