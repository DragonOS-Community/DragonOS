//! Focused namespace transaction regression coverage, including durable
//! validation with e2fsck. Run in a disposable working directory.
#[path = "../block_file.rs"]
#[allow(dead_code)]
mod block_file;

use another_ext4::{ErrCode, Ext4, InodeMode, InodeOwner, EXT4_ROOT_INO};
use block_file::BlockFile;
use std::{ffi::OsStr, fs::File, os::unix::ffi::OsStrExt, process::Command, sync::Arc};

fn fsck(path: &str) {
    let output = Command::new("e2fsck").args(["-fn", path]).output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// Keep the whole chain live, then race reclamation of alternating nodes.
// The metadata gate may ask a contending caller to retry with the same handle.
fn concurrent_orphan_reclaim(fs: &Ext4, directory: u32) {
    let mut workers = [Vec::new(), Vec::new()];
    for index in 0..32 {
        let name = format!("pending-{index}");
        fs.create(directory, &name, InodeMode::FILE | InodeMode::ALL_RW)
            .unwrap();
        workers[index % 2].push(fs.unlink(directory, &name).unwrap().unwrap());
    }
    let start = std::sync::Barrier::new(workers.len());
    std::thread::scope(|scope| {
        for handles in workers {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for mut handle in handles {
                    while let Err(failure) = fs.reclaim_inode(handle) {
                        let (err, returned) = failure.into_parts();
                        assert_eq!(err.code(), ErrCode::EAGAIN);
                        handle = returned;
                        std::thread::yield_now();
                    }
                }
            });
        }
    });
}

