use crate::include::bindings::linux_bpf::{
    bpf_attach_type, bpf_attr, bpf_prog_type, BPF_F_ANY_ALIGNMENT, BPF_F_SLEEPABLE,
    BPF_F_STRICT_ALIGNMENT, BPF_F_TEST_RND_HI32, BPF_F_TEST_STATE_FREQ, BPF_F_XDP_DEV_BOUND_ONLY,
    BPF_F_XDP_HAS_FRAGS,
};
use crate::process::cred::{capable, CAPFlags};
use crate::syscall::user_access::UserBufferReader;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::CStr;
use core::fmt::Debug;
use num_traits::FromPrimitive;
use system_error::SystemError;

pub struct BpfProgMeta {
    pub prog_flags: u32,
    pub prog_type: bpf_prog_type,
    pub expected_attach_type: bpf_attach_type,
    pub insns: Vec<u8>,
    pub license: Vec<u8>,
    pub kern_version: u32,
    pub name: String,
}

impl Debug for BpfProgMeta {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BpfProgMeta")
            .field("prog_flags", &self.prog_flags)
            .field("prog_type", &self.prog_type)
            .field("expected_attach_type", &self.expected_attach_type)
            .field("insns_len", &(self.insns.len() / 8))
            .field("license", &self.license)
            .field("kern_version", &self.kern_version)
            .field("name", &self.name)
            .finish()
    }
}

// Keep the load policy separate from perf and cgroup attachment checks.
fn check_load_request(raw_type: u32, flags: u32, count: u32) -> Result<bpf_prog_type, SystemError> {
    use bpf_prog_type::*;
    const KNOWN_FLAGS: u32 = BPF_F_STRICT_ALIGNMENT
        | BPF_F_ANY_ALIGNMENT
        | BPF_F_TEST_STATE_FREQ
        | BPF_F_TEST_RND_HI32
        | BPF_F_SLEEPABLE
        | BPF_F_XDP_HAS_FRAGS
        | BPF_F_XDP_DEV_BOUND_ONLY;

    if flags & !KNOWN_FLAGS != 0 {
        return Err(SystemError::EINVAL);
    }
    // A socket filter within the unprivileged size limit has the same
    // admission rules regardless of the caller's effective capabilities.
    let needs_privilege = raw_type != BPF_PROG_TYPE_SOCKET_FILTER as u32 || count > 4096;
    let admin = needs_privilege && capable(CAPFlags::CAP_SYS_ADMIN);
    let privileged = admin || (needs_privilege && capable(CAPFlags::CAP_BPF));
    let limit = if privileged { 1_000_000 } else { 4096 };
    if count == 0 || count > limit {
        return Err(SystemError::E2BIG);
    }

    let kind = bpf_prog_type::from_u32(raw_type).ok_or(SystemError::EINVAL)?;
    if kind != BPF_PROG_TYPE_SOCKET_FILTER && !privileged {
        return Err(SystemError::EPERM);
    }
    match kind {
        BPF_PROG_TYPE_SOCKET_FILTER => {}
        BPF_PROG_TYPE_KPROBE | BPF_PROG_TYPE_TRACEPOINT => {
            if !admin && !capable(CAPFlags::CAP_PERFMON) {
                return Err(SystemError::EPERM);
            }
        }
        BPF_PROG_TYPE_CGROUP_DEVICE => {
            if !admin && !capable(CAPFlags::CAP_NET_ADMIN) {
                return Err(SystemError::EPERM);
            }
            // The dedicated device interpreter has a smaller program budget.
            if count > 8192 {
                return Err(SystemError::E2BIG);
            }
            if flags != 0 {
                return Err(SystemError::EINVAL);
            }
        }
        _ => return Err(SystemError::EINVAL),
    }
    // Sleepable uprobes share the kprobe load type. Check the event at attach.
    if flags & BPF_F_SLEEPABLE != 0 && kind != BPF_PROG_TYPE_KPROBE {
        return Err(SystemError::EINVAL);
    }
    Ok(kind)
}

impl TryFrom<&bpf_attr> for BpfProgMeta {
    type Error = SystemError;
    fn try_from(attr: &bpf_attr) -> Result<Self, Self::Error> {
        let u = unsafe { &attr.__bindgen_anon_3 };
        let prog_type = check_load_request(u.prog_type, u.prog_flags, u.insn_cnt)?;
        let expected_attach_type =
            bpf_attach_type::from_u32(u.expected_attach_type).ok_or(SystemError::EINVAL)?;
        let insns_len = (u.insn_cnt as usize)
            .checked_mul(8)
            .ok_or(SystemError::E2BIG)?;
        unsafe {
            let insns_buf = UserBufferReader::new(u.insns as *mut u8, insns_len, true)?;
            let mut insns = Vec::new();
            insns
                .try_reserve_exact(insns_len)
                .map_err(|_| SystemError::ENOMEM)?;
            insns.resize(insns_len, 0);
            insns_buf.copy_from_user_protected(&mut insns, 0)?;
            let name_slice =
                core::slice::from_raw_parts(u.prog_name.as_ptr() as *const u8, u.prog_name.len());
            let prog_name = copy_program_name(name_slice)?;
            let license = copy_license(u.license as *const u8)?;
            Ok(Self {
                prog_flags: u.prog_flags,
                prog_type,
                expected_attach_type,
                insns,
                license,
                kern_version: u.kern_version,
                name: prog_name,
            })
        }
    }
}

/// Linux bpf_obj_name_cpy: a bounded NUL-terminated ASCII identifier.
fn copy_program_name(bytes: &[u8]) -> Result<String, SystemError> {
    let bytes = CStr::from_bytes_until_nul(bytes)
        .map_err(|_| SystemError::EINVAL)?
        .to_bytes();
    if bytes
        .iter()
        .any(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_' && *byte != b'.')
    {
        return Err(SystemError::EINVAL);
    }
    let mut name = String::new();
    name.try_reserve_exact(bytes.len())
        .map_err(|_| SystemError::ENOMEM)?;
    // The character check above already establishes UTF-8 validity.
    name.push_str(core::str::from_utf8(bytes).map_err(|_| SystemError::EINVAL)?);
    Ok(name)
}

/// Linux reads at most 127 license bytes and supplies the terminating NUL.
/// License data is a byte string, rather than an additional UTF-8 ABI rule.
fn copy_license(pointer: *const u8) -> Result<Vec<u8>, SystemError> {
    if pointer.is_null() {
        return Err(SystemError::EFAULT);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(127)
        .map_err(|_| SystemError::ENOMEM)?;
    for offset in 0..127 {
        let address = (pointer as usize)
            .checked_add(offset)
            .ok_or(SystemError::EFAULT)?;
        let mut byte = [0];
        UserBufferReader::new(address as *const u8, 1, true)?
            .copy_from_user_protected(&mut byte, 0)?;
        if byte[0] == 0 {
            break;
        }
        bytes.push(byte[0]);
    }
    Ok(bytes)
}

#[cfg(feature = "mm_selftest")]
pub(super) fn name_birth_selftest() -> bool {
    let _denied = crate::mm::oom::denial::Scope::enter(true);
    matches!(copy_program_name(b"nonempty\0"), Err(SystemError::ENOMEM))
        && matches!(
            copy_license(c"GPL".as_ptr().cast()),
            Err(SystemError::ENOMEM)
        )
}
