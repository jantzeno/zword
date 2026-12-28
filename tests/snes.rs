//! Synthetic LoROMs only. Commercial input checks live in benchmarks/replay.
#[path = "common/native_fixtures.rs"]
mod fixtures;

use fixtures::{Scratch, snes};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn cli(root: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_zword"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn snes_width_pagination_and_mirrors() {
    let tmp = Scratch::new("snes-mode");
    let root = &tmp.0;
    let bytes = snes(&[
        0x18, 0xfb, 0xc2, 0x30, 0xa9, 0x34, 0x12, 0xe2, 0x20, 0xa2, 0x56, 0x78, 0xd0, 0xf6, 0x60,
    ]);
    fs::write(root.join("game.bin"), [&[0x42; 512][..], &bytes].concat()).unwrap();
    let inspect = cli(root, &["inspect", "game.bin"]);
    assert_eq!(inspect["kind"], "snes");
    assert_eq!(inspect["snes"]["prefix_bytes"], 512);
    assert_eq!(inspect["snes"]["checksum_valid"], true);
    let input = cli(root, &["import", "game.bin"]);
    let id = input["binary_id"].as_str().unwrap();
    let first = cli(root, &["instructions-at", id, "0x008000", "--count", "1"]);
    assert_eq!(first["instructions"][0]["file_offset"], 512);
    let next = cli(
        root,
        &[
            "instructions-at",
            id,
            "0x8001",
            "--count",
            "6",
            "--snes-mode",
            first["next_snes_mode"].as_str().unwrap(),
        ],
    );
    let rows = &next["instructions"];
    assert_eq!(rows[2]["bytes"], "a93412");
    assert_eq!(rows[4]["bytes"], "a25678");
    assert_eq!(rows[5]["target"], "0x8004");
    let unknown = cli(root, &["instructions-at", id, "0x808004"]);
    assert_eq!(unknown["reason"], "unknown_snes_width");
    assert_eq!(unknown["undecoded"]["file_offset"], 516);
    let narrow = cli(
        root,
        &[
            "instructions-at",
            id,
            "0x808004",
            "--snes-mode",
            "m8x16",
            "--count",
            "1",
        ],
    );
    assert_eq!(narrow["instructions"][0]["bytes"], "a934");
    let page = cli(
        root,
        &["read-native-bytes", id, "0x808004", "--length", "2"],
    );
    assert_eq!(page["file_offset"], 516);
    assert_eq!(
        cli(root, &["instructions-at", id, "0x7e8000"])["status"],
        "unsupported"
    );
}

#[test]
fn snes_traces_and_safe_export() {
    let tmp = Scratch::new("snes-export");
    let root = &tmp.0;
    let input = root.join("rom");
    // The call consumes its return address and dispatches indirectly.
    fs::write(
        &input,
        snes(&[
            0x22, 0x08, 0x80, 0, 0xea, 0xea, 0xea, 0xea, 0x7a, 0xdc, 0, 0, 0xa9, 0x34, 0x12, 0x60,
        ]),
    )
    .unwrap();
    let out = root.join("project");
    let trace = root.join("trace.tsv");
    let export = || {
        zword::snes::export(
            &root.join("store"),
            input.to_str().unwrap(),
            &out,
            Some(&trace),
        )
    };
    let header = "offset\topcode\tstatus_mx\temulation\n";
    for row in [
        "C\tA9\t00\t0\nC\tA9\t20\t0",
        "C\tAE\t00\t0",
        "C\tA9\t01\t0",
        "7FC0\t5A\t00\t0",
        "C\tA9\t00\t0\nD\t34\t00\t0",
    ] {
        fs::write(&trace, format!("{header}{row}")).unwrap();
        assert!(export().is_err(), "{row}");
        assert!(!out.exists());
    }
    let extended = "offset\topcode\tstatus_mx\temulation\tnext_offset\n";
    fs::write(&trace, format!("{extended}9\tDC\t00\t0\tC\n")).unwrap();
    assert!(export().is_err());
    assert!(!out.exists());
    fs::write(
        &trace,
        format!("{extended}C\tA9\t00\t0\t-\nC\tA9\t10\t0\t-\n9\tDC\t00\t0\tC\n"),
    )
    .unwrap();
    let summary = export().unwrap();
    assert_eq!(summary["observed_states"], 3);
    assert_eq!(summary["observed_successors"], 1);
    assert_eq!(summary["observed_starts"], 2);
    let listing = fs::read_to_string(out.join("src/bank0.asm")).unwrap();
    assert!(listing.contains("lda #$1234.w"));
    assert!(listing.contains(".db $EA, $EA, $EA, $EA"));
    assert!(listing.contains("indirect_transfer"));
    fs::write(out.join("Makefile"), "changed").unwrap();
    assert!(export().is_err());
    assert_eq!(fs::read_to_string(out.join("Makefile")).unwrap(), "changed");
}

#[test]
fn snes_all_opcodes_round_trip() {
    let tmp = Scratch::new("snes-opcodes");
    let root = &tmp.0;
    let mut code = vec![0; 4096];
    let mut trace = String::from("offset\topcode\tstatus_mx\temulation\n");
    for i in 0..512 {
        let pos = i * 8;
        code[pos..pos + 4].copy_from_slice(&[
            i as u8,
            if i < 256 { 0x45 } else { 0xf9 },
            0x23,
            0x81,
        ]);
        trace.push_str(&format!(
            "{pos:06X}\t{:02X}\t{:02X}\t0\n",
            i as u8,
            if i < 256 { 0 } else { 48 }
        ));
    }
    let mut rom = [&[42; 512][..], &snes(&code)].concat();
    rom[512 + 0x7fd5] = 0x30; // FastROM must keep its original speed byte.
    fs::write(root.join("rom"), &rom).unwrap();
    fs::write(root.join("trace"), trace).unwrap();
    let summary = cli(
        root,
        &[
            "snes-export",
            "rom",
            "--output",
            "project",
            "--trace",
            "trace",
        ],
    );
    assert_eq!(summary["observed_starts"], 512);
    if ["make", "wla-65816", "wlalink"]
        .iter()
        .all(|tool| Command::new(tool).arg("-h").output().is_ok())
    {
        let project = root.join("project");
        assert!(
            Command::new("make")
                .arg("-s")
                .current_dir(&project)
                .status()
                .unwrap()
                .success()
        );
        let rebuilt = fs::read(project.join("game.smc")).unwrap();
        assert_eq!(rebuilt.len(), rom.len());
        for (i, (a, b)) in rom.iter().zip(&rebuilt).enumerate() {
            assert_eq!(a, b, "file offset {i:#x}");
        }
    }
}

#[test]
fn saved_discovery_is_explicit_and_keeps_gaps_out_of_functions() {
    let tmp = Scratch::new("snes-navigation");
    let root = &tmp.0;
    // Branch across four data bytes into the second block of the reset routine.
    let bytes = snes(&[
        0x20, 10, 0x80, 0x80, 4, 0xea, 0xea, 0xea, 0xea, 0x60, 0x60, 0x20, 14, 0x80, 0x60,
    ]);
    fs::write(root.join("rom"), bytes).unwrap();
    let imported = cli(root, &["import", "rom"]);
    let id = imported["binary_id"].as_str().unwrap();
    let list = cli(root, &["functions", id, "--limit", "1"]);
    assert_eq!(list["total"], 2, "{list}");
    assert_eq!(list["next_offset"], 1);
    assert_eq!(
        cli(root, &["function-at", id, "0x808009"])["function"]["name"],
        "L000000"
    );
    assert_eq!(
        cli(root, &["function-at", id, "0x8006"])["match"],
        "unresolved"
    );
    assert_eq!(cli(root, &["find-function", id, "L00000A"])["total"], 1);
    assert_eq!(
        cli(root, &["callers", id, "0x80800a"])["callers"][0]["name"],
        "L000000"
    );
    assert_eq!(
        cli(root, &["callees", id, "L000000"])["callees"][0]["name"],
        "L00000A"
    );
    assert_eq!(
        cli(root, &["xrefs", id, "0x800a"])["references"][0]["site"],
        "0x8000"
    );
    fs::write(
        root.join("trace"),
        "offset\topcode\tstatus_mx\temulation\nB\t20\t30\t1\n",
    )
    .unwrap();
    let view = cli(root, &["snes-analyze", "rom", "--trace", "trace"]);
    let saved = view["binary_id"].as_str().unwrap();
    assert_ne!(saved, id);
    assert_eq!(view["coverage"]["functions"], 3);
    fs::write(root.join("trace"), "changed").unwrap();
    assert_eq!(cli(root, &["functions", saved])["total"], 3);
    assert_eq!(
        cli(root, &["function-coverage", id])["coverage"]["observed_starts"],
        0
    );
    assert_eq!(
        cli(root, &["instructions-at", saved, "0x8000", "--count", "1"])["instructions"][0]["bytes"],
        "200a80"
    );
    assert_eq!(
        cli(root, &["snes-export", saved, "--output", "saved"])["observed_starts"],
        1
    );
}

