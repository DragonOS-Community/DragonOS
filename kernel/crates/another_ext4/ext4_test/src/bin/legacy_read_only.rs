//! Run with `cargo run --bin legacy_read_only` and e2fsprogs.
#[path = "../block_file.rs"]
#[allow(dead_code)]
mod block_file;

use another_ext4::{ErrCode, Ext4, EXT4_ROOT_INO};
use block_file::BlockFile;
use std::{fs, process::Command, sync::Arc};

fn main() {
    let dir = std::env::temp_dir().join(format!("ext4-ro-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("legacy.img");
    let source = dir.join("source");
    fs::create_dir(&source).unwrap();
    // The last slot of block zero and first of block one are both live.
    for id in 12..=33 {
        fs::write(source.join(format!("file{id}")), format!("data{id}")).unwrap();
    }
    assert!(Command::new("mke2fs")
        .args([
            "-q",
            "-t",
            "ext4",
            "-I",
            "128",
            "-b",
            "4096",
            "-O",
            "64bit,metadata_csum,^orphan_file",
            "-d"
        ])
        .arg(&source)
        .arg(&path)
        .arg("20M")
        .status()
        .unwrap()
        .success());
    assert!(Command::new("debugfs")
        .args(["-w", "-R", "ea_set /file32 user.marker boundary"])
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let device = || Arc::new(BlockFile::new(path.to_str().unwrap()));
    let mut image = fs::read(&path).unwrap();
    assert!(Ext4::load(device()).is_err());
    assert!(Ext4::load_writable(device()).is_err());
    let mut volume = Ext4::load_read_only_checked(device()).unwrap();
    assert_eq!(volume.init().unwrap_err().code(), ErrCode::EROFS);
    for id in 12..=33 {
        assert_eq!(
            volume.lookup(EXT4_ROOT_INO, &format!("file{id}")).unwrap(),
            id
        );
        let mut data = [0; 6];
        assert_eq!(volume.read(id, 0, &mut data).unwrap(), data.len());
        assert_eq!(data.as_slice(), format!("data{id}").as_bytes());
    }
    let mut value = [0; 8];
    assert_eq!(volume.getxattr(32, b"user.marker", &mut value).unwrap(), 8);
    assert_eq!(&value, b"boundary");
    assert_eq!(
        volume.write(32, 0, b"x").unwrap_err().code(),
        ErrCode::EROFS
    );
    drop(volume);
    assert_eq!(fs::read(&path).unwrap(), image);

    assert!(Command::new("debugfs")
        .args(["-w", "-R", "feature needs_recovery"])
        .arg(&path)
        .status()
        .unwrap()
        .success());
    assert_eq!(
        Ext4::load_read_only_checked(device()).err().unwrap().code(),
        ErrCode::EROFS
    );

    // Corrupt only the last record's low checksum word.
    let table = u32::from_le_bytes(image[4104..4108].try_into().unwrap()) as usize;
    image[table * 4096 + 31 * 128 + 124] ^= 1;
    fs::write(&path, image).unwrap();
    let volume = Ext4::load_read_only_checked(device()).unwrap();
    assert_eq!(volume.getattr(32).unwrap_err().code(), ErrCode::EIO);
    volume.getattr(33).unwrap();
    drop(volume);
    fs::remove_dir_all(dir).unwrap();
}
