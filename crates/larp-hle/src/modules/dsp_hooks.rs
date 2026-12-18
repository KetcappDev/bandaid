//! The alternative audio DSP (`chad.dll`), used in place of `super::dsp` when one of its
//! switches is set ([`selected`]): `LARP_DSP_AHEAD=1` (the convolutions computed after the submit by a thread of
//! the layer's) or `LARP_CONV_SIMD=1|check` (its convolver's transforms and sums eight floats at a time). Its
//! convolver is its own (below), not `super::dsp`'s.
//!
//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono convolutions of 1024-frame blocks are computed on the CPU ([`conv`]):
//! the only streams the title activates (one wet-only convolution on each
//! channel of its two reverb submixes; four 256-frame mixer blocks make one
//! command, gains 1 and 1, input and output apart). The impulse response is
//! the title's wave asset as stored, in the coprocessor's own layout:
//! 2048-float partitions of interleaved complex bins (a last partition
//! starting with the word 0xFFFFACE1 is a marker, not response), convolved
//! with a ring of the input blocks' spectra. The title's code computes no
//! transform, so the layout is read off the assets, not off the code.
// shortcut: stereo and 512-frame convolutions, and the other block
// transforms, are not computed (the title activates none); their outputs
// are zeros. A command is computed where it is submitted, on the title's
// mixer thread.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;

/// Whether this module stands in for `super::dsp` (read once, when the modules are listed): `LARP_DSP_AHEAD=1` or
/// `LARP_CONV_SIMD` set to `1` or `check`.
pub(crate) fn selected() -> bool {
    std::env::var("LARP_DSP_AHEAD").is_ok_and(|v| v.trim() == "1")
        || matches!(std::env::var("LARP_CONV_SIMD").unwrap_or_default().trim(), "1" | "check")
}

/// `LARP_AUDIO_REVERB`: `0` takes the title's reverb out (the convolutions are
/// wet only, so silence does); on otherwise. Read once.
fn reverb() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("LARP_AUDIO_REVERB").is_ok_and(|v| v.trim() == "0"))
}

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    /// A mono convolution of 1024-frame blocks, computed here ([`conv`]);
    /// `None` for every other stream, whose output is silence.
    conv: Option<conv::Convolver>,
    /// `LARP_DSP_AHEAD=1`: the convolution and the one command not yet computed, which a thread of ours
    /// computes after the submit ([`ahead`]); `conv` is `None` then.
    inner: Mutex<(Option<conv::Convolver>, Option<ahead::Job>)>,
}

/// CPU convolution of mono 1024-frame blocks with a partitioned
/// frequency-domain impulse response.
pub mod conv {
    use std::sync::OnceLock;

    /// Frames in one block.
    pub const BLOCK: usize = 1024;
    /// The transform's size, and the floats in one impulse response
    /// partition (bins 0..1024, interleaved re/im).
    const N: usize = 2 * BLOCK;
    /// The first word of a trailing partition that is not response.
    const MARKER: u32 = 0xFFFF_ACE1;

    type C = (f32, f32);

    struct Fft {
        /// `(cos, sin)` of 2πk/N for k in 0..N/2.
        twiddles: Vec<C>,
        reversed: Vec<u32>,
        /// `LARP_CONV_SIMD`: for every stage of 8 points and more, in order, the stage's cosines each twice
        /// and then its sines each twice (the values of `twiddles` it uses, in the order it uses them), as
        /// [`Fft::run_avx2`] reads them.
        doubled: Vec<f32>,
    }

