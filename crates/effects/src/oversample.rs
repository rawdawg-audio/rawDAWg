//! Small 2×/4× oversampler for nonlinear stages: zero-stuffing upsampler and
//! decimator sharing a windowed-sinc half/quarter-band low-pass. Fixed state,
//! allocation-free, bounded work per sample.

/// Filter length per factor. The slope's width in Hz is the oversampled rate over the length, so
/// 4× needs twice the taps of 2× for the same slope: with the same number, it reached into the
/// audible highs (issue #183).
const fn taps(factor: usize) -> usize {
    16 * factor
}
const MAX_FACTOR: usize = 4;
const MAX_TAPS: usize = taps(MAX_FACTOR);

#[derive(Clone, Debug)]
pub struct Oversampler {
    factor: usize,
    /// Used up to the filter's length, like the two histories.
    low_pass: [f32; MAX_TAPS],
    up_hist: [f32; MAX_TAPS],
    down_hist: [f32; MAX_TAPS],
    up_pos: usize,
    down_pos: usize,
}

fn design(cutoff: f32, taps: usize) -> [f32; MAX_TAPS] {
    let mut t = [0.0f32; MAX_TAPS];
    let center = (taps as f32 - 1.0) / 2.0;
    let mut sum = 0.0;
    for (k, v) in t[..taps].iter_mut().enumerate() {
        let x = k as f32 - center;
        let sinc = if x.abs() < 1e-6 { 2.0 * cutoff } else { (2.0 * std::f32::consts::PI * cutoff * x).sin() / (std::f32::consts::PI * x) };
        let w = 0.5 - 0.5 * (std::f32::consts::TAU * k as f32 / (taps as f32 - 1.0)).cos();
        *v = sinc * w;
        sum += *v;
    }
    for v in t.iter_mut() {
        *v /= sum;
    }
    t
}

impl Oversampler {
    pub fn new(factor: usize) -> Self {
        let factor = factor.clamp(1, MAX_FACTOR);
        // cutoff relative to the oversampled rate: 0.45 of the base Nyquist
        let cutoff = 0.45 / factor as f32;
        Self { factor, low_pass: design(cutoff, taps(factor)), up_hist: [0.0; MAX_TAPS], down_hist: [0.0; MAX_TAPS], up_pos: 0, down_pos: 0 }
    }
    pub fn factor(&self) -> usize {
        self.factor
    }
    pub fn reset(&mut self) {
        self.up_hist = [0.0; MAX_TAPS];
        self.down_hist = [0.0; MAX_TAPS];
        self.up_pos = 0;
        self.down_pos = 0;
    }
    /// Run `f` on each oversampled sample derived from `x` and return the decimated result.
    #[inline]
    pub fn process(&mut self, x: f32, mut f: impl FnMut(f32) -> f32) -> f32 {
        if self.factor == 1 {
            return f(x);
        }
        // (constant lengths: a length read from the state makes the loops three times slower)
        match self.factor {
            2 => self.run::<2, { taps(2) }>(x, f),
            3 => self.run::<3, { taps(3) }>(x, f),
            _ => self.run::<4, { taps(4) }>(x, f),
        }
    }
    #[inline]
    fn run<const FACTOR: usize, const TAPS: usize>(&mut self, x: f32, mut f: impl FnMut(f32) -> f32) -> f32 {
        let mut out = 0.0;
        for k in 0..FACTOR {
            // upsample: zero-stuff then low-pass (gain compensated by the factor)
            let stuffed = if k == 0 { x * FACTOR as f32 } else { 0.0 };
            self.up_hist[self.up_pos] = stuffed;
            self.up_pos = (self.up_pos + 1) % TAPS;
            let mut u = 0.0;
            // (only every `FACTOR`th sample of the history is not a stuffed zero)
            for (i, t) in self.low_pass[..TAPS].iter().enumerate().skip(FACTOR - 1 - k).step_by(FACTOR) {
                u += t * self.up_hist[(self.up_pos + i) % TAPS];
            }
            let y = f(u);
            // decimate: low-pass, keep the last phase
            self.down_hist[self.down_pos] = y;
            self.down_pos = (self.down_pos + 1) % TAPS;
            if k == FACTOR - 1 {
                let mut d = 0.0;
                for (i, t) in self.low_pass[..TAPS].iter().enumerate() {
                    d += t * self.down_hist[(self.down_pos + i) % TAPS];
                }
                out = d;
            }
        }
        out
    }
    /// Group delay of the two filters in base-rate frames: `taps - 1` oversampled samples, less
    /// the `factor - 1` the decimator is ahead by keeping the last of each group (issue #202).
    pub fn latency_frames(&self) -> u32 {
        if self.factor == 1 { 0 } else { ((taps(self.factor) - self.factor) / self.factor) as u32 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_through_the_filters_keeps_a_low_frequency_sine_and_delays_it() {
        for factor in [2usize, 4] {
            let mut os = Oversampler::new(factor);
            let sr = 48_000.0;
            let out: Vec<f32> = (0..4_800).map(|i| os.process((std::f32::consts::TAU * 1000.0 * i as f32 / sr).sin(), |v| v)).collect();
            let peak = out[2_000..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!((peak - 1.0).abs() < 0.03, "factor {factor}: {peak}");
            assert!(os.latency_frames() > 0);
        }
    }
}
