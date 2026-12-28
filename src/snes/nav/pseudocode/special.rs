//! The graphics and sound processors have separate register files and memory spaces.
use super::{
    InstructionRecord, Site,
    effects::{Lifted, binary, bit, condition, extend, flag, k, loc, r, read, reg, test},
};
use crate::{
    ir::{BinaryOp as B, Effect, EffectiveAddressParts, Location, MipsPredicate as Pred, Value},
    snes::{gsu, spc},
};
use anyhow::{Context, Result, ensure};

fn cast(v: Value, bits: u8, signed: bool) -> Value {
    Value::Extend {
        value: Box::new(v),
        bits: bits.into(),
        signed,
    }
}
fn sz(out: &mut Lifted, v: Value, sign: u8) {
    out.set("S", 1, bit(v.clone(), sign, 16));
    out.set("Z", 1, flag(Pred::Eq, v, k(0, 16)));
}
// Subtraction uses the complement and carry input on both processors.
fn arithmetic(out: &mut Lifted, a: Value, b: Value, bits: u8, sub: bool, carry: bool) -> Value {
    let b = if sub {
        binary(B::Xor, b, k((1 << bits) - 1, bits), bits)
    } else {
        b
    };
    let cin = if carry { r("C", 1) } else { k(sub.into(), 1) };
    let sum = |x, y, n| binary(B::Add, binary(B::Add, x, y, n), extend(cin.clone(), n), n);
    let v = sum(a.clone(), b.clone(), bits);
    out.set(
        "C",
        1,
        bit(
            sum(
                extend(a.clone(), bits * 2),
                extend(b.clone(), bits * 2),
                bits * 2,
            ),
            bits,
            bits * 2,
        ),
    );
    if bits == 8 {
        let lo = |x| binary(B::And, x, k(15, 8), 8);
        out.set("H", 1, bit(sum(lo(a.clone()), lo(b.clone()), 8), 4, 8));
    }
    let diff = |x| binary(B::Xor, x, v.clone(), bits);
    out.set(
        "V",
        1,
        bit(binary(B::And, diff(a), diff(b), bits), bits - 1, bits),
    );
    v
}
fn shift(out: &mut Lifted, v: Value, bits: u8, right: bool, rotate: bool) -> Value {
    out.set(
        "C",
        1,
        bit(v.clone(), if right { 0 } else { bits - 1 }, bits),
    );
    let shifted = binary(
        if right { B::ShiftRight } else { B::ShiftLeft },
        v,
        k(1, bits),
        bits,
    );
    if !rotate {
        return shifted;
    }
    let carry = extend(r("C", 1), bits);
    binary(
        B::Or,
        shifted,
        if right {
            binary(B::ShiftLeft, carry, k((bits - 1).into(), bits), bits)
        } else {
            carry
        },
        bits,
    )
}

