use super::{
    Cartridge, MAX_ROM,
    cpu::{self, Addr, Op},
    discovery::{self, Cell},
    gsu,
};
use crate::{onecall, store};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

fn create(path: &Path) -> Result<BufWriter<File>> {
    Ok(BufWriter::new(
        store::private_file_options()
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?,
    ))
}

fn write_data(out: &mut impl Write, data: &[u8], start: usize, kind: &str) -> Result<()> {
    for (i, chunk) in data.chunks(16).enumerate() {
        write!(out, "    .db ")?;
        for (j, b) in chunk.iter().enumerate() {
            if j > 0 {
                write!(out, ", ")?;
            }
            write!(out, "${b:02X}")?;
        }
        writeln!(out, " ; {:06X} {kind}", start + i * 16)?;
    }
    Ok(())
}

fn data_kind(c: Cell) -> &'static str {
    if c.issue == Some("conflicting_boundaries") {
        "conflict"
    } else if c.manual && !c.pointer {
        "data"
    } else if c.pointer {
        "pointer"
    } else {
        "unclassified"
    }
}

fn instruction(
    out: &mut impl Write,
    op: Op,
    rom: &[u8],
    pos: usize,
    cart: &Cartridge,
    cells: &[Cell],
) -> Result<()> {
    let pc = cart.canonical(pos);
    let mut label = None;
    // A symbolic long address would change a bank mirror’s encoding.
    if let Some(target) = op.target(pc).filter(|_| op.name != "per")
        && let Some(dest) = cart.offset(target)
        && cells[dest].label
        && cells[dest].is_start()
        && target == cart.canonical(dest)
        && dest / cart.bank_size() < 0x7e
        && cart.mapper != "sa1"
        && !(cart.mapper == "hirom" && op.len == 4)
    {
        let suffix = ["", "", "b", "w", "l"][op.len];
        label = Some(format!(
            "{}.{suffix}",
            cart.review
                .names
                .get(&dest)
                .cloned()
                .unwrap_or_else(|| format!("L{dest:06X}"))
        ));
    }
    if label.is_none() && op.addr == Addr::Rel {
        label = Some((op.value as i8).to_string());
    }
    match op.addr {
        Addr::ImmM => writeln!(out, ".ACCU {}", 8 * (op.len - 1))?,
        Addr::ImmX => writeln!(out, ".INDEX {}", 8 * (op.len - 1))?,
        _ => {}
    }
    write!(out, "    {} ;", op.text(label.as_deref()))?;
    for b in &rom[pos..pos + op.len] {
        write!(out, " {b:02X}")?;
    }
    writeln!(out)?;
    Ok(())
}

fn indirect_summary(cart: &Cartridge, rom: &[u8], code: &discovery::Discovery) -> Value {
    let mut observed = BTreeSet::new();
    let mut inferred = BTreeSet::new();
    let mut calls = BTreeSet::new();
    let mut writers = BTreeSet::new();
    let mut resumes = BTreeSet::new();
    for e in &code.edges {
        if cart.spc.is_some() || !matches!(e.kind, "call" | "branch" | "pointer_source" | "resume")
        {
            continue;
        }
        let (Some(a), Some(b)) = (cart.offset(e.source), cart.offset(e.target)) else {
            continue;
        };
        if ![a, b]
            .into_iter()
            .all(|i| code.cells[i].is_start() && code.cells[i].gsu.is_none())
        {
            continue;
        }
        if e.evidence == "observed_resume" {
            resumes.insert((a, b));
        } else if matches!(rom[a], 0x6c | 0x7c | 0xdc | 0xfc) {
            match e.evidence {
                "observed" => {
                    observed.insert((a, b));
                }
                "pointer" => {
                    inferred.insert((a, b));
                }
                "stack_call" => {
                    calls.insert((a, b));
                }
                "ram_write" => {
                    writers.insert((a, b));
                }
                _ => {}
            }
        }
    }
    json!({"pairs":inferred.union(&observed).count(),"pointer_pairs":inferred.len(),
        "observed_pairs":observed.len(),"corroborated_pairs":inferred.intersection(&observed).count(),
        "pointer_writers":writers.len(),"stack_calls":calls.len(),"observed_resumes":resumes.len()})
}

