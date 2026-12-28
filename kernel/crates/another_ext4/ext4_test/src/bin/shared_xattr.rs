//! Independent e2fsprogs seed and nojournal shared external-xattr regression.
//! Run in a disposable directory, or pass `--seed IMAGE` for guest fixtures.
#[path = "../block_file.rs"]
#[allow(dead_code)]
mod block_file;

use another_ext4::{ErrCode, Ext4, InodeMode, EXT4_ROOT_INO};
use block_file::BlockFile;
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    process::Command,
    sync::Arc,
};

fn debugfs(path: &str, command: &str) -> String {
    let out = Command::new("debugfs")
        .args(["-w", "-R", command, path])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}
fn fsck(path: &str) -> bool {
    let out = Command::new("e2fsck").args(["-fn", path]).output().unwrap();
    if !out.status.success() {
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out.status.success()
}
fn crc32c(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f63b78u32.wrapping_mul(crc & 1));
        }
    }
    crc
}
fn value(path: &str, file: &str, name: &str) -> Vec<u8> {
    let output = format!("{path}.readback");
    let _ = fs::remove_file(&output);
    debugfs(path, &format!("ea_get -f {output} /{file} {name}"));
    let bytes = fs::read(&output).unwrap();
    fs::remove_file(output).unwrap();
    bytes
}
fn read_at(path: &str, offset: u64, length: usize) -> Vec<u8> {
    let mut image = fs::File::open(path).unwrap();
    let mut bytes = vec![0; length];
    image.seek(SeekFrom::Start(offset)).unwrap();
    image.read_exact(&mut bytes).unwrap();
    bytes
}
fn free_blocks(path: &str) -> u32 {
    u32::from_le_bytes(read_at(path, 1024 + 12, 4).try_into().unwrap())
}
fn acl_block(path: &str, name: &str) -> u64 {
    debugfs(path, &format!("stat /{name}"))
        .lines()
        .find_map(|line| line.strip_prefix("File ACL: "))
        .unwrap()
        .parse()
        .unwrap()
}
fn refcount(path: &str, block: u64) -> u32 {
    u32::from_le_bytes(read_at(path, block * 4096 + 4, 4).try_into().unwrap())
}
fn seed(path: &str, metadata_csum: bool, single_attribute: bool) {
    let features = if metadata_csum {
        "^has_journal,^orphan_file,^metadata_csum_seed,metadata_csum"
    } else {
        "^has_journal,^orphan_file,^metadata_csum_seed,^metadata_csum"
    };
    fs::File::create(path)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    assert!(Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096", "-I", "256", "-O", features, path])
        .status()
        .unwrap()
        .success());
    for name in ["a", "b", "c"] {
        debugfs(path, &format!("write /dev/null /{name}"));
    }
    let input = format!("{path}.input");
    for (name, byte) in [("user.alpha", b'a'), ("user.beta", b'b')] {
        if single_attribute && name == "user.beta" {
            continue;
        }
        fs::write(&input, vec![byte; 1000]).unwrap();
        debugfs(path, &format!("ea_set -f {input} /a {name}"));
    }
    fs::remove_file(input).unwrap();
    let stat = debugfs(path, "stat /a");
    let block: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("File ACL: "))
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(block, 0);
    // debugfs updates inode checksums, block accounting and pointers. No
    // library code under test creates or encodes any seed xattr entry.
    for name in ["b", "c"] {
        debugfs(path, &format!("sif /{name} file_acl {block}"));
        debugfs(path, &format!("sif /{name} blocks 8"));
    }
    // debugfs does not deduplicate blocks. The only raw edits implement the
    // documented shared-block reference count and Linux's xattr CRC32C.
    let mut image = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut uuid = [0; 16];
    image.seek(SeekFrom::Start(1024 + 0x68)).unwrap();
    image.read_exact(&mut uuid).unwrap();
    let mut bytes = [0; 4096];
    image.seek(SeekFrom::Start(block * 4096)).unwrap();
    image.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes[..4], &0xea020000u32.to_le_bytes());
    assert_eq!(&bytes[4..8], &1u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&3u32.to_le_bytes());
    bytes[16..20].fill(0);
    let checksum = crc32c(crc32c(crc32c(!0, &uuid), &block.to_le_bytes()), &bytes);
    if metadata_csum {
        bytes[16..20].copy_from_slice(&checksum.to_le_bytes());
    }
    image.seek(SeekFrom::Start(block * 4096)).unwrap();
    image.write_all(&bytes).unwrap();
    image.sync_all().unwrap();
    drop(image);
    assert!(fsck(path), "independent shared seed must be e2fsck clean");
    for file in ["a", "b", "c"] {
        assert_eq!(value(path, file, "user.alpha"), vec![b'a'; 1000]);
        if !single_attribute {
            assert_eq!(value(path, file, "user.beta"), vec![b'b'; 1000]);
        }
    }
    // An independent writer must also accept and correctly split this seed.
    let oracle = format!("{path}.oracle");
    fs::copy(path, &oracle).unwrap();
    debugfs(&oracle, "ea_set /a user.alpha oracle");
    assert_eq!(value(&oracle, "a", "user.alpha"), b"oracle");
    for peer in ["b", "c"] {
        assert_eq!(value(&oracle, peer, "user.alpha"), vec![b'a'; 1000]);
    }
    assert_ne!(acl_block(&oracle, "a"), block);
    assert_eq!(refcount(&oracle, block), 2);
    assert!(fsck(&oracle));
    fs::remove_file(oracle).unwrap();
    println!(
        "seed {path}: three inodes, shared block {block}, refcount=3, metadata_csum={metadata_csum}; e2fsck clean"
    );
}
fn get(fs: &Ext4, inode: u32, name: &[u8]) -> Result<Vec<u8>, ErrCode> {
    let size = fs.getxattr(inode, name, &mut []).map_err(|e| e.code())?;
    let mut out = vec![0; size];
    fs.getxattr(inode, name, &mut out).map_err(|e| e.code())?;
    Ok(out)
}
// The library reports metadata gate contention as EAGAIN; its guest VFS
// caller retries it. Keep the same contract without requiring a kernel waker.
fn retry_contention(
    mut operation: impl FnMut() -> Result<(), another_ext4::Ext4Error>,
) -> Result<(), another_ext4::Ext4Error> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match operation() {
            Err(error)
                if error.code() == ErrCode::EAGAIN && std::time::Instant::now() < deadline =>
            {
                std::thread::yield_now()
            }
            result => return result,
        }
    }
}
/// e2fsprogs seeds both storage areas; check the resulting layout after
/// publishing an inode-only edit and again after moving it to a block.
// ext4 stores a four-byte header, short base entries and eight-byte named entries.
fn disk_acl(users: u32) -> Vec<u8> {
    let mut acl = 1u32.to_le_bytes().to_vec();
    let mut entry = |tag: u16, perm: u16, id: Option<u32>| {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        if let Some(id) = id {
            acl.extend(id.to_le_bytes());
        }
    };
    entry(1, 7, None);
    for uid in 10000..10000 + users {
        entry(2, 4, Some(uid));
    }
    entry(4, 5, None);
    entry(16, 5, None);
    entry(32, 0, None);
    acl
}

