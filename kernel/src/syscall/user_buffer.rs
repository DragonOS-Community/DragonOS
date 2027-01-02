//! 用户缓冲区包装类型
//!
//! 提供对用户空间缓冲区的安全访问接口，所有操作都通过异常表保护

use crate::mm::{access_ok, VirtAddr};
use num::traits::FromBytes;
use system_error::SystemError;

use super::iov::IoVecs;

#[derive(Debug)]
enum UserBufferBacking<'a> {
    Contiguous(VirtAddr),
    Vectored(&'a IoVecs),
}

#[derive(Debug)]
pub struct UserBuffer<'a> {
    backing: UserBufferBacking<'a>,
    /// 缓冲区长度
    len: usize,
}

impl<'a> UserBuffer<'a> {
    /// Build an address-only protected userspace buffer.
    ///
    pub fn new_protected<U>(
        addr: *mut U,
        len: usize,
        from_user: bool,
    ) -> Result<Self, SystemError> {
        if len != 0 && addr.is_null() {
            return Err(SystemError::EFAULT);
        }
        let user_addr = VirtAddr::new(addr as usize);
        if from_user {
            access_ok(user_addr, len).map_err(|_| SystemError::EFAULT)?;
        }
        Ok(Self {
            backing: UserBufferBacking::Contiguous(user_addr),
            len,
        })
    }

