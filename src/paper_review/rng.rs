//! Pure-Rust deterministic PRNG stream generators and affine-invariant rounded
//! subsequence matching (Blacklight-style synthetic data detection).
//!
//! Covers the highest-prevalence scientific PRNGs:
//! - NumPy legacy `MT19937` (`np.random.seed(s)`): `randn` (Marsaglia polar
//!   `rk_gauss`) and `rand` (`genrand_res53`).
//! - Python stdlib `random.Random(s)` (`MT19937` `init_by_array`): `random()`
//!   and `gauss(0, 1)` (Box-Muller `cos`/`sin`).
//! - NumPy modern `PCG64` (`np.random.default_rng(s)` via `SeedSequence`):
//!   `random()` (53-bit float).

use std::f64::consts::TAU;

/// Default common seeds found repeatedly in published synthetic-data incidents.
pub const DEFAULT_SEEDS: &[u32] = &[
    0, 1, 2, 3, 4, 5, 7, 10, 13, 21, 37, 42, 69, 99, 100, 123, 256, 314, 420, 512, 777, 1000, 1024,
    1234, 1337, 2020, 2021, 2022, 2023, 2024, 2025, 2026, 5489, 12345, 424242,
];

/// Default search horizon (draws per generator/seed) for shifted subsequences.
pub const DEFAULT_STREAM_LEN: usize = 2048;

/// Minimum sequence length required before reporting a PRNG match.
pub const MIN_MATCH_LEN: usize = 8;

/// Minimum conservative `-log10(p)` for tagging a strong PRNG match.
pub const STRONG_MATCH_NEG_LOG10_P: f64 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeneratorKind {
    NumpyMt19937Randn,
    NumpyMt19937Rand,
    PythonMt19937Gauss,
    PythonMt19937Random,
    NumpyPcg64Random,
}

impl GeneratorKind {
    pub const ALL: &'static [Self] = &[
        Self::NumpyMt19937Randn,
        Self::NumpyMt19937Rand,
        Self::PythonMt19937Gauss,
        Self::PythonMt19937Random,
        Self::NumpyPcg64Random,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NumpyMt19937Randn => "numpy_mt19937_randn",
            Self::NumpyMt19937Rand => "numpy_mt19937_rand",
            Self::PythonMt19937Gauss => "python_mt19937_gauss",
            Self::PythonMt19937Random => "python_mt19937_random",
            Self::NumpyPcg64Random => "numpy_pcg64_random",
        }
    }

    /// Generate `count` consecutive draws from `(self, seed)`.
    pub fn generate(self, seed: u32, count: usize) -> Vec<f64> {
        match self {
            Self::NumpyMt19937Randn => {
                let mut mt = Mt19937::new_numpy(seed);
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    out.push(mt.rk_gauss());
                }
                out
            }
            Self::NumpyMt19937Rand => {
                let mut mt = Mt19937::new_numpy(seed);
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    out.push(mt.next_double());
                }
                out
            }
            Self::PythonMt19937Gauss => {
                let mut mt = Mt19937::new_python(seed);
                let mut out = Vec::with_capacity(count);
                let mut gauss_next: Option<f64> = None;
                for _ in 0..count {
                    if let Some(z) = gauss_next.take() {
                        out.push(z);
                    } else {
                        let x2pi = mt.next_double() * TAU;
                        let g2rad = (-2.0 * (1.0 - mt.next_double()).ln()).sqrt();
                        let z = x2pi.cos() * g2rad;
                        gauss_next = Some(x2pi.sin() * g2rad);
                        out.push(z);
                    }
                }
                out
            }
            Self::PythonMt19937Random => {
                let mut mt = Mt19937::new_python(seed);
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    out.push(mt.next_double());
                }
                out
            }
            Self::NumpyPcg64Random => {
                let mut pcg = Pcg64::from_numpy_seed(seed);
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    out.push(pcg.next_double());
                }
                out
            }
        }
    }
}

/// Exact MT19937 matching NumPy legacy (`init_genrand`) and Python stdlib
/// (`init_by_array`).
pub struct Mt19937 {
    mt: [u32; 624],
    index: usize,
    has_gauss: bool,
    gauss: f64,
}

impl Mt19937 {
    /// Matches `np.random.seed(seed)` (`init_genrand`).
    pub fn new_numpy(seed: u32) -> Self {
        let mut mt = [0u32; 624];
        mt[0] = seed;
        for i in 1..624 {
            let prev = mt[i - 1];
            mt[i] = 1812433253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(i as u32);
        }
        Self {
            mt,
            index: 624,
            has_gauss: false,
            gauss: 0.0,
        }
    }

