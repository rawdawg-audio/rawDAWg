//! Fixed-capacity delay lines (integer and fractional) for compensation, dry-path
//! alignment and modulation effects. Allocated at prepare time, RT-safe afterwards.

#[derive(Clone, Debug)]
pub struct DelayLine {
    buf: Vec<f32>,
    write: usize,
    mask: usize,
}

impl DelayLine {
    /// Capacity is rounded up to a power of two ≥ `max_delay + 1`.
    pub fn new(max_delay: usize) -> Self {
        let cap = (max_delay + 1).next_power_of_two().max(2);
        Self { buf: vec![0.0; cap], write: 0, mask: cap - 1 }
    }
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }
    pub fn reset(&mut self) {
        self.buf.fill(0.0);
        self.write = 0;
    }
    #[inline]
    pub fn push(&mut self, x: f32) {
        self.buf[self.write] = x;
        self.write = (self.write + 1) & self.mask;
    }
    /// Sample written `delay` pushes ago (0 = the most recent push).
    #[inline]
    pub fn read(&self, delay: usize) -> f32 {
        self.buf[(self.write + self.buf.len() - 1 - (delay & self.mask)) & self.mask]
    }
    /// Linear-interpolated read at a fractional delay (≥ 0).
    #[inline]
    pub fn read_frac(&self, delay: f32) -> f32 {
        let d = delay.max(0.0);
        let i = d.floor() as usize;
        let f = d - i as f32;
        let a = self.read(i);
        let b = self.read(i + 1);
        a + (b - a) * f
    }
    /// Delay a block in place by `delay` frames (compensation).
    pub fn delay_block(&mut self, buf: &mut [f32], delay: usize) {
        if delay == 0 {
            return;
        }
        for s in buf.iter_mut() {
            self.push(*s);
            *s = self.read(delay);
        }
    }
}

/// A delay of many seconds: as large as asked for (not rounded up), emptied without touching its
/// memory, and read at an f64 delay (an f32 has no fraction left at several million samples).
#[derive(Clone, Debug)]
pub struct LongDelayLine {
    buf: Vec<f32>,
    write: usize,
    /// Samples pushed since the last reset, up to the size: what lies before them reads as silence.
    filled: usize,
}

impl LongDelayLine {
    /// Holds delays up to `max_delay`, fractional ones included.
    pub fn new(max_delay: usize) -> Self {
        Self { buf: vec![0.0; max_delay + 2], write: 0, filled: 0 }
    }
    pub fn reset(&mut self) {
        self.write = 0;
        self.filled = 0;
    }
    #[inline]
    pub fn push(&mut self, x: f32) {
        self.buf[self.write] = x;
        self.write = if self.write + 1 == self.buf.len() { 0 } else { self.write + 1 };
        self.filled = (self.filled + 1).min(self.buf.len());
    }
    /// Sample written `delay` pushes ago (0 = the most recent push); silence past what it holds.
    #[inline]
    pub fn read(&self, delay: usize) -> f32 {
        if delay >= self.filled {
            return 0.0;
        }
        let back = if self.write > delay { self.write } else { self.write + self.buf.len() };
        self.buf[back - 1 - delay]
    }
    /// Linear-interpolated read at a fractional delay (≥ 0).
    #[inline]
    pub fn read_frac(&self, delay: f64) -> f32 {
        let d = delay.max(0.0);
        let i = d as usize;
        let f = (d - i as f64) as f32;
        let a = self.read(i);
        let b = self.read(i + 1);
        a + (b - a) * f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_reads_back_what_it_holds_and_silence_past_it() {
        let mut d = LongDelayLine::new(5);
        for i in 1..=20 {
            d.push(i as f32);
            for delay in 0..=6usize {
                let want = (i as usize).saturating_sub(delay) as f32;
                assert_eq!(d.read(delay), want, "{delay} before {i}");
            }
            assert_eq!(d.read(7), 0.0, "past its end");
        }
        assert_eq!(d.read_frac(5.0), 15.0, "the longest delay asked for");
        assert!((d.read_frac(2.25) - 17.75).abs() < 1e-6);
        d.reset();
        assert_eq!(d.read(0), 0.0, "nothing is left after a reset");
        d.push(7.0);
        assert_eq!((d.read(0), d.read(1), d.read(5)), (7.0, 0.0, 0.0));
    }

    #[test]
    fn integer_and_fractional_reads() {
        let mut d = DelayLine::new(10);
        for i in 0..8 {
            d.push(i as f32);
        }
        assert_eq!(d.read(0), 7.0);
        assert_eq!(d.read(3), 4.0);
        assert!((d.read_frac(2.5) - 4.5).abs() < 1e-6);
        let mut block: Vec<f32> = (0..6).map(|i| (i + 10) as f32).collect();
        let mut dl = DelayLine::new(4);
        dl.delay_block(&mut block, 2);
        assert_eq!(block, vec![0.0, 0.0, 10.0, 11.0, 12.0, 13.0]);
    }
}
