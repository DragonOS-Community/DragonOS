use super::*;
use crate::flow::Slot;

#[derive(Clone, Copy)]
struct TestMap {
    kind: MapKind,
    key_size: u32,
    value_size: u32,
    readable: bool,
    writable: bool,
}

impl MapEnvironment for TestMap {
    fn map(&self, index: u32) -> Option<MapInfo> {
        (index == 0).then_some(MapInfo {
            value_size: self.value_size,
            readable: self.readable,
            writable: self.writable,
        })
    }
}

impl TraceEnvironment for TestMap {
    fn map_kind(&self, index: u32) -> Option<(MapKind, u32)> {
        (index == 0).then_some((self.kind, self.key_size))
    }

    fn helper(&self, id: u32) -> Option<Helper> {
        use Helper::*;
        Some(match id {
            1 => MapLookup,
            2 => MapUpdate,
            5 => KtimeGetNs,
            14 => GetCurrentPidTgid,
            15 => GetCurrentUidGid,
            16 => GetCurrentComm,
            25 => PerfEventOutput,
            112 => ProbeReadUser,
            114 => ProbeReadUserStr,
            131 => RingBufReserve,
            132 => RingBufSubmit,
            133 => RingBufDiscard,
            _ => return None,
        })
    }
}

const ARRAY: TestMap = TestMap {
    kind: MapKind::Array,
    key_size: 4,
    value_size: 8,
    readable: true,
    writable: true,
};

const PER_CPU_ARRAY: TestMap = TestMap {
    kind: MapKind::PerCpuArray,
    ..ARRAY
};

const EXIT: Slot = [0x95, 0, 0, 0, 0, 0, 0, 0];
const ZERO: Slot = [0xb7, 0, 0, 0, 0, 0, 0, 0];
const MAP: Slot = [0x18, 0x11, 0, 0, 0, 0, 0, 0];
const FP: Slot = [0xbf, 0xa2, 0, 0, 0, 0, 0, 0];
const KEY: Slot = [0x07, 2, 0, 0, 0xf8, 0xff, 0xff, 0xff];
const INIT: Slot = [0x7a, 10, 0xf8, 0xff, 0, 0, 0, 0];

const fn call(id: u8) -> Slot {
    [0x85, 0, 0, 0, id, 0, 0, 0]
}

fn verify(slots: &[Slot], map: &TestMap) -> Result<Stats, VerifyError> {
    analyze_trace(
        slots.as_flattened(),
        TraceContext::Tracepoint,
        true,
        map,
        4096,
    )
    .map_err(|(error, _)| error)
}

#[test]
fn context_bounds_follow_the_event_abi() {
    let mut program = [[0x79, 0x10, 16, 0, 0, 0, 0, 0], EXIT];
    assert_eq!(verify(&program, &ARRAY).unwrap().max_ctx_offset, 24);
    let probe = TraceContext::Kprobe { size: 16 };
    assert!(analyze_trace(program.as_flattened(), probe, false, &ARRAY, 0).is_err());
    program[0][2] = 0;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().kind, AccessDenied);
    assert_eq!(
        analyze_trace(program.as_flattened(), probe, false, &ARRAY, 0)
            .unwrap()
            .max_ctx_offset,
        8
    );
}

#[test]
fn lookup_refines_spilled_aliases_and_the_null_return() {
    let spill = [0x7b, 10, 0xf0, 0xff, 0, 0, 0, 0];
    let fill = [0x79, 0xa6, 0xf0, 0xff, 0, 0, 0, 0];
    let skip = [0x15, 0, 2, 0, 0, 0, 0, 0];
    let load = [0x79, 0x60, 0, 0, 0, 0, 0, 0];
    let program = [
        INIT,
        MAP,
        [0; 8],
        FP,
        KEY,
        call(1),
        spill,
        skip,
        fill,
        load,
        EXIT,
    ];
    let stats = verify(&program, &ARRAY).unwrap();
    assert_eq!(stats.stack_depth, 16);
    assert_eq!(verify(&program, &PER_CPU_ARRAY).unwrap(), stats);
    // Both failed lookups share the same return path. The saved R0 there
    // must be scalar zero, with no third spill buffer for the second edge.
    let shared = [
        INIT,
        MAP,
        [0; 8],
        FP,
        KEY,
        call(1),
        spill,
        [0x15, 0, 9, 0, 0, 0, 0, 0],
        MAP,
        [0; 8],
        FP,
        KEY,
        call(1),
        spill,
        skip,
        ZERO,
        EXIT,
        [0x79, 0xa0, 0xf0, 0xff, 0, 0, 0, 0],
        EXIT,
    ];
    analyze_trace(
        shared.as_flattened(),
        TraceContext::Tracepoint,
        true,
        &ARRAY,
        stats.peak_heap_bytes,
    )
    .unwrap();
    let write_only = TestMap {
        readable: false,
        ..ARRAY
    };
    assert_eq!(verify(&program, &write_only).unwrap_err().pc, 9);
}

#[test]
fn direct_values_use_the_resolved_offset_and_permissions() {
    let direct = [0x18, 0x21, 0, 0, 0, 0, 0, 0];
    let mut program = [
        direct,
        [0, 0, 0, 0, 4, 0, 0, 0],
        [0x62, 1, 0, 0, 0, 0, 0, 0],
        ZERO,
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().peak_heap_bytes, 0);
    assert_eq!(
        verify(&program, &PER_CPU_ARRAY).unwrap_err(),
        VerifyError {
            pc: 0,
            kind: ErrorKind::InvalidEncoding,
        }
    );
    let read_only = TestMap {
        writable: false,
        ..ARRAY
    };
    assert_eq!(verify(&program, &read_only).unwrap_err().pc, 2);
    program[2][2] = 4;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 2);
}

