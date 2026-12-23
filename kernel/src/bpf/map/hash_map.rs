use super::Result;
use crate::bpf::map::util::BpfMapUpdateElemFlags as Flags;
use crate::bpf::map::{BpfCallBackFn, BpfMapCommonOps, BpfMapMeta};
use crate::mm::percpu::{PerCpu, PerCpuVar};
use crate::smp::cpu::ProcessorId;
use alloc::vec::Vec;
use core::fmt::Debug;
use hashbrown::hash_map::DefaultHashBuilder;
use indexmap::IndexMap;
use system_error::SystemError;

/// Dense indices let GET_NEXT_KEY advance without rescanning the map.
/// Iteration order is unspecified, so removal can swap in the last entry.
#[derive(Debug)]
pub struct BpfHashMap {
    max_entries: usize,
    data: IndexMap<Vec<u8>, Vec<u8>, DefaultHashBuilder>,
}

impl BpfHashMap {
    pub fn new(attr: &BpfMapMeta) -> Result<Self> {
        if attr.key_size == 0 || attr.value_size == 0 || attr.max_entries == 0 {
            return Err(SystemError::EINVAL);
        }
        Ok(Self {
            max_entries: attr.max_entries as usize,
            data: IndexMap::default(),
        })
    }

    fn try_insert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if let Some(old) = self.data.get_mut(key) {
            *old = copy_bytes(value)?;
            return Ok(());
        }
        let key = copy_bytes(key)?;
        let value = copy_bytes(value)?;
        self.data.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
        self.data.insert(key, value);
        Ok(())
    }
}

fn copy_bytes(src: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(src.len())
        .map_err(|_| SystemError::ENOMEM)?;
    bytes.extend_from_slice(src);
    Ok(bytes)
}

impl BpfMapCommonOps for BpfHashMap {
    fn lookup_elem(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        Ok(self.data.get(key).map(Vec::as_slice))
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
        self.data.swap_remove(key).ok_or(SystemError::ENOENT)?;
        Ok(())
    }

    fn for_each_elem(&mut self, cb: BpfCallBackFn, ctx: *const u8, flags: u64) -> Result<u32> {
        if flags != 0 {
            return Err(SystemError::EINVAL);
        }
        let mut total_used = 0;
        for (key, value) in self.data.iter() {
            let res = cb(key, value, ctx);
            // return value: 0 - continue, 1 - stop and return
            if res != 0 {
                break;
            }
            total_used += 1;
        }
        Ok(total_used)
    }

    fn lookup_and_delete_elem(&mut self, key: &[u8], value: &mut [u8]) -> Result<()> {
        let removed = self.data.swap_remove(key).ok_or(SystemError::ENOENT)?;
        value.copy_from_slice(&removed);
        Ok(())
    }

    fn get_next_key(&self, key: Option<&[u8]>, next_key: &mut [u8]) -> Result<()> {
        // Linux restarts at the first key if the requested key disappeared.
        let index = key
            .and_then(|k| self.data.get_index_of(k))
            .map_or(0, |i| i + 1);
        let (next, _) = self.data.get_index(index).ok_or(SystemError::ENOENT)?;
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
        self.per_cpu_maps.get_mut().data.swap_remove(key);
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
