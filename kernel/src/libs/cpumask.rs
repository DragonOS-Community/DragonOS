use core::{
    ops::BitAnd,
    sync::atomic::{AtomicU64, Ordering},
};

use alloc::{format, string::String};

use bitmap::{static_bitmap, traits::BitMapOps, StaticBitmap};

use crate::{mm::percpu::PerCpu, smp::cpu::ProcessorId};

#[derive(Clone)]
pub struct CpuMask {
    bmp: static_bitmap!(PerCpu::MAX_CPU_NUM as usize),
}

#[allow(dead_code)]
impl CpuMask {
    pub const BYTE_LEN: usize = bitmap::static_bitmap_size::<{ PerCpu::MAX_CPU_NUM as usize }>()
        * core::mem::size_of::<usize>();

    pub const fn new() -> Self {
        Self {
            bmp: StaticBitmap::new(),
        }
    }

    /// # from_cpu - 从指定的CPU创建CPU掩码
    ///
    /// 该函数用于根据给定的CPU标识创建一个CPU掩码，只有指定的CPU被设置为激活状态。
    ///
    /// ## 参数
    /// - `cpu`: `ProcessorId`，指定要设置为激活状态的CPU。
    ///
    /// ## 返回值
    /// - `Self`: 返回一个新的`CpuMask`实例，其中只有指定的CPU被设置为激活状态。
    pub fn from_cpu(cpu: ProcessorId) -> Self {
        let mut mask = Self::new();
        mask.set(cpu, true);
        mask
    }

    /// 获取CpuMask中的第一个cpu
    pub fn first(&self) -> Option<ProcessorId> {
        self.bmp
            .first_index()
            .map(|index| ProcessorId::new(index as u32))
    }

    /// 获取CpuMask中第一个未被置位的cpu
    pub fn first_zero(&self) -> Option<ProcessorId> {
        self.bmp
            .first_false_index()
            .map(|index| ProcessorId::new(index as u32))
    }

    /// 获取CpuMask中的最后一个被置位的cpu
    pub fn last(&self) -> Option<ProcessorId> {
        self.bmp
            .last_index()
            .map(|index| ProcessorId::new(index as u32))
    }

    /// 获取指定cpu之后第一个为1的位的cpu
    pub fn next_index(&self, cpu: ProcessorId) -> Option<ProcessorId> {
        self.bmp
            .next_index(cpu.data() as usize)
            .map(|index| ProcessorId::new(index as u32))
    }

    /// 获取指定cpu之后第一个为未被置位的cpu
    pub fn next_zero_index(&self, cpu: ProcessorId) -> Option<ProcessorId> {
        self.bmp
            .next_false_index(cpu.data() as usize)
            .map(|index| ProcessorId::new(index as u32))
    }

    pub fn set(&mut self, cpu: ProcessorId, value: bool) -> Option<bool> {
        self.bmp.set(cpu.data() as usize, value)
    }

    pub fn get(&self, cpu: ProcessorId) -> Option<bool> {
        self.bmp.get(cpu.data() as usize)
    }

    /// Count the set CPUs. All bits past the last possible CPU are zero.
    pub(crate) fn weight(&self) -> u32 {
        self.bmp.data.iter().map(|word| word.count_ones()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.bmp.is_empty()
    }

    /// 迭代所有被置位的cpu
    pub fn iter_cpu(&self) -> CpuMaskIter<'_> {
        CpuMaskIter {
            mask: self,
            index: None,
            set: true,
            begin: true,
        }
    }

