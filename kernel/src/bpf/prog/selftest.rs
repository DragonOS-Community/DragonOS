//! Bounded, isolated ownership checks using the real relocation path.

use super::{log::VerifierLog, util::BpfProgMeta, verifier::BpfProgVerifier, BpfProg};
use crate::bpf::map::{array_map::ArrayMap, util::BpfMapMeta, BpfMap};
use crate::filesystem::vfs::{
    fdtable::FdTableState, fdtable::FileDescriptorTable, file::File, file::FileFlags,
};
use crate::include::bindings::linux_bpf::{
    bpf_attach_type, bpf_map_type, bpf_prog_type, BPF_PSEUDO_MAP_FD, BPF_PSEUDO_MAP_VALUE,
};
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use system_error::SystemError;

fn append_load(insns: &mut Vec<u8>, src: u32, low: i32, high: u32) {
    insns.extend_from_slice(&[rbpf::ebpf::LD_DW_IMM, ((src as u8) << 4) | 1, 0, 0]);
    insns.extend_from_slice(&low.to_le_bytes());
    insns.extend_from_slice(&[0; 4]);
    insns.extend_from_slice(&high.to_le_bytes());
}

fn ownership_case(src: u32, fail: bool) -> Result<bool, SystemError> {
    let meta = BpfMapMeta {
        map_type: bpf_map_type::BPF_MAP_TYPE_ARRAY,
        key_size: 4,
        value_size: 8,
        max_entries: 1,
        _map_flags: 0,
        _map_name: String::new(),
    };
    let map = Arc::new(BpfMap::new(Box::new(ArrayMap::new(&meta)?), meta.clone()));
    let other = Arc::new(BpfMap::new(Box::new(ArrayMap::new(&meta)?), meta));
    let offset = if src == BPF_PSEUDO_MAP_VALUE { 3 } else { 0 };
    let address = |map: &Arc<BpfMap>| -> Result<u64, SystemError> {
        if src == BPF_PSEUDO_MAP_VALUE {
            Ok(map.direct_value_ptr(offset)? as u64)
        } else {
            Ok(Arc::as_ptr(map) as u64)
        }
    };
    let first = address(&map)?;
    let second = address(&other)?;
    let weak = Arc::downgrade(&map);
    let task = crate::process::ProcessManager::current_pcb();
    let table = File::recover_io(|| {
        FileDescriptorTable::try_new(
            FdTableState::new(),
            &crate::cgroup::memory::object_for_task(&task),
        )
    })?;
    let table = Arc::try_new(table).map_err(|_| SystemError::ENOMEM)?;
    let install = |map: Arc<BpfMap>| -> Result<i32, SystemError> {
        let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
        let file = Arc::try_new(File::new_with_private_data_prepared_recovering(
            map,
            FileFlags::O_RDWR,
            crate::filesystem::vfs::FilePrivateData::BpfMapCreate,
            storage,
        )?)
        .map_err(|_| SystemError::ENOMEM)?;
        File::recover_io(|| {
            table.alloc_fd_arc(
                file.clone(),
                false,
                16,
                &crate::cgroup::memory::object_for_task(&task),
            )
        })
    };
    let fd = install(map)?;
    let other_fd = install(other)?;
    let mut insns = Vec::new();
    append_load(&mut insns, src, fd, offset);
    append_load(&mut insns, 0, 0x1234, 0x5678);
    append_load(&mut insns, src, other_fd, offset);
    // A duplicate must not acquire a second persistent map reference.
    append_load(&mut insns, src, fd, offset);
    if fail {
        // The earlier relocations have already acquired a map reference.
        append_load(&mut insns, src, -1, 0);
    }
    insns.extend_from_slice(&[rbpf::ebpf::MOV64_IMM, 0, 0, 0, 0, 0, 0, 0]);
    insns.extend_from_slice(&[rbpf::ebpf::EXIT, 0, 0, 0, 0, 0, 0, 0]);
    let meta = BpfProgMeta {
        prog_flags: 0,
        prog_type: bpf_prog_type::BPF_PROG_TYPE_SOCKET_FILTER,
        expected_attach_type: bpf_attach_type::BPF_CGROUP_INET_INGRESS,
        insns,
        license: b"GPL".to_vec(),
        kern_version: 0,
        name: String::new(),
    };
    // ID zero is reserved; this private program is never globally published.
    // VFS File retains the inode through several guards. Compare against its
    // actual baseline rather than coupling this check to those internals.
    let descriptor_refs = weak.strong_count();
    let result = BpfProgVerifier::new(BpfProg::new(meta, 0, None), &mut VerifierLog::default())
        .verify(&table);
    table.drop_fd(other_fd)?.finish_close()?;
    if fail {
        let rejected = matches!(&result, Err(SystemError::EBADF));
        // Only the descriptor may remain after verifier rollback.
        let rolled_back = weak.strong_count() == descriptor_refs;
        table.drop_fd(fd)?.finish_close()?;
        let released = weak.strong_count() == 0;
        Ok(rejected && rolled_back && released)
    } else {
        let program = result?;
        let deduplicated = weak.strong_count() == descriptor_refs + 1;
        // The backend sees ordinary loads and the original destination.
        let expected = [first, 0x5678_0000_1234, second, first];
        let relocated = program
            .insns()
            .chunks_exact(2 * rbpf::ebpf::INSN_SIZE)
            .zip(expected)
            .all(|(pair, value)| {
                pair[1] == 1
                    && pair[4..8] == (value as u32).to_le_bytes()
                    && pair[12..16] == ((value >> 32) as u32).to_le_bytes()
            });
        table.drop_fd(fd)?.finish_close()?;
        let kept_alive = weak.strong_count() == 1;
        drop(program);
        Ok(relocated && deduplicated && kept_alive && weak.strong_count() == 0)
    }
}

