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
            3 => MapDelete,
            4 => ProbeRead,
            5 => KtimeGetNs,
            14 => GetCurrentPidTgid,
            15 => GetCurrentUidGid,
            16 => GetCurrentComm,
            25 => PerfEventOutput,
            112 => ProbeReadUser,
            114 => ProbeReadUserStr,
            130 => RingBufOutput,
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

const HASH: TestMap = TestMap {
    kind: MapKind::Hash,
    ..ARRAY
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
    assert_eq!(verify(&program, &HASH).unwrap(), stats);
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
    assert_eq!(
        verify(&program, &HASH).unwrap_err().kind,
        ErrorKind::InvalidEncoding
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
fn lookup_offsets_require_a_non_null_value_and_fit_the_helper_buffer() {
    // Aya copies the checked lookup result and skips a three-byte header.
    let mut program = [
        INIT,
        MAP,
        [0; 8],
        FP,
        KEY,
        call(1),
        [0x15, 0, 4, 0, 0, 0, 0, 0],
        [0xbf, 1, 0, 0, 0, 0, 0, 0],
        [0x07, 1, 0, 0, 3, 0, 0, 0],
        [0xb7, 2, 0, 0, 5, 0, 0, 0],
        call(16),
        EXIT,
    ];
    verify(&program, &PER_CPU_ARRAY).unwrap();
    let read_only = TestMap {
        writable: false,
        ..PER_CPU_ARRAY
    };
    assert_eq!(verify(&program, &read_only).unwrap_err().pc, 10);
    program[9][4] = 6;
    assert_eq!(verify(&program, &PER_CPU_ARRAY).unwrap_err().pc, 10);
    program[9][4] = 5;
    program[6] = [0xb7, 2, 0, 0, 0, 0, 0, 0]; // No null check.
    assert_eq!(verify(&program, &PER_CPU_ARRAY).unwrap_err().pc, 8);
}

#[test]
fn direct_values_combine_constant_arithmetic_and_displacement() {
    let mut program = [
        [0x18, 0x21, 0, 0, 0, 0, 0, 0],
        [0, 0, 0, 0, 4, 0, 0, 0],
        [0xb7, 2, 0, 0, 5, 0, 0, 0],
        [0x1f, 0x21, 0, 0, 0, 0, 0, 0],
        [0x79, 0x10, 1, 0, 0, 0, 0, 0],
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().peak_heap_bytes, 0);
    program[4][2] = 0;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 4);
    program[2][4..].copy_from_slice(&(1i32 << 29).to_le_bytes());
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 3);
    program[2] = [0x79, 0x12, 0xfc, 0xff, 0, 0, 0, 0];
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 3);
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
    assert_eq!(
        verify(
            &program,
            &TestMap {
                kind: MapKind::Hash,
                ..array
            }
        )
        .unwrap(),
        stats
    );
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
fn delete_needs_a_writable_map_and_only_the_key() {
    let mut program = [INIT, MAP, [0; 8], FP, KEY, call(3), EXIT];
    verify(&program, &HASH).unwrap();
    // Linux allows the call on arrays and returns -EINVAL at runtime.
    verify(&program, &ARRAY).unwrap();
    let read_only = TestMap {
        writable: false,
        ..HASH
    };
    assert_eq!(verify(&program, &read_only).unwrap_err().kind, AccessDenied);
    program[0] = ZERO;
    assert_eq!(verify(&program, &HASH).unwrap_err().pc, 5);
}

const RING: TestMap = TestMap {
    kind: MapKind::RingBuf,
    key_size: 0,
    value_size: 0,
    ..ARRAY
};

#[test]
fn ring_output_reads_the_guarded_length_without_a_reservation() {
    let mut program = [
        INIT,
        [0x79, 0x13, 8, 0, 0, 0, 0, 0],
        [0x25, 3, 6, 0, 8, 0, 0, 0],
        MAP,
        [0; 8],
        FP,
        KEY,
        [0xb7, 4, 0, 0, 0, 0, 0, 0],
        call(130),
        ZERO,
        EXIT,
    ];
    verify(&program, &RING).unwrap();
    assert_eq!(
        verify(&program, &ARRAY).unwrap_err().kind,
        ErrorKind::InvalidEncoding
    );
    program[2][4] = 9;
    assert_eq!(verify(&program, &RING).unwrap_err().pc, 8);
}