#[test]
fn update_reads_the_entire_value_and_clobbers_arguments() {
    let high = [0x7a, 10, 0xf0, 0xff, 0, 0, 0, 0];
    let mut program = [
        INIT,
        high,
        MAP,
        [0; 8],
        FP,
        KEY,
        [0xbf, 0xa3, 0, 0, 0, 0, 0, 0],
        [0x07, 3, 0, 0, 0xf0, 0xff, 0xff, 0xff],
        [0xb7, 4, 0, 0, 0, 0, 0, 0],
        call(2),
        ZERO,
        EXIT,
    ];
    let array = TestMap {
        value_size: 16,
        ..ARRAY
    };
    let stats = verify(&program, &array).unwrap();
    assert_eq!(stats.stack_depth, 16);
    let per_cpu = TestMap {
        kind: MapKind::PerCpuArray,
        ..array
    };
    assert_eq!(verify(&program, &per_cpu).unwrap(), stats);
    program[10] = [0xbf, 0x40, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &array).unwrap_err().pc, 10);
    program[1] = ZERO;
    assert_eq!(verify(&program, &array).unwrap_err().pc, 9);
}

#[test]
fn helper_writes_respect_short_strings_and_license() {
    let mut program = [
        [0xbf, 0xa1, 0, 0, 0, 0, 0, 0],
        [0x07, 1, 0, 0, 0xf8, 0xff, 0xff, 0xff],
        [0xb7, 2, 0, 0, 8, 0, 0, 0],
        [0xb7, 3, 0, 0, 0, 0, 0, 0],
        call(112),
        [0x79, 0xa0, 0xf8, 0xff, 0, 0, 0, 0],
        EXIT,
    ];
    assert!(verify(&program, &ARRAY).is_ok());
    assert_eq!(
        analyze_trace(
            program.as_flattened(),
            TraceContext::Tracepoint,
            false,
            &ARRAY,
            0
        )
        .unwrap_err()
        .0
        .kind,
        ErrorKind::InvalidEncoding
    );
    program[4] = call(114);
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 5);
    program[5][0] = 0x71;
    assert!(verify(&program, &ARRAY).is_ok());
}

#[test]
fn ring_reservations_must_be_released_and_return_void() {
    let ring = TestMap {
        kind: MapKind::RingBuf,
        key_size: 0,
        value_size: 0,
        ..ARRAY
    };
    let mut program = [
        MAP,
        [0; 8],
        [0xb7, 2, 0, 0, 8, 0, 0, 0],
        [0xb7, 3, 0, 0, 0, 0, 0, 0],
        call(131),
        [0x15, 0, 7, 0, 0, 0, 0, 0],
        [0xbf, 6, 0, 0, 0, 0, 0, 0],
        call(14),
        [0x7b, 6, 0, 0, 0, 0, 0, 0],
        [0xbf, 0x61, 0, 0, 0, 0, 0, 0],
        [0xb7, 2, 0, 0, 0, 0, 0, 0],
        call(132),
        ZERO,
        ZERO,
        EXIT,
    ];
    for id in [132, 133] {
        program[11] = call(id);
        assert!(verify(&program, &ring).is_ok());
    }
    program[12] = [0xbf, 7, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &ring).unwrap_err().pc, 12);
    program[12] = [0x7a, 6, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &ring).unwrap_err().pc, 12);
    program[12] = ZERO;
    program[11] = ZERO;
    assert_eq!(verify(&program, &ring).unwrap_err().pc, 13);
    program[12] = EXIT;
    assert_eq!(
        verify(&program, &ring).unwrap_err(),
        VerifyError {
            pc: 12,
            kind: ErrorKind::InvalidEncoding
        }
    );
}

#[test]
fn tracing_does_not_prune_with_disputed_alu32_upper_bits() {
    let program = [
        ZERO,
        [0x14, 0, 0, 0, 9, 0, 0, 0],
        [0x15, 0, 1, 0, 0, 0, 0, 0],
        ZERO,
        EXIT,
    ];
    let stats = verify(&program, &ARRAY).unwrap();
    assert_eq!(stats.peak_pending, 1);
}

#[test]
fn perf_output_requires_a_perf_event_array() {
    let mut map = MAP;
    map[1] = 0x12;
    let program = [
        INIT,
        map,
        [0; 8],
        [0xb7, 3, 0, 0, 0, 0, 0, 0],
        [0xbf, 0xa4, 0, 0, 0, 0, 0, 0],
        [0x07, 4, 0, 0, 0xf8, 0xff, 0xff, 0xff],
        [0xb7, 5, 0, 0, 8, 0, 0, 0],
        call(25),
        EXIT,
    ];
    let perf = TestMap {
        kind: MapKind::PerfEventArray,
        value_size: 4,
        ..ARRAY
    };
    assert_eq!(verify(&program, &perf).unwrap().stack_depth, 8);
    assert_eq!(
        verify(&program, &ARRAY).unwrap_err(),
        VerifyError {
            pc: 7,
            kind: ErrorKind::InvalidEncoding,
        }
    );
}