    pub(super) fn contiguous_suffix(&self, offset: usize) -> Result<UserBuffer<'_>, SystemError> {
        let len = self.len.checked_sub(offset).ok_or(SystemError::EINVAL)?;
        let addr = self.as_contiguous_address().ok_or(SystemError::EINVAL)?;
        Ok(Self {
            backing: UserBufferBacking::Contiguous(addr + offset),
            len,
        })
    }

    /// 创建一个新的用户缓冲区包装
    ///
    /// # 参数
    /// - `addr`: 用户空间地址
    /// - `len`: 缓冲区长度
    ///
    /// # 安全性
    /// 调用者必须确保地址和长度是有效的用户空间范围
    pub(crate) unsafe fn new(addr: VirtAddr, len: usize) -> Self {
        Self {
            backing: UserBufferBacking::Contiguous(addr),
            len,
        }
    }

    /// Borrow a validated snapshot without allocating a second segment table.
    /// The caller retains `vectors` until this logical buffer is no longer used.
    pub(crate) fn new_vectored(vectors: &'a IoVecs, len: usize) -> Self {
        assert!(
            len <= vectors.total_len(),
            "logical buffer exceeds iovec snapshot"
        );
        Self {
            backing: UserBufferBacking::Vectored(vectors),
            len,
        }
    }

    /// 获取缓冲区长度
    pub fn len(&self) -> usize {
        self.len
    }

    /// 检查缓冲区是否为空
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn user_addr(&self) -> VirtAddr {
        match &self.backing {
            UserBufferBacking::Contiguous(addr) => *addr,
            UserBufferBacking::Vectored(segments) => segments
                .iter()
                .find(|segment| segment.iov_len != 0)
                .map(|segment| VirtAddr::new(segment.iov_base))
                .unwrap_or_default(),
        }
    }

    /// Only legacy scalar adapters may interpret this buffer as one range.
    pub fn as_contiguous_address(&self) -> Option<VirtAddr> {
        match self.backing {
            UserBufferBacking::Contiguous(addr) => Some(addr),
            UserBufferBacking::Vectored(_) => None,
        }
    }

    /// Reuse the imported descriptors only when the entire snapshot was
    /// admitted. A shortened VFS request must retain its prefix limit.
    pub(crate) fn full_iovs(&self, len: usize) -> Option<&IoVecs> {
        match self.backing {
            UserBufferBacking::Vectored(iovs) if len == self.len && len == iovs.total_len() => {
                Some(iovs)
            }
            _ => None,
        }
    }

    /// OR alignment used by legacy direct-I/O owners (notably FAT). Empty
    /// segments do not contribute, matching Linux iov_iter_alignment().
    pub(crate) fn alignment(&self, len: usize) -> usize {
        self.alignment_at(0, len)
    }

    pub(crate) fn alignment_at(&self, offset: usize, len: usize) -> usize {
        let mut result = 0;
        self.visit_range(offset, len, |address, count| {
            if count != 0 {
                result |= address | count;
            }
            true
        });
        result
    }

    /// Block direct I/O checks address and length masks separately, including
    /// still-present empty segments. This intentionally differs from the OR
    /// alignment above, as do Linux's bdev_iter_is_aligned() and legacy DIO.
    pub(crate) fn is_aligned_at(
        &self,
        offset: usize,
        len: usize,
        address_mask: usize,
        length_mask: usize,
    ) -> bool {
        let mut aligned = true;
        self.visit_range(offset, len, |address, count| {
            aligned = address & address_mask == 0 && count & length_mask == 0;
            aligned
        });
        aligned
    }

    fn visit_range(&self, offset: usize, len: usize, mut visit: impl FnMut(usize, usize) -> bool) {
        let mut remaining = len.min(self.len.saturating_sub(offset));
        if remaining == 0 {
            return;
        }
        match &self.backing {
            UserBufferBacking::Contiguous(address) => {
                visit(address.data() + offset, remaining);
            }
            UserBufferBacking::Vectored(segments) => {
                let mut skip = offset;
                for segment in segments.iter() {
                    // Protected copy/zero iteration consumes the last positive
                    // segment, then stops at its immediate successor. A zero
                    // segment at that exact boundary remains in the suffix,
                    // unlike Linux's separate explicit iov_iter_advance path.
                    if skip != 0 && skip >= segment.iov_len {
                        skip -= segment.iov_len;
                        continue;
                    }
                    let count = remaining.min(segment.iov_len - skip);
                    if !visit(segment.iov_base + skip, count) {
                        break;
                    }
                    skip = 0;
                    remaining -= count;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    }

    /// Copy a byte prefix without changing whole-record copy semantics.
    /// Inaccessible later segments stop the logical input at the actual fault.
    pub fn read_prefix_from_user(
        &self,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<usize, SystemError> {
        if offset > self.len {
            return Err(SystemError::EINVAL);
        }
        let copy_len = dst.len().min(self.len - offset);
        if copy_len == 0 {
            return Ok(0);
        }
        let copy = |address, bytes: &mut [u8]| unsafe {
            crate::syscall::user_access::copy_from_user_prefix_protected(bytes, address)
        };
        match &self.backing {
            UserBufferBacking::Contiguous(addr) => copy(*addr + offset, &mut dst[..copy_len]),
            UserBufferBacking::Vectored(segments) => {
                let mut skip = offset;
                let mut copied = 0;
                for segment in segments.iter() {
                    if skip >= segment.iov_len {
                        skip -= segment.iov_len;
                        continue;
                    }
                    let want = (segment.iov_len - skip).min(copy_len - copied);
                    let n = match copy(
                        VirtAddr::new(segment.iov_base) + skip,
                        &mut dst[copied..copied + want],
                    ) {
                        Ok(n) => n,
                        Err(SystemError::EFAULT) if copied != 0 => return Ok(copied),
                        Err(error) => return Err(error),
                    };
                    copied += n;
                    if n < want || copied == copy_len {
                        return Ok(copied);
                    }
                    skip = 0;
                }
                // A constructed logical buffer must have sufficient capacity.
                if copied != 0 {
                    Ok(copied)
                } else {
                    Err(SystemError::EFAULT)
                }
            }
        }
    }

    /// 从用户缓冲区读取数据到内核缓冲区
    ///
    /// # 参数
    /// - `offset`: 用户缓冲区内的偏移量
    /// - `dst`: 目标内核缓冲区
    ///
    /// # 返回值
    /// - `Ok(len)`: 成功读取的字节数
    /// - `Err(SystemError)`: 读取失败（如地址不在VMA中）
    pub fn read_from_user(&self, offset: usize, dst: &mut [u8]) -> Result<usize, SystemError> {
        // offset == src.len is valid, as long as don't try to dereference it in &src[offset..]
        if offset > self.len {
            return Err(SystemError::EINVAL);
        }

        let available = self.len - offset;
        let copy_len = core::cmp::min(dst.len(), available);

        if copy_len == 0 {
            return Ok(0);
        }

        match &self.backing {
            UserBufferBacking::Contiguous(addr) => unsafe {
                crate::syscall::user_access::copy_from_user_protected(
                    &mut dst[..copy_len],
                    *addr + offset,
                )
            },
            UserBufferBacking::Vectored(segments) => {
                let mut skip = offset;
                let mut copied = 0usize;
                for segment in segments.iter() {
                    if skip >= segment.iov_len {
                        skip -= segment.iov_len;
                        continue;
                    }
                    let chunk = (segment.iov_len - skip).min(copy_len - copied);
                    unsafe {
                        crate::syscall::user_access::copy_from_user_protected(
                            &mut dst[copied..copied + chunk],
                            VirtAddr::new(segment.iov_base) + skip,
                        )?;
                    }
                    copied += chunk;
                    skip = 0;
                    if copied == copy_len {
                        break;
                    }
                }
                if copied == copy_len {
                    Ok(copied)
                } else {
                    Err(SystemError::EFAULT)
                }
            }
        }
    }

    /// 将内核缓冲区数据写入用户缓冲区
    ///
    /// # 参数
    /// - `offset`: 用户缓冲区内的偏移量
    /// - `src`: 源内核缓冲区
    ///
    /// # 返回值
    /// - `Ok(len)`: 成功写入的字节数
    /// - `Err(SystemError)`: 写入失败（如地址不在VMA中）
    pub fn write_to_user(&mut self, offset: usize, src: &[u8]) -> Result<usize, SystemError> {
        self.write_output(offset, src.len(), false, |address, range| unsafe {
            crate::syscall::user_access::copy_to_user_protected(address, &src[range])
        })
    }

    /// Write a byte prefix and preserve progress across vector segments.
    /// A record owner must use `write_to_user` instead, so a partial current
    /// record cannot accidentally become a successful consumption commit.
    pub fn write_prefix_to_user(
        &mut self,
        offset: usize,
        src: &[u8],
    ) -> Result<usize, SystemError> {
        self.write_output(offset, src.len(), true, |address, range| unsafe {
            crate::syscall::user_access::copy_to_user_prefix_protected(address, &src[range])
        })
    }

    /// Write a prefix without resolving user faults or taking MM locks.
    /// Callers must release source locks before retrying an uncopied remainder
    /// through `write_prefix_to_user`.
    pub(crate) fn write_page_prefix_nofault(
        &mut self,
        offset: usize,
        page: &crate::mm::page::InnerPage,
        page_offset: usize,
        len: usize,
    ) -> Result<usize, SystemError> {
        let src = page.shared_range(page_offset, len);
        self.write_output(offset, len, true, |address, range| {
            // SAFETY: the caller holds the page for the whole operation.
            // The source may have writable aliases, including the user iovec.
            unsafe {
                crate::syscall::user_access::copy_to_user_prefix_nofault(
                    address,
                    src.add(range.start),
                    range.len(),
                )
            }
        })
    }

    fn write_output(
        &mut self,
        offset: usize,
        len: usize,
        allow_partial: bool,
        copy: impl Fn(VirtAddr, core::ops::Range<usize>) -> Result<usize, SystemError>,
    ) -> Result<usize, SystemError> {
        if offset > self.len {
            return Err(SystemError::EINVAL);
        }
        let copy_len = len.min(self.len - offset);
        if copy_len == 0 {
            return Ok(0);
        }
        match &self.backing {
            UserBufferBacking::Contiguous(addr) => copy(*addr + offset, 0..copy_len),
            UserBufferBacking::Vectored(segments) => {
                let mut skip = offset;
                let mut copied = 0;
                for segment in segments.iter() {
                    if skip >= segment.iov_len {
                        skip -= segment.iov_len;
                        continue;
                    }
                    let want = (segment.iov_len - skip).min(copy_len - copied);
                    let n = match copy(
                        VirtAddr::new(segment.iov_base) + skip,
                        copied..copied + want,
                    ) {
                        Ok(n) => n,
                        Err(_) if allow_partial && copied != 0 => return Ok(copied),
                        Err(error) => return Err(error),
                    };
                    copied += n;
                    if n < want || copied == copy_len {
                        return Ok(copied);
                    }
                    skip = 0;
                }
                // Construction guarantees enough logical capacity. Keep an
                // error for a violated contract, rather than inventing bytes.
                if allow_partial && copied != 0 {
                    Ok(copied)
                } else {
                    Err(SystemError::EFAULT)
                }
            }
        }
    }

    /// 从用户缓冲区读取单个值
    ///
    /// # 类型参数
    /// - `T`: 要读取的类型
    ///
    /// # 参数
    /// - `offset`: 用户缓冲区内的偏移量
    ///
    /// # 返回值
    /// - `Ok(value)`: 成功读取的值
    /// - `Err(SystemError)`: 读取失败
    pub fn read_one<T>(&self, offset: usize) -> Result<T, SystemError> {
        let size = core::mem::size_of::<T>();
        if offset.checked_add(size).is_none_or(|end| end > self.len) {
            return Err(SystemError::EINVAL);
        }

        let mut value = core::mem::MaybeUninit::<T>::zeroed();
        let dst_slice =
            unsafe { core::slice::from_raw_parts_mut(value.as_mut_ptr() as *mut u8, size) };

        self.read_from_user(offset, dst_slice)?;

        Ok(unsafe { value.assume_init() })
    }

    /// 向用户缓冲区写入单个值
    ///
    /// # 类型参数
    /// - `T`: 要写入的类型
    ///
    /// # 参数
    /// - `offset`: 用户缓冲区内的偏移量
    /// - `value`: 要写入的值
    ///
    /// # 返回值
    /// - `Ok(())`: 成功
    /// - `Err(SystemError)`: 写入失败
    pub fn write_one<T>(&mut self, offset: usize, value: &T) -> Result<(), SystemError> {
        let size = core::mem::size_of::<T>();
        if offset.checked_add(size).is_none_or(|end| end > self.len) {
            return Err(SystemError::EINVAL);
        }

        let src_slice =
            unsafe { core::slice::from_raw_parts(value as *const T as *const u8, size) };

        self.write_to_user(offset, src_slice)?;
        Ok(())
    }

    /// 读取整个用户缓冲区的内容到一个新的Vec
    ///
    /// # 返回值
    /// - `Ok(Vec<u8>)`: 包含所有数据的向量
    /// - `Err(SystemError)`: 读取失败
    pub fn read_all(&self) -> Result<alloc::vec::Vec<u8>, SystemError> {
        let mut buffer = vec![0; self.len];

        let read_len = self.read_from_user(0, &mut buffer)?;

        // 如果读取的长度小于分配的长度，调整
        if read_len < self.len {
            buffer.truncate(read_len);
        }

        Ok(buffer)
    }

    /// 将数据写入整个用户缓冲区
    ///
    /// # 参数
    /// - `data`: 要写入的数据
    ///
    /// # 返回值
    /// - `Ok(len)`: 成功写入的字节数
    /// - `Err(SystemError)`: 写入失败
    pub fn write_all(&mut self, data: &[u8]) -> Result<usize, SystemError> {
        self.write_to_user(0, data)
    }

    /// 从用户缓冲区读取一个 Number 类型, Native Endian
    /// ## Example
    /// ```
    /// let buffer = UserBuffer::new(vec![0u8; 4]);
    /// let value: u32 = buffer.read_ne_byte(0).unwrap();
    /// assert_eq!(value, 0);
    /// ```
    #[inline(always)]
    pub fn read_ne_byte<T: FromBytes>(&self, offset: usize) -> Result<T, SystemError> {
        self.read_one(offset)
    }

    /// 从用户缓冲区写入一个 Number 类型, Native Endian
    /// ## Example
    /// ```
    /// let buffer = UserBuffer::new(vec![0u8; 4]);
    /// buffer.write_ne_byte(0, 0x12345678).unwrap();
    /// let value: u32 = buffer.read_ne_byte(0).unwrap();
    /// assert_eq!(value, 0x12345678);
    /// ```
    #[inline(always)]
    pub fn write_ne_byte<T: FromBytes>(
        &mut self,
        offset: usize,
        value: T,
    ) -> Result<(), SystemError> {
        self.write_one(offset, &value)
    }

    /// 将用户缓冲区的指定范围清零
    ///
    /// 这个方法使用带异常表保护的 memset 实现，直接将用户空间内存设置为零。
    /// 如果访问的地址不在有效的 VMA 中，会安全地返回错误而不会导致内核崩溃。
    ///
    /// # 参数
    /// - `offset`: 要清零的起始偏移量
    /// - `len`: 要清零的字节数
    ///
    /// # 返回值
    /// - `Ok(())`: 成功清零
    /// - `Err(SystemError)`: 清零失败（如地址不在VMA中）
    ///
    /// # 示例
    /// ```rust
    /// let mut buffer = old_act_writer.buffer_protected(0)?;
    /// buffer.clear_range(0, 64)?; // 清零前64字节
    /// ```
    pub fn clear_range(&mut self, offset: usize, len: usize) -> Result<(), SystemError> {
        use crate::syscall::user_access::clear_user_cow_protected;

        if len == 0 {
            return Ok(());
        }

        if offset >= self.len {
            return Err(SystemError::EINVAL);
        }

        let available = self.len - offset;
        let clear_len = core::cmp::min(len, available);

        if clear_len == 0 {
            return Ok(());
        }

        match &self.backing {
            UserBufferBacking::Contiguous(addr) => {
                unsafe { clear_user_cow_protected(*addr + offset, clear_len) }.map(|_| ())
            }
            UserBufferBacking::Vectored(segments) => {
                let mut skip = offset;
                let mut cleared = 0usize;
                for segment in segments.iter() {
                    if skip >= segment.iov_len {
                        skip -= segment.iov_len;
                        continue;
                    }
                    let chunk = (segment.iov_len - skip).min(clear_len - cleared);
                    unsafe {
                        clear_user_cow_protected(VirtAddr::new(segment.iov_base) + skip, chunk)?
                    };
                    cleared += chunk;
                    skip = 0;
                    if cleared == clear_len {
                        break;
                    }
                }
                if cleared == clear_len {
                    Ok(())
                } else {
                    Err(SystemError::EFAULT)
                }
            }
        }
    }

    /// 将整个用户缓冲区清零
    ///
    /// 这个方法是 `clear_range(0, self.len())` 的便捷封装。
    /// 使用带异常表保护的 memset 实现，高效且安全。
    ///
    /// # 返回值
    /// - `Ok(())`: 成功清零
    /// - `Err(SystemError)`: 清零失败
    ///
    /// # 示例
    /// ```rust
    /// let mut buffer = old_act_writer.buffer_protected(0)?;
    /// buffer.clear()?; // 清零整个缓冲区
    /// ```
    pub fn clear(&mut self) -> Result<(), SystemError> {
        self.clear_range(0, self.len)
    }
}