    /// `LARP_CONV_SIMD=1`, `=check`, off by default: the transform's stages and the sum over the partitions
    /// are computed eight floats at a time (AVX2), by the same multiplications, subtractions and additions on
    /// the same values in the same order for every sample, so the output is the same bits. Where the
    /// processor has no AVX2 (or a pair of floats is not laid out as two floats in order) the code is as
    /// before. `check`: every block is computed both ways and the spectra, the sums and the output are
    /// compared bit for bit (counted, a line every 5 s). 0 off, 1 on, 2 both and compared.
    fn simd() -> u8 {
        static ON: OnceLock<u8> = OnceLock::new();
        *ON.get_or_init(|| {
            let want = match std::env::var("LARP_CONV_SIMD").unwrap_or_default().trim() {
                "1" => 1,
                "check" => 2,
                _ => 0,
            };
            if want == 0 {
                return 0;
            }
            let pairs: [C; 2] = [(1.0, 2.0), (3.0, 4.0)];
            // SAFETY: the four floats of two pairs, read only when a pair is eight bytes.
            let laid = size_of::<C>() == 8
                && unsafe { std::slice::from_raw_parts(pairs.as_ptr().cast::<f32>(), 4) } == [1.0, 2.0, 3.0, 4.0];
            #[cfg(target_arch = "x86_64")]
            let able = laid && std::is_x86_feature_detected!("avx2");
            #[cfg(not(target_arch = "x86_64"))]
            let able = laid && false;
            tracing::info!(
                able,
                "bandaid convolver (LARP_CONV_SIMD={}): the reverb's transforms and sums eight floats at a time, the \
                 same arithmetic per sample{}",
                if want == 2 { "check" } else { "1" },
                if want == 2 { "; every block both ways, compared bit for bit" } else { "" }
            );
            if able { want } else { 0 }
        })
    }