pub(super) fn fx(rec: &InstructionRecord, site: &Site) -> Result<Lifted> {
    let mode = site.fx.context("missing Super FX selectors")?;
    let b = rec.bytes.as_slice();
    let op = gsu::decode(b, mode).map_err(|_| anyhow::anyhow!("invalid Super FX instruction"))?;
    ensure!(op.len == b.len(), "invalid Super FX length");
    let mut out = Lifted::new(rec);
    let n = op.code & 15;
    let alt = mode.alt;
    let odd = alt & 1 != 0;
    let reg = format!("R{n}");
    let src = format!("R{}", mode.source);
    let dst = format!("R{}", mode.dest);
    let width = if odd { 8 } else { 16 };
    let v = op.value;
    if site.delay || matches!(op.code,5..=15|0x3c|0x98..=0x9d) {
        let cond = match op.code {
            6..=15 => Some(
                [
                    "S == V", "S != V", "!Z", "Z", "!S", "S", "!C", "C", "!V", "V",
                ][n as usize - 6],
            ),
            0x3c => Some("--R12 != 0"),
            _ => None,
        };
        // The transfer samples flags before the delay slot, never after it.
        if rec.flow == "return" {
            out.statement.code = "return;".into();
        } else {
            out.transfer(site, rec.flow == "call", cond, 24);
        }
        out.ir.effects.clear();
        out.statement.partial = None;
        if rec.flow == "call" {
            out.partial("delayed Super FX call");
        } else {
            if op.code == 0x3c {
                out.set("R12", 16, binary(B::Subtract, r("R12", 16), k(1, 16), 16));
            }
            out.bounded("delayed Super FX transfer", &["R15", "PBR"], false);
        }
        out.statement.indirect = op.code >= 0x3c;
        out.statement.code = format!("after_delay {{ {} }}", out.statement.code);
        return Ok(out);
    }
    let mut partial = None;
    let code = match op.code {
        0 => {
            partial = Some("graphics halt");
            "stop();".into()
        }
        1 => "/* nop */".into(),
        0x10..=0x1f if mode.with => {
            out.set(&reg, 16, r(&src, 16));
            format!("{reg} = {src};")
        }
        0xb0..=0xbf if mode.with => {
            out.set(&dst, 16, r(&reg, 16));
            sz(&mut out, r(&reg, 16), 15);
            out.set("V", 1, bit(r(&reg, 16), 7, 16));
            format!("{dst} = {reg};")
        }
        0x10..=0x2f | 0x3d..=0x3f | 0xb0..=0xbf => format!("/* {} */", op.text()),
        0x30..=0x3b | 0x40..=0x4b => {
            partial = Some("Super FX RAM bank and buffer");
            if op.code < 0x40 {
                format!("gsu_store{width}(RAMBR, {reg}, {src});")
            } else {
                format!("{dst} = gsu_load{width}(RAMBR, {reg});")
            }
        }
        0xa0..=0xaf | 0xf0..=0xff if alt == 0 => {
            let value = if op.len == 2 { v as i8 as u16 } else { v };
            out.set(&reg, 16, k(value.into(), 16));
            format!("{reg} = 0x{value:04X};")
        }
        0xa0..=0xaf | 0xf0..=0xff => {
            let a = if op.len == 2 { v * 2 } else { v };
            partial = Some("Super FX RAM bank and buffer");
            if alt == 2 {
                format!("gsu_store16(RAMBR, 0x{a:04X}, {reg});")
            } else {
                format!("{reg} = gsu_load16(RAMBR, 0x{a:04X});")
            }
        }
        3 | 4 | 0x97 | 0x4d | 0x4f | 0x95 | 0x96 | 0x9e | 0xc0 | 0x9f => {
            let a = r(&src, 16);
            let (value, text) = match op.code {
                3 => (shift(&mut out, a, 16, true, false), format!("{src} >> 1")),
                4 => (
                    shift(&mut out, a, 16, false, true),
                    format!("rol16({src}, C)"),
                ),
                0x97 => (
                    shift(&mut out, a, 16, true, true),
                    format!("ror16({src}, C)"),
                ),
                0x4d => (
                    binary(B::RotateRight, a, k(8, 16), 16),
                    format!("swap_bytes({src})"),
                ),
                0x4f => (binary(B::Xor, a, k(65535, 16), 16), format!("~{src}")),
                0x95 => (cast(r(&src, 8), 16, true), format!("i8({src})")),
                0x96 => {
                    out.set("C", 1, bit(a.clone(), 0, 16));
                    let v = binary(B::ShiftArithmeticRight, a.clone(), k(1, 16), 16);
                    if odd {
                        (
                            test(Pred::Eq, a, k(65535, 16), k(0, 16), v, 16),
                            format!("div2({src})"),
                        )
                    } else {
                        (v, format!("i16({src}) >> 1"))
                    }
                }
                0x9e => (extend(r(&src, 8), 16), format!("lo8({src})")),
                0xc0 => (
                    binary(B::ShiftRight, a, k(8, 16), 16),
                    format!("hi8({src})"),
                ),
                _ => {
                    let product = binary(
                        B::Multiply,
                        cast(a, 32, true),
                        cast(r("R6", 16), 32, true),
                        32,
                    );
                    out.set("C", 1, bit(product.clone(), 15, 32));
                    if odd && dst != "R4" {
                        out.set("R4", 16, binary(B::And, product.clone(), k(65535, 32), 16));
                    }
                    (
                        binary(B::ShiftRight, product, k(16, 32), 16),
                        format!("hi16(i16({src}) * i16(R6))"),
                    )
                }
            };
            out.set(&dst, 16, value.clone());
            sz(
                &mut out,
                value,
                if matches!(op.code, 0x9e | 0xc0) {
                    7
                } else {
                    15
                },
            );
            if op.code == 0x9f && odd && dst != "R4" {
                format!("({dst}, R4) = split32(i16({src}) * i16(R6));")
            } else {
                format!("{dst} = {text};")
            }
        }
        0x70 => {
            let x = binary(
                B::Or,
                binary(B::And, r("R7", 16), k(0xff00, 16), 16),
                binary(B::ShiftRight, r("R8", 16), k(8, 16), 16),
                16,
            );
            for (f, m) in [("V", 0xc0c0), ("S", 0x8080), ("C", 0xe0e0), ("Z", 0xf0f0)] {
                out.set(
                    f,
                    1,
                    flag(Pred::Ne, binary(B::And, x.clone(), k(m, 16), 16), k(0, 16)),
                );
            }
            out.set(&dst, 16, x);
            format!("{dst} = join8(hi8(R7), hi8(R8));")
        }
        0xdf if alt >= 2 => {
            let (bank, mask) = if odd { ("ROMBR", 127) } else { ("RAMBR", 1) };
            out.set(bank, 8, binary(B::And, r(&src, 8), k(mask, 8), 8));
            format!("{bank} = {src} & {mask};")
        }
        0xef => {
            let x = cast(r("ROMBUF", 8), 16, alt == 3);
            let (v, expr) = match alt {
                1 => (
                    binary(
                        B::Or,
                        binary(B::ShiftLeft, x, k(8, 16), 16),
                        extend(r(&src, 8), 16),
                        16,
                    ),
                    format!("join8(ROMBUF, lo8({src}))"),
                ),
                2 => (
                    binary(B::Or, x, binary(B::And, r(&src, 16), k(0xff00, 16), 16), 16),
                    format!("join8(hi8({src}), ROMBUF)"),
                ),
                3 => (x, "i8(ROMBUF)".into()),
                _ => (x, "ROMBUF".into()),
            };
            out.set(&dst, 16, v);
            format!("{dst} = {expr};")
        }
        0x4e | 0xdf => {
            let (dest, value) = if op.code == 0xdf {
                ("COLR", "color(ROMBUF)")
            } else if odd {
                ("POR", src.as_str())
            } else {
                ("COLR", src.as_str())
            };
            out.bounded("pixel format and color mode", &[dest], false);
            format!("{dest} = {value};")
        }
        0x02 | 0x90 => {
            out.bounded("graphics cache or buffered write", &[], true);
            if op.code == 2 {
                "cache();".into()
            } else {
                format!("store_last_ram({src});")
            }
        }

        0x50..=0x6f | 0x71..=0x8f | 0xc1..=0xcf => {
            let imm = alt >= 2 && !(op.code >> 4 == 6 && alt == 3);
            let rhs = if imm { n.to_string() } else { reg.clone() };
            let val = if imm { k(n.into(), 16) } else { r(&reg, 16) };
            let a = r(&src, 16);
            let group = op.code >> 4;
            let compare = group == 6 && alt == 3;
            let (value, expr) = match group {
                5 | 6 => {
                    let v = arithmetic(&mut out, a, val, 16, group == 6, odd && !compare);
                    let expr = if odd {
                        format!(
                            "{}16({src}, {rhs}, C)",
                            if group == 5 { "adc" } else { "sbc" }
                        )
                    } else {
                        format!("u16({src} {} {rhs})", if group == 5 { "+" } else { "-" })
                    };
                    (v, expr)
                }
                8 => {
                    let arg = if imm { k(n.into(), 8) } else { r(&reg, 8) };
                    let ty = if odd { "u8" } else { "i8" };
                    (
                        binary(
                            B::Multiply,
                            cast(r(&src, 8), 16, !odd),
                            cast(arg, 16, !odd),
                            16,
                        ),
                        format!("{ty}({src}) * {ty}({rhs})"),
                    )
                }
                7 if odd => (
                    binary(B::And, a, binary(B::Xor, val, k(65535, 16), 16), 16),
                    format!("{src} & ~{rhs}"),
                ),
                _ => {
                    let (op, sym) = if group == 7 {
                        (B::And, "&")
                    } else if odd {
                        (B::Xor, "^")
                    } else {
                        (B::Or, "|")
                    };
                    (binary(op, a, val, 16), format!("{src} {sym} {rhs}"))
                }
            };
            sz(&mut out, value.clone(), 15);
            if compare {
                format!("compare16({src}, {rhs});")
            } else {
                out.set(&dst, 16, value);
                format!("{dst} = {expr};")
            }
        }
        0xd0..=0xde | 0xe0..=0xee => {
            let (operator, symbol) = if op.code < 0xe0 {
                (B::Add, "+")
            } else {
                (B::Subtract, "-")
            };
            let value = binary(operator, r(&reg, 16), k(1, 16), 16);
            sz(&mut out, value.clone(), 15);
            out.set(&reg, 16, value);
            format!("{reg} = u16({reg} {symbol} 1);")
        }
        0x91..=0x94 => {
            out.bounded("link register pipeline", &["R11"], false);
            format!("R11 = u16(R15 + {n});")
        }
        0x4c => {
            partial = Some("pixel cache");
            if odd {
                format!("{dst} = read_pixel(R1, R2);")
            } else {
                "plot(R1++, R2, COLR);".into()
            }
        }
        _ => return Ok(Lifted::opaque(rec, "Super FX processor effect")),
    };
    if let Some(why) = partial {
        match op.code {
            0x30..=0x3b => out.bounded(why, &["RAMADDR"], true),
            0x40..=0x4b => out.bounded(why, &[&dst, "RAMADDR"], false),
            0xa0..=0xaf | 0xf0..=0xff if alt == 2 => out.bounded(why, &["RAMADDR"], true),
            0xa0..=0xaf | 0xf0..=0xff => out.bounded(why, &[&reg, "RAMADDR"], false),
            0x4c if odd => out.bounded(why, &[&dst, "S", "Z"], false),
            0x4c => out.bounded(why, &["R1"], true),
            _ => out.partial(why),
        }
    }
    if out.ir.effects.iter().any(|e| match e {
        Effect::Write {
            destination: Location::Register { slice },
            ..
        } => slice.root == "R14",
        Effect::BoundedOpaque { registers, .. } => registers.iter().any(|x| x == "R14"),
        _ => false,
    }) {
        out.bounded("ROM buffer refill", &["ROMBUF"], false);
    }
    out.statement.code = code;
    Ok(out)
}

