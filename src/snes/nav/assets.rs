//! Logical assets may overlap. Physical coverage counts each byte once.
mod codec;
mod export;
use super::{Index, architecture, endpoints};
use crate::store;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const LIMIT: usize = 16384;

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Params {
    width: Option<usize>,
    height: Option<usize>,
    palette: Option<String>,
    tiles: Option<String>,
    compression: Option<String>,
    loop_offset: Option<usize>,
    rate: Option<u32>,
    bank: Option<u8>,
}
impl Params {
    pub(crate) fn check(&self, kind: &str) -> Result<()> {
        ensure!(
            matches!(
                kind,
                "raw"
                    | "tiles2"
                    | "tiles4"
                    | "tiles8"
                    | "mode7"
                    | "palette"
                    | "tilemap"
                    | "oam"
                    | "brr"
                    | "directory"
                    | "text"
                    | "pointers"
                    | "table"
                    | "level"
                    | "script"
            ),
            "unknown SNES asset format"
        );
        ensure!(
            self.width.is_none_or(|x| (1..=4096).contains(&x))
                && self.height.is_none_or(|x| (1..=4096).contains(&x))
                && self.rate.is_none_or(|x| (1000..=96000).contains(&x))
                && matches!(
                    self.compression.as_deref(),
                    None | Some("lc_lz2" | "byte_rle")
                ),
            "invalid asset parameters"
        );
        for name in [&self.palette, &self.tiles].into_iter().flatten() {
            validate_key(name)?;
        }
        Ok(())
    }
}
pub(crate) fn validate_key(k: &str) -> Result<()> {
    ensure!(
        (1..=96).contains(&k.len())
            && k.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "invalid asset key"
    );
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    version: u8,
    binary_id: String,
    events: Vec<Event>,
}
#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Event {
    processor: String,
    pc: Option<u32>,
    offset: usize,
    length: usize,
    access: String,
    space: String,
    target: usize,
    #[serde(skip_serializing)]
    bytes: Option<String>,
}
pub(super) fn capture(root: &Path, id: &str, rom: &str, index: &Index) -> Result<Vec<Event>> {
    let path = store::open_snapshot_with_max_bytes(root, id, Some(8 * 1024 * 1024))?;
    let c: Capture = serde_json::from_reader(std::fs::File::open(path)?)?;
    ensure!(
        c.version == 1 && c.binary_id == rom && (1..=LIMIT).contains(&c.events.len()),
        "invalid SNES capture version, input or event count"
    );
    for e in &c.events {
        let max = match e.space.as_str() {
            "vram" | "aram" => 65536,
            "wram" => 131072,
            "oam" => 544,
            "cgram" => 512,
            "rom" => index.cart.rom_bytes,
            _ => anyhow::bail!("unknown capture space"),
        };
        let cpu = match e.processor.as_str() {
            "superfx" => index.cart.superfx(),
            "sa1" => index.cart.mapper == "sa1",
            "65c816" => index.cart.spc.is_none(),
            "spc700" => index.cart.spc.is_some(),
            _ => false,
        };
        ensure!(
            cpu && e.pc.is_none_or(|pc| pc
                <= if index.cart.spc.is_some() {
                    65535
                } else {
                    0xffffff
                })
                && matches!(
                    e.access.as_str(),
                    "read" | "write" | "transfer" | "snapshot"
                )
                && (e.access != "snapshot" || e.bytes.is_some())
                && e.length > 0
                && e.length <= max
                && e.target <= max - e.length
                && e.length <= index.cart.rom_bytes
                && e.offset <= index.cart.rom_bytes - e.length,
            "invalid capture event or range"
        );
        if let Some(b) = &e.bytes {
            ensure!(
                b.len() == e.length * 2
                    && b.is_ascii()
                    && index.rom[e.offset..e.offset + e.length]
                        .iter()
                        .enumerate()
                        .all(|(i, v)| u8::from_str_radix(&b[i * 2..i * 2 + 2], 16) == Ok(*v)),
                "capture bytes do not match source"
            );
        }
    }
    Ok(c.events)
}

