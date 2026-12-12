//! O_TMPFILE namespace/orphan regression on journaled and direct ext4.
//! Run from a disposable working directory.
#[path = "../block_file.rs"]
#[allow(dead_code)]
mod block_file;

use another_ext4::{ErrCode, Ext4, InodeMode, InodeOwner, EXT4_ROOT_INO};
use block_file::BlockFile;
use std::{fs::File, process::Command, sync::Arc};

fn check_mount_identity(path: &str) {
    // Copy before mounting to match the on-disk inode generations.
    let other = "tmpfile-peer.img";
    std::fs::copy(path, other).unwrap();
    let open = |name: &str| Ext4::load_writable(Arc::new(BlockFile::new(name))).unwrap();
    let a = open(path);
    let b = open(other);
    let free = |fs: &Ext4| {
        let sb = fs.super_block().unwrap();
        (sb.free_inodes_count(), sb.free_blocks_count())
    };
    let initial = free(&a);
    let unlink = |fs: &Ext4, data: &[u8]| {
        let mode = InodeMode::FILE | InodeMode::ALL_RW;
        let id = fs.create(EXT4_ROOT_INO, "held", mode).unwrap();
        fs.write(id, 0, data).unwrap();
        fs.unlink(EXT4_ROOT_INO, "held").unwrap().unwrap()
    };
    let first = unlink(&a, b"one");
    let second = unlink(&b, b"two");
    let id = first.inode_id();
    assert_eq!(id, second.inode_id());
    let before = (free(&a), free(&b));
    let (error, returned) = b.reclaim_inode(first).unwrap_err().into_parts();
    assert_eq!(error.code(), ErrCode::EINVAL);
    assert_eq!((free(&a), free(&b)), before);
    for (fs, expected) in [(&a, b"one"), (&b, b"two")] {
        let mut data = [0; 3];
        assert_eq!(fs.read(id, 0, &mut data).unwrap(), data.len());
        assert_eq!(&data, expected);
    }
    a.reclaim_inode(returned).unwrap();
    b.reclaim_inode(second).unwrap();
    for fs in [a, b] {
        assert_eq!(free(&fs), initial);
        fs.shutdown_writable().unwrap();
    }
    check_and_remove(other);
}

fn run(journal: bool) {
    let path = if journal {
        "tmpfile-journal.img"
    } else {
        "tmpfile-direct.img"
    };
    File::create(path).unwrap().set_len(32 * 1024 * 1024).unwrap();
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

    check_mount_identity(path);
    let owner = InodeOwner { uid: 123, gid: 456 };
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let initial_free = fs.super_block().unwrap().free_inodes_count();
    let (attr, reclaim) = fs
        .tmpfile_with_owner_and_attr(EXT4_ROOT_INO, InodeMode::FILE | InodeMode::ALL_RW, owner)
        .unwrap();
    assert_eq!(fs.super_block().unwrap().free_inodes_count(), initial_free - 1);
    assert_eq!(attr.links, 0);
    assert_eq!((attr.uid, attr.gid), (123, 456));
    fs.link(attr.ino, EXT4_ROOT_INO, "published").unwrap();
    let (error, _) = fs.reclaim_inode(reclaim).unwrap_err().into_parts();
    assert_eq!(error.code(), ErrCode::EINVAL);
    assert_eq!(fs.lookup(EXT4_ROOT_INO, "published").unwrap(), attr.ino);
    assert_eq!(fs.getattr(attr.ino).unwrap().links, 1);

    // Keep the reclaim handle live across the same allocation and size
    // publication steps that fallocate uses on an unlinked open file.
    let mode = InodeMode::FILE | InodeMode::ALL_RW;
    let held = fs.create(EXT4_ROOT_INO, "held", mode).unwrap();
    fs.write(held, 0, b"old").unwrap();
    let reclaim = fs.unlink(EXT4_ROOT_INO, "held").unwrap().unwrap();
    let replacement = fs.create(EXT4_ROOT_INO, "held", mode).unwrap();
    assert_ne!(held, replacement);
    fs.preallocate_range_batch(held, 4096, 4096).unwrap();
    for size in [8192, 2, 4] {
        fs.setattr(
            held,
            another_ext4::SetAttr {
                size: Some(size),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let mut data = [0xff; 4];
    assert_eq!(fs.read(held, 0, &mut data).unwrap(), data.len());
    assert_eq!(&data, b"ol\0\0");
    assert_eq!(fs.getattr(replacement).unwrap().size, 0);
    fs.reclaim_inode(reclaim).unwrap();

    let before_unpublished = fs.super_block().unwrap().free_inodes_count();
    let (unpublished, reclaim) = fs
        .tmpfile_with_owner_and_attr(EXT4_ROOT_INO, InodeMode::FILE | InodeMode::ALL_RW, owner)
        .unwrap();
    assert_eq!(unpublished.links, 0);
    fs.reclaim_inode(reclaim).unwrap();
    assert_eq!(fs.super_block().unwrap().free_inodes_count(), before_unpublished);
    fs.shutdown_writable().unwrap();
    drop(fs);

    // A successful open can outlive the process; remount recovery must find
    // its zero-link inode without a directory entry and reclaim it.
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    let (orphan, _reclaim) = fs
        .tmpfile_with_owner_and_attr(EXT4_ROOT_INO, InodeMode::FILE | InodeMode::ALL_RW, owner)
        .unwrap();
    drop(fs);  // simulate process/kernel loss before the final close
    let fs = Ext4::load_writable(Arc::new(BlockFile::new(path))).unwrap();
    assert!(fs.getattr(orphan.ino).is_err());
    fs.shutdown_writable().unwrap();
    drop(fs);

    check_and_remove(path);
}

fn check_and_remove(path: &str) {
    let check = Command::new("e2fsck").args(["-fn", path]).output().unwrap();
    assert!(
        check.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    std::fs::remove_file(path).unwrap();
}

fn main() {
    run(true);
    run(false);
    println!("O_TMPFILE journal/direct transactions passed");
}
