//! The Rust half of `tools/oracle.py`: the same calls on the same pseudo-random operands as its C++ half, one line each.

use mysys::MyDecimal;
use mysys::decimal::*;
use mysys::dtoa::*;
use mysys::my_strtoll10::my_strtoll10;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn number(&mut self) -> Vec<u8> {
        let mut s = Vec::new();
        if self.below(3) == 0 {
            s.push(b'-');
        }
        let kind = self.below(4);
        let (max_intg, max_frac) = [(12, 6), (45, 32), (85, 45), (3, 80)][kind as usize];
        let digits = |r: &mut Rng, n: u64, s: &mut Vec<u8>| {
            let style = r.below(4);
            for _ in 0..n {
                let d = match style {
                    0 => [0, 9][r.below(2) as usize],
                    1 if r.below(4) != 0 => 0,
                    _ => r.below(10),
                };
                s.push(b'0' + d as u8);
            }
        };
        let n = self.below(max_intg);
        digits(self, n, &mut s);
        if self.below(4) != 0 {
            s.push(b'.');
            let n = self.below(max_frac);
            digits(self, n, &mut s);
        }
        if self.below(6) == 0 {
            s.extend(format!("e{}", self.below(120) as i64 - 60).bytes());
        }
        s
    }
}

fn show(err: i32, d: &MyDecimal) {
    print!(" {err}:{d}:{}:{}", d.intg, d.frac);
}

fn main() {
    let mut r = Rng(88172645463325252);
    let n: u32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(1000);
    for _ in 0..n {
        let (sa, sb) = (r.number(), r.number());
        print!("{} {}", String::from_utf8_lossy(&sa), String::from_utf8_lossy(&sb));
        let (mut a, mut b, mut c) = (MyDecimal::ZERO, MyDecimal::ZERO, MyDecimal::ZERO);
        let (e, end) = string2decimal(&sa, &mut a);
        show(e, &a);
        print!(" {end}");
        string2decimal(&sb, &mut b);
        show(decimal_add(&a, &b, &mut c), &c);
        show(decimal_sub(&a, &b, &mut c), &c);
        let e = decimal_mul(&a, &b, &mut c);
        show(e, &c);
        c = MyDecimal::ZERO;
        show(decimal_div(&a, &b, &mut c, r.below(31) as i32), &c);
        c = MyDecimal::ZERO;
        show(decimal_mod(&a, &b, &mut c), &c);
        print!(" {}", decimal_cmp(&a, &b) as i32);
        let scale = r.below(60) as i32 - 25;
        for mode in [
            DecimalRoundMode::Truncate,
            DecimalRoundMode::HalfEven,
            DecimalRoundMode::HalfUp,
        ] {
            show(decimal_round(&a, &mut c, scale, mode), &c);
            c = a;
            show(decimal_round_in_place(&mut c, scale, mode), &c);
        }
        show(decimal_round(&a, &mut c, 0, DecimalRoundMode::Ceiling), &c);
        show(decimal_round(&a, &mut c, 0, DecimalRoundMode::Floor), &c);
        c = a;
        show(decimal_shift(&mut c, r.below(100) as i32 - 50), &c);
        let (e, x) = decimal2longlong(&a);
        print!(" {e}:{x}");
        let (e, x) = decimal2ulonglong(&a);
        print!(" {e}:{x}");
        let (e, x) = decimal2lldiv_t(&a);
        print!(" {e}:{}:{} {}", x.quot, x.rem, decimal_actual_fraction(&a));
        let frac = r.below(31) as i32;
        let prec = (frac + r.below(36) as i32).max(1);
        let mut bin = [0u8; 40];
        let e = decimal2bin(&a, &mut bin, prec, frac);
        let size = decimal_bin_size(prec, frac) as usize;
        print!(" {e}:");
        bin[..size].iter().for_each(|b| print!("{b:02x}"));
        show(bin2decimal(&bin, &mut c, prec, frac, false), &c);
        show(bin2decimal(&bin, &mut c, prec, frac, true), &c);
        let mut buf = [0u8; 400];
        let (e, len) = decimal2string(&a, &mut buf[..3 + r.below(40) as usize], 0, 0);
        print!(" {e}:{}", String::from_utf8_lossy(&buf[..len]));

        // Doubles: any bits, decimal fractions, powers of two, small numbers.
        let x = match r.below(5) {
            0 | 1 => f64::from_bits(r.next()),
            2 => r.below(1000000) as f64 / TENTH[r.below(7) as usize],
            3 => f64::from_bits(r.below(2047) << 52),
            _ => f64::from_bits(r.next() >> (12 + r.below(50))),
        };
        print!(" |{:016x}", x.to_bits());
        let put = |(len, err): (usize, bool), buf: &[u8]| {
            print!(
                " {}{}",
                String::from_utf8_lossy(&buf[..len]),
                if err { "!" } else { "" }
            );
        };
        let width = 1 + r.below(30) as usize;
        for (arg, width) in [
            (GcvtArg::Double, FLOATING_POINT_BUFFER - 1),
            (GcvtArg::Double, 17),
            (GcvtArg::Double, width),
            (GcvtArg::Float, 12),
        ] {
            let l = my_gcvt(x, arg, width, &mut buf);
            put(l, &buf);
        }
        let l = my_fcvt(x, r.below(31) as i32, &mut buf);
        put(l, &buf);
        let l = my_fcvt_compact(x, &mut buf);
        put(l, &buf);
        let mut text = r.number();
        if r.below(3) == 0 {
            text.extend(format!("E{}", r.below(720) as i64 - 360).bytes());
        }
        let d = my_strtod(&text);
        print!(
            " {} {:016x}:{}:{}",
            String::from_utf8_lossy(&text),
            d.value.to_bits(),
            d.end,
            d.overflow as i32
        );
        let i = my_strtoll10(&text);
        println!(" {}:{}:{}", i.value, i.end, i.error);
    }
}

const TENTH: [f64; 7] = [1.0, 10.0, 100.0, 1e3, 1e5, 1e9, 1e12];
