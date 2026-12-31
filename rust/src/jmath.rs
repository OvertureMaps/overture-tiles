//! Bit-exact `java.lang.Math.sin` / `Math.log` as computed by HotSpot on aarch64 (the architecture of
//! the production overture-tiles AWS Batch instances).
//!
//! * `log`: HotSpot's `Math.log` equals `StrictMath.log`, i.e. fdlibm's `__ieee754_log`.
//! * `sin`: HotSpot's aarch64 `dsin` stub (macroAssembler_aarch64_trig.cpp): fdlibm argument reduction
//!   with FMA-based polynomial kernels. After reduction its `kernel_cos` reuses `ix` of the *original*
//!   argument. Only |x| < 3*pi/4 is implemented exactly (latitudes in radians); larger inputs fall back
//!   to the platform `sin`.

#![allow(clippy::excessive_precision)]

#[inline]
fn hi(x: f64) -> i32 {
    (x.to_bits() >> 32) as i32
}

#[inline]
fn lo(x: f64) -> u32 {
    x.to_bits() as u32
}

#[inline]
fn from_words(hi: i32, lo: u32) -> f64 {
    f64::from_bits(((hi as u32 as u64) << 32) | lo as u64)
}

const S1: f64 = -1.666_666_666_666_663_243_48e-01;
const S2: f64 = 8.333_333_333_322_489_461_24e-03;
const S3: f64 = -1.984_126_982_985_794_931_34e-04;
const S4: f64 = 2.755_731_370_707_006_767_89e-06;
const S5: f64 = -2.505_076_025_340_686_341_95e-08;
const S6: f64 = 1.589_690_995_211_550_102_21e-10;

const C1: f64 = 4.166_666_666_666_660_190_37e-02;
const C2: f64 = -1.388_888_888_887_410_957_49e-03;
const C3: f64 = 2.480_158_728_947_672_941_78e-05;
const C4: f64 = -2.755_731_435_139_066_330_35e-07;
const C5: f64 = 2.087_572_321_298_174_827_90e-09;
const C6: f64 = -1.135_964_755_778_819_482_65e-11;

/// `generate_kernel_sin(x, iyIsOne = false)`
#[inline]
fn kernel_sin(x: f64) -> f64 {
    let z = x * x;
    let v = z * x;
    let mut r = z.mul_add(S6, S5);
    r = z.mul_add(r, S4);
    r = z.mul_add(r, S3);
    r = z.mul_add(r, S2);
    let s1 = z.mul_add(r, S1);
    v.mul_add(s1, x)
}

/// `generate_kernel_cos(x)` with `ix` = high word of |original argument|
#[inline]
fn kernel_cos(x: f64, y: f64, ix: i32) -> f64 {
    let z = x * x;
    let mut r = z.mul_add(C6, C5);
    r = z.mul_add(r, C4);
    let xy = x * y;
    r = z.mul_add(r, C3);
    r = z.mul_add(r, C2);
    let zz = z * z;
    r = z.mul_add(r, C1);
    if ix < 0x3FD3_3333 {
        // fmsubd(v0, x, r, y): v0 = y - x*r ; fmaddd(v0, half, z, v0): v0 = v0 + 0.5*z
        let v0 = (-zz).mul_add(r, xy);
        let v0 = 0.5f64.mul_add(z, v0);
        return 1.0 - v0;
    }
    let qx = if ix > 0x3FE9_0000 { 0.28125 } else { from_words(ix - 0x0020_0000, 0) };
    // fnmsub(C6, x, r, y): zz*r - xy ; fnmsub(h, half, z, qx): 0.5*z - qx
    let t = zz.mul_add(r, -xy);
    let h = 0.5f64.mul_add(z, -qx);
    let a = 1.0 - qx;
    a - (h - t)
}

/// HotSpot aarch64 `Math.sin`
pub fn sin(x: f64) -> f64 {
    let ix = hi(x) & 0x7fff_ffff;
    if ix < 0x3e40_0000 {
        return x;
    }
    if ix <= 0x3fe9_21fb {
        return kernel_sin(x);
    }
    if ix >= 0x4002_d97c {
        return x.sin();
    }
    let pio2_1 = f64::from_bits(0x3FF9_21FB_5440_0000);
    let pio2_1t = f64::from_bits(0x3DD0_B461_1A62_6331);
    let pio2_2 = f64::from_bits(0x3DD0_B461_1A60_0000);
    let pio2_2t = f64::from_bits(0x3BA3_198A_2E03_7073);
    let (n, y0, y1);
    if x > 0.0 {
        let mut z = x - pio2_1;
        if ix != 0x3ff9_21fb {
            y0 = z - pio2_1t;
            y1 = (z - y0) - pio2_1t;
        } else {
            z -= pio2_2;
            y0 = z - pio2_2t;
            y1 = (z - y0) - pio2_2t;
        }
        n = 1i32;
    } else {
        let mut z = x + pio2_1;
        if ix != 0x3ff9_21fb {
            y0 = z + pio2_1t;
            y1 = (z - y0) + pio2_1t;
        } else {
            z += pio2_2;
            y0 = z + pio2_2t;
            y1 = (z - y0) + pio2_2t;
        }
        n = -1i32;
    }
    // n is odd: cosine kernel, negated when bit 1 of n is set
    let c = kernel_cos(y0, y1, ix);
    if (n & 2) != 0 { -c } else { c }
}

