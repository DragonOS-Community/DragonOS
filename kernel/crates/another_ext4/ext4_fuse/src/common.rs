use another_ext4::{
    FileAttr as Ext4FileAttr, FileType as Ext4FileType, InodeTime, INODE_BLOCK_SIZE,
};
use fuser::{FileAttr, FileType, TimeOrNow};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn translate_ftype(file_type: Ext4FileType) -> FileType {
    match file_type {
        Ext4FileType::RegularFile => FileType::RegularFile,
        Ext4FileType::Directory => FileType::Directory,
        Ext4FileType::CharacterDev => FileType::CharDevice,
        Ext4FileType::BlockDev => FileType::BlockDevice,
        Ext4FileType::Fifo => FileType::NamedPipe,
        Ext4FileType::Socket => FileType::Socket,
        Ext4FileType::SymLink => FileType::Symlink,
        Ext4FileType::Unknown => FileType::RegularFile,
    }
}

pub fn translate_attr(attr: Ext4FileAttr) -> FileAttr {
    FileAttr {
        ino: attr.ino as u64,
        size: attr.size,
        blocks: attr.blocks,
        atime: system_time(attr.atime),
        mtime: system_time(attr.mtime),
        ctime: system_time(attr.ctime),
        crtime: system_time(attr.crtime),
        kind: translate_ftype(attr.ftype),
        perm: attr.perm.bits(),
        nlink: attr.links as u32,
        uid: attr.uid,
        gid: attr.gid,
        rdev: 0,
        blksize: INODE_BLOCK_SIZE as u32,
        flags: 0,
    }
}

pub fn inode_time(time: SystemTime) -> InodeTime {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(delta) => delta.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    InodeTime::new(
        nanos
            .div_euclid(1_000_000_000)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64,
        nanos.rem_euclid(1_000_000_000) as u32,
    )
}

fn system_time(time: InodeTime) -> SystemTime {
    let delta = Duration::from_secs(time.seconds().unsigned_abs());
    let base = if time.seconds() < 0 {
        UNIX_EPOCH - delta
    } else {
        UNIX_EPOCH + delta
    };
    base + Duration::from_nanos(time.nanos().into())
}

pub fn time_or_now(time: TimeOrNow, now: SystemTime) -> InodeTime {
    inode_time(match time {
        TimeOrNow::Now => now,
        TimeOrNow::SpecificTime(value) => value,
    })
}