    /// Matches Python `random.Random(seed)` (`init_by_array` for non-negative u32).
    pub fn new_python(seed: u32) -> Self {
        let mut s = Self::new_numpy(19650218);
        let key: &[u32] = if seed == 0 { &[0] } else { &[seed] };
        let mut i: usize = 1;
        let mut j: usize = 0;
        let k = 624usize.max(key.len());
        for _ in 0..k {
            let prev = s.mt[i - 1];
            s.mt[i] = (s.mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1664525)))
                .wrapping_add(key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= 624 {
                s.mt[0] = s.mt[623];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..623 {
            let prev = s.mt[i - 1];
            s.mt[i] =
                (s.mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1566083941))).wrapping_sub(i as u32);
            i += 1;
            if i >= 624 {
                s.mt[0] = s.mt[623];
                i = 1;
            }
        }
        s.mt[0] = 0x8000_0000;
        s
    }

    fn twist(&mut self) {
        const MAG01: [u32; 2] = [0x0, 0x9908_B0DF];
        for i in 0..227 {
            let y = (self.mt[i] & 0x8000_0000) | (self.mt[i + 1] & 0x7FFF_FFFF);
            self.mt[i] = self.mt[i + 397] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
        }
        for i in 227..623 {
            let y = (self.mt[i] & 0x8000_0000) | (self.mt[i + 1] & 0x7FFF_FFFF);
            self.mt[i] = self.mt[i - 227] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
        }
        let y = (self.mt[623] & 0x8000_0000) | (self.mt[0] & 0x7FFF_FFFF);
        self.mt[623] = self.mt[396] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
        self.index = 0;
    }

    pub fn next_u32(&mut self) -> u32 {
        if self.index >= 624 {
            self.twist();
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9D2C_5680;
        y ^= (y << 15) & 0xEFC6_0000;
        y ^= y >> 18;
        y
    }

    pub fn next_double(&mut self) -> f64 {
        let a = (self.next_u32() >> 5) as f64;
        let b = (self.next_u32() >> 6) as f64;
        (a * 67108864.0 + b) / 9007199254740992.0
    }

    /// NumPy `legacy_gauss` / `rk_gauss` (Marsaglia polar method).
    pub fn rk_gauss(&mut self) -> f64 {
        if self.has_gauss {
            self.has_gauss = false;
            return self.gauss;
        }
        loop {
            let x1 = 2.0 * self.next_double() - 1.0;
            let x2 = 2.0 * self.next_double() - 1.0;
            let r2 = x1 * x1 + x2 * x2;
            if r2 < 1.0 && r2 != 0.0 {
                let f = (-2.0 * r2.ln() / r2).sqrt();
                self.gauss = f * x1;
                self.has_gauss = true;
                return f * x2;
            }
        }
    }
}

/// Exact NumPy `SeedSequence(seed)` + `PCG64` (`pcg_setseq_128_xsl_rr_64`).
pub struct Pcg64 {
    state: u128,
    inc: u128,
}

impl Pcg64 {
    /// Matches `np.random.default_rng(seed)` (`SeedSequence([seed]).generate_state(4, uint64)`).
    pub fn from_numpy_seed(seed: u32) -> Self {
        let words = numpy_seed_sequence_u64(seed);
        let init_state = ((words[0] as u128) << 64) | (words[1] as u128);
        let init_seq = ((words[2] as u128) << 64) | (words[3] as u128);
        let inc = (init_seq << 1) | 1;
        let mut pcg = Self { state: 0, inc };
        pcg.step();
        pcg.state = pcg.state.wrapping_add(init_state);
        pcg.step();
        pcg
    }

    fn step(&mut self) {
        const MULT: u128 = 0x2360_ED05_1FC6_5DA4_4385_DF64_9FCC_F645;
        self.state = self.state.wrapping_mul(MULT).wrapping_add(self.inc);
    }

    pub fn next_u64(&mut self) -> u64 {
        self.step();
        let xored = ((self.state >> 64) ^ self.state) as u64;
        let rot = (self.state >> 122) as u32;
        xored.rotate_right(rot)
    }

    pub fn next_double(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / 9007199254740992.0)
    }
}

