use super::{Asset, Catalog, Index, architecture};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn repeated_site(sites: &[Option<u32>], width: usize) -> Option<(usize, usize)> {
    let site = sites.first().copied().flatten()?;
    let fields = 1 + sites[1..].iter().position(|s| *s == Some(site))?;
    if fields == 1 || fields * width > 4096 {
        return None;
    }
    let count = sites
        .chunks_exact(fields)
        .take_while(|row| row[0] == Some(site) && !row[1..].contains(&Some(site)))
        .count();
    (count >= 3).then_some((fields * width, count))
}

impl Index {
    pub(super) fn record_tables(
        &self,
        c: &mut Catalog,
        mut reads: BTreeMap<(&str, usize, usize), Option<u32>>,
        bases: BTreeSet<(&str, usize)>,
    ) {
        let bank = self.cart.bank_size();
        let clear = |p: usize, end: usize| {
            p / bank == (end - 1) / bank
                && !(p < self.cart.header().end && end > self.cart.header().start)
                && self.code.cells[p..end]
                    .iter()
                    .all(|x| x.size == 0 && !x.pointer && !x.manual)
        };
        let add = |c: &mut Catalog, proc: &str, p, width, count, evidence, source| {
            let mut a = Asset::new(
                self,
                p,
                width * count,
                "records",
                evidence,
                proc,
                json!(source),
            );
            a.params.width = Some(width);
            c.add(a);
        };

        // Consecutive reads cover every byte. Preserve the individual sites in refs.
        let mut sites = Vec::new();
        while let Some(((proc, width, mut p), site)) = reads.pop_first() {
            sites.clear();
            sites.push(site);
            let mut end = p + width;
            if clear(p, end) {
                while reads.first_key_value().map(|(k, _)| *k) == Some((proc, width, end))
                    && end % bank != 0
                    && !self.code.cells[end].label
                    && clear(end, end + width)
                {
                    sites.push(reads.pop_first().unwrap().1);
                    end += width;
                }
            }
            // A recurring first-field read can establish a wider row than one operand.
            if let Some((stride, count)) = repeated_site(&sites, width) {
                add(c, proc, p, stride, count, "inferred", "repeated_read_site");
                p += stride * count;
            }
            let count = (end - p) / width;
            if count >= 3 {
                add(c, proc, p, width, count, "inferred", "contiguous_reads");
            } else {
                for q in (p..end).step_by(width) {
                    c.add(Asset::new(
                        self,
                        q,
                        width,
                        "raw",
                        "inferred",
                        proc,
                        json!("operand_read"),
                    ));
                }
            }
        }

        // Combine strided fields only if one routine covers a complete row.
        let mut groups = BTreeMap::new();
        for r in self.code.ranges.iter().filter(|r| r.kind == "record_field") {
            let Some(owner) = self.cart.offset(r.site).and_then(|p| self.owner(p)) else {
                continue;
            };
            let count = r.length.div_ceil(r.width);
            groups
                .entry((r.sa1, owner, r.width, count))
                .or_insert_with(Vec::new)
                .push(r);
        }
        let mut budget = 65536;
        for ((sa1, _, width, count), mut fields) in groups {
            fields.sort_by_key(|f| f.offset);
            let mut i = 0;
            while i < fields.len() {
                let p = fields[i].offset;
                let mut end = p;
                let start = i;
                while i < fields.len() && fields[i].offset <= end && fields[i].offset < p + width {
                    let f = fields[i];
                    end = end.max(f.offset + f.length % width);
                    i += 1;
                }
                if end != p + width || !clear(p, p + width * count) {
                    continue;
                }
                if (i - start) * count > budget {
                    c.limited = true;
                    return;
                }
                budget -= (i - start) * count;
                for f in &fields[start..i] {
                    for j in 0..count {
                        c.refs
                            .entry(f.offset + j * width)
                            .or_default()
                            .insert((f.site, "record_field"));
                    }
                }
                add(
                    c,
                    architecture(&self.cart, false, sa1),
                    p,
                    width,
                    count,
                    "inferred",
                    "bounded_fields",
                );
            }
        }

        // Equal spacing alone is speculative. The next base bounds the last row.
        let bases = Vec::from_iter(bases);
        let mut i = 0;
        while i + 3 < bases.len() {
            let (proc, p) = bases[i];
            let (other, q) = bases[i + 1];
            if proc != other || q - p > 4096 {
                i += 1;
                continue;
            }
            let width = q - p;
            let mut j = i + 1;
            while j + 1 < bases.len()
                && bases[j + 1] == (proc, bases[j].1 + width)
                && bases[j + 1].1 / bank == p / bank
            {
                j += 1;
            }
            if j - i >= 3 && clear(p, bases[j].1) {
                add(
                    c,
                    proc,
                    p,
                    width,
                    j - i,
                    "candidate",
                    "equally_spaced_bases",
                );
            }
            i = j;
        }
    }

    pub(super) fn record(&self, a: &Asset, index: usize) -> Value {
        let length = a.params.width.unwrap();
        let offset = a.offset + index * length;
        json!({"index":index, "offset":offset,"file_offset":offset+self.cart.prefix_bytes,
            "raw_offset":index*length, "length":length,"address":format!("0x{:06X}",self.cart.canonical(offset))})
    }

    pub(super) fn record_page(
        &self,
        c: &Catalog,
        a: &Asset,
        offset: usize,
        limit: usize,
        records: bool,
        record: Option<usize>,
    ) -> Result<Value> {
        let count = a.record_count.context("expected a records asset")?;
        let width = a.params.width.unwrap();
        let range = |i: usize| a.offset + i * width..a.offset + (i + 1) * width;
        let mut out = if let Some(i) = record {
            ensure!(!records, "select records or a single record");
            ensure!(i < count, "record outside table");
            let mut page = self.page("references", offset, limit, self.references(c, range(i)))?;
            page["record"] = self.record(a, i);
            page
        } else {
            self.page(
                "records",
                offset,
                limit,
                (0..count).map(|i| {
                    let mut row = self.record(a, i);
                    row["reference_count"] =
                        json!(c.refs.range(range(i)).map(|(_, r)| r.len()).sum::<usize>());
                    row
                }),
            )?
        };
        out["asset"] = json!(a);
        Ok(out)
    }
}

#[test]
fn repeated_fields_stop_at_a_stride_change_or_partial_row() {
    let a = Some(1);
    let b = Some(2);
    let c = Some(3);
    assert_eq!(
        repeated_site(&[a, b, c, a, b, c, a, b, c, a, b, a, b], 2),
        Some((6, 3))
    );
    assert_eq!(repeated_site(&[a, b, a, b, a], 1), None);
    assert_eq!(repeated_site(&[None, b, None, b, None, b], 1), None);
    assert_eq!(repeated_site(&[a, b, c, a, b, c, a, b, c], 2), Some((6, 3)));
}