fn inherited_acl_creation(fs: &Ext4) {
    use another_ext4::{InodeCreation, InodeOwner};
    let mode = InodeMode::from_bits_retain(0o750);
    let owner = InodeOwner { uid: 0, gid: 0 };
    let packed = fs
        .create(EXT4_ROOT_INO, "packed-xattr", InodeMode::FILE | mode)
        .unwrap();
    let payload = vec![0x61; 4020];
    fs.setxattr(packed, b"user.packed", &payload).unwrap();
    let blocks = fs.getattr(packed).unwrap().blocks;
    let small = disk_acl(1);
    fs.set_acl(packed, false, Some(&small), Some(mode), 100.into())
        .unwrap();
    assert_eq!(fs.getattr(packed).unwrap().blocks, blocks);
    assert_eq!(get(fs, packed, b"user.packed").unwrap(), payload);
    assert_eq!(get(fs, packed, b"system.posix_acl_access").unwrap(), small);

    let acl = disk_acl(220);
    for (name, kind) in [
        ("fifo-acl", InodeMode::FIFO),
        ("socket-acl", InodeMode::SOCKET),
    ] {
        let mut init = InodeCreation::new(kind | mode, owner);
        init.access_acl = Some(&acl);
        let attr = fs.create_initialized(EXT4_ROOT_INO, name, init).unwrap();
        assert_eq!(get(fs, attr.ino, b"system.posix_acl_access").unwrap(), acl);
    }
    let mut init = InodeCreation::new(InodeMode::FILE | mode, owner);
    init.access_acl = Some(&acl);
    let before = fs.super_block().unwrap().free_inodes_count();
    let free_blocks = fs.super_block().unwrap().free_blocks_count();
    let (_, unlinked) = fs.tmpfile_initialized(EXT4_ROOT_INO, init).unwrap();
    fs.reclaim_inode(unlinked).unwrap();
    assert_eq!(fs.super_block().unwrap().free_blocks_count(), free_blocks);
    assert_eq!(fs.super_block().unwrap().free_inodes_count(), before);
    let (attr, _handle) = fs.tmpfile_initialized(EXT4_ROOT_INO, init).unwrap();
    assert_eq!(fs.super_block().unwrap().free_inodes_count(), before - 1);
    fs.link(attr.ino, EXT4_ROOT_INO, "linked-temp").unwrap();
    assert_eq!(get(fs, attr.ino, b"system.posix_acl_access").unwrap(), acl);
    for (name, users) in [("small-acl", 1), ("large-acl", 220), ("oversized-acl", 300)] {
        let acl = disk_acl(users);
        let create = InodeCreation {
            access_acl: Some(&acl),
            default_acl: Some(&acl),
            ..InodeCreation::new(mode, owner)
        };
        let before = fs.super_block().unwrap().free_inodes_count();
        let result = fs.mkdir_initialized(EXT4_ROOT_INO, name, create);
        if users == 300 {
            assert_eq!(result.err().unwrap().code(), ErrCode::ENOSPC);
            assert_eq!(
                fs.lookup(EXT4_ROOT_INO, name).unwrap_err().code(),
                ErrCode::ENOENT
            );
            assert_eq!(fs.super_block().unwrap().free_inodes_count(), before);
            fs.create_initialized(
                EXT4_ROOT_INO,
                name,
                InodeCreation {
                    default_acl: None,
                    mode: mode | InodeMode::FILE,
                    ..create
                },
            )
            .unwrap();
        } else {
            result.unwrap();
            let ino = fs.lookup(EXT4_ROOT_INO, name).unwrap();
            assert_eq!(get(fs, ino, b"system.posix_acl_default").unwrap(), acl);
        }
        let ino = fs.lookup(EXT4_ROOT_INO, name).unwrap();
        assert_eq!(get(fs, ino, b"system.posix_acl_access").unwrap(), acl);
    }
}