pub(crate) fn run_map_lifetime_selftests() -> Result<String, SystemError> {
    let mut body = String::new();
    let mut failures = 0;
    for (name, src, fail) in [
        ("map_fd_ownership", BPF_PSEUDO_MAP_FD, false),
        ("map_value_ownership", BPF_PSEUDO_MAP_VALUE, false),
        ("map_fd_rollback", BPF_PSEUDO_MAP_FD, true),
        ("map_value_rollback", BPF_PSEUDO_MAP_VALUE, true),
    ] {
        let passed = ownership_case(src, fail)?;
        failures += usize::from(!passed);
        body.push_str(&alloc::format!(
            "{name}={}\n",
            if passed { "ok" } else { "fail" }
        ));
    }
    Ok(alloc::format!(
        "status={} failures={failures}\n{body}",
        if failures == 0 { "ok" } else { "fail" }
    ))
}

/// Real preparation failures and the no-allocation ID/fd publication boundary.
/// Uses a private fd table and a normal globally unique program identity.
#[cfg(feature = "mm_selftest")]
pub(crate) fn program_birth_selftest() -> Result<bool, SystemError> {
    use super::{publish_program, util, NEXT_PROG_ID};
    use crate::libs::rbtree::PreparedNode;
    use crate::mm::oom::denial;
    use core::sync::atomic::Ordering;

    fn program(id: u32) -> BpfProg {
        BpfProg::new(
            BpfProgMeta {
                prog_flags: 0,
                prog_type: bpf_prog_type::BPF_PROG_TYPE_SOCKET_FILTER,
                expected_attach_type: bpf_attach_type::BPF_CGROUP_INET_INGRESS,
                insns: Vec::new(),
                license: Vec::new(),
                kern_version: 0,
                name: String::new(),
            },
            id,
            None,
        )
    }

    let mut passed = util::name_birth_selftest();
    let map_meta = BpfMapMeta {
        map_type: bpf_map_type::BPF_MAP_TYPE_ARRAY,
        key_size: 4,
        value_size: 8,
        max_entries: 1,
        _map_flags: 0,
        _map_name: String::new(),
    };
    let map = Arc::try_new(BpfMap::new(
        Box::try_new(ArrayMap::new(&map_meta)?).map_err(|_| SystemError::ENOMEM)?,
        map_meta,
    ))
    .map_err(|_| SystemError::ENOMEM)?;
    let mut unpublished = program(0);
    let weak_map = Arc::downgrade(&map);
    {
        let _denied = denial::Scope::enter(true);
        passed &= denial::probe_denied();
        passed &= matches!(unpublished.hold_map(map.clone()), Err(SystemError::ENOMEM));
        passed &= unpublished.maps.is_empty() && weak_map.strong_count() == 1;
        passed &= Arc::try_new(program(0)).is_err();
        passed &= PreparedNode::try_new(0u32, alloc::sync::Weak::<BpfProg>::new()).is_err();
    }
    // The same operation succeeds after denial; duplicates retain no extra Arc.
    unpublished.hold_map(map.clone())?;
    {
        let _denied = denial::Scope::enter(true);
        passed &= unpublished.hold_map(map.clone()).is_ok();
    }
    passed &= unpublished.maps.len() == 1 && weak_map.strong_count() == 2;
    drop(unpublished);
    drop(map);
    passed &= weak_map.upgrade().is_none();

    // Only the version borrowed by a helper needs a retirement allocation.
    let meta = BpfMapMeta {
        map_type: bpf_map_type::BPF_MAP_TYPE_HASH,
        key_size: 1,
        value_size: 1,
        max_entries: 1,
        _map_flags: 0,
        _map_name: String::new(),
    };
    let hash = crate::bpf::map::hash_map::BpfHashMap::new(&meta)?;
    let map = BpfMap::new(Box::try_new(hash).map_err(|_| SystemError::ENOMEM)?, meta);
    map.inner_map().lock().update_elem(&[1], &[2], 0)?;
    {
        let _reader = crate::rcu::rcu_read_lock();
        let _denied = denial::Scope::enter(true);
        passed &= crate::bpf::helper::map_lookup_elem(&map, &[1])?.is_some();
        let mut hash = map.inner_map().lock();
        passed &= hash.delete_elem(&[1]) == Err(SystemError::ENOMEM);
        passed &= hash.lookup_and_delete_elem(&[1], &mut [0]) == Err(SystemError::ENOMEM);
        passed &= hash.lookup_elem(&[1])? == Some(&[2][..]);
    }
    map.inner_map().lock().update_elem(&[1], &[3], 0)?;
    {
        let _denied = denial::Scope::enter(true);
        let mut hash = map.inner_map().lock();
        passed &= hash.lookup_elem(&[1])? == Some(&[3][..]);
        passed &= hash.delete_elem(&[1]).is_ok();
    }

    let task = crate::process::ProcessManager::current_pcb();
    let creator = crate::cgroup::memory::object_for_task(&task);
    let table = Arc::try_new(File::recover_io(|| {
        FileDescriptorTable::try_new(FdTableState::new(), &creator)
    })?)
    .map_err(|_| SystemError::ENOMEM)?;
    let id = NEXT_PROG_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| SystemError::ENOSPC)?;
    let prog = Arc::try_new(program(id)).map_err(|_| SystemError::ENOMEM)?;
    let weak_prog = Arc::downgrade(&prog);
    let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
    let file = Arc::try_new(File::new_prepared_recovering(
        prog.clone(),
        FileFlags::O_RDWR,
        storage,
    )?)
    .map_err(|_| SystemError::ENOMEM)?;
    passed &= matches!(
        File::recover_io(|| table.reserve::<1>(0, 0, false, &creator)),
        Err(SystemError::EMFILE)
    );
    passed &= super::program_by_id(id).is_none();
    let node = PreparedNode::try_new(id, Arc::downgrade(&prog)).map_err(|_| SystemError::ENOMEM)?;
    let reservation = File::recover_io(|| table.reserve::<1>(16, 0, false, &creator))?;
    let fd = {
        let _denied = denial::Scope::enter(true);
        let fd = publish_program(node, reservation, file);
        passed &= table.get_file_by_fd(fd as i32).is_some();
        passed &= super::program_by_id(id).is_some();
        fd
    };
    drop(prog);
    let observer = super::program_by_id(id).ok_or(SystemError::ENOENT)?;
    table.drop_fd(fd as i32)?.finish_close()?;
    passed &= super::program_by_id(id).is_some();
    drop(observer);
    passed &= weak_prog.upgrade().is_none() && super::program_by_id(id).is_none();
    Ok(passed)
}