#[derive(Debug, Serialize)]
struct Asset {
    key: String,
    kind: String,
    processor: String,
    offset: usize,
    length: usize,
    address: String,
    evidence: &'static str,
    source: Value,
    params: Params,
    conflict: bool,
}
impl Asset {
    fn end(&self) -> usize {
        self.offset + self.length
    }
    fn new(
        idx: &Index,
        p: usize,
        n: usize,
        kind: &str,
        evidence: &'static str,
        processor: &str,
        source: Value,
    ) -> Self {
        let address = idx.cart.canonical(p);
        Self {
            key: format!("{kind}_{p:06X}_{n:X}_{processor}_{evidence}"),
            kind: kind.into(),
            processor: processor.into(),
            offset: p,
            length: n,
            address: format!("0x{address:06X}"),
            evidence,
            source,
            params: Params::default(),
            conflict: false,
        }
    }
}
#[derive(Default)]
struct Catalog {
    assets: BTreeMap<String, Asset>,
    refs: BTreeMap<usize, BTreeSet<(u32, &'static str)>>,
    limited: bool,
}
impl Catalog {
    fn add(&mut self, a: Asset) {
        if self.assets.len() < LIMIT {
            self.assets.entry(a.key.clone()).or_insert(a);
        } else {
            self.limited = true;
        }
    }
}

#[derive(Default, clap::Args)]
pub struct Filter {
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub processor: Option<String>,
    #[arg(long)]
    pub evidence: Option<String>,
    #[arg(long)]
    pub address: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
}
impl Index {
    pub(super) fn asset_refs(
        &self,
        key: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Value>> {
        let c = self.catalog();
        let range = if let Some(a) = c.assets.get(key) {
            a.offset..a.end()
        } else if let Some(hex) = key.strip_prefix("data_").filter(|s| s.len() == 6)
            && let Ok(p) = usize::from_str_radix(hex, 16)
            && p < self.cart.rom_bytes
            && c.refs.contains_key(&p)
        {
            p..p + 1
        } else {
            return Ok(None);
        };
        self.page("references", offset, limit, self.references(&c, range))
            .map(Some)
    }
    fn catalog(&self) -> Catalog {
        let mut c = Catalog::default();
        let cart = &self.cart;
        let rom = &self.rom[..cart.rom_bytes];
        let cpu = architecture(cart, false, false);
        let cells = &self.code.cells;
        for (key, (p, n, kind, params)) in &cart.review.assets {
            let mut a = Asset::new(
                self,
                *p,
                *n,
                kind,
                "reviewed",
                architecture(cart, key.starts_with("gsu-"), key.starts_with("sa1-")),
                json!("review"),
            );
            a.key = key.clone();
            a.params = params.clone();
            c.add(a);
        }
        for &(target, p, n) in &cart.review.copies {
            c.add(Asset::new(
                self,
                p,
                n,
                "raw",
                "reviewed",
                cpu,
                json!({"space":"wram","target":target}),
            ));
        }
        for e in &self.events {
            let mut a = Asset::new(
                self,
                e.offset,
                e.length,
                "raw",
                "observed",
                &e.processor,
                json!(e),
            );
            a.key.push_str(&format!("_{}_{:X}", e.space, e.target));
            c.add(a);
            if let Some(pc) = e.pc {
                c.refs.entry(e.offset).or_default().insert((pc, "capture"));
            }
            if e.space == "cgram" && e.length % 2 == 0 && e.target % 2 == 0 {
                c.add(Asset::new(
                    self,
                    e.offset,
                    e.length,
                    "palette",
                    "inferred",
                    &e.processor,
                    json!(e),
                ));
            }
            if e.space == "oam" && e.length == 544 {
                c.add(Asset::new(
                    self,
                    e.offset,
                    e.length,
                    "oam",
                    "inferred",
                    &e.processor,
                    json!(e),
                ));
            }
        }
        for t in &self.code.transfers {
            let Some(count) = t.count else { continue };
            if t.reverse {
                continue;
            }
            let n = if t.step == 0 { 1 } else { count };
            let start = if t.step < 0 {
                let Some(x) = t.source.checked_sub(n as u32 - 1) else {
                    continue;
                };
                x
            } else {
                t.source
            };
            if (start as usize & 65535) + n > 65536 || start >> 16 != t.source >> 16 {
                continue;
            }
            let Some(p) = cart.offset(start) else {
                continue;
            };
            if cart.offset(start + n as u32 - 1) != Some(p + n - 1) {
                continue;
            }
            let proc = architecture(cart, false, t.sa1);
            let mut a = Asset::new(self, p, n, "raw", "inferred", proc, json!(t));
            a.key.push_str(&format!("_{:06X}_{}", t.pc, t.channel));
            c.add(a);
            if t.step == 1 && matches!(t.mode, 0 | 2 | 6) {
                if t.port == 0x2122 && n % 2 == 0 && n <= 512 {
                    c.add(Asset::new(
                        self,
                        p,
                        n,
                        "palette",
                        "inferred",
                        proc,
                        json!(t),
                    ));
                }
                if t.port == 0x2104 && n == 544 {
                    c.add(Asset::new(self, p, n, "oam", "inferred", proc, json!(t)));
                }
            }
            if t.step == 1 && t.port == 0x2118 && t.mode == 1 {
                for (format, size) in [
                    ("tiles2", 16),
                    ("tiles4", 32),
                    ("tiles8", 64),
                    ("tilemap", 2),
                ] {
                    if n % size == 0 {
                        c.add(Asset::new(self, p, n, format, "candidate", proc, json!(t)));
                    }
                }
            }
        }
        // A proven byte/word read says nothing about the array's full length.
        let mut reads = BTreeSet::new();
        for e in self.code.edges.iter().filter(|e| e.kind == "data") {
            let Some((p, q)) = endpoints(cart, e) else {
                continue;
            };
            c.refs.entry(q).or_default().insert((e.source, e.evidence));
            if e.evidence != "operand"
                || !cells[p].is_start()
                || cells[p].gsu.is_some()
                || cart.spc.is_some()
            {
                continue;
            }
            let Some(f) = self.code.inputs.get(&p) else {
                continue;
            };
            let Ok(op) = crate::snes::cpu::decode(&rom[p..], f.state) else {
                continue;
            };
            let width = match op.name {
                "ldx" | "ldy" | "cpx" | "cpy" => f.state.x,
                "lda" | "adc" | "sbc" | "and" | "ora" | "eor" | "cmp" | "bit" => f.state.m,
                _ => continue,
            };
            let Some(narrow) = width else { continue };
            let n = if narrow { 1 } else { 2 };
            if cart.offset(e.target + n as u32 - 1) == Some(q + n - 1)
                && !cells[q].manual
                && !cells[q].pointer
            {
                let proc = architecture(cart, false, cells[p].sa1);
                reads.insert(q);
                c.add(Asset::new(
                    self,
                    q,
                    n,
                    "raw",
                    "inferred",
                    proc,
                    json!("operand_read"),
                ));
            }
        }
        for (&p, f) in &self.code.inputs {
            if cart.spc.is_some() || cells[p].gsu.is_some() || !cells[p].is_start() {
                continue;
            }
            let Ok(op) = crate::snes::cpu::decode(&rom[p..], f.state) else {
                continue;
            };
            use crate::snes::cpu::Addr;
            let base = match op.addr {
                Addr::Ax | Addr::Ay => f.db.map(|b| (u32::from(b) << 16) | op.value),
                Addr::FarX => Some(op.value),
                _ => None,
            };
            if let Some(q) = base.and_then(|x| cart.offset(x)) {
                c.refs
                    .entry(q)
                    .or_default()
                    .insert((cart.canonical(p), "indexed_base"));
            }
        }
        let mut i = 0;
        while i < rom.len() {
            let cell = cells[i];
            if cell.size == 0 && (cell.manual || cell.pointer) {
                let p = i;
                i += 1;
                while i < rom.len()
                    && cells[i].size == 0
                    && !cells[i].label
                    && cells[i].manual == cell.manual
                    && cells[i].pointer == cell.pointer
                {
                    i += 1;
                }
                let mut a = Asset::new(
                    self,
                    p,
                    i - p,
                    "raw",
                    if cell.manual { "reviewed" } else { "inferred" },
                    cpu,
                    json!(if cell.pointer { "pointer" } else { "data" }),
                );
                if let Some(&width) = cart.review.tables.get(&p) {
                    a.kind = "pointers".into();
                    a.params.width = Some(width);
                }
                c.add(a);
            } else {
                i += 1;
            }
        }
        if cart.spc.is_some()
            && let Some(&dir) = self.rom.get(0x1005d)
        {
            let table = usize::from(dir) << 8;
            let mut count = 0;
            for voice in 0..8 {
                let Some(&num) = self.rom.get(0x10004 + voice * 16) else {
                    break;
                };
                let slot = table + usize::from(num) * 4;
                let Some(pair) = rom.get(slot..slot + 4) else {
                    continue;
                };
                let p = usize::from(u16::from_le_bytes([pair[0], pair[1]]));
                let lp = usize::from(u16::from_le_bytes([pair[2], pair[3]]));
                if let Some(n) = rom[p..]
                    .chunks_exact(9)
                    .position(|b| b[0] & 1 != 0)
                    .map(|i| (i + 1) * 9)
                {
                    let looping = rom[p + n - 9] & 2 != 0;
                    if looping && (!(p..p + n).contains(&lp) || (lp - p) % 9 != 0) {
                        continue;
                    }
                    let mut a = Asset::new(
                        self,
                        p,
                        n,
                        "brr",
                        "inferred",
                        cpu,
                        json!({"directory":slot,"sample":num}),
                    );
                    if looping {
                        a.params.loop_offset = Some(lp - p);
                    }
                    c.add(a);
                    count = count.max(usize::from(num) + 1);
                }
            }
            if count > 0 {
                c.add(Asset::new(
                    self,
                    table,
                    count * 4,
                    "directory",
                    "inferred",
                    cpu,
                    json!("DSP_DIR"),
                ));
            }
        }
        for p in c.refs.keys().copied().take(LIMIT).collect::<Vec<_>>() {
            if cells[p].size != 0 || cart.header().contains(&p) {
                continue;
            }
            let rest = &rom[p..rom.len().min(p + 1025)];
            let n = rest.iter().take_while(|&&v| (32..127).contains(&v)).count();
            if n >= 6 && rest.get(n) == Some(&0) {
                c.add(Asset::new(
                    self,
                    p,
                    n + 1,
                    "text",
                    "candidate",
                    cpu,
                    json!("printable_terminated"),
                ));
            }
            if !reads.contains(&p) && !cells[p].manual && !cells[p].pointer {
                c.add(Asset::new(
                    self,
                    p,
                    1,
                    "raw",
                    "candidate",
                    cpu,
                    json!("referenced_byte"),
                ));
            }
        }
        c.assets
            .retain(|k, a| a.evidence == "reviewed" || !cart.review.rejected.contains(k));
        let mut protected = vec![0u32; rom.len() + 1];
        for (p, cell) in cells.iter().enumerate() {
            protected[p + 1] =
                protected[p] + u32::from(cell.size != 0 || cart.header().contains(&p));
        }
        for a in c.assets.values_mut() {
            a.conflict = protected[a.end()] != protected[a.offset];
        }
        c
    }

    fn references<'a>(
        &'a self,
        c: &'a Catalog,
        range: std::ops::Range<usize>,
    ) -> impl Iterator<Item = Value> + 'a {
        c.refs.range(range).flat_map(move |(&p,refs)|refs.iter().map(move |&(pc,evidence)|{
            let owner=self.cart.offset(pc).and_then(|q|self.owner(q));
            json!({"site":format!("0x{pc:06X}"),"offset":p,"evidence":evidence,"function":owner.map(|q|self.name(q))})
        }))
    }
    fn filter_address(&self, f: &Filter) -> Result<Option<usize>> {
        f.address
            .as_deref()
            .map(|s| {
                self.offset(u64::from_str_radix(s.trim_start_matches("0x"), 16)?)
                    .context("unmapped address")
            })
            .transpose()
    }
    pub fn assets(&self, f: &Filter) -> Result<Value> {
        let c = self.catalog();
        let addr = self.filter_address(f)?;
        let mut out = self.page(
            "assets",
            f.offset,
            f.limit,
            c.assets
                .values()
                .filter(|a| {
                    f.kind.as_ref().is_none_or(|x| x == &a.kind)
                        && f.processor.as_ref().is_none_or(|x| x == &a.processor)
                        && f.evidence.as_ref().is_none_or(|x| x == a.evidence)
                        && addr.is_none_or(|p| (a.offset..a.end()).contains(&p))
                })
                .map(|a| json!(a)),
        )?;
        out["catalog_limited"] = json!(c.limited);
        Ok(out)
    }
    pub fn asset(&self, key: &str, offset: usize, limit: usize) -> Result<Value> {
        let c = self.catalog();
        let a = c.assets.get(key).context("unknown asset key")?;
        let mut out = self.page(
            "references",
            offset,
            limit,
            self.references(&c, a.offset..a.end()),
        )?;
        out["asset"] = json!(a);
        let (preview, diagnostic) = self.previews(&c, a);
        out["decoded"] = preview.metadata;
        out["diagnostic"] = json!(diagnostic);
        out["previews"] = json!(
            preview
                .files
                .iter()
                .map(|(ext, b)| json!({"extension":ext,"bytes":b.len()}))
                .collect::<Vec<_>>()
        );
        out["related"] = json!(
            c.assets
                .values()
                .filter(|x| x.key != key && x.offset < a.end() && x.end() > a.offset)
                .take(64)
                .map(|x| &x.key)
                .collect::<Vec<_>>()
        );
        Ok(out)
    }
}

