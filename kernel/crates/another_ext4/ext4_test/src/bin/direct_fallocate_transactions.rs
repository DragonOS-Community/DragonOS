//! Disposable nojournal images: real range operations plus every write/flush
//! I/O-error boundary. Nonjournal leaks after failure are permitted; reachable
//! blocks marked free, lost neighbors and early cache publication are not.
#[path = "../block_file.rs"]
#[allow(dead_code)]
mod block_file;
use another_ext4::{Block, BlockDevice, Ext4, InodeMode, SetAttr, BLOCK_SIZE, EXT4_ROOT_INO};
use block_file::{CrashBlockFile, CrashDeviceOperation, SimulatedPowerLoss};
use std::{fs, path::Path, process::Command, sync::Arc};

fn mkfs(path: &str) {
    fs::File::create(path)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    assert!(Command::new("mkfs.ext4")
        .args([
            "-q",
            "-F",
            "-b",
            "4096",
            "-g",
            "1024",
            "-I",
            "256",
            "-O",
            "^has_journal,^orphan_file",
            path
        ])
        .status()
        .unwrap()
        .success());
}

fn allocate(fs: &Ext4, file: u32, offset: usize, len: usize) {
    let end = offset + len;
    let mut cursor = offset;
    while cursor < end {
        let next = fs
            .preallocate_range_batch(file, cursor, end - cursor)
            .unwrap()
            .next_offset;
        assert!(next > cursor && next <= end);
        cursor = next;
    }
}

fn fsck(path: &str, clean: bool) {
    let output = Command::new("e2fsck").args(["-fn", path]).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if clean {
        assert!(output.status.success(), "{text}");
    }
    assert!(matches!(output.status.code(), Some(0 | 4)), "{text}");
    // A failure may leak owned blocks or leave accounting needing repair. It
    // must never expose a reachable block as free or corrupt the COW tree.
    for line in text.lines() {
        assert!(
            !(line.contains("Block bitmap differences:") && line.contains('+')),
            "{text}"
        );
        assert!(
            !(line.contains("Multiply-claimed")
                || line.contains("multiply-claimed")
                || line.contains("invalid extent")
                || line.contains("extent tree could be")
                || line.contains("size is") && line.contains("should be")),
            "{text}"
        );
    }
}

fn assert_reachable_allocated(path: &str) {
    // Inspect the on-disk tree before mounting or repairing it. In particular,
    // e2fsck's EOF cleanup must not hide a reachable-but-free data/tree block.
    let output = Command::new("debugfs")
        .args(["-n", "-R", "blocks /fault", path])
        .output()
        .unwrap();
    assert!(output.status.success());
    let blocks = String::from_utf8(output.stdout).unwrap();
    assert!(
        !blocks.trim().is_empty(),
        "failed to inspect the live fault inode"
    );
    for number in blocks.split_whitespace() {
        let block: u64 = number.parse().unwrap();
        let output = Command::new("debugfs")
            .args(["-n", "-R", &format!("testb {block}"), path])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("Block {block} marked in use")
        );
    }
    fsck(path, false);
}

fn seed_unwritten_storage(path: &str, device: &CrashBlockFile, file: &str, logical: usize) {
    let output = Command::new("debugfs")
        .args(["-R", &format!("bmap {file} {logical}"), path])
        .output()
        .unwrap();
    assert!(output.status.success());
    let address = String::from_utf8(output.stdout).unwrap();
    let home: u64 = address.split_whitespace().next().unwrap().parse().unwrap();
    assert_ne!(home, 0, "preallocated data should have a physical block");
    assert!(
        !device
            .operations()
            .contains(&CrashDeviceOperation::Write(home)),
        "reservation wrote the unwritten data block"
    );
    // Exercise logical zeros and partial conversion with nonzero storage
    // contents, independently of the fixture's initial disk contents.
    device
        .write_block(&Block::new(home, Box::new([0xa5; BLOCK_SIZE])))
        .unwrap();
    device.flush().unwrap();
}

