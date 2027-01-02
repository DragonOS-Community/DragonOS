use alloc::vec::Vec;
use system_error::SystemError;

use crate::{
    arch::{interrupt::TrapFrame, syscall::nr::SYS_SETTIMEOFDAY},
    process::cred::{capable, CAPFlags},
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::UserBufferReader,
    },
    time::{
        syscall::{PosixTimeZone, PosixTimeval},
        timekeeping::{settimeofday_with_timezone, validate_settimeofday},
        PosixTimeSpec,
    },
};

const USEC_PER_SEC: i64 = 1_000_000;
/// Linux `do_sys_settimeofday64()`: `tz_minuteswest` must lie in `[-15*60, 15*60]`.
const MAX_TZ_MINUTESWEST: i32 = 15 * 60;

pub struct SysSettimeofday;

impl SysSettimeofday {
    fn timeval_ptr(args: &[usize]) -> *const PosixTimeval {
        args[0] as *const PosixTimeval
    }

    fn timezone_ptr(args: &[usize]) -> *const PosixTimeZone {
        args[1] as *const PosixTimeZone
    }
}

impl Syscall for SysSettimeofday {
    fn num_args(&self) -> usize {
        2
    }

    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let tv_ptr = Self::timeval_ptr(args);
        let tz_ptr = Self::timezone_ptr(args);
        let from_user = frame.is_from_user();

        // Match Linux SYSCALL_DEFINE2(settimeofday): copy and range-check
        // tv_usec before copying tz, then validate formatted timespec before
        // checking CAP_SYS_TIME.
        let requested_ts = if !tv_ptr.is_null() {
            let reader =
                UserBufferReader::new(tv_ptr, core::mem::size_of::<PosixTimeval>(), from_user)?;
            let tv = reader.buffer_protected(0)?.read_one::<PosixTimeval>(0)?;
            // Linux 6.6 defers the exact one-second case to timespec
            // validation, so a fault copying tz still takes precedence.
            if !(0..=USEC_PER_SEC).contains(&tv.tv_usec) {
                return Err(SystemError::EINVAL);
            }
            Some(PosixTimeSpec {
                tv_sec: tv.tv_sec,
                tv_nsec: tv.tv_usec * 1000,
            })
        } else {
            None
        };

        let requested_tz = if !tz_ptr.is_null() {
            let reader =
                UserBufferReader::new(tz_ptr, core::mem::size_of::<PosixTimeZone>(), from_user)?;
            Some(reader.buffer_protected(0)?.read_one::<PosixTimeZone>(0)?)
        } else {
            None
        };

        if let Some(ts) = requested_ts {
            validate_settimeofday(ts)?;
        }

        // The wall clock and kernel timezone are global; require CAP_SYS_TIME
        // in the initial user namespace (matching Linux cap_settime()).
        if !capable(CAPFlags::CAP_SYS_TIME) {
            return Err(SystemError::EPERM);
        }

        if let Some(tz) = requested_tz {
            if tz.tz_minuteswest > MAX_TZ_MINUTESWEST || tz.tz_minuteswest < -MAX_TZ_MINUTESWEST {
                return Err(SystemError::EINVAL);
            }
        }

        settimeofday_with_timezone(requested_ts, requested_tz)?;

        Ok(0)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new(
                "timeval",
                format!("{:#x}", Self::timeval_ptr(args) as usize),
            ),
            FormattedSyscallParam::new(
                "timezone",
                format!("{:#x}", Self::timezone_ptr(args) as usize),
            ),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_SETTIMEOFDAY, SysSettimeofday);