fn numpy_seed_sequence_u64(seed: u32) -> [u64; 4] {
    const INIT_A: u32 = 0x43B0_D7E5;
    const MULT_A: u32 = 0x931E_8875;
    const INIT_B: u32 = 0x8B51_F9DD;
    const MULT_B: u32 = 0x58F3_8DED;
    const MIX_MULT_L: u32 = 0xCA01_F9DD;
    const MIX_MULT_R: u32 = 0x4973_F715;
    const XSHIFT: u32 = 16;

    let mut hash_const = INIT_A;
    let mut hashmix = |mut v: u32| -> u32 {
        v ^= hash_const;
        hash_const = hash_const.wrapping_mul(MULT_A);
        v = v.wrapping_mul(hash_const);
        v ^= v >> XSHIFT;
        v
    };
    let mix = |x: u32, y: u32| -> u32 {
        let mut result = MIX_MULT_L
            .wrapping_mul(x)
            .wrapping_sub(MIX_MULT_R.wrapping_mul(y));
        result ^= result >> XSHIFT;
        result
    };

    let mut pool = [0u32; 4];
    pool[0] = hashmix(seed);
    for slot in &mut pool[1..] {
        *slot = hashmix(0);
    }
    for i_src in 0..4 {
        for i_dst in 0..4 {
            if i_src != i_dst {
                pool[i_dst] = mix(pool[i_dst], hashmix(pool[i_src]));
            }
        }
    }

    // generate_state(8, uint32) -> 4 little-endian u64 words.
    let mut state32 = [0u32; 8];
    let mut g_const = INIT_B;
    for (idx, dst) in state32.iter_mut().enumerate() {
        let mut data_val = pool[idx % 4];
        data_val ^= g_const;
        g_const = g_const.wrapping_mul(MULT_B);
        data_val = data_val.wrapping_mul(g_const);
        data_val ^= data_val >> XSHIFT;
        *dst = data_val;
    }
    [
        (state32[0] as u64) | ((state32[1] as u64) << 32),
        (state32[2] as u64) | ((state32[3] as u64) << 32),
        (state32[4] as u64) | ((state32[5] as u64) << 32),
        (state32[6] as u64) | ((state32[7] as u64) << 32),
    ]
}

/// Configuration for PRNG subsequence scanning.
#[derive(Clone, Debug)]
pub struct ScanConfig {
    pub seeds: Vec<u32>,
    pub stream_len: usize,
    pub min_len: usize,
    pub min_neg_log10_p: f64,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            seeds: DEFAULT_SEEDS.to_vec(),
            stream_len: DEFAULT_STREAM_LEN,
            min_len: MIN_MATCH_LEN,
            min_neg_log10_p: STRONG_MATCH_NEG_LOG10_P,
        }
    }
}

/// One verified affine-invariant PRNG subsequence match (`y[i] ≈ shift + scale * z[offset + i]`).
#[derive(Clone, Debug, PartialEq)]
pub struct RngMatch {
    pub generator: GeneratorKind,
    pub seed: u32,
    pub offset: usize,
    pub len: usize,
    pub shift: f64,
    pub scale: f64,
    pub max_abs_err: f64,
    pub decimals: u32,
    pub neg_log10_p: f64,
}

/// Infer the maximum decimal precision present across raw numeric strings.
pub fn infer_decimals(raw_tokens: &[&str]) -> u32 {
    let mut max_d = 0u32;
    for raw in raw_tokens {
        let trimmed = raw.trim();
        let mantissa = trimmed.split(['e', 'E']).next().unwrap_or(trimmed);
        if let Some((_, frac)) = mantissa.split_once('.') {
            let digits = frac.bytes().take_while(|b| b.is_ascii_digit()).count() as u32;
            max_d = max_d.max(digits);
        }
    }
    max_d.min(12)
}