    /// `LARP_CONV_SIMD=check`: a block computed both ways; `bad`: its spectrum, its sums, its output differed.
    fn checked(bad: [bool; 3]) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        static SINCE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        N[0].fetch_add(1, Relaxed);
        for (n, b) in N[1..].iter().zip(bad) {
            n.fetch_add(u64::from(b), Relaxed);
        }
        let Ok(mut since) = SINCE.try_lock() else { return };
        let now = std::time::Instant::now();
        if now.duration_since(*since.get_or_insert(now)).as_secs() < 5 {
            return;
        }
        *since = Some(now);
        tracing::info!(
            "bandaid convolver (LARP_CONV_SIMD=check), since the start: {} blocks computed both ways; differing: {} \
             spectra, {} sums, {} outputs",
            N[0].load(Relaxed),
            N[1].load(Relaxed),
            N[2].load(Relaxed),
            N[3].load(Relaxed)
        );
        summed();
    }

    /// The counts of [`SUMMED`] since the start, as a line (at most one every 5 s).
    fn summed() {
        use std::sync::atomic::Ordering::Relaxed;
        static SINCE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let Ok(mut since) = SINCE.try_lock() else { return };
        let now = std::time::Instant::now();
        if since.is_some_and(|then| now.duration_since(then).as_secs() < 5) {
            return;
        }
        *since = Some(now);
        let v: Vec<u64> = SUMMED.iter().map(|n| n.load(Relaxed)).collect();
        let blocks = v[3].max(1) as f64;
        tracing::info!(
            "bandaid convolver (LARP_CONV_SIMD), since the start: {} blocks; partitions a block: {:.1} summed, {:.1} \
             left out for a silent block, {:.1} for a response partition of zeros",
            v[3],
            v[0] as f64 / blocks,
            v[1] as f64 / blocks,
            v[2] as f64 / blocks
        );
    }

    fn fft() -> &'static Fft {
        static FFT: OnceLock<Fft> = OnceLock::new();
        FFT.get_or_init(|| {
            let bits = N.trailing_zeros();
            Fft {
                twiddles: (0..N / 2)
                    .map(|k| {
                        let a = 2.0 * std::f64::consts::PI * k as f64 / N as f64;
                        (a.cos() as f32, a.sin() as f32)
                    })
                    .collect(),
                reversed: (0..N as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect(),
                doubled: Vec::new(),
            }
            .with_doubled()
        })
    }

    impl Fft {
        fn with_doubled(mut self) -> Self {
            let mut len = 8;
            while len <= N {
                let (half, step) = (len / 2, N / len);
                for part in 0..2 {
                    for j in 0..half {
                        let (c, s) = self.twiddles[j * step];
                        let v = if part == 0 { c } else { s };
                        self.doubled.extend([v, v]);
                    }
                }
                len *= 2;
            }
            self
        }

        /// [`Fft::run`] with the stages of 8 points and more computed four butterflies at a time: for each
        /// butterfly the same products, difference, sum and the same two results as there.
        ///
        /// # Safety
        /// The processor has AVX2 and a pair is two floats in order ([`simd`]).
        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        unsafe fn run_avx2(&self, buf: &mut [C], inverse: bool) {
            use std::arch::x86_64::{
                _mm256_add_ps, _mm256_blend_ps, _mm256_loadu_ps, _mm256_mul_ps, _mm256_permute_ps, _mm256_set1_ps,
                _mm256_setzero_ps, _mm256_storeu_ps, _mm256_sub_ps, _mm256_xor_ps,
            };
            assert!(buf.len() >= N);
            for i in 0..N {
                let j = self.reversed[i] as usize;
                if i < j {
                    buf.swap(i, j);
                }
            }
            let mut len = 2;
            while len <= 4 {
                let half = len / 2;
                let step = N / len;
                for start in (0..N).step_by(len) {
                    for j in 0..half {
                        let (c, s) = self.twiddles[j * step];
                        let (wr, wi) = if inverse { (c, s) } else { (c, -s) };
                        let (br, bi) = buf[start + j + half];
                        let t = (br * wr - bi * wi, br * wi + bi * wr);
                        let a = buf[start + j];
                        buf[start + j] = (a.0 + t.0, a.1 + t.1);
                        buf[start + j + half] = (a.0 - t.0, a.1 - t.1);
                    }
                }
                len *= 2;
            }
            let p = buf.as_mut_ptr().cast::<f32>();
            // The sine's sign (forward: minus, as `-s` there).
            let sign = if inverse { _mm256_setzero_ps() } else { _mm256_set1_ps(-0.0) };
            let mut table = self.doubled.as_ptr();
            while len <= N {
                let half = len / 2;
                for start in (0..N).step_by(len) {
                    // SAFETY: `start + len <= N` pairs of `buf`; the stage's `4 * half` floats of `doubled`.
                    unsafe {
                        let (a, b) = (p.add(2 * start), p.add(2 * (start + half)));
                        for j in (0..2 * half).step_by(8) {
                            let wr = _mm256_loadu_ps(table.add(j));
                            let wi = _mm256_xor_ps(_mm256_loadu_ps(table.add(2 * half + j)), sign);
                            let bv = _mm256_loadu_ps(b.add(j));
                            let av = _mm256_loadu_ps(a.add(j));
                            // (br*wr, bi*wr) and (bi*wi, br*wi): the real part is the first's minus the
                            // second's in the even lanes, the imaginary part the second's plus the first's
                            // in the odd ones.
                            let p1 = _mm256_mul_ps(bv, wr);
                            let p2 = _mm256_mul_ps(_mm256_permute_ps::<0b1011_0001>(bv), wi);
                            let t = _mm256_blend_ps::<0xAA>(_mm256_sub_ps(p1, p2), _mm256_add_ps(p2, p1));
                            _mm256_storeu_ps(a.add(j), _mm256_add_ps(av, t));
                            _mm256_storeu_ps(b.add(j), _mm256_sub_ps(av, t));
                        }
                    }
                }
                // SAFETY: the next stage's part, or the end.
                table = unsafe { table.add(4 * half) };
                len *= 2;
            }
        }

        /// In place, unnormalized: forward with e^(-2πi kn/N), inverse
        /// with e^(+2πi kn/N).
        fn run(&self, buf: &mut [C], inverse: bool) {
            for i in 0..N {
                let j = self.reversed[i] as usize;
                if i < j {
                    buf.swap(i, j);
                }
            }
            let mut len = 2;
            while len <= N {
                let half = len / 2;
                let step = N / len;
                for start in (0..N).step_by(len) {
                    for j in 0..half {
                        let (c, s) = self.twiddles[j * step];
                        let (wr, wi) = if inverse { (c, s) } else { (c, -s) };
                        let (br, bi) = buf[start + j + half];
                        let t = (br * wr - bi * wi, br * wi + bi * wr);
                        let a = buf[start + j];
                        buf[start + j] = (a.0 + t.0, a.1 + t.1);
                        buf[start + j + half] = (a.0 - t.0, a.1 - t.1);
                    }
                }
                len *= 2;
            }
        }
    }

    pub struct Convolver {
        /// The response's partitions, `N` floats each.
        ir: Vec<f32>,
        /// The last `partitions` input spectra (bins 0..1024, interleaved),
        /// the newest at `pos`.
        ring: Vec<f32>,
        pos: usize,
        partitions: usize,
        work: Vec<C>,
        acc: Vec<C>,
        /// `LARP_CONV_SIMD`: what each ring slot's block was ([`ZERO`]: every sample a zero, so every float
        /// of its spectrum is a zero; [`PLAIN`]; [`WILD`]: a sample not finite), and the same of each
        /// partition of the response; and the partitions to sum for the block at hand.
        slots: Vec<u8>,
        parts: Vec<u8>,
        live: Vec<u32>,
    }

    const ZERO: u8 = 0;
    const PLAIN: u8 = 1;
    const WILD: u8 = 2;

    /// [`ZERO`], [`PLAIN`] or [`WILD`] of `v`.
    fn kind(v: &[f32]) -> u8 {
        let (mut any, mut wild) = (0_u32, false);
        for f in v {
            let b = f.to_bits() & 0x7FFF_FFFF;
            any |= b;
            wild |= b >= 0x7F80_0000;
        }
        if wild {
            WILD
        } else if any == 0 {
            ZERO
        } else {
            PLAIN
        }
    }

    /// `LARP_CONV_SIMD`: partitions summed, left out for a silent block, left out for a response partition
    /// of zeros; blocks.
    static SUMMED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

    impl Convolver {
        /// From the title's impulse response; `None` if it holds no whole
        /// partition of response.
        pub fn new(ir: &[f32]) -> Option<Self> {
            let mut partitions = ir.len() / N;
            if partitions > 0 && ir[(partitions - 1) * N].to_bits() == MARKER {
                partitions -= 1;
            }
            (partitions > 0).then(|| Self {
                ir: ir[..partitions * N].to_vec(),
                ring: vec![0.0; partitions * N],
                pos: 0,
                partitions,
                work: vec![(0.0, 0.0); N],
                acc: vec![(0.0, 0.0); BLOCK],
                slots: vec![ZERO; partitions],
                parts: ir[..partitions * N].chunks_exact(N).map(kind).collect(),
                live: Vec::with_capacity(partitions),
            })
        }

        /// One block: `output` is the convolution's newest 1024 samples,
        /// scaled by the gain ramping from `gains[0]` to `gains[1]`.
        pub fn process(&mut self, input: &[f32; BLOCK], gains: [f32; 2], output: &mut [f32]) {
            let how = simd();
            if how == 2 {
                // `LARP_CONV_SIMD=check`: each step both ways, the plain one last (its results stay).
                let bits = |v: &[f32]| v.iter().map(|f| f.to_bits()).collect::<Vec<u32>>();
                let mut bad = [false; 3];
                self.forward(input, true);
                let was = bits(&self.ring[self.pos * N..][..N]);
                self.forward(input, false);
                bad[0] = was != bits(&self.ring[self.pos * N..][..N]);
                self.sum(true);
                let was: Vec<(u32, u32)> = self.acc.iter().map(|a| (a.0.to_bits(), a.1.to_bits())).collect();
                self.sum(false);
                bad[1] = !self.acc.iter().map(|a| (a.0.to_bits(), a.1.to_bits())).eq(was.iter().copied());
                let mut other = [0.0_f32; BLOCK];
                self.inverse(gains, &mut other, true);
                self.inverse(gains, output, false);
                bad[2] = bits(&other) != bits(&output[..BLOCK]);
                checked(bad);
            } else {
                let vector = how == 1;
                self.forward(input, vector);
                self.sum(vector);
                self.inverse(gains, output, vector);
                if vector {
                    summed();
                }
            }
            self.pos = (self.pos + 1) % self.partitions;
        }

        /// The block's spectrum into the ring at `pos`.
        fn forward(&mut self, input: &[f32; BLOCK], vector: bool) {
            let fft = fft();
            let work = &mut self.work;
            for (w, &x) in work[..BLOCK].iter_mut().zip(input) {
                *w = (x, 0.0);
            }
            work[BLOCK..].fill((0.0, 0.0));
            self.slots[self.pos] = kind(input);
            transform(fft, work, false, vector);
            let slot = &mut self.ring[self.pos * N..][..N];
            for (b, &(re, im)) in work[..BLOCK].iter().enumerate() {
                slot[2 * b] = re;
                slot[2 * b + 1] = im;
            }
        }

        /// The sum over the partitions of spectrum times response, into `acc`.
        fn sum(&mut self, vector: bool) {
            self.acc.fill((0.0, 0.0));
            #[cfg(target_arch = "x86_64")]
            if vector {
                // SAFETY: `vector` only with AVX2 and the pair's layout ([`simd`]).
                unsafe { self.sum_avx2() };
                return;
            }
            let _ = vector;
            for k in 0..self.partitions {
                let t = (self.pos + self.partitions - k) % self.partitions;
                let x = &self.ring[t * N..][..N];
                let h = &self.ir[k * N..][..N];
                for (b, acc) in self.acc.iter_mut().enumerate() {
                    let (xr, xi) = (x[2 * b], x[2 * b + 1]);
                    let (hr, hi) = (h[2 * b], h[2 * b + 1]);
                    acc.0 += xr * hr - xi * hi;
                    acc.1 += xr * hi + xi * hr;
                }
            }
        }

        /// [`Convolver::sum`]'s loop four bins at a time and two partitions a pass over the sums: each bin's
        /// terms are the same products, difference and sum, added to the bin's sum in the same order of
        /// partitions.
        ///
        /// # Safety
        /// The processor has AVX2 and a pair is two floats in order ([`simd`]).
        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        unsafe fn sum_avx2(&mut self) {
            use std::arch::x86_64::{
                __m256, _mm256_add_ps, _mm256_blend_ps, _mm256_loadu_ps, _mm256_mul_ps, _mm256_permute_ps,
                _mm256_storeu_ps, _mm256_sub_ps,
            };
            /// Four bins' terms `(xr*hr - xi*hi, xr*hi + xi*hr)` from eight floats of each.
            #[inline]
            #[target_feature(enable = "avx2")]
            unsafe fn term(x: *const f32, h: *const f32) -> __m256 {
                // SAFETY: by the caller: eight floats at each.
                unsafe {
                    let (xv, hv) = (_mm256_loadu_ps(x), _mm256_loadu_ps(h));
                    // (xr*hr, xi*hi) and (xr*hi, xi*hr); the even lanes of first minus first swapped, and of
                    // second plus second swapped, are the two parts.
                    let a = _mm256_mul_ps(xv, hv);
                    let b = _mm256_mul_ps(xv, _mm256_permute_ps::<0b1011_0001>(hv));
                    let re = _mm256_sub_ps(a, _mm256_permute_ps::<0b1011_0001>(a));
                    let im = _mm256_add_ps(b, _mm256_permute_ps::<0b1011_0001>(b));
                    _mm256_blend_ps::<0xAA>(re, _mm256_permute_ps::<0b1011_0001>(im))
                }
            }
            use std::sync::atomic::Ordering::Relaxed;
            let n = self.partitions;
            assert!(self.acc.len() == BLOCK && self.ring.len() == n * N && self.ir.len() == n * N);
            assert!(self.slots.len() == n && self.parts.len() == n);
            let acc = self.acc.as_mut_ptr().cast::<f32>();
            let (ring, ir) = (self.ring.as_ptr(), self.ir.as_ptr());
            let at = |k: usize| (self.pos + n - k) % n;
            // The partitions whose terms can be other than zeros, in order. A partition of a silent block (or
            // of a response partition of zeros) with nothing not finite on the other side has only zeros for
            // terms, of either sign; a sum here is never the negative zero (it starts as the positive one and a
            // sum of floats is the negative zero only from two of them), so adding such a term leaves its bits.
            self.live.clear();
            let mut left = [0_u64; 2];
            for k in 0..n {
                let (slot, part) = (self.slots[at(k)], self.parts[k]);
                if slot == ZERO && part != WILD {
                    left[0] += 1;
                } else if part == ZERO && slot != WILD {
                    left[1] += 1;
                } else {
                    self.live.push(k as u32);
                }
            }
            SUMMED[0].fetch_add(self.live.len() as u64, Relaxed);
            SUMMED[1].fetch_add(left[0], Relaxed);
            SUMMED[2].fetch_add(left[1], Relaxed);
            SUMMED[3].fetch_add(1, Relaxed);
            let mut pairs = self.live.chunks_exact(2);
            // SAFETY: partitions below `n`: `N` floats each in the ring and the response; `acc` is `N` floats.
            unsafe {
                for pair in &mut pairs {
                    let (k0, k1) = (pair[0] as usize, pair[1] as usize);
                    let (x0, h0) = (ring.add(at(k0) * N), ir.add(k0 * N));
                    let (x1, h1) = (ring.add(at(k1) * N), ir.add(k1 * N));
                    for b in (0..N).step_by(8) {
                        let sum = _mm256_add_ps(_mm256_loadu_ps(acc.add(b)), term(x0.add(b), h0.add(b)));
                        _mm256_storeu_ps(acc.add(b), _mm256_add_ps(sum, term(x1.add(b), h1.add(b))));
                    }
                }
                if let &[k] = pairs.remainder() {
                    let k = k as usize;
                    let (x0, h0) = (ring.add(at(k) * N), ir.add(k * N));
                    for b in (0..N).step_by(8) {
                        let sum = _mm256_add_ps(_mm256_loadu_ps(acc.add(b)), term(x0.add(b), h0.add(b)));
                        _mm256_storeu_ps(acc.add(b), sum);
                    }
                }
            }
        }

        /// The sums back to samples: the newest block, scaled, into `output`.
        fn inverse(&mut self, gains: [f32; 2], output: &mut [f32], vector: bool) {
            let fft = fft();
            let work = &mut self.work;
            work[..BLOCK].copy_from_slice(&self.acc);
            work[BLOCK] = (0.0, 0.0);
            for b in 1..BLOCK {
                let (re, im) = self.acc[b];
                work[N - b] = (re, -im);
            }
            transform(fft, work, true, vector);

            let scale = 2.0 / N as f32;
            let [g0, g1] = gains;
            for (i, out) in output[..BLOCK].iter_mut().enumerate() {
                let g = g0 + (g1 - g0) * i as f32 / BLOCK as f32;
                *out = work[BLOCK + i].0 * scale * g;
            }
        }
    }

    /// The transform of `work`, the plain way or (`vector`, [`simd`]) four butterflies at a time.
    fn transform(fft: &Fft, work: &mut [C], inverse: bool, vector: bool) {
        #[cfg(target_arch = "x86_64")]
        if vector {
            // SAFETY: `vector` only with AVX2 and the pair's layout ([`simd`]).
            unsafe { fft.run_avx2(work, inverse) };
            return;
        }
        let _ = vector;
        fft.run(work, inverse);
    }
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    // `LARP_AUDIO_REVERB=0`: the convolutions are wet only, so silence takes the reverb out.
    let conv = if reverb() && kind == CONVOLUTION && channels == 1 && frames == conv::BLOCK as u32 {
        let (ir, ir_floats) = (desc.ir, desc.ir_floats);
        // SAFETY: the title's impulse response, `ir_floats` floats, read
        // (copied) here at activation as the hardware takes it.
        let ir = (!ir.is_null() && ir_floats != 0)
            .then(|| unsafe { std::slice::from_raw_parts(ir, ir_floats as usize) });
        ir.and_then(conv::Convolver::new)
    } else {
        None
    };
    let (conv, inner) = if ahead::on() { (None, conv) } else { (conv, None) };
    let new = Box::new(Stream {
        dsp,
        conv,
        inner: Mutex::new((inner, None)),
        frames: desc.frames,
        channels: desc.channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        let raw = Box::into_raw(new);
        if ahead::on() {
            ahead::listed(raw as usize, true);
        }
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // `LARP_DSP_AHEAD=1`: no thread of ours computes for it from here on.
    ahead::listed(stream as usize, false);
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    drop(stream.inner.lock().unwrap_or_else(|e| e.into_inner()));
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Completes the command at once: a mono 1024-frame convolution's output is
/// computed ([`conv`]); any other stream's is silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // `LARP_DSP_AHEAD=1`: a convolution's command is computed after the submit by a thread of ours.
    if ahead::on() {
        // SAFETY: a stream from `XDspActivate`, the title's command.
        let (s, c) = unsafe { (&*stream, &*command) };
        if let Some(next) = ahead::submit(s, stream as usize, c) {
            if !ticket.is_null() {
                // SAFETY: optional out parameter.
                unsafe { ticket.write(next) };
            }
            return S_OK;
        }
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        if let (Some(c), false) = (stream.conv.as_mut(), command.input.is_null()) {
            // SAFETY: the title's input and output buffers each hold one
            // block of the stream (1024 mono frames) and are apart.
            let (input, output) = unsafe {
                (
                    &*command.input.cast::<[f32; conv::BLOCK]>(),
                    std::slice::from_raw_parts_mut(command.output, conv::BLOCK),
                )
            };
            c.process(input, command.gains, output);
        } else {
            let samples = (stream.frames * stream.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    // The output is written before the status says the command completed.
    std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// `LARP_DSP_AHEAD=1`, off by default: the convolution of a submitted block (the title's reverb, about 2 ms a
/// frame on the title's mixer thread) is computed by a thread of ours after the submit: its input is copied at the
/// submit, the status says submitted, and the thread writes the output and then the status's completed ticket (the
/// title looks at the status one block later, as at the console's coprocessor).
/// A block still not computed when the stream's next one is submitted is computed there first, on the title's thread
/// (counted: "late"). Streams that are not a convolution are done at once as before.
mod ahead {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("LARP_DSP_AHEAD").is_ok_and(|v| v.trim() == "1");
            if on {
                tracing::info!(
                    "audio DSP: convolutions computed after the submit on a thread of the layer's, below normal priority, \
                     the slow class preferred; a block not done by the stream's next submit is done there (LARP_DSP_AHEAD=1)"
                );
            }
            on
        })
    }

    /// A submitted block not computed yet.
    pub(crate) struct Job {
        input: Box<[f32; conv::BLOCK]>,
        gains: [f32; 2],
        output: usize,
        ticket: u32,
    }

    static LIVE: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    static LINE: std::sync::OnceLock<std::sync::mpsc::Sender<usize>> = std::sync::OnceLock::new();
    /// Blocks computed by the thread, late ones computed at the next submit, the thread's nanoseconds.
    static N: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    pub(super) fn listed(stream: usize, live: bool) {
        let mut l = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if live {
            l.push(stream);
        } else {
            l.retain(|&s| s != stream);
        }
    }

    /// Computes `job` with `c` and completes it in `status`.
    fn run(c: &mut conv::Convolver, job: Job, status: *mut Status) {
        // SAFETY: the title keeps a command's output buffer, one block, until it has seen the command complete.
        let output = unsafe { std::slice::from_raw_parts_mut(job.output as *mut f32, conv::BLOCK) };
        c.process(&job.input, job.gains, output);
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        // SAFETY: the stream's status block, read by title code on other threads.
        unsafe { std::ptr::write_volatile(std::ptr::addr_of_mut!((*status).completed), job.ticket) };
    }

    /// The submit of `command` to stream `s` (at `addr`) for a convolution: its ticket, or `None` when this
    /// stream is not done here (the caller does it as before).
    pub(super) fn submit(s: &Stream, addr: usize, command: &Command) -> Option<u32> {
        if command.output.is_null() || command.input.is_null() {
            return None;
        }
        let status = std::ptr::from_ref(&*s.status).cast_mut();
        let mut inner = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (conv, pending) = &mut *inner;
        let conv = conv.as_mut()?;
        if let Some(late) = pending.take() {
            N[1].fetch_add(1, Relaxed);
            run(conv, late, status);
        }
        // SAFETY: the title's input buffer holds one block of the stream; copied now.
        let input = Box::new(unsafe { *command.input.cast::<[f32; conv::BLOCK]>() });
        // SAFETY: the status block, read by title code on other threads.
        let next = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*status).submitted)) }.wrapping_add(1);
        *pending = Some(Job { input, gains: command.gains, output: command.output as usize, ticket: next });
        // SAFETY: as above.
        unsafe {
            std::ptr::write_volatile(std::ptr::addr_of_mut!((*status).submitted), next);
            std::ptr::write_volatile(std::ptr::addr_of_mut!((*status).result), S_OK);
        }
        drop(inner);
        let line = LINE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<usize>();
            let _ = std::thread::Builder::new().name("larp-dsp-ahead".into()).spawn(move || {
                if crate::modules::apu::helper_fast() {
                    // `LARP_AUDIO_HELPER=fast`: "Pro Audio", any processor.
                    crate::modules::apu::helper_thread();
                } else {
                    // `larp_gpu::background_thread` here, its placement.
                    // SAFETY: this thread's pseudo handle and a documented priority (below normal).
                    unsafe {
                        windows_sys::Win32::System::Threading::SetThreadPriority(
                            windows_sys::Win32::System::Threading::GetCurrentThread(),
                            -1,
                        )
                    };
                }
                while let Ok(a) = rx.recv() {
                    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                    if !live.contains(&a) {
                        continue;
                    }
                    // SAFETY: a live stream: its deactivation takes it off `LIVE` and then waits for its `inner`
                    // lock, taken here before `LIVE` is let go.
                    let stream = unsafe { &*(a as *const Stream) };
                    let mut inner = stream.inner.lock().unwrap_or_else(|e| e.into_inner());
                    drop(live);
                    let (conv, pending) = &mut *inner;
                    if let (Some(c), Some(job)) = (conv.as_mut(), pending.take()) {
                        let began = std::time::Instant::now();
                        run(c, job, std::ptr::from_ref(&*stream.status).cast_mut());
                        N[0].fetch_add(1, Relaxed);
                        N[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
                    }
                }
            });
            tx
        });
        let _ = line.send(addr);
        Some(next)
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}
