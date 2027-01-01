use alloc::vec::Vec;
use system_error::SystemError;

#[cfg(target_arch = "x86_64")]
use crate::arch::syscall::nr::SYS_SELECT;
use crate::{
    filesystem::{
        epoll::EPollEventType,
        poll::{
            do_sys_poll, poll_select_deadline, poll_select_finish, poll_with_implicit_events,
            PollFd, PollFlags, PollTimeType,
        },
    },
    process::ProcessManager,
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::{UserBufferReader, UserBufferWriter},
    },
    time::{syscall::PosixTimeval, PosixTimeSpec},
};
const WORD_BITS: usize = usize::BITS as usize;
const INLINE_WORDS: usize = 256 / size_of::<usize>();

/// See https://man7.org/linux/man-pages/man2/select.2.html
pub struct SysSelect;

impl Syscall for SysSelect {
    fn num_args(&self) -> usize {
        5
    }

    fn handle(
        &self,
        args: &[usize],
        _frame: &mut crate::arch::interrupt::TrapFrame,
    ) -> Result<usize, SystemError> {
        common_sys_select(args[0] as i32, args[1], args[2], args[3], args[4])
    }

    fn entry_format(&self, args: &[usize]) -> Vec<crate::syscall::table::FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("nfds", format!("{}", args[0])),
            FormattedSyscallParam::new("readfds", format!("{:#x}", args[1])),
            FormattedSyscallParam::new("writefds", format!("{:#x}", args[2])),
            FormattedSyscallParam::new("exceptfds", format!("{:#x}", args[3])),
            FormattedSyscallParam::new("timeout", format!("{:#x}", args[4])),
        ]
    }
}

pub fn common_sys_select(
    nfds: i32,
    readfds_addr: usize,
    writefds_addr: usize,
    exceptfds_addr: usize,
    timeout_ptr: usize,
) -> Result<usize, SystemError> {
    let mut end_time = None;
    if timeout_ptr != 0 {
        let tsreader = UserBufferReader::new(
            timeout_ptr as *const PosixTimeval,
            size_of::<PosixTimeval>(),
            true,
        )?;
        let ts = tsreader.read_one_from_user::<PosixTimeval>(0)?;
        // 检查是否为负值
        if ts.tv_sec < 0 || ts.tv_usec < 0 {
            return Err(SystemError::EINVAL);
        }
        // select accepts non-normalized positive microseconds.
        let seconds = ts
            .tv_sec
            .checked_add(ts.tv_usec / 1_000_000)
            .ok_or(SystemError::EINVAL)?;
        end_time = Some(poll_select_deadline(PosixTimeSpec {
            tv_sec: seconds,
            tv_nsec: ts.tv_usec % 1_000_000 * 1000,
        }));
    }
    let result = do_sys_select(
        nfds,
        [readfds_addr, writefds_addr, exceptfds_addr],
        end_time,
    );
    poll_select_finish(end_time, timeout_ptr, PollTimeType::TimeVal, result)
}