#[test]
fn ring_reservations_must_be_released_and_return_void() {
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
        assert!(verify(&program, &RING).is_ok());
    }
    program[12] = [0xbf, 7, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &RING).unwrap_err().pc, 12);
    program[12] = [0x7a, 6, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &RING).unwrap_err().pc, 12);
    program[12] = ZERO;
    program[11] = ZERO;
    assert_eq!(verify(&program, &RING).unwrap_err().pc, 13);
    program[12] = EXIT;
    assert_eq!(
        verify(&program, &RING).unwrap_err(),
        VerifyError {
            pc: 12,
            kind: ErrorKind::InvalidEncoding
        }
    );
}

#[test]
fn tracing_uses_zero_extended_alu32_results() {
    let program = [
        ZERO,
        [0x14, 0, 0, 0, 9, 0, 0, 0],
        [0x15, 0, 1, 0, 0, 0, 0, 0],
        ZERO,
        EXIT,
    ];
    let stats = verify(&program, &ARRAY).unwrap();
    assert_eq!(stats.peak_pending, 0);
    assert_eq!(stats.processed, 5);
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

#[test]
fn perf_output_checks_the_largest_guarded_length() {
    // Linux 6.6 keeps the JGT upper bound on the fallthrough of JEQ.
    let mut map = MAP;
    map[1] = 0x12;
    let mut program = [
        INIT,
        [0x79, 0x10, 8, 0, 0, 0, 0, 0],
        [0x25, 0, 10, 0, 8, 0, 0, 0],
        [0xbf, 9, 0, 0, 0, 0, 0, 0],
        [0x15, 0, 8, 0, 8, 0, 0, 0],
        [0x07, 9, 0, 0, 1, 0, 0, 0],
        map,
        [0; 8],
        [0xb7, 3, 0, 0, 0, 0, 0, 0],
        [0xbf, 0xa4, 0, 0, 0, 0, 0, 0],
        [0x07, 4, 0, 0, 0xf8, 0xff, 0xff, 0xff],
        [0xbf, 0x95, 0, 0, 0, 0, 0, 0],
        call(25),
        ZERO,
        EXIT,
    ];
    let perf = TestMap {
        kind: MapKind::PerfEventArray,
        value_size: 4,
        ..ARRAY
    };
    assert_eq!(verify(&program, &perf).unwrap_err().pc, 12);
    program[2][4] = 7;
    assert_eq!(verify(&program, &perf).unwrap().stack_depth, 8);
    program[2][0] = 0x26; // A JMP32 comparison cannot bound the upper half.
    assert_eq!(verify(&program, &perf).unwrap_err().pc, 12);
}

#[test]
fn byte_reload_preserves_width_but_not_the_original_mask() {
    let load_ctx = [0x71, 0x15, 8, 0, 0, 0, 0, 0];
    let mask = [0x57, 5, 0, 0, 7, 0, 0, 0];
    let store = [0x73, 0x5a, 0xff, 0xff, 0, 0, 0, 0];
    let reload = [0x71, 0xa5, 0xff, 0xff, 0, 0, 0, 0];
    let mut state = State::initial(Reg::Context);
    let mut budget = Budget {
        live: 0,
        limit: 0,
        skipped_states: 0,
        stats: Stats::default(),
    };
    let trace = Program::Trace(Trace {
        context: TraceContext::Tracepoint,
        gpl: true,
        env: &ARRAY,
    });
    state.memory(&load_ctx, &trace, &mut budget).unwrap();
    assert_eq!(state.regs[5].upper_bound(), Some(255));
    state.arithmetic(&mask, true).unwrap();
    assert_eq!(state.regs[5].upper_bound(), Some(7));
    state.memory(&store, &trace, &mut budget).unwrap();
    state.memory(&reload, &trace, &mut budget).unwrap();
    assert_eq!(state.regs[5].upper_bound(), Some(255));
    assert_eq!(budget.stats.peak_heap_bytes, 0);
}

#[test]
fn guarded_lengths_keep_the_upper_endpoint_across_joins() {
    let mut state = State::initial(Reg::Context);
    state.regs[0] = Reg::Scalar(None);
    state.regs[0] = state.regs[0].split(0x25, 4096).1;
    state
        .arithmetic(&[0xbf, 9, 0, 0, 0, 0, 0, 0], true)
        .unwrap();
    state.regs[0] = state.regs[0].split(0x15, 4096).1;
    assert_eq!(state.regs[0].upper_bound(), Some(4096));
    assert_eq!(state.regs[9].upper_bound(), Some(4096));
    state
        .arithmetic(&[0x07, 9, 0, 0, 133, 0, 0, 0], true)
        .unwrap();
    let mut other = State::initial(Reg::Context);
    other.regs[9] = Reg::Scalar(Some(130));
    state.join(&other, Branch::Plain).unwrap();
    assert_eq!(state.regs[9].upper_bound(), Some(4229));
    let add = [0x07, 9, 0, 0, 255, 255, 255, 127];
    state.arithmetic(&add, true).unwrap();
    state.arithmetic(&add, true).unwrap();
    assert_eq!(state.regs[9], Reg::Scalar(None));
}

const fn local_call(delta: u8) -> Slot {
    [0x85, 0x10, 0, 0, delta, 0, 0, 0]
}

#[test]
fn leaf_receives_arguments_and_clobbers_them_on_return() {
    for arg in 1..=5 {
        let read_arg = [0xbf, arg << 4, 0, 0, 0, 0, 0, 0];
        let mut program = [
            [0xb7, arg, 0, 0, 7, 0, 0, 0],
            local_call(2),
            [0x07, 0, 0, 0, 1, 0, 0, 0],
            EXIT,
            read_arg,
            EXIT,
        ];
        verify(&program, &ARRAY).unwrap();
        program[2] = read_arg;
        assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 2);
    }
}