const LN2_HI: f64 = 6.931_471_803_691_238_164_90e-01;
const LN2_LO: f64 = 1.908_214_929_270_587_700_02e-10;
const TWO54: f64 = 1.801_439_850_948_198_400_00e+16;
const LG1: f64 = 6.666_666_666_666_735_130e-01;
const LG2: f64 = 3.999_999_999_940_941_908e-01;
const LG3: f64 = 2.857_142_874_366_239_149e-01;
const LG4: f64 = 2.222_219_843_214_978_396e-01;
const LG5: f64 = 1.818_357_216_161_805_012e-01;
const LG6: f64 = 1.531_383_769_920_937_332e-01;
const LG7: f64 = 1.479_819_860_511_658_591e-01;

/// fdlibm `__ieee754_log` (`StrictMath.log`, which HotSpot's `Math.log` matches on aarch64)
pub fn log(mut x: f64) -> f64 {
    let mut hx = hi(x);
    let lx = lo(x);
    let mut k: i32 = 0;
    if hx < 0x0010_0000 {
        if ((hx & 0x7fff_ffff) as u32 | lx) == 0 {
            return f64::NEG_INFINITY;
        }
        if hx < 0 {
            return f64::NAN;
        }
        k -= 54;
        x *= TWO54;
        hx = hi(x);
    }
    if hx >= 0x7ff0_0000 {
        return x + x;
    }
    k += (hx >> 20) - 1023;
    hx &= 0x000f_ffff;
    let i = (hx + 0x95f64) & 0x0010_0000;
    x = from_words(hx | (i ^ 0x3ff0_0000), lo(x));
    k += i >> 20;
    let f = x - 1.0;
    if (0x000f_ffff & (2 + hx)) < 3 {
        if f == 0.0 {
            if k == 0 {
                return 0.0;
            }
            let dk = k as f64;
            return dk * LN2_HI + dk * LN2_LO;
        }
        let r = f * f * (0.5 - 0.333_333_333_333_333_33 * f);
        if k == 0 {
            return f - r;
        }
        let dk = k as f64;
        return dk * LN2_HI - ((r - dk * LN2_LO) - f);
    }
    let s = f / (2.0 + f);
    let dk = k as f64;
    let z = s * s;
    let mut i = hx - 0x6147a;
    let w = z * z;
    let j = 0x6b851 - hx;
    let t1 = w * (LG2 + w * (LG4 + w * LG6));
    let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
    i |= j;
    let r = t2 + t1;
    if i > 0 {
        let hfsq = 0.5 * f * f;
        if k == 0 { f - (hfsq - s * (hfsq + r)) } else { dk * LN2_HI - ((hfsq - (s * (hfsq + r) + dk * LN2_LO)) - f) }
    } else if k == 0 {
        f - s * (f - r)
    } else {
        dk * LN2_HI - ((s * (f - r) - dk * LN2_LO) - f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts the `(lat, Math.sin(lat*RAD), worldY)` big-endian triples from `tools/JavaMathSamples.java` that
    /// `sin` and `log` don't reproduce bit for bit.
    fn mismatches(b: &[u8]) -> (usize, usize) {
        let rad = std::f64::consts::PI / 180.0;
        let (mut sd, mut yd) = (0, 0);
        for c in b.chunks(24) {
            let lat = f64::from_be_bytes(c[0..8].try_into().unwrap());
            let jsin = f64::from_be_bytes(c[8..16].try_into().unwrap());
            let jy = f64::from_be_bytes(c[16..24].try_into().unwrap());
            if sin(lat * rad).to_bits() != jsin.to_bits() {
                sd += 1;
            }
            let y = 0.5 - 0.25 * log((1.0 + jsin) / (1.0 - jsin)) / std::f64::consts::PI;
            if y.to_bits() != jy.to_bits() {
                yd += 1;
            }
        }
        (sd, yd)
    }

    #[test]
    fn matches_java_samples() {
        // the first 500 of each half of JavaMathSamples' output, from Corretto 25 on aarch64
        let b = include_bytes!("testdata/java-math-samples.bin");
        assert_eq!(b.len(), 1000 * 24);
        assert_eq!(mismatches(b), (0, 0), "sin/worldY mismatches vs Java");
    }

    #[test]
    fn matches_all_java_samples_if_available() {
        let Ok(b) = std::fs::read("/tmp/jm/java.bin") else { return };
        assert_eq!(mismatches(&b), (0, 0), "sin/worldY mismatches vs Java");
    }
}
