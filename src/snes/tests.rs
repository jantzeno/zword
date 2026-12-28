use super::{
    BANK, HEADER,
    cpu::{self, State},
    mapping::canonical,
    probe, read,
};
use std::io::Cursor;

fn rom(banks: usize) -> Vec<u8> {
    let mut bytes = vec![0; banks * BANK];
    let h = &mut bytes[HEADER];
    h[21] = 0x30;
    h[23] = 5 + banks.next_power_of_two().ilog2() as u8;
    h[28..30].fill(255);
    h[61] = 128;
    bytes
}

#[test]
fn malformed_or_ambiguous_headers_are_not_recognized() {
    let recognized = |b: &[u8]| {
        probe(&mut Cursor::new(b), b.len() as u64)
            .unwrap()
            .is_some()
    };
    let mut bytes = rom(2);
    assert!(recognized(&bytes));
    assert!(!recognized(&bytes[..BANK - 1]));
    bytes[0x7fdc] = 0;
    assert!(!recognized(&bytes));
    bytes[0x7fdc] = 255;
    bytes[0x7ffd] = 0x20;
    assert!(!recognized(&bytes));
    bytes[0x7ffd] = 0x80;
    bytes.copy_within(HEADER, 0xffc0);
    bytes[0xffd5] = 0x21;
    assert!(!recognized(&bytes));
}