#[test]
fn leaf_has_private_registers_but_no_frame_pointer() {
    for reg in 6..=9 {
        // A scalar written by the leaf must not replace the caller's context.
        let mut program = [
            [0xbf, 0x10 | reg, 0, 0, 0, 0, 0, 0],
            local_call(2),
            [0x79, reg << 4, 8, 0, 0, 0, 0, 0],
            EXIT,
            [0xb7, reg, 0, 0, 1, 0, 0, 0],
            ZERO,
            EXIT,
        ];
        verify(&program, &ARRAY).unwrap();
        program[4] = [0xbf, reg << 4, 0, 0, 0, 0, 0, 0];
        assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 4);
    }
    for read in [FP, [0xbf, 1, 0, 0, 0, 0, 0, 0]] {
        let program = [ZERO, local_call(1), EXIT, read, ZERO, EXIT];
        assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 3);
    }
}

#[test]
fn leaf_writes_through_each_callers_stack_argument() {
    let mut program = [
        FP,
        KEY,
        local_call(6),
        FP,
        [0x07, 2, 0, 0, 0xf0, 0xff, 0xff, 0xff],
        local_call(3),
        [0x79, 0xa0, 0xf8, 0xff, 0, 0, 0, 0],
        [0x79, 0xa0, 0xf0, 0xff, 0, 0, 0, 0],
        EXIT,
        [0x7a, 2, 0, 0, 1, 0, 0, 0],
        ZERO,
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().stack_depth, 16);
    program[4] = KEY;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 7);
}

#[test]
fn leaf_exits_merge_stack_writes_before_resuming_the_caller() {
    let store = [0x7a, 2, 0, 0, 1, 0, 0, 0];
    let mut program = [
        [0x79, 0x13, 8, 0, 0, 0, 0, 0],
        [0x15, 3, 5, 0, 0, 0, 0, 0], // Keep the caller's other exit pending.
        FP,
        KEY,
        local_call(4),
        [0x79, 0xa0, 0xf8, 0xff, 0, 0, 0, 0],
        EXIT,
        ZERO,
        EXIT,
        [0x15, 3, 3, 0, 1, 0, 0, 0],
        store,
        ZERO,
        EXIT,
        store,
        ZERO,
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().peak_pending, 2);
    program[13] = ZERO;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 5);
    program[13] = store;
    program[14] = [0xbf, 0x20, 0, 0, 0, 0, 0, 0]; // Return a frame pointer.
    let error = verify(&program, &ARRAY).unwrap_err();
    assert_eq!(error.pc, 15);
    assert_eq!(error.kind, ErrorKind::InvalidEncoding);
}

#[test]
fn void_leaf_does_not_preserve_the_callers_return_value() {
    // Aya's DisplayHint writer returns without assigning R0.
    let mut program = [ZERO, local_call(2), ZERO, EXIT, EXIT];
    verify(&program, &ARRAY).unwrap();
    program[2] = [0x07, 0, 0, 0, 1, 0, 0, 0];
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 2);
}