    /// 迭代所有未被置位的cpu
    pub fn iter_zero_cpu(&self) -> CpuMaskIter<'_> {
        CpuMaskIter {
            mask: self,
            index: None,
            set: false,
            begin: true,
        }
    }

    /// Native words for sched_getaffinity, including zeroed tail bits.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: The bitmap stores fully initialized usize words. The
        // returned slice borrows the mask, preventing concurrent mutation.
        unsafe { self.bmp.as_bytes() }
    }

    /// 将掩码格式化为 Linux cpulist（如 `0,2-3`），以换行结尾。
    pub fn to_cpulist(&self) -> String {
        let mut out = String::new();
        let mut start: Option<u32> = None;
        let mut prev = 0u32;

        for cpu in self.iter_cpu() {
            let id = cpu.data();
            match start {
                None => {
                    start = Some(id);
                }
                Some(range_start) => {
                    if id != prev.saturating_add(1) {
                        push_cpu_range(&mut out, range_start, prev);
                        start = Some(id);
                    }
                }
            }
            prev = id;
        }

        if let Some(range_start) = start {
            push_cpu_range(&mut out, range_start, prev);
        }
        out.push('\n');
        out
    }

    pub fn bitand_assign(&mut self, rhs: &CpuMask) {
        for (word, other) in self.bmp.data.iter_mut().zip(&rhs.bmp.data) {
            *word &= *other;
        }
    }
}

impl BitAnd for &CpuMask {
    type Output = CpuMask;

    fn bitand(self, rhs: &CpuMask) -> Self::Output {
        let mut result = self.clone();
        result.bitand_assign(rhs);
        result
    }
}

impl Default for CpuMask {
    fn default() -> Self {
        Self::new()
    }
}

fn push_cpu_range(out: &mut String, start: u32, end: u32) {
    if !out.is_empty() {
        out.push(',');
    }
    if start == end {
        out.push_str(&format!("{start}"));
    } else {
        out.push_str(&format!("{start}-{end}"));
    }
}

pub struct CpuMaskIter<'a> {
    mask: &'a CpuMask,
    index: Option<ProcessorId>,
    set: bool,
    begin: bool,
}

impl Iterator for CpuMaskIter<'_> {
    type Item = ProcessorId;

    fn next(&mut self) -> Option<ProcessorId> {
        self.index = match (self.begin, self.set) {
            (true, true) => self.mask.first(),
            (true, false) => self.mask.first_zero(),
            (false, true) => self.mask.next_index(self.index?),
            (false, false) => self.mask.next_zero_index(self.index?),
        };
        self.begin = false;
        self.index
    }
}

impl core::fmt::Debug for CpuMask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CpuMask")
            .field("bmp", &format!("size: {}", self.bmp.size()))
            .finish()
    }
}

const BITS_PER_WORD: usize = u64::BITS as usize;
const ATOMIC_CPUMASK_WORDS: usize = (PerCpu::MAX_CPU_NUM as usize).div_ceil(BITS_PER_WORD);

#[derive(Debug)]
pub struct AtomicCpuMask {
    words: [AtomicU64; ATOMIC_CPUMASK_WORDS],
}

impl AtomicCpuMask {
    pub const fn new() -> Self {
        Self {
            words: [const { AtomicU64::new(0) }; ATOMIC_CPUMASK_WORDS],
        }
    }

    #[inline]
    fn bit(cpu: ProcessorId) -> (usize, u64) {
        let cpu = cpu.data() as usize;
        let word = cpu / BITS_PER_WORD;
        let bit = 1u64 << (cpu % BITS_PER_WORD);
        (word, bit)
    }

    #[inline]
    pub fn set(&self, cpu: ProcessorId) {
        let (word, bit) = Self::bit(cpu);
        self.words[word].fetch_or(bit, Ordering::Relaxed);
    }

    #[inline]
    pub fn clear(&self, cpu: ProcessorId) {
        let (word, bit) = Self::bit(cpu);
        self.words[word].fetch_and(!bit, Ordering::Relaxed);
    }

    #[inline]
    pub fn get(&self, cpu: ProcessorId) -> bool {
        let (word, bit) = Self::bit(cpu);
        (self.words[word].load(Ordering::Relaxed) & bit) != 0
    }

    /// Each native word is atomic. Callers serialize writers for a coherent mask.
    pub(crate) fn store(&self, mask: &CpuMask) {
        for (dst, src) in self.words.iter().zip(&mask.bmp.data) {
            dst.store(*src as u64, Ordering::Relaxed);
        }
    }

    pub(crate) fn snapshot(&self) -> CpuMask {
        let mut mask = CpuMask::new();
        for (dst, src) in mask.bmp.data.iter_mut().zip(&self.words) {
            *dst = src.load(Ordering::Relaxed) as usize;
        }
        mask
    }