fn check_direct_acl_publication(path: &str) {
    use another_ext4::{InodeCreation, InodeOwner};
    use block_file::{CrashBlockFile, CrashDeviceOperation};

    let device = Arc::new(CrashBlockFile::new(path));
    device.set_write_through(true);
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let acl = disk_acl(220);
    let mut create = InodeCreation::new(
        InodeMode::FILE | InodeMode::from_bits_retain(0o750),
        InodeOwner { uid: 0, gid: 0 },
    );
    create.access_acl = Some(&acl);
    device.reset_operation_log();
    fs.create_initialized(EXT4_ROOT_INO, "ordered-acl", create)
        .unwrap();
    let ops = device.operations();
    fs.shutdown_writable().unwrap();
    drop(fs);

    let home = acl_block(path, "ordered-acl");
    let index = ops
        .iter()
        .position(|op| *op == CrashDeviceOperation::Write(home))
        .unwrap();
    // A prior release must be durable before block reuse, and the completed
    // xattr image must be durable before namespace publication.
    assert!(ops[..index].contains(&CrashDeviceOperation::Flush));
    assert_eq!(ops.get(index + 1), Some(&CrashDeviceOperation::Flush));
    let imap = debugfs(path, "imap /ordered-acl");
    let inode_table = imap
        .split_once("located at block ")
        .and_then(|(_, loc)| loc.split_once(','))
        .and_then(|(block, _)| block.parse().ok())
        .expect("debugfs should locate the child inode table");
    let inode_write = CrashDeviceOperation::Write(inode_table);
    assert!(!ops[..=index + 1].contains(&inode_write));
    assert!(ops[index + 2..].contains(&inode_write));
    assert!(fsck(path));
}

