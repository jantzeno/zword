//! Logical assets may overlap. Physical coverage counts each byte once.
mod codec;
mod export;
mod records;
use super::{Index, architecture, endpoints};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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
    pub(crate) fn check(&self, kind: &str, length: usize) -> Result<()> {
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
                    | "records"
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
        if kind == "records" {
            let width = self.width.context("records require a byte width")?;
            ensure!(
                self.compression.is_none()
                    && length.is_multiple_of(width)
                    && (1..=65536).contains(&(length / width)),
                "records require 1 to 65536 complete uncompressed rows"
            );
        }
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
#[derive(Debug, Serialize)]
struct Asset {
    key: String,
    kind: String,
    processor: String,
    offset: usize,
    #[serde(serialize_with = "stored_length")]
    length: usize,
    address: String,
    evidence: &'static str,
    source: Value,
    params: Params,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_count: Option<usize>,
    conflict: bool,
}
// A captured stream start has an address but owns no bytes until bounded.
fn stored_length<S: serde::Serializer>(n: &usize, s: S) -> Result<S::Ok, S::Error> {
    (*n != 0).then_some(*n).serialize(s)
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
            record_count: None,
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
    fn add(&mut self, mut a: Asset) {
        if a.kind == "records" {
            let width = a.params.width.unwrap();
            a.record_count = Some(a.length / width);
            if a.evidence != "reviewed" {
                a.key.push_str(&format!("_{width}"));
            }
        }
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
            a.offset..a.end().max(a.offset + 1)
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
        let mut events = cart.capture.events.iter().peekable();
        while let Some(e) = events.next() {
            let mut length = e.length;
            let mut count = 1;
            if let Some(pc) = e.pc {
                c.refs.entry(e.offset).or_default().insert((pc, "capture"));
            }
            // Merge only contiguous mappings. This does not imply one DMA operation.
            while e.access == "transfer"
                && let Some(next) = events.next_if(|x| {
                    x.processor == e.processor
                        && x.pc == e.pc
                        && x.access == e.access
                        && x.space == e.space
                        && x.offset == e.offset + length
                        && x.target == e.target + length
                        && e.offset % cart.bank_size() + length + x.length <= cart.bank_size()
                })
            {
                if let Some(pc) = next.pc {
                    c.refs
                        .entry(next.offset)
                        .or_default()
                        .insert((pc, "capture"));
                }
                length += next.length;
                count += 1;
            }
            let mut source = json!(e);
            source["length"] = json!(length);
            source["events"] = json!(count);
            let mut a = Asset::new(
                self,
                e.offset,
                length,
                "raw",
                "observed",
                &e.processor,
                source.clone(),
            );
            a.key.push_str(&format!("_{}_{:X}", e.space, e.target));
            c.add(a);
            if e.space == "cgram" && length % 2 == 0 && e.target % 2 == 0 {
                c.add(Asset::new(
                    self,
                    e.offset,
                    length,
                    "palette",
                    "inferred",
                    &e.processor,
                    source,
                ));
            } else if e.space == "oam" && length == 544 {
                c.add(Asset::new(
                    self,
                    e.offset,
                    length,
                    "oam",
                    "inferred",
                    &e.processor,
                    source,
                ));
            }
        }
        for r in &self.code.ranges {
            if r.kind == "record_field" {
                continue;
            }
            let proc = architecture(cart, false, r.sa1);
            let table = matches!(r.kind, "table" | "pointers");
            let mut a = Asset::new(
                self,
                r.offset,
                r.length,
                if table { r.kind } else { "raw" },
                "inferred",
                proc,
                json!(r),
            );
            if table {
                a.params.width = Some(r.width);
                if r.kind == "pointers" && r.width == 2 {
                    a.params.bank = Some((r.site >> 16) as u8);
                }
            }
            c.refs.entry(r.offset).or_default().insert((r.site, r.kind));
            c.add(a);
        }
        let mut scan_budget = 4 * 1024 * 1024;
        let mut uploads = BTreeMap::new();
        for t in &self.code.transfers {
            if !t.reverse
                && t.step == 1
                && (0x7e0000..0x800000).contains(&t.source)
                && let Some(n) = t.count
                && (t.source as usize & 65535) + n <= 65536
            {
                uploads
                    .entry(((t.source - 0x7e0000) as usize, n))
                    .or_insert(t);
            }
        }
        for stream in &cart.capture.streams {
            let p = stream.offset;
            if let Some(pc) = stream.pc {
                c.refs.entry(p).or_default().insert((pc, "decompression"));
            }
            let n = stream.length.unwrap_or(0);
            let mut source = json!(stream);
            if let Some(key) = stream.output_wram.zip(stream.decoded_length)
                && let Some(t) = uploads.get(&key)
            {
                source["possible_upload"] = json!(t);
            }
            let mut a = Asset::new(
                self,
                p,
                n,
                "raw",
                if n == 0 { "candidate" } else { "observed" },
                cpu,
                source.clone(),
            );
            a.key.push_str("_stream");
            c.add(a);
            if scan_budget == 0 {
                c.limited = true;
                continue;
            }
            let cap = stream
                .length
                .unwrap_or(cart.bank_size() - p % cart.bank_size())
                .min(rom.len() - p)
                .min(scan_budget);
            let safe = cells[p..p + cap]
                .iter()
                .enumerate()
                .take_while(|(i, x)| x.size == 0 && !x.manual && !cart.header().contains(&(p + i)))
                .count();
            for format in ["lc_lz2", "byte_rle"] {
                if let Ok((decoded, consumed)) = codec::decompress(&rom[p..p + safe], format) {
                    if decoded.len() > scan_budget {
                        c.limited = true;
                        continue;
                    }
                    scan_budget -= decoded.len();
                    if stream.decoded_length.is_some_and(|n| n != decoded.len())
                        || stream.length.is_some_and(|n| n != consumed)
                    {
                        continue;
                    }
                    let mut a =
                        Asset::new(self, p, consumed, "raw", "candidate", cpu, source.clone());
                    a.key.push_str(&format!("_{format}"));
                    a.params.compression = Some(format.into());
                    c.add(a);
                }
            }
            scan_budget = scan_budget.saturating_sub(cap);
        }
        for t in &self.code.transfers {
            if t.hdma {
                if scan_budget == 0 {
                    c.limited = true;
                    continue;
                }
                self.hdma(t, &mut c, &mut scan_budget);
                continue;
            }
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
            let Some(p) = t.copied_from.or_else(|| cart.offset(start)) else {
                continue;
            };
            if t.copied_from.is_none() && cart.offset(start + n as u32 - 1) != Some(p + n - 1) {
                continue;
            }
            let proc = architecture(cart, false, t.sa1);
            c.refs.entry(p).or_default().insert((t.pc, "dma_source"));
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
            if t.step == 1 && t.port == 0x2118 && matches!(t.mode, 1 | 5) {
                for (format, size) in [
                    ("tiles2", 16),
                    ("tiles4", 32),
                    ("tiles8", 64),
                    ("tilemap", 2),
                ] {
                    if n % size == 0 && t.format.is_none_or(|kind| kind == format) {
                        c.add(Asset::new(
                            self,
                            p,
                            n,
                            format,
                            if t.format.is_some() {
                                "inferred"
                            } else {
                                "candidate"
                            },
                            proc,
                            json!(t),
                        ));
                    }
                }
            }
        }
        let mut reads = BTreeSet::new();
        let mut spans = BTreeMap::new();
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
                spans
                    .entry((proc, n, q))
                    .and_modify(|site| *site = None)
                    .or_insert(Some(e.source));
            }
        }
        let mut bases = BTreeSet::new();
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
                if matches!(
                    op.name,
                    "lda" | "ldx" | "ldy" | "adc" | "and" | "ora" | "eor" | "sbc" | "cmp" | "bit"
                ) {
                    bases.insert((architecture(cart, false, cells[p].sa1), q));
                }
                c.refs
                    .entry(q)
                    .or_default()
                    .insert((cart.canonical(p), "indexed_base"));
            }
        }
        self.record_tables(&mut c, spans, bases);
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
            let mut samples = BTreeMap::new();
            for voice in 0..8 {
                if let Some(&num) = self.rom.get(0x10004 + voice * 16) {
                    samples.insert(num, None);
                }
            }
            for e in &self.code.edges {
                if e.kind == "dsp_write" && e.target & 15 == 4 {
                    samples
                        .entry(rom[e.source as usize + 1])
                        .or_insert(Some(e.source));
                }
            }
            for (num, writer) in samples {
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
                        if writer.is_some() {
                            "candidate"
                        } else {
                            "inferred"
                        },
                        cpu,
                        json!({"directory":slot,"sample":num,"writer":writer}),
                    );
                    if looping {
                        a.params.loop_offset = Some(lp - p);
                    }
                    c.add(a);
                    if let Some(pc) = writer {
                        c.refs.entry(p).or_default().insert((pc, "dsp_sample"));
                        c.refs
                            .entry(slot)
                            .or_default()
                            .insert((pc, "dsp_directory"));
                    } else {
                        count = count.max(usize::from(num) + 1);
                    }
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
            if cells[p].size != 0
                || cart.header().contains(&p)
                || c.refs[&p].iter().all(|&(_, kind)| kind == "decompression")
            {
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
                        && addr.is_none_or(|p| (a.offset..a.end().max(a.offset + 1)).contains(&p))
                })
                .map(|a| json!(a)),
        )?;
        out["catalog_limited"] = json!(c.limited);
        Ok(out)
    }
    pub fn asset(&self, key: &str, offset: usize, limit: usize) -> Result<Value> {
        self.asset_page(key, offset, limit, false, None)
    }
    pub fn asset_page(
        &self,
        key: &str,
        offset: usize,
        limit: usize,
        records: bool,
        record: Option<usize>,
    ) -> Result<Value> {
        let c = self.catalog();
        let a = c.assets.get(key).context("unknown asset key")?;
        if records || record.is_some() {
            return self.record_page(&c, a, offset, limit, records, record);
        }
        let mut out = self.page(
            "references",
            offset,
            limit,
            self.references(&c, a.offset..a.end().max(a.offset + 1)),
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
                .filter(|x| a.length > 0
                    && x.length > 0
                    && x.key != key
                    && x.offset < a.end()
                    && x.end() > a.offset)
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
            if a.length == 0 {
                continue;
            }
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

impl Index {
    // Parse only a programmed channel. An incomplete table supplies no
    // extent, and the indirect payloads are independent of the table.
    fn hdma(&self, t: &crate::snes::hardware::Transfer, c: &mut Catalog, budget: &mut usize) {
        let Some(start) = self.cart.offset(t.source) else {
            return;
        };
        let mut p = start;
        let mut payloads = vec![];
        let proc = architecture(&self.cart, false, t.sa1);
        let end = (start + self.cart.bank_size() - start % self.cart.bank_size())
            .min(self.cart.rom_bytes);
        while p < end && p - start < 65536 && *budget > 0 {
            let b = self.rom[p];
            p += 1;
            *budget -= 1;
            if b == 0 {
                if p == start + 1
                    || self.code.cells[start..p]
                        .iter()
                        .any(|x| x.size != 0 || x.manual)
                    || (p > self.cart.header().start && start < self.cart.header().end)
                {
                    return;
                }
                let mut a = Asset::new(self, start, p - start, "table", "inferred", proc, json!(t));
                a.key.push_str("_hdma");
                a.params.width = Some(1);
                c.add(a);
                c.refs
                    .entry(start)
                    .or_default()
                    .insert((t.pc, "hdma_table"));
                for (q, n) in payloads {
                    c.refs.entry(q).or_default().insert((t.pc, "hdma_payload"));
                    c.add(Asset::new(self, q, n, "raw", "inferred", proc, json!(t)));
                }
                return;
            }
            let rows = if b & 128 == 0 {
                1
            } else if b == 128 {
                128
            } else {
                usize::from(b & 127)
            };
            let n = rows * usize::from(t.unit);
            if t.indirect {
                if p + 2 > end {
                    return;
                }
                if !t.reverse
                    && let Some(bank) = t.indirect_bank
                {
                    let addr = (u32::from(bank) << 16)
                        | u32::from(u16::from_le_bytes([self.rom[p], self.rom[p + 1]]));
                    if let Some(q) = self.cart.offset(addr)
                        && (addr as usize & 65535) + n <= 65536
                        && self.cart.offset(addr + n as u32 - 1) == Some(q + n - 1)
                    {
                        payloads.push((q, n));
                    }
                }
                p += 2;
            } else {
                if t.reverse {
                    return;
                }
                p += n;
            }
        }
    }
}