fn functional(path: &str) {
    mkfs(path);
    let device = Arc::new(CrashBlockFile::new(path));
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let file = fs
        .create(EXT4_ROOT_INO, "range", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    device.reset_operation_log();
    let length = 130 * BLOCK_SIZE;
    let progress = fs.preallocate_range_batch(file, 17, length).unwrap();
    assert_eq!(progress.next_offset, 17 + length);
    seed_unwritten_storage(path, &device, "/range", 65);
    assert_eq!(fs.getattr(file).unwrap().size, 0);
    assert_eq!(fs.getattr(file).unwrap().blocks, 131 * 8);
    allocate(&fs, file, 17, 130 * BLOCK_SIZE);
    assert_eq!(fs.getattr(file).unwrap().blocks, 131 * 8);
    device.reset_operation_log();
    fs.setattr(
        file,
        SetAttr {
            size: Some((131 * BLOCK_SIZE) as u64),
            ..Default::default()
        },
    )
    .unwrap();
    // Growing from an aligned EOF into unwritten extents only updates the
    // inode. The earlier allocation already established block ownership.
    assert!(matches!(
        device.operations().as_slice(),
        [CrashDeviceOperation::Write(_)]
    ));
    let mut unread = [0xff; BLOCK_SIZE];
    assert_eq!(
        fs.read(file, 65 * BLOCK_SIZE, &mut unread).unwrap(),
        BLOCK_SIZE
    );
    assert!(unread.iter().all(|byte| *byte == 0));
    fs.write(file, 65 * BLOCK_SIZE + 13, b"middle").unwrap();
    let mut contents = vec![0xff; 131 * BLOCK_SIZE];
    fs.read(file, 0, &mut contents).unwrap();
    assert!(contents[..65 * BLOCK_SIZE + 13]
        .iter()
        .all(|byte| *byte == 0));
    assert_eq!(
        &contents[65 * BLOCK_SIZE + 13..65 * BLOCK_SIZE + 19],
        b"middle"
    );
    assert!(contents[65 * BLOCK_SIZE + 19..]
        .iter()
        .all(|byte| *byte == 0));
    // Initializing block 1 can merge it back into its initialized left
    // sibling. Block 2 belongs to the same batch; block 3 follows the batch
    // and must survive leaf compaction with its unwritten mapping intact.
    let compact = fs
        .create(
            EXT4_ROOT_INO,
            "compact",
            InodeMode::FILE | InodeMode::ALL_RW,
        )
        .unwrap();
    let spacer = fs
        .create(EXT4_ROOT_INO, "spacer", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    allocate(&fs, compact, 0, 2 * BLOCK_SIZE);
    for index in 2..4 {
        allocate(&fs, spacer, (index - 2) * BLOCK_SIZE, BLOCK_SIZE);
        allocate(&fs, compact, index * BLOCK_SIZE, BLOCK_SIZE);
    }
    fs.setattr(
        compact,
        SetAttr {
            size: Some((4 * BLOCK_SIZE) as u64),
            ..Default::default()
        },
    )
    .unwrap();
    fs.write_data_only(compact, 0, &vec![1; BLOCK_SIZE])
        .unwrap();
    device.reset_operation_log();
    assert_eq!(
        fs.write_data_only(compact, BLOCK_SIZE, &vec![2; 2 * BLOCK_SIZE])
            .unwrap(),
        2 * BLOCK_SIZE
    );
    assert_eq!(
        device
            .operations()
            .iter()
            .filter(|op| **op == CrashDeviceOperation::Flush)
            .count(),
        2
    );
    let mut compacted = vec![0xff; 4 * BLOCK_SIZE];
    assert_eq!(
        fs.read(compact, 0, &mut compacted).unwrap(),
        compacted.len()
    );
    for (page, expected) in compacted.chunks(BLOCK_SIZE).zip([1, 2, 2, 0]) {
        assert!(page.iter().all(|byte| *byte == expected));
    }
    assert_eq!(fs.getattr(compact).unwrap().blocks, 32);
    // A hole ends the completed prefix even when later blocks are allocated.
    let sparse = fs
        .create(
            EXT4_ROOT_INO,
            "batch-prefix",
            InodeMode::FILE | InodeMode::ALL_RW,
        )
        .unwrap();
    allocate(&fs, sparse, 0, 3 * BLOCK_SIZE);
    allocate(&fs, sparse, 4 * BLOCK_SIZE, 3 * BLOCK_SIZE);
    let payload = vec![0xa3; 5 * BLOCK_SIZE];
    assert_eq!(
        fs.write_data_only_with_completed_end(sparse, 0, &payload, payload.len() as u64)
            .unwrap(),
        3 * BLOCK_SIZE
    );
    let offset = 4 * BLOCK_SIZE;
    let tail = &payload[..2 * BLOCK_SIZE + 13];
    let eof = offset + tail.len();
    assert_eq!(
        fs.write_data_only_with_completed_end(sparse, offset, tail, eof as u64)
            .unwrap(),
        tail.len()
    );
    assert_eq!(fs.getattr(sparse).unwrap().size, eof as u64);
    let mut sparse_data = vec![0xff; eof];
    assert_eq!(fs.read(sparse, 0, &mut sparse_data).unwrap(), eof);
    assert_eq!(&sparse_data[..3 * BLOCK_SIZE], &payload[..3 * BLOCK_SIZE]);
    assert!(sparse_data[3 * BLOCK_SIZE..offset].iter().all(|b| *b == 0));
    assert_eq!(&sparse_data[offset..], tail);
    fs.punch_block_range(file, 1, 130).unwrap();
    fs.punch_block_range(file, 1, 130).unwrap();
    // Ext4 may retain a sparse external tree after a middle removal; its
    // metadata blocks remain accounted until their last leaf is removed.
    assert!(fs.getattr(file).unwrap().blocks >= 16);
    contents.fill(0xff);
    fs.read(file, 0, &mut contents).unwrap();
    assert!(contents.iter().all(|byte| *byte == 0));
    fs.punch_block_range(file, 0, 131).unwrap();
    assert_eq!(fs.getattr(file).unwrap().blocks, 0);
    let tree = fs
        .create(EXT4_ROOT_INO, "tree", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    // More than 4 * 340 extents forces a second external level with 4K blocks.
    for logical in (0..3000).step_by(2) {
        allocate(&fs, tree, logical * BLOCK_SIZE, BLOCK_SIZE);
    }
    assert!(fs.getattr(tree).unwrap().blocks > 1500 * 8);
    fs.punch_block_range(tree, 103, 2499).unwrap();
    fs.punch_block_range(tree, 0, 3000).unwrap();
    assert_eq!(fs.getattr(tree).unwrap().blocks, 0);
    // Same-size truncate also discards KEEP_SIZE reservations. Two overlapping
    // short receipts exercise a non-head removal where adjacent inode records
    // share their containing inode-table block.
    let left = fs
        .create(EXT4_ROOT_INO, "left", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    let right = fs
        .create(EXT4_ROOT_INO, "right", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    for id in [left, right] {
        fs.write(id, 0, b"prefix").unwrap();
        allocate(&fs, id, 2 * BLOCK_SIZE, 3 * BLOCK_SIZE);
    }
    let attr = SetAttr {
        size: Some(6),
        ..Default::default()
    };
    let mut first = fs.begin_size_change(left, 6, &attr).unwrap();
    let mut second = fs.begin_size_change(right, 6, &attr).unwrap();
    fs.finish_size_change(&mut first, None).unwrap();
    fs.finish_size_change(&mut second, None).unwrap();
    drop((first, second));
    for id in [left, right] {
        assert_eq!(fs.getattr(id).unwrap().blocks, 8);
        let mut data = [0; 6];
        assert_eq!(fs.read(id, 0, &mut data).unwrap(), 6);
        assert_eq!(&data, b"prefix");
        fs.setattr(
            id,
            SetAttr {
                size: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fs.getattr(id).unwrap().blocks, 0);
    }
    let (temporary, reclaim) = fs
        .tmpfile_with_owner_and_attr(
            EXT4_ROOT_INO,
            InodeMode::FILE | InodeMode::ALL_RW,
            another_ext4::InodeOwner { uid: 0, gid: 0 },
        )
        .unwrap();
    fs.write(temporary.ino, 0, b"temporary").unwrap();
    fs.setattr(
        temporary.ino,
        SetAttr {
            size: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs.getattr(temporary.ino).unwrap().blocks, 0);
    fs.reclaim_inode(reclaim).unwrap();
    let prepared = fs
        .create(
            EXT4_ROOT_INO,
            "prepared",
            InodeMode::FILE | InodeMode::ALL_RW,
        )
        .unwrap();
    let offset = 13;
    let payload = b"buffered";
    let end = offset + payload.len();
    device.reset_operation_log();
    // A single block uses the small-range buffered preparation path.
    fs.prepare_buffered_write(prepared, offset, payload.len(), end as u64, None)
        .unwrap();
    seed_unwritten_storage(path, &device, "/prepared", 0);
    fs.setattr(
        prepared,
        SetAttr {
            size: Some(BLOCK_SIZE as u64),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs.write_data_only_with_completed_end(prepared, offset, payload, end as u64)
            .unwrap(),
        payload.len()
    );
    device.flush().unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    let stat = Command::new("debugfs")
        .args(["-R", "stat /compact", path])
        .output()
        .unwrap();
    assert!(stat.status.success());
    let output = String::from_utf8(stat.stdout).unwrap();
    let extents = output.split_once("EXTENTS:").unwrap().1;
    assert!(
        extents.contains("(0-1):") && extents.contains("(2):") && extents.contains("(3[u]):"),
        "{extents}"
    );
    fsck(path, true);
    let reopened = Ext4::load_writable(device).unwrap();
    let mut expected = [0; BLOCK_SIZE];
    expected[offset..end].copy_from_slice(payload);
    let mut actual = [0xff; BLOCK_SIZE];
    assert_eq!(reopened.read(prepared, 0, &mut actual).unwrap(), BLOCK_SIZE);
    assert_eq!(actual, expected);
    reopened.shutdown_writable().unwrap();
    println!("Direct KEEP/unwritten conversion/repeated punch/1500 fragmented extents/multilevel tree collapse: PASS");
}

fn eager_range_preparation(path: &str) {
    mkfs(path);
    let device = Arc::new(CrashBlockFile::new(path));
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let size = 8 * BLOCK_SIZE;
    for (name, offset, len, separated, flushes) in [
        ("single", 0, BLOCK_SIZE, false, 2),
        ("adjacent", 0, 2 * BLOCK_SIZE, false, 2),
        ("separated", 0, 3 * BLOCK_SIZE, true, 4),
        ("unaligned", 17, BLOCK_SIZE, false, 2),
    ] {
        let file = fs
            .create(EXT4_ROOT_INO, name, InodeMode::FILE | InodeMode::ALL_RW)
            .unwrap();
        fs.setattr(
            file,
            SetAttr {
                size: Some(size as u64),
                ..Default::default()
            },
        )
        .unwrap();
        if separated {
            allocate(&fs, file, BLOCK_SIZE, BLOCK_SIZE);
            let marker = [0x5a; BLOCK_SIZE];
            assert_eq!(
                fs.write_data_only(file, BLOCK_SIZE, &marker).unwrap(),
                BLOCK_SIZE
            );
        }
        device.reset_operation_log();
        fs.prepare_buffered_write(file, offset, len, size as u64, None)
            .unwrap();
        assert_eq!(
            device
                .operations()
                .iter()
                .filter(|op| matches!(op, CrashDeviceOperation::Flush))
                .count(),
            flushes,
            "{name}"
        );
        let covered_blocks = (offset + len).div_ceil(BLOCK_SIZE) - offset / BLOCK_SIZE;
        let attr = fs.getattr_for_stat(file).unwrap();
        assert_eq!(attr.size, size as u64);
        assert_eq!(attr.blocks, (covered_blocks * (BLOCK_SIZE / 512)) as u64);
        let mut bytes = vec![0xff; size];
        assert_eq!(fs.read(file, 0, &mut bytes).unwrap(), size);
        if separated {
            assert!(bytes[BLOCK_SIZE..2 * BLOCK_SIZE]
                .iter()
                .all(|byte| *byte == 0x5a));
            bytes[BLOCK_SIZE..2 * BLOCK_SIZE].fill(0);
        }
        assert!(bytes.iter().all(|byte| *byte == 0));
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    drop(device);
    fsck(path, true);
}

// Leave enough free blocks in total, but no contiguous 64-block run.
fn fragmented_allocation(path: &str) {
    mkfs(path);
    let fs = Ext4::load_writable(Arc::new(CrashBlockFile::new(path))).unwrap();
    let create = |name| {
        fs.create(EXT4_ROOT_INO, name, InodeMode::FILE | InodeMode::ALL_RW)
            .unwrap()
    };
    let donor = create("donor");
    let filler = create("filler");
    let target = create("target");
    let eager = create("eager");
    allocate(&fs, donor, 0, 256 * BLOCK_SIZE);

    let mut offset = 0;
    loop {
        let free = fs.super_block().unwrap().free_blocks_count();
        if free <= 24 {
            break;
        }
        let count = (free - 24).min(256) as usize;
        offset = fs
            .preallocate_range_batch(filler, offset, count * BLOCK_SIZE)
            .unwrap()
            .next_offset;
    }
    for logical in (1..255).step_by(2) {
        fs.punch_block_range(donor, logical, logical + 1).unwrap();
    }
    let progress = fs
        .preallocate_range_batch(target, 0, 64 * BLOCK_SIZE)
        .unwrap();
    assert_eq!(progress.next_offset, 64 * BLOCK_SIZE);
    assert_eq!(fs.getattr(target).unwrap().size, 0);
    assert!(fs.getattr(target).unwrap().blocks >= 64 * 8);
    let eager_len = 32 * BLOCK_SIZE;
    fs.setattr(
        eager,
        SetAttr {
            size: Some(eager_len as u64),
            ..Default::default()
        },
    )
    .unwrap();
    fs.prepare_buffered_write(eager, 0, eager_len, eager_len as u64, None)
        .unwrap();
    assert!(fs.getattr_for_stat(eager).unwrap().blocks >= 32 * 8);
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(path, true);
}

fn operation(fs: &Ext4, file: u32, kind: &str) -> Result<(), another_ext4::Ext4Error> {
    match kind {
        "batch" | "batch-in-eof" => {
            let data = vec![0x7c; 4 * BLOCK_SIZE];
            let n = fs.write_data_only_with_completed_end(file, 0, &data, data.len() as u64)?;
            assert_eq!(n, data.len());
            Ok(())
        }
        "mapped-tail" => {
            let mut data = [0; BLOCK_SIZE];
            data[..17].fill(0x51);
            data[17..132].fill(0x62);
            assert_eq!(
                fs.write_nojournal_inline_blocks(
                    file,
                    &mut [],
                    17,
                    Some(&data),
                    BLOCK_SIZE as u64 + 1,
                    Default::default()
                )
                .unwrap_err()
                .code(),
                another_ext4::ErrCode::EINVAL
            );
            fs.write_nojournal_inline_blocks(
                file,
                &mut [],
                17,
                Some(&data),
                132,
                Default::default(),
            )
        }
        "mapped-prefix" => {
            let mut data = [0x62; BLOCK_SIZE];
            data[..17].fill(0x51);
            let mut next = fs.reserve_nojournal_append_block(file, 1)?;
            let mut last = [0; BLOCK_SIZE];
            last[..13].fill(0x63);
            let result = fs.write_nojournal_inline_blocks(
                file,
                &mut [(&last, &mut next)],
                17,
                Some(&data),
                BLOCK_SIZE as u64 + 13,
                Default::default(),
            );
            if result.is_err() {
                fs.cancel_nojournal_inline_block(&mut next)?;
            }
            result
        }
        "leaf-append" => {
            let old = (16 * BLOCK_SIZE) as u64;
            let mut head = fs.reserve_nojournal_append_block(file, 16)?;
            let mut tail = fs.reserve_nojournal_append_block(file, 17)?;
            let first = [0xa1; BLOCK_SIZE];
            let mut last = [0; BLOCK_SIZE];
            last[..13].fill(0xb2);
            let result = fs.write_nojournal_inline_blocks(
                file,
                &mut [(&first, &mut head), (&last, &mut tail)],
                old,
                None,
                old + BLOCK_SIZE as u64 + 13,
                Default::default(),
            );
            if result.is_err() {
                fs.cancel_nojournal_inline_block(&mut head)?;
                fs.cancel_nojournal_inline_block(&mut tail)?;
            }
            result
        }
        "fragmented-batch" => {
            let mut data = vec![0; 4 * BLOCK_SIZE];
            for (index, page) in data.chunks_mut(BLOCK_SIZE).enumerate() {
                page.fill(0xa0 + index as u8);
            }
            let n = fs.write_data_only_with_completed_end(
                file,
                10 * BLOCK_SIZE,
                &data,
                (14 * BLOCK_SIZE) as u64,
            )?;
            assert_eq!(n, data.len());
            Ok(())
        }
        "allocate-range" => fs
            .preallocate_range_batch(file, 16 * BLOCK_SIZE, 4 * BLOCK_SIZE)
            .map(|progress| assert_eq!(progress.next_offset, 20 * BLOCK_SIZE)),
        "allocate" => fs
            .preallocate_range_batch(file, 3 * BLOCK_SIZE, BLOCK_SIZE)
            .map(|_| ()),
        "punch" => fs.punch_block_range(file, 4, 5),
        "convert" | "extend" => fs
            .write(file, 4 * BLOCK_SIZE + 17, b"converted")
            .map(|_| ()),
        "tailgrow" => fs.write(file, 123, b"converted").map(|_| ()),
        "truncate" => fs.setattr(
            file,
            SetAttr {
                size: Some((4 * BLOCK_SIZE + 17) as u64),
                ..Default::default()
            },
        ),
        _ => unreachable!(),
    }
}

fn check_fragmented_batch(mounted: &Ext4, file: u32, expected_visible: Option<bool>) {
    let mut bytes = vec![0xff; 16 * BLOCK_SIZE];
    assert_eq!(mounted.read(file, 0, &mut bytes).unwrap(), bytes.len());
    let visible = bytes[10 * BLOCK_SIZE] != 0;
    if let Some(expected) = expected_visible {
        assert_eq!(visible, expected);
    }
    for (index, page) in bytes.chunks(BLOCK_SIZE).enumerate() {
        let expected = if visible && (10..14).contains(&index) {
            0xa0 + (index - 10) as u8
        } else {
            0
        };
        assert!(
            page.iter().all(|b| *b == expected),
            "fragmented publication on page {index}"
        );
    }
    let neighbor = mounted.lookup(EXT4_ROOT_INO, "neighbor").unwrap();
    assert_eq!(mounted.read(neighbor, 0, &mut bytes).unwrap(), bytes.len());
    assert!(bytes.iter().all(|b| *b == 0x5a));
}

fn fault_matrix(base: &str, working: &str, kind: &str) {
    let mut needs_offline_repair = 0;
    mkfs(base);
    let device = Arc::new(CrashBlockFile::new(base));
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let file = fs
        .create(EXT4_ROOT_INO, "fault", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    if kind == "fragmented-batch" {
        let other = fs
            .create(
                EXT4_ROOT_INO,
                "neighbor",
                InodeMode::FILE | InodeMode::ALL_RW,
            )
            .unwrap();
        for logical in 0..16 {
            let pos = logical * BLOCK_SIZE;
            allocate(&fs, file, pos, BLOCK_SIZE);
            allocate(&fs, other, pos, BLOCK_SIZE);
        }
        fs.write(other, 0, &vec![0x5a; 16 * BLOCK_SIZE]).unwrap();
    } else if matches!(kind, "batch" | "batch-in-eof") {
        allocate(&fs, file, 0, 4 * BLOCK_SIZE);
    } else {
        for logical in (0..16).step_by(2) {
            allocate(&fs, file, logical * BLOCK_SIZE, BLOCK_SIZE);
        }
    }
    if !matches!(kind, "extend" | "batch") {
        fs.setattr(
            file,
            SetAttr {
                size: Some(
                    if matches!(kind, "tailgrow" | "mapped-tail" | "mapped-prefix") {
                        17
                    } else {
                        (16 * BLOCK_SIZE) as u64
                    },
                ),
                ..Default::default()
            },
        )
        .unwrap();
    }
    if matches!(kind, "tailgrow" | "mapped-tail" | "mapped-prefix") {
        fs.write(file, 0, &[0x51; 17]).unwrap();
    } else if !matches!(
        kind,
        "convert" | "extend" | "batch" | "batch-in-eof" | "fragmented-batch"
    ) {
        for logical in (0..16).step_by(2) {
            fs.write(file, logical * BLOCK_SIZE, &vec![0x51; BLOCK_SIZE])
                .unwrap();
        }
    }
    device.flush().unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(base, true);
    fs::copy(base, working).unwrap();
    if kind == "allocate" {
        let device = Arc::new(CrashBlockFile::without_reliable_flush(working));
        let fs = Ext4::load_writable_with_options(device.clone(), false).unwrap();
        device.reset_operation_log();
        // An existing mapping needs no persistence. A hole that requires
        // a private leaf must reject the device before writing that leaf.
        fs.preallocate_range_batch(file, 0, BLOCK_SIZE).unwrap();
        assert_eq!(
            operation(&fs, file, kind).unwrap_err().code(),
            another_ext4::ErrCode::ENOTSUP
        );
        assert!(device.operations().is_empty());
        fs.shutdown_writable().unwrap();
    }
    let device = Arc::new(CrashBlockFile::new(working));
    device.set_write_through(true);
    let fs = Ext4::load_writable(device.clone()).unwrap();
    device.reset_operation_log();
    operation(&fs, file, kind).unwrap();
    let persistence = device.operations();
    if kind == "mapped-tail" {
        assert_eq!(persistence.len(), 4);
        assert_eq!(persistence[1], CrashDeviceOperation::Flush);
        assert_eq!(persistence[3], CrashDeviceOperation::Flush);
    }
    if matches!(kind, "allocate" | "allocate-range") {
        // The private node image and its ownership share a flush before the
        // separate inode root publication and old node retirement.
        assert_eq!(
            persistence
                .iter()
                .filter(|op| **op == CrashDeviceOperation::Flush)
                .count(),
            3,
            "{persistence:?}"
        );
    }
    let root_flush = if kind == "fragmented-batch" {
        // Payload, new leaf with its ownership, inode root and retirement.
        let flushes: Vec<_> = persistence
            .iter()
            .enumerate()
            .filter_map(|(i, op)| (*op == CrashDeviceOperation::Flush).then_some(i))
            .collect();
        assert_eq!(flushes.len(), 4, "{persistence:?}");
        assert_eq!(flushes[2], flushes[1] + 2, "expected one root write");
        Some(flushes[2])
    } else {
        None
    };
    let operations = persistence.len();
    if kind == "truncate" {
        eprintln!("truncate persistence sequence: {:?}", device.operations());
    }
    device.flush().unwrap();
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(working, true);
    if kind == "fragmented-batch" {
        let mounted = Ext4::load_writable(Arc::new(CrashBlockFile::new(working))).unwrap();
        check_fragmented_batch(&mounted, file, Some(true));
        mounted.shutdown_writable().unwrap();
    }
    for (point, power_loss) in (0..operations).flat_map(|point| [(point, false), (point, true)]) {
        fs::copy(base, working).unwrap();
        if power_loss {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--crash",
                    working,
                    kind,
                    &file.to_string(),
                    &point.to_string(),
                ])
                .status()
                .unwrap();
            assert_eq!(
                status.code(),
                Some(86),
                "{kind} point {point} did not crash"
            );
        } else {
            let device = Arc::new(CrashBlockFile::new(working));
            device.set_write_through(true);
            let fs = Ext4::load_writable(device.clone()).unwrap();
            device.reset_operation_log();
            device.arm_io_error_at(point);
            assert!(
                operation(&fs, file, kind).is_err(),
                "{kind} point {point} did not fail"
            );
            device.crash();
            drop(fs);
        }
        assert_reachable_allocated(working);
        let mounted = match Ext4::load_writable(Arc::new(CrashBlockFile::new(working))) {
            Ok(mounted) => mounted,
            Err(error) if kind == "truncate"
                && format!("{error:?}") == "Ext4Error { code: EIO, message: \"Corrupt block bitmap checksum\" }" => {
                // Nojournal bitmap and descriptor homes cannot be atomically
                // persisted. Preserve the failed source, then repair only the
                // disposable working copy; never weaken the kernel check.
                let evidence = format!("{working}.cut-{point}-power-{power_loss}.img");
                fs::copy(working, &evidence).unwrap();
                let repair = Command::new("e2fsck").args(["-fy", working]).output().unwrap();
                assert!(matches!(repair.status.code(), Some(0 | 1)), "{}", String::from_utf8_lossy(&repair.stdout));
                fsck(working, true);
                needs_offline_repair += 1;
                Ext4::load_writable(Arc::new(CrashBlockFile::new(working))).unwrap()
            }
            Err(error) => panic!("{kind} point {point} power_loss={power_loss}: {error:?}"),
        };
        if kind == "truncate" {
            let size = mounted.getattr(file).unwrap().size as usize;
            assert!(size == 16 * BLOCK_SIZE || size == 4 * BLOCK_SIZE + 17);
            let mut bytes = vec![0xff; size];
            assert_eq!(mounted.read(file, 0, &mut bytes).unwrap(), size);
            for (offset, byte) in bytes.iter().enumerate() {
                let expected = if (offset / BLOCK_SIZE).is_multiple_of(2) {
                    0x51
                } else {
                    0
                };
                assert_eq!(*byte, expected, "truncate {point} lost byte {offset}");
            }
            if size < 16 * BLOCK_SIZE {
                // Recovery must clear the initialized partial EOF block too,
                // not merely retire complete blocks above it.
                mounted
                    .setattr(
                        file,
                        SetAttr {
                            size: Some((16 * BLOCK_SIZE) as u64),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                let mut tail = vec![0xff; 16 * BLOCK_SIZE - size];
                assert_eq!(mounted.read(file, size, &mut tail).unwrap(), tail.len());
                assert!(tail.iter().all(|byte| *byte == 0));
            }
            mounted.shutdown_writable().unwrap();
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if kind == "leaf-append" {
            let size = mounted.getattr(file).unwrap().size as usize;
            let old = 16 * BLOCK_SIZE;
            assert!(size == old || size == old + BLOCK_SIZE + 13);
            let mut bytes = vec![0xff; size];
            assert_eq!(mounted.read(file, 0, &mut bytes).unwrap(), size);
            for (index, page) in bytes[..old].chunks_exact(BLOCK_SIZE).enumerate() {
                let expected = if index % 2 == 0 { 0x51 } else { 0 };
                assert!(page.iter().all(|&b| b == expected));
            }
            if size != old {
                assert!(bytes[old..old + BLOCK_SIZE].iter().all(|&b| b == 0xa1));
                assert!(bytes[old + BLOCK_SIZE..].iter().all(|&b| b == 0xb2));
            }
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if matches!(kind, "tailgrow" | "mapped-tail" | "mapped-prefix") {
            let size = mounted.getattr(file).unwrap().size as usize;
            let expected = if kind == "mapped-prefix" {
                BLOCK_SIZE + 13
            } else {
                132
            };
            assert!(
                size == 17 || size == expected,
                "incorrect tail EOF {size} at {point}"
            );
            if kind == "mapped-tail" && point <= 1 {
                assert_eq!(size, 17);
            }
            let mut bytes = vec![0xff; size];
            assert_eq!(mounted.read(file, 0, &mut bytes).unwrap(), size);
            assert!(bytes[..17].iter().all(|byte| *byte == 0x51));
            if size > 17 {
                if kind == "mapped-prefix" {
                    assert!(bytes[17..BLOCK_SIZE].iter().all(|byte| *byte == 0x62));
                    assert!(bytes[BLOCK_SIZE..].iter().all(|byte| *byte == 0x63));
                } else if kind == "mapped-tail" {
                    assert!(bytes[17..].iter().all(|byte| *byte == 0x62));
                } else {
                    assert!(bytes[17..123].iter().all(|byte| *byte == 0));
                    assert_eq!(&bytes[123..], b"converted");
                }
            }
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if let Some(flush) = root_flush {
            // Before the root write, only the old leaf is reachable. After
            // the root flush, a failed retirement must retain the new data.
            let expected = if point < flush {
                Some(false)
            } else if point > flush {
                Some(true)
            } else {
                None
            };
            check_fragmented_batch(&mounted, file, expected);
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if kind == "batch-in-eof" {
            let mut data = vec![0xff; 16 * BLOCK_SIZE];
            assert_eq!(mounted.read(file, 0, &mut data).unwrap(), data.len());
            let (converted, untouched) = data.split_at(4 * BLOCK_SIZE);
            assert!(converted.iter().all(|b| *b == 0) || converted.iter().all(|b| *b == 0x7c));
            assert!(untouched.iter().all(|b| *b == 0));
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if kind == "batch" {
            let size = mounted.getattr(file).unwrap().size as usize;
            assert!(
                size == 0 || size == 4 * BLOCK_SIZE,
                "partial publication at {point}"
            );
            let mut data = vec![0; size];
            assert_eq!(mounted.read(file, 0, &mut data).unwrap(), size);
            assert!(data.iter().all(|byte| *byte == 0x7c));
            drop(mounted);
            fsck(working, false);
            continue;
        }
        if kind == "extend" {
            let size = mounted.getattr(file).unwrap().size as usize;
            assert!(
                size == 0 || size == 4 * BLOCK_SIZE + 26,
                "incorrect completed EOF {size} at {point}"
            );
            let mut bytes = vec![0xff; size];
            assert_eq!(mounted.read(file, 0, &mut bytes).unwrap(), size);
            if size != 0 {
                assert!(bytes[..4 * BLOCK_SIZE + 17].iter().all(|byte| *byte == 0));
                assert_eq!(&bytes[4 * BLOCK_SIZE + 17..], b"converted");
            }
            drop(mounted);
            fsck(working, false);
            continue;
        }
        let mut bytes = vec![0xff; 16 * BLOCK_SIZE];
        mounted.read(file, 0, &mut bytes).unwrap();
        for logical in 0..16 {
            let block = &bytes[logical * BLOCK_SIZE..(logical + 1) * BLOCK_SIZE];
            if logical == 4 && kind == "punch" {
                assert!(block.iter().all(|v| *v == 0) || block.iter().all(|v| *v == 0x51));
            } else if logical == 4 && kind == "convert" {
                assert!(block[..17].iter().all(|v| *v == 0));
                assert!(block[26..].iter().all(|v| *v == 0));
                assert!(block[17..26].iter().all(|v| *v == 0) || &block[17..26] == b"converted");
            } else {
                let expected = if kind != "convert" && logical % 2 == 0 {
                    0x51
                } else {
                    0
                };
                assert!(
                    block.iter().all(|v| *v == expected),
                    "{kind} {point} lost neighbor {logical}"
                );
            }
        }
        drop(mounted);
        fsck(working, false);
    }
    println!("Direct {kind}: {operations} write/flush boundaries x I/O-error and power-loss preserve neighbors and reachable ownership");
    println!("Direct {kind}: {needs_offline_repair} checksum-rejected cuts required offline fsck; failed source images retained");
}

fn private_test_directory() -> std::path::PathBuf {
    // A unique private directory, never an input filesystem or user image.
    let directory = std::env::temp_dir().join(format!(
        "ext4-direct-range-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&directory).unwrap();
    directory
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "--crash") {
        std::panic::set_hook(Box::new(|information| {
            if information.payload().is::<SimulatedPowerLoss>() {
                std::process::exit(86);
            }
            eprintln!("{information}");
        }));
        let device = Arc::new(CrashBlockFile::new(&args[2]));
        device.set_write_through(true);
        let fs = Ext4::load_writable(device.clone()).unwrap();
        device.reset_operation_log();
        device.arm_power_loss_at(args[5].parse().unwrap());
        operation(&fs, args[4].parse().unwrap(), &args[3]).unwrap();
        panic!("armed persistence boundary was not reached");
    }
    let directory = private_test_directory();
    let functional_image = directory.join("functional.img");
    let base = directory.join("base.img");
    let working = directory.join("working.img");
    if args.get(1).is_some_and(|arg| arg == "--matrix") {
        fault_matrix(base.to_str().unwrap(), working.to_str().unwrap(), &args[2]);
    } else {
        check_external_leaf_credits(functional_image.to_str().unwrap());
        eager_range_preparation(functional_image.to_str().unwrap());
        fragmented_allocation(functional_image.to_str().unwrap());
        functional(functional_image.to_str().unwrap());
        for kind in [
            "allocate",
            "allocate-range",
            "punch",
            "convert",
            "extend",
            "tailgrow",
            "mapped-tail",
            "mapped-prefix",
            "truncate",
            "batch",
            "batch-in-eof",
            "fragmented-batch",
            "leaf-append",
        ] {
            fault_matrix(base.to_str().unwrap(), working.to_str().unwrap(), kind);
        }
    }
    for path in [&functional_image, &base, &working] {
        assert!(Path::new(path).starts_with(&directory));
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
    if fs::read_dir(&directory).unwrap().next().is_none() {
        fs::remove_dir(directory).unwrap();
    } else {
        println!("Preserved fault evidence: {}", directory.display());
    }
}

#[test]
fn aligned_truncate_without_disk_cleanup_keeps_cache_cleanup() {
    let directory = private_test_directory();
    let image = directory.join("sparse-truncate.img");
    let path = image.to_str().unwrap();
    mkfs(path);
    let device = Arc::new(CrashBlockFile::new(path));
    let fs = Ext4::load_writable(device.clone()).unwrap();
    let retained = [0x51; BLOCK_SIZE];
    for (name, old_blocks, preallocate) in [
        ("same", 1, false),
        ("shrink", 2, false),
        ("preallocated", 1, true),
    ] {
        let file = fs
            .create(EXT4_ROOT_INO, name, InodeMode::FILE | InodeMode::ALL_RW)
            .unwrap();
        assert_eq!(fs.write(file, 0, &retained).unwrap(), BLOCK_SIZE);
        let old_size = old_blocks * BLOCK_SIZE as u64;
        fs.setattr(
            file,
            SetAttr {
                size: Some(old_size),
                ..Default::default()
            },
        )
        .unwrap();
        if preallocate {
            allocate(&fs, file, BLOCK_SIZE, BLOCK_SIZE);
        }
        let free_before = fs.super_block_for_stat().unwrap().1;
        let attrs = SetAttr {
            size: Some(BLOCK_SIZE as u64),
            ..Default::default()
        };
        device.reset_operation_log();
        let mut receipt = fs.begin_size_change(file, old_size, &attrs).unwrap();
        assert!(receipt.needs_cleanup());
        if !preallocate {
            assert!(matches!(
                device.operations().as_slice(),
                [CrashDeviceOperation::Write(_), CrashDeviceOperation::Flush]
            ));
        }
        device.reset_operation_log();
        fs.finish_size_change(&mut receipt, None).unwrap();
        assert_eq!(device.operations().is_empty(), !preallocate);
        assert_eq!(
            fs.super_block_for_stat().unwrap().1,
            free_before + u64::from(preallocate)
        );
        assert_eq!(fs.getattr(file).unwrap().size, BLOCK_SIZE as u64);
    }
    fs.shutdown_writable().unwrap();
    drop(fs);

    let fs = Ext4::load_writable(Arc::new(CrashBlockFile::new(path))).unwrap();
    for name in ["same", "shrink", "preallocated"] {
        let file = fs.lookup(EXT4_ROOT_INO, name).unwrap();
        let mut output = [0; BLOCK_SIZE];
        assert_eq!(fs.getattr(file).unwrap().size, BLOCK_SIZE as u64);
        assert_eq!(fs.read(file, 0, &mut output).unwrap(), BLOCK_SIZE);
        assert_eq!(output, retained);
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(path, true);
    fs::remove_file(image).unwrap();
    fs::remove_dir(directory).unwrap();
}

#[test]
fn external_holes_settle_shared_and_distinct_leaf_credits() {
    let directory = private_test_directory();
    let image = directory.join("holes.img");
    check_external_leaf_credits(image.to_str().unwrap());
    fs::remove_file(image).unwrap();
    fs::remove_dir(directory).unwrap();
}

fn check_external_leaf_credits(path: &str) {
    mkfs(path);
    let mount = || Ext4::load_writable(Arc::new(CrashBlockFile::new(path))).unwrap();
    let fs = mount();
    let file = fs
        .create(EXT4_ROOT_INO, "holes", InodeMode::FILE | InodeMode::ALL_RW)
        .unwrap();
    let size = 1000 * BLOCK_SIZE as u64;
    fs.setattr(
        file,
        SetAttr {
            size: Some(size),
            ..Default::default()
        },
    )
    .unwrap();
    // More extents than fit in a 4 KiB leaf. Release early slots so both
    // leaves can accept new extents even when their data blocks cannot merge.
    for i in 0..380 {
        allocate(&fs, file, 2 * i * BLOCK_SIZE, BLOCK_SIZE);
    }
    for i in 3..12 {
        fs.punch_block_range(file, 2 * i, 2 * i + 1).unwrap();
    }

    let free = fs.super_block_for_stat().unwrap().1;
    // An append reservation promises capacity, not permission to expose
    // intervening holes at writeback.
    let mut skipped = fs.reserve_nojournal_append_block(file, 1001).unwrap();
    let error = fs
        .write_nojournal_inline_blocks(
            file,
            &mut [(&[5; BLOCK_SIZE], &mut skipped)],
            size,
            None,
            size + (2 * BLOCK_SIZE) as u64,
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.code(), another_ext4::ErrCode::EINVAL);
    fs.cancel_nojournal_inline_block(&mut skipped).unwrap();
    assert_eq!(fs.getattr(file).unwrap().size, size);
    assert_eq!(fs.super_block_for_stat().unwrap().1, free);
    let logical = [1, 3, 739, 741];
    let mut reservations: Vec<_> = logical
        .iter()
        .map(|&block| fs.reserve_nojournal_inline_block(file, block).unwrap())
        .collect();
    assert_eq!(fs.super_block_for_stat().unwrap().1, free - 8);
    let data = [
        [11; BLOCK_SIZE],
        [13; BLOCK_SIZE],
        [17; BLOCK_SIZE],
        [19; BLOCK_SIZE],
    ];
    let mut pages: Vec<_> = data.iter().zip(reservations.iter_mut()).collect();
    fs.write_nojournal_inline_blocks(file, &mut pages, size, None, size, Default::default())
        .unwrap();
    assert_eq!(fs.super_block_for_stat().unwrap().1, free - 4);
    // Fill a hole inside EOF and append a partial final page in one publish.
    let old_hole = [0x61; BLOCK_SIZE];
    let mut tail = [0; BLOCK_SIZE];
    tail[..13].fill(0x62);
    let mut hole_lease = fs.reserve_nojournal_inline_block(file, 999).unwrap();
    let mut tail_lease = fs.reserve_nojournal_append_block(file, 1000).unwrap();
    fs.write_nojournal_inline_blocks(
        file,
        &mut [(&old_hole, &mut hole_lease), (&tail, &mut tail_lease)],
        size,
        None,
        size + 13,
        Default::default(),
    )
    .unwrap();
    // A later claim cannot silently skip the mapped, partially visible tail.
    let mut next = fs.reserve_nojournal_append_block(file, 1001).unwrap();
    assert_eq!(
        fs.write_nojournal_inline_blocks(
            file,
            &mut [(&old_hole, &mut next)],
            size + 13,
            None,
            size + 2 * BLOCK_SIZE as u64,
            Default::default(),
        )
        .unwrap_err()
        .code(),
        another_ext4::ErrCode::EINVAL
    );
    fs.cancel_nojournal_inline_block(&mut next).unwrap();
    // A partially visible hole at the old EOF can be supplied as a whole
    // page snapshot, preserving its leading zeros as new bytes become visible.
    let partial = 1002 * BLOCK_SIZE;
    fs.setattr(
        file,
        SetAttr {
            size: Some((partial + 17) as u64),
            ..Default::default()
        },
    )
    .unwrap();
    let mut partial_page = [0x64; BLOCK_SIZE];
    partial_page[..17].fill(0);
    let mut partial_lease = fs.reserve_nojournal_append_block(file, 1002).unwrap();
    fs.write_nojournal_inline_blocks(
        file,
        &mut [(&partial_page, &mut partial_lease)],
        (partial + 17) as u64,
        None,
        (partial + BLOCK_SIZE) as u64,
        Default::default(),
    )
    .unwrap();
    // A non-growing write can also fill a partially visible hole. Its
    // snapshot supplies zeros for both unwritten bytes and bytes beyond EOF.
    let partial_hole = 1004;
    let hole_offset = partial_hole as usize * BLOCK_SIZE;
    let hole_eof = (hole_offset + 368) as u64;
    fs.setattr(
        file,
        SetAttr {
            size: Some(hole_eof),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs.reserve_nojournal_inline_block(file, partial_hole + 1)
            .err()
            .expect("next block is outside EOF")
            .code(),
        another_ext4::ErrCode::ENOTSUP
    );
    let free = fs.super_block_for_stat().unwrap().1;
    let mut hole_snapshot = [0; BLOCK_SIZE];
    hole_snapshot[17..368].fill(0x65);
    let mut lease = fs
        .reserve_nojournal_inline_block(file, partial_hole)
        .unwrap();
    assert_eq!(fs.super_block_for_stat().unwrap().1, free - 2);
    fs.write_nojournal_inline_blocks(
        file,
        &mut [(&hole_snapshot, &mut lease)],
        hole_eof,
        None,
        hole_eof,
        Default::default(),
    )
    .unwrap();
    assert_eq!(fs.super_block_for_stat().unwrap().1, free - 1);
    assert_eq!(
        fs.reserve_nojournal_inline_block(file, partial_hole)
            .err()
            .expect("published block is already mapped")
            .code(),
        another_ext4::ErrCode::EEXIST
    );
    fs.shutdown_writable().unwrap();
    drop(fs);

    let fs = mount();
    assert_eq!(fs.getattr(file).unwrap().size, hole_eof);
    let mut restored_hole = [0xff; BLOCK_SIZE];
    assert_eq!(fs.read(file, hole_offset, &mut restored_hole).unwrap(), 368);
    assert_eq!(&restored_hole[..368], &hole_snapshot[..368]);
    fs.setattr(
        file,
        SetAttr {
            size: Some((hole_offset + BLOCK_SIZE) as u64),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs.read(file, hole_offset, &mut restored_hole).unwrap(),
        BLOCK_SIZE
    );
    assert_eq!(restored_hole, hole_snapshot);
    let mut restored = [0xff; BLOCK_SIZE];
    assert_eq!(fs.read(file, partial, &mut restored).unwrap(), BLOCK_SIZE);
    assert_eq!(restored, partial_page);
    let mut end = vec![0; BLOCK_SIZE + 13];
    assert_eq!(
        fs.read(file, 999 * BLOCK_SIZE, &mut end).unwrap(),
        end.len()
    );
    assert_eq!(&end[..BLOCK_SIZE], &old_hole);
    assert_eq!(&end[BLOCK_SIZE..], &tail[..13]);
    for (block, expected) in logical.into_iter().zip(data) {
        let mut buffer = [0; BLOCK_SIZE];
        assert_eq!(
            fs.read(file, block as usize * BLOCK_SIZE, &mut buffer)
                .unwrap(),
            BLOCK_SIZE
        );
        assert_eq!(buffer, expected);
    }
    fs.shutdown_writable().unwrap();
    drop(fs);
    fsck(path, true);
}