fn mixed_layout(metadata_csum: bool, journal: bool) {
    let mixed = format!("mixed-{metadata_csum}-{journal}.img");
    fs::File::create(&mixed).unwrap().set_len(32 << 20).unwrap();
    let features = format!(
        "^orphan_file,^metadata_csum_seed,{}metadata_csum,{}has_journal",
        if metadata_csum { "" } else { "^" },
        if journal { "" } else { "^" }
    );
    assert!(Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096", "-I", "256", "-O", &features, &mixed])
        .status()
        .unwrap()
        .success());
    debugfs(&mixed, "write /dev/null /mixed");
    debugfs(&mixed, "set_inode_field /mixed extra_isize 16");
    debugfs(&mixed, "ea_set /mixed user.local inline-value");
    assert_eq!(acl_block(&mixed, "mixed"), 0);
    let payload = format!("{mixed}.input");
    fs::write(&payload, [0x45; 1000]).unwrap();
    debugfs(&mixed, &format!("ea_set -f {payload} /mixed user.external"));
    fs::remove_file(payload).unwrap();
    assert_ne!(acl_block(&mixed, "mixed"), 0);
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(&mixed))).unwrap();
    let a = fs.lookup(EXT4_ROOT_INO, "mixed").unwrap();
    inherited_acl_creation(&fs);
    // A mode-equivalent ACL is represented by the mode alone.
    let acl_inode = fs
        .create(
            EXT4_ROOT_INO,
            "acl",
            InodeMode::FILE | InodeMode::from_bits_retain(0o600),
        )
        .unwrap();
    let mode = InodeMode::from_bits_retain(0o755);
    assert!(fs
        .set_acl(acl_inode, false, None, Some(mode), 101.into())
        .unwrap());
    assert!(!fs
        .set_acl(acl_inode, false, None, Some(mode), 102.into())
        .unwrap());
    let attr = fs.getattr(acl_inode).unwrap();
    assert_eq!(attr.ctime, 101.into());
    assert_eq!(attr.perm, mode);
    assert_eq!(
        get(&fs, acl_inode, b"system.posix_acl_access"),
        Err(ErrCode::ENODATA)
    );

    assert_eq!(fs.getattr(a).unwrap().crtime, 0.into());
    fs.setattr(
        a,
        another_ext4::SetAttr {
            crtime: Some(another_ext4::InodeTime::new(123, 456)),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs.getattr(a).unwrap().crtime,
        another_ext4::InodeTime::new(123, 456)
    );
    assert_eq!(get(&fs, a, b"user.local").unwrap(), b"inline-value");
    let size = fs.listxattr(a, &mut []).unwrap();
    let mut short = vec![0xa5; size - 1];
    assert_eq!(
        fs.listxattr(a, &mut short).unwrap_err().code(),
        ErrCode::ERANGE
    );
    assert!(short.iter().all(|&byte| byte == 0xa5));
    let mut names = vec![0; size];
    assert_eq!(fs.listxattr(a, &mut names).unwrap(), size);
    let mut names: Vec<_> = names[..size - 1].split(|&b| b == 0).collect();
    names.sort_unstable();
    assert_eq!(names, [b"user.external".as_slice(), b"user.local"]);
    assert_eq!(
        fs.setxattr_with_flags(a, b"user.local", b"new", true, false)
            .unwrap_err()
            .code(),
        ErrCode::EEXIST
    );
    fs.setxattr_with_flags(a, b"user.local", b"new", false, true)
        .unwrap();
    assert_eq!(get(&fs, a, b"user.local").unwrap(), b"new");
    assert_eq!(
        fs.setxattr(a, b"user.local", &[0x42; 4096])
            .unwrap_err()
            .code(),
        ErrCode::ENOSPC
    );
    assert_eq!(get(&fs, a, b"user.local").unwrap(), b"new");
    assert_eq!(get(&fs, a, b"user.external").unwrap(), vec![0x45; 1000]);
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert_eq!(value(&mixed, "mixed", "user.local"), b"new");
    assert!(fsck(&mixed));
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(&mixed))).unwrap();
    fs.setxattr_with_flags(a, b"user.local", &[0x42; 900], false, true)
        .unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert_eq!(value(&mixed, "mixed", "user.local"), vec![0x42; 900]);
    assert_eq!(value(&mixed, "mixed", "user.external"), vec![0x45; 1000]);
    assert!(fsck(&mixed));
    debugfs(&mixed, "ea_set /mixed user.remove small");
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(&mixed))).unwrap();
    fs.removexattr(a, b"user.remove").unwrap();
    assert_eq!(get(&fs, a, b"user.remove"), Err(ErrCode::ENODATA));
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert!(fsck(&mixed));
    if !journal {
        check_direct_acl_publication(&mixed);
    }
    fs::remove_file(mixed).unwrap();
    println!("mixed-layout metadata_csum={metadata_csum} journal={journal}: PASS");
}
fn run(metadata_csum: bool) -> usize {
    let seed_path = format!("shared-xattr-seed-{metadata_csum}.img");
    seed(&seed_path, metadata_csum, false);
    let seed_free = free_blocks(&seed_path);
    let seed_block = acl_block(&seed_path, "a");
    let seed_image = read_at(&seed_path, seed_block * 4096, 4096);
    let mut failures = 0;
    for case in [
        "set",
        "replace",
        "create",
        "remove",
        "invalid-flags",
        "oversized",
        "release",
        "concurrent",
    ] {
        let path = format!("shared-xattr-{case}-{metadata_csum}.img");
        fs::copy(&seed_path, &path).unwrap();
        let fs = Arc::new(Ext4::load_writable(Arc::new(BlockFile::new(&path))).unwrap());
        let a = fs.lookup(EXT4_ROOT_INO, "a").unwrap();
        let b = fs.lookup(EXT4_ROOT_INO, "b").unwrap();
        let c = fs.lookup(EXT4_ROOT_INO, "c").unwrap();
        let mut operation_ok = true;
        let expected_alpha = match case {
            "set" => {
                fs.setxattr(a, b"user.alpha", &vec![b'x'; 1100]).unwrap();
                Ok(vec![b'x'; 1100])
            }
            "replace" => {
                fs.setxattr_with_flags(a, b"user.alpha", &vec![b'x'; 900], false, true)
                    .unwrap();
                Ok(vec![b'x'; 900])
            }
            "create" => {
                fs.setxattr_with_flags(a, b"user.gamma", &vec![b'g'; 500], true, false)
                    .unwrap();
                Ok(vec![b'a'; 1000])
            }
            "remove" => {
                fs.removexattr(a, b"user.alpha").unwrap();
                Err(ErrCode::ENODATA)
            }
            "invalid-flags" => {
                assert_eq!(
                    fs.setxattr_with_flags(a, b"user.alpha", b"bad", true, false)
                        .unwrap_err()
                        .code(),
                    ErrCode::EEXIST
                );
                assert_eq!(
                    fs.setxattr_with_flags(a, b"user.missing", b"bad", false, true)
                        .unwrap_err()
                        .code(),
                    ErrCode::ENODATA
                );
                Ok(vec![b'a'; 1000])
            }
            "oversized" => {
                assert!(fs.setxattr(a, b"user.alpha", &vec![0; 4096]).is_err());
                Ok(vec![b'a'; 1000])
            }
            "concurrent" => {
                let barrier = Arc::new(std::sync::Barrier::new(3));
                let threads: Vec<_> = [(a, b'x'), (b, b'y')]
                    .into_iter()
                    .map(|(inode, byte)| {
                        let fs = fs.clone();
                        let barrier = barrier.clone();
                        std::thread::spawn(move || {
                            barrier.wait();
                            let value = vec![byte; 1100];
                            retry_contention(|| {
                                fs.setxattr_with_flags(inode, b"user.alpha", &value, false, true)
                            })?;
                            retry_contention(|| fs.removexattr(inode, b"user.beta"))
                        })
                    })
                    .collect();
                barrier.wait();
                for thread in threads {
                    operation_ok &= thread.join().unwrap().is_ok();
                }
                Ok(vec![b'x'; 1100])
            }
            "release" => {
                for inode in [a, b, c] {
                    let alpha = fs.removexattr(inode, b"user.alpha");
                    let beta = fs.removexattr(inode, b"user.beta");
                    if alpha.is_err() || beta.is_err() {
                        operation_ok = false;
                        eprintln!("release inode {inode}: alpha={alpha:?} beta={beta:?}");
                    }
                }
                Err(ErrCode::ENODATA)
            }
            _ => unreachable!(),
        };
        let mut good = operation_ok && get(&fs, a, b"user.alpha") == expected_alpha;
        if case != "release" && case != "concurrent" {
            good &= get(&fs, a, b"user.beta") == Ok(vec![b'b'; 1000]);
            for inode in [b, c] {
                good &= get(&fs, inode, b"user.alpha") == Ok(vec![b'a'; 1000]);
                good &= get(&fs, inode, b"user.beta") == Ok(vec![b'b'; 1000]);
                good &= get(&fs, inode, b"user.gamma") == Err(ErrCode::ENODATA);
            }
        }
        fs.shutdown_writable().unwrap();
        drop(fs);
        let remounted = Ext4::load_writable(Arc::new(BlockFile::new(&path))).unwrap();
        good &= get(&remounted, a, b"user.alpha") == expected_alpha;
        if case == "release" {
            for inode in [a, b, c] {
                good &= get(&remounted, inode, b"user.alpha") == Err(ErrCode::ENODATA);
                good &= get(&remounted, inode, b"user.beta") == Err(ErrCode::ENODATA);
                good &= remounted.getattr(inode).unwrap().blocks == 0;
            }
        } else if case == "concurrent" {
            good &= get(&remounted, b, b"user.alpha") == Ok(vec![b'y'; 1100]);
            good &= get(&remounted, c, b"user.alpha") == Ok(vec![b'a'; 1000]);
            good &= get(&remounted, c, b"user.beta") == Ok(vec![b'b'; 1000]);
            for inode in [a, b] {
                good &= get(&remounted, inode, b"user.beta") == Err(ErrCode::ENODATA);
            }
        } else {
            for inode in [b, c] {
                good &= get(&remounted, inode, b"user.alpha") == Ok(vec![b'a'; 1000]);
                good &= get(&remounted, inode, b"user.beta") == Ok(vec![b'b'; 1000]);
                good &= remounted.getattr(inode).unwrap().blocks == 8;
            }
            if case == "create" {
                good &= get(&remounted, a, b"user.gamma") == Ok(vec![b'g'; 500]);
            }
        }
        remounted.shutdown_writable().unwrap();
        drop(remounted);
        let expected_free = match case {
            "release" => seed_free + 1,
            "concurrent" => seed_free - 2,
            "invalid-flags" | "oversized" => seed_free,
            _ => seed_free - 1,
        };
        good &= free_blocks(&path) == expected_free;
        if case == "release" {
            for name in ["a", "b", "c"] {
                good &= acl_block(&path, name) == 0;
            }
        } else if case == "invalid-flags" || case == "oversized" {
            good &= acl_block(&path, "a") == seed_block;
            good &= read_at(&path, seed_block * 4096, 4096) == seed_image;
        } else {
            let new_block = acl_block(&path, "a");
            good &= new_block != seed_block && refcount(&path, new_block) == 1;
            good &= refcount(&path, seed_block) == if case == "concurrent" { 1 } else { 2 };
            good &= acl_block(&path, "c") == seed_block;
            if case == "concurrent" {
                let peer_block = acl_block(&path, "b");
                good &= peer_block != seed_block
                    && peer_block != new_block
                    && refcount(&path, peer_block) == 1;
            }
        }
        good &= fsck(&path);
        println!(
            "shared-xattr metadata_csum={metadata_csum} {case}: {}",
            if good {
                "PASS"
            } else {
                "FAIL: peer isolation or persistent structure"
            }
        );
        failures += usize::from(!good);
        fs::remove_file(&path).unwrap();
    }
    failures
}
/// Keep ownership transitions in one concrete scenario: no generic scenario
/// interpreter, production test hooks or requirements on allocator placement.
fn boundary_cases(metadata_csum: bool) {
    let seed_path = format!("shared-xattr-seed-{metadata_csum}.img");
    let path = format!("shared-xattr-lifetime-{metadata_csum}.img");
    fs::copy(&seed_path, &path).unwrap();
    let baseline_free = free_blocks(&path);
    let old_home = acl_block(&path, "a");
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(&path))).unwrap();
    let baseline_inodes = fs.super_block().unwrap().free_inodes_count();
    let a = fs.lookup(EXT4_ROOT_INO, "a").unwrap();
    let b = fs.lookup(EXT4_ROOT_INO, "b").unwrap();
    let c = fs.lookup(EXT4_ROOT_INO, "c").unwrap();

    fs.setxattr_with_flags(a, b"user.alpha", &vec![b'a'; 1000], false, true)
        .unwrap();
    assert_eq!(get(&fs, a, b"user.alpha"), Ok(vec![b'a'; 1000]));
    // A same-value update may keep the shared home or perform a safe COW.
    let same_home = acl_block(&path, "a");
    assert_eq!(
        free_blocks(&path),
        baseline_free - u32::from(same_home != old_home)
    );
    assert_eq!(
        refcount(&path, old_home),
        if same_home == old_home { 3 } else { 2 }
    );

    fs.setxattr(a, b"user.alpha", b"").unwrap();
    assert_eq!(get(&fs, a, b"user.alpha"), Ok(Vec::new()));
    let private_home = acl_block(&path, "a");
    assert_ne!(private_home, old_home);
    assert_eq!(refcount(&path, private_home), 1);
    assert_eq!(refcount(&path, old_home), 2);
    assert_eq!(free_blocks(&path), baseline_free - 1);
    fs.setxattr(a, b"user.alpha", &vec![b'p'; 1500]).unwrap();
    assert_eq!(get(&fs, a, b"user.alpha"), Ok(vec![b'p'; 1500]));
    assert_eq!(
        acl_block(&path, "a"),
        private_home,
        "private replacement must stay in place"
    );
    assert_eq!(free_blocks(&path), baseline_free - 1);
    for name in [b"user.alpha".as_slice(), b"user.beta"] {
        fs.removexattr(a, name).unwrap();
    }
    assert_eq!(fs.getattr(a).unwrap().blocks, 0);
    assert_eq!(acl_block(&path, "a"), 0);
    assert_eq!(free_blocks(&path), baseline_free);

    // First attach, then last-item removal. The old shared home must not be
    // charged to this inode after its earlier detach.
    fs.setxattr(a, b"user.gamma", &vec![b'g'; 1000]).unwrap();
    assert_eq!(fs.getattr(a).unwrap().blocks, 8);
    assert_eq!(refcount(&path, acl_block(&path, "a")), 1);
    assert_eq!(free_blocks(&path), baseline_free - 1);
    fs.removexattr(a, b"user.gamma").unwrap();
    assert_eq!(fs.getattr(a).unwrap().blocks, 0);
    assert_eq!(free_blocks(&path), baseline_free);
    for peer in [b, c] {
        assert_eq!(get(&fs, peer, b"user.alpha"), Ok(vec![b'a'; 1000]));
        assert_eq!(get(&fs, peer, b"user.beta"), Ok(vec![b'b'; 1000]));
    }

    // An unlinked inode retains its xattrs until the VFS consumes the final
    // close capability. A different owner mutates while that capability lives.
    let held = fs.unlink(EXT4_ROOT_INO, "b").unwrap().unwrap();
    assert_eq!(held.inode_id(), b);
    assert_eq!(get(&fs, b, b"user.alpha"), Ok(vec![b'a'; 1000]));
    fs.removexattr(c, b"user.beta").unwrap();
    assert_eq!(get(&fs, b, b"user.beta"), Ok(vec![b'b'; 1000]));
    assert_eq!(refcount(&path, old_home), 1);
    assert_eq!(free_blocks(&path), baseline_free - 1);
    fs.reclaim_inode(held).unwrap();
    assert_eq!(
        free_blocks(&path),
        baseline_free,
        "last shared reference retired exactly once"
    );
    for name in ["a", "c"] {
        let handle = fs.unlink(EXT4_ROOT_INO, name).unwrap().unwrap();
        fs.reclaim_inode(handle).unwrap();
    }
    assert_eq!(free_blocks(&path), baseline_free + 1);
    assert_eq!(
        fs.super_block().unwrap().free_inodes_count(),
        baseline_inodes + 3
    );
    let fresh = fs
        .create(EXT4_ROOT_INO, "reused", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    fs.setxattr(fresh, b"user.reused", &vec![b'r'; 1000])
        .unwrap();
    assert_eq!(get(&fs, fresh, b"user.reused"), Ok(vec![b'r'; 1000]));
    assert_eq!(fs.getattr(fresh).unwrap().blocks, 8);
    assert_eq!(free_blocks(&path), baseline_free);
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert!(fsck(&path));
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(&path))).unwrap();
    let fresh = fs.lookup(EXT4_ROOT_INO, "reused").unwrap();
    assert_eq!(get(&fs, fresh, b"user.reused"), Ok(vec![b'r'; 1000]));
    let handle = fs.unlink(EXT4_ROOT_INO, "reused").unwrap().unwrap();
    fs.reclaim_inode(handle).unwrap();
    assert_eq!(free_blocks(&path), baseline_free + 1);
    assert_eq!(
        fs.super_block().unwrap().free_inodes_count(),
        baseline_inodes + 3
    );
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert!(fsck(&path));
    fs::remove_file(path).unwrap();
    println!("shared-xattr metadata_csum={metadata_csum} samevalue/empty/private/firstattach/remove-last/unlink-lifetime/reuse: PASS");
}