pub(super) fn spc(rec: &InstructionRecord, site: &Site) -> Result<Lifted> {
    let b = rec.bytes.as_slice();
    let op = spc::decode(b, rec.address as u16)
        .map_err(|_| anyhow::anyhow!("invalid SPC instruction"))?;
    ensure!(op.len == b.len(), "invalid SPC length");
    let mut out = Lifted::new(rec);
    let c = b[0];
    let d = b.get(1).copied().unwrap_or_default();
    let h = b.get(2).copied().unwrap_or_default();
    let w = u16::from_le_bytes([d, h]);
    let direct = |n| format!("dp(P, 0x{n:02X})");
    let addr = site.register.clone().unwrap_or_else(|| match c & 31 {
        6 => "dp(P, X)".into(),
        7 => format!("dp_pointer16(P, u8(0x{d:02X} + X))"),
        0x14 | 0x1b => format!("dp(P, u8(0x{d:02X} + X))"),
        0x15 => format!("u16(0x{w:04X} + X)"),
        0x16 => format!("u16(0x{w:04X} + Y)"),
        0x17 => format!("u16(dp_pointer16(P, 0x{d:02X}) + Y)"),
        _ if matches!(c, 0xd9 | 0xf9) => format!("dp(P, u8(0x{d:02X} + Y))"),
        _ if op.len == 3 && c != 0x8f && op.target.is_none() => format!("0x{w:04X}"),
        _ => direct(if c == 0x8f { h } else { d }),
    });
    let mut partial = Some("ARAM or SPC700 status effects");
    if op.call || matches!(c, 0x2f | 0x5f | 0x1f) {
        out.transfer(site, op.call, None, 16);
        out.statement.indirect = c == 0x1f || c & 15 == 1;
        return Ok(out);
    }
    // The upper sixteen bytes of page zero can be device registers. Avoid
    // duplicating those reads when expanding a value into flag expressions.
    let page = site.input.dp;
    let mem = |address: u16, dp: bool, index: Option<&str>| -> Option<Location> {
        let abs = if dp {
            page.map(|p| p | address)
        } else {
            Some(address)
        };
        if index.is_some() && (!dp || page != Some(256))
            || (0xf0..=0xff).contains(&abs.unwrap_or(address))
        {
            return None;
        }
        Some(Location::Memory {
            bits: 8,
            address: EffectiveAddressParts {
                segment: None,
                linear_bits: None,
                base: abs.is_none().then(|| reg("DP", 16)),
                index: index.map(|name| reg(name, 8)),
                index_signed: false,
                scale: 1,
                displacement: if index.is_none() && abs.is_some() {
                    0
                } else {
                    abs.unwrap_or(address).into()
                },
                address_bits: 16,
                absolute: abs.filter(|_| index.is_none()).map(Into::into),
            }
            .into(),
        })
    };
    let direct_mem = |x: u8| mem(x.into(), true, None);
    if op.target.is_some() {
        let cond = match c {
            _ if c & 31 == 16 => condition(c).to_owned(),
            _ if c & 15 == 3 => format!(
                "{}bit(aram8({addr}), {})",
                if c & 16 == 0 { "" } else { "!" },
                c >> 5
            ),
            0x2e => format!("A != aram8({addr})"),
            0xde => format!("A != aram8(dp(P, u8(0x{d:02X} + X)))"),
            0x6e => format!("decrement8({addr}) != 0"),
            0xfe => "--Y != 0".into(),
            _ => return Ok(Lifted::opaque(rec, "SPC700 branch")),
        };
        if c & 31 == 16 {
            out.transfer(site, false, Some(&cond), 16);
        } else if let (Some((target, name)), Some(next)) = (site.single(), site.next) {
            out.statement.condition = Some(cond.clone());
            out.statement.code = format!("if ({cond}) goto {name};");
            let input = match c {
                0xfe => Some(loc("Y", 8)),
                0xde => None,
                _ => direct_mem(d),
            };
            if let Some(src) = input {
                let x = read(src.clone());
                let taken = match c {
                    0xfe | 0x6e => {
                        let v = binary(B::Subtract, x, k(1, 8), 8);
                        out.write(src, v.clone());
                        flag(Pred::Ne, v, k(0, 8))
                    }
                    0x2e => flag(Pred::Ne, r("A", 8), x),
                    _ => binary(B::Xor, bit(x, c >> 5, 8), k(u64::from(c & 16 != 0), 1), 1),
                };
                let value = test(Pred::Ne, taken, k(0, 1), k(target, 16), k(next, 16), 16);
                out.ir.effects.push(Effect::Branch {
                    target: crate::ir::ControlTarget::Indirect { value },
                    condition: None,
                });
            } else {
                out.bounded("indexed or device branch operand", &[], true);
            }
        } else {
            out.transfer(site, false, Some(&cond), 16);
        }
        return Ok(out);
    }
    let arg = match c {
        0x8f => direct_mem(h),
        0x1e | 0x5e | 0x0e | 0x4e | 0xc9 | 0xe9 | 0xcc | 0xec => mem(w, false, None),
        _ if matches!(c & 31, 5 | 12) => mem(w, false, None),
        _ if c & 31 == 6 => mem(0, true, Some("X")),
        _ if matches!(c & 31, 0x15 | 0x16) && (0x0100..=0xff00).contains(&w) => {
            Some(Location::Memory {
                bits: 8,
                address: EffectiveAddressParts {
                    segment: None,
                    linear_bits: None,
                    base: None,
                    index: Some(reg(if c & 31 == 0x15 { "X" } else { "Y" }, 8)),
                    index_signed: false,
                    scale: 1,
                    displacement: w.into(),
                    address_bits: 16,
                    absolute: None,
                }
                .into(),
            })
        }
        _ if matches!(c & 31, 7 | 0x14..=0x17 | 0x1b) || matches!(c, 0xd9 | 0xf9) => None,
        _ => direct_mem(d),
    };
    let immediate = matches!(c, 0xad | 0xc8) || c & 31 == 8;
    let rhs = if immediate {
        Some(k(d.into(), 8))
    } else {
        arg.clone().map(read)
    };
    let mut exact = true;
    let alu = |out: &mut Lifted, dst: Location, b: Value| {
        let a = read(dst.clone());
        let v = match c >> 5 {
            3 => {
                out.set("C", 1, flag(Pred::Geu, a.clone(), b.clone()));
                binary(B::Subtract, a, b, 8)
            }
            4 | 5 => arithmetic(out, a, b, 8, c >> 5 == 5, true),
            i => binary([B::Or, B::And, B::Xor][i as usize], a, b, 8),
        };
        if c >> 5 != 3 {
            out.write(dst, v.clone());
        }
        out.nz(v, 8);
    };
    match c {
        0xba | 0xda | 0x1a | 0x3a | 0x5a | 0x7a | 0x9a => {
            if let (Some(lo), Some(hi)) = (direct_mem(d), direct_mem(d.wrapping_add(1))) {
                let join = |lo, hi| {
                    binary(
                        B::Or,
                        extend(lo, 16),
                        binary(B::ShiftLeft, extend(hi, 16), k(8, 16), 16),
                        16,
                    )
                };
                let ya = join(r("A", 8), r("Y", 8));
                let word = join(read(lo.clone()), read(hi.clone()));
                let v = match c {
                    0xba => word,
                    0xda => ya,
                    0x1a | 0x3a => binary(
                        if c == 0x1a { B::Subtract } else { B::Add },
                        word,
                        k(1, 16),
                        16,
                    ),
                    0x5a => {
                        out.set("C", 1, flag(Pred::Geu, ya.clone(), word.clone()));
                        binary(B::Subtract, ya, word, 16)
                    }
                    _ => {
                        let low = |x| binary(B::And, x, k(4095, 16), 16);
                        let h = if c == 0x9a {
                            flag(Pred::Geu, low(ya.clone()), low(word.clone()))
                        } else {
                            bit(
                                binary(B::Add, low(ya.clone()), low(word.clone()), 16),
                                12,
                                16,
                            )
                        };
                        out.set("H", 1, h);
                        arithmetic(&mut out, ya, word, 16, c == 0x9a, false)
                    }
                };
                if c != 0xda {
                    out.nz(v.clone(), 16);
                }
                if c != 0x5a {
                    let (lo, hi) = if matches!(c, 0x1a | 0x3a | 0xda) {
                        (lo, hi)
                    } else {
                        (loc("A", 8), loc("Y", 8))
                    };
                    out.write(lo, binary(B::And, v.clone(), k(255, 16), 8));
                    out.write(hi, binary(B::ShiftRight, v, k(8, 16), 8));
                }
            } else {
                out.bounded(
                    "SPC700 device word access",
                    &["A", "Y", "N", "V", "Z", "C", "H"],
                    true,
                );
            }
        }
        0xed => out.set("C", 1, binary(B::Xor, r("C", 1), k(1, 1), 1)),
        0xe0 => {
            out.set("V", 1, k(0, 1));
            out.set("H", 1, k(0, 1));
        }
        0xa0 | 0xc0 => out.set("I", 1, k((c == 0xa0).into(), 1)),
        0x20 | 0x40 => out.set("DP", 16, k(if c == 0x40 { 256 } else { 0 }, 16)),
        0x9e => {
            out.set("V", 1, flag(Pred::Geu, r("Y", 8), r("X", 8)));
            let lo = |name| binary(B::And, r(name, 8), k(15, 8), 8);
            out.set("H", 1, flag(Pred::Geu, lo("Y"), lo("X")));
            out.bounded(
                "SPC700 quotient and overflow remainder",
                &["A", "Y", "N", "Z"],
                false,
            );
        }
        0xbe | 0xdf => out.bounded("decimal adjustment", &["A", "C", "N", "Z"], false),
        0x9f => {
            let x = binary(B::RotateRight, r("A", 8), k(4, 8), 8);
            out.set("A", 8, x.clone());
            out.nz(x, 8);
        }
        0xcf => {
            let v = binary(
                B::Multiply,
                extend(r("Y", 8), 16),
                extend(r("A", 8), 16),
                16,
            );
            let high = binary(B::ShiftRight, v.clone(), k(8, 16), 8);
            out.set("A", 8, binary(B::And, v, k(255, 16), 8));
            out.set("Y", 8, high.clone());
            out.nz(high, 8);
        }
        0xaf | 0xbf => {
            out.write(loc("X", 8), binary(B::Add, r("X", 8), k(1, 8), 8));
            if let Some(m) = mem(0, true, Some("X")) {
                if c == 0xaf {
                    out.write(m, r("A", 8));
                } else {
                    out.set("A", 8, read(m.clone()));
                    out.nz(read(m), 8);
                }
            } else if c == 0xaf {
                out.bounded("indirect device store", &[], true);
            } else {
                out.bounded("indirect device load", &["A", "N", "Z"], true);
            }
        }
        0x8f | 0xfa => {
            if let (Some(dst), Some(src)) = (
                direct_mem(h),
                if c == 0x8f {
                    Some(k(d.into(), 8))
                } else {
                    direct_mem(d).map(read)
                },
            ) {
                out.write(dst, src);
            } else {
                out.bounded("SPC700 device access", &[], true);
            }
        }
        0x0e | 0x4e => {
            if let Some(m) = arg {
                let v = read(m.clone());
                out.nz(binary(B::Subtract, r("A", 8), v.clone(), 8), 8);
                let x = if c == 0x0e {
                    r("A", 8)
                } else {
                    binary(B::Xor, r("A", 8), k(255, 8), 8)
                };
                out.write(m, binary(if c == 0x0e { B::Or } else { B::And }, v, x, 8));
            } else {
                out.bounded("SPC700 device test", &["N", "Z"], true);
            }
        }
        _ if c & 15 == 2 => {
            if let Some(m) = arg {
                let mask = 1u64 << (c >> 5);
                out.write(
                    m.clone(),
                    if c & 16 == 0 {
                        binary(B::Or, read(m), k(mask, 8), 8)
                    } else {
                        binary(B::And, read(m), k(255 ^ mask, 8), 8)
                    },
                );
            } else {
                out.bounded("SPC700 device bit", &[], true);
            }
        }
        0xc4..=0xc7
        | 0xd4..=0xd9
        | 0xc9
        | 0xcb
        | 0xcc
        | 0xdb
        | 0xe4..=0xe7
        | 0xf4..=0xf9
        | 0xe9
        | 0xeb
        | 0xec
        | 0xfb => {
            let name = match c {
                0xd8 | 0xd9 | 0xc9 | 0xf8 | 0xf9 | 0xe9 => "X",
                0xcb | 0xcc | 0xdb | 0xeb | 0xec | 0xfb => "Y",
                _ => "A",
            };
            if c >= 0xe0 {
                if let Some(v) = arg.map(read) {
                    out.write(loc(name, 8), v.clone());
                    out.nz(v, 8);
                } else {
                    out.bounded("indexed or device ARAM read", &[name, "N", "Z"], true);
                }
                out.statement.nz = Some(name.into());
            } else if let Some(dst) = arg {
                out.write(dst, r(name, 8));
            } else {
                out.bounded("indexed or device ARAM write", &[], true);
            }
        }
        0x1e | 0x3e | 0x5e | 0x7e | 0xad | 0xc8 => {
            let name = if matches!(c, 0x1e | 0x3e | 0xc8) {
                "X"
            } else {
                "Y"
            };
            if let Some(b) = rhs {
                let a = r(name, 8);
                out.set("C", 1, flag(Pred::Geu, a.clone(), b.clone()));
                out.nz(binary(B::Subtract, a, b, 8), 8);
            } else {
                out.bounded("device compare", &["C", "N", "Z"], true);
            }
        }
        _ if c < 0xc0 && matches!(c&31,4..=8|0x14..=0x17) => {
            if let Some(b) = rhs {
                alu(&mut out, loc("A", 8), b);
            } else {
                out.bounded(
                    "indexed or device ARAM operand",
                    &["A", "C", "N", "Z", "V", "H"],
                    true,
                );
            }
        }
        _ if c < 0xc0 && matches!(c & 31, 9 | 0x18 | 0x19) => {
            let (a, b) = match c & 31 {
                9 => (direct_mem(h), direct_mem(d).map(read)),
                0x18 => (direct_mem(h), Some(k(d.into(), 8))),
                _ => (mem(0, true, Some("X")), mem(0, true, Some("Y")).map(read)),
            };
            if let (Some(dst), Some(src)) = (a, b) {
                alu(&mut out, dst, src);
            } else {
                out.bounded(
                    "indexed or device ARAM operation",
                    &["C", "N", "Z", "V", "H"],
                    true,
                );
            }
        }
        _ if (c < 0x80 && c & 31 == 28 || c < 0xc0 && matches!(c & 31, 11 | 12 | 27)) => {
            let dst = if c & 31 == 28 { Some(loc("A", 8)) } else { arg };
            if let Some(m) = dst {
                let a = read(m.clone());
                let v = if c < 0x80 {
                    shift(&mut out, a, 8, c & 64 != 0, c & 32 != 0)
                } else {
                    binary(
                        if c & 32 == 0 { B::Subtract } else { B::Add },
                        a,
                        k(1, 8),
                        8,
                    )
                };
                out.write(m, v.clone());
                out.nz(v, 8);
            } else {
                out.bounded("indexed or device ARAM update", &["C", "N", "Z"], true);
            }
        }
        _ => exact = false,
    }
    if exact {
        partial = None;
    }

    out.statement.code = match c {
        0xed => "C = !C;".into(),
        0xe0 => "V = H = 0;".into(),
        0xa0 | 0xc0 => format!("I = {};", u8::from(c == 0xa0)),
        0xbe | 0xdf => format!("A = {}(A, H, C);", if c == 0xbe { "das" } else { "daa" }),
        0x9e => "(A, Y) = spc_divide(YA, X);".into(),
        0x0e | 0x4e => format!(
            "{}(0x{w:04X}, A);",
            if c == 0x0e { "test_set" } else { "test_clear" }
        ),
        _ if c & 31 == 10 => {
            let name = [
                "or_bit",
                "or_not_bit",
                "and_bit",
                "and_not_bit",
                "xor_bit",
                "load_bit",
                "store_bit",
                "invert_bit",
            ][(c >> 5) as usize];
            out.bounded(
                "SPC700 memory bit access",
                if c >= 0xc0 { &[] } else { &["C"] },
                true,
            );
            partial = None;
            format!("{name}(0x{:04X}, {}, C);", w & 8191, w >> 13)
        }
        _ if c < 0xc0 && matches!(c & 31, 9 | 0x18 | 0x19) => {
            let (dst, src) = match c & 31 {
                9 => (direct(h), format!("aram8({})", direct(d))),
                0x18 => (direct(h), format!("0x{d:02X}")),
                _ => ("dp(P, X)".into(), "aram8(dp(P, Y))".into()),
            };
            let op = ["or", "and", "xor", "compare", "adc", "sbc"][(c >> 5) as usize];
            if c >> 5 == 3 {
                format!("compare8(aram8({dst}), {src});")
            } else {
                format!(
                    "{op}_into8({dst}, {src}{});",
                    if c >= 0x80 { ", C" } else { "" }
                )
            }
        }
        0 => {
            partial = None;
            "/* nop */".into()
        }
        0x6f => {
            partial = None;
            out.ir.effects.push(Effect::Return { stack_pop_bytes: 2 });
            "return;".into()
        }
        0x7f => "return_from_interrupt();".into(),
        0xff => "stop();".into(),
        0xef => "sleep();".into(),
        0x0f => "brk();".into(),
        0x20 | 0x40 | 0x60 | 0x80 => {
            let name = if c < 0x60 { "P" } else { "C" };
            let value = u64::from(c == 0x40 || c == 0x80);
            out.set(name, 1, k(value, 1));
            partial = None;
            format!("{name} = {value};")
        }
        0xe8 | 0xcd | 0x8d => {
            let name = match c {
                0xe8 => "A",
                0xcd => "X",
                _ => "Y",
            };
            out.write(loc(name, 8), k(d.into(), 8));
            out.nz(k(d.into(), 8), 8);
            out.statement.nz = Some(name.into());
            partial = None;
            format!("{name} = 0x{d:02X};")
        }
        0x5d | 0x7d | 0x9d | 0xbd | 0xdd | 0xfd => {
            let (dest, src) = match c {
                0x5d => ("X", "A"),
                0x7d => ("A", "X"),
                0x9d => ("X", "SP"),
                0xbd => ("SP", "X"),
                0xdd => ("A", "Y"),
                _ => ("Y", "A"),
            };
            out.write(loc(dest, 8), r(src, 8));
            if dest != "SP" {
                out.nz(r(src, 8), 8);
                out.statement.nz = Some(dest.into());
            }
            partial = None;
            format!("{dest} = {src};")
        }
        0xaf => "write8(dp(P, X++), A);".into(),
        0xbf => "A = aram8(dp(P, X++));".into(),
        0xfa => format!("write8({}, aram8({}));", direct(h), direct(d)),
        0xc4..=0xc7
        | 0xd4..=0xd9
        | 0xc9
        | 0xcb
        | 0xcc
        | 0xdb
        | 0xe4..=0xe7
        | 0xf4..=0xf9
        | 0xe9
        | 0xeb
        | 0xec
        | 0xfb
        | 0xda
        | 0xba => {
            let name = match c {
                0xd8 | 0xd9 | 0xc9 | 0xf8 | 0xf9 | 0xe9 => "X",
                0xcb | 0xcc | 0xdb | 0xeb | 0xec | 0xfb => "Y",
                0xda | 0xba => "YA",
                _ => "A",
            };
            let bits = if name == "YA" { 16 } else { 8 };
            if matches!(c, 0xba | 0xe0..=0xff) {
                format!("{name} = aram{bits}({addr});")
            } else {
                format!("write{bits}({addr}, {name});")
            }
        }
        0x8f => format!("write8({addr}, 0x{d:02X});"),
        0x1a | 0x3a | 0x8b | 0x8c | 0x9b | 0xab | 0xac | 0xbb => {
            let f = if c & 32 == 0 {
                "decrement"
            } else {
                "increment"
            };
            let bits = if c < 64 { 16 } else { 8 };
            format!("{f}{bits}({addr});")
        }
        0x1d | 0x3d | 0x9c | 0xbc | 0xdc | 0xfc => {
            let name = match c {
                0x1d | 0x3d => "X",
                0xdc | 0xfc => "Y",
                _ => "A",
            };
            let (operator, symbol) = if c & 32 == 0 {
                (B::Subtract, "-")
            } else {
                (B::Add, "+")
            };
            let result = binary(operator, r(name, 8), k(1, 8), 8);
            out.write(loc(name, 8), result.clone());
            out.nz(result, 8);
            out.statement.nz = Some(name.to_owned());
            partial = None;
            format!("{name} = u8({name} {symbol} 1);")
        }
        _ if c & 15 == 2 => format!("write_bit({addr}, {}, {});", c >> 5, u8::from(c & 16 == 0)),
        0x1e | 0x3e | 0x5e | 0x7e | 0xad | 0xc8 => {
            let name = if matches!(c, 0x1e | 0x3e | 0xc8) {
                "X"
            } else {
                "Y"
            };
            let rhs = if matches!(c, 0xad | 0xc8) {
                format!("0x{d:02X}")
            } else {
                format!("aram8({addr})")
            };
            format!("compare8({name}, {rhs});")
        }
        0x5a => format!("compare16(YA, aram16({addr}));"),
        0x7a | 0x9a => format!(
            "YA = u16(YA {} aram16({addr}));",
            if c == 0x7a { "+" } else { "-" }
        ),
        0xcf => "YA = Y * A;".into(),
        0x9f => "A = swap_nibbles(A);".into(),
        _ if c < 0x80 && matches!(c & 31, 0xb | 0xc | 0x1b | 0x1c) => {
            let op = ["asl", "rol", "lsr", "ror"][(c >> 5) as usize];
            let arg = if c & 31 == 0x1c {
                "A".into()
            } else {
                format!("aram8({addr})")
            };
            let carry = if c & 32 == 0 { "" } else { ", C" };
            format!("{arg} = {op}8({arg}{carry});")
        }
        _ if c < 0xc0 && matches!(c & 31, 4..=8|0x14..=0x17) => {
            let rhs = if c & 31 == 8 {
                format!("0x{d:02X}")
            } else {
                format!("aram8({addr})")
            };
            match c >> 5 {
                3 => format!("compare8(A, {rhs});"),
                4 => format!("A = adc8(A, {rhs}, C);"),
                5 => format!("A = sbc8(A, {rhs}, C);"),
                i => format!("A = A {} {rhs};", ["|", "&", "^"][i as usize]),
            }
        }
        0x0d | 0x2d | 0x4d | 0x6d | 0x8e | 0xae | 0xce | 0xee => {
            let name = ["PSW", "A", "X", "Y"][(c >> 5 & 3) as usize];
            out.statement.stack = true;
            if c < 0x80 {
                format!("push8({name});")
            } else {
                format!("{name} = pop8();")
            }
        }
        _ => return Ok(Lifted::opaque(rec, "SPC700 processor effect")),
    };
    if let Some(why) = partial {
        out.partial(why);
    }
    Ok(out)
}