#[test]
fn superfx_launch_navigation_delay_slot_and_rebuild() {
    let tmp = Scratch::new("snes-superfx");
    let root = &tmp.0;
    let mut rom = snes(&[
        0x18, 0xfb, 0xc2, 0x10, 0xa9, 0, 0x8d, 0x34, 0x30, 0xa2, 0x20, 0x80, 0x8e, 0x1e, 0x30, 0x60,
    ]);
    rom[0x7fd6] = 0x13;
    // ALT1, LMS, LINK #4, IWT R15, NOP in the delay slot, STOP.
    rom[32..41].copy_from_slice(&[0x3d, 0xa0, 4, 0x94, 0xff, 0x30, 0x80, 1, 0]);
    rom[48..50].copy_from_slice(&[0x9b, 1]);
    fs::write(root.join("rom"), &rom).unwrap();
    let saved = cli(root, &["snes-analyze", "rom"]);
    let cpu = saved["binary_id"].as_str().unwrap();
    let fx = saved["superfx_binary_id"].as_str().unwrap();
    assert_ne!(cpu, fx);
    let fx_code = cli(root, &["decompile", fx, "0x8020", "--detail", "full"]);
    let code = fx_code["pseudocode"].as_str().unwrap();
    assert!(
        code.contains("R0 = gsu_load16(RAMBR, 0x0008)") && code.contains("L000030()"),
        "{code}"
    );
    assert_eq!(
        cli(root, &["function-at", fx, "0x8028"])["function"]["name"],
        "L000020"
    );
    assert_eq!(cli(root, &["functions", fx])["total"], 2);
    assert_eq!(
        cli(root, &["function-at", cpu, "0x8020"])["match"],
        "unresolved"
    );
    assert_eq!(
        cli(root, &["function-at", fx, "0x27"])["function"]["name"],
        "L000020"
    );
    assert_eq!(
        cli(root, &["callers", fx, "0x8020"])["callers"][0]["architecture"],
        "65c816"
    );
    assert_eq!(
        cli(root, &["callees", cpu, "0x8000"])["callees"][0]["name"],
        "L000020"
    );
    assert_eq!(
        cli(root, &["callees", fx, "0x8020"])["callees"][0]["name"],
        "L000030"
    );
    assert_eq!(
        cli(root, &["xrefs", fx, "0x8020"])["references"][0]["kind"],
        "launch"
    );
    let first = cli(root, &["instructions-at", fx, "0x8020", "--count", "1"]);
    assert_eq!(first["architecture"], "superfx");
    let next = cli(
        root,
        &[
            "instructions-at",
            fx,
            "0x8021",
            "--count",
            "1",
            "--snes-mode",
            first["next_snes_mode"].as_str().unwrap(),
        ],
    );
    assert_eq!(next["instructions"][0]["instruction"], "lms r0,($0008)");
    let export = cli(root, &["snes-export", fx, "--output", "project"]);
    assert_eq!(
        export["superfx_instructions"],
        saved["superfx_instructions"]
    );
    if ["make", "wla-65816", "wla-superfx", "wlalink"]
        .iter()
        .all(|tool| Command::new(tool).arg("-h").output().is_ok())
    {
        let project = root.join("project");
        assert!(
            Command::new("make")
                .arg("-s")
                .current_dir(&project)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read(project.join("game.smc")).unwrap(), rom);
    }
}

#[test]
fn snes_review_is_atomic_shared_and_replayable() {
    let tmp = Scratch::new("snes-review");
    let root = &tmp.0;
    let mut bytes = snes(&[
        0x7c, 0x04, 0x80, 0xea, 0x08, 0x80, 0, 0, 0x60, 0xea, 0x60, 0, 1, 0,
    ]);
    bytes[0x7fd6] = 0x13;
    fs::write(root.join("rom"), &bytes).unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let id = view["binary_id"].as_str().unwrap();
    let fx = view["superfx_binary_id"].as_str().unwrap();
    let raw = view["parent_binary_id"].as_str().unwrap();
    let pending = cli(root, &["snes-candidates", id, "--limit", "1"]);
    assert!(pending["candidates"][0]["target"].is_null());
    assert_eq!(pending["candidates"][0]["pointer"], "0x8004");
    assert!(pending["candidates"][0]["opcode"].is_string());
    assert!(pending["candidates"][0]["missing_evidence"].is_string());
    let edit = r#"[{"kind":"table","key":"table","address":"8004","site":"8000","count":1,"width":2},
        {"kind":"label","key":"name","address":"8008","name":"Draw"},
        {"kind":"comment","key":"note","address":"8008","text":"display"},
        {"kind":"entry","key":"entry","address":"8009","mode":"m8x8"},
        {"kind":"data","key":"pad","address":"800b","length":1}]"#;
    assert_eq!(
        cli(
            root,
            &[
                "snes-refine",
                id,
                "--edits",
                edit,
                "--expected-revision",
                "0"
            ]
        )["revision"],
        1
    );
    assert_eq!(cli(root, &["snes-candidates", id])["total"], 0);
    assert_eq!(
        cli(root, &["function-at", id, "0x8008"])["function"]["name"],
        "Draw"
    );
    assert_eq!(cli(root, &["functions", raw])["total"], 1);
    let fxedit = r#"[{"kind":"entry","key":"entry","address":"800c","mode":"gsu-0000"}]"#;
    assert_eq!(
        cli(root, &["snes-refine", fx, "--edits", fxedit])["revision"],
        2
    );
    assert_eq!(cli(root, &["functions", fx])["total"], 1);
    for (rev, edits) in [
        (1, edit),
        (
            2,
            r#"[{"kind":"data","key":"err","address":"fff0","length":2}]"#,
        ),
        (
            2,
            r#"[{"kind":"data","key":"err","address":"800c","length":2}]"#,
        ),
    ] {
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_zword"))
                .current_dir(root)
                .args([
                    "snes-refine",
                    id,
                    "--edits",
                    edits,
                    "--expected-revision",
                    &rev.to_string()
                ])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert_eq!(
        cli(
            root,
            &[
                "snes-refine",
                id,
                "--edits",
                r#"[{"key":"name","kind":"remove"}]"#
            ]
        )["revision"],
        3
    );
    assert_eq!(
        cli(
            root,
            &["snes-export", id, "--revision", "2", "--output", "p"]
        )["revision"],
        2
    );
    let asm = fs::read_to_string(root.join("p/src/bank0.asm")).unwrap();
    assert!(asm.contains("; display\nDraw:\nL000008:"));
    if Command::new("wla-superfx").output().is_ok() {
        assert!(
            Command::new("make")
                .current_dir(root.join("p"))
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read(root.join("p/game.smc")).unwrap(), bytes);
    }
}

#[test]
fn snes_io_requires_proven_banks_and_tracks_dma() {
    let tmp = Scratch::new("snes-io");
    let root = &tmp.0;
    let mut program = vec![];
    for (i, v) in [0, 0x18, 0x20, 0x80, 0].into_iter().enumerate() {
        program.extend([0xa9, v, 0x8d, i as u8, 0x43]);
    }
    program.extend([0xa9, 1, 0x8d, 0x0b, 0x42, 0x60]);
    fs::write(root.join("rom"), snes(&program)).unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let id = view["binary_id"].as_str().unwrap();
    let window = cli(root, &["instructions-at", id, "0x8000", "--count", "2"]);
    assert_eq!(window["instructions"][1]["target_name"], "DMAP0");
    let answer = cli(root, &["decompile", id, "0x8000"]);
    let code = answer["pseudocode"].as_str().unwrap();
    assert!(
        code.contains("DMA source 0x008020") && code.contains("DMA destination VMDATAL"),
        "{code}"
    );
    for reg in ["0x802118", "VMDATAL"] {
        assert_eq!(
            cli(root, &["xrefs", id, reg])["references"][0]["access"],
            "dma_write"
        );
    }
    assert_eq!(
        cli(root, &["xrefs", id, "0x8020"])["references"][0]["evidence"],
        "dma_source"
    );
}