pub(super) fn do_sys_select(
    nfds: i32,
    addresses: [usize; 3],
    timeout: Option<PosixTimeSpec>,
) -> Result<usize, SystemError> {
    let nfds = usize::try_from(nfds).map_err(|_| SystemError::EINVAL)?;
    let active = addresses.iter().filter(|&&addr| addr != 0).count();
    if nfds == 0 || active == 0 {
        return do_sys_poll(&mut [], timeout);
    }

    // Snapshot the table extent once. No table lock spans a user copy or wait.
    let capacity = ProcessManager::current_pcb().fd_table().read().capacity();
    let nfds = nfds.min(capacity);
    let words = nfds.div_ceil(WORD_BITS);
    let bytes = words * size_of::<usize>();
    let total = words * active;
    let mut inline = [0usize; INLINE_WORDS];
    let mut heap = Vec::new();
    let mut storage = if total <= INLINE_WORDS {
        &mut inline[..total]
    } else {
        heap.try_reserve_exact(total)
            .map_err(|_| SystemError::ENOMEM)?;
        heap.resize(total, 0);
        &mut heap[..]
    };

    // Only supplied sets consume space. Snapshot every input before writing
    // any results, since callers can alias the three user addresses.
    let mut sets: [&mut [usize]; 3] = [&mut [], &mut [], &mut []];
    for (set, addr) in sets.iter_mut().zip(addresses) {
        if addr != 0 {
            (*set, storage) = storage.split_at_mut(words);
            UserBufferReader::new(addr as *const usize, bytes, true)?.copy_from_user(set, 0)?;
        }
    }

    let mut poll_fds = Vec::new();
    for index in 0..words {
        let [read, write, except] = sets
            .each_ref()
            .map(|set| set.get(index).copied().unwrap_or(0));
        let mut pending = read | write | except;
        let remaining = nfds - index * WORD_BITS;
        if remaining < WORD_BITS {
            pending &= (1usize << remaining) - 1;
        }
        if pending == 0 {
            continue;
        }
        poll_fds
            .try_reserve(pending.count_ones() as usize)
            .map_err(|_| SystemError::ENOMEM)?;
        while pending != 0 {
            let bit = pending.trailing_zeros() as usize;
            let mask = 1usize << bit;
            pending &= pending - 1;
            let events =
                convert_rwe_to_events(read & mask != 0, write & mask != 0, except & mask != 0);
            poll_fds.push(PollFd {
                fd: (index * WORD_BITS + bit) as i32,
                events: events.bits() as u16,
                revents: 0,
            });
        }
    }

    poll_with_implicit_events(&mut poll_fds, timeout, PollFlags::empty())?;
    for set in &mut sets {
        set.fill(0);
    }
    let mut ready = 0;
    for pfd in poll_fds {
        let events = EPollEventType::from_bits_truncate(pfd.revents as u32);
        let requested = EPollEventType::from_bits_truncate(pfd.events as u32);
        let (read, write, except) = convert_events_to_rwe(events)?;
        let fd = pfd.fd as usize;
        // ERR belongs to both masks. Count only requested directions.
        for (set, interested) in sets.iter_mut().zip([
            read && requested.contains(EPollEventType::EPOLLIN),
            write && requested.contains(EPollEventType::EPOLLOUT),
            except && requested.contains(EPollEventType::EPOLLPRI),
        ]) {
            if interested {
                set[fd / WORD_BITS] |= 1 << (fd % WORD_BITS);
                ready += 1;
            }
        }
    }

    for (set, addr) in sets.into_iter().zip(addresses) {
        if addr != 0 {
            // SAFETY: the kernel bitmap contains exactly words initialized
            // native integers, with no padding between elements.
            let data = unsafe { core::slice::from_raw_parts(set.as_ptr().cast::<u8>(), bytes) };
            UserBufferWriter::new(addr as *mut usize, bytes, true)?.copy_to_user(data, 0)?;
        }
    }
    Ok(ready)
}

// Linux fs/select.c POLLIN_SET and POLLOUT_SET. NVAL is handled as EBADF.
const READ_EVENTS: EPollEventType = EPollEventType::EPOLLIN
    .union(EPollEventType::EPOLLRDNORM)
    .union(EPollEventType::EPOLLRDBAND)
    .union(EPollEventType::EPOLLHUP)
    .union(EPollEventType::EPOLLERR);
const WRITE_EVENTS: EPollEventType = EPollEventType::EPOLLOUT
    .union(EPollEventType::EPOLLWRNORM)
    .union(EPollEventType::EPOLLWRBAND)
    .union(EPollEventType::EPOLLERR);

fn convert_rwe_to_events(readable: bool, writable: bool, except: bool) -> EPollEventType {
    let mut events = EPollEventType::empty();
    if readable {
        events |= READ_EVENTS;
    }
    if writable {
        events |= WRITE_EVENTS;
    }
    if except {
        events |= EPollEventType::EPOLLPRI;
    }
    events
}

fn convert_events_to_rwe(events: EPollEventType) -> Result<(bool, bool, bool), SystemError> {
    if events.contains(EPollEventType::EPOLLNVAL) {
        return Err(SystemError::EBADF);
    }
    Ok((
        events.intersects(READ_EVENTS),
        events.intersects(WRITE_EVENTS),
        events.contains(EPollEventType::EPOLLPRI),
    ))
}

#[cfg(target_arch = "x86_64")]
syscall_table_macros::declare_syscall!(SYS_SELECT, SysSelect);
