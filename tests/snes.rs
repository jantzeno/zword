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
        code[pos..pos + 4].copy_from_slice(&[i as u8, 0x45, 0x23, 0x81]);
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