fn timestamp_expansion(journal: bool, full: bool) {
    let path = "timestamp-expansion.img";
    seed(path, true, true);
    if journal {
        assert!(Command::new("tune2fs")
            .args(["-j", path])
            .status()
            .unwrap()
            .success());
    }
    debugfs(path, "write /dev/null /d");
    // Twelve bytes cover ctime and mtime, but leave no room for a full
    // 32-byte extension alongside this attribute.
    let packed = "p".repeat(80);
    debugfs(path, "write /dev/null /fit");
    debugfs(path, "sif /fit extra_isize 12");
    debugfs(path, &format!("ea_set /fit user.fixture {packed}"));
    assert_eq!(acl_block(path, "fit"), 0);
    // The attribute leaves exactly twelve bytes for ctime and mtime.
    let tight = "t".repeat(84);
    debugfs(path, "write /dev/null /tight");
    debugfs(path, "sif /tight extra_isize 4");
    debugfs(path, &format!("ea_set /tight user.fixture {tight}"));
    assert_eq!(acl_block(path, "tight"), 0);
    debugfs(path, "symlink /link d");
    let fixture = "a".repeat(88);
    let shared = acl_block(path, "a");
    // Attach the shared block after seeding the short inode body. debugfs
    // would otherwise unshare it while adding the inline fixture.
    debugfs(path, "sif /a file_acl 0");
    debugfs(path, "sif /a blocks 0");
    for name in ["a", "d", "link"] {
        debugfs(path, &format!("sif /{name} extra_isize 4"));
        debugfs(path, &format!("ea_set /{name} user.fixture {fixture}"));
    }
    assert_eq!(acl_block(path, "a"), 0);
    assert_eq!(acl_block(path, "d"), 0);
    debugfs(path, &format!("sif /a file_acl {shared}"));
    debugfs(path, "sif /a blocks 8");
    if full {
        debugfs(path, "write /dev/null /fill");
        debugfs(
            path,
            &format!("fallocate /fill 0 {}", free_blocks(path) - 1),
        );
        assert_eq!(free_blocks(path), 0);
    }
    assert!(fsck(path));
    let time = another_ext4::InodeTime::new(if full { 123 } else { 2_147_483_648 }, 987_654_321);
    let attr = another_ext4::SetAttr {
        mtime: Some(time),
        ..Default::default()
    };
    // Neither a representable extended mtime nor a whole second in the
    // base word should require a new block or detach a shared one.
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let fit = fs.lookup(EXT4_ROOT_INO, "fit").unwrap();
    fs.setattr(fit, attr).unwrap();
    let narrow = fs.lookup(EXT4_ROOT_INO, "tight").unwrap();
    fs.setattr(narrow, attr).unwrap();
    let a = fs.lookup(EXT4_ROOT_INO, "a").unwrap();
    fs.commit_inode_metadata(a, None, None, Some(123.into()), None)
        .unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert_eq!(acl_block(path, "fit"), 0);
    assert_eq!(acl_block(path, "a"), shared);
    assert_eq!(value(path, "fit", "user.fixture"), packed.as_bytes());
    assert_eq!(acl_block(path, "tight"), 0);
    assert_eq!(value(path, "tight", "user.fixture"), tight.as_bytes());
    if !full {
        // A device error must never be treated as a lack of layout space.
        let device = Arc::new(block_file::CrashBlockFile::new(path));
        let fs = Ext4::load_writable(device.clone()).unwrap();
        let id = fs.lookup(EXT4_ROOT_INO, "a").unwrap();
        device.reset_operation_log();
        device.arm_io_error_at(0);
        assert_eq!(fs.setattr(id, attr).unwrap_err().code(), ErrCode::EIO);
        device.crash();
    }
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let a = fs.lookup(EXT4_ROOT_INO, "a").unwrap();
    let d = fs.lookup(EXT4_ROOT_INO, "d").unwrap();
    assert_eq!(fs.getattr(fit).unwrap().mtime, time);
    assert_eq!(fs.getattr(narrow).unwrap().mtime, time);
    assert_eq!(fs.getattr(a).unwrap().mtime, 123.into());
    let link = fs.lookup(EXT4_ROOT_INO, "link").unwrap();
    let mut target = [0; 8];
    assert_eq!(fs.readlink(link, 0, &mut target).unwrap(), 1);
    fs.setattr(link, attr).unwrap();
    fs.setattr(a, attr).unwrap();
    fs.commit_inode_metadata(d, None, None, Some(time), None)
        .unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    // Moving attributes out of the inode must not change the link layout.
    target.fill(0);
    assert_eq!(fs.readlink(link, 0, &mut target).unwrap(), 1);
    assert_eq!(target[0], b'd');
    for name in ["a", "d", "link"] {
        let id = fs.lookup(EXT4_ROOT_INO, name).unwrap();
        assert_eq!(
            fs.getattr(id).unwrap().mtime,
            if full { 123.into() } else { time }
        );
        assert_eq!(get(&fs, id, b"user.fixture").unwrap(), fixture.as_bytes());
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert_eq!(refcount(path, shared), if full { 3 } else { 2 });
    for name in ["a", "b", "c"] {
        assert_eq!(value(path, name, "user.alpha"), vec![b'a'; 1000]);
    }
    for name in ["a", "d", "link"] {
        if full {
            assert_eq!(acl_block(path, name), if name == "a" { shared } else { 0 });
        } else {
            assert_ne!(acl_block(path, name), 0);
            assert_ne!(acl_block(path, name), shared);
        }
        assert_eq!(value(path, name, "user.fixture"), fixture.as_bytes());
    }
    assert!(fsck(path));
    fs::remove_file(path).unwrap();
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--seed" {
        assert!(args[3..]
            .iter()
            .all(|arg| arg == "--no-metadata-csum" || arg == "--single-attribute"));
        seed(
            &args[2],
            !args[3..].iter().any(|arg| arg == "--no-metadata-csum"),
            args[3..].iter().any(|arg| arg == "--single-attribute"),
        );
    } else {
        assert_eq!(args.len(), 1);
        for journal in [false, true] {
            timestamp_expansion(journal, false);
            timestamp_expansion(journal, true);
        }
        for csum in [true, false] {
            for journal in [false, true] {
                mixed_layout(csum, journal);
            }
        }
        let failures = run(true) + run(false);
        assert_eq!(failures, 0, "shared xattr regression failures");
        boundary_cases(true);
        boundary_cases(false);
        for journal in [false, true] {
            // Eight bytes fit ctime exactly. Four bytes require migration.
            acl_timestamp_expansion(journal, 88);
            acl_timestamp_expansion(journal, 92);
        }
    }
}

