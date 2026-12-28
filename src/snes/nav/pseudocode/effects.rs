//! Typed machine effects and their SNES spelling. Runtime pointer fetches,
//! decimal arithmetic and volatile reads are never folded into constants.
use super::{InstructionRecord, Site};
use crate::{
    ir::{
        self, BinaryOp as B, ControlTarget, Effect, EffectiveAddressParts, LiftStatus, Location,
        MipsPredicate as Pred, RegisterSlice, SelectCondition, Value,
    },
    snes::cpu::{self, Addr, Op},
};
use anyhow::{Result, ensure};

#[derive(Default)]
pub(super) struct Statement {
    pub code: String,
    pub condition: Option<String>,
    pub comparison: Option<(String, String)>,
    pub nz: Option<String>,
    pub symbol: Option<(u64, String)>,
    pub call: bool,
    pub indirect: bool,
    pub stack: bool,
    pub opaque: bool,
    pub partial: Option<String>,
    pub dec_memory: Option<String>,
}

pub(super) struct Lifted {
    pub ir: ir::InstructionIr,
    pub statement: Statement,
}
pub(super) fn reg(name: &str, bits: u8) -> RegisterSlice {
    RegisterSlice {
        root: name.into(),
        low_bit: 0,
        bits,
    }
}
pub(super) fn loc(name: &str, bits: u8) -> Location {
    Location::Register {
        slice: reg(name, bits),
    }
}
pub(super) fn read(l: Location) -> Value {
    Value::Read {
        location: Box::new(l),
    }
}
pub(super) fn r(name: &str, bits: u8) -> Value {
    read(loc(name, bits))
}
pub(super) fn k(n: u64, bits: u8) -> Value {
    Value::Constant {
        value: n,
        bits: bits.into(),
    }
}
pub(super) fn binary(op: B, left: Value, right: Value, bits: u8) -> Value {
    Value::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
        bits: bits.into(),
    }
}
pub(super) fn extend(value: Value, bits: u8) -> Value {
    Value::Extend {
        value: Box::new(value),
        bits: bits.into(),
        signed: false,
    }
}
pub(super) fn test(predicate: Pred, a: Value, b: Value, yes: Value, no: Value, bits: u8) -> Value {
    Value::Select {
        condition: SelectCondition::Compare {
            predicate,
            operands: Box::new([a, b]),
        },
        when_true: Box::new(yes),
        when_false: Box::new(no),
        bits: bits.into(),
    }
}
pub(super) fn flag(pred: Pred, a: Value, b: Value) -> Value {
    test(pred, a, b, k(1, 1), k(0, 1), 1)
}
pub(super) fn bit(value: Value, at: u8, bits: u8) -> Value {
    flag(
        Pred::Ne,
        binary(B::And, value, k(1 << at, bits), bits),
        k(0, bits),
    )
}