#[test]
fn stackless_leaf_still_consumes_a_minimum_frame() {
    let store = |offset: i16| {
        let [lo, hi] = offset.to_le_bytes();
        [0x7a, 10, lo, hi, 1, 0, 0, 0]
    };
    let mut program = [local_call(2), store(-480), EXIT, ZERO, EXIT];
    assert_eq!(verify(&program, &ARRAY).unwrap().stack_depth, 480);
    program[1] = store(-488);
    assert_eq!(
        verify(&program, &ARRAY).unwrap_err().kind,
        ErrorKind::AccessDenied
    );
    assert_eq!(
        verify(&[store(-512), ZERO, EXIT], &ARRAY)
            .unwrap()
            .stack_depth,
        512
    );
}

#[test]
fn probe_read_tracks_unaligned_context_bytes_for_attachment() {
    let mut program = [
        [0xbf, 0x13, 0, 0, 0, 0, 0, 0],
        [0x07, 3, 0, 0, 12, 0, 0, 0],
        [0xbf, 0xa1, 0, 0, 0, 0, 0, 0],
        [0x07, 1, 0, 0, 0xf8, 0xff, 0xff, 0xff],
        [0xb7, 2, 0, 0, 8, 0, 0, 0],
        call(4),
        [0x79, 0xa0, 0xf8, 0xff, 0, 0, 0, 0],
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().max_ctx_offset, 20);
    assert!(analyze_trace(
        program.as_flattened(),
        TraceContext::Kprobe { size: 19 },
        true,
        &ARRAY,
        4096
    )
    .is_err());
    program[1][4] = 4;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().kind, AccessDenied);
    program[1] = [0xb7, 3, 0, 0, 12, 0, 0, 0];
    assert_eq!(verify(&program, &ARRAY).unwrap_err().kind, AccessDenied);
}

#[test]
fn a_leaf_can_return_the_context_for_a_checked_caller_read() {
    let mut program = [
        local_call(2),
        [0x79, 0, 8, 0, 0, 0, 0, 0],
        EXIT,
        [0xbf, 0x10, 0, 0, 0, 0, 0, 0],
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap().max_ctx_offset, 16);
    program[1] = [0xbf, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 2);
}

#[test]
fn joins_keep_only_matching_map_offsets() {
    let mut program = [
        call(5),
        [0x18, 0x21, 0, 0, 0, 0, 0, 0],
        [0; 8],
        [0x15, 0, 2, 0, 0, 0, 0, 0],
        [0x07, 1, 0, 0, 4, 0, 0, 0],
        [0x05, 0, 1, 0, 0, 0, 0, 0],
        [0x07, 1, 0, 0, 4, 0, 0, 0],
        [0x61, 0x10, 0, 0, 0, 0, 0, 0],
        EXIT,
    ];
    verify(&program, &ARRAY).unwrap();
    program[6][4] = 5;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 7);
}

#[test]
fn leaf_copy_checks_the_largest_guarded_length() {
    let mut program = [
        [0x79, 0x13, 8, 0, 0, 0, 0, 0], // R3 = length from the event.
        [0x25, 3, 5, 0, 4, 0, 0, 0],
        [0x18, 0x21, 0, 0, 0, 0, 0, 0], // Destination starts at byte 4.
        [0, 0, 0, 0, 4, 0, 0, 0],
        [0x18, 0x22, 0, 0, 0, 0, 0, 0], // Source starts at byte 0.
        [0; 8],
        local_call(2),
        ZERO,
        EXIT,
        // Aya's byte copy skips the entire loop for a zero length.
        [0x15, 3, 9, 0, 0, 0, 0, 0],
        [0xb7, 4, 0, 0, 0, 0, 0, 0],
        [0xbf, 0x15, 0, 0, 0, 0, 0, 0],
        [0x0f, 0x45, 0, 0, 0, 0, 0, 0],
        [0xbf, 0x20, 0, 0, 0, 0, 0, 0],
        [0x0f, 0x40, 0, 0, 0, 0, 0, 0],
        [0x71, 0, 0, 0, 0, 0, 0, 0],
        [0x73, 5, 0, 0, 0, 0, 0, 0],
        [0x07, 4, 0, 0, 1, 0, 0, 0],
        [0x2d, 0x43, 0xf8, 0xff, 0, 0, 0, 0],
        EXIT,
    ];
    verify(&program, &ARRAY).unwrap();
    program[1][4] = 5;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 16);
    program[1][4] = 4;
    program[1][0] = 0x26; // JMP32 leaves the high half of R3 unknown.
    assert!(verify(&program, &ARRAY).is_err());
}

