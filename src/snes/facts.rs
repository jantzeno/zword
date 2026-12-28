//! Facts local to one reachable path. Joins only keep equal facts.
use super::cpu::{Addr, Op, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Value {
    #[default]
    Unknown,
    Constant(u16),
    // A relative native SP, meaningful only within this frame.
    Stack(u8),
    // Consecutive selector values, possibly scaled to a word table.
    Range {
        start: u16,
        count: u8,
        stride: u8,
    },
    Table {
        offset: usize,
        count: u8,
    },
}

impl Value {
    fn adjust(self, delta: i32, mask: u16) -> Self {
        match self {
            Self::Constant(n) => Self::Constant(n.wrapping_add(delta as u16) & mask),
            Self::Range {
                start,
                count,
                stride,
            } => {
                let lo = i32::from(start) + delta;
                let hi = lo + i32::from(count - 1) * i32::from(stride);
                if lo >= 0 && hi <= i32::from(mask) {
                    Self::Range {
                        start: lo as u16,
                        count,
                        stride,
                    }
                } else {
                    Self::Unknown
                }
            }
            _ => Self::Unknown,
        }
    }

    pub fn number(self) -> Option<u16> {
        if let Self::Constant(n) = self {
            Some(n)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Saved {
    Status(State, Option<bool>),
    Data(Value, bool),
    // Keep the original pushed word until a matching RTS/RTL consumes it.
    Dispatch { site: u32, target: u32, resume: u32 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Split {
    pub bases: [u32; 3],
    pub count: u8,
    pub width: u8,
    pub slot: u16,
    y: bool,
    pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RamByte {
    key: u32,
    value: Value,
    // Symbolic words are usable only while both halves still agree.
    part: u8,
    writer: Option<u32>,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Facts {
    pub sa1: bool,
    pub sa1_board: bool,
    pub mmc: Option<[Option<u8>; 4]>,
    pub a: Value,
    b: Option<u8>,
    pub x: Value,
    pub y: Value,
    pub decimal: Option<bool>,
    pub dp: Option<u16>,
    sp: Option<u16>,
    pub db: Option<u8>,
    pub pbr: Option<u8>,
    pub r15_low: Option<u8>,
    pub split: Option<Split>,
    pub io: std::collections::BTreeMap<u16, u8>,
    ram: Vec<RamByte>,
    // Sparse copy provenance. A move need not materialize the destination.
    copies: Vec<(u32, usize, usize)>,
    pub steps: u16,
    pub turn: u8,
    pub written: u32,
    zero: Option<bool>,
    negative: Option<bool>,
    comparison: Option<(&'static str, u16)>,
    stack: Vec<Saved>,
    damaged: bool,
    link: Option<(u16, Option<u8>)>,
    pub pulled_link: bool,
    pub status_lost: bool,
    suspended: Option<(u16, Vec<Saved>)>,
}

impl Facts {
    pub fn manual(sa1: bool) -> Self {
        Self {
            sa1,
            ..Default::default()
        }
    }
    pub fn captured(sample: &super::capture::Sample, state: State) -> anyhow::Result<Self> {
        let mut stack = Vec::new();
        if let Some(bytes) = &sample.stack_bytes {
            let byte = match sample.opcode {
                0x28 | 0xab => true,
                0x2b => false,
                0x68 => sample.status & 32 != 0,
                0x7a | 0xfa => sample.status & 16 != 0,
                _ => anyhow::bail!("stack_bytes requires a register or status pull"),
            };
            anyhow::ensure!(
                sample.s.is_some()
                    && bytes.len() == if byte { 2 } else { 4 }
                    && bytes.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid captured stack bytes or missing S"
            );
            let value = u16::from_str_radix(bytes, 16)?;
            stack.push(Saved::Data(
                Value::Constant(if byte { value } else { value.swap_bytes() }),
                byte,
            ));
        }
        let val = |v: Option<u16>, byte| {
            v.map_or(Value::Unknown, |n| {
                Value::Constant(if byte { n & 255 } else { n })
            })
        };
        Ok(Self {
            stack,
            dp: sample.dp,
            db: sample.db,
            a: val(sample.a, state.m == Some(true)),
            b: sample.a.map(|a| (a >> 8) as u8),
            x: val(sample.x, state.x == Some(true)),
            y: val(sample.y, state.x == Some(true)),
            decimal: (sample.status_mask.unwrap_or(255) & 8 != 0).then_some(sample.status & 8 != 0),
            sp: sample.s,
            ..Self::default()
        })
    }
    pub fn interrupt() -> Self {
        Self {
            decimal: Some(false),
            ..Self::default()
        }
    }
    pub fn reset() -> Self {
        Self {
            decimal: Some(false),
            dp: Some(0),
            db: Some(0),
            ..Self::default()
        }
    }
    pub fn join(&mut self, other: &Self) -> bool {
        if self == other {
            return false;
        }
        self.steps = self.steps.max(other.steps);

        self.written = self.written.max(other.written);
        let old = self.clone();
        if self.a != other.a {
            self.a = Value::Unknown;
        }
        if self.b != other.b {
            self.b = None;
        }
        if self.x != other.x {
            self.x = Value::Unknown;
        }
        if self.y != other.y {
            self.y = Value::Unknown;
        }
        if self.decimal != other.decimal {
            self.decimal = None;
        }
        self.status_lost |= other.status_lost;
        if self.suspended != other.suspended {
            self.suspended = None;
        }
        if self.sp != other.sp {
            self.sp = None;
        }
        if self.dp != other.dp {
            self.dp = None;
        }
        if self.pbr != other.pbr {
            self.pbr = None;
        }
        if self.r15_low != other.r15_low {
            self.r15_low = None;
        }
        if self.db != other.db {
            self.db = None;
        }
        if self.split != other.split {
            self.split = None;
        }
        if self.mmc != other.mmc {
            let a = self.mmc.unwrap_or([Some(0), Some(1), Some(2), Some(3)]);
            let b = other.mmc.unwrap_or([Some(0), Some(1), Some(2), Some(3)]);
            self.mmc = Some(std::array::from_fn(
                |i| if a[i] == b[i] { a[i] } else { None },
            ));
        }
        self.io.retain(|k, v| other.io.get(k) == Some(v));
        self.ram.retain_mut(|entry| {
            let Some(hit) = other.ram.iter().find(|b| b.key == entry.key) else {
                return false;
            };
            if hit.writer != entry.writer {
                entry.writer = None;
            }
            if hit.value != entry.value || hit.part != entry.part {
                entry.value = Value::Unknown;
                entry.part = 0;
            }
            entry.writer.is_some() || entry.value != Value::Unknown
        });
        self.copies.retain(|entry| other.copies.contains(entry));
        if self.zero != other.zero {
            self.zero = None;
        }
        if self.negative != other.negative {
            self.negative = None;
        }
        if self.comparison != other.comparison {
            self.comparison = None;
        }
        if self.stack != other.stack {
            if self.stack.len() == other.stack.len()
                && self.stack.iter().zip(&other.stack).all(|(a, b)| {
                    matches!((a,b),(Saved::Data(_,x),Saved::Data(_,y)) if x==y) || a == b
                })
            {
                for (a, b) in self.stack.iter_mut().zip(&other.stack) {
                    if a != b
                        && let Saved::Data(value, _) = a
                    {
                        *value = Value::Unknown;
                    }
                }
            } else {
                self.invalidate();
            }
        }
        if self.link != other.link {
            self.link = None;
        }
        if self.pulled_link != other.pulled_link {
            self.invalidate();
        }
        self.damaged |= other.damaged;
        *self != old
    }

    fn invalidate(&mut self) {
        self.stack.clear();
        self.damaged = true;
        self.link = None;
    }

    fn saved_bytes(&self) -> u8 {
        self.stack
            .iter()
            .map(|item| {
                if matches!(item, Saved::Data(_, false) | Saved::Dispatch { .. }) {
                    2
                } else {
                    1
                }
            })
            .sum()
    }

    fn frame_bytes(&self) -> u8 {
        self.saved_bytes()
            + self
                .link
                .map_or(0, |(_, bank)| 2 + u8::from(bank.is_some()))
    }

    pub fn stack_bytes(&self) -> Option<u8> {
        (!self.damaged).then(|| self.saved_bytes())
    }

    pub fn balanced(&self) -> bool {
        !self.damaged && self.stack.is_empty()
    }

    pub fn enter(&mut self, resume: u32, long: bool) {
        self.suspended = None;
        for v in [&mut self.a, &mut self.x, &mut self.y] {
            if matches!(v, Value::Stack(_)) {
                *v = Value::Unknown;
            }
        }
        self.link = Some((
            (resume as u16).wrapping_sub(1),
            long.then_some((resume >> 16) as u8),
        ));
        self.pulled_link = false;
        self.stack.clear();
        self.damaged = false;
    }

    pub fn resume(&mut self, caller: &Self, extra_bank: Option<u8>) {
        self.suspended = None;
        for v in [&mut self.a, &mut self.x, &mut self.y] {
            if matches!(v, Value::Stack(_)) {
                *v = Value::Unknown;
            }
        }
        self.stack.clone_from(&caller.stack);
        self.link = caller.link;
        self.pulled_link = caller.pulled_link;
        self.damaged |= caller.damaged;
        if let Some(bank) = extra_bank {
            self.push(Value::Constant(bank.into()), Some(true));
        }
    }

    pub fn mark_dispatch(&mut self, site: u32, target: u32, resume: u32) {
        if !self.damaged
            && !self.pulled_link
            && let Some(top) = self.stack.last_mut()
            && matches!(top, Saved::Data(Value::Constant(n),false) if n.wrapping_add(1)==resume as u16)
        {
            *top = Saved::Dispatch {
                site,
                target,
                resume,
            };
        }
    }

    pub fn dispatch(&self) -> Option<(u32, u32, u32)> {
        match *self.stack.last()? {
            Saved::Dispatch {
                site,
                target,
                resume,
            } => Some((site, target, resume)),
            _ => None,
        }
    }

    fn take_saved(&mut self) -> Option<Saved> {
        match self.stack.pop()? {
            Saved::Dispatch { resume, .. } => Some(Saved::Data(
                Value::Constant((resume as u16).wrapping_sub(1)),
                false,
            )),
            item => Some(item),
        }
    }

    // An RTS/RTL can dispatch via a deliberately pushed address.
    pub fn stack_target(&mut self, pc: u32, long: bool) -> Option<u32> {
        if self.damaged || self.stack.is_empty() {
            return None;
        }
        let mut frame = self.clone();
        let address = frame.pop(Some(false)).number()?.wrapping_add(1);
        let bank = if long {
            u32::from(frame.pop(Some(true)).number()?) << 16
        } else {
            pc & 0xff0000
        };
        self.stack = frame.stack;
        Some(bank | u32::from(address))
    }

    fn push(&mut self, value: Value, byte: Option<bool>) {
        if let Some(byte) = byte {
            self.stack.push(Saved::Data(value, byte));
        } else {
            self.invalidate();
        }
    }

    fn pop(&mut self, byte: Option<bool>) -> Value {
        if let Some(Saved::Data(value, b)) = self.take_saved() {
            if Some(b) == byte {
                return value;
            }
            // A 16-bit PHA followed by two PLBs consumes the low byte first.
            if !b && byte == Some(true) {
                self.push(
                    value
                        .number()
                        .map_or(Value::Unknown, |v| Value::Constant(v >> 8)),
                    Some(true),
                );
                return value
                    .number()
                    .map_or(Value::Unknown, |v| Value::Constant(v & 255));
            }
        }
        self.invalidate();
        Value::Unknown
    }

    pub fn address(&self, op: Op) -> Option<u32> {
        use Addr::*;
        match op.addr {
            Stack => Some(u32::from(self.sp?.wrapping_add(op.value as u16))),
            Direct => Some(u32::from(self.dp?.wrapping_add(op.value as u16))),
            Ind | IndY | IndX | LongInd | LongY => {
                let slot = self
                    .dp?
                    .wrapping_add(op.value as u16)
                    .wrapping_add(if op.addr == IndX { self.x.number()? } else { 0 });
                // Page wrapping in emulation can select a different pointer.
                if slot & 255 >= 254
                    || (op.addr == IndX && u32::from(self.x.number()?) + op.value > 255)
                {
                    return None;
                }
                let lo = self.ram_value(slot.into(), false)?;
                let bank = if matches!(op.addr, LongInd | LongY) {
                    self.ram_value(u32::from(slot) + 2, true)? as u8
                } else {
                    self.db?
                };
                let index = if matches!(op.addr, IndY | LongY) {
                    self.y.number()?
                } else {
                    0
                };
                Some(((u32::from(bank) << 16) + u32::from(lo) + u32::from(index)) & 0xffffff)
            }
            Abs | Ax | Ay => {
                let index = match op.addr {
                    Ax => self.x.number()?,
                    Ay => self.y.number()?,
                    _ => 0,
                };
                Some(((u32::from(self.db?) << 16) + op.value + u32::from(index)) & 0xffffff)
            }
            Far => Some(op.value),
            FarX => Some((op.value + u32::from(self.x.number()?)) & 0xffffff),
            _ => None,
        }
    }

    // Processor-local identities. Overlapping SA-1 windows share backing
    // bytes only when the selected bank is known.
    fn ram_key(&self, addr: u32) -> Option<u32> {
        let bank = addr >> 16;
        let lo = addr & 65535;
        if self.sa1_board {
            if bank & 0x40 == 0 {
                if (0x3000..0x3800).contains(&lo) || self.sa1 && lo < 0x800 {
                    return Some(0x1000000 + (lo & 2047));
                }
                if (0x6000..0x8000).contains(&lo) {
                    let reg = self.io.get(&if self.sa1 { 0x2225 } else { 0x2224 })?;
                    if reg & 0x80 != 0 {
                        return None;
                    }
                    return Some(0x400000 + (u32::from(reg & 31) << 13) + (lo & 8191));
                }
            }
            if (0x40..=0x43).contains(&bank) {
                return Some(addr);
            }
            // Bitmap addresses select pixels, never byte-wide values.
            if self.sa1 && (0x60..=0x6f).contains(&bank) {
                return None;
            }
        }
        if self.sa1 {
            return None;
        }
        if (0x7e..=0x7f).contains(&bank) {
            Some(addr)
        } else if bank & 0x40 == 0 && lo < 8192 {
            Some(0x7e0000 + lo)
        } else {
            None
        }
    }

    fn stored(&self, addr: u32) -> Option<RamByte> {
        let key = self.ram_key(addr)?;
        self.ram.iter().find(|b| b.key == key).copied()
    }

    pub fn writer(&self, addr: u32) -> Option<u32> {
        self.stored(addr)?.writer
    }

    pub fn ram_value(&self, addr: u32, byte: bool) -> Option<u16> {
        let lo = self.stored(addr)?.value.number()?;
        if byte {
            return Some(lo);
        }
        Some(lo | self.stored(addr + 1)?.value.number()? << 8)
    }

    pub fn symbolic(&self, addr: u32, byte: bool) -> Option<Value> {
        let lo = self.stored(addr)?;
        if byte {
            return (lo.part == 0 && matches!(lo.value, Value::Range { .. })).then_some(lo.value);
        }
        let hi = self.stored(addr + 1)?;
        (lo.part == 1 && hi.part == 2 && lo.value == hi.value && lo.writer == hi.writer)
            .then_some(lo.value)
    }

    pub fn copied(&self, addr: u32, length: usize) -> Option<usize> {
        let key = self.ram_key(addr)?;
        if length == 0 || self.ram_key(addr + length as u32 - 1) != Some(key + length as u32 - 1) {
            return None;
        }
        self.copies.iter().find_map(|&(base, p, n)| {
            let i = key.checked_sub(base)? as usize;
            (i + length <= n).then_some(p + i)
        })
    }
    pub fn forget_memory(&mut self) {
        self.suspended = None;
        self.ram.clear();
        self.copies.clear();
    }
    fn write_ram(&mut self, addr: Option<u32>, store: Option<(u32, Value)>, width: Option<bool>) {
        self.suspended = None;
        let Some(addr) = addr else {
            self.forget_memory();
            return;
        };
        if self.sa1_board
            && (matches!(addr >> 16, 0x60..=0x6f)
                || addr & 0x400000 == 0
                    && matches!(addr as u16, 0x6000..=0x7fff)
                    && self.ram_key(addr).is_none())
        {
            self.forget_memory();
            return;
        }
        if addr & 0x400000 == 0 && matches!(addr as u16, 0x2180 | 0x420b | 0x420c | 0x2230..=0x2239)
        {
            self.forget_memory();
            return;
        }
        for i in 0..=u32::from(width != Some(true)) {
            let Some(key) = self.ram_key(addr + i) else {
                continue;
            };
            if let Some(s) = self.sp
                && (1..=self.frame_bytes()).any(|i| {
                    let p = s.wrapping_add(u16::from(i));
                    self.ram_key(p.into()) == Some(key)
                        || s >> 8 == 1 && self.ram_key(0x100 | u32::from(p & 255)) == Some(key)
                })
            {
                self.invalidate();
            }
            self.ram.retain(|b| b.key != key);
            self.copies
                .retain(|&(base, _, n)| !(base..base + n as u32).contains(&key));
            if let Some((writer, value)) = store
                && let Some(byte) = width
                && self.written < 65536
            {
                let (value, part) = match value {
                    Value::Constant(n) => (Value::Constant((n >> (8 * i)) & 255), 0),
                    Value::Range { .. } if byte => (value, 0),
                    Value::Table { .. } | Value::Range { .. } if !byte => (value, 1 + i as u8),
                    _ => (Value::Unknown, 0),
                };
                if self.ram.len() >= 32 {
                    if let Some(i) = self.ram.iter().position(|b| b.value == Value::Unknown) {
                        self.ram.remove(i);
                    } else if value == Value::Unknown {
                        continue;
                    } else {
                        self.ram.remove(0);
                    }
                }
                self.ram.push(RamByte {
                    key,
                    value,
                    part,
                    writer: Some(writer),
                });
                self.written += 1;
            }
        }
    }

    pub fn load(&self, cart: &super::Cartridge, rom: &[u8], op: Op, state: State) -> Option<Value> {
        let byte = match op.name {
            "lda" | "cmp" | "adc" | "sbc" | "and" | "eor" | "ora" | "inc" | "dec" => state.m?,
            "ldx" | "ldy" | "cpx" | "cpy" => state.x?,
            _ => return None,
        };
        let addr = self.address(op)?;
        if let Some(v) = self.ram_value(addr, byte) {
            return Some(Value::Constant(v));
        }
        if let Some(v) = self.symbolic(addr, byte) {
            return Some(v);
        }
        let pos = super::discovery::mapped(cart, self, addr, if byte { 1 } else { 2 })?;
        Some(Value::Constant(u16::from_le_bytes([
            rom[pos],
            if byte { 0 } else { rom[pos + 1] },
        ])))
    }

    pub fn copy(&mut self, target: u32, pos: usize, n: usize) {
        let Some(base) = self.ram_key(target) else {
            self.forget_memory();
            return;
        };
        if n == 0
            || self.written + n as u32 > 65536
            || self.ram_key(target + n as u32 - 1) != Some(base + n as u32 - 1)
        {
            self.forget_memory();
            return;
        }
        self.written += n as u32;
        let end = base + n as u32;
        self.copies
            .retain(|&(a, _, len)| a >= end || a + len as u32 <= base);
        self.ram.retain(|b| b.key < base || b.key >= end);
        if self.copies.len() < 16 {
            self.copies.push((base, pos, n));
        }
    }
    pub fn accumulator(&self, state: State) -> Option<u16> {
        let a = self.a.number()?;
        if state.m? {
            Some((a & 255) | (u16::from(self.b?) << 8))
        } else {
            Some(a)
        }
    }

    // Adjacent load/store pairs must use the same unchanged bounded selector.
    fn split_pointer(&self, op: Op, state: State) -> Option<Split> {
        if state.m != Some(true) {
            return None;
        }
        match op.name {
            "lda" if matches!(op.addr, Addr::Ax | Addr::Ay | Addr::FarX) => {
                let y = op.addr == Addr::Ay;
                let Value::Range {
                    start,
                    count,
                    stride: 1,
                } = (if y { self.y } else { self.x })
                else {
                    return None;
                };
                let base = if op.addr == Addr::FarX {
                    op.value
                } else {
                    (u32::from(self.db?) << 16) | op.value
                };
                let mut part = self
                    .split
                    .filter(|p| !p.pending && p.width < 3 && p.y == y && p.count == count)
                    .unwrap_or(Split {
                        count,
                        y,
                        ..Default::default()
                    });
                part.bases[usize::from(part.width)] = base + u32::from(start);
                part.pending = true;
                Some(part)
            }
            "sta" if matches!(op.addr, Addr::Direct | Addr::Abs) => {
                let mut part = self.split.filter(|p| p.pending)?;
                let addr = self.address(op)?;
                if addr >= 8192 || self.ram_key(addr).is_none() {
                    return None;
                }
                if part.width == 0 {
                    part.slot = addr as u16;
                }
                if addr != u32::from(part.slot) + u32::from(part.width) {
                    return None;
                }
                part.width += 1;
                part.pending = false;
                Some(part)
            }
            "jmp" | "jml" => self
                .split
                .filter(|p| !p.pending && op.value == u32::from(p.slot)),
            _ => None,
        }
    }

    pub fn changed_selector(&self, old: &Self) -> bool {
        self.ram.iter().any(|v| {
            v.value != Value::Unknown
                && !old
                    .ram
                    .iter()
                    .any(|b| b.key == v.key && b.value == v.value && b.part == v.part)
        }) || self.copies.iter().any(|v| !old.copies.contains(v))
            || [(self.a, old.a), (self.x, old.x), (self.y, old.y)]
                .iter()
                .any(|(v, w)| v != w && v.number().is_some())
    }

    pub fn branch(
        &self,
        name: &str,
        carry: Option<bool>,
    ) -> (Option<bool>, Option<(&'static str, u8)>) {
        let flag = match name {
            "beq" => self.zero,
            "bne" => self.zero.map(|v| !v),
            "bmi" => self.negative,
            "bpl" => self.negative.map(|v| !v),
            "bcs" => carry,
            "bcc" => carry.map(|v| !v),
            _ => None,
        };
        let Some((reg, n)) = self.comparison else {
            return (flag, None);
        };
        let v = match reg {
            "cmp" => self.a,
            "cpx" => self.x,
            _ => self.y,
        };
        let taken = v.number().and_then(|v| match name {
            "bcc" => Some(v < n),
            "bcs" => Some(v >= n),
            "beq" => Some(v == n),
            "bne" => Some(v != n),
            _ => None,
        });
        (
            taken.or(flag),
            (1..=128).contains(&n).then_some((reg, n as u8)),
        )
    }
    pub fn below(&mut self, bound: Option<(&'static str, u8)>) {
        if let Some((reg, count)) = bound {
            let v = match reg {
                "cmp" => &mut self.a,
                "cpx" => &mut self.x,
                _ => &mut self.y,
            };
            if *v == Value::Unknown {
                *v = Value::Range {
                    start: 0,
                    count,
                    stride: 1,
                };
            }
        }
    }
    fn stack_register(&self, small: Option<bool>) -> Value {
        match (self.sp, small) {
            (Some(s), Some(byte)) => Value::Constant(if byte { s & 255 } else { s }),
            (None, Some(false)) => self.stack_bytes().map_or(Value::Unknown, Value::Stack),
            _ => Value::Unknown,
        }
    }

    fn set_sp(&mut self, v: Value, e: Option<bool>) {
        let new = v
            .number()
            .zip(e)
            .map(|(s, e)| if e { 0x100 | (s & 255) } else { s });
        if new.is_some() && new == self.sp {
            return;
        }
        // A native TXS or TCS can discard complete pushes within this frame.
        let depth = match (e, self.sp, new, v) {
            (Some(false), None, _, Value::Stack(n)) if !self.damaged => Some(u16::from(n)),
            (Some(false), Some(s), Some(target), _) => {
                u16::from(self.saved_bytes()).checked_sub(target.wrapping_sub(s))
            }
            _ => None,
        };
        if let Some(depth) = depth {
            while u16::from(self.saved_bytes()) > depth {
                self.stack.pop();
            }
            if u16::from(self.saved_bytes()) == depth {
                self.sp = new;
                return;
            }
            self.invalidate();
        }
        if let Some((s, saved)) = self.suspended.take()
            && new == Some(s)
            && e == Some(false)
        {
            self.stack = saved;
        } else {
            if let (Some(s), Some(false)) = (self.sp, e)
                && !self.stack.is_empty()
            {
                self.suspended = Some((s, std::mem::take(&mut self.stack)));
            }
            self.invalidate();
        }
        self.sp = new;
    }

    fn advance_sp(&mut self, op: Op, state: State) {
        let width = |b: Option<bool>| b.map(|b| if b { 1i16 } else { 2 });
        let delta = match op.name {
            "pha" | "pla" => width(state.m),
            "phx" | "phy" | "plx" | "ply" => width(state.x),
            "php" | "plp" | "phb" | "plb" | "phk" => Some(1),
            "phd" | "pld" | "pea" | "pei" | "per" | "jsr" | "rts" => Some(2),
            "jsl" | "rtl" => Some(3),
            _ => return,
        };
        let push = !op.name.starts_with("pl") && !matches!(op.name, "rts" | "rtl");
        if push {
            self.suspended = None;
            if let (Some(s), Some(n), Some(e)) = (self.sp, delta, state.e) {
                for i in 0..n {
                    let addr = s.wrapping_sub(i as u16);
                    self.write_ram(
                        Some(if e {
                            0x100 | u32::from(addr & 255)
                        } else {
                            addr.into()
                        }),
                        None,
                        Some(true),
                    );
                }
            }
        }
        self.sp = self.sp.zip(delta).zip(state.e).map(|((s, n), e)| {
            let p = s.wrapping_add_signed(if push { -n } else { n });
            if e { 0x100 | (p & 255) } else { p }
        });
    }

    pub fn step(&mut self, pc: u32, op: Op, state: State) -> State {
        self.interpret(pc, pc, op, state, None)
    }

    // The static walk and bounded evaluation share instruction semantics.
    // Unknown operands cannot supply concrete register or flag values.
    pub fn interpret(
        &mut self,
        pc: u32,
        site: u32,
        op: Op,
        state: State,
        loaded: Option<Value>,
    ) -> State {
        use Value::*;
        let mut next = state.after(op);
        self.split = self.split_pointer(op, state);
        self.advance_sp(op, state);
        match op.name {
            "sed" => self.decimal = Some(true),
            "cld" => self.decimal = Some(false),
            "rep" | "sep" if op.value & 8 != 0 => self.decimal = Some(op.name == "sep"),
            "plp" | "rti" => self.decimal = None,
            _ => {}
        }
        let immediate = if matches!(op.addr, Addr::ImmM | Addr::ImmX) {
            Constant(op.value as u16)
        } else {
            loaded.unwrap_or_default()
        };
        let byte = state.m;
        let index = state.x;
        let mask = if byte == Some(true) { 255 } else { 65535 };
        let result = |v: Value, small: Option<bool>| v.number().zip(small);
        self.comparison = match (op.name, immediate) {
            ("cmp" | "cpx" | "cpy", Constant(n)) => Some((op.name, n)),
            _ => None,
        };
        match op.name {
            "php" => self.stack.push(Saved::Status(state, self.decimal)),
            "plp" => match self.take_saved().or_else(|| {
                let value = self.ram_value(self.sp?.into(), true)?;
                self.invalidate();
                Some(Saved::Data(Constant(value), true))
            }) {
                Some(Saved::Status(saved, decimal)) => {
                    self.decimal = decimal;
                    next.c = saved.c;
                    // E is not in the saved status. Emulation forces both widths.
                    if state.e == Some(false) && saved.e == Some(false) {
                        next.m = saved.m;
                        next.x = saved.x;
                    }
                }
                Some(Saved::Data(v, small)) => {
                    if !small {
                        self.push(v.number().map_or(Unknown, |w| Constant(w >> 8)), Some(true));
                    }
                    if let Some(p) = v.number() {
                        self.decimal = Some(p & 8 != 0);
                        next.c = Some(p & 1 != 0);
                        next.m = if p & 32 != 0 { Some(true) } else { state.e };
                        next.x = if p & 16 != 0 { Some(true) } else { state.e };
                    }
                }
                _ => self.invalidate(),
            },
            "phk" => self.push(Constant((pc >> 16) as u16), Some(true)),
            "phb" => self.push(self.db.map_or(Unknown, |n| Constant(n.into())), Some(true)),
            "phd" => self.push(self.dp.map_or(Unknown, Constant), Some(false)),
            "pha" => self.push(self.a, byte),
            "phx" => self.push(self.x, index),
            "phy" => self.push(self.y, index),
            "pea" => self.push(Constant(op.value as u16), Some(false)),
            "per" => self.push(Constant(op.target(pc).unwrap() as u16), Some(false)),
            "pei" => self.push(Unknown, Some(false)),
            "pla"
                if byte == Some(false)
                    && !self.damaged
                    && self.stack.is_empty()
                    && self.link.is_some() =>
            {
                let (word, long) = self.link.take().unwrap();
                self.pulled_link = true;
                if let Some(bank) = long {
                    self.push(Constant(bank.into()), Some(true));
                }
                self.a = Constant(word);
            }
            "pla" => self.a = self.pop(byte),
            "plx" => self.x = self.pop(index),
            "ply" => self.y = self.pop(index),
            "plb" => self.db = self.pop(Some(true)).number().map(|v| v as u8),
            "pld" => self.dp = self.pop(Some(false)).number(),
            "txs" => self.set_sp(self.x, state.e),
            "tcs" => self.set_sp(
                if byte == Some(false) {
                    self.a
                } else {
                    self.accumulator(state).map_or(Unknown, Constant)
                },
                state.e,
            ),
            "xce" if state.e != next.e => {
                self.suspended = None;
                self.sp = self
                    .sp
                    .zip(next.e)
                    .map(|(s, e)| if e { 0x100 | (s & 255) } else { s });
            }
            "lda" => self.a = immediate,
            "ldx" => self.x = immediate,
            "ldy" => self.y = immediate,
            "tsx" => self.x = self.stack_register(index),
            "dex" | "inx" | "dey" | "iny" => {
                let v = if matches!(op.name, "dex" | "inx") {
                    &mut self.x
                } else {
                    &mut self.y
                };
                *v = index.map_or(Unknown, |small| {
                    v.adjust(
                        if op.name.starts_with('i') { 1 } else { -1 },
                        if small { 255 } else { 65535 },
                    )
                });
            }
            "tax" | "tay" => {
                let v = if byte == index {
                    self.a
                } else if index == Some(true) {
                    self.a.number().map_or(Unknown, |a| Constant(a & 255))
                } else {
                    self.accumulator(state).map_or(Unknown, Constant)
                };
                if op.name == "tax" {
                    self.x = v
                } else {
                    self.y = v
                }
            }
            "txa" | "tya" => {
                let v = if op.name == "txa" { self.x } else { self.y };
                self.a = if byte == index || byte == Some(false) && index.is_some() {
                    v
                } else if byte == Some(true) {
                    v.number().map_or(Unknown, |n| Constant(n & 255))
                } else {
                    Unknown
                };
            }
            "txy" => self.y = self.x,
            "tyx" => self.x = self.y,
            "tcd" => {
                self.dp = match byte {
                    Some(false) => self.a.number(),
                    Some(true) => self
                        .a
                        .number()
                        .zip(self.b)
                        .map(|(a, b)| a & 255 | u16::from(b) << 8),
                    None => None,
                }
            }
            "xba" if byte == Some(true) => {
                let b = self.b;
                self.b = self.a.number().map(|a| a as u8);
                self.a = b.map_or(Unknown, |v| Constant(v.into()));
            }
            "xba" if byte == Some(false) => {
                self.a = self
                    .a
                    .number()
                    .map_or(Unknown, |n| Constant(n.swap_bytes()))
            }

            "tdc" => {
                self.a = self
                    .dp
                    .zip(byte)
                    .map_or(Unknown, |(d, _)| Constant(d & mask))
            }
            "tsc" => self.a = self.stack_register(byte),
            "xba" => self.a = Unknown,
            "ora" | "eor" => {
                self.a = self
                    .a
                    .number()
                    .zip(immediate.number())
                    .map_or(Unknown, |(a, b)| {
                        Constant((if op.name == "ora" { a | b } else { a ^ b }) & mask)
                    })
            }
            "adc" | "sbc" => {
                self.a = match (
                    self.a.number(),
                    immediate.number(),
                    state.c,
                    self.decimal,
                    byte,
                ) {
                    (None, Some(b), Some(carry), Some(false), Some(_)) => {
                        let delta = if op.name == "adc" {
                            i32::from(b) + i32::from(carry)
                        } else {
                            -i32::from(b) - i32::from(!carry)
                        };
                        self.a.adjust(delta, mask)
                    }
                    (Some(a), Some(b), Some(carry), Some(false), Some(_)) => {
                        let b = if op.name == "sbc" { b ^ mask } else { b };
                        let sum = u32::from(a) + u32::from(b) + u32::from(carry);
                        next.c = Some(sum > u32::from(mask));
                        Constant(sum as u16 & mask)
                    }
                    _ => Unknown,
                };
            }
            "cmp" | "cpx" | "cpy" => {
                let v = match op.name {
                    "cmp" => self.a,
                    "cpx" => self.x,
                    _ => self.y,
                };
                next.c = v.number().zip(immediate.number()).map(|(v, n)| v >= n);
            }
            "and" => {
                self.a = match (self.a, immediate) {
                    (Constant(v), Constant(n)) => Constant(v & n),
                    (_, Constant(n)) if n < 128 && (n + 1).is_power_of_two() => Range {
                        start: 0,
                        count: (n + 1) as u8,
                        stride: 1,
                    },
                    _ => Unknown,
                }
            }
            "asl" if op.addr == Addr::Acc => {
                next.c = self
                    .a
                    .number()
                    .zip(byte)
                    .map(|(a, _)| a & (mask / 2 + 1) != 0);
                self.a = match self.a {
                    Constant(n) => Constant((n << 1) & mask),
                    Range {
                        start,
                        count,
                        stride,
                    } if stride <= 127
                        && u32::from(start) + u32::from(count - 1) * u32::from(stride)
                            <= u32::from(mask / 2) =>
                    {
                        Range {
                            start: start * 2,
                            count,
                            stride: stride * 2,
                        }
                    }
                    _ => Unknown,
                }
            }
            "inc" | "dec" if op.addr == Addr::Acc => {
                self.a = byte.map_or(Unknown, |_| {
                    self.a.adjust(if op.name == "inc" { 1 } else { -1 }, mask)
                })
            }
            "lsr" | "ror" | "rol" if op.addr == Addr::Acc => {
                self.a = match (self.a.number(), byte) {
                    (Some(n), Some(_)) => {
                        let high = mask / 2 + 1;
                        next.c = Some(if op.name == "rol" {
                            n & high != 0
                        } else {
                            n & 1 != 0
                        });
                        match (op.name, state.c) {
                            ("lsr", _) => Constant(n >> 1),
                            ("ror", Some(c)) => Constant((n >> 1) | if c { high } else { 0 }),
                            ("rol", Some(c)) => Constant((n << 1 | u16::from(c)) & mask),
                            _ => Unknown,
                        }
                    }
                    _ => Unknown,
                };
            }
            "sta" | "stx" | "sty" | "stz" => {
                let (v, width) = match op.name {
                    "sta" => (self.a, byte),
                    "stx" => (self.x, index),
                    "sty" => (self.y, index),
                    _ => (Constant(0), byte),
                };
                // Stack-relative stores can alias a saved byte even when S is symbolic.
                if op.addr == Addr::Stack
                    && self.sp.is_none()
                    && op.value <= u32::from(self.frame_bytes())
                    && (op.value != 0 || width != Some(true))
                {
                    self.invalidate();
                }
                self.write_ram(self.address(op), Some((site, v)), width);
                if op.addr == Addr::Stack {
                    self.invalidate();
                }
            }
            "mvn" | "mvp" => {
                let count = self.accumulator(state).map(|a| a.wrapping_add(1));
                for v in [&mut self.x, &mut self.y] {
                    *v = match (v.number(), count, index) {
                        (Some(n), Some(c), Some(small)) => Constant(
                            (if op.name == "mvn" {
                                n.wrapping_add(c)
                            } else {
                                n.wrapping_sub(c)
                            }) & if small { 255 } else { 65535 },
                        ),
                        _ => Unknown,
                    };
                }
                self.a = if byte.is_some() {
                    Constant(mask)
                } else {
                    Unknown
                };
                let dest = op.value as u8;
                self.db = Some(dest);
                self.forget_memory();
                if dest == 0x7e || dest & 0x7f < 0x40 {
                    self.invalidate();
                }
            }
            "inc" | "dec" => {
                let value = loaded
                    .unwrap_or_default()
                    .adjust(if op.name == "inc" { 1 } else { -1 }, mask);
                self.write_ram(self.address(op), Some((site, value)), byte);
            }
            "tsb" | "trb" | "asl" | "lsr" | "ror" | "rol" => self.forget_memory(),
            _ => {}
        }
        // Retain only flags produced by an operation whose result is known.
        let nz = match op.name {
            "lda" | "pla" | "and" | "ora" | "eor" | "adc" | "sbc" | "txa" | "tya" => {
                result(self.a, byte)
            }
            "ldx" | "plx" | "inx" | "dex" | "tax" | "tyx" | "tsx" => result(self.x, index),
            "ldy" | "ply" | "iny" | "dey" | "tay" | "txy" => result(self.y, index),
            "asl" | "lsr" | "rol" | "ror" | "inc" | "dec" if op.addr == Addr::Acc => {
                result(self.a, byte)
            }
            _ => None,
        };
        self.zero = nz.map(|(v, _)| v == 0);
        self.negative = nz.map(|(v, small)| v & if small { 128 } else { 32768 } != 0);
        if matches!(op.name, "tdc" | "tsc" | "mvn" | "mvp") {
            self.b = if op.name == "tsc" && byte == Some(true) {
                self.sp.map(|s| (s >> 8) as u8)
            } else if op.name == "tdc" && byte == Some(true) {
                self.dp.map(|d| (d >> 8) as u8)
            } else if matches!(op.name, "mvn" | "mvp") && byte == Some(true) {
                Some(255)
            } else {
                None
            };
        }
        if next.m != byte {
            match (byte, next.m) {
                (Some(false), Some(true)) => {
                    self.b = self.a.number().map(|v| (v >> 8) as u8);
                    self.a = self.a.number().map_or(Unknown, |v| Constant(v & 255));
                }
                (Some(true), Some(false)) => {
                    self.a = self
                        .a
                        .number()
                        .zip(self.b)
                        .map_or(Unknown, |(v, b)| Constant(v & 255 | u16::from(b) << 8));
                    self.b = None;
                }
                _ => {
                    self.a = Unknown;
                    self.b = None;
                }
            }
        }
        if next.x != index || next.x == Some(true) {
            for v in [&mut self.x, &mut self.y] {
                if next.x == Some(true) {
                    if let Constant(n) = v {
                        *n &= 255;
                    } else if index != Some(true) {
                        *v = Unknown;
                    }
                } else if index != Some(true) {
                    *v = Unknown;
                }
            }
        }
        if op.name == "plp" {
            self.status_lost = next.m.is_none() || next.x.is_none();
        }
        if next.m.is_some() && next.x.is_some() {
            self.status_lost = false;
        }
        if self.stack.len() > 32 {
            self.invalidate();
        }
        next
    }
}