impl Lifted {
    pub fn new(rec: &InstructionRecord) -> Self {
        Self {
            ir: ir::InstructionIr {
                address: rec.address,
                size: rec.size,
                bytes: rec.bytes.as_str().into(),
                status: LiftStatus::Exact,
                effects: vec![],
                pe_import: None,
            },
            statement: Statement::default(),
        }
    }
    pub fn opaque(rec: &InstructionRecord, reason: &str) -> Self {
        let mut out = Self::new(rec);
        out.ir = ir::opaque(rec, reason);
        out.statement.opaque = true;
        out.statement.code = format!("/* unmodeled: {} ({reason}) */", rec.text);
        out
    }
    pub fn partial(&mut self, why: &str) {
        if self.statement.partial.is_some() {
            return;
        }
        self.ir.status = LiftStatus::Partial;
        self.ir.effects.push(Effect::Opaque { reason: why.into() });
        self.statement.partial = Some(why.into());
    }
    pub fn bounded(&mut self, why: &str, roots: &[&str], memory: bool) {
        self.ir.status = LiftStatus::Partial;
        self.ir.effects.push(Effect::BoundedOpaque {
            reason: why.into(),
            registers: roots.iter().map(|s| s.to_string()).collect(),
            memory,
            flags: false,
            direction_flag: false,
            segment_bases: vec![],
        });
        self.statement.partial = Some(why.into());
    }
    pub fn write(&mut self, destination: Location, value: Value) {
        self.ir.effects.push(Effect::Write {
            destination,
            value,
            zero_extend_upper: false,
        });
    }
    pub fn set(&mut self, name: &str, bits: u8, value: Value) {
        // A narrow write preserves the hidden high byte of A. Narrow X/Y
        // have a zero high byte, including after a status change.
        if matches!(name, "X" | "Y") && bits == 8 {
            self.write(loc(name, 16), extend(value, 16));
        } else {
            self.write(loc(name, bits), value);
        }
    }
    pub(super) fn nz(&mut self, value: Value, bits: u8) {
        self.set("N", 1, bit(value.clone(), bits - 1, bits));
        self.set("Z", 1, flag(Pred::Eq, value, k(0, bits)));
    }
    pub fn transfer(&mut self, site: &Site, call: bool, condition: Option<&str>, width: u8) {
        self.statement.call = call;
        self.statement.condition = condition.map(str::to_string);
        let Some((target, name)) = site.single() else {
            self.statement.code = if site.targets.len() <= 1 {
                "/* unresolved indirect transfer */".into()
            } else {
                "/* multiple transfer targets */".into()
            };
            self.partial("indirect destination");
            return;
        };
        let target = ControlTarget::Direct { address: target };
        if call {
            self.ir.effects.push(Effect::Call { target });
            if let Some(s) = &site.summary {
                let args = s
                    .inputs
                    .iter()
                    .filter(|n| n.as_str() != "memory")
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                self.statement.code = format!("{name}({args});");
                if !s.writes.is_empty() {
                    self.statement
                        .code
                        .push_str(&format!(" /* writes {} */", s.writes.join(", ")));
                }
            } else {
                self.statement.code = format!("{name}();");
                self.partial("unknown call clobbers");
            }
        } else if let Some(cond) = condition {
            self.statement.code = format!("if ({cond}) goto {name};");
            if let Some(next) = site.next
                && matches!(cond.trim_start_matches('!'), "C" | "Z" | "V" | "N")
            {
                let value = test(
                    Pred::Eq,
                    r(cond.trim_start_matches('!'), 1),
                    k(u64::from(!cond.starts_with('!')), 1),
                    k(site.single().unwrap().0, width),
                    k(next, width),
                    width,
                );
                self.ir.effects.push(Effect::Branch {
                    target: ControlTarget::Indirect { value },
                    condition: None,
                });
            } else {
                self.partial("conditional transfer");
            }
        } else {
            self.ir.effects.push(Effect::Branch {
                target,
                condition: None,
            });
            self.statement.code = format!("goto {name};");
        }
    }
}

pub(super) fn condition(code: u8) -> &'static str {
    ["!N", "N", "!V", "V", "!C", "C", "!Z", "Z"][(code >> 5) as usize]
}

fn display(reg: &str, bits: u8) -> String {
    if matches!(reg, "A" | "X" | "Y") {
        format!("{reg}{bits}")
    } else {
        reg.to_owned()
    }
}

struct Operand {
    text: String,
    location: Option<Location>,
    immediate: Option<Value>,
    volatile: bool,
    symbol: Option<(u64, String)>,
}

impl Operand {
    fn value(&self) -> Option<Value> {
        self.immediate
            .clone()
            .or_else(|| self.location.clone().map(read))
    }
}