/// Generate a new local project. No assembler is invoked and the source
/// snapshot and any earlier project remain untouched.
pub fn export(
    store_path: &Path,
    input: &str,
    output: &Path,
    trace: Option<&Path>,
) -> Result<Value> {
    export_at(store_path, input, output, trace, None)
}
pub fn export_at(
    store_path: &Path,
    input: &str,
    output: &Path,
    trace: Option<&Path>,
    revision: Option<u64>,
) -> Result<Value> {
    let max = (MAX_ROM + 512) as u64;
    let target = onecall::resolve_cli_target(store_path, input, max)?;
    let path = store::open_snapshot_with_max_bytes(store_path, &target.binary_id, Some(max))?;
    let recipe = path;
    let (path, saved) = super::view::inputs(store_path, recipe.clone())?;
    anyhow::ensure!(
        super::view::read(&recipe)?.is_none() || trace.is_none(),
        "a saved trace cannot be overridden"
    );
    let trace = trace.or(saved.as_deref());
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let (mut report, bytes) = super::read(&mut file, length)?;
    let cart = &mut report.cartridge;
    if let Some(reason) = cart.unsupported {
        bail!("{reason}");
    }
    let (prefix, body) = bytes.split_at(cart.prefix_bytes);
    let (rom, suffix) = body.split_at(cart.rom_bytes);
    super::review::load(store_path, &recipe, revision, cart, rom)?;
    let discovery = discovery::discover(cart, rom, trace)?;
    let cells = &discovery.cells;
    let mut io = BTreeMap::<usize, Vec<String>>::new();
    for edge in &discovery.edges {
        if edge.kind == "hardware"
            && let Some(name) = cart.register(edge.target)
            && let Some(site) = cart.offset(edge.source)
        {
            io.entry(site)
                .or_default()
                .push(format!("{} {name}", edge.evidence));
        }
    }
    let banks = rom.len() / cart.bank_size();
    store::create_private_directory(output)
        .with_context(|| format!("export requires a new directory at {}", output.display()))?;
    let src = output.join("src");
    store::create_private_directory(&src)?;
    let write = |name: &str, data: &[u8]| -> Result<()> {
        let mut f = create(&output.join(name))?;
        f.write_all(data)?;
        f.flush()?;
        Ok(())
    };
    let size = cart.bank_size();
    let origin = 0x10000 - size;
    let mut main = create(&src.join("main.s"))?;
    let mut graphics = None;
    let setup = format!(
        ".MEMORYMAP\n  SLOTSIZE ${size:04X}\n  DEFAULTSLOT 0\n  SLOT 0 ${origin:04X}\n.ENDME\n.ROMBANKSIZE ${size:04X}\n.ROMBANKS {banks}"
    );
    writeln!(main, "{setup}")?;
    // .LOROM reserves the speed byte and .SNESHEADER recomputes the checksum.
    let mut header = create(&src.join("hdr.asm"))?;
    write_data(
        &mut header,
        &rom[cart.header()],
        cart.header().start,
        "header and vectors",
    )?;
    header.flush()?;
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut instructions = 0;
    let mut superfx_instructions = 0;
    let mut observed = 0;
    let mut states = 0;
    let mut issues = Vec::new();
    let mut issue_count = 0;
    for bank in 0..banks {
        writeln!(main, ".include \"src/bank{bank}.asm\"")?;
        let mut out = create(&src.join(format!("bank{bank}.asm")))?;
        writeln!(
            out,
            ".BANK {bank} SLOT 0\n.ORG $0000\n.SECTION \"Bank{bank}\" FORCE"
        )?;
        let mut pos = bank * cart.bank_size();
        let end = pos + cart.bank_size();
        while pos < end {
            let c = cells[pos];
            if let Some(reason) = c.issue {
                issue_count += 1;
                if issues.len() < 4096 {
                    issues.push(json!({"offset":pos,"reason":reason}));
                }
                writeln!(out, "; {pos:06X} {reason}")?;
            }
            if c.label && pos != cart.header().start {
                if let Some(text) = cart.review.comments.get(&pos) {
                    writeln!(out, "; {text}")?;
                }
                if let Some(name) = cart.review.names.get(&pos) {
                    writeln!(out, "{name}:")?;
                }
                writeln!(out, "L{pos:06X}:")?;
            }
            let (kind, n) = if pos == cart.header().start {
                writeln!(out, ".include \"src/hdr.asm\"")?;
                ("header", cart.header().len())
            } else if c.gsu.is_some() {
                if graphics.is_none() {
                    let mut f = create(&src.join("gsu.asm"))?;
                    writeln!(f, "{setup}")?;
                    graphics = Some(f);
                }
                let fx = graphics.as_mut().unwrap();
                writeln!(
                    fx,
                    ".BANK {bank} SLOT 0\n.ORG ${:04X}\n.SECTION \"FX{pos}\" FORCE",
                    pos % size
                )?;
                let mut until = pos;
                while until < end
                    && let Some(mode) = cells[until].gsu
                {
                    if until > pos && (cells[until].issue.is_some() || cells[until].label) {
                        break;
                    }
                    if cells[until].label {
                        if let Some(text) = cart.review.comments.get(&until) {
                            writeln!(fx, "; {text}")?;
                        }
                        if let Some(name) = cart.review.names.get(&until) {
                            writeln!(fx, "{name}:")?;
                        }
                        writeln!(fx, "L{until:06X}:")?;
                    }
                    let op = gsu::decode(&rom[until..], mode)
                        .map_err(|_| anyhow::anyhow!("lost Super FX state at {until:#x}"))?;
                    // WLA inserts prefixes for alternate mnemonics. Emit each
                    // prefix once and annotate the resulting instruction.
                    let base = gsu::Op {
                        mode: gsu::Mode::default(),
                        ..op
                    }
                    .text();
                    let effective = op.text();
                    let note = if effective == base { "" } else { &effective };
                    writeln!(fx, "    {base} ; {until:06X} {note}")?;
                    until += op.len;
                    superfx_instructions += 1;
                }
                writeln!(fx, ".ENDS")?;
                let n = until - pos;
                writeln!(out, "    .incbin \"gsu.bin\" SKIP {pos} READ {n}")?;
                ("superfx", n)
            } else if c.is_start() && cart.spc.is_some() {
                if let Some(notes) = io.get(&pos) {
                    writeln!(out, "; {}", notes.join(", "))?;
                }
                let op = super::spc::decode(&rom[pos..], pos as u16)
                    .map_err(|_| anyhow::anyhow!("lost SPC instruction"))?;
                let mut text = op.text;
                if op.target.is_some() && !op.call && rom[pos] != 0x5f {
                    // WLA expects a signed displacement for a numeric branch operand.
                    text.truncate(text.len() - 5);
                    text.push_str(&format!("${:02X}", rom[pos + op.len - 1]));
                }
                writeln!(out, "    {text} ; {pos:04X}")?;
                instructions += 1;
                ("inferred", op.len)
            } else if c.is_start() {
                let op = cpu::decode(&rom[pos..], c.state)
                    .map_err(|_| anyhow::anyhow!("lost instruction state at {pos:#x}"))?;
                if c.sa1 {
                    writeln!(out, "; SA-1")?;
                }
                if let Some(notes) = io.get(&pos) {
                    writeln!(out, "; {}", notes.join(", "))?;
                }
                instruction(&mut out, op, rom, pos, cart, cells)?;
                instructions += 1;
                if c.observed != 0 {
                    states += c.observed.count_ones();
                    observed += 1;
                    ("observed", op.len)
                } else {
                    ("inferred", op.len)
                }
            } else {
                let kind = data_kind(c);
                let mut until = pos + 1;
                while until < end
                    && until != cart.header().start
                    && !cells[until].label
                    && !cells[until].is_start()
                    && cells[until].issue.is_none()
                    && data_kind(cells[until]) == kind
                {
                    until += 1;
                }
                write_data(&mut out, &rom[pos..until], pos, kind)?;
                (kind, until - pos)
            };
            *counts.entry(kind).or_default() += n;
            pos += n;
        }
        writeln!(out, ".ENDS")?;
        out.flush()?;
    }
    main.flush()?;
    let candidates = discovery.edges.iter().filter(|e| e.kind == "candidate");
    let is_spc = cart.spc.is_some();
    let summary = json!({
        "unresolved_transfers":candidates.clone().count(),
        "indirect":indirect_summary(cart,rom,&discovery),
        "observed_successors":discovery.edges.iter().filter(|e|e.evidence=="observed").count(),
        "binary_id":target.binary_id,"revision":cart.review.revision,"snes":report,"banks":banks,
        "instructions":instructions,"sa1_instructions":cells.iter().filter(|c|c.sa1 && c.is_start()).count(),"superfx_instructions":superfx_instructions,"observed_starts":observed,"observed_states":states,
        "byte_counts":counts,"limit_reached":discovery.limited,"issue_count":issue_count,
        "status":if discovery.limited || issue_count!=0 || counts.contains_key("unclassified") {"partial"} else {"complete"},
    });
    let mut analysis = summary.clone();
    analysis["hardware"] = json!(
        discovery
            .edges
            .iter()
            .filter(|e| e.kind == "hardware" || e.evidence == "dma_source")
            .take(4096)
            .collect::<Vec<_>>()
    );
    analysis["candidates"] = Value::Array(
        candidates
            .take(4096)
            .map(|e| {
                let mut row = json!(e);
                if e.evidence == "pointer_location" {
                    row["pointer"] = json!(e.target);
                    row["target"] = Value::Null;
                } else if matches!(e.evidence, "gsu_register" | "spc_indirect") {
                    row["target"] = Value::Null;
                }
                row
            })
            .collect(),
    );
    analysis["launches"] = json!(
        discovery
            .edges
            .iter()
            .filter(|e| matches!(e.kind, "launch" | "sa1_launch"))
            .take(4096)
            .collect::<Vec<_>>()
    );
    analysis["issues"] = Value::Array(issues);
    write("analysis.json", &serde_json::to_vec_pretty(&analysis)?)?;
    write("src/linkfile", b"[objects]\ngame.o\n")?;
    if is_spc {
        write("src/prefix.bin", prefix)?;
        write("src/suffix.bin", suffix)?;
        write("Makefile",b".PHONY: all\nall:\n\twla-spc700 -o game.o src/main.s\n\twlalink -S src/linkfile ram.bin\n\tcat src/prefix.bin ram.bin src/suffix.bin > snapshot.spc\n")?;
        write("README.md",b"Run `make` with WLA-DX to rebuild snapshot.spc. Labels refer to ARAM addresses. File metadata and DSP state are preserved separately.\n")?;
        return Ok(summary);
    }
    write("README.md",b"Run `make` with WLA-DX 10.9a to produce game.smc and game.sym.\nLabels use headerless hexadecimal ROM offsets. Data marked unclassified may include code.\nThe first 4096 discovery issues are in analysis.json. Original checksums are preserved.\n")?;
    let assemble_fx = if let Some(mut fx) = graphics {
        fx.flush()?;
        write("src/gsulink", b"[objects]\ngsu.o\n")?;
        "wla-superfx -o gsu.o src/gsu.asm\n\twlalink src/gsulink gsu.bin\n\t"
    } else {
        ""
    };
    let link = if prefix.is_empty() {
        "wlalink -S src/linkfile game.smc"
    } else {
        write("src/copier.bin", prefix)?;
        "wlalink -S src/linkfile game.sfc\n\tcat src/copier.bin game.sfc > game.smc"
    };
    write(
        "Makefile",
        format!(".PHONY: all\nall:\n\t{assemble_fx}wla-65816 -o game.o src/main.s\n\t{link}\n")
            .as_bytes(),
    )?;
    Ok(summary)
}
