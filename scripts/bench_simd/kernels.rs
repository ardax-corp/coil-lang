//! Standalone driver for the existing runtime-dispatched coil-simd kernels.
use std::hint::black_box;
use std::time::Instant;

fn run(n: usize, reps: usize) {
    let c: Vec<i64> = (0..n).map(|i| (i % 251) as i64).collect();
    let d: Vec<i64> = (0..n).map(|i| ((i * 13 + 19) % 253) as i64).collect();
    let a: Vec<_> = c.iter().map(|&x| x as f64).collect();
    let b: Vec<_> = d.iter().map(|&x| x as f64).collect();
    let e: Vec<_> = c.iter().map(|&x| x as u8).collect();
    let f: Vec<_> = d.iter().map(|&x| x as u8).collect();
    let mut sums = vec![0.0; n];
    let mut products = vec![0; n];
    let mut bits = vec![0; n];
    let expected: i64 = c.iter().zip(&d).map(|(x, y)| x * y).sum();

    for round in 0..10 {
        let start = Instant::now();
        for j in 0..reps {
            coil_simd::zip_add_f64(black_box(&a), &b, &mut sums);
            black_box(sums[j % n]);
        }
        let t1 = Instant::now();
        for j in 0..reps {
            coil_simd::zip_mul_i64(black_box(&c), &d, &mut products);
            black_box(products[j % n]);
        }
        let t2 = Instant::now();
        for j in 0..reps {
            coil_simd::bytes::xor(black_box(&e), &f, &mut bits);
            black_box(bits[j % n]);
        }
        let t3 = Instant::now();
        let mut total = 0.0;
        for _ in 0..reps {
            total = black_box(coil_simd::dot_f64(black_box(&a), &b));
        }
        let t4 = Instant::now();
        assert_eq!(total, expected as f64);
        for i in 0..n {
            assert_eq!(sums[i], a[i] + b[i]);
            assert_eq!(products[i], c[i] * d[i]);
            assert_eq!(bits[i], e[i] ^ f[i]);
        }
        if round > 0 {
            for (name, time) in [
                ("add", t1 - start),
                ("mul", t2 - t1),
                ("xor", t3 - t2),
                ("dot", t4 - t3),
            ] {
                println!("rust-{name} {n} {reps} {}", time.as_nanos());
            }
        }
    }
}

fn chains() {
    let steps = 4 * 262144;
    for round in 0..10 {
        let mut values = [0.0; 8];
        let mut tmp = [0.0; 8];
        let x = black_box(1.0);
        let delta = std::array::from_fn(|i| x + i as f64);
        let start = Instant::now();
        for _ in 0..steps / 2 {
            coil_simd::lanes::add_f64(&values, &delta, &mut tmp);
            coil_simd::lanes::add_f64(&tmp, &delta, &mut values);
        }
        let total = black_box(values.iter().sum::<f64>());
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(total, (steps * 36) as f64);
        if round > 0 {
            println!("rust-chain 8 {steps} {elapsed}");
        }
    }
}

fn main() {
    chains();
    eprintln!("coil-simd dispatch: {:?}", coil_simd::detect());
    // Lengthen short samples to reduce sensitivity to timer noise.
    run(256, 64 * 4096);
    run(8192, 64 * 128);
    run(262147, 64 * 4);
}
