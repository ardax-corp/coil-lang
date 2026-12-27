//! An instance of a module, and the loop that runs it.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use crate::code::{Code, FC, Op, SIMD, own};
use crate::memory::{Image, Memory};
use crate::module::{Module, NO_FUNC, PAGE, Ty};

/// Why a call ended early. The instance's memory is then as the program left
/// it: go back to a [`Saved`] state to use it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trap {
    Unreachable,
    /// An access past the memory's end.
    Memory,
    DivideByZero,
    Overflow,
    /// An indirect call of no function, or of one of another type.
    Indirect,
    /// Calls are too deep.
    Stack,
    /// The fuel ran out ([`Instance::fuel`]).
    Fuel,
    /// The memory may not grow to what the program asked for
    /// ([`Instance::max_bytes`]).
    Limit,
    /// The host ended it: a WASI `proc_exit` with this status.
    Exit(i32),
    /// The host ended it, and says why.
    Host(String),
    /// The module cannot run here.
    Invalid(String),
}

/// What [`Host::enter`] says of a function about to run.
pub enum Enter {
    /// Run it.
    Go,
    /// Do not: its result is this word.
    Return(u64),
}

/// What a module calls, and who is asked before its hooked functions.
pub trait Host {
    /// Import `index` ([`Module::imports`]), with its arguments' words.
    fn call(&mut self, memory: &mut Memory, index: u32, args: &[u64]) -> Result<u64, Trap>;

    /// Hooked function `hook` ([`crate::Watch::hook`]) is about to run.
    fn enter(&mut self, memory: &mut Memory, hook: u32, args: &[u64]) -> Result<Enter, Trap> {
        let _ = (memory, hook, args);
        Ok(Enter::Go)
    }
}

/// An instance's state between two calls.
#[derive(Clone)]
pub struct Saved {
    memory: Image,
    globals: Vec<u64>,
    table: Vec<u32>,
}

pub struct Instance {
    module: Arc<Module>,
    pub memory: Memory,
    globals: Vec<u64>,
    table: Vec<u32>,
    stack: Vec<u64>,
    frames: Vec<Frame>,
    /// What calls and loops of the functions that count may still take.
    pub fuel: u64,
    /// When the fuel runs out before this time, there is as much again.
    pub until: Option<(Instant, u64)>,
    /// The most bytes the memory may grow to.
    pub max_bytes: usize,
}

#[derive(Clone, Copy)]
struct Frame {
    code: *const Code,
    pc: usize,
    /// Its first word in the stack.
    at: usize,
}

/// The words of the stack: 32 MiB, of which the system gives what is used.
const STACK_WORDS: usize = 4 << 20;
/// The words of the stack to each call it has room for: below what a compiled
/// program's budget takes for its smallest frame (40 bytes), so that a deep
/// recursion ends at the budget's check, with a report.
const FRAME_WORDS: usize = 4;

/// A type as a frame word.
trait Word: Copy {
    fn read(w: u64) -> Self;
    fn word(self) -> u64;
}

macro_rules! word {
    ($($t:ty: $r:expr, $w:expr;)*) => { $(impl Word for $t {
        #[inline(always)]
        fn read(w: u64) -> Self { $r(w) }
        #[inline(always)]
        fn word(self) -> u64 { $w(self) }
    })* };
}

word! {
    u32: |w| w as u32, u64::from;
    i32: |w| w as i32, |v| v as u32 as u64;
    u64: |w| w, |v| v;
    i64: |w| w as i64, |v| v as u64;
    f32: |w| f32::from_bits(w as u32), |v: f32| u64::from(v.to_bits());
    f64: f64::from_bits, f64::to_bits;
    bool: |w| w as u32 != 0, u64::from;
}

impl Instance {
    /// An instance whose memory has room for `room` bytes: it moves when it
    /// grows past them.
    pub fn new(module: Arc<Module>, room: usize) -> Result<Self, String> {
        Self::with_stack(module, room, STACK_WORDS)
    }

    /// As [`Self::new`], with a stack of `words` words.
    pub fn with_stack(module: Arc<Module>, room: usize, words: usize) -> Result<Self, String> {
        Ok(Self {
            memory: module.memory(room)?,
            globals: module.globals.iter().map(|g| g.1).collect(),
            table: module.table.clone(),
            stack: vec![0; words],
            frames: Vec::new(),
            fuel: u64::MAX,
            until: None,
            max_bytes: module.max_pages.saturating_mul(PAGE),
            module,
        })
    }