fn operand(op: Op, s: &Site, bits: u8) -> Operand {
    use Addr::*;
    let n = op.value;
    let f = s.input;
    let mut arg = Operand {
        text: String::new(),
        location: None,
        immediate: None,
        volatile: false,
        symbol: None,
    };
    match op.addr {
        ImmM | ImmX | Imm8 => {
            arg.text = format!("0x{n:X}");
            arg.immediate = Some(k(n.into(), bits));
            return arg;
        }
        Acc => {
            arg.text = display("A", bits);
            arg.location = Some(loc("A", bits));
            return arg;
        }
        _ => {}
    }
    let mut a = EffectiveAddressParts {
        segment: None,
        linear_bits: None,
        base: None,
        index: None,
        index_signed: false,
        scale: 1,
        displacement: n.into(),
        address_bits: 24,
        absolute: None,
    };
    let direct = if let Some(d) = f.dp {
        format!("0x{:04X}", d.wrapping_add(n as u16))
    } else {
        format!("D + 0x{n:02X}")
    };
    let index = match op.addr {
        Dx | Ax | FarX => "X",
        Dy | Ay => "Y",
        _ => "",
    };
    if !index.is_empty() {
        a.index = Some(reg(index, 16));
    }
    let indexed = if index.is_empty() {
        String::new()
    } else {
        format!(" + {index}")
    };
    let mut representable = true;
    let mut address = match op.addr {
        Direct | Dx | Dy => {
            a.address_bits = 16;
            if let Some(d) = f.dp {
                a.displacement = d.wrapping_add(n as u16).into();
            } else {
                a.base = Some(reg("D", 16));
            }
            if !index.is_empty() && f.state.e != Some(false) && f.dp.is_none_or(|d| d & 255 == 0) {
                representable = false;
                format!("dp_index(E, D, 0x{n:02X}, {index})")
            } else {
                format!("u16({direct}{indexed})")
            }
        }
        Abs | Ax | Ay => {
            if let Some(bank) = f.db {
                a.displacement |= i64::from(bank) << 16;
                format!("u24(0x{:06X}{indexed})", a.displacement)
            } else {
                representable = false;
                format!("u24(bank(DBR, 0x{n:04X}){indexed})")
            }
        }
        Far | FarX => format!("u24(0x{n:06X}{indexed})"),
        Stack => {
            a.address_bits = 16;
            a.base = Some(reg("S", 16));
            if f.state.e == Some(false)
                && n > 0
                && let Some(depth) = f.stack_bytes
                && n + u32::from(bits / 8) <= u32::from(depth) + 1
            {
                format!("local_{} /* S + {n} */", u32::from(depth) + 1 - n)
            } else {
                format!("u16(S + 0x{n:02X})")
            }
        }
        Ind | IndX | IndY | LongInd | LongY | StackY => {
            representable = false;
            let ptr = match op.addr {
                IndX => format!("dp_index(E, D, 0x{n:02X}, X)"),
                StackY => format!("u16(S + 0x{n:02X})"),
                _ => direct,
            };
            let extra = if matches!(op.addr, IndY | LongY | StackY) {
                " + Y"
            } else {
                ""
            };
            if matches!(op.addr, LongInd | LongY) {
                format!("u24(read24({ptr}){extra})")
            } else if op.addr == StackY {
                format!("u24(bank(DBR, read16({ptr})){extra})")
            } else {
                format!("u24(bank(DBR, dp_pointer16(E, D, {ptr})){extra})")
            }
        }
        _ => return arg,
    };
    if let Some(pc) = f.effective {
        a.base = None;
        a.index = None;
        a.displacement = 0;
        a.absolute = Some(pc.into());
        representable = true;
        let ram = if pc & 0x400000 == 0 && pc & 0xffff < 0x2000 {
            0x7e0000 | (pc & 0xffff)
        } else {
            pc
        };
        if op.addr != Stack || !address.starts_with("local_") {
            address = format!("0x{ram:06X}");
        }
        if let Some(name) = &s.data_label {
            address = name.clone();
        }
        arg.symbol = Some((ram.into(), address.clone()));
        arg.volatile = pc & 0x400000 == 0 && (0x2000..0x6000).contains(&(pc & 0xffff));
    }
    if let Some((base, name)) = &s.indexed
        && !index.is_empty()
        && s.register.is_none()
        && !arg.volatile
    {
        arg.symbol = Some((u64::from(*base), name.clone()));
        address = format!("{name}[{index}]");
    }
    if let Some(name) = &s.register {
        arg.volatile = true;
        arg.symbol = None;
        address = name.clone();
    }
    if representable {
        arg.location = Some(Location::Memory {
            address: a.into(),
            bits: bits.into(),
        });
    }
    arg.text = if arg.volatile && bits == 8 {
        format!("read({address})")
    } else {
        format!("read{bits}({address})")
    };
    arg
}