fn acl_timestamp_expansion(journal: bool, value_len: usize) {
    use another_ext4::InodeTime;
    use block_file::CrashBlockFile;
    let path = "short-acl.img";
    fs::File::create(path).unwrap().set_len(32 << 20).unwrap();
    let features = if journal {
        "^orphan_file"
    } else {
        "^orphan_file,^has_journal"
    };
    assert!(Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096", "-I", "256", "-O", features, path])
        .status()
        .unwrap()
        .success());
    let fixture = "v".repeat(value_len);
    for file in ["mode", "acl", "chmod", "remove"] {
        debugfs(path, &format!("write /dev/null /{file}"));
        debugfs(path, &format!("sif /{file} extra_isize 4"));
        debugfs(path, &format!("ea_set /{file} user.fixture {fixture}"));
        assert_eq!(acl_block(path, file), 0);
    }
    let device = Arc::new(CrashBlockFile::new(path));
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let mode = InodeMode::from_bits_retain(0o750);
    let time = InodeTime::new(123, 987_654_321);
    let acl = disk_acl(1);
    for file in ["acl", "mode"] {
        let id = fs.lookup(EXT4_ROOT_INO, file).unwrap();
        let old = fs.getattr(id).unwrap();
        device.reset_operation_log();
        assert!(!fs.set_acl(id, false, None, Some(old.perm), time).unwrap());
        assert!(device.operations().is_empty());
        assert_eq!(fs.getattr(id).unwrap().ctime, old.ctime);
        let value = (file == "acl").then_some(acl.as_slice());
        assert!(fs.set_acl(id, false, value, Some(mode), time).unwrap());
        device.reset_operation_log();
        assert!(!fs
            .set_acl(id, false, value, Some(mode), 456.into())
            .unwrap());
        assert!(device.operations().is_empty());
    }
    let key = b"system.posix_acl_access";
    let chmod = fs.lookup(EXT4_ROOT_INO, "chmod").unwrap();
    let remove = fs.lookup(EXT4_ROOT_INO, "remove").unwrap();
    for id in [chmod, remove] {
        fs.setxattr(id, key, &disk_acl(2)).unwrap();
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    // Direct must not spend the last free block on an intermediate image.
    debugfs(path, "write /dev/null /fill");
    debugfs(
        path,
        &format!("fallocate /fill 0 {}", free_blocks(path) - 2),
    );
    assert_eq!(free_blocks(path), 1);
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    fs.setattr_with_access_acl(
        chmod,
        another_ext4::SetAttr {
            mode: Some(InodeMode::FILE | mode),
            ctime: Some(time),
            ..Default::default()
        },
        Some(&acl),
    )
    .unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    // Even without space for COW, deleting the last ACL must still work.
    debugfs(path, "write /dev/null /tail");
    debugfs(path, "fallocate /tail 0 0");
    assert_eq!(free_blocks(path), 0);
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    assert!(fs.set_acl(remove, false, None, Some(mode), time).unwrap());
    fs.shutdown_writable().unwrap();
    drop(fs);
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    for file in ["acl", "mode", "chmod", "remove"] {
        let id = fs.lookup(EXT4_ROOT_INO, file).unwrap();
        let attr = fs.getattr(id).unwrap();
        let expected_time = if file == "remove" && !journal && value_len == 92 {
            123.into()
        } else {
            time
        };
        assert_eq!(attr.ctime, expected_time, "{file}");
        assert_eq!(attr.perm, mode);
        assert_eq!(get(&fs, id, b"user.fixture").unwrap(), fixture.as_bytes());
        match file {
            "acl" | "chmod" => assert_eq!(get(&fs, id, key).unwrap(), acl),
            _ => assert_eq!(get(&fs, id, key), Err(ErrCode::ENODATA)),
        }
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    assert!(fsck(path));
    fs::remove_file(path).unwrap();
}