    pub(crate) fn intersects(&self, mask: &CpuMask) -> bool {
        self.words
            .iter()
            .zip(&mask.bmp.data)
            .any(|(word, bits)| word.load(Ordering::Relaxed) & *bits as u64 != 0)
    }

    /// Iterate set CPUs without allocating a dynamic bitmap.
    ///
    /// Concurrent writers may be observed between individual bits. Callers
    /// needing a stable target set must finish populating their private mask
    /// before iterating it, as the TLB shootdown initiator does.
    pub fn iter_cpu(&self) -> impl Iterator<Item = ProcessorId> + '_ {
        (0..PerCpu::MAX_CPU_NUM).filter_map(|index| {
            let cpu = ProcessorId::new(index);
            self.get(cpu).then_some(cpu)
        })
    }

    #[allow(dead_code)]
    pub fn first_and(&self, rhs: &CpuMask) -> Option<ProcessorId> {
        rhs.iter_cpu().find(|&cpu| self.get(cpu))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_mask_preserves_word_layout_and_iteration_bounds() {
        let mut mask = CpuMask::new();
        assert_eq!(mask.as_bytes().len(), CpuMask::BYTE_LEN);
        let last = ProcessorId::new(PerCpu::MAX_CPU_NUM - 1);
        let end = ProcessorId::new(PerCpu::MAX_CPU_NUM);
        assert_eq!(mask.get(end), None);
        assert_eq!(mask.set(end, true), None);
        assert_eq!(mask.iter_zero_cpu().count(), PerCpu::MAX_CPU_NUM as usize);
        let single = CpuMask::from_cpu(last);
        for id in 0..PerCpu::MAX_CPU_NUM {
            mask.set(ProcessorId::new(id), true);
        }
        let mut zeros = mask.iter_zero_cpu();
        assert_eq!(zeros.next(), None);
        assert_eq!(zeros.next(), None);
        let intersection = &mask & &single;
        let published = AtomicCpuMask::new();
        published.store(&mask);
        assert_eq!(published.snapshot().weight(), PerCpu::MAX_CPU_NUM);
        published.store(&single);
        assert_eq!(published.snapshot().as_bytes(), single.as_bytes());
        assert!(published.intersects(&single));
        assert!(!published.intersects(&CpuMask::new()));
        assert_eq!(mask.iter_cpu().count(), PerCpu::MAX_CPU_NUM as usize);
        let mut cpus = intersection.iter_cpu();
        assert_eq!(cpus.next(), Some(last));
        assert_eq!(cpus.next(), None);
        assert_eq!(cpus.next(), None);
        let mut words = intersection
            .as_bytes()
            .chunks_exact(core::mem::size_of::<usize>());
        let tail = words.next_back().unwrap();
        assert_eq!(
            usize::from_ne_bytes(tail.try_into().unwrap()),
            1usize << (last.data() % usize::BITS)
        );
        assert!(words.all(|word| word.iter().all(|byte| *byte == 0)));
    }

    #[test]
    fn fixed_iterator_empty_sparse_and_last_cpu() {
        let mask = AtomicCpuMask::new();
        assert!(mask.iter_cpu().next().is_none());
        mask.set(ProcessorId::new(0));
        let last = ProcessorId::new(PerCpu::MAX_CPU_NUM - 1);
        mask.set(last);
        let mut cpus = mask.iter_cpu();
        assert_eq!(cpus.next(), Some(ProcessorId::new(0)));
        if last.data() != 0 {
            assert_eq!(cpus.next(), Some(last));
        }
        assert!(cpus.next().is_none());
        mask.clear(last);
        assert_eq!(mask.iter_cpu().count(), usize::from(last.data() != 0));
    }

    #[test]
    fn fixed_iterator_visits_each_cpu_once_without_tail_bits() {
        let mask = AtomicCpuMask::new();
        for cpu in 0..PerCpu::MAX_CPU_NUM {
            mask.set(ProcessorId::new(cpu));
        }
        let mut expected = 0;
        for cpu in mask.iter_cpu() {
            assert_eq!(cpu.data(), expected);
            expected += 1;
        }
        assert_eq!(expected, PerCpu::MAX_CPU_NUM);
    }
}
