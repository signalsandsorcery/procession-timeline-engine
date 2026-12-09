//! Bit-reproducible arithmetic for automation curves.
//!
//! `std`'s `exp2` and `log2` call the platform's maths library, whose results may differ in
//! the last bit between targets. These versions use only IEEE-754 basic operations
//! (`+ − × ÷`, which are correctly rounded everywhere), bit manipulation and `floor`, in a
//! fixed order. Rust never contracts `a·b + c` into a fused multiply-add, so the results
//! are identical on every platform.
//!
//! Accuracy is within a few units in the last place of `f64`, far below what `f32` values
//! can show.

use std::f64::consts::{LN_2, LOG2_E, SQRT_2};

/// Taylor terms for `eʸ` with `|y| ≤ ln2 / 2`.
///
/// The first omitted term is below 10⁻²².
const EXP_TERMS: u32 = 17;

/// Odd-power terms for `atanh(s)` with `|s| ≤ 0.1716`.
///
/// The first omitted term is below 10⁻¹⁸.
const LOG_TERMS: u32 = 12;

/// `2ⁿ` for `n` in `[−1022, 1023]`, built from its bit pattern.
fn pow2(n: i32) -> f64 {
    debug_assert!((-1022..=1023).contains(&n));
    f64::from_bits(((n + 1023) as u64) << 52)
}

/// `v · 2ⁿ`, for `v` in about `[0.7, 1.5]`, scaling in steps so that no step overflows the
/// exponent range.
///
/// When the result is subnormal, every step but the last stays in the normal range and is
/// exact. So the result is rounded once, from `v`.
fn scale(mut v: f64, mut n: i32) -> f64 {
    while n > 1023 {
        v *= pow2(1023);
        n -= 1023;
    }
    while n < -1022 {
        // Go down only as far as −1022 remains for the last step, which alone may round.
        let step = (n + 1022).max(-1022);
        v *= pow2(step);
        n -= step;
    }
    v * pow2(n)
}

/// `2ˣ`.
///
/// Special cases:
/// - NaN gives NaN.
/// - The result overflows to infinity at `x ≥ 1024`.
/// - **Subnormal results are produced.** They are rounded once, so whole `x` from −1074
///   up to 1023 gives the exact power of two. The smallest is `exp2(−1074) = 5e-324`, the
///   smallest subnormal.
/// - `exp2(−1075)` is exactly half of that and rounds to even, giving zero. Anything below
///   −1080 returns zero directly.
pub(crate) fn exp2(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x >= 1024.0 {
        return f64::INFINITY;
    }
    if x < -1080.0 {
        return 0.0;
    }
    // x = n + f with n whole and f in [−½, ½).
    let n = (x + 0.5).floor();
    let f = x - n;
    let y = f * LN_2;
    // eʸ by Horner: 1 + y(1 + y/2(1 + y/3(…))).
    let mut p = 1.0;
    for k in (1..=EXP_TERMS).rev() {
        p = 1.0 + y * p / f64::from(k);
    }
    scale(p, n as i32)
}

/// `log₂ x`.
///
/// Special cases:
/// - NaN or a negative `x` gives NaN.
/// - Zero gives −∞; +∞ gives +∞.
/// - An exact power of two, subnormals included, gives its exponent exactly.
pub(crate) fn log2(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return x;
    }
    // Bring subnormals into the normal range first.
    let (x, bias) = if x < f64::MIN_POSITIVE {
        (x * pow2(54), 54)
    } else {
        (x, 0)
    };
    let bits = x.to_bits();
    let mut e = ((bits >> 52) & 0x7ff) as i64 - 1023 - bias;
    let mut m = f64::from_bits((bits & ((1u64 << 52) - 1)) | (1023u64 << 52));
    // m in [√½, √2].
    if m > SQRT_2 {
        m *= 0.5;
        e += 1;
    }
    // ln m = 2·atanh(s), s = (m − 1)/(m + 1), summed by Horner in s².
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let mut p = 1.0 / f64::from(2 * LOG_TERMS + 1);
    for k in (0..LOG_TERMS).rev() {
        p = 1.0 / f64::from(2 * k + 1) + s2 * p;
    }
    let ln_m = 2.0 * s * p;
    e as f64 + ln_m * LOG2_E
}