    pub fn module(&self) -> &Arc<Module> {
        &self.module
    }

    /// Its state now. Nothing in `hole` of its memory was ever written: the
    /// part of a heap that is not used yet.
    pub fn save(&self, hole: Range<usize>) -> Saved {
        Saved { memory: self.memory.image(hole), globals: self.globals.clone(), table: self.table.clone() }
    }

    /// Go back to the state `s` was saved in; nothing in `hole` was written
    /// until now.
    pub fn restore(&mut self, s: &Saved, hole: Range<usize>) {
        self.memory.go_back(&s.memory, hole);
        self.globals.clone_from(&s.globals);
        self.table.clone_from(&s.table);
    }

    /// Make its globals those of `s`: after a trap, to look at what is there.
    pub fn restore_globals(&mut self, s: &Saved) {
        self.globals.clone_from(&s.globals);
    }

    /// The function at `i` of the table.
    pub fn table(&self, i: u32) -> Option<u32> {
        self.table.get(i as usize).copied().filter(|f| *f != NO_FUNC)
    }

    /// Call function `f` with its arguments' words. Its first result, if it
    /// has one.
    pub fn call(&mut self, host: &mut dyn Host, f: u32, args: &[u64]) -> Result<u64, Trap> {
        let ty = self.module.func_ty(f).map_err(Trap::Invalid)?;
        let ty = &self.module.types[ty as usize];
        if ty.params.len() != args.len() || ty.params.contains(&Ty::V128) {
            return Err(Trap::Invalid("a call with other arguments than the function's".to_string()));
        }
        self.frames.clear();
        self.stack[..args.len()].copy_from_slice(args);
        if (f as usize) < self.module.imports.len() {
            return host.call(&mut self.memory, f, args);
        }
        self.run(host, f)?;
        Ok(self.stack[0])
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, host: &mut dyn Host, f: u32) -> Result<(), Trap> {
        let module = Arc::clone(&self.module);
        let imports = module.imports.len();
        // The frame's first word, its code, and the next instruction.
        let (mut at, mut pc): (usize, usize);
        let mut code: *const Code;
        let mut ops: *const Op;
        let mut fp: *mut u64;
        let mut mem = self.memory.as_mut_ptr();
        let mut len = self.memory.len() as u64;

        // SAFETY (of the frame and code accesses below): `code::translate`
        // checked each local, and counted the words of the frame, which
        // `enter!` checks the stack has; jumps go to instructions of the
        // same function, whose last one leaves it. Code lives as long as
        // the module.
        macro_rules! r {
            ($i:expr) => {{
                let i = $i as usize;
                #[allow(unused_unsafe)]
                unsafe { *fp.add(i) }
            }};
        }
        macro_rules! w {
            ($i:expr, $v:expr) => {{
                let v = $v;
                unsafe { *fp.add($i as usize) = v }
            }};
        }
        macro_rules! enter {
            ($f:expr, $base:expr) => {{
                let new = match module.code($f as usize - imports) {
                    Ok(c) => c,
                    Err(why) => return Err(Trap::Invalid(why.to_string())),
                };
                let base: usize = $base;
                if base + new.words as usize > self.stack.len() || self.frames.len() > self.stack.len() / FRAME_WORDS {
                    return Err(Trap::Stack);
                }
                at = base;
                fp = unsafe { self.stack.as_mut_ptr().add(at) };
                unsafe { std::ptr::write_bytes(fp.add(new.params as usize), 0, new.locals as usize) };
                code = new;
                ops = new.ops.as_ptr();
                pc = 0;
            }};
        }
        macro_rules! refresh {
            () => {{
                mem = self.memory.as_mut_ptr();
                len = self.memory.len() as u64;
            }};
        }
        macro_rules! leave {
            () => {{
                let Some(f) = self.frames.pop() else { return Ok(()) };
                code = f.code;
                ops = unsafe { (*code).ops.as_ptr() };
                pc = f.pc;
                at = f.at;
                fp = unsafe { self.stack.as_mut_ptr().add(at) };
            }};
        }
        macro_rules! next {
            () => { unsafe { *ops.add(pc) } };
        }
        // The address of `n` bytes at word `a` and offset `o`.
        macro_rules! place {
            ($a:expr, $o:expr, $n:expr) => {{
                let p = u64::from(r!($a) as u32) + u64::from($o);
                if p + $n > len {
                    return Err(Trap::Memory);
                }
                unsafe { mem.add(p as usize) }
            }};
        }
        macro_rules! lanes {
            ($t:ty, $i:expr) => {
                [<$t>::read(r!($i)), <$t>::read(r!($i + 1))]
            };
        }
        macro_rules! lanes_w {
            ($d:expr, $v:expr) => {{
                let [x, y] = $v;
                w!($d, x.word());
                w!($d + 1, y.word());
            }};
        }
        // The WebAssembly instructions, each by its opcode: with two operand
        // words, with a constant on the right, and for a comparison the
        // branches on it and on its opposite, with each.
        macro_rules! interpret {
            (
                $op:ident;
                cmp { $([$c:literal $ci:literal $cb:literal $cbi:literal $cn:literal $cni:literal] $ct:ty: $ca:ident $cr:ident => $ce:expr;)* }
                fcmp { $([$g:literal $gb:literal $gn:literal] $gt:ty: $ga:ident $gr:ident => $ge:expr;)* }
                bin { $([$b:literal $bi:literal] $bt:ty: $ba:ident $br:ident => $be:expr;)* }
                fbin { $([$h:literal] $ht:ty: $ha:ident $hr:ident => $he:expr;)* }
                un { $([$u:literal] $ut:ty: $ua:ident => $ue:expr;)* }
                load { $([$l:literal] $lt:ty => $lo:ty;)* }
                store { $([$s:literal] $st:ty;)* }
                lanes { $([$v:literal] $vt:ty: $va:ident $vr:ident => $ve:expr;)* }
                rest { $($rest:tt)* }
            ) => {
                match $op.code {
                    $($c => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read(r!($op.b))); w!($op.d, u64::from($ce)) }
                    $ci => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read($op.b as i32 as i64 as u64)); w!($op.d, u64::from($ce)) }
                    $cb => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read(r!($op.b))); if $ce { pc = $op.d as usize } }
                    $cbi => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read($op.b as i32 as i64 as u64)); if $ce { pc = $op.d as usize } }
                    $cn => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read(r!($op.b))); if !$ce { pc = $op.d as usize } }
                    $cni => { let ($ca, $cr) = (<$ct>::read(r!($op.a)), <$ct>::read($op.b as i32 as i64 as u64)); if !$ce { pc = $op.d as usize } })*
                    $($g => { let ($ga, $gr) = (<$gt>::read(r!($op.a)), <$gt>::read(r!($op.b))); w!($op.d, u64::from($ge)) }
                    $gb => { let ($ga, $gr) = (<$gt>::read(r!($op.a)), <$gt>::read(r!($op.b))); if $ge { pc = $op.d as usize } }
                    $gn => { let ($ga, $gr) = (<$gt>::read(r!($op.a)), <$gt>::read(r!($op.b))); let holds = $ge; if !holds { pc = $op.d as usize } })*
                    $($b => { let ($ba, $br) = (<$bt>::read(r!($op.a)), <$bt>::read(r!($op.b))); w!($op.d, $be.word()) }
                    $bi => { let ($ba, $br) = (<$bt>::read(r!($op.a)), <$bt>::read($op.b as i32 as i64 as u64)); w!($op.d, $be.word()) })*
                    $($h => { let ($ha, $hr) = (<$ht>::read(r!($op.a)), <$ht>::read(r!($op.b))); w!($op.d, $he.word()) })*
                    $($u => { let $ua = <$ut>::read(r!($op.a)); w!($op.d, $ue.word()) })*
                    $($l => { let p = place!($op.a, $op.b, size_of::<$lt>() as u64); w!($op.d, <$lo>::from(unsafe { p.cast::<$lt>().read_unaligned() }).word()) })*
                    $($s => { let p = place!($op.a, $op.b, size_of::<$st>() as u64); unsafe { p.cast::<$st>().write_unaligned(r!($op.d) as $st) } })*
                    $($v => {
                        let (x, y) = (lanes!($vt, $op.a), lanes!($vt, $op.b));
                        let one = |$va: $vt, $vr: $vt| $ve;
                        lanes_w!($op.d, [one(x[0], y[0]), one(x[1], y[1])]);
                    })*
                    $($rest)*
                }
            };
        }
        let mask = |b: bool| if b { u64::MAX } else { 0 };

        enter!(f, 0);
        loop {
            // SAFETY: see above.
            let op = unsafe { *ops.add(pc) };
            pc += 1;
            interpret! {
                op;
                cmp {
                    [0x46 0x146 0x246 0x346 0x446 0x546] u32: a b => a == b;
                    [0x47 0x147 0x247 0x347 0x447 0x547] u32: a b => a != b;
                    [0x48 0x148 0x248 0x348 0x448 0x548] i32: a b => a < b;
                    [0x49 0x149 0x249 0x349 0x449 0x549] u32: a b => a < b;
                    [0x4a 0x14a 0x24a 0x34a 0x44a 0x54a] i32: a b => a > b;
                    [0x4b 0x14b 0x24b 0x34b 0x44b 0x54b] u32: a b => a > b;
                    [0x4c 0x14c 0x24c 0x34c 0x44c 0x54c] i32: a b => a <= b;
                    [0x4d 0x14d 0x24d 0x34d 0x44d 0x54d] u32: a b => a <= b;
                    [0x4e 0x14e 0x24e 0x34e 0x44e 0x54e] i32: a b => a >= b;
                    [0x4f 0x14f 0x24f 0x34f 0x44f 0x54f] u32: a b => a >= b;
                    [0x51 0x151 0x251 0x351 0x451 0x551] u64: a b => a == b;
                    [0x52 0x152 0x252 0x352 0x452 0x552] u64: a b => a != b;
                    [0x53 0x153 0x253 0x353 0x453 0x553] i64: a b => a < b;
                    [0x54 0x154 0x254 0x354 0x454 0x554] u64: a b => a < b;
                    [0x55 0x155 0x255 0x355 0x455 0x555] i64: a b => a > b;
                    [0x56 0x156 0x256 0x356 0x456 0x556] u64: a b => a > b;
                    [0x57 0x157 0x257 0x357 0x457 0x557] i64: a b => a <= b;
                    [0x58 0x158 0x258 0x358 0x458 0x558] u64: a b => a <= b;
                    [0x59 0x159 0x259 0x359 0x459 0x559] i64: a b => a >= b;
                    [0x5a 0x15a 0x25a 0x35a 0x45a 0x55a] u64: a b => a >= b;
                }
                fcmp {
                    [0x5b 0x25b 0x45b] f32: a b => a == b;
                    [0x5c 0x25c 0x45c] f32: a b => a != b;
                    [0x5d 0x25d 0x45d] f32: a b => a < b;
                    [0x5e 0x25e 0x45e] f32: a b => a > b;
                    [0x5f 0x25f 0x45f] f32: a b => a <= b;
                    [0x60 0x260 0x460] f32: a b => a >= b;
                    [0x61 0x261 0x461] f64: a b => a == b;
                    [0x62 0x262 0x462] f64: a b => a != b;
                    [0x63 0x263 0x463] f64: a b => a < b;
                    [0x64 0x264 0x464] f64: a b => a > b;
                    [0x65 0x265 0x465] f64: a b => a <= b;
                    [0x66 0x266 0x466] f64: a b => a >= b;
                }
                bin {
                    [0x6a 0x16a] u32: a b => a.wrapping_add(b);
                    [0x6b 0x16b] u32: a b => a.wrapping_sub(b);
                    [0x6c 0x16c] u32: a b => a.wrapping_mul(b);
                    [0x6d 0x16d] i32: a b => { if b == 0 { return Err(Trap::DivideByZero) } a.checked_div(b).ok_or(Trap::Overflow)? };
                    [0x6e 0x16e] u32: a b => a.checked_div(b).ok_or(Trap::DivideByZero)?;
                    [0x6f 0x16f] i32: a b => { if b == 0 { return Err(Trap::DivideByZero) } a.wrapping_rem(b) };
                    [0x70 0x170] u32: a b => a.checked_rem(b).ok_or(Trap::DivideByZero)?;
                    [0x71 0x171] u32: a b => a & b;
                    [0x72 0x172] u32: a b => a | b;
                    [0x73 0x173] u32: a b => a ^ b;
                    [0x74 0x174] u32: a b => a.wrapping_shl(b);
                    [0x75 0x175] i32: a b => a.wrapping_shr(b as u32);
                    [0x76 0x176] u32: a b => a.wrapping_shr(b);
                    [0x77 0x177] u32: a b => a.rotate_left(b & 31);
                    [0x78 0x178] u32: a b => a.rotate_right(b & 31);
                    [0x7c 0x17c] u64: a b => a.wrapping_add(b);
                    [0x7d 0x17d] u64: a b => a.wrapping_sub(b);
                    [0x7e 0x17e] u64: a b => a.wrapping_mul(b);
                    [0x7f 0x17f] i64: a b => { if b == 0 { return Err(Trap::DivideByZero) } a.checked_div(b).ok_or(Trap::Overflow)? };
                    [0x80 0x180] u64: a b => a.checked_div(b).ok_or(Trap::DivideByZero)?;
                    [0x81 0x181] i64: a b => { if b == 0 { return Err(Trap::DivideByZero) } a.wrapping_rem(b) };
                    [0x82 0x182] u64: a b => a.checked_rem(b).ok_or(Trap::DivideByZero)?;
                    [0x83 0x183] u64: a b => a & b;
                    [0x84 0x184] u64: a b => a | b;
                    [0x85 0x185] u64: a b => a ^ b;
                    [0x86 0x186] u64: a b => a.wrapping_shl(b as u32);
                    [0x87 0x187] i64: a b => a.wrapping_shr(b as u32);
                    [0x88 0x188] u64: a b => a.wrapping_shr(b as u32);
                    [0x89 0x189] u64: a b => a.rotate_left(b as u32 & 63);
                    [0x8a 0x18a] u64: a b => a.rotate_right(b as u32 & 63);
                }
                fbin {
                    [0x92] f32: a b => a + b;
                    [0x93] f32: a b => a - b;
                    [0x94] f32: a b => a * b;
                    [0x95] f32: a b => a / b;
                    [0x96] f32: a b => least(f64::from(a), f64::from(b)) as f32;
                    [0x97] f32: a b => -least(-f64::from(a), -f64::from(b)) as f32;
                    [0x98] f32: a b => a.copysign(b);
                    [0xa0] f64: a b => a + b;
                    [0xa1] f64: a b => a - b;
                    [0xa2] f64: a b => a * b;
                    [0xa3] f64: a b => a / b;
                    [0xa4] f64: a b => least(a, b);
                    [0xa5] f64: a b => -least(-a, -b);
                    [0xa6] f64: a b => a.copysign(b);
                }
                un {
                    [0x67] u32: a => a.leading_zeros();
                    [0x68] u32: a => a.trailing_zeros();
                    [0x69] u32: a => a.count_ones();
                    [0x79] u64: a => a.leading_zeros();
                    [0x7a] u64: a => a.trailing_zeros();
                    [0x7b] u64: a => a.count_ones();
                    [0x8b] u32: a => a & !(1 << 31);
                    [0x8c] u32: a => a ^ 1 << 31;
                    [0x8d] f32: a => a.ceil();
                    [0x8e] f32: a => a.floor();
                    [0x8f] f32: a => a.trunc();
                    [0x90] f32: a => a.round_ties_even();
                    [0x91] f32: a => a.sqrt();
                    [0x99] u64: a => a & !(1 << 63);
                    [0x9a] u64: a => a ^ 1 << 63;
                    [0x9b] f64: a => a.ceil();
                    [0x9c] f64: a => a.floor();
                    [0x9d] f64: a => a.trunc();
                    [0x9e] f64: a => a.round_ties_even();
                    [0x9f] f64: a => a.sqrt();
                    [0xa8] f32: a => { fits(a.into(), -2147483649.0, 2147483648.0)?; a as i32 };
                    [0xa9] f32: a => { fits(a.into(), -1.0, 4294967296.0)?; a as u32 };
                    [0xaa] f64: a => { fits(a, -2147483649.0, 2147483648.0)?; a as i32 };
                    [0xab] f64: a => { fits(a, -1.0, 4294967296.0)?; a as u32 };
                    [0xac] i32: a => i64::from(a);
                    [0xad] u32: a => u64::from(a);
                    [0xae] f32: a => { fits(a.into(), BELOW_I64, 9223372036854775808.0)?; a as i64 };
                    [0xaf] f32: a => { fits(a.into(), -1.0, 18446744073709551616.0)?; a as u64 };
                    [0xb0] f64: a => { fits(a, BELOW_I64, 9223372036854775808.0)?; a as i64 };
                    [0xb1] f64: a => { fits(a, -1.0, 18446744073709551616.0)?; a as u64 };
                    [0xb2] i32: a => a as f32;
                    [0xb3] u32: a => a as f32;
                    [0xb4] i64: a => a as f32;
                    [0xb5] u64: a => a as f32;
                    [0xb6] f64: a => a as f32;
                    [0xb7] i32: a => f64::from(a);
                    [0xb8] u32: a => f64::from(a);
                    [0xb9] i64: a => a as f64;
                    [0xba] u64: a => a as f64;
                    [0xbb] f32: a => f64::from(a);
                    [0xc0] u32: a => i32::from(a as i8);
                    [0xc1] u32: a => i32::from(a as i16);
                    [0xc2] u64: a => i64::from(a as i8);
                    [0xc3] u64: a => i64::from(a as i16);
                    [0xc4] u64: a => i64::from(a as i32);
                    [0x2000] f32: a => a as i32;
                    [0x2001] f32: a => a as u32;
                    [0x2002] f64: a => a as i32;
                    [0x2003] f64: a => a as u32;
                    [0x2004] f32: a => a as i64;
                    [0x2005] f32: a => a as u64;
                    [0x2006] f64: a => a as i64;
                    [0x2007] f64: a => a as u64;
                }
                load {
                    [0x28] u32 => u32;
                    [0x29] u64 => u64;
                    [0x2a] u32 => u32;
                    [0x2b] u64 => u64;
                    [0x2c] i8 => i32;
                    [0x2d] u8 => u32;
                    [0x2e] i16 => i32;
                    [0x2f] u16 => u32;
                    [0x30] i8 => i64;
                    [0x31] u8 => u64;
                    [0x32] i16 => i64;
                    [0x33] u16 => u64;
                    [0x34] i32 => i64;
                    [0x35] u32 => u64;
                }
                store {
                    [0x36] u32;
                    [0x37] u64;
                    [0x38] u32;
                    [0x39] u64;
                    [0x3a] u8;
                    [0x3b] u16;
                    [0x3c] u8;
                    [0x3d] u16;
                    [0x3e] u32;
                }
                lanes {
                    [0x1047] f64: a b => mask(a == b);
                    [0x1048] f64: a b => mask(a != b);
                    [0x1049] f64: a b => mask(a < b);
                    [0x104a] f64: a b => mask(a > b);
                    [0x104b] f64: a b => mask(a <= b);
                    [0x104c] f64: a b => mask(a >= b);
                    [0x104e] u64: a b => a & b;
                    [0x104f] u64: a b => a & !b;
                    [0x1050] u64: a b => a | b;
                    [0x1051] u64: a b => a ^ b;
                    [0x10ce] u64: a b => a.wrapping_add(b);
                    [0x10d1] u64: a b => a.wrapping_sub(b);
                    [0x10d5] u64: a b => a.wrapping_mul(b);
                    [0x10d6] u64: a b => mask(a == b);
                    [0x10d7] u64: a b => mask(a != b);
                    [0x10d8] i64: a b => mask(a < b);
                    [0x10d9] i64: a b => mask(a > b);
                    [0x10da] i64: a b => mask(a <= b);
                    [0x10db] i64: a b => mask(a >= b);
                    [0x10f0] f64: a b => a + b;
                    [0x10f1] f64: a b => a - b;
                    [0x10f2] f64: a b => a * b;
                    [0x10f3] f64: a b => a / b;
                    [0x10f4] f64: a b => least(a, b);
                    [0x10f5] f64: a b => -least(-a, -b);
                    [0x10f6] f64: a b => if b < a { b } else { a };
                    [0x10f7] f64: a b => if a < b { b } else { a };
                }
                rest {
                    own::CONST => w!(op.d, op.wide()),
                    own::MOVE => w!(op.d, r!(op.a)),
                    own::MOVE2 => lanes_w!(op.d, lanes!(u64, op.a)),
                    own::JUMP => pc = op.d as usize,
                    own::JUMP_IF => {
                        if r!(op.a) as u32 != 0 {
                            pc = op.d as usize;
                        }
                    }
                    own::JUMP_IFN => {
                        if r!(op.a) as u32 == 0 {
                            pc = op.d as usize;
                        }
                    }
                    own::TABLE => pc += (r!(op.a) as u32).min(op.b) as usize,
                    own::CALL => {
                        self.frames.push(Frame { code, pc, at });
                        enter!(op.d, at + op.a as usize);
                    }
                    own::CALL_HOST => {
                        let ty = &module.types[module.imports[op.d as usize].ty as usize];
                        let from = at + op.a as usize;
                        let v = host.call(&mut self.memory, op.d, &self.stack[from..from + ty.param_words() as usize])?;
                        refresh!();
                        if !ty.results.is_empty() {
                            w!(op.a, v);
                        }
                    }
                    own::CALL_INDIRECT => {
                        let i = r!(op.b) as u32 as usize;
                        let f = self.table.get(i).copied().filter(|f| *f != NO_FUNC).ok_or(Trap::Indirect)?;
                        if module.func_ty(f).ok() != Some(op.d) {
                            return Err(Trap::Indirect);
                        }
                        if (f as usize) < imports {
                            let ty = &module.types[op.d as usize];
                            let from = at + op.a as usize;
                            let v = host.call(&mut self.memory, f, &self.stack[from..from + ty.param_words() as usize])?;
                            refresh!();
                            if !ty.results.is_empty() {
                                w!(op.a, v);
                            }
                        } else {
                            self.frames.push(Frame { code, pc, at });
                            enter!(f, at + op.a as usize);
                        }
                    }
                    own::TAIL => {
                        let from = at + op.a as usize;
                        self.stack.copy_within(from..from + op.b as usize, at);
                        enter!(op.d, at);
                    }
                    own::RETURN => {
                        for i in 0..op.d {
                            w!(i, r!(op.a + i));
                        }
                        leave!();
                    }
                    own::RETURN1 => {
                        w!(0, r!(op.a));
                        leave!();
                    }
                    own::UNREACHABLE => return Err(Trap::Unreachable),
                    own::SELECT | own::SELECT2 => {
                        let c = next!().a;
                        let c = r!(c) as u32 != 0;
                        pc += 1;
                        let from = if c { op.a } else { op.b };
                        if op.code == own::SELECT {
                            w!(op.d, r!(from));
                        } else {
                            lanes_w!(op.d, lanes!(u64, from));
                        }
                    }
                    own::GLOBAL_GET => w!(op.d, self.globals[op.a as usize]),
                    own::GLOBAL_SET => self.globals[op.d as usize] = r!(op.a),
                    own::FUEL => match self.fuel.checked_sub(1) {
                        Some(left) => self.fuel = left,
                        None => self.fuel = self.until.filter(|(until, _)| Instant::now() < *until).ok_or(Trap::Fuel)?.1,
                    },
                    own::HOOK => {
                        let params = unsafe { (*code).params } as usize;
                        let entered = host.enter(&mut self.memory, op.d, &self.stack[at..at + params])?;
                        refresh!();
                        if let Enter::Return(v) = entered {
                            w!(0, v);
                            leave!();
                        }
                    }
                    0x3f => w!(op.d, len / PAGE as u64),
                    0x40 => {
                        let pages = r!(op.a) as u32 as usize;
                        let was = self.memory.len() / PAGE;
                        let now = was + pages;
                        if now > module.max_pages {
                            w!(op.d, u64::from(u32::MAX));
                        } else if now * PAGE > self.max_bytes && pages != 0 {
                            return Err(Trap::Limit);
                        } else if !self.memory.grow(now * PAGE) {
                            w!(op.d, u64::from(u32::MAX));
                        } else {
                            refresh!();
                            w!(op.d, was as u64);
                        }
                    }
                    // memory.copy, memory.fill
                    0x200a => {
                        let (to, from, n) = (r!(op.a) as u32 as usize, r!(op.b) as u32 as usize, r!(op.d) as u32 as usize);
                        if from + n > self.memory.len() || to + n > self.memory.len() {
                            return Err(Trap::Memory);
                        }
                        self.memory.copy_within(from..from + n, to);
                    }
                    0x200b => {
                        let (to, v, n) = (r!(op.a) as u32 as usize, r!(op.b) as u8, r!(op.d) as u32 as usize);
                        self.memory.get_mut(to..to + n).ok_or(Trap::Memory)?.fill(v);
                    }
                    // v128.load, load64_zero, store
                    0x1000 => {
                        let p = place!(op.a, op.b, 16).cast::<u64>();
                        lanes_w!(op.d, unsafe { [p.read_unaligned(), p.add(1).read_unaligned()] });
                    }
                    0x105d => {
                        let p = place!(op.a, op.b, 8).cast::<u64>();
                        lanes_w!(op.d, [unsafe { p.read_unaligned() }, 0]);
                    }
                    0x100b => {
                        let p = place!(op.a, op.b, 16).cast::<u64>();
                        let [x, y] = lanes!(u64, op.d);
                        unsafe {
                            p.write_unaligned(x);
                            p.add(1).write_unaligned(y);
                        }
                    }
                    // splat, extract_lane, replace_lane
                    0x1012 | 0x1014 => lanes_w!(op.d, [r!(op.a); 2]),
                    0x101d | 0x1021 => w!(op.d, r!(op.a + (op.b & 1))),
                    0x101e | 0x1022 => {
                        let lane = next!().a & 1;
                        pc += 1;
                        let mut v = lanes!(u64, op.a);
                        v[lane as usize] = r!(op.b);
                        lanes_w!(op.d, v);
                    }
                    // any_true, all_true, bitmask
                    0x1053 => w!(op.d, u64::from(lanes!(u64, op.a) != [0; 2])),
                    0x10c3 => w!(op.d, u64::from(!lanes!(u64, op.a).contains(&0))),
                    0x10c4 => {
                        let [x, y] = lanes!(u64, op.a);
                        w!(op.d, x >> 63 | (y >> 63) << 1);
                    }
                    0x104d => lanes_w!(op.d, lanes!(u64, op.a).map(|x| !x)),
                    0x10c0 => lanes_w!(op.d, lanes!(i64, op.a).map(i64::wrapping_abs)),
                    0x10c1 => lanes_w!(op.d, lanes!(i64, op.a).map(i64::wrapping_neg)),
                    0x10ec => lanes_w!(op.d, lanes!(u64, op.a).map(|x| x & !(1 << 63))),
                    0x10ed => lanes_w!(op.d, lanes!(u64, op.a).map(|x| x ^ 1 << 63)),
                    0x10ef => lanes_w!(op.d, lanes!(f64, op.a).map(f64::sqrt)),
                    // Shifts take their count as an `i32`.
                    0x10cb => lanes_w!(op.d, lanes!(u64, op.a).map(|x| x.wrapping_shl(r!(op.b) as u32))),
                    0x10cc => lanes_w!(op.d, lanes!(i64, op.a).map(|x| x.wrapping_shr(r!(op.b) as u32))),
                    0x10cd => lanes_w!(op.d, lanes!(u64, op.a).map(|x| x.wrapping_shr(r!(op.b) as u32))),
                    // f32x4.demote_f64x2_zero, f64x2.promote_low_f32x4
                    0x105e => {
                        let [x, y] = lanes!(f64, op.a);
                        lanes_w!(op.d, [(x as f32).word() | (y as f32).word() << 32, 0]);
                    }
                    0x105f => {
                        let v = r!(op.a);
                        lanes_w!(op.d, [f64::from(f32::read(v)), f64::from(f32::read(v >> 32))]);
                    }
                    // bitselect
                    0x1052 => {
                        let c = next!().a;
                        let c = lanes!(u64, c);
                        pc += 1;
                        let (x, y) = (lanes!(u64, op.a), lanes!(u64, op.b));
                        lanes_w!(op.d, [x[0] & c[0] | y[0] & !c[0], x[1] & c[1] | y[1] & !c[1]]);
                    }
                    code => return Err(Trap::Invalid(format!("instruction {code:#x}"))),
                }
            }
        }
    }
}

const BELOW_I64: f64 = -9223372036854777856.0;

/// Whether `v` truncates to an integer between the two, exclusive.
fn fits(v: f64, low: f64, high: f64) -> Result<(), Trap> {
    if v > low && v < high { Ok(()) } else { Err(Trap::Overflow) }
}

/// WebAssembly's `min`: a NaN if either is, and -0 below 0.
fn least(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == b {
        f64::from_bits(a.to_bits() | b.to_bits())
    } else if a < b {
        a
    } else {
        b
    }
}

const _: () = assert!(SIMD == 0x1000 && FC == 0x2000);