#[test]
fn snes_pseudocode_has_gaps_and_pinned_evidence() {
    let tmp = Scratch::new("snes-pseudo");
    let root = &tmp.0;
    fs::write(
        root.join("rom"),
        snes(&[0xa9, 0x2a, 0x8d, 0, 0x21, 0x48, 0x6c, 0, 0]),
    )
    .unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let id = view["binary_id"].as_str().unwrap();
    let answer = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    let text = answer["pseudocode"].as_str().unwrap_or("");
    assert!(
        text.contains("A8 = 0x2A") && text.contains("INIDISP") && text.contains("gap"),
        "{answer}"
    );
    let pin = answer["decompilation"]["artifact_id"].as_str().unwrap();
    let saved = cli(root, &["read-decompilation", id, "0x8000", pin]);
    assert_eq!(saved["lines"][0]["source"]["bytes"], "a92a");
}

#[test]
fn snes_spc_snapshot_preserves_metadata_and_aram() {
    let tmp = Scratch::new("spc-view");
    let root = &tmp.0;
    let mut raw = vec![0u8; 0x10210];
    raw[..35].copy_from_slice(b"SNES-SPC700 Sound File Data v0.30\x1a\x1a");
    raw[37..39].copy_from_slice(&0x200u16.to_le_bytes());
    raw[0x300..0x30a].copy_from_slice(&[0x3f, 6, 2, 0xe8, 0x11, 0x6f, 0x20, 0xc4, 0xf3, 0x6f]);
    raw[0x10208] = 0x42;
    // Exercise each opcode in a separate reviewed entry, with STOP padding.
    raw[0x1100..0x1900].fill(0xff);
    let mut edits = Vec::new();
    for code in 0..256usize {
        let p = 0x1100 + 8 * code;
        raw[p..p + 3].copy_from_slice(&[code as u8, 0x45, 0xe3]);
        edits.push(serde_json::json!({"kind":"entry","key":format!("op{code}"),"address":format!("{:x}",p-256)}));
    }
    fs::write(root.join("dump.spc"), &raw).unwrap();
    let saved = cli(root, &["snes-analyze", "dump.spc"]);
    let id = saved["binary_id"].as_str().unwrap();
    assert_eq!(saved["architecture"], "spc700");
    let code = cli(root, &["decompile", id, "0x206"]);
    assert!(
        code["pseudocode"]
            .as_str()
            .unwrap()
            .contains("write8(DSPDATA, A)"),
        "{code}"
    );
    assert_eq!(cli(root, &["functions", id])["total"], 2);
    assert_eq!(
        cli(root, &["xrefs", id, "DSPDATA"])["references"][0]["site"],
        "0x207"
    );
    let row = cli(root, &["instructions-at", id, "0x200", "--count", "1"]);
    assert_eq!(row["instructions"][0]["target"], "0x206");
    assert_eq!(row["instructions"][0]["file_offset"], 0x300);
    assert_eq!(cli(root, &["callers", id, "0x206"])["total"], 1);
    cli(
        root,
        &[
            "snes-refine",
            id,
            "--edits",
            &serde_json::to_string(&edits).unwrap(),
        ],
    );
    assert!(
        cli(root, &["snes-export", id, "--output", "p"])["instructions"]
            .as_u64()
            .unwrap()
            >= 256
    );
    if Command::new("wla-spc700").output().is_ok() {
        let result = Command::new("make")
            .current_dir(root.join("p"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read(root.join("p/snapshot.spc")).unwrap(), raw);
    }
}

#[test]
fn snes_sa1_reset_dispatch_uses_a_distinct_processor_view() {
    let tmp = Scratch::new("snes-sa1");
    let root = &tmp.0;
    let mut raw = snes(&[
        0xa9, 0x20, 0x8d, 3, 0x22, 0xa9, 0x80, 0x8d, 4, 0x22, 0x9c, 0, 0x22, 0x60,
    ]);
    raw[0x7fd5..0x7fd7].copy_from_slice(&[0x23, 0x35]);
    raw[0x20..0x26].copy_from_slice(&[0xa9, 2, 0x8d, 9, 0x22, 0x60]);
    fs::write(root.join("rom"), &raw).unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let id = view["binary_id"].as_str().unwrap();
    let sa = view["sa1_binary_id"].as_str().unwrap();
    assert_eq!(view["sa1_instructions"], 3);
    let code = cli(root, &["decompile", sa, "0xc00020"]);
    assert!(
        code["pseudocode"].as_str().unwrap().contains("A8 = 0x2"),
        "{code}"
    );
    assert_eq!(
        cli(root, &["function-at", sa, "0xc00020"])["function"]["architecture"],
        "sa1"
    );
    assert_eq!(
        cli(root, &["function-at", id, "0x8020"])["match"],
        "unresolved"
    );
    assert_eq!(
        cli(
            root,
            &[
                "instructions-at",
                sa,
                "0x8020",
                "--snes-mode",
                "emulation",
                "--count",
                "1"
            ]
        )["architecture"],
        "sa1"
    );
    assert_eq!(
        cli(root, &["callers", sa, "0x8020"])["callers"][0]["architecture"],
        "65c816"
    );
    assert_eq!(
        cli(root, &["xrefs", sa, "SCNT"])["references"][0]["access"],
        "write"
    );
    assert_eq!(
        cli(root, &["instructions-at", sa, "0x408000"])["status"],
        "unsupported"
    );
}

#[test]
fn snes_wram_copy_is_bounded_and_review_targets_are_processor_specific() {
    let tmp = Scratch::new("snes-copy");
    let root = &tmp.0;
    let mut raw = snes(&[
        0x5c, 0, 0x10, 0x7e, 0, 0, 0, 0, 0xea, 0xea, 0xea, 0, 0x98, 1, 0, 0, 0,
    ]);
    raw[0x7fd6] = 0x13;
    fs::write(root.join("rom"), raw).unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let cpu = view["binary_id"].as_str().unwrap();
    let fx = view["superfx_binary_id"].as_str().unwrap();
    assert_eq!(
        cli(root, &["snes-candidates", cpu])["candidates"][0]["reason"],
        "unmapped_target"
    );
    cli(
        root,
        &[
            "snes-refine",
            cpu,
            "--edits",
            r#"[{"kind":"map","key":"copy","address":"8008","target":"7e1000","length":2}]"#,
        ],
    );
    assert_eq!(
        cli(root, &["function-at", cpu, "0x7e1001"])["match"],
        "body"
    );
    assert_eq!(
        cli(root, &["function-at", cpu, "0x7e1002"])["match"],
        "unresolved"
    );
    cli(
        root,
        &[
            "snes-refine",
            fx,
            "--edits",
            r#"[{"kind":"entry","key":"start","address":"800c"}]"#,
        ],
    );
    let edit = r#"[{"kind":"target","key":"jump","address":"800c","target":"8010"}]"#;
    assert!(
        !Command::new(env!("CARGO_BIN_EXE_zword"))
            .current_dir(root)
            .args(["snes-refine", cpu, "--edits", edit])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        cli(root, &["snes-refine", fx, "--edits", edit])["revision"],
        3
    );
    assert_eq!(
        cli(root, &["xrefs", fx, "0x8010"])["references"][0]["evidence"],
        "gsu_review"
    );
}

#[test]
fn snes_structured_branch_loop_and_instruction_view() {
    let tmp = Scratch::new("snes-structure");
    let root = &tmp.0;
    for (bytes, expected) in [
        (
            &[0xc9, 3, 0xd0, 4, 0xa2, 1, 0x80, 2, 0xa2, 2, 0x60][..],
            "if (A8 == 0x3) {",
        ),
        (
            &[
                0xa2, 0, 0xbd, 0x20, 0x80, 0x8d, 0x18, 0x21, 0xe8, 0xe0, 4, 0x90, 0xf5, 0x60,
            ],
            "for (X8 = 0; X8 < 0x4; X8++) {",
        ),
        (
            &[0xe0, 1, 0xd0, 6, 0xc9, 2, 0xd0, 2, 0xa0, 3, 0x60],
            "if (X8 == 0x1 && A8 == 0x2) {",
        ),
        (&[0xca, 0xd0, 0xfd, 0x60], "while (X8 != 0);"),
        (&[0xc9, 2, 0xf0, 2, 0xa9, 3, 0x60], "if (A8 == 0x2) return;"),
        (
            &[0xe0, 3, 0xb0, 3, 0xe8, 0x80, 0xf9, 0x60],
            "while (X8 < 0x3) {",
        ),
    ] {
        fs::write(root.join("rom"), snes(bytes)).unwrap();
        let view = cli(root, &["snes-analyze", "rom"]);
        let id = view["binary_id"].as_str().unwrap();
        let normal = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
        let text = normal["pseudocode"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
        if bytes[0] == 0xa2 {
            let refs = cli(root, &["xrefs", id, "data_000020"]);
            assert!(
                refs["references"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["evidence"] == "indexed_base")
            );
            assert!(
                text.contains("data_000020[X]") && text.contains("VMDATAL"),
                "{text}"
            );
        }
        if bytes.starts_with(&[0xc9, 3]) {
            assert!(text.contains("} else {"), "{text}");
            let proof = cli(
                root,
                &["decompile", id, "0x8000", "--detail", "full", "--evidence"],
            );
            let branch = &proof["lines"][1];
            assert_eq!(branch["source"]["bytes"], "c903", "{branch}");
            assert_eq!(branch["control_address"], "0x8002", "{branch}");
            assert!(text.contains("inputs A"));
        }
        let raw = cli(
            root,
            &[
                "decompile",
                id,
                "0x8000",
                "--snes-style",
                "instruction",
                "--detail",
                "full",
            ],
        );
        assert!(
            raw["pseudocode"].as_str().unwrap().contains("goto L"),
            "{raw}"
        );
        let pin = normal["decompilation"]["artifact_id"].as_str().unwrap();
        assert_ne!(pin, raw["decompilation"]["artifact_id"]);
        let page = cli(root, &["read-decompilation", id, "0x8000", pin]);
        let graph = page["graph_artifact_id"].as_str().unwrap();
        let replay = cli(
            root,
            &[
                "decompile-id",
                id,
                "--address",
                "0x8000",
                "--graph-artifact-id",
                graph,
            ],
        );
        assert_eq!(replay["artifact_id"], pin, "{replay}");
    }
}

#[test]
fn snes_reviewed_switch_and_pinned_names() {
    let tmp = Scratch::new("snes-pin");
    let root = &tmp.0;
    fs::write(
        root.join("rom"),
        snes(&[0x7c, 4, 0x80, 0xea, 8, 0x80, 9, 0x80, 0x60, 0x60]),
    )
    .unwrap();
    let saved = cli(root, &["snes-analyze", "rom"]);
    let id = saved["binary_id"].as_str().unwrap();
    let edits = r#"[{"kind":"table","key":"jump","site":"8000","address":"8004","count":2,"width":2},
        {"kind":"label","key":"name","address":"8008","name":"Update"},
        {"kind":"comment","key":"note","address":"8000","text":"dispatch"}]"#;
    cli(root, &["snes-refine", id, "--edits", edits]);
    let a = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    let code = a["pseudocode"].as_str().unwrap();
    for s in [
        "switch (",
        "goto Update;",
        "goto L000009;",
        "unknown_target()",
        "dispatch",
    ] {
        assert!(code.contains(s), "{code}");
    }
    let pin = &a["decompilation"];
    cli(
        root,
        &[
            "snes-refine",
            id,
            "--edits",
            r#"[{"kind":"label","key":"name","address":"8008","name":"Refresh"}]"#,
        ],
    );
    let now = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    assert!(
        now["pseudocode"]
            .as_str()
            .unwrap()
            .contains("goto Refresh;")
    );
    let replay = cli(
        root,
        &[
            "decompile-id",
            id,
            "--address",
            "0x8000",
            "--graph-artifact-id",
            pin["graph_artifact_id"].as_str().unwrap(),
        ],
    );
    assert_eq!(replay["artifact_id"], pin["artifact_id"]);
}

#[test]
fn snes_native_stack_ram_and_ambiguous_state() {
    let tmp = Scratch::new("snes-ram");
    let root = &tmp.0;
    fs::write(
        root.join("rom"),
        snes(&[
            0x18, 0xfb, 0xc2, 0x30, 0x48, 0xa3, 1, 0x85, 0x10, 0x68, 0x28, 0xa5, 0x20, 0x60,
        ]),
    )
    .unwrap();
    let saved = cli(root, &["snes-analyze", "rom"]);
    let id = saved["binary_id"].as_str().unwrap();
    cli(
        root,
        &[
            "annotate",
            id,
            "--kind",
            "global_name",
            "--address",
            "0x7e0010",
            "--value",
            "score",
        ],
    );
    let a = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    let code = a["pseudocode"].as_str().unwrap();
    for part in [
        "push16(A16)",
        "read16(local_2",
        "write16(score, A16)",
        "pop16()",
        "/* gap */",
    ] {
        assert!(code.contains(part), "{code}");
    }
    assert!(!code.contains("ambiguous register width"));
    let audit = cli(
        root,
        &[
            "decompile",
            id,
            "0x8000",
            "--snes-style",
            "instruction",
            "--detail",
            "full",
        ],
    );
    assert!(
        audit["pseudocode"]
            .as_str()
            .unwrap()
            .contains("ambiguous register width")
    );
    let raw = cli(root, &["decompile", id, "0x8000", "--no-annotations"]);
    assert!(
        raw["pseudocode"]
            .as_str()
            .unwrap()
            .contains("write16(0x7E0010")
    );
}

#[test]
fn snes_asset_capture_review_and_local_gallery() {
    let tmp = Scratch::new("snes-assets");
    let root = &tmp.0;
    let mut b = vec![0u8; 128];
    b[..4].copy_from_slice(&[0xad, 0x40, 0x80, 0x60]);
    b[16] = 128;
    b[32..40].copy_from_slice(&[0, 0, 31, 0, 224, 3, 0, 124]);
    b[40..42].copy_from_slice(&[0, 64]);
    b[42] = 1;
    b[64..72].copy_from_slice(b"Example\0");
    b[72..78].copy_from_slice(&[254, 7, 254, 2, 254, 0]);
    let rom = snes(&b);
    fs::write(root.join("rom"), &rom).unwrap();
    let view = cli(root, &["snes-analyze", "rom"]);
    let id = view["binary_id"].as_str().unwrap();
    let fail = |args: &[&str]| {
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_zword"))
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success(),
            "{args:?}"
        );
    };
    let mut capture = serde_json::json!({"version":1,"binary_id":view["parent_binary_id"],"events":[{"processor":"65c816","pc":32768,"offset":32,"length":8,"space":"cgram","target":0,"access":"transfer","bytes":"00001f00e003007c"}]});
    fs::write(root.join("capture"), capture.to_string()).unwrap();
    let captured = cli(root, &["snes-analyze", "rom", "--capture", "capture"]);
    let other = captured["binary_id"].as_str().unwrap();
    assert_ne!(id, other);
    for (v, n) in [(id, 0), (other, 1)] {
        assert_eq!(
            cli(root, &["snes-assets", v, "--evidence", "observed"])["total"],
            n
        );
    }
    capture["events"][0]["offset"] = serde_json::json!(33);
    fs::write(root.join("bad"), capture.to_string()).unwrap();
    fail(&["snes-analyze", "rom", "--capture", "bad"]);
    let candidate = cli(root, &["snes-assets", id, "--kind", "text"]);
    assert_eq!(candidate["total"], 1, "{candidate}");
    let reject =
        serde_json::json!([{"key":"ignore","kind":"reject","asset":candidate["assets"][0]["key"]}]);
    cli(root, &["snes-refine", id, "--edits", &reject.to_string()]);
    assert_eq!(
        cli(root, &["snes-assets", id, "--kind", "text"])["total"],
        0
    );
    assert_eq!(
        cli(
            root,
            &["snes-assets", id, "--kind", "text", "--revision", "0"]
        )["total"],
        1
    );
    let edits = r#"[
    {"key":"tiles","kind":"asset","address":"8010","length":16,"format":"tiles2","params":{"palette":"cpu-colors"}},
    {"key":"colors","kind":"asset","address":"8020","length":8,"format":"palette"},
    {"key":"map","kind":"asset","address":"8028","length":2,"format":"tilemap","params":{"tiles":"cpu-tiles","palette":"cpu-colors","width":1}},
    {"key":"sound","kind":"asset","address":"802a","length":9,"format":"brr"},
    {"key":"msg","kind":"asset","address":"8040","length":8,"format":"text"},
    {"key":"numbers","kind":"asset","address":"8048","length":6,"format":"table","params":{"compression":"byte_rle"}},
    {"key":"shared","kind":"asset","address":"8020","length":4,"format":"raw"},
    {"key":"overlap","kind":"asset","address":"8000","length":2,"format":"raw"},
    {"key":"broken","kind":"asset","address":"8050","length":4,"format":"tiles8"}
    ]"#;
    cli(root, &["snes-refine", id, "--edits", edits]);
    let ranges = cli(root, &["snes-data", id, "--limit", "1"]);
    let coverage = &ranges["coverage"];
    // Four bytes of the palette are shared. One text byte has an independent read.
    assert_eq!(coverage["shared_bytes"], 5);
    let read = cli(
        root,
        &[
            "snes-assets",
            id,
            "--address",
            "8040",
            "--evidence",
            "inferred",
        ],
    );
    assert_eq!(read["assets"][0]["length"], 1);
    assert_eq!(read["assets"][0]["source"], "operand_read");
    assert_eq!(coverage["conflict_bytes"], 2);
    assert_eq!(
        coverage["by_kind"]
            .as_object()
            .unwrap()
            .values()
            .map(|v| v.as_u64().unwrap())
            .sum::<u64>(),
        rom.len() as u64
    );
    assert_eq!(ranges["next_offset"], 1);
    let annotated = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    assert!(
        annotated["pseudocode"]
            .as_str()
            .unwrap()
            .contains("asset cpu-msg"),
        "{annotated}"
    );
    let detail = cli(root, &["snes-asset", id, "cpu-msg"]);
    assert_eq!(detail["references"][0]["function"], "L000000");
    assert_eq!(
        cli(root, &["xrefs", id, "cpu-msg"])["references"],
        detail["references"]
    );
    let original = cli(root, &["snes-extract", id, "--output", "gallery"]);
    assert_eq!(original["diagnostics"], 1, "{original}");
    fail(&["snes-extract", id, "--output", "gallery"]);
    let read = |name: &str| fs::read(root.join("gallery").join(name)).unwrap();
    assert_eq!(read("raw/cpu-msg.bin"), b"Example\0");
    assert_eq!(read("text/cpu-msg.txt"), b"Example");
    assert_eq!(read("raw/cpu-numbers.decoded"), [7, 7, 7]);
    assert_eq!(
        read("tables/cpu-numbers.csv"),
        b"index,value\n0,7\n1,7\n2,7\n"
    );
    assert_eq!(&read("audio/cpu-sound.wav")[..4], b"RIFF");
    assert!(read("tilemaps/cpu-map.png").starts_with(b"\x89PNG"));
    assert!(read("palettes/cpu-colors.png").starts_with(b"\x89PNG"));
    assert!(read("graphics/cpu-tiles.png").starts_with(b"\x89PNG"));
    assert_eq!(read("raw/cpu-broken.bin"), [0; 4]);
    assert!(!root.join("gallery/raw/cpu-overlap.bin").exists());
    let html = String::from_utf8(read("index.html")).unwrap();
    assert!(
        html.contains("raw/cpu-msg.bin")
            && html.contains("cpu-colors")
            && !html.contains("https://")
    );
    cli(root, &["snes-extract", id, "--output", "again"]);
    assert_eq!(
        read("manifest.json"),
        fs::read(root.join("again/manifest.json")).unwrap()
    );
    assert_eq!(
        cli(root, &["snes-extract", id, "cpu-map", "--output", "single"])["assets"],
        3
    );
}