/// The value a fraction `num / den` of the way from `from` to `to`.
///
/// The curve is linear, or exponential when `exponential` is set. `num` and `den` are
/// distances in ticks or frames, below 2⁵³.
///
/// Endpoint and degenerate cases:
/// - `num == 0` gives `from` exactly.
/// - `num ≥ den` gives `to` exactly.
/// - An exponential curve whose ends touch zero or differ in sign is evaluated linearly.
pub(crate) fn interpolate(exponential: bool, from: f32, to: f32, num: u64, den: u64) -> f32 {
    if num == 0 {
        return from;
    }
    if num >= den {
        return to;
    }
    let u = num as f64 / den as f64;
    let (a, b) = (f64::from(from), f64::from(to));
    if exponential && a * b > 0.0 {
        (a * exp2(u * log2(b / a))) as f32
    } else {
        (a + (b - a) * u) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 4.0 * f64::EPSILON * b.abs().max(f64::MIN_POSITIVE)
    }

    /// `2ⁿ` for `n` in `[−1074, 1023]`, subnormals included, from its bit pattern.
    ///
    /// `f64::powi` is not a usable reference: its precision is unspecified, and it gives
    /// 0.0 for `2⁻¹⁰⁷⁴`.
    fn exact_pow2(n: i32) -> f64 {
        if n >= -1022 {
            f64::from_bits(((n + 1023) as u64) << 52)
        } else {
            f64::from_bits(1u64 << (n + 1074))
        }
    }

    #[test]
    fn exp2_matches_std_closely() {
        let mut x = -60.0;
        while x < 60.0 {
            assert!(close(exp2(x), x.exp2()), "exp2({x})");
            x += 0.013_7;
        }
    }

    #[test]
    fn log2_matches_std_closely() {
        let mut x: f64 = 1e-30;
        while x < 1e30 {
            let want = x.log2();
            let got = log2(x);
            assert!(
                (got - want).abs() <= 8.0 * f64::EPSILON * want.abs().max(1.0),
                "log2({x})"
            );
            x *= 1.093;
        }
    }

    #[test]
    fn exact_cases() {
        for n in -1074..=1023 {
            let p = exact_pow2(n);
            assert_eq!(exp2(f64::from(n)), p, "exp2({n})");
            assert_eq!(log2(p), f64::from(n), "log2(2^{n})");
        }
        assert_eq!(exp2(-1074.0), 5e-324);
        assert_eq!(exp2(-1074.0).to_bits(), 1);
        assert_eq!(exp2(-1075.0), 0.0);
        assert_eq!(exp2(0.0), 1.0);
        assert_eq!(log2(1.0), 0.0);
        assert_eq!(exp2(1024.0), f64::INFINITY);
        assert_eq!(exp2(-2000.0), 0.0);
        assert_eq!(log2(0.0), f64::NEG_INFINITY);
        assert!(log2(-1.0).is_nan());
        assert!(exp2(f64::NAN).is_nan());
    }

    #[test]
    fn interpolate_shapes() {
        assert_eq!(interpolate(false, 0.0, 10.0, 1, 4), 2.5);
        assert_eq!(interpolate(true, 100.0, 400.0, 1, 2), 200.0);
        assert_eq!(interpolate(true, 0.0, 10.0, 1, 4), 2.5);
        assert_eq!(interpolate(true, -1.0, 1.0, 1, 2), 0.0);
        assert_eq!(interpolate(true, 3.0, 7.0, 0, 9), 3.0);
        assert_eq!(interpolate(true, 3.0, 7.0, 9, 9), 7.0);
    }
}