impl Index {
    pub fn data(&self, f: &Filter) -> Result<Value> {
        let c = self.catalog();
        self.inventory(&c, f)
    }
    fn inventory(&self, c: &Catalog, f: &Filter) -> Result<Value> {
        ensure!((1..=256).contains(&f.limit), "page limit must be 1 to 256");
        let address = self.filter_address(f)?;
        let mut points = BTreeMap::<usize, Vec<(bool, &str)>>::new();
        for a in c.assets.values() {
            points.entry(a.offset).or_default().push((true, &a.key));
            points.entry(a.end()).or_default().push((false, &a.key));
        }
        let mut active = BTreeSet::new();
        let mut owners = 0usize;
        let mut counts = BTreeMap::<&str, usize>::new();
        let mut total = 0;
        let mut ranges = vec![];
        let cart = &self.cart;
        let mut points = points.into_iter().peekable();
        let mut i = 0;
        let mut conflict = 0;
        let mut shared = 0;
        let mut previous = (false, false, false, false);
        while i < cart.rom_bytes {
            if points.peek().is_some_and(|e| e.0 == i) {
                for (add, k) in points.next().unwrap().1 {
                    let rank = match c.assets[k].evidence {
                        "reviewed" => 3,
                        "observed" => 2,
                        "inferred" => 1,
                        _ => 0,
                    };
                    if add {
                        active.insert((rank, k));
                        owners += usize::from(rank != 0);
                    } else {
                        active.remove(&(rank, k));
                        owners -= usize::from(rank != 0);
                    }
                }
            }
            let cell = self.code.cells[i];
            if cell.size != 255 {
                previous = (
                    cell.gsu.is_some(),
                    cell.sa1,
                    cell.manual,
                    cell.observed != 0,
                );
            }
            let code = cell.size != 0;
            let header = cart.header().contains(&i);
            let begin = i;
            let end = points.peek().map_or(cart.rom_bytes, |e| e.0);
            i += 1;
            while i < end {
                let next = self.code.cells[i];
                if (next.size != 0) != code
                    || next.size != 255
                        && (
                            next.gsu.is_some(),
                            next.sa1,
                            next.manual,
                            next.observed != 0,
                        ) != previous
                    || cart.header().contains(&i) != header
                {
                    break;
                }
                i += 1;
            }
            let mut evidence = "unknown";
            let mut proc = architecture(cart, previous.0, previous.1);
            if let Some(&(_, k)) = active.last() {
                let a = &c.assets[k];
                evidence = a.evidence;
                if !code {
                    proc = &a.processor;
                }
            }
            let kind = if header {
                "header"
            } else if code {
                "code"
            } else if owners > 0 {
                "data"
            } else {
                "unknown"
            };
            if code {
                evidence = if previous.2 {
                    "reviewed"
                } else if previous.3 {
                    "observed"
                } else {
                    "inferred"
                };
            }
            let overlap = (code || header) && owners > 0;
            if overlap {
                conflict += i - begin;
            }
            if owners > 1 {
                shared += i - begin;
            }
            *counts.entry(kind).or_default() += i - begin;
            if address.is_some_and(|a| !(begin..i).contains(&a))
                || f.kind.as_deref().is_some_and(|x| x != kind)
                || f.processor.as_deref().is_some_and(|x| x != proc)
                || f.evidence.as_deref().is_some_and(|x| x != evidence)
            {
                continue;
            }
            if total >= f.offset && ranges.len() < f.limit {
                ranges.push(json!({"offset":begin,"file_offset":begin+cart.prefix_bytes,"length":i-begin,"address":format!("0x{:06X}",cart.canonical(begin)),"kind":kind,"processor":proc,"evidence":evidence,"conflict":overlap,"owners":active.iter().map(|(_,k)|k).take(32).collect::<Vec<_>>(),"owner_count":active.len()}));
            }
            total += 1;
        }
        ensure!(f.offset <= total, "offset exceeds total {total}");
        let mut out = self.base();
        out["coverage"] = json!({"bytes":cart.rom_bytes,"by_kind":counts,"conflict_bytes":conflict,"shared_bytes":shared,"catalog_limited":c.limited,"transfers":self.code.transfers.len(),"assets":c.assets.len()});
        out["total"] = json!(total);
        out["offset"] = json!(f.offset);
        out["next_offset"] =
            json!((f.offset + ranges.len() < total).then_some(f.offset + ranges.len()));
        out["ranges"] = Value::Array(ranges);
        Ok(out)
    }
}
