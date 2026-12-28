//! Facts local to one reachable path. Joins only keep equal facts.
use super::cpu::{Addr, Op, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Value {
    #[default]
    Unknown,
    Constant(u16),
    // Consecutive selector values, possibly scaled to a word table.
    Range {
        count: u8,
        stride: u8,
    },
    Table {
        base: u32,
        count: u8,
    },
}

impl Value {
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
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Facts {
    pub sa1: bool,
    pub mmc: Option<[Option<u8>; 4]>,
    pub a: Value,
    b: Option<u8>,
    pub x: Value,
    pub y: Value,
    pub decimal: Option<bool>,
    pub dp: Option<u16>,
    pub db: Option<u8>,
    pub pbr: Option<u8>,
    pub r15_low: Option<u8>,
    pub store: Option<(u16, Value)>,
    pub io: std::collections::BTreeMap<u16, u8>,
    ram: Vec<(u32, u16)>,
    high: Option<(u16, u8)>,
    comparison: Option<(&'static str, u16)>,
    stack: Vec<Saved>,
    damaged: bool,
}

impl Facts {
    pub fn manual(sa1: bool) -> Self {
        Self {
            sa1,
            ..Default::default()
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
        if self.store != other.store {
            self.store = None;
        }
        if self.mmc != other.mmc {
            let a = self.mmc.unwrap_or([Some(0), Some(1), Some(2), Some(3)]);
            let b = other.mmc.unwrap_or([Some(0), Some(1), Some(2), Some(3)]);
            self.mmc = Some(std::array::from_fn(
                |i| if a[i] == b[i] { a[i] } else { None },
            ));
        }
        self.io.retain(|k, v| other.io.get(k) == Some(v));
        self.ram.retain(|entry| other.ram.contains(entry));
        if self.high != other.high {
            self.high = None;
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
        self.damaged |= other.damaged;
        *self != old
    }

    fn invalidate(&mut self) {
        self.stack.clear();
        self.damaged = true;
    }

    pub fn stack_bytes(&self) -> Option<u8> {
        (!self.damaged).then(|| {
            self.stack
                .iter()
                .map(|item| {
                    if matches!(item, Saved::Data(_, false)) {
                        2
                    } else {
                        1
                    }
                })
                .sum()
        })
    }

    pub fn balanced(&self) -> bool {
        !self.damaged && self.stack.is_empty()
    }

    pub fn enter(&mut self) {
        self.stack.clear();
        self.damaged = false;
        self.store = None;
        self.high = None;
    }

    pub fn resume(&mut self, caller: &Self, extra_bank: Option<u8>) {
        self.stack.clone_from(&caller.stack);
        self.damaged |= caller.damaged;
        if let Some(bank) = extra_bank {
            self.push(Value::Constant(bank.into()), Some(true));
        }
        self.store = None;
        self.high = None;
    }

    fn push(&mut self, value: Value, byte: Option<bool>) {
        if let Some(byte) = byte {
            self.stack.push(Saved::Data(value, byte));
        } else {
            self.invalidate();
        }
    }

    fn pop(&mut self, byte: Option<bool>) -> Value {
        if let Some(Saved::Data(value, b)) = self.stack.pop() {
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
            Direct => Some(u32::from(self.dp?.wrapping_add(op.value as u16))),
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

    pub fn long_pointer(&self, addr: u16) -> Option<u32> {
        let (p, lo) = self.store?;
        let (q, bank) = self.high?;
        (p == addr && q == p + 2).then_some(u32::from(bank) << 16 | u32::from(lo.number()?))
    }
    // Carry after a comparison bounds only the unsigned less-than arm.
    // Only retain a few proven words outside stack and low-RAM mirrors.
    fn write_ram(&mut self, addr: Option<u32>, word: Option<u16>) {
        let Some(addr) = addr else {
            self.ram.clear();
            return;
        };
        if addr & 0x400000 == 0 && matches!(addr as u16, 0x2180 | 0x420b | 0x420c) {
            self.ram.clear();
            return;
        }
        self.ram.retain(|(key, _)| key.abs_diff(addr) > 1);
        if let Some(n) = word
            && (0x7f0000..0x7fffff).contains(&addr)
        {
            if self.ram.len() >= 8 {
                self.ram.remove(0);
            }
            self.ram.push((addr, n));
        }
    }

    pub fn load_word(
        &self,
        cart: &super::Cartridge,
        rom: &[u8],
        op: Op,
        state: State,
    ) -> Option<u16> {
        if op.name != "lda" || state.m != Some(false) {
            return None;
        }
        let address = self.address(op)?;
        if let Some((_, v)) = self.ram.iter().find(|(p, _)| *p == address) {
            return Some(*v);
        }
        let pos = cart.offset(cart.project(address, self.mmc))?;
        if pos % cart.bank_size() + 2 > cart.bank_size() || cart.header().contains(&pos) {
            return None;
        }
        Some(u16::from_le_bytes([rom[pos], rom[pos + 1]]))
    }

    pub fn branch(&self, name: &str) -> (Option<bool>, Option<(&'static str, u8)>) {
        let Some((reg, n)) = self.comparison else {
            return (None, None);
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
        (taken, (1..=128).contains(&n).then_some((reg, n as u8)))
    }
    pub fn below(&mut self, bound: Option<(&'static str, u8)>) {
        if let Some((reg, count)) = bound {
            let v = match reg {
                "cmp" => &mut self.a,
                "cpx" => &mut self.x,
                _ => &mut self.y,
            };
            if *v == Value::Unknown {
                *v = Value::Range { count, stride: 1 };
            }
        }
    }
    pub fn step(&mut self, pc: u32, op: Op, state: State) -> State {
        use Value::*;
        let mut next = state.after(op);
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
            Unknown
        };
        let byte = state.m;
        let index = state.x;
        let mask = if byte == Some(true) { 255 } else { 65535 };
        self.comparison = match (op.name, immediate) {
            ("cmp" | "cpx" | "cpy", Constant(n)) => Some((op.name, n)),
            _ => None,
        };
        match op.name {
            "php" => self.stack.push(Saved::Status(state, self.decimal)),
            "plp" => match self.stack.pop() {
                Some(Saved::Status(saved, decimal)) if saved.e == state.e && state.e.is_some() => {
                    self.decimal = decimal;
                    next = saved
                }
                _ => self.invalidate(),
            },
            "phk" => self.push(Constant((pc >> 16) as u16), Some(true)),
            "phb" => self.push(self.db.map_or(Unknown, |n| Constant(n.into())), Some(true)),
            "phd" => self.push(self.dp.map_or(Unknown, Constant), Some(false)),
            "pha" => self.push(self.a, byte),
            "phx" => self.push(self.x, index),
            "phy" => self.push(self.y, index),
            "pea" | "pei" | "per" => self.push(Unknown, Some(false)),
            "pla" => self.a = self.pop(byte),
            "plx" => self.x = self.pop(index),
            "ply" => self.y = self.pop(index),
            "plb" => self.db = self.pop(Some(true)).number().map(|v| v as u8),
            "pld" => self.dp = self.pop(Some(false)).number(),
            "txs" | "tcs" => self.invalidate(),
            "lda" => {
                self.a = match (op.addr, self.x, byte) {
                    (Addr::FarX, Range { count, stride: 2 }, Some(false)) => Table {
                        base: op.value,
                        count,
                    },
                    (Addr::Ax, Range { count, stride: 2 }, Some(false)) if self.db.is_some() => {
                        Table {
                            base: (u32::from(self.db.unwrap()) << 16) | op.value,
                            count,
                        }
                    }
                    _ => immediate,
                }
            }
            "ldx" => self.x = immediate,
            "ldy" => self.y = immediate,
            "tsx" => self.x = Unknown,
            "dex" | "inx" | "dey" | "iny" => {
                let v = if matches!(op.name, "dex" | "inx") {
                    &mut self.x
                } else {
                    &mut self.y
                };
                *v = match (v.number(), index) {
                    (Some(n), Some(small)) => Constant(
                        n.wrapping_add_signed(if op.name.starts_with('i') { 1 } else { -1 })
                            & if small { 255 } else { 65535 },
                    ),
                    _ => Unknown,
                };
            }
            "tax" => self.x = if byte == index { self.a } else { Unknown },
            "tay" => self.y = if byte == index { self.a } else { Unknown },
            "txa" => self.a = if byte == index { self.x } else { Unknown },
            "tya" => self.a = if byte == index { self.y } else { Unknown },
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

            "tdc" | "tsc" | "xba" | "adc" | "sbc" | "ora" | "eor" => self.a = Unknown,
            "and" => {
                self.a = match (self.a, immediate) {
                    (Constant(v), Constant(n)) => Constant(v & n),
                    (_, Constant(n)) if n < 128 && (n + 1).is_power_of_two() => Range {
                        count: (n + 1) as u8,
                        stride: 1,
                    },
                    _ => Unknown,
                }
            }
            "asl" if op.addr == Addr::Acc => {
                self.a = match self.a {
                    Constant(n) => Constant((n << 1) & mask),
                    Range { count, stride: 1 } => Range { count, stride: 2 },
                    _ => Unknown,
                }
            }
            "inc" | "dec" if op.addr == Addr::Acc => {
                self.a = self.a.number().map_or(Unknown, |v| {
                    Constant(v.wrapping_add_signed(if op.name == "inc" { 1 } else { -1 }) & mask)
                })
            }
            "lsr" | "ror" | "rol" if op.addr == Addr::Acc => self.a = Unknown,
            "sta" | "stx" | "sty" | "stz" => {
                let (v, width) = match op.name {
                    "sta" => (self.a, byte),
                    "stx" => (self.x, index),
                    "sty" => (self.y, index),
                    _ => (Constant(0), byte),
                };
                self.write_ram(
                    self.address(op),
                    v.number().filter(|_| width == Some(false)),
                );
                let address = self.address(op).filter(|&a| a < 0x2000).map(|a| a as u16);
                match (address, width) {
                    (Some(a @ 0..=0x1ffe), Some(false)) => {
                        self.store = Some((a, v));
                        self.high = self.high.filter(|(h, _)| *h == a + 2);
                    }
                    (Some(a), Some(true)) => {
                        self.store = self.store.filter(|(p, _)| a == *p + 2);
                        self.high = v.number().map(|n| (a, n as u8));
                    }
                    _ => {
                        self.store = None;
                        self.high = None;
                    }
                }
                if op.addr == Addr::Stack {
                    self.invalidate();
                }
            }
            "mvn" | "mvp" => {
                self.a = Unknown;
                self.x = Unknown;
                self.y = Unknown;
                let dest = op.value as u8;
                self.db = Some(dest);
                self.ram.clear();
                self.store = None;
                self.high = None;
                if dest == 0x7e || dest & 0x7f < 0x40 {
                    self.invalidate();
                }
            }
            "tsb" | "trb" | "asl" | "lsr" | "ror" | "rol" | "inc" | "dec" => {
                self.ram.clear();
                self.store = None;
                self.high = None;
            }
            _ => {}
        }
        if matches!(op.name, "tdc" | "tsc" | "mvn" | "mvp") {
            self.b = None;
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
        if next.x != index {
            self.x = Unknown;
            self.y = Unknown;
        }
        if self.stack.len() > 32 {
            self.invalidate();
        }
        next
    }
}