/// Scan `values` (reported to `decimals` decimal places) against all configured
/// PRNG streams and return the strongest verified affine match (if any).
pub fn scan_series(values: &[f64], decimals: u32, config: &ScanConfig) -> Option<RngMatch> {
    let m = values.len();
    if m < config.min_len {
        return None;
    }
    if values.iter().any(|v| !v.is_finite()) {
        return None;
    }

    // Compute standardized query vector (zero-mean, unit-norm) for fast O(1) dot-product filter.
    let mean_y = values.iter().sum::<f64>() / m as f64;
    let centered_y: Vec<f64> = values.iter().map(|v| v - mean_y).collect();
    let norm_y_sq: f64 = centered_y.iter().map(|d| d * d).sum();
    let norm_y = norm_y_sq.sqrt();
    if norm_y <= 1e-12 {
        return None;
    }
    let std_y = (norm_y_sq / m as f64).sqrt();

    // Rounding half-step tolerance with L2-vs-L∞ slack for OLS fit and
    // double-rounded derived columns; final acceptance is still gated by
    // conservative `-log10(p)` computed from the actual observed `max_err`.
    let half_ulp = 0.5 * 10f64.powi(-(decimals as i32));
    let abs_tol = half_ulp * 2.5 + 1e-11 * (mean_y.abs() + std_y + 1.0);
    // Minimum correlation implied by per-point error <= abs_tol.
    let max_rel_err = ((m as f64).sqrt() * abs_tol) / norm_y;
    let min_abs_corr = (1.0 - max_rel_err * max_rel_err)
        .clamp(0.95, 0.999_999)
        .sqrt();

    // Pre-screen with 3-point standardized ratio on first 4 points to skip >99.9% of offsets cheaply.
    let y0 = values[0];
    let y1 = values[1];
    let y2 = values[2];
    let y3 = values[3];
    let dy1 = y1 - y0;
    let dy2 = y2 - y1;
    let dy3 = y3 - y2;
    let use_ratio = dy1.abs() > 4.0 * abs_tol;
    let r21 = if use_ratio { dy2 / dy1 } else { 0.0 };
    let r31 = if use_ratio { dy3 / dy1 } else { 0.0 };
    let r21_tol = if use_ratio {
        (2.0 * abs_tol * (1.0 + r21.abs())) / (dy1.abs() - 2.0 * abs_tol).max(1e-12) + 1e-6
    } else {
        f64::INFINITY
    };
    let r31_tol = if use_ratio {
        (2.0 * abs_tol * (1.0 + r31.abs())) / (dy1.abs() - 2.0 * abs_tol).max(1e-12) + 1e-6
    } else {
        f64::INFINITY
    };

    let mut best: Option<RngMatch> = None;
    let needed = config.stream_len.max(m);

    for &gen in GeneratorKind::ALL {
        for &seed in &config.seeds {
            let stream = gen.generate(seed, needed);
            if stream.len() < m {
                continue;
            }
            let max_off = stream.len() - m;
            for off in 0..=max_off {
                let win = &stream[off..off + m];
                if use_ratio {
                    let dz1 = win[1] - win[0];
                    if dz1.abs() < 1e-12 {
                        continue;
                    }
                    let zr21 = (win[2] - win[1]) / dz1;
                    if (zr21 - r21).abs() > r21_tol {
                        continue;
                    }
                    let zr31 = (win[3] - win[2]) / dz1;
                    if (zr31 - r31).abs() > r31_tol {
                        continue;
                    }
                }

                // Full least-squares affine fit: y ≈ shift + scale * z.
                let mean_z = win.iter().sum::<f64>() / m as f64;
                let mut cov = 0.0;
                let mut var_z = 0.0;
                for i in 0..m {
                    let dz = win[i] - mean_z;
                    cov += centered_y[i] * dz;
                    var_z += dz * dz;
                }
                if var_z <= 1e-18 {
                    continue;
                }
                let corr = cov.abs() / (norm_y * var_z.sqrt());
                if corr < min_abs_corr {
                    continue;
                }
                let scale = cov / var_z;
                if scale.abs() < 1e-12 {
                    continue;
                }
                let shift = mean_y - scale * mean_z;

                let mut max_err = 0.0_f64;
                let mut ok = true;
                for i in 0..m {
                    let pred = shift + scale * win[i];
                    let err = (pred - values[i]).abs();
                    if err > abs_tol {
                        ok = false;
                        break;
                    }
                    max_err = max_err.max(err);
                }
                if !ok {
                    continue;
                }

                // Conservative -log10(p): after spending 2 degrees of freedom for (shift, scale),
                // each of the remaining (m - 2) draws falls within an interval of width 2 * eff_err
                // inside a spread ~ 2 * sqrt(3) * std_y, minus multiple-testing penalty across
                // generators * seeds * offsets.
                let eff_err = max_err.max(half_ulp * 0.5).max(1e-12 * std_y);
                let per_draw_p = ((2.0 * eff_err) / (3.464 * std_y)).clamp(1e-14, 0.5);
                let trials = (GeneratorKind::ALL.len() * config.seeds.len() * (max_off + 1)) as f64;
                let neg_log10_p = ((m - 2) as f64) * (-per_draw_p.log10()) - trials.log10();

                if neg_log10_p >= config.min_neg_log10_p {
                    let candidate = RngMatch {
                        generator: gen,
                        seed,
                        offset: off,
                        len: m,
                        shift,
                        scale,
                        max_abs_err: max_err,
                        decimals,
                        neg_log10_p,
                    };
                    if best
                        .as_ref()
                        .is_none_or(|b| candidate.neg_log10_p > b.neg_log10_p)
                    {
                        best = Some(candidate);
                    }
                }
            }
        }
    }

    best
}