#[test]
fn mapping_mirrors_small_chip_and_excludes_ram() {
    let mut bytes = rom(80);
    bytes[0x7fd8] = 3;
    bytes[64 * BANK] = 1;
    let (report, _) = read(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
    assert_eq!(
        report.computed_checksum,
        bytes
            .iter()
            .fold(3u16, |sum, &b| sum.wrapping_add(b as u16))
    );
    assert!(!report.checksum_valid);
    let c = report.cartridge;
    for pc in [0x408000, 0xc08000, 0x508000, 0xe08000, 0xf08000] {
        assert_eq!(c.offset(pc), Some(64 * BANK));
    }
    for pc in [0x7e8000, 0x7f8000, 0x700000, 0xf00000, 0x002100, 0x01008000] {
        assert_eq!(c.offset(pc), None);
    }
    let full = rom(128);
    let cart = probe(&mut Cursor::new(&full), full.len() as u64)
        .unwrap()
        .unwrap();
    for offset in (0..full.len()).step_by(BANK) {
        assert_eq!(cart.offset(canonical(offset)), Some(offset));
    }
}

#[test]
fn status_changes_keep_accumulator_and_index_independent() {
    let mut s = State::emulation();
    for bytes in [&[0x18][..], &[0xfb], &[0xc2, 0x30], &[0xe2, 0x20]] {
        s = s.after(cpu::decode(bytes, s).unwrap());
        assert_eq!(State::parse(&s.mode()).unwrap(), s);
    }
    assert_eq!(cpu::decode(&[0xa9, 1, 2], s).unwrap().len, 2);
    assert_eq!(cpu::decode(&[0xa2, 1, 2], s).unwrap().len, 3);
    s = s.after(cpu::decode(&[0x28], s).unwrap());
    assert_eq!(
        cpu::decode(&[0xa2, 1, 2], s).unwrap_err(),
        cpu::Error::Width
    );
    assert_eq!(
        cpu::decode(&[0x22, 0, 0], s).unwrap_err(),
        cpu::Error::Truncated
    );
    assert_eq!(
        cpu::decode(&[0x80, 0xfe], s).unwrap().target(0x84fffe),
        Some(0x84fffe)
    );
    assert_eq!(
        cpu::decode(&[0x82, 1, 0], s).unwrap().target(0x84fffd),
        Some(0x840001)
    );
    assert_eq!(
        cpu::decode(&[0x20, 0x34, 0x80], s)
            .unwrap()
            .target(0x848000),
        Some(0x848034)
    );
}

#[test]
fn every_instruction_checks_its_full_encoding() {
    for opcode in 0..=255 {
        let bytes = [opcode, 0x34, 0x12, 0x81];
        let small = cpu::decode(&bytes, State::emulation()).unwrap();
        let large = cpu::decode(&bytes, State::observed(false, 0)).unwrap();
        let variable = matches!(
            opcode,
            0x09 | 0x29 | 0x49 | 0x69 | 0x89 | 0xa9 | 0xc9 | 0xe9 | 0xa0 | 0xa2 | 0xc0 | 0xe0
        );
        assert_eq!(large.len - small.len, usize::from(variable));
        assert_eq!(
            cpu::decode(&bytes[..large.len - 1], State::observed(false, 0)).unwrap_err(),
            cpu::Error::Truncated
        );
    }
}

#[test]
fn shared_callee_returns_to_each_caller() {
    let mut bytes = rom(1);
    bytes[..9].copy_from_slice(&[0x20, 8, 0x80, 0x20, 8, 0x80, 0xea, 0x60, 0x60]);
    let cart = probe(&mut Cursor::new(&bytes), BANK as u64)
        .unwrap()
        .unwrap();
    let result = super::discovery::discover(&cart, &bytes, None).unwrap();
    assert!(result.cells[6].is_start());
}

fn walk(code: &[u8]) -> super::discovery::Discovery {
    let mut bytes = rom(1);
    bytes[..code.len()].copy_from_slice(code);
    let cart = probe(&mut Cursor::new(&bytes), BANK as u64)
        .unwrap()
        .unwrap();
    super::discovery::discover(&cart, &bytes, None).unwrap()
}

#[test]
fn nested_status_and_same_bank_short_return() {
    let code = [
        0x18, 0xfb, 0xc2, 0x30, 0x22, 12, 0x80, 0, 0xa9, 1, 2, 0x60, 0x08, 0xe2, 0x30, 0x20, 20,
        0x80, 0x28, 0x60, 0x08, 0xc2, 0x30, 0x28, 0x60,
    ];
    assert_eq!(walk(&code).cells[8].size, 3);
    let mut other = code;
    other[7] = 1;
    assert_eq!(walk(&other).cells[8].size, 0);
    other[7] = 0;
    other[18] = 0xea;
    assert_eq!(walk(&other).cells[8].size, 0);
}

#[test]
fn indirect_targets_require_a_backed_or_established_pointer() {
    assert!(walk(&[0x6c, 3, 0x80, 5, 0x80, 0x60]).cells[5].is_start());
    let result = walk(&[
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 12, 0x80, 0x85, 0x20, 0x6c, 0x20, 0, 0x60,
    ]);
    assert!(result.cells[12].is_start());
    let result = walk(&[
        0x18, 0xfb, 0xc2, 0x30, 0xad, 0, 0, 0x29, 1, 0, 0x0a, 0xaa, 0x7c, 15, 0x80, 19, 0x80, 20,
        0x80, 0x60, 0x60,
    ]);
    assert!(
        result.cells[15..19]
            .iter()
            .all(|c| c.pointer && c.size == 0)
    );
    assert!(result.cells[19].is_start() && result.cells[20].is_start());
    assert_eq!(walk(&[0x7c, 3, 0x80, 5, 0x80, 0xea]).cells[5].size, 0);
}

#[test]
fn two_byte_pulls_consume_one_word() {
    let result = walk(&[
        0x18, 0xfb, 0xc2, 0x30, 0x20, 8, 0x80, 0x60, 0xa9, 0x7f, 0x7f, 0x48, 0xab, 0xab, 0x60,
    ]);
    assert!(result.cells[7].is_start());
}

#[test]
fn hirom_vectors_and_mirrors_use_full_banks() {
    let mut bytes = rom(4);
    bytes.copy_within(HEADER, 0xffc0);
    bytes[HEADER].fill(0);
    bytes[0xffd5] = 0x31;
    bytes[0xffd8] = 3;
    bytes[0x8000..0x8004].copy_from_slice(&[0x5c, 0, 0, 0xc1]);
    bytes[0x10000] = 0x60;
    let cart = probe(&mut Cursor::new(&bytes), bytes.len() as u64)
        .unwrap()
        .unwrap();
    for addr in [0x008000, 0x808000, 0xc08000, 0x408000] {
        assert_eq!(cart.offset(addr), Some(0x8000));
    }
    for addr in [0x306000, 0x7e8000, 0x7fffff, 0x002100] {
        assert_eq!(cart.offset(addr), None);
    }
    assert_eq!(cart.canonical(65536), 0xc10000);
    let result = super::discovery::discover(&cart, &bytes, None).unwrap();
    assert_eq!(result.cells[0x8000].size, 4);
    assert!(result.cells[0x10000].is_start());
}

#[test]
fn unusual_map_byte_requires_an_exact_payload_checksum_and_size() {
    let mut bytes = rom(1);
    bytes[0x7fd5] = 0x53;
    let check = |b: &[u8]| {
        probe(&mut Cursor::new(b), b.len() as u64)
            .unwrap()
            .is_some()
    };
    assert!(!check(&bytes));
    let sum = bytes
        .iter()
        .fold(0u16, |s, b| s.wrapping_add(u16::from(*b)));
    bytes[0x7fdc..0x7fde].copy_from_slice(&(!sum).to_le_bytes());
    bytes[0x7fde..0x7fe0].copy_from_slice(&sum.to_le_bytes());
    assert!(check(&bytes));
    bytes[4] = 1;
    assert!(!check(&bytes));
}

#[test]
fn superfx_prefixes_truncation_and_bank_wrap() {
    use super::gsu::{Mode, decode};
    for alt in 0..4 {
        let mode = Mode {
            alt,
            ..Mode::default()
        };
        for opcode in 0..=255 {
            let bytes = [opcode, 0xfe, 0x92];
            let op = decode(&bytes, mode).unwrap();
            assert!(!op.text().is_empty());
            assert!(decode(&bytes[..op.len - 1], mode).is_err());
            let next = mode.after(op);
            assert_eq!(Mode::parse(Some(&next.mode())).unwrap(), next);
        }
    }
    let base = Mode::default();
    let alt = base.after(decode(&[0x3d], base).unwrap());
    assert_eq!(decode(&[0xa3, 0x91], alt).unwrap().text(), "lms r3,($0122)");
    assert_eq!(
        decode(&[0x05, 0xfe], base).unwrap().target(0x01fffe),
        Some(0x01fffe)
    );
    let with = base.after(decode(&[0x27], base).unwrap());
    let mov = decode(&[0x13], with).unwrap();
    assert_eq!(mov.text(), "move r3,r7");
    assert_eq!(with.after(mov), base);
    assert!(Mode::parse(Some("gsu-ffff")).is_err());
}

#[test]
fn superfx_launch_mapping_and_conflicting_prefixes() {
    let mut bytes = rom(4);
    bytes[0x7fd6] = 0x13;
    bytes[..16].copy_from_slice(&[
        0x18, 0xfb, 0xc2, 0x10, 0xa9, 0, 0x8d, 0x34, 0x30, 0xa2, 0x20, 0x80, 0x8e, 0x1e, 0x30, 0x60,
    ]);
    // Taken BNE reaches the load directly, fallthrough applies ALT1.
    bytes[32..39].copy_from_slice(&[8, 2, 1, 0x3d, 0xa0, 0x12, 0]);
    let cart = probe(&mut Cursor::new(&bytes), bytes.len() as u64)
        .unwrap()
        .unwrap();
    assert_eq!(cart.offset(0x001234), None);
    assert_eq!(cart.gsu_offset(0x001234), Some(0x1234));
    assert_eq!(cart.gsu_offset(0x418123), Some(0x18123));
    assert_eq!(cart.gsu_offset(0x700010), None);
    let d = super::discovery::discover(&cart, &bytes, None).unwrap();
    assert!(d.cells[34].gsu.is_some());
    assert_eq!(d.cells[36].size, 0);
    assert_eq!(d.cells[37].size, 0);
    assert_eq!(d.cells[36].issue, Some("ambiguous_gsu_prefix"));
    // IWT R0, #$8028 / TO R15 / ALT2 / ADD #4 / NOP (delay slot).
    bytes[32..39].copy_from_slice(&[0xf0, 0x28, 0x80, 0x1f, 0x3e, 0x54, 1]);
    bytes[44] = 0;
    let d = super::discovery::discover(&cart, &bytes, None).unwrap();
    assert!(d.cells[38].gsu.is_some() && d.cells[44].gsu.is_some());
}

#[test]
fn only_the_bounded_dispatch_arm_proves_a_table() {
    let mut b = [
        0xc9, 2, 0xb0, 5, 0x0a, 0xaa, 0x7c, 10, 0x80, 0x60, 14, 0x80, 15, 0x80, 0x60, 0x60,
    ];
    let result = walk(&b);
    assert!(result.cells[14].is_start() && result.cells[15].is_start());
    assert!(
        result.cells[10..14]
            .iter()
            .all(|c| c.pointer && !c.is_start())
    );
    b[2] = 0x90;
    assert!(!walk(&b).cells[14].is_start());
}

#[test]
fn long_indirect_requires_both_halves() {
    let mut b = [
        0x18, 0xfb, 0xc2, 0x20, 0xa9, 16, 0x80, 0x85, 0x20, 0xe2, 0x20, 0x64, 0x22, 0xdc, 0x20, 0,
        0x60,
    ];
    assert!(walk(&b).cells[16].is_start());
    b[12] = 0x23;
    assert!(!walk(&b).cells[16].is_start());
}

#[test]
fn a_known_word_survives_a_call_and_rules_out_an_impossible_branch() {
    let result = walk(&[
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 7, 0, 0x8f, 0, 0x10, 0x7f, 0x20, 15, 0x80, 0x60, 0xaf, 0,
        0x10, 0x7f, 0x1a, 0xc9, 8, 0, 0xd0, 1, 0x60, 0x60,
    ]);
    assert!(result.cells[14].is_start());
    assert!(!result.cells[26].is_start());
}

#[test]
fn xba_and_tcd_restore_direct_page_in_narrow_mode() {
    let mut facts = super::facts::Facts::default();
    let mut s = State::observed(false, 0x20);
    for bytes in [&[0xa9, 0x12][..], &[0xeb], &[0xa9, 0x34], &[0x5b]] {
        s = facts.step(0x8000, cpu::decode(bytes, s).unwrap(), s);
    }
    assert_eq!(facts.dp, Some(0x1234));
}

#[test]
fn sa1_super_mmc_projection_keeps_ram_and_unknown_banks_unmapped() {
    let mut raw = rom(128);
    raw[0x7fd5..0x7fd7].copy_from_slice(&[0x23, 0x34]);
    let cart = probe(&mut Cursor::new(&raw), raw.len() as u64)
        .unwrap()
        .unwrap();
    assert_eq!(cart.mapper, "sa1");
    for p in (0..raw.len()).step_by(BANK) {
        assert_eq!(cart.offset(cart.canonical(p)), Some(p));
    }
    for (pc, offset) in [
        (0x008000, 0),
        (0x208000, 0x100000),
        (0x808000, 0x200000),
        (0xa08000, 0x300000),
    ] {
        assert_eq!(cart.offset(pc), Some(offset));
    }
    let regs = Some([Some(0x82), Some(0), None, Some(3)]);
    for (pc, offset) in [(0x018001, 0x208001), (0xd00010, 0x10), (0x208000, 0x100000)] {
        assert_eq!(cart.offset(cart.project(pc, regs)), Some(offset));
    }
    for pc in [0x400000, 0x7e8000, 0x003000, 0xe00000, 0x808000] {
        assert_eq!(cart.offset(cart.project(pc, regs)), None);
    }
}

#[test]
fn spc700_operand_lengths_and_wrapping_branches() {
    let lengths = [
        "1123231223323131",
        "2123233231221133",
        "1123231223323132",
        "2123233231221123",
        "1123231223323132",
        "2123233231221133",
        "1123231223323131",
        "2123233231221121",
        "1123231223323213",
        "2123233231221111",
        "1123231223323211",
        "2123233231221111",
        "1123231223323211",
        "2123233222221131",
        "1123231223323111",
        "2123233222321121",
    ];
    for code in 0..=255u8 {
        let b = [code, 0x80, 0x12];
        let op = super::spc::decode(&b, 0).unwrap();
        let n =
            (lengths[usize::from(code >> 4)].as_bytes()[usize::from(code & 15)] - b'0') as usize;
        assert_eq!(op.len, n, "opcode {code:x}");
        assert!(super::spc::decode(&b[..n - 1], 0).is_err());
    }
    assert_eq!(
        super::spc::decode(&[0x2f, 0xfd], 0).unwrap().target,
        Some(0xffff)
    );
}

#[test]
fn snes_dma_records_direction_step_and_full_count() {
    for (control, step) in [(0, 1), (0x10, -1), (0x08, 0), (0x81, 1)] {
        let mut program = vec![];
        for (i, v) in [control, 0x18, 0, 0x81, 0, 0, 0].into_iter().enumerate() {
            program.extend([0xa9, v, 0x8d, i as u8, 0x43]);
        }
        program.extend([0xa9, 1, 0x8d, 0x0b, 0x42, 0x60]);
        let d = walk(&program);
        let t = d.transfers.first().unwrap();
        assert_eq!(
            (t.step, t.count, t.mode, t.reverse),
            (step, Some(65536), control & 7, control & 128 != 0)
        );
        assert_eq!(
            d.edges.iter().any(|e| e.evidence == "dma_source"),
            !t.reverse
        );
    }
}

#[test]
fn snes_mirrored_bytes_form_one_pointer_until_overwritten() {
    let mut code = vec![
        0xa9, 0x18, 0x8f, 8, 0, 0x7e, 0xa9, 0x80, 0x8f, 9, 0, 0x80, 0xea, 0xea, 0xea, 0x6c, 8, 0,
    ];
    code.resize(24, 0);
    code.push(0x60);
    assert!(walk(&code).cells[24].is_start());
    code[12..15].copy_from_slice(&[0x9c, 9, 0]);
    assert!(!walk(&code).cells[24].is_start());
}

#[test]
fn snes_concrete_status_pull_and_block_move() {
    let code = [
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 0x20, 0, 0x48, 0x28, 0xa9, 0x77, 0x60,
    ];
    let d = walk(&code);
    assert_eq!(d.cells[9].size, 2);
    assert_eq!(d.inputs[&9].state.x, Some(false));
    for (op, delta) in [(0x54, 0), (0x44, 1)] {
        let mut b = vec![
            0x18,
            0xfb,
            0xc2,
            0x30,
            0xa9,
            1,
            0,
            0xa2,
            32 + delta,
            0x80,
            0xa0,
            8 + delta,
            0,
            op,
            0x7e,
            0,
            0xaf,
            8,
            0,
            0x7e,
            0x85,
            0x10,
            0x6c,
            0x10,
            0,
        ];
        b.resize(32, 0);
        b.extend([34, 0x80, 0x60]);
        let d = walk(&b);
        assert!(d.cells[34].is_start());
        let r = d.ranges.first().unwrap();
        assert_eq!((r.offset, r.length, r.target), (32, 2, Some(0x7e0008)));
        b[16..19].copy_from_slice(&[0x6c, 8, 0]);
        assert!(walk(&b).cells[34].is_start());
        b[16..22].copy_from_slice(&[0x9c, 8, 0, 0x6c, 8, 0]);
        assert!(!walk(&b).cells[34].is_start());
    }
}

#[test]
fn snes_indexed_tables_and_counted_loop_require_bounds() {
    let mut b = [0x29, 7, 0xaa, 0xbd, 0x40, 0x80, 0x60];
    assert!(
        walk(&b)
            .ranges
            .iter()
            .any(|r| r.offset == 64 && r.length == 8)
    );
    b[1] = 6;
    assert!(walk(&b).ranges.is_empty());
    let mut b = [
        0xa2, 0, 0xbf, 0x40, 0x80, 0, 0x9f, 0, 0, 0x7e, 0xe8, 0xe0, 16, 0xd0, 0xf3, 0x60,
    ];
    let d = walk(&b);
    assert!(
        d.ranges
            .iter()
            .any(|r| r.offset == 64 && r.length == 16 && r.target == Some(0x7e0000))
    );
    b[14] = 0;
    assert!(walk(&b).ranges.is_empty());
}

#[test]
fn snes_ppu_destination_and_mode_patterns() {
    for (mode, unit) in [
        (0, 1),
        (1, 2),
        (2, 2),
        (3, 4),
        (4, 4),
        (5, 4),
        (6, 2),
        (7, 4),
    ] {
        let mut b = vec![];
        for (reg, value) in [
            (0x2105u16, 1),
            (0x210b, 2),
            (0x2115, 128),
            (0x2116, 0),
            (0x2117, 32),
            (0x4300, mode),
            (0x4301, 24),
            (0x4302, 0),
            (0x4303, 0x81),
            (0x4304, 0),
            (0x4305, 32),
            (0x4306, 0),
            (0x420b, 1),
        ] {
            b.extend([0xa9, value, 0x8d, reg as u8, (reg >> 8) as u8]);
        }
        b.push(0x60);
        let d = walk(&b);
        let t = d.transfers.first().unwrap();
        assert_eq!(t.unit, unit);
        assert_eq!(t.destination, Some(0x4000));
        assert_eq!(t.format, matches!(mode, 1 | 5).then_some("tiles4"));
    }
}

#[test]
fn snes_tilemap_requires_the_entire_upload_to_fit() {
    for (high, expected) in [(0x23, Some("tilemap")), (0x24, None)] {
        let mut b = vec![];
        for (reg, value) in [
            (0x2105u16, 1),
            (0x2107, 0x20),
            (0x2115, 128),
            (0x2116, 0),
            (0x2117, high),
            (0x4300, 1),
            (0x4301, 24),
            (0x4302, 0),
            (0x4303, 0x81),
            (0x4304, 0),
            (0x4305, 32),
            (0x4306, 0),
            (0x420b, 1),
        ] {
            b.extend([0xa9, value, 0x8d, reg as u8, (reg >> 8) as u8]);
        }
        b.push(0x60);
        assert_eq!(walk(&b).transfers.first().unwrap().format, expected);
    }
}

#[test]
fn snes_sa1_dma_count_and_source_must_be_known() {
    let mut bytes = rom(1);
    bytes[0x7fd5] = 0x23;
    bytes[0x7fd6] = 0x34;
    let mut b = vec![];
    for (low, value) in [
        (0x30, 128),
        (0x32, 0),
        (0x33, 0x81),
        (0x34, 0),
        (0x38, 32),
        (0x39, 0),
        (0x35, 0),
        (0x36, 0),
    ] {
        b.extend([0xa9, value, 0x8d, low, 0x22]);
    }
    b.push(0x60);
    bytes[..b.len()].copy_from_slice(&b);
    let cart = probe(&mut Cursor::new(&bytes), BANK as u64)
        .unwrap()
        .unwrap();
    let code = super::discovery::discover(&cart, &bytes, None).unwrap();
    assert!(
        code.ranges
            .iter()
            .any(|r| r.kind == "sa1_iram" && r.offset == 256 && r.length == 32)
    );
    bytes[1] = 0xb0;
    assert!(
        super::discovery::discover(&cart, &bytes, None)
            .unwrap()
            .ranges
            .is_empty()
    );
}

#[test]
fn split_dispatch_needs_matching_bounded_selectors() {
    let mut b = vec![
        0x29, 1, 0xa8, 0xb9, 32, 0x80, 0x85, 8, 0xb9, 34, 0x80, 0x85, 9, 0x6c, 8, 0,
    ];
    b.resize(32, 0);
    b.extend([36, 37, 0x80, 0x80, 0x60, 0x60]);
    let d = walk(&b);
    assert!(d.cells[36].is_start() && d.cells[37].is_start());
    assert!(d.cells[32..36].iter().all(|c| c.pointer));
    b[8] = 0xbd;
    assert!(!walk(&b).cells[36].is_start());
}

#[test]
fn stack_dispatch_and_adjusted_resume_skip_inline_bytes() {
    for code in [
        vec![0xf4, 5, 0x80, 0x60, 0, 0, 0x60],
        vec![0x62, 2, 0, 0x60, 0, 0, 0x60],
        vec![0x4b, 0xf4, 5, 0x80, 0x6b, 0, 0x60],
    ] {
        let d = walk(&code);
        assert!(d.cells[6].is_start() && !d.cells[5].is_start());
        assert!(
            d.edges
                .iter()
                .any(|e| e.evidence == "stack_target" && e.target == 0x8006)
        );
    }
    let b = [
        0x18, 0xfb, 0xc2, 0x30, 0x20, 10, 0x80, 0, 0, 0x60, 0x68, 0x1a, 0x1a, 0x48, 0x60,
    ];
    let d = walk(&b);
    assert!(d.cells[9].is_start() && !d.cells[7].is_start());
    assert!(
        d.edges
            .iter()
            .any(|e| e.kind == "resume" && e.target == 0x8009)
    );
}

#[test]
fn concrete_condition_and_ram_updates() {
    let b = [0xa9, 0, 0x85, 0, 0xe6, 0, 0xa5, 0, 0xd0, 1, 0xea, 0x60];
    let d = walk(&b);
    assert!(d.cells[11].is_start() && !d.cells[10].is_start());
    assert!(walk(&[0xa5, 0, 0xd0, 1, 0xea, 0x60]).cells[4].is_start());
}

#[test]
fn stack_register_roundtrips_preserve_only_proven_status() {
    // Save a relative native stack pointer, discard a temporary word, restore P.
    let b = [
        0x18, 0xfb, 0xc2, 0x30, 0x08, 0xba, 0x48, 0x9a, 0xe2, 0x20, 0x28, 0xa9, 1, 2, 0x60,
    ];
    assert_eq!(walk(&b).cells[11].size, 3);
    let mut fixed = vec![0x18, 0xfb, 0xc2, 0x30, 0xa9, 0, 3, 0x1b];
    fixed.extend_from_slice(&b[4..]);
    assert_eq!(walk(&fixed).cells[15].size, 3);
    let overwrite = [
        0x18, 0xfb, 0xc2, 0x30, 0x08, 0x83, 1, 0x28, 0xa9, 1, 2, 0x60,
    ];
    assert!(!walk(&overwrite).cells[8].is_start());
    let b = [
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 0, 3, 0x1b, 0x08, 0x3b, 0xaa, 0xa9, 0, 4, 0x1b, 0x9a, 0xe2,
        0x20, 0x28, 0xa9, 1, 2, 0x60,
    ];
    assert_eq!(walk(&b).cells[19].size, 3);
    let mut unknown = b;
    unknown[15] = 0xea;
    assert!(!walk(&unknown).cells[19].is_start());
    let b = [
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 0, 3, 0x1b, 0x08, 0xe2, 0x20, 0xa9, 0x20, 0x8d, 0, 3, 0x28,
        0xa9, 1, 0x60,
    ];
    assert_eq!(walk(&b).cells[17].size, 2);
}

#[test]
fn bounded_selector_and_table_survive_independent_writes_and_calls() {
    let mut b = vec![
        0x18, 0xfb, 0xc2, 0x30, 0x29, 1, 0, 0x0a, 0x18, 0x69, 2, 0, 0x85, 0x06, 0xa6, 6, 0xe8,
        0xca, 0xbd, 0x3e, 0x80, 0x85, 8, 0x20, 0x30, 0x80, 0x6c, 8, 0,
    ];
    b.resize(48, 0);
    b.extend([0x64, 0x10, 0x60]);
    b.resize(64, 0);
    b.extend([68, 0x80, 69, 0x80, 0x60, 0x60]);
    let d = walk(&b);
    assert!(d.cells[68].is_start() && d.cells[69].is_start());
    assert!(
        d.edges
            .iter()
            .any(|e| e.kind == "pointer_source" && e.source == 0x801a && e.target == 0x8015)
    );
    assert!(
        d.edges
            .iter()
            .any(|e| e.evidence == "pointer" && e.kind == "data" && e.target == 0x8040)
    );
    b[49] = 9;
    assert!(!walk(&b).cells[68].is_start());
    b[49] = 0x10;
    b[10] = 0xff;
    b[11] = 0xff;
    assert!(!walk(&b).cells[68].is_start());
}

#[test]
fn constructed_calls_require_the_matching_return() {
    // PEA continuation-1, JMP through a ROM word, RTS.
    let mut b = [0xf4, 5, 0x80, 0x6c, 7, 0x80, 0x60, 9, 0x80, 0x60];
    let d = walk(&b);
    assert!(d.edges.iter().any(|e| e.kind == "call"
        && e.evidence == "stack_call"
        && e.source == 0x8003
        && e.target == 0x8009));
    assert!(
        d.edges
            .iter()
            .any(|e| e.kind == "resume" && e.source == 0x8003 && e.target == 0x8006)
    );
    b[9] = 0xdb;
    let d = walk(&b);
    assert!(!d.cells[6].is_start() && !d.edges.iter().any(|e| e.kind == "call"));
    b[9] = 0x60;
    b[1] = 8;
    assert!(!walk(&b).edges.iter().any(|e| e.kind == "call"));
}

#[test]
fn pointer_joins_keep_only_agreeing_values_and_writers() {
    let mut a = super::facts::Facts::reset();
    let mut b = a.clone();
    let state = State::observed(false, 0);
    for (f, n) in [(&mut a, 1), (&mut b, 2)] {
        f.step(0x8000, cpu::decode(&[0xa9, n, 0x80], state).unwrap(), state);
        f.step(0x8003, cpu::decode(&[0x85, 8], state).unwrap(), state);
    }
    a.join(&b);
    assert_eq!(a.writer(8), Some(0x8003));
    assert_eq!(a.ram_value(8, false), None);
    a.step(0x8005, cpu::decode(&[0x9d, 0, 0], state).unwrap(), state);
    assert!(a.writer(8).is_none());
}
