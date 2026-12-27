//! The engine on small modules written by hand. What `coil-wasm` makes of
//! the test corpus runs on it in `scripts/wasm_codegen_parity.py --host`.

use std::sync::Arc;

use coil_wasm_interp::{Enter, Host, Instance, Memory, Module, Trap, Watch};

const I64: u8 = 0x7e;

fn section(id: u8, items: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = std::iter::once(items.len() as u8).chain(items.iter().flatten().copied()).collect();
    assert!(body.len() < 128);
    [vec![id, body.len() as u8], body].concat()
}

/// A module with one page of memory (at most 4), an import `env.host`, and
/// `funcs`: each of `params` i64s, `locals` more, and one result. The first
/// has index 1.
fn module(funcs: &[(u8, u8, &[u8])]) -> Module {
    let ty = |n: u8| [vec![0x60, n], vec![I64; n as usize], vec![1, I64]].concat();
    let types: Vec<Vec<u8>> = (0..4).map(ty).collect();
    let bodies: Vec<Vec<u8>> = funcs
        .iter()
        .map(|(_, locals, code)| {
            let b = [&[1, *locals, I64][..], code, &[0x0b]].concat();
            [vec![b.len() as u8], b].concat()
        })
        .collect();
    let bytes = [
        b"\0asm\x01\0\0\0".to_vec(),
        section(1, &types),
        section(2, &[b"\x03env\x04host\x00\x01".to_vec()]),
        section(3, &funcs.iter().map(|f| vec![f.0]).collect::<Vec<_>>()),
        section(5, &[vec![1, 1, 4]]),
        section(10, &bodies),
    ]
    .concat();
    Module::read(bytes).unwrap()
}

/// Doubles its argument, and answers 7 for a hooked function given 0.
struct Doubles;

impl Host for Doubles {
    fn call(&mut self, _: &mut Memory, _: u32, args: &[u64]) -> Result<u64, Trap> {
        Ok(args[0] * 2)
    }

    fn enter(&mut self, _: &mut Memory, hook: u32, args: &[u64]) -> Result<Enter, Trap> {
        assert_eq!(hook, 3);
        Ok(if args[0] == 0 { Enter::Return(7) } else { Enter::Go })
    }
}

fn run(m: Module, f: u32, args: &[u64]) -> Result<u64, Trap> {
    Instance::new(Arc::new(m), 1 << 20).unwrap().call(&mut Doubles, f, args)
}

/// `s = 0; while (n != 0) { s += n; n -= 1 }; s`
const SUM: (u8, u8, &[u8]) =
    (1, 1, &[0x03, 0x40, 0x20, 1, 0x20, 0, 0x7c, 0x21, 1, 0x20, 0, 0x42, 1, 0x7d, 0x22, 0, 0x42, 0, 0x52, 0x0d, 0, 0x0b, 0x20, 1]);
/// `host(a) + b`
const HOST: (u8, u8, &[u8]) = (2, 0, &[0x20, 0, 0x10, 0, 0x20, 1, 0x7c]);
/// `a / b`, signed
const DIV: (u8, u8, &[u8]) = (2, 0, &[0x20, 0, 0x20, 1, 0x7f]);
/// `mem[a] += 1; mem[a]`
const BUMP: (u8, u8, &[u8]) =
    (1, 0, &[0x20, 0, 0xa7, 0x20, 0, 0xa7, 0x29, 3, 0, 0x42, 1, 0x7c, 0x37, 3, 0, 0x20, 0, 0xa7, 0x29, 3, 0]);
/// `memory.grow(a)`
const GROW: (u8, u8, &[u8]) = (1, 0, &[0x20, 0, 0xa7, 0x40, 0, 0xac]);
/// Calls itself for ever.
const DEEP: (u8, u8, &[u8]) = (1, 0, &[0x20, 0, 0x10, 1]);

#[test]
fn a_loop_and_a_call_out_compute() {
    assert_eq!(run(module(&[SUM]), 1, &[1000]), Ok(500_500));
    assert_eq!(run(module(&[HOST]), 1, &[20, 2]), Ok(42));
}

#[test]
fn what_wasm_traps_on_traps() {
    assert_eq!(run(module(&[DIV]), 1, &[(-9i64) as u64, 2]), Ok((-4i64) as u64));
    assert_eq!(run(module(&[DIV]), 1, &[1, 0]), Err(Trap::DivideByZero));
    assert_eq!(run(module(&[DIV]), 1, &[1 << 63, u64::MAX]), Err(Trap::Overflow));
    assert_eq!(run(module(&[BUMP]), 1, &[65528]), Ok(1));
    assert_eq!(run(module(&[BUMP]), 1, &[65529]), Err(Trap::Memory));
    assert_eq!(run(module(&[BUMP]), 1, &[0xffff_ffff]), Err(Trap::Memory));
    assert_eq!(run(module(&[DEEP]), 1, &[1]), Err(Trap::Stack));
}

/// Only a watched function takes fuel: its call and each turn of a loop.
#[test]
fn fuel_stops_a_loop() {
    let mut m = module(&[SUM]);
    m.watch(1, Watch { counts: true, hook: None });
    let mut i = Instance::new(Arc::new(m), 1 << 20).unwrap();
    i.fuel = 100;
    assert_eq!(i.call(&mut Doubles, 1, &[1_000_000]), Err(Trap::Fuel));
    i.fuel = 100;
    assert_eq!(i.call(&mut Doubles, 1, &[10]), Ok(55));
    assert!(i.fuel < 100 && i.fuel > 80, "{} left", i.fuel);
}

#[test]
fn the_host_answers_for_a_hooked_function() {
    let mut m = module(&[SUM]);
    m.watch(1, Watch { counts: false, hook: Some(3) });
    let mut i = Instance::new(Arc::new(m), 1 << 20).unwrap();
    assert_eq!(i.call(&mut Doubles, 1, &[4]), Ok(10));
    assert_eq!(i.call(&mut Doubles, 1, &[0]), Ok(7));
}

#[test]
fn memory_grows_to_its_limits() {
    let mut i = Instance::new(Arc::new(module(&[GROW])), 1 << 20).unwrap();
    assert_eq!(i.call(&mut Doubles, 1, &[1]), Ok(1));
    // Past the module's own most: -1.
    assert_eq!(i.call(&mut Doubles, 1, &[9]), Ok(u64::MAX));
    // Past what the host lets it have: the end.
    i.max_bytes = 2 * 65536;
    assert_eq!(i.call(&mut Doubles, 1, &[1]), Err(Trap::Limit));
}

/// A state comes back as it was saved, also after the memory grew.
#[test]
fn an_instance_goes_back_to_a_saved_state() {
    let mut i = Instance::new(Arc::new(module(&[BUMP, GROW])), 1 << 20).unwrap();
    assert_eq!(i.call(&mut Doubles, 1, &[8]), Ok(1));
    let hole = 1024..60000;
    let saved = i.save(hole.clone());
    assert_eq!(i.call(&mut Doubles, 1, &[8]), Ok(2));
    assert_eq!(i.call(&mut Doubles, 1, &[1024]), Ok(1));
    assert_eq!(i.call(&mut Doubles, 2, &[1]), Ok(1));
    i.restore(&saved, 1032..60000);
    assert_eq!(i.call(&mut Doubles, 1, &[1024]), Ok(1));
    assert_eq!(i.call(&mut Doubles, 1, &[8]), Ok(2));
    assert_eq!(i.call(&mut Doubles, 2, &[0]), Ok(1));
}