#[test]
fn snes_structural_previews_and_explicit_raw_fallback() {
    let tmp = Scratch::new("snes-layouts");
    let root = &tmp.0;
    let mut input = vec![0; 0x500];
    input[0] = 0x60;
    input[0x10..0x14].copy_from_slice(&[0x10, 0x80, 0x20, 0x80]);
    input[0x20..0x24].copy_from_slice(&[1, 0, 0, 1]);
    input[0x30..0x34].copy_from_slice(&[0, 0x12, 9, 0x12]);
    input[0x40..0x45].copy_from_slice(&[0, 3, 0x82, 0, 0]);
    input[0x45] = 255;
    input[0x50] = 3;
    input[0x100..0x104].copy_from_slice(&[255, 8, 0, 0xc0]);
    input[0x300] = 3;
    fs::write(root.join("rom"), snes(&input)).unwrap();
    let saved = cli(root, &["snes-analyze", "rom"]);
    let id = saved["binary_id"].as_str().unwrap();
    let edits = r#"[
      {"key":"dir","kind":"asset","address":"8010","length":4,"format":"script","params":{"bank":128}},
      {"key":"terrain","kind":"asset","address":"8020","length":4,"format":"level","params":{"width":2,"height":2,"tiles":"cpu-tiles"}},
      {"key":"samples","kind":"asset","address":"8030","length":4,"format":"directory"},
      {"key":"stream","kind":"asset","address":"8040","length":6,"format":"raw","params":{"compression":"lc_lz2"}},
      {"key":"loop","kind":"asset","address":"8050","length":9,"format":"brr","params":{"loop_offset":0}},
      {"key":"tiles","kind":"asset","address":"8080","length":64,"format":"tiles4"},
      {"key":"sprites","kind":"asset","address":"8100","length":544,"format":"oam","params":{"tiles":"cpu-tiles"}},
      {"key":"packed","kind":"asset","address":"8400","length":64,"format":"mode7"},
      {"key":"unmapped","kind":"asset","address":"8440","length":64,"format":"tilemap","params":{"width":4,"tiles":"cpu-missing"}}
    ]"#;
    cli(root, &["snes-refine", id, "--edits", edits]);
    let result = cli(root, &["snes-extract", id, "--output", "out"]);
    assert_eq!(result["diagnostics"], 1);
    let read = |p: &str| fs::read(root.join("out").join(p)).unwrap();
    let json = |p: &str| serde_json::from_slice::<Value>(&read(p)).unwrap();
    assert_eq!(json("scripts/cpu-dir.json")["values"][1], 0x808020);
    assert_eq!(
        json("levels/cpu-terrain.json")["cells"],
        serde_json::json!([1, 0, 0, 1])
    );
    assert_eq!(json("audio/cpu-samples.json")[0]["loop"], 0x1209);
    assert_eq!(read("raw/cpu-stream.decoded"), [3, 3, 3, 3]);
    let first = &json("sprites/cpu-sprites.json")[0];
    assert_eq!(first["x"], -1);
    assert_eq!(first["large"], true);
    assert_eq!(first["flip_x"], true);
    assert_eq!(first["flip_y"], true);
    for path in [
        "sprites/cpu-sprites.png",
        "graphics/cpu-packed.png",
        "levels/cpu-terrain.png",
    ] {
        assert!(read(path).starts_with(b"\x89PNG"));
    }
    let info = cli(root, &["snes-asset", id, "cpu-loop"]);
    assert_eq!(info["decoded"]["audio"]["loop_sample"], 0);
    assert_eq!(read("raw/cpu-unmapped.bin"), vec![0; 64]);
    assert!(!root.join("out/tilemaps/cpu-unmapped.png").exists());
}