#[test]
fn a_counted_leaf_joins_early_returns_with_the_last_iteration() {
    // The caller reads an uninitialized register if the leaf returns one.
    // An unknown bound permits this exit even when its maximum is two.
    let mut program = [
        [0x79, 0x13, 8, 0, 0, 0, 0, 0],
        [0x25, 3, 3, 0, 2, 0, 0, 0],
        local_call(4),
        [0x55, 0, 1, 0, 1, 0, 0, 0],
        [0xbf, 0x10, 0, 0, 0, 0, 0, 0],
        ZERO,
        EXIT,
        [0xb7, 4, 0, 0, 0, 0, 0, 0],
        [0x07, 4, 0, 0, 1, 0, 0, 0],
        [0x2d, 0x43, 0xfe, 0xff, 0, 0, 0, 0],
        [0xbf, 0x40, 0, 0, 0, 0, 0, 0],
        EXIT,
    ];
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 4);
    program[0] = [0xb7, 3, 0, 0, 2, 0, 0, 0];
    verify(&program, &ARRAY).unwrap();
    program[8][4] = 0;
    assert_eq!(verify(&program, &ARRAY).unwrap_err().pc, 9);
}

#[test]
fn update_reads_both_stack_and_map_alternatives() {
    // Aya selects either an initialized stack word or a direct map value.
    let mut program = [
        INIT,
        call(5),
        [0x15, 0, 3, 0, 0, 0, 0, 0],
        [0x18, 0x23, 0, 0, 0, 0, 0, 0],
        [0; 8],
        [0x05, 0, 3, 0, 0, 0, 0, 0],
        [0x62, 10, 0xf0, 0xff, 1, 0, 0, 0],
        [0xbf, 0xa3, 0, 0, 0, 0, 0, 0],
        [0x07, 3, 0, 0, 0xf0, 0xff, 0xff, 0xff],
        ZERO,
        MAP,
        [0; 8],
        FP,
        KEY,
        [0xb7, 4, 0, 0, 0, 0, 0, 0],
        call(2),
        EXIT,
    ];
    let map = TestMap {
        value_size: 4,
        ..ARRAY
    };
    verify(&program, &map).unwrap();
    // Both paths can enqueue the same later helper block.
    let mut branched = program.to_vec();
    branched[9] = [0x15, 0, 1, 0, 0, 0, 0, 0];
    branched.insert(10, EXIT);
    verify(&branched, &map).unwrap();
    let write_only = TestMap {
        readable: false,
        ..map
    };
    assert_eq!(verify(&program, &write_only).unwrap_err().pc, 15);
    program[6][0] = 0x6a; // Only two stack bytes are initialized.
    assert_eq!(verify(&program, &map).unwrap_err().pc, 15);
    program[6][0] = 0x62;
    program[9] = [0x7b, 0x3a, 0xf0, 0xff, 0, 0, 0, 0];
    assert_eq!(verify(&program, &map).unwrap_err().pc, 15);
}

#[test]
fn overwritten_buffer_choices_rejoin_before_the_next_branch() {
    let mut program = [call(5)].to_vec();
    for _ in 0..10 {
        program.extend([
            [0x15, 0, 3, 0, 0, 0, 0, 0],
            [0x18, 0x26, 0, 0, 0, 0, 0, 0],
            [0; 8],
            [0x05, 0, 1, 0, 0, 0, 0, 0],
            [0xbf, 0xa6, 0, 0, 0, 0, 0, 0],
            [0xb7, 6, 0, 0, 0, 0, 0, 0],
        ]);
    }
    program.push(EXIT);
    let stats = verify(&program, &ARRAY).unwrap();
    assert_eq!(stats.peak_pending, 1);
    assert_eq!(stats.processed, 62);
}

#[test]
fn repeated_predecessors_share_two_buffer_states() {
    let mut program = [call(5)].to_vec();
    for i in 0..8 {
        let skip = 5 * (7 - i);
        program.extend([
            [0x18, 0x26, 0, 0, 0, 0, 0, 0],
            [0; 8],
            [0x15, 0, skip + 3, 0, 0, 0, 0, 0],
            [0xbf, 0xa6, 0, 0, 0, 0, 0, 0],
            [0x15, 0, skip + 1, 0, 1, 0, 0, 0],
        ]);
    }
    program.extend([ZERO, [0xb7, 6, 0, 0, 0, 0, 0, 0], EXIT]);
    let stats = verify(&program, &ARRAY).unwrap();
    assert_eq!(stats.peak_pending, 2);
    assert_eq!(stats.processed, 37);
}