fn run(journal: bool) {
    let path = if journal {
        "namespace-journal.img"
    } else {
        "namespace-direct.img"
    };
    File::create(path)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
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
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let directory = fs
        .mkdir(EXT4_ROOT_INO, "namespace", InodeMode::ALL_RWX)
        .unwrap();
    if journal {
        concurrent_orphan_reclaim(&fs, directory);
    }
    // Long names force repeated directory block allocation, exercising the
    // append helper's single ownership of i_blocks accounting.
    for index in 0..96 {
        let name = format!("{index:03}-{}", "x".repeat(180));
        fs.create(directory, &name, InodeMode::FILE | InodeMode::ALL_RW)
            .unwrap();
    }
    let owner = InodeOwner { uid: 123, gid: 456 };
    let target = "a/".repeat(700);
    let symlink = fs
        .symlink_with_owner_and_attr(directory, "long-link", &target, owner)
        .unwrap();
    assert_eq!((symlink.uid, symlink.gid), (123, 456));
    assert_eq!(
        symlink.blocks, 8,
        "one 4 KiB target must count once in 512-byte units"
    );
    let short = fs
        .symlink_with_owner_and_attr(directory, "short-link", "abc", owner)
        .unwrap();
    assert_eq!(short.blocks, 0);
    let device = fs
        .mknod_with_owner_and_attr(
            directory,
            "device",
            InodeMode::CHARDEV | InodeMode::ALL_RW,
            259,
            1234,
            owner,
        )
        .unwrap();
    assert_eq!(device.rdev, (259, 1234));
    assert_eq!(device.blocks, 0);
    // Keep both special inodes linked for the on-disk e2fsck check below.
    for (name, kind) in [("fifo", InodeMode::FIFO), ("socket", InodeMode::SOCKET)] {
        fs.create(directory, name, kind | InodeMode::ALL_RW).unwrap();
    }

    // Failure happens after inode staging; abort must not leak an allocated
    // zero-link inode or any directory/bitmap image to disk.
    let error = fs
        .create(
            directory,
            &"z".repeat(256),
            InodeMode::FILE | InodeMode::ALL_RW,
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrCode::ENAMETOOLONG);
    assert!(fs.lookup(directory, &"z".repeat(256)).is_err());

    let file = fs
        .create(directory, "xattrs", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    fs.setxattr(file, b"user.payload", &vec![0x31; 1000])
        .unwrap();
    fs.setxattr(file, b"user.payload", &vec![0x32; 1700])
        .unwrap();
    assert_eq!(get_value(&fs, file, b"user.payload"), vec![0x32; 1700]);
    fs.setxattr(file, b"user.other", b"retained").unwrap();
    fs.removexattr(file, b"user.payload").unwrap();
    assert_eq!(get_value(&fs, file, b"user.other"), b"retained");
    check_binary_xattrs(&fs, file, false);
    // Allocation after xattr creation must retain the external xattr block
    // in i_blocks, including the direct backend's extent-count recomputation.
    assert_eq!(fs.write(file, 0, b"payload").unwrap(), 7);
    assert_eq!(fs.getattr(file).unwrap().blocks, 16);
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(path);

    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let mut bytes = vec![0; target.len()];
    assert_eq!(
        fs.readlink(symlink.ino, 0, &mut bytes).unwrap(),
        target.len()
    );
    assert_eq!(bytes, target.as_bytes());
    assert_eq!(fs.getattr(device.ino).unwrap().rdev, (259, 1234));
    assert_eq!(get_value(&fs, file, b"user.other"), b"retained");
    check_binary_xattrs(&fs, file, true);
    fs.removexattr(file, b"user.other").unwrap();
    assert_eq!(fs.getattr(file).unwrap().blocks, 8);
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(path);
    std::fs::remove_file(path).unwrap();
    println!(
        "namespace transactions {} passed",
        if journal { "journal" } else { "nojournal" }
    );
}

fn crash_matrix() {
    use block_file::{CrashBlockFile, SimulatedPowerLoss};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    const SEED: &str = "namespace-crash-seed.img";
    const WORK: &str = "namespace-crash-work.img";
    File::create(SEED)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    assert!(Command::new("mkfs.ext4")
        .args([
            "-q",
            "-F",
            "-b",
            "4096",
            "-I",
            "256",
            "-O",
            "^orphan_file",
            SEED
        ])
        .status()
        .unwrap()
        .success());
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(SEED))).unwrap();
    let a = fs.mkdir(EXT4_ROOT_INO, "a", InodeMode::ALL_RWX).unwrap();
    let b = fs.mkdir(EXT4_ROOT_INO, "b", InodeMode::ALL_RWX).unwrap();
    let left = fs.mkdir(a, "entry", InodeMode::ALL_RWX).unwrap();
    let right = fs
        .create(b, "entry", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    // One shared seed covers first-block allocation, replacement and removal.
    // Unrelated binary names must survive every interruption unchanged.
    const KEY: &[u8] = b"user.\x80";
    const OLD: &[u8] = b"old-value";
    const NEW: &[u8] = b"new-value-with-a-different-padded-size";
    let xattr_file = fs
        .create(a, "xattrs", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    let create_file = fs
        .create(a, "empty-xattrs", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    fs.setxattr(xattr_file, b"user.\xff", b"retained-ff")
        .unwrap();
    fs.setxattr(xattr_file, b"user.\xfe", b"retained-fe")
        .unwrap();
    fs.setxattr(xattr_file, KEY, OLD).unwrap();
    assert_eq!(fs.getattr(xattr_file).unwrap().blocks, 8);
    assert_eq!(fs.getattr(create_file).unwrap().blocks, 0);
    fs.shutdown_writable().unwrap();
    drop(fs);
    let perform = |fs: &Ext4, case| match case {
        0 => {
            fs.mkdir(a, "new", InodeMode::ALL_RWX).unwrap();
        }
        1 => {
            fs.symlink_with_owner_and_attr(
                a,
                "new",
                &"target/".repeat(100),
                InodeOwner { uid: 0, gid: 0 },
            )
            .unwrap();
        }
        2 => {
            fs.rename_exchange(a, "entry", b, "entry").unwrap();
        }
        3 => {
            fs.setxattr_with_flags(create_file, KEY, NEW, true, false)
                .unwrap();
        }
        4 => {
            fs.setxattr_with_flags(xattr_file, KEY, NEW, false, true)
                .unwrap();
        }
        5 => {
            fs.removexattr(xattr_file, KEY).unwrap();
        }
        _ => unreachable!(),
    };
    let case_names = [
        "mkdir",
        "symlink",
        "rename-exchange",
        "xattr-create",
        "xattr-replace",
        "xattr-remove",
    ];
    for write_through in [false, true] {
        for (case, case_name) in case_names.iter().enumerate() {
            std::fs::copy(SEED, WORK).unwrap();
            let device = Arc::new(CrashBlockFile::new(WORK));
            let fs = Ext4::load_writable(device.clone()).unwrap();
            device.set_write_through(write_through);
            device.reset_operation_log();
            perform(&fs, case);
            let points = device.operations().len();
            drop(fs);
            drop(device);
            for point in 0..points {
                std::fs::copy(SEED, WORK).unwrap();
                let device = Arc::new(CrashBlockFile::new(WORK));
                let fs = Ext4::load_writable(device.clone()).unwrap();
                device.set_write_through(write_through);
                device.reset_operation_log();
                device.arm_power_loss_at(point);
                // Namespace operations own no delayed-allocation linear lease;
                // unwinding only discards private images and releases guards.
                let hook = std::panic::take_hook();
                std::panic::set_hook(Box::new(|_| {}));
                let result = catch_unwind(AssertUnwindSafe(|| perform(&fs, case)));
                std::panic::set_hook(hook);
                let payload = result.expect_err("did not reach armed persistence point");
                assert!(payload.downcast_ref::<SimulatedPowerLoss>().is_some());
                device.crash();
                drop(fs);
                drop(device);
                let recovered = Ext4::load_writable(Arc::new(BlockFile::new(WORK))).unwrap();
                if case == 2 {
                    let x = recovered.lookup(a, "entry").unwrap();
                    let y = recovered.lookup(b, "entry").unwrap();
                    assert!(
                        (x == left && y == right) || (x == right && y == left),
                        "partial exchange at {point}"
                    );
                    let moved = x == right;
                    assert_eq!(
                        recovered.lookup(left, "..").unwrap(),
                        if moved { b } else { a }
                    );
                    assert_eq!(
                        recovered.getattr(a).unwrap().links,
                        if moved { 2 } else { 3 }
                    );
                    assert_eq!(
                        recovered.getattr(b).unwrap().links,
                        if moved { 3 } else { 2 }
                    );
                } else if case >= 3 {
                    assert_eq!(
                        get_value(&recovered, xattr_file, b"user.\xff"),
                        b"retained-ff"
                    );
                    assert_eq!(
                        get_value(&recovered, xattr_file, b"user.\xfe"),
                        b"retained-fe"
                    );
                    assert_eq!(recovered.getattr(xattr_file).unwrap().blocks, 8);
                    let target_inode = if case == 3 { create_file } else { xattr_file };
                    let target = match recovered.getxattr(target_inode, KEY, &mut []) {
                        Ok(_) => Some(get_value(&recovered, target_inode, KEY)),
                        Err(error) => {
                            assert_eq!(error.code(), ErrCode::ENODATA);
                            None
                        }
                    };
                    let allowed = match case {
                        3 => target.is_none() || target.as_deref() == Some(NEW),
                        4 => target.as_deref() == Some(OLD) || target.as_deref() == Some(NEW),
                        5 => target.is_none() || target.as_deref() == Some(OLD),
                        _ => unreachable!(),
                    };
                    assert!(allowed, "partial {case_name} at point {point}: {target:?}");
                    let mut names = [0; 128];
                    let size = recovered.listxattr(target_inode, &mut names).unwrap();
                    let contains = names[..size]
                        .split(|byte| *byte == 0)
                        .any(|name| name == KEY);
                    assert_eq!(contains, target.is_some());
                    assert_eq!(
                        recovered.getattr(create_file).unwrap().blocks,
                        if case == 3 && target.is_some() { 8 } else { 0 }
                    );
                    if case == 3 {
                        assert_eq!(get_value(&recovered, xattr_file, KEY), OLD);
                    } else {
                        assert_eq!(
                            recovered
                                .getxattr(create_file, KEY, &mut [])
                                .unwrap_err()
                                .code(),
                            ErrCode::ENODATA
                        );
                    }
                } else {
                    match recovered.lookup(a, "new") {
                        Err(error) => assert_eq!(error.code(), ErrCode::ENOENT),
                        Ok(inode) if case == 0 => {
                            assert_eq!(recovered.lookup(inode, ".").unwrap(), inode);
                            assert_eq!(recovered.lookup(inode, "..").unwrap(), a);
                        }
                        Ok(inode) => {
                            let expected = "target/".repeat(100);
                            let mut bytes = vec![0; expected.len()];
                            assert_eq!(
                                recovered.readlink(inode, 0, &mut bytes).unwrap(),
                                bytes.len()
                            );
                            assert_eq!(bytes, expected.as_bytes());
                        }
                    }
                }
                recovered.shutdown_writable().unwrap();
                drop(recovered);
                fsck(WORK);
            }
            println!(
                "namespace crash {case_name} write_through={write_through}: {points} points passed"
            );
        }
    }
    std::fs::remove_file(SEED).unwrap();
    std::fs::remove_file(WORK).unwrap();
}

fn main() {
    if std::env::args().any(|arg| arg == "--gnu-interop-only") {
        gnu_namespace_interop();
        return;
    }
    if std::env::args().any(|arg| arg == "--crash-only") {
        crash_matrix();
        return;
    }
    run(true);
    run(false);
    crash_matrix();
    gnu_namespace_interop();
}

fn get_value(fs: &Ext4, inode: u32, name: &[u8]) -> Vec<u8> {
    let mut value = vec![0; fs.getxattr(inode, name, &mut []).unwrap()];
    let count = fs.getxattr(inode, name, &mut value).unwrap();
    assert_eq!(count, value.len());
    value
}

/// Exercise the real direct/journal storage and remount path using raw bytes,
/// including output atomicity and failed replacement accounting.
fn check_binary_xattrs(fs: &Ext4, inode: u32, remounted: bool) {
    const NAMES: [&[u8]; 3] = [b"user.\xff", b"user.\xfe", b"user.\xef\xbf\xbd"];
    if !remounted {
        for (index, name) in NAMES.iter().enumerate() {
            fs.setxattr(inode, name, &[index as u8; 7]).unwrap();
        }
        fs.setxattr(inode, b"user.empty", b"").unwrap();
    }
    for (index, name) in NAMES.iter().enumerate() {
        assert_eq!(fs.getxattr(inode, name, &mut []).unwrap(), 7);
        let mut short = [0xa5; 6];
        assert_eq!(
            fs.getxattr(inode, name, &mut short).unwrap_err().code(),
            ErrCode::ERANGE
        );
        assert_eq!(short, [0xa5; 6]);
        let mut output = [0xa5; 9];
        assert_eq!(fs.getxattr(inode, name, &mut output).unwrap(), 7);
        assert_eq!(&output[..7], &[index as u8; 7]);
        assert_eq!(&output[7..], &[0xa5; 2]);
    }
    assert_eq!(fs.getxattr(inode, b"user.empty", &mut []).unwrap(), 0);
    let size = fs.listxattr(inode, &mut []).unwrap();
    let mut short = vec![0xa5; size - 1];
    assert_eq!(
        fs.listxattr(inode, &mut short).unwrap_err().code(),
        ErrCode::ERANGE
    );
    assert!(short.iter().all(|byte| *byte == 0xa5));
    let mut list = vec![0xa5; size + 3];
    assert_eq!(fs.listxattr(inode, &mut list).unwrap(), size);
    assert_eq!(&list[size..], &[0xa5; 3]);
    let listed: Vec<&[u8]> = list[..size]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .collect();
    for name in NAMES {
        assert!(listed.contains(&name));
    }
    let blocks = fs.getattr(inode).unwrap().blocks;
    assert_eq!(
        fs.setxattr(inode, NAMES[0], &[0; 4096]).unwrap_err().code(),
        ErrCode::ENOSPC
    );
    assert_eq!(get_value(fs, inode, NAMES[0]), [0; 7]);
    assert_eq!(fs.getattr(inode).unwrap().blocks, blocks);
    assert_eq!(
        fs.setxattr_with_flags(inode, NAMES[0], b"bad", true, false)
            .unwrap_err()
            .code(),
        ErrCode::EEXIST
    );
    assert_eq!(
        fs.setxattr_with_flags(inode, b"user.missing", b"bad", false, true)
            .unwrap_err()
            .code(),
        ErrCode::ENODATA
    );
    assert_eq!(
        fs.setxattr(inode, b"system.unknown", b"bad")
            .unwrap_err()
            .code(),
        ErrCode::ENOTSUP
    );
    if remounted {
        fs.removexattr(inode, b"user.empty").unwrap();
        for name in NAMES {
            fs.removexattr(inode, name).unwrap();
        }
    }
}

/// e2fsprogs provides the independent namespace-to-disk-index oracle. A local
/// create/get round trip alone cannot detect mutually wrong encode/decode maps.
fn gnu_namespace_interop() {
    const ORIGINAL: &[u8] = &[0x31; 300];
    const REPLACED: &[u8] = b"gnu-replaced-by-library";
    const CREATED: &[u8] = b"gnu-created-by-library";
    const SYSTEM: &[u8] = &[0x53; 320];
    const READBACK: &str = "gnu-namespace-readback.out";
    const INPUT: &str = "gnu-namespace-input.bin";
    for journal in [true, false] {
        let path = if journal {
            "gnu-namespace-journal.img"
        } else {
            "gnu-namespace-direct.img"
        };
        File::create(path)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        let features = if journal {
            "^orphan_file"
        } else {
            "^orphan_file,^has_journal"
        };
        // This library supports 256-byte inodes. Both seeded values exceed
        // their entire inode-body capacity, forcing external xattr storage.
        assert!(Command::new("mkfs.ext4")
            .args(["-q", "-F", "-b", "4096", "-I", "256", "-O", features, path])
            .status()
            .unwrap()
            .success());
        let debugfs = |command: &[u8]| {
            let output = Command::new("debugfs")
                .args(["-w", "-R"])
                .arg(OsStr::from_bytes(command))
                .arg(path)
                .output()
                .unwrap();
            assert!(output.status.success(), "debugfs failed: {output:?}");
        };
        let read_external = |name: &[u8], expected: &[u8]| {
            if std::path::Path::new(READBACK).exists() {
                std::fs::remove_file(READBACK).unwrap();
            }
            let mut command = format!("ea_get -f {READBACK} /gnu-file ").into_bytes();
            command.extend_from_slice(name);
            debugfs(&command);
            // debugfs can return exit status zero for a failed command. Only
            // newly created, byte-exact output is evidence that the key exists.
            assert_eq!(std::fs::read(READBACK).unwrap(), expected);
            std::fs::remove_file(READBACK).unwrap();
        };
        debugfs(b"write /dev/null /gnu-file");
        for (name, value) in [
            (b"gnu.\xff".as_slice(), ORIGINAL),
            (b"system.keep".as_slice(), SYSTEM),
        ] {
            std::fs::write(INPUT, value).unwrap();
            let mut command = format!("ea_set -f {INPUT} /gnu-file ").into_bytes();
            command.extend_from_slice(name);
            debugfs(&command);
            std::fs::remove_file(INPUT).unwrap();
        }
        read_external(b"gnu.\xff", ORIGINAL);
        read_external(b"system.keep", SYSTEM);

        let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
        let inode = fs.lookup(EXT4_ROOT_INO, "gnu-file").unwrap();
        let mut original = vec![0; ORIGINAL.len()];
        assert_eq!(
            fs.getxattr(inode, b"gnu.\xff", &mut original)
                .expect("read e2fsprogs GNU index 10"),
            ORIGINAL.len()
        );
        assert_eq!(original, ORIGINAL);
        assert_eq!(
            fs.getxattr(inode, b"gnu.keep", &mut []).unwrap_err().code(),
            ErrCode::ENODATA
        );
        assert_eq!(
            fs.getxattr(inode, b"system.keep", &mut [])
                .unwrap_err()
                .code(),
            ErrCode::ENOTSUP
        );
        let mut names = [0; 64];
        let size = fs.listxattr(inode, &mut names).unwrap();
        assert_eq!(&names[..size], b"gnu.\xff\0");
        fs.setxattr_with_flags(inode, b"gnu.\xff", REPLACED, false, true)
            .unwrap();
        fs.setxattr_with_flags(inode, b"gnu.\xfe", CREATED, true, false)
            .unwrap();
        fs.shutdown_writable().unwrap();
        drop(fs);

        read_external(b"gnu.\xff", REPLACED);
        read_external(b"gnu.\xfe", CREATED);
        read_external(b"system.keep", SYSTEM);
        fsck(path);
        std::fs::remove_file(path).unwrap();
        println!("GNU namespace e2fsprogs interoperability journal={journal}: passed");
    }
}