#[test]
fn shared_interrupt_entry_modes_are_local_to_the_pin() {
    let tmp = Scratch::new("snes-shared-mode");
    let root = &tmp.0;
    let mut rom = snes(&[0x60, 0xc2, 0x30, 0x48, 0xda, 0x40]);
    for p in [0x7fea, 0x7ffa] {
        rom[p..p + 2].copy_from_slice(&0x8001u16.to_le_bytes());
    }
    fs::write(root.join("rom"), rom).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let id = v["binary_id"].as_str().unwrap();
    let decompile = |mode: Option<&str>| {
        let mut args = vec!["decompile", id, "0x8001", "--detail", "full"];
        if let Some(mode) = mode {
            args.extend(["--snes-mode", mode])
        }
        cli(root, &args)
    };
    assert!(
        !Command::new(env!("CARGO_BIN_EXE_zword"))
            .current_dir(root)
            .args(["decompile", id, "0x8000", "--snes-mode", "m16x16"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let shared = decompile(None);
    let native = decompile(Some("m8x8"));
    let emulation = decompile(Some("emulation"));
    assert!(shared["pseudocode"].as_str().unwrap().contains("/* gap */"));
    for (output, width) in [(&native, 16), (&emulation, 8)] {
        assert!(
            output["pseudocode"]
                .as_str()
                .unwrap()
                .contains(&format!("push{width}(A{width})")),
            "{output}"
        );
    }
    assert_ne!(
        native["decompilation"]["artifact_id"],
        emulation["decompilation"]["artifact_id"]
    );
    assert_eq!(
        shared["decompilation"]["artifact_id"],
        decompile(None)["decompilation"]["artifact_id"]
    );
}

#[test]
fn capture_states_and_unbounded_streams_are_view_local() {
    let tmp = Scratch::new("snes-capture-states");
    let root = &tmp.0;
    let mut rom = snes(&[0x60, 0x7c, 0x20, 0x80]);
    rom[0x22..0x24].copy_from_slice(&0x8010u16.to_le_bytes());
    rom[0x10] = 0x60;
    rom[64..70].copy_from_slice(&[254, 7, 254, 2, 254, 0]);
    fs::write(root.join("rom"), rom).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let evidence = serde_json::json!({"version":2,"binary_id":v["parent_binary_id"],
        "states":[{"pc":32769,"opcode":124,"emulation":false,"status":0,"x":2,"dp":0,"db":0}],
        "streams":[{"offset":64,"decoded_length":3,"pc":32769}]});
    let args = ["snes-analyze", "rom", "--capture", "observations"];
    fs::write(root.join("observations"), evidence.to_string()).unwrap();
    let saved = cli(root, &args);
    let id = saved["binary_id"].as_str().unwrap();
    assert_eq!(saved["coverage"]["instructions"], 3, "{saved}");
    assert_eq!(
        cli(root, &["snes-analyze", "rom"])["coverage"]["instructions"],
        1
    );
    let rows = cli(root, &["snes-assets", id, "--address", "0x8040"]);
    let rows = rows["assets"].as_array().unwrap();
    let stream = rows.iter().find(|a| a["length"].is_null()).unwrap();
    assert!(
        rows.iter()
            .any(|a| a["params"]["compression"] == "byte_rle" && a["length"] == 6)
    );
    assert!(
        !Command::new(env!("CARGO_BIN_EXE_zword"))
            .current_dir(root)
            .args([
                "snes-extract",
                id,
                stream["key"].as_str().unwrap(),
                "--output",
                "bad"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!root.join("bad").exists());
    cli(
        root,
        &[
            "snes-extract",
            id,
            "--include-candidates",
            "--output",
            "bulk",
        ],
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("bulk/manifest.json")).unwrap()).unwrap();
    let exported = manifest["assets"].as_array().unwrap();
    assert!(
        exported
            .iter()
            .all(|a| a["key"] != stream["key"] && a["length"].is_u64())
    );
    assert!(
        exported
            .iter()
            .any(|a| a["offset"] == 64 && a["length"] == 6)
    );
    assert!(
        !exported
            .iter()
            .any(|a| a["offset"] == 64 && a["length"] == 1)
    );
    let export = cli(root, &["snes-export", id, "--output", "project"]);
    assert_eq!(export["instructions"], 3);
    for change in [
        serde_json::json!({"opcode":0}),
        serde_json::json!({"next_pc":0}),
        serde_json::json!({"status":16,"x":256}),
        serde_json::json!({"status_mask":32}),
    ] {
        let mut evidence = evidence.clone();
        evidence["states"][0]
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        fs::write(root.join("observations"), evidence.to_string()).unwrap();
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_zword"))
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn indirect_hdma_separates_table_and_payload() {
    let tmp = Scratch::new("snes-hdma");
    let root = &tmp.0;
    let mut b = vec![];
    for (reg, value) in [
        (0x4300u16, 0x42),
        (0x4301, 0x22),
        (0x4302, 0),
        (0x4303, 0x81),
        (0x4304, 0),
        (0x4307, 0),
        (0x420c, 1),
    ] {
        b.extend([0xa9, value, 0x8d, reg as u8, (reg >> 8) as u8]);
    }
    b.push(0x60);
    b.resize(256, 0);
    b.extend([0x82, 0x20, 0x81, 0]);
    fs::write(root.join("rom"), snes(&b)).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let rows = cli(root, &["snes-assets", v["binary_id"].as_str().unwrap()]);
    for (kind, p) in [("table", 256), ("raw", 288)] {
        assert!(
            rows["assets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["kind"] == kind && a["offset"] == p && a["length"] == 4)
        );
    }
}

#[test]
fn spc_dsp_sample_write_is_a_candidate_only_on_page_zero() {
    let tmp = Scratch::new("dsp-sample");
    let root = &tmp.0;
    let mut raw = vec![0u8; 0x10210];
    raw[..35].copy_from_slice(b"SNES-SPC700 Sound File Data v0.30\x1a\x1a");
    raw[37..39].copy_from_slice(&0x200u16.to_le_bytes());
    raw[0x1015d] = 4;
    raw[0x504..0x508].copy_from_slice(&[0, 6, 0, 6]);
    raw[0x700] = 1;
    for (op, found) in [(0x20, true), (0x40, false)] {
        raw[0x300..0x308].copy_from_slice(&[op, 0x8f, 4, 0xf2, 0x8f, 1, 0xf3, 0xff]);
        fs::write(root.join("sample.spc"), &raw).unwrap();
        let v = cli(root, &["snes-analyze", "sample.spc"]);
        let code = cli(
            root,
            &["decompile", v["binary_id"].as_str().unwrap(), "0x200"],
        );
        assert_eq!(
            code["pseudocode"].as_str().unwrap().contains("DSP SRCN0"),
            found
        );
        let rows = cli(
            root,
            &[
                "snes-assets",
                v["binary_id"].as_str().unwrap(),
                "--kind",
                "brr",
                "--evidence",
                "candidate",
            ],
        );
        assert_eq!(
            rows["assets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["offset"] == 0x600 && r["length"] == 9),
            found
        );
    }
}

#[test]
fn status_sample_is_local_to_one_pull_and_selected_capture() {
    let tmp = Scratch::new("snes-stack");
    let root = &tmp.0;
    fs::write(
        root.join("rom"),
        snes(&[0x60, 0x28, 0xa9, 1, 2, 0x28, 0xa9, 1, 2, 0x60]),
    )
    .unwrap();
    let original = cli(root, &["snes-analyze", "rom"]);
    let v = serde_json::json!({"version":2,"binary_id": original["parent_binary_id"],
        "states":[{"pc":32769,"opcode":40,"status":48,"s":511,"emulation":false,"stack_bytes":"00"}]});
    fs::write(root.join("capture"), v.to_string()).unwrap();
    let args = ["snes-analyze", "rom", "--capture", "capture"];
    let selected = cli(root, &args);
    assert_eq!(selected["coverage"]["instructions"], 4, "{selected}");
    assert_eq!(selected["coverage"]["native_status_pulls"], 2);
    assert_eq!(selected["coverage"]["known_widths_after_pull"], 1);
    assert_eq!(
        cli(root, &["snes-analyze", "rom"])["coverage"]["instructions"],
        1
    );
    for bad in [
        serde_json::json!({"s":null}),
        serde_json::json!({"stack_bytes":"0000"}),
        serde_json::json!({"stack_bytes":"0x"}),
        serde_json::json!({"pc":32768,"opcode":96}),
    ] {
        let mut invalid = v.clone();
        invalid["states"][0]
            .as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        fs::write(root.join("capture"), invalid.to_string()).unwrap();
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_zword"))
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn snes_record_tables_page_references_and_export_one_index() {
    let tmp = Scratch::new("snes-records");
    let root = &tmp.0;
    let mut rom = snes(&[
        0xad, 0x40, 0x80, 0xad, 0x41, 0x80, 0xad, 0x42, 0x80, 0xad, 0x41, 0x80, 0xa5, 0x10, 0x29,
        3, 0x0a, 0xaa, 0xbd, 0x50, 0x80, 0xbd, 0x51, 0x80, 0xbd, 0x60, 0x80, 0x60,
    ]);
    rom[64..67].copy_from_slice(&[2, 4, 6]);
    fs::write(root.join("cart"), [&[0; 512][..], &rom].concat()).unwrap();
    let v = cli(root, &["snes-analyze", "cart"]);
    let id = v["binary_id"].as_str().unwrap();
    let rows = cli(root, &["snes-assets", id, "--kind", "records"]);
    assert_eq!(rows["total"], 2, "{rows}");
    let table = |p: usize| {
        rows["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["offset"] == p)
            .unwrap()["key"]
            .as_str()
            .unwrap()
    };
    let key = table(64);
    let page = cli(
        root,
        &[
            "snes-asset",
            id,
            key,
            "--records",
            "--offset",
            "1",
            "--limit",
            "1",
        ],
    );
    assert_eq!(page["records"][0]["file_offset"], 577);
    assert_eq!(page["records"][0]["reference_count"], 2);
    assert_eq!(page["next_offset"], 2);
    let refs = cli(
        root,
        &["snes-asset", id, key, "--record", "1", "--limit", "1"],
    );
    assert_eq!(refs["total"], 2);
    assert_eq!(refs["references"][0]["offset"], 65);
    let fields = cli(root, &["snes-asset", id, table(80), "--record", "3"]);
    assert_eq!(fields["record"]["offset"], 86);
    assert_eq!(fields["total"], 2);
    assert_eq!(fields["asset"]["record_count"], 4);
    let out = cli(root, &["snes-extract", id, key, "--output", "out"]);
    assert_eq!(out["assets"], 1);
    assert_eq!(
        fs::read(root.join(format!("out/raw/{key}.bin"))).unwrap(),
        [2, 4, 6]
    );
    let index: Value =
        serde_json::from_slice(&fs::read(root.join(format!("out/tables/{key}.json"))).unwrap())
            .unwrap();
    assert_eq!(index["records"][2]["offset"], 66);
    assert_eq!(index["records"][2]["raw_offset"], 2);
    assert_eq!(index["count"], 3);
    let invalid = r#"[{"kind":"asset","key":"bad","address":"8040","length":8,"format":"records","params":{"width":3}}]"#;
    for args in [
        vec!["snes-asset", id, key, "--record", "3"],
        vec!["snes-refine", id, "--edits", invalid],
    ] {
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_zword"))
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn snes_sparse_layout_needs_review_and_transfer_gaps_stay_separate() {
    let tmp = Scratch::new("snes-stride");
    let root = &tmp.0;
    let rom = snes(&[
        0xbd, 0x40, 0x80, 0xbd, 0x4a, 0x80, 0xbd, 0x54, 0x80, 0xbd, 0x5e, 0x80, 0x60,
    ]);
    fs::write(root.join("rom"), rom).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let events:Vec<_>=[(0,0),(1,1),(2,4)].into_iter().map(|(i,t)|serde_json::json!({"processor":"65c816","pc":32768,"offset":128+i,"length":1,"target":t,"access":"transfer","space":"cgram"})).collect();
    let evidence =
        serde_json::json!({"version":2,"binary_id":v["parent_binary_id"],"events":events});
    fs::write(root.join("capture"), evidence.to_string()).unwrap();
    let v = cli(root, &["snes-analyze", "rom", "--capture", "capture"]);
    let id = v["binary_id"].as_str().unwrap();
    let observed = cli(root, &["snes-assets", id, "--evidence", "observed"]);
    assert_eq!(observed["total"], 2);
    assert_eq!(observed["assets"][0]["length"], 2);
    let rows = cli(root, &["snes-assets", id, "--kind", "records"]);
    assert_eq!(rows["assets"][0]["evidence"], "candidate", "{rows}");
    assert_eq!(rows["assets"][0]["length"], 30);
    let key = rows["assets"][0]["key"].as_str().unwrap();
    cli(root, &["snes-extract", id, "--output", "out"]);
    assert!(!root.join(format!("out/raw/{key}.bin")).exists());
    let edits = serde_json::json!([{"kind":"reject","key":"skip","asset":key},
        {"kind":"asset","address":"8040","length":40,"key":"confirmed","format":"records","params":{"width":10}}]);
    cli(root, &["snes-refine", id, "--edits", &edits.to_string()]);
    let rows = cli(root, &["snes-assets", id, "--kind", "records"]);
    assert_eq!(rows["total"], 1);
    assert_eq!(rows["assets"][0]["record_count"], 4);
    assert_eq!(rows["assets"][0]["evidence"], "reviewed");
}

#[test]
fn snes_wram_upload_correlates_only_exact_output_ranges() {
    let tmp = Scratch::new("snes-wram-upload");
    let root = &tmp.0;
    let mut code = vec![];
    for (reg, value) in [1, 0x18, 0, 0x20, 0x7e, 32, 0].into_iter().enumerate() {
        code.extend([0xa9, value, 0x8d, reg as u8, 0x43]);
    }
    code.extend([0xa9, 1, 0x8d, 0x0b, 0x42, 0x60]);
    fs::write(root.join("cart"), snes(&code)).unwrap();
    let v = cli(root, &["snes-analyze", "cart"]);
    let capture = serde_json::json!({"version":2,"binary_id":v["parent_binary_id"],"streams":[
        {"offset":64,"output_wram":8192,"decoded_length":32},
        {"offset":128,"output_wram":8192,"decoded_length":31}]});
    fs::write(root.join("capture"), capture.to_string()).unwrap();
    let v = cli(root, &["snes-analyze", "cart", "--capture", "capture"]);
    let rows = cli(
        root,
        &[
            "snes-assets",
            v["binary_id"].as_str().unwrap(),
            "--evidence",
            "candidate",
        ],
    );
    let markers = rows["assets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["length"].is_null())
        .collect::<Vec<_>>();
    assert_eq!(markers.len(), 2);
    assert_eq!(markers[0]["source"]["possible_upload"]["port"], 0x2118);
    assert!(markers[1]["source"].get("possible_upload").is_none());
}

#[test]
fn snes_observed_jump_propagates_only_compatible_modes() {
    let tmp = Scratch::new("snes-witness-mode");
    let root = &tmp.0;
    // X is known before the first JMP. It selects a target at the observed destination.
    let mut b = vec![0xa2, 2, 0x6c, 8, 0];
    b.resize(16, 0);
    b.extend([0x7c, 0x20, 0x80]);
    b.resize(32, 0);
    b.extend([36, 0x80, 37, 0x80, 0x60, 0x60]);
    fs::write(root.join("rom"), snes(&b)).unwrap();
    let trace = |rows: &str| {
        fs::write(
            root.join("trace"),
            format!("offset\topcode\tstatus_mx\temulation\tnext_offset\n{rows}"),
        )
        .unwrap();
        cli(root, &["snes-analyze", "rom", "--trace", "trace"])
    };
    let matched = trace("2\t6C\t30\t1\t10\n10\t7C\t30\t1\t-\n2\t6C\t30\t1\t10\n");
    assert_eq!(matched["coverage"]["observed_starts"], 2);
    assert_eq!(matched["coverage"]["instructions"], 4, "{matched}");
    let x = cli(
        root,
        &["xrefs", matched["binary_id"].as_str().unwrap(), "0x8025"],
    );
    assert_eq!(x["total"], 1, "{x}");
    let incompatible = trace("2\t6C\t30\t1\t-\n2\t6C\t30\t0\t10\n10\t7C\t30\t0\t-\n");
    assert_eq!(
        incompatible["coverage"]["instructions"], 3,
        "{incompatible}"
    );
    let multi = trace("2\t6C\t30\t1\t10\n2\t6C\t30\t1\t24\n10\t7C\t30\t1\t-\n24\t60\t30\t1\t-\n");
    assert_eq!(multi["coverage"]["instructions"], 4);
    assert_eq!(
        cli(root, &["snes-analyze", "rom"])["coverage"]["instructions"],
        2
    );
}

#[test]
fn snes_witnessed_call_resumes_only_its_matching_frame() {
    let tmp = Scratch::new("snes-witness-return");
    let root = &tmp.0;
    let mut b = vec![0xfc, 0x40, 0x80, 0xea, 0x60, 0x60, 0, 0, 0x60];
    // A second observed caller has a different continuation.
    b.resize(16, 0);
    b.extend([0xfc, 0x40, 0x80, 0xea, 0x60]);
    fs::write(root.join("rom"), snes(&b)).unwrap();
    let trace = "offset\topcode\tstatus_mx\temulation\tnext_offset\n0\tFC\t30\t1\t8\n10\tFC\t30\t1\t8\n8\t60\t30\t1\t3\n3\tEA\t30\t1\t-\n8\t60\t30\t1\t13\n13\tEA\t30\t1\t-\n";
    fs::write(root.join("trace"), trace).unwrap();
    let v = cli(root, &["snes-analyze", "rom", "--trace", "trace"]);
    let id = v["binary_id"].as_str().unwrap();
    let exported = cli(root, &["snes-export", id, "--output", "traced"]);
    assert_eq!(exported["indirect"]["observed_resumes"], 2, "{exported}");
    let caller = cli(root, &["function-at", id, "0x8004"]);
    assert_eq!(caller["function"]["rom_offset"], 0, "{caller}");
    let other = cli(root, &["function-at", id, "0x8014"]);
    assert!(other["function"].is_null(), "{other}");
    let code = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    assert!(
        code["pseudocode"].as_str().unwrap().contains("return;"),
        "{code}"
    );
    assert!(
        code["pseudocode"]
            .as_str()
            .unwrap()
            .contains("unknown_target()"),
        "{code}"
    );
    let solitary = trace
        .lines()
        .filter(|line| !line.starts_with("0\t") && !line.starts_with("10\t"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("trace"), solitary).unwrap();
    let v = cli(root, &["snes-analyze", "rom", "--trace", "trace"]);
    assert!(
        cli(
            root,
            &["function-at", v["binary_id"].as_str().unwrap(), "0x8004"]
        )["function"]
            .is_null()
    );
}

#[test]
fn snes_capture_pairs_each_jump_with_its_own_registers() {
    let tmp = Scratch::new("snes-capture-jumps");
    let root = &tmp.0;
    let mut rom = snes(&[0x60]);
    rom[16..19].copy_from_slice(&[0x6c, 8, 0]);
    rom[32..35].copy_from_slice(&[0x7c, 64, 0x80]);
    rom[48..51].copy_from_slice(&[0x7c, 80, 0x80]);
    rom[64..68].copy_from_slice(&[96, 0x80, 97, 0x80]);
    rom[80..84].copy_from_slice(&[98, 0x80, 99, 0x80]);
    rom[96..100].fill(0x60);
    fs::write(root.join("rom"), rom).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let capture = serde_json::json!({"version":2,"binary_id":v["parent_binary_id"],"states":[
        {"pc":32784,"opcode":108,"emulation":true,"status":48,"x":0,"next_pc":32800},
        {"pc":32784,"opcode":108,"emulation":true,"status":48,"x":2,"next_pc":32816},
        {"pc":32800,"opcode":124,"emulation":true,"status":48},
        {"pc":32816,"opcode":124,"emulation":true,"status":48}
    ]});
    fs::write(root.join("samples"), capture.to_string()).unwrap();
    let r = cli(root, &["snes-analyze", "rom", "--capture", "samples"]);
    assert_eq!(r["coverage"]["instructions"], 6, "{r}");
    for addr in ["0x8060", "0x8063"] {
        let x = cli(root, &["xrefs", r["binary_id"].as_str().unwrap(), addr]);
        assert_eq!(x["total"], 1, "{x}");
    }
}

#[test]
fn snes_combines_transfer_proofs_without_duplicate_calls() {
    let tmp = Scratch::new("snes-indirect-call");
    let root = &tmp.0;
    fs::write(
        root.join("rom"),
        snes(&[0xf4, 5, 0x80, 0x6c, 7, 0x80, 0x60, 9, 0x80, 0x60]),
    )
    .unwrap();
    fs::write(
        root.join("trace"),
        "offset\topcode\tstatus_mx\temulation\tnext_offset\n3\t6C\t30\t1\t9\n9\t60\t30\t1\t-\n",
    )
    .unwrap();
    let saved = cli(root, &["snes-analyze", "rom", "--trace", "trace"]);
    let id = saved["binary_id"].as_str().unwrap();
    let refs = cli(root, &["xrefs", id, "0x808009"]);
    assert_eq!(refs["total"], 1, "{refs}");
    let r = &refs["references"][0];
    assert_eq!(r["kind"], "call");
    assert_eq!(
        r["evidence_sources"],
        serde_json::json!(["observed", "pointer", "stack_call"])
    );
    for (cmd, addr) in [("callers", "0x8009"), ("callees", "0x8000")] {
        let out = cli(root, &[cmd, id, addr]);
        assert_eq!(out["total"], 1, "{out}");
        assert_eq!(out[cmd][0]["site_count"], 1);
    }
    let c = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    let text = c["pseudocode"].as_str().unwrap();
    assert!(
        text.contains("L000009()") && text.contains("return;"),
        "{text}"
    );
    let out = cli(root, &["snes-export", id, "--output", "out"]);
    let metrics = &out["indirect"];
    for key in [
        "pairs",
        "corroborated_pairs",
        "observed_pairs",
        "pointer_pairs",
        "stack_calls",
    ] {
        assert_eq!(metrics[key], 1, "{metrics}");
    }
    // The same jump has a second observed destination without a proved return.
    fs::write(
        root.join("mixed"),
        "offset\topcode\tstatus_mx\temulation\tnext_offset\n3\t6C\t30\t1\t6\n6\t60\t30\t1\t-\n",
    )
    .unwrap();
    let mixed = cli(root, &["snes-analyze", "rom", "--trace", "mixed"]);
    let c = cli(
        root,
        &[
            "decompile",
            mixed["binary_id"].as_str().unwrap(),
            "0x8000",
            "--detail",
            "full",
        ],
    );
    let text = c["pseudocode"].as_str().unwrap();
    for piece in [
        "switch (bank(PBR, read16(0x8007)))",
        "L000009(); break;",
        "goto L000006;",
        "unknown_target()",
    ] {
        assert!(text.contains(piece), "{text}");
    }
}

#[test]
fn snes_pointer_writer_is_a_reference_only() {
    let tmp = Scratch::new("snes-pointer-writer");
    let root = &tmp.0;
    let mut b = vec![0x18, 0xfb, 0xc2, 0x30, 0xa9, 16, 0x80, 0x85, 8, 0x6c, 8, 0];
    b.resize(16, 0);
    b.push(0x60);
    fs::write(root.join("rom"), snes(&b)).unwrap();
    let saved = cli(root, &["snes-analyze", "rom"]);
    let id = saved["binary_id"].as_str().unwrap();
    let refs = cli(root, &["xrefs", id, "0x8007"]);
    assert_eq!(refs["references"][0]["kind"], "pointer_source", "{refs}");
    let refs = cli(root, &["xrefs", id, "0x8010"]);
    assert_eq!(
        refs["references"][0]["pointer_writers"],
        serde_json::json!(["0x8007"]),
        "{refs}"
    );
    assert_eq!(cli(root, &["callers", id, "0x8000"])["total"], 0);
    let c = cli(root, &["decompile", id, "0x8000", "--detail", "full"]);
    assert!(
        c["pseudocode"]
            .as_str()
            .unwrap()
            .contains("pointer written at L000007"),
        "{c}"
    );

    // LDX #2 then JSR ($0006,X) reads the same word at $0008.
    b[9..16].copy_from_slice(&[0xa2, 2, 0, 0xfc, 6, 0, 0x60]);
    fs::write(root.join("indexed"), snes(&b)).unwrap();
    let v = cli(root, &["snes-analyze", "indexed"]);
    let refs = cli(root, &["xrefs", v["binary_id"].as_str().unwrap(), "0x8010"]);
    assert_eq!(refs["references"][0]["kind"], "call", "{refs}");
    assert_eq!(
        refs["references"][0]["pointer_writers"],
        serde_json::json!(["0x8007"])
    );
}

#[test]
fn snes_capture_and_vector_keep_independent_selectors() {
    let tmp = Scratch::new("snes-capture-selectors");
    let root = &tmp.0;
    let mut rom = snes(&[0xa2, 0, 0x7c, 16, 0x80]);
    rom[16..22].copy_from_slice(&[20, 0x80, 21, 0x80, 0x60, 0x60]);
    fs::write(root.join("rom"), rom).unwrap();
    let v = cli(root, &["snes-analyze", "rom"]);
    let capture = serde_json::json!({"version":2,"binary_id":v["parent_binary_id"],"states":[
        {"pc":32770,"opcode":124,"status":48,"emulation":true,"x":2}
    ]});
    fs::write(root.join("sample"), capture.to_string()).unwrap();
    let saved = cli(root, &["snes-analyze", "rom", "--capture", "sample"]);
    for addr in ["0x8014", "0x8015"] {
        let x = cli(root, &["xrefs", saved["binary_id"].as_str().unwrap(), addr]);
        assert_eq!(x["references"][0]["evidence"], "pointer", "{x}");
    }
}
