//! Read the four instruction-state columns used by the Mesen capture
//! workflow. A byte coverage flag alone cannot establish a boundary.
use super::{
    Cartridge,
    cpu::{self, State},
    discovery::Cell,
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

// Each pair retains the witnessed source modes. TSV rows are unordered.
pub(super) type Successors = BTreeMap<(usize, usize), u8>;

pub(super) fn apply(
    path: &Path,
    cart: &Cartridge,
    rom: &[u8],
    cells: &mut [Cell],
) -> Result<Successors> {
    const LIMIT: u64 = 32 * 1024 * 1024;
    let mut text = String::new();
    File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= LIMIT, "trace exceeds 32 MiB");
    let mut rows = text
        .lines()
        .enumerate()
        .filter(|(_, s)| !s.starts_with('#') && !s.is_empty());
    let (_, header) = rows.next().context("empty SNES trace")?;
    let mut edges = Successors::new();
    let successors = header.ends_with("\tnext_offset");
    ensure!(
        header.strip_suffix("\tnext_offset").unwrap_or(header)
            == "offset\topcode\tstatus_mx\temulation",
        "expected TSV columns offset, opcode, status_mx, emulation"
    );
    for (i, line) in rows {
        let mut cols = line.split('\t');
        let mut number = || {
            cols.next()
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .with_context(|| format!("invalid trace field on line {}", i + 1))
        };
        let (pos, opcode, mx, e) = (number()?, number()?, number()?, number()?);
        ensure!(
            mx & !0x30 == 0 && e <= 1,
            "invalid trace state on line {}",
            i + 1
        );
        if successors {
            let next = cols.next().context("missing next_offset")?;
            if next != "-" {
                let dest = usize::from_str_radix(next, 16).context("invalid next_offset")?;
                *edges.entry((pos, dest)).or_default() |= 1 << (mx / 16 + 4 * e);
            }
        }
        ensure!(
            cols.next().is_none(),
            "invalid trace state on line {}",
            i + 1
        );
        ensure!(
            rom.get(pos).is_some_and(|&b| b as usize == opcode),
            "trace opcode mismatch on line {}",
            i + 1
        );
        observe(cart, rom, cells, pos, e, mx)?;
    }
    for &(_, dest) in edges.keys() {
        ensure!(
            cells.get(dest).is_some_and(|c| c.observed != 0),
            "unobserved next_offset {dest:#x}"
        );
    }
    Ok(edges)
}

pub(super) fn observe(
    cart: &Cartridge,
    rom: &[u8],
    cells: &mut [Cell],
    pos: usize,
    e: usize,
    mx: usize,
) -> Result<()> {
    let state = State::observed(e == 1, mx as u8);
    let op = cpu::decode(&rom[pos..], state)
        .map_err(|_| anyhow::anyhow!("truncated trace instruction at {pos:#x}"))?;
    let end = pos + op.len;
    ensure!(
        pos % cart.bank_size() + op.len <= cart.bank_size()
            && (end <= cart.header().start || pos >= cart.header().end),
        "trace overlaps a bank boundary or header at {pos:#x}"
    );
    let bit = 1 << (mx / 16 + 4 * e);
    let cell = &mut cells[pos];
    if cell.observed != 0 {
        ensure!(
            cell.size == op.len as u8,
            "conflicting trace widths at {pos:#x}"
        );
        cell.observed |= bit;
        cell.state.merge(state);
    } else {
        ensure!(
            cells[pos..end].iter().all(|c| c.size == 0),
            "overlapping trace instructions at {pos:#x}"
        );
        cells[pos].state = state;
        cells[pos].observed = bit;
        cells[pos].size = op.len as u8;
        for c in &mut cells[pos + 1..end] {
            c.size = Cell::OPERAND;
        }
    }
    Ok(())
}
