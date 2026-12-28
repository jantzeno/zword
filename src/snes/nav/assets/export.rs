use super::{Asset, Catalog, Filter, Index, codec};
use crate::store;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

fn category(kind: &str) -> &'static str {
    match kind {
        "palette" => "palettes",
        "tiles2" | "tiles4" | "tiles8" | "mode7" => "graphics",
        "tilemap" => "tilemaps",
        "oam" => "sprites",
        "brr" | "directory" => "audio",
        "text" => "text",
        "level" => "levels",
        "script" => "scripts",
        _ => "tables",
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn card(a: &Asset, item: &Value) -> String {
    // Keys and extensions are restricted to safe filename characters.
    let key = &a.key;
    let mut html = format!(
        r#"<article id="{key}" data-kind="{}" data-evidence="{}"><h2>{key}</h2><small>{} · {} · {} bytes · {} · {}</small>"#,
        a.kind, a.evidence, a.address, a.processor, a.length, a.evidence, a.kind
    );
    if let Some(count) = a.record_count {
        html.push_str(&format!(
            "<p>{count} records of {} bytes</p>",
            a.params.width.unwrap()
        ));
    }
    if let Some(port) = a.source.get("port").and_then(Value::as_u64) {
        let name =
            crate::snes::hardware::name(port as u32).unwrap_or_else(|| format!("0x{port:04X}"));
        html.push_str(&format!("<p>DMA to {name}</p>"));
    }
    if let Some(space) = a.source.get("space").and_then(Value::as_str) {
        html.push_str(&format!("<p>Transfer to {}</p>", escape(space)));
    }
    for (ext, path) in item["files"].as_object().unwrap() {
        let path = path.as_str().unwrap();
        if ext == "png" {
            html.push_str(&format!(r#"<figure><img src="{path}" alt="{key} preview" loading="lazy" role="button" tabindex="0" aria-pressed="false"></figure>"#));
        }
        if ext == "wav" {
            html.push_str(&format!(
                r#"<audio controls preload="none" src="{path}" aria-label="{key}"></audio>"#
            ));
        }
    }
    if let Some(reason) = item["diagnostic"].as_str() {
        html.push_str(&format!("<strong>{}</strong>", escape(reason)));
    }
    for key in [&a.params.tiles, &a.params.palette].into_iter().flatten() {
        html.push_str(&format!(r##"<p>Uses <a href="#{key}">{key}</a></p>"##));
    }
    for r in item["references"].as_array().unwrap().iter().take(6) {
        html.push_str(&format!(
            "<p>{} · {} · {}</p>",
            escape(r["function"].as_str().unwrap_or("unknown routine")),
            escape(r["site"].as_str().unwrap_or("")),
            escape(r["evidence"].as_str().unwrap_or(""))
        ));
    }
    html.push_str("<footer>");
    for (ext, path) in item["files"].as_object().unwrap() {
        html.push_str(&format!(
            r#"<a download href="{}">{ext}</a>"#,
            path.as_str().unwrap()
        ));
    }
    html.push_str("</footer></article>");
    html
}

impl Index {
    pub fn for_assets(root: &Path, id: &str, revision: Option<u64>) -> Result<Self> {
        Self::open_revision(root, id, revision)?
            .context("expected a SNES snapshot or saved analysis")
    }
    pub(super) fn previews(&self, c: &Catalog, a: &Asset) -> (codec::Preview, Option<String>) {
        if a.length == 0 {
            return (Default::default(), Some("unknown stored length".into()));
        }
        if a.conflict {
            return (Default::default(), Some("overlaps code or header".into()));
        }
        match codec::decode(self, c, a) {
            Ok(p) => (p, None),
            Err(e) => (Default::default(), Some(e.to_string())),
        }
    }

    /// Export a new private directory. Assets are independent of assembly output.
    pub fn extract(&self, output: &Path, key: Option<&str>, candidates: bool) -> Result<Value> {
        let c = self.catalog();
        let mut manifest = self.base();
        let coverage = self.inventory(
            &c,
            &Filter {
                limit: 1,
                ..Default::default()
            },
        )?["coverage"]
            .take();
        let selected = if let Some(k) = key {
            let mut pending = vec![k];
            let mut keys = std::collections::BTreeSet::new();
            while let Some(k) = pending.pop() {
                if !keys.insert(k) {
                    continue;
                }
                let Some(a) = c.assets.get(k) else {
                    ensure!(Some(k) != key, "unknown asset key");
                    continue;
                };
                for dep in [&a.params.palette, &a.params.tiles].into_iter().flatten() {
                    if c.assets
                        .get(dep)
                        .is_some_and(|x| !x.conflict && x.evidence != "candidate")
                    {
                        pending.push(dep);
                    }
                }
            }
            keys.into_iter()
                .filter_map(|k| c.assets.get(k))
                .collect::<Vec<_>>()
        } else {
            c.assets
                .values()
                .filter(|a| {
                    a.length > 0 && ((!a.conflict && a.evidence != "candidate") || candidates)
                })
                .collect()
        };
        ensure!(
            selected.iter().all(|a| a.length != 0),
            "unknown stored length"
        );
        ensure!(selected.len() <= 8192, "too many exports, select one asset");
        store::create_private_directory(output).context("asset export requires a new directory")?;
        for folder in [
            "raw", "palettes", "graphics", "tilemaps", "sprites", "audio", "text", "tables",
            "levels", "scripts",
        ] {
            store::create_private_directory(&output.join(folder))?;
        }
        let mut size = 0usize;
        let mut write = |name: &str, b: &[u8]| -> Result<()> {
            size += b.len();
            ensure!(
                size <= 256 * 1024 * 1024,
                "export exceeds 256 MiB, select one asset"
            );
            let mut f = store::private_file_options().open(output.join(name))?;
            f.write_all(b)?;
            f.flush()?;
            Ok(())
        };
        let mut cards = String::new();
        let mut items = vec![];
        let mut previews = 0;
        let mut failures = 0;
        for a in selected {
            let (p, reason) = self.previews(&c, a);
            let raw = format!("raw/{}.bin", a.key);
            write(&raw, &self.rom[a.offset..a.end()])?;
            let mut files = json!({"raw":raw});
            for (ext, b) in p.files {
                let path = format!(
                    "{}/{}.{}",
                    if ext == "decoded" {
                        "raw"
                    } else {
                        category(&a.kind)
                    },
                    a.key,
                    ext
                );
                write(&path, &b)?;
                files[ext] = json!(path);
                previews += 1;
            }
            let mut item = json!(a);
            item["file_offset"] = json!(self.cart.prefix_bytes + a.offset);
            item["files"] = files;
            item["decoded"] = p.metadata;
            if let Some(reason) = reason {
                item["diagnostic"] = json!(reason);
                failures += 1;
            }
            let refs = self
                .references(&c, a.offset..a.end())
                .take(33)
                .collect::<Vec<_>>();
            item["more_references"] = json!(refs.len() > 32);
            item["references"] = Value::Array(refs.into_iter().take(32).collect());
            cards.push_str(&card(a, &item));
            items.push(item);
        }
        let count = items.len();
        manifest["assets"] = Value::Array(items);
        manifest["schema_version"] = json!(1);
        manifest["catalog_limited"] = json!(c.limited);
        write("coverage.json", &serde_json::to_vec_pretty(&coverage)?)?;
        write("manifest.json", &serde_json::to_vec_pretty(&manifest)?)?;
        write(
            "index.html",
            include_str!("gallery.html")
                .replace("<!-- cards -->", &cards)
                .as_bytes(),
        )?;
        Ok(
            json!({"binary_id":self.id,"revision":self.cart.review.revision,"assets":count,"previews":previews,"diagnostics":failures,"bytes":size,"catalog_limited":c.limited,"output":output}),
        )
    }

    pub fn extract_children(&self, root: &Path, key: &str, max_bytes: u64) -> Result<Value> {
        let c = self.catalog();
        let a = c.assets.get(key).context("unknown asset key")?;
        ensure!(a.length > 0, "unknown stored length");
        let (p, reason) = self.previews(&c, a);
        let mut children = vec![];
        let raw = &self.rom[a.offset..a.end()];
        let total = p.files.iter().map(|(_, b)| b.len()).sum::<usize>() + raw.len();
        ensure!(
            total as u64 <= max_bytes,
            "SNES asset exceeds child byte limit"
        );
        for (ext, bytes) in
            std::iter::once(("raw", raw)).chain(p.files.iter().map(|(ext, b)| (*ext, b.as_slice())))
        {
            let staging = store::Materialization::new(root)?;
            let (_, size, digest, ()) =
                crate::artifact::persist_generated(staging.directory(), max_bytes, |out| {
                    out.write_all(bytes)?;
                    Ok(())
                })?;
            let child = store::adopt_materialized(staging, &digest, size)?;
            let media = match ext {
                "png" => "image/png",
                "wav" => "audio/wav",
                "txt" => "text/plain",
                "json" => "application/json",
                "csv" => "text/csv",
                _ => "application/octet-stream",
            };
            let mut origin = json!({"schema_version":1,"status":"complete","selection":"snes_asset","binary_id":child.binary_id,"size":size,"parent_binary_id":self.id,"revision":self.cart.review.revision,"asset":a,"extension":ext,"media_type":media,"decoded":p.metadata});
            origin["origin_id"] = json!(store::save_child_origin(root, &origin)?);
            children.push(origin);
        }
        Ok(json!({"children":children,"diagnostic":reason,"bytes":total}))
    }
}