fn store_text(arg: &Operand, bits: u8, value: &str) -> String {
    let address = arg
        .text
        .split_once('(')
        .and_then(|(_, s)| s.strip_suffix(')'))
        .unwrap_or(&arg.text);
    if arg.volatile && bits == 8 {
        format!("write({address}, {value});")
    } else {
        format!("write{bits}({address}, {value});")
    }
}

pub(super) fn cpu(rec: &InstructionRecord, site: &Site) -> Result<Lifted> {
    use Addr::*;
    let bytes = rec.bytes.as_slice();
    let f = site.input;
    let op =
        cpu::decode(bytes, f.state).map_err(|_| anyhow::anyhow!("invalid saved 65C816 state"))?;
    ensure!(
        op.len == bytes.len(),
        "65C816 instruction width differs from pin"
    );
    let mut out = Lifted::new(rec);
    let n = op.name;
    let v = op.value;
    let width = |b: Option<bool>| b.map(|n| if n { 8u8 } else { 16u8 });
    let m = width(f.state.m);
    let x = width(f.state.x);
    let unknown = || {
        Lifted::opaque(
            rec,
            match f.state.e {
                _ if f.status_lost => "ambiguous register width (unknown status byte after PLP)",
                _ if f.stack_bytes.is_none() => "ambiguous register width (unverified stack frame)",
                None => {
                    "ambiguous register width (native/emulation paths disagree, select an entry mode)"
                }
                _ => "ambiguous register width (status or entry width unknown)",
            },
        )
    };
    let (dst, w) = match n {
        "ldx" | "stx" | "cpx" | "inx" | "dex" | "tax" | "tyx" | "tsx" => ("X", x),
        "ldy" | "sty" | "cpy" | "iny" | "dey" | "tay" | "txy" => ("Y", x),
        _ => ("A", m),
    };
    match n {
        "jsr" | "jsl" | "jmp" | "jml" | "bra" | "brl" => {
            out.transfer(site, rec.flow == "call", None, 24);
            out.statement.indirect = matches!(op.addr, Pointer | PointerLong | PointerX);
        }
        _ if op.addr == Rel
            && site.problem.is_none()
            && site.next.is_some()
            && site.targets.is_empty() =>
        {
            out.statement.code = "/* branch not taken */".into();
        }
        _ if op.addr == Rel => {
            out.transfer(site, false, site.next.map(|_| condition(bytes[0])), 24)
        }
        "rts" | "rtl" if rec.flow == "branch" => {
            out.transfer(site, false, None, 24);
            out.bounded("stack dispatch", &["S"], false);
        }
        "rts" | "rtl" | "rti" => {
            out.ir.effects.push(Effect::Return {
                stack_pop_bytes: if n == "rts" {
                    2
                } else if n == "rtl" {
                    3
                } else {
                    if f.state.e == Some(true) { 3 } else { 4 }
                },
            });
            out.statement.code = if n == "rti" {
                "return_from_interrupt();".into()
            } else {
                "return;".into()
            };
            if n == "rti" {
                out.bounded(
                    "interrupt frame",
                    &[
                        "S", "N", "V", "P.M", "X", "Y", "P.X", "decimal", "I", "Z", "C", "PBR",
                    ],
                    false,
                );
            }
        }
        "nop" => out.statement.code = "/* nop */".into(),
        "brk" | "cop" | "stp" | "wai" | "wdm" => {
            out.statement.code = format!("{n}();");
            out.partial("processor or interrupt state");
        }
        "clc" | "sec" | "cli" | "sei" | "cld" | "sed" | "clv" => {
            let name = match n {
                "clc" | "sec" => "C",
                "cli" | "sei" => "I",
                "cld" | "sed" => "decimal",
                _ => "V",
            };
            let value = u64::from(n.starts_with('s'));
            out.set(name, 1, k(value, 1));
            out.statement.code = format!("{name} = {value};");
        }
        "sep" | "rep" => {
            let set = n == "sep";
            let mut changes = Vec::new();
            for (i, flag) in ["C", "Z", "I", "decimal", "P.X", "P.M", "V", "N"]
                .iter()
                .enumerate()
            {
                if v & (1 << i) == 0 {
                    continue;
                }
                let val = if !set && matches!(i, 4 | 5) {
                    f.state.e
                } else {
                    Some(set)
                };
                if let Some(val) = val {
                    out.set(flag, 1, k(val.into(), 1));
                    changes.push(format!("{flag} = {}", u8::from(val)));
                    if i == 4 && val {
                        for name in ["X", "Y"] {
                            out.set(name, 8, r(name, 8));
                        }
                        changes.push("zero_high(X, Y)".to_string());
                    }
                } else {
                    out.partial("unknown emulation state");
                    changes.push(format!("{flag} = E"));
                }
            }
            out.statement.code = if changes.is_empty() {
                "/* status unchanged */".into()
            } else {
                format!("{};", changes.join("; "))
            };
        }
        "xce" => {
            out.set("C", 1, r("E", 1));
            out.set("E", 1, r("C", 1));
            out.statement.code = "swap(C, E); if (E) enter_emulation();".into();
            if f.state.c != Some(false) {
                out.partial("emulation changes widths and stack page");
            }
        }
        "xba" => {
            let value = binary(B::RotateRight, r("A", 16), k(8, 16), 16);
            out.set("A", 16, value);
            out.nz(
                read(Location::Register {
                    slice: RegisterSlice {
                        root: "A".into(),
                        low_bit: 8,
                        bits: 8,
                    },
                }),
                8,
            );
            out.statement.code = "A16 = swap_bytes(A16);".into();
            out.statement.nz = Some("A8".into());
        }
        "tax" | "tay" | "txa" | "tya" | "tyx" | "txy" | "tsx" | "txs" | "tcd" | "tdc" | "tcs"
        | "tsc" => {
            let src = match n {
                "tax" | "tay" | "tcd" | "tcs" => "A",
                "txa" | "txy" | "txs" => "X",
                "tya" | "tyx" => "Y",
                "tdc" => "D",
                _ => "S",
            };
            let (dest, bits) = match n {
                "txs" | "tcs" => ("S", Some(16)),
                "tcd" => ("D", Some(16)),
                "tdc" | "tsc" => ("A", Some(16)),
                _ => (dst, w),
            };
            let Some(bits) = bits else {
                return Ok(unknown());
            };
            let mut value = r(src, bits);
            if dest == "S" && f.state.e == Some(true) {
                value = binary(B::Or, extend(r(src, 8), 16), k(256, 16), 16);
            }
            if dest == "S" && f.state.e.is_none() {
                return Ok(Lifted::opaque(rec, "unknown stack page"));
            }
            out.set(dest, bits, value.clone());
            if dest != "S" {
                out.nz(value, bits);
                out.statement.nz = Some(display(dest, bits));
            }
            let rhs = if dest == "S" && f.state.e == Some(true) {
                format!("0x100 | low8({src})")
            } else {
                display(src, bits)
            };
            out.statement.code = format!("{} = {rhs};", display(dest, bits));
        }
        "pha" | "pla" | "phx" | "plx" | "phy" | "ply" | "phb" | "plb" | "phd" | "pld" | "phk"
        | "php" | "plp" | "pea" | "pei" | "per" => {
            let (reg, width) = match n {
                "pha" | "pla" => ("A", m),
                "phx" | "plx" => ("X", x),
                "phy" | "ply" => ("Y", x),
                "phb" | "plb" => ("DBR", Some(8)),
                "phd" | "pld" => ("D", Some(16)),
                "phk" => ("PBR", Some(8)),
                "php" | "plp" => ("P", Some(8)),
                _ => ("word", Some(16)),
            };
            let Some(bits) = width else {
                return Ok(unknown());
            };
            let name = match n {
                "pea" => format!("0x{v:04X}"),
                "per" => format!("u16(PC + 3 + {})", v as i16),
                "pei" => format!("dp_pointer16(E, D, D + 0x{v:02X})"),
                _ => display(reg, bits),
            };
            let pop = n.starts_with("pl");
            out.statement.stack = true;
            out.statement.code = if pop {
                format!("{name} = pop{bits}();")
            } else {
                format!("push{bits}({name});")
            };
            let emulated = f.state.e == Some(true);
            if f.state.e.is_some() && (!emulated || bits == 8) && n != "pei" {
                let delta = u64::from(bits / 8);
                let a = EffectiveAddressParts {
                    segment: None,
                    linear_bits: None,
                    base: Some(super::effects::reg("S", 16)),
                    index: None,
                    index_signed: false,
                    scale: 1,
                    displacement: if pop { 1 } else { 1 - delta as i64 },
                    address_bits: 16,
                    absolute: None,
                };
                let mem = Location::Memory {
                    address: a.into(),
                    bits: bits.into(),
                };
                let flags = ["C", "Z", "I", "decimal", "P.X", "P.M", "V", "N"];
                if pop {
                    let mut value = read(mem);
                    if emulated {
                        let wrapped = Location::Memory {
                            address: EffectiveAddressParts {
                                segment: None,
                                linear_bits: None,
                                base: None,
                                index: None,
                                index_signed: false,
                                scale: 1,
                                displacement: 0,
                                address_bits: 16,
                                absolute: Some(0x100),
                            }
                            .into(),
                            bits: 8,
                        };
                        value = test(Pred::Eq, r("S", 8), k(255, 8), read(wrapped), value, 8);
                    }
                    if n == "plp" {
                        for (i, flag) in flags.iter().enumerate() {
                            if !emulated || !matches!(i, 4 | 5) {
                                out.set(flag, 1, bit(value.clone(), i as u8, 8));
                            }
                        }
                        if !emulated {
                            for root in ["X", "Y"] {
                                out.set(
                                    root,
                                    16,
                                    test(
                                        Pred::Ne,
                                        bit(value.clone(), 4, 8),
                                        k(0, 1),
                                        extend(r(root, 8), 16),
                                        r(root, 16),
                                        16,
                                    ),
                                );
                            }
                        }
                    } else {
                        out.set(reg, bits, value.clone());
                        out.nz(value, bits);
                    }
                } else {
                    let value = match n {
                        "php" => flags.iter().enumerate().fold(k(0, 8), |packed, (i, flag)| {
                            let x = if emulated && matches!(i, 4 | 5) {
                                k(1, 8)
                            } else {
                                extend(r(flag, 1), 8)
                            };
                            binary(B::Or, packed, binary(B::ShiftLeft, x, k(i as u64, 8), 8), 8)
                        }),
                        "pea" => k(v.into(), 16),
                        "per" => k((rec.address + 3 + u64::from(v)) & 65535, 16),
                        _ => r(reg, bits),
                    };
                    out.write(mem, value);
                }
                let sp_bits = if emulated { 8 } else { 16 };
                out.set(
                    "S",
                    sp_bits,
                    binary(
                        if pop { B::Add } else { B::Subtract },
                        r("S", sp_bits),
                        k(delta, sp_bits),
                        sp_bits,
                    ),
                );
            } else {
                if n == "plp" {
                    out.bounded(
                        "status restore",
                        &[
                            "S", "N", "V", "P.M", "X", "Y", "P.X", "decimal", "I", "Z", "C",
                        ],
                        false,
                    );
                } else if pop {
                    out.bounded("stack page wrap", &["S", reg, "N", "Z"], false);
                } else {
                    out.bounded("stack frame or status push", &["S"], true);
                }
            }
        }
        "mvn" | "mvp" => {
            out.statement.code = format!(
                "move_block_{}(0x{:02X}, 0x{:02X}, X, Y, A16 + 1);",
                if n == "mvn" { "forward" } else { "backward" },
                v >> 8,
                v & 255
            );
            out.set("DBR", 8, k(u64::from(v & 255), 8));
            if let Some(narrow) = f.state.x {
                let bits = if narrow { 8 } else { 16 };
                for index in ["X", "Y"] {
                    let count = binary(B::Add, r("A", bits), k(1, bits), bits);
                    out.set(
                        index,
                        bits,
                        binary(
                            if n == "mvn" { B::Add } else { B::Subtract },
                            r(index, bits),
                            count,
                            bits,
                        ),
                    );
                }
                out.bounded("block transfer memory", &[], true);
            } else {
                out.bounded("block transfer index width", &["X", "Y"], true);
            }
            out.set("A", 16, k(65535, 16));
        }
        _ => {
            let Some(bits) = w else {
                return Ok(unknown());
            };
            let arg = operand(op, site, bits);
            out.statement.symbol = arg.symbol.clone();
            out.statement.stack = matches!(op.addr, Stack | StackY);
            let name = display(dst, bits);
            if matches!(n, "sta" | "stx" | "sty" | "stz") {
                let zero = n == "stz";
                out.statement.code = store_text(&arg, bits, if zero { "0" } else { &name });
                if let Some(mem) = arg.location {
                    out.write(mem, if zero { k(0, bits) } else { r(dst, bits) });
                } else {
                    out.bounded("runtime store address", &[], true);
                }
                if arg.volatile {
                    out.bounded("device write effects", &[], true);
                }
                return Ok(out);
            }
            let src = &arg.text;
            let mut result = None;
            let mut update_nz = true;
            let mut write = true;
            let rmw = matches!(n, "asl" | "lsr" | "rol" | "ror" | "inc" | "dec") && op.addr != Acc
                || matches!(n, "tsb" | "trb");
            let a = r(dst, bits);
            // Expanding flag formulas would duplicate a device read in the IR.
            let value = if arg.volatile && !matches!(n, "lda" | "ldx" | "ldy") {
                out.partial("volatile operand and flags");
                None
            } else {
                arg.value()
            };
            let mask = (1u64 << bits) - 1;
            let rhs = match n {
                "lda" | "ldx" | "ldy" => {
                    result = value;
                    src.clone()
                }
                "and" | "ora" | "eor" | "bit" | "tsb" | "trb" => {
                    let (operator, symbol) = match n {
                        "ora" | "tsb" => (B::Or, "|"),
                        "eor" => (B::Xor, "^"),
                        _ => (B::And, "&"),
                    };
                    let complement = n == "trb";
                    if let Some(mut b) = value {
                        if matches!(n, "bit" | "tsb" | "trb") {
                            update_nz = false;
                            out.set(
                                "Z",
                                1,
                                flag(
                                    Pred::Eq,
                                    binary(B::And, a.clone(), b.clone(), bits),
                                    k(0, bits),
                                ),
                            );
                            if n == "bit" && op.addr != ImmM {
                                out.set("N", 1, bit(b.clone(), bits - 1, bits));
                                out.set("V", 1, bit(b.clone(), bits - 2, bits));
                            }
                        }
                        if complement {
                            b = binary(
                                B::And,
                                b,
                                binary(B::Xor, a.clone(), k(mask, bits), bits),
                                bits,
                            );
                            result = Some(b);
                        } else {
                            result = Some(binary(operator, a.clone(), b, bits));
                        }
                    }
                    if n == "bit" {
                        write = false;
                        format!("test_bits({name}, {src});")
                    } else if complement {
                        format!("{src} & ~{name}")
                    } else {
                        format!("{name} {symbol} {src}")
                    }
                }
                "cmp" | "cpx" | "cpy" => {
                    write = false;
                    if let Some(b) = value {
                        out.set("C", 1, flag(Pred::Geu, a.clone(), b.clone()));
                        result = Some(binary(B::Subtract, a, b, bits));
                    }
                    out.statement.comparison = Some((name.clone(), src.clone()));
                    format!("compare{bits}({name}, {src});")
                }
                "adc" | "sbc" => {
                    let sub = n == "sbc";
                    let op = if sub { "sbc" } else { "adc" };
                    if f.decimal == Some(false) {
                        if let Some(b) = value {
                            let b = if sub {
                                binary(B::Xor, b, k(mask, bits), bits)
                            } else {
                                b
                            };
                            let sum = |w| {
                                binary(
                                    B::Add,
                                    binary(B::Add, extend(a.clone(), w), extend(b.clone(), w), w),
                                    extend(r("C", 1), w),
                                    w,
                                )
                            };
                            out.set("C", 1, bit(sum(bits * 2), bits, bits * 2));
                            let low = binary(
                                B::Add,
                                binary(B::Add, a.clone(), b.clone(), bits),
                                extend(r("C", 1), bits),
                                bits,
                            );
                            let overflow = binary(
                                B::And,
                                binary(B::Xor, a, low.clone(), bits),
                                binary(B::Xor, b, low.clone(), bits),
                                bits,
                            );
                            out.set("V", 1, bit(overflow, bits - 1, bits));
                            result = Some(low);
                        }
                    } else {
                        out.bounded("decimal arithmetic", &["A", "N", "Z", "V", "C"], false);
                    }
                    format!(
                        "{op}{bits}({name}, {src}, C, {})",
                        match f.decimal {
                            Some(true) => "true",
                            Some(false) => "false",
                            None => "decimal",
                        }
                    )
                }
                "inx" | "dex" | "iny" | "dey" | "inc" | "dec" => {
                    let inc = n.starts_with('i');
                    let lhs = if rmw { src } else { &name };
                    let b = if rmw { value } else { Some(a) };
                    result = b.map(|b| {
                        binary(if inc { B::Add } else { B::Subtract }, b, k(1, bits), bits)
                    });
                    if !inc
                        && rmw
                        && !arg.volatile
                        && f.effective.is_some_and(|pc| {
                            pc >> 16 == 0x7e
                                || pc >> 16 == 0x7f
                                || pc & 0x400000 == 0 && pc & 0xffff < 0x2000
                        })
                    {
                        out.statement.dec_memory = Some(src.clone());
                    }
                    format!("u{bits}({lhs} {} 1)", if inc { "+" } else { "-" })
                }
                "asl" | "lsr" | "rol" | "ror" => {
                    let left = matches!(n, "asl" | "rol");
                    if let Some(b) = value {
                        out.set(
                            "C",
                            1,
                            bit(b.clone(), if left { bits - 1 } else { 0 }, bits),
                        );
                        let mut shifted = binary(
                            if left { B::ShiftLeft } else { B::ShiftRight },
                            b,
                            k(1, bits),
                            bits,
                        );
                        if n.starts_with('r') {
                            let carry = extend(r("C", 1), bits);
                            shifted = binary(
                                B::Or,
                                shifted,
                                if left {
                                    carry
                                } else {
                                    binary(B::ShiftLeft, carry, k((bits - 1).into(), bits), bits)
                                },
                                bits,
                            );
                        }
                        result = Some(shifted);
                    }
                    format!(
                        "{n}{bits}({src}{})",
                        if n.starts_with('r') { ", C" } else { "" }
                    )
                }
                _ => return Ok(Lifted::opaque(rec, "unsupported CPU effect")),
            };
            if let Some(value) = result {
                if write {
                    if rmw {
                        if let Some(mem) = arg.location.clone() {
                            out.write(mem, value.clone());
                        }
                    } else {
                        out.set(dst, bits, value.clone());
                    }
                }
                if update_nz && !arg.volatile {
                    out.nz(value, bits);
                }
            } else {
                out.partial("runtime operand");
            }
            if arg.volatile {
                if out.statement.partial.is_none() {
                    out.bounded("volatile read and flags", &["N", "Z"], true);
                }
            }
            if write && !rmw && update_nz {
                out.statement.nz = Some(name.clone());
            }
            out.statement.code = if !write {
                rhs
            } else if rmw {
                store_text(&arg, bits, &rhs)
            } else {
                format!("{name} = {rhs};")
            };
        }
    }
    Ok(out)
}
