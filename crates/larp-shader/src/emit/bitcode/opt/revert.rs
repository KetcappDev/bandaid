//! The instruction reverter (`LARP_SHADER_REVERT`, off by default).
//!
//! The console compiler lowers operations the RDNA 2 instruction set does not have into sequences of
//! the instructions it does have. The lifter translates those sequences one instruction at a time, so the
//! host's compiler is handed the lowered form. Each rule here recognises one such lowering by its exact
//! shape (never by a shader's hash) and puts the operation it came from back, with the same result for
//! every input. A sequence that does not match exactly is left as it is.
//!
//! Rule 1, [`UDIV`]: 32-bit unsigned divide and remainder. LLVM's AMD GPU back end
//! (`AMDGPUCodeGenPrepare.cpp`, `expandDivRem32`) and Mesa's port of it (`nir_lower_idiv.c`,
//! `emit_udiv`, two refinement steps) lower `x / y` and `x % y` to
//!
//! ```text
//! z  = fptoui((2^32 - 512) * rcp(uitofp(y)))        0x4F7FFFFE
//! z += umulh(z, -y * z)
//! q  = umulh(x, z);  r = x - q * y
//! if (r >= y) { q += 1; r -= y }                     twice
//! ```
//!
//! For `y != 0` that is the exact quotient and remainder wherever the reciprocal is the float nearest
//! to the true `1 / uitofp(y)` or the one below it. (Not for any reciprocal within one unit in the
//! last place: with the float just above the true value, the estimate is too high for 34 divisors
//! between 24.6 and 104.8 million, where `uitofp` has rounded `y` down, and the quotient comes out
//! about double; `RECIPROCAL_ABOVE_FAILS` in the tests lists them. The lowering's own comment in
//! LLVM says its bound was checked on the hardware, so the console's reciprocal does not do that
//! there: its compiler emitted this for a divide, and a divide it is. That is the one thing this
//! rule takes from the compiler's side and not from a proof here.) So the divide the rule puts back
//! is what the console computes, on every host; the lifted sequence is that only on a host whose own
//! reciprocal is not the float above at those divisors. For `y == 0` the sequence still has a value
//! on the console (`rcp(0) = +inf`, the conversion saturates to `0xFFFFFFFF`, both steps are taken):
//! `q = x + 1`, or `2` where `x == 0`, and `r = x`. A host divide by zero has no defined value, so
//! unless `y` is a constant the rule keeps that case behind a select, and divides by `UMax(y, 1)`: a
//! divisor a host compiler cannot take for zero. (A `select(y == 0, 1, y)` there does not last: under
//! the outer select's `y != 0` arm the guarded-use pass rightly reads it as `y`, and the bare
//! `udiv x, y` it leaves lets a host compiler assume `y != 0` and drop the zero case. A desktop
//! driver's did: the device test gave `0 / 0 = 0xFFFFFFFF`.)

use super::*;

/// Rule 1: unsigned divide and remainder by reciprocal.
pub(crate) const UDIV: u32 = 1;
/// Rule 2: a median of three whose bounds turned out to be constants, back to a clamp.
pub(crate) const CLAMP: u32 = 2;
/// Rule 3: the 24-bit multiply's operand masks, where the operand is proven to fit.
pub(crate) const MASK: u32 = 4;
/// Rule 4: a waterfall loop (one group of lanes with the same value served per pass) back to one
/// access by each lane's own value.
pub(crate) const WATERFALL: u32 = 8;
/// Rule 5: the lifter's own upper bound on an offset or index (`UMin(x, K)`), where `x` is proven to be
/// within it. Not a console idiom: the lifter adds the bound so a wild console value cannot leave the
/// host's memory; where the value is proven small it does nothing.
pub(crate) const BOUND: u32 = 16;
/// Every rule.
pub(crate) const ALL_RULES: u32 = UDIV | CLAMP | MASK | WATERFALL | BOUND;
/// Not exact, and no rule of the reverter: what a PC build of the game's source computes where the
/// console computes something else. The plain multiply in place of the console's zero-guarded one
/// (`0 x infinity` is NaN here and 0 on the console). On in the release's play set (word "pc").
pub(crate) const PC_PLAIN_MUL: u32 = 0x1000_0000;
/// Not as safe: the translator's bound on every buffer offset (`UMin(offset, 2 GiB)`, `shader.rs`) is
/// taken away. It is there because a wild offset crashed NVIDIA cards under vkd3d-proton.
pub(crate) const PC_NO_OFFSET_BOUND: u32 = 0x4000_0000;
/// Not proven: reads of one raw buffer whose offsets differ by constants and lie within sixteen bytes
/// become one read of up to four words, without the proof that the 32-bit offset does not wrap inside
/// those sixteen bytes (the translator's own joining asks for that proof and so leaves three in four
/// single-word reads apart). The results differ only where an offset lies in the last twelve bytes
/// below 4 GiB: the console would read four gigabytes past the buffer there. Raw buffer reads go from
/// 287 to 210 thousand over the game's programs; its card time has not been measured on its own, so the
/// release's play set leaves it off.
pub(crate) const PC_JOIN_READS: u32 = 0x0800_0000;
/// Every bit that is not an exact rule.
pub(crate) const PC_BITS: u32 = PC_PLAIN_MUL | PC_NO_OFFSET_BOUND | PC_JOIN_READS;
/// Reads that became part of another read ([`PC_JOIN_READS`]).
pub(crate) static PC_READS_JOINED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Offset bounds taken away without proof ([`PC_NO_OFFSET_BOUND`]).
pub(crate) static PC_BOUNDS_DROPPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `(2^32 - 512)` as an `f32`: the scale of the reciprocal estimate.
const RCP_SCALE: u32 = 0x4F7F_FFFE;

/// Sites reverted in this process, by rule (for the translate tool's summary).
pub(crate) static UDIV_QUOTIENTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static UDIV_REMAINDERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static CLAMPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Medians left alone because a bound is a zero (the order of -0 and +0 in a host's min and max is its own).
pub(crate) static CLAMPS_ZERO_BOUND: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static MASKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static MASKS_CONSTANT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static WATERFALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static BOUNDS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static WATERFALLS_MASKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A waterfall loop over some of the lanes ([`Module::rv_masked_waterfall`]).
struct Masked {
    /// The pass's value, `select(any, WaveReadLaneAt(v, first lane to do), WaveReadLaneFirst(v))`.
    pass: u32,
    /// The per-lane value.
    v: V,
    /// The "still to do" phi and its value from before the loop: the lanes that take part.
    todo: (u32, V),
    /// The pass counter of the lifter's bound on the loop, where it is still there.
    counter: Option<u32>,
    exit: usize,
    /// The carried phis and their values from before the loop.
    carried: Vec<(u32, V)>,
    /// Each `select(served and to do, new, old)` of a carried value, and the value from before the loop.
    taken: Vec<(u32, V)>,
}
/// Waterfall loops left: their body does something a single pass could not repeat exactly.
pub(crate) static WATERFALLS_LEFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

thread_local! {
    /// Sites this thread reverted, every rule together (tests count a shader's own).
    pub(crate) static THREAD_SITES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn count(counter: &std::sync::atomic::AtomicU32) {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    THREAD_SITES.set(THREAD_SITES.get() + 1);
}

/// `dx.op.binary.f32` codes.
const FMAX: i64 = 35;
const FMIN: i64 = 36;
/// `dx.op.binary.i32` codes.
const UMAX: i64 = 39;
const UMIN: i64 = 40;

/// A tree of host minimums and maximums over one variable and constants.
#[derive(Clone, Debug)]
enum MinMax {
    /// The variable, as the float value the tree reads.
    X(V),
    K(f32),
    Min(Box<MinMax>, Box<MinMax>),
    Max(Box<MinMax>, Box<MinMax>),
}

/// The host's `FMin` / `FMax`: a NaN operand gives the other one, and -0 is below +0. (The last holds
/// on the hosts the lowerer trusts with a bare `FMax` / `FMin` of two zeros, `zeros_ordered`; on any
/// other host the rules here take no zero constant, and then two zeros never meet in these trees.)
fn host_min(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        b
    } else if b.is_nan() || a < b || (a == b && a.is_sign_negative()) {
        a
    } else {
        b
    }
}

fn host_max(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        b
    } else if b.is_nan() || a > b || (a == b && a.is_sign_positive()) {
        a
    } else {
        b
    }
}

/// Whether this host's `FMax` / `FMin` take -0 for less than +0, as the console's do: what the lowerer
/// goes by when it leaves its signed-zero fixup off (`Lower::max_min`).
fn zeros_ordered() -> bool {
    crate::emit::lower::host_float_bits() & 1 != 0 || crate::emit::lower::host_is_amd()
}

impl MinMax {
    fn at(&self, x: f32) -> f32 {
        match self {
            Self::X(_) => x,
            Self::K(k) => *k,
            Self::Min(a, b) => host_min(a.at(x), b.at(x)),
            Self::Max(a, b) => host_max(a.at(x), b.at(x)),
        }
    }

    fn constants(&self, into: &mut Vec<f32>) {
        match self {
            Self::X(_) => {}
            Self::K(k) => into.push(*k),
            Self::Min(a, b) | Self::Max(a, b) => {
                a.constants(into);
                b.constants(into);
            }
        }
    }

    fn variable(&self) -> Option<V> {
        match self {
            Self::X(v) => Some(*v),
            Self::K(_) => None,
            Self::Min(a, b) | Self::Max(a, b) => a.variable().or_else(|| b.variable()),
        }
    }
}

/// The float just above `k` (finite, nonzero `k`).
fn float_above(k: f32) -> f32 {
    let bits = k.to_bits();
    f32::from_bits(if k > 0.0 { bits + 1 } else { bits - 1 })
}

/// The float just below `k` (finite, nonzero `k`).
fn float_below(k: f32) -> f32 {
    let bits = k.to_bits();
    f32::from_bits(if k > 0.0 { bits - 1 } else { bits + 1 })
}

/// The pieces of one matched divide: numerator, denominator, the first quotient estimate and the first
/// remainder.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Div {
    x: V,
    y: V,
    q0: V,
    r0: V,
}

impl Module {
    /// `v` behind any bitcast round trips (`bitcast(bitcast(u))` back to `u`'s own type).
    fn rv_plain(&self, mut v: V) -> V {
        loop {
            let V::Inst(i) = v else { return v };
            let Op::Cast(Cast::Bitcast, w) = self.insts[i as usize].op else { return v };
            let V::Inst(j) = w else { return v };
            let Op::Cast(Cast::Bitcast, u) = self.insts[j as usize].op else { return v };
            if self.type_of(u) != self.insts[i as usize].ty {
                return v;
            }
            v = u;
        }
    }

    fn rv_op(&self, v: V) -> Option<&Op> {
        match self.rv_plain(v) {
            V::Inst(i) => Some(&self.insts[i as usize].op),
            _ => None,
        }
    }

    fn rv_is_i32(&self, v: V) -> bool {
        matches!(self.types[self.type_of(v).0 as usize], TypeDef::Int(32))
    }

    fn rv_is_f32(&self, v: V) -> bool {
        matches!(self.types[self.type_of(v).0 as usize], TypeDef::Float)
    }

    /// The operands of an integer `op`, as written.
    fn rv_int_bin(&self, v: V, op: Bin) -> Option<(V, V)> {
        let v = self.rv_plain(v);
        match self.rv_op(v)? {
            &Op::Bin(o, a, b, _) if o == op && self.rv_is_i32(v) => Some((self.rv_plain(a), self.rv_plain(b))),
            _ => None,
        }
    }

    /// `a` where `v` is `a + 1` in either order.
    fn rv_plus_one(&self, v: V) -> Option<V> {
        let (a, b) = self.rv_int_bin(v, Bin::Add)?;
        match (self.int_value(a), self.int_value(b)) {
            (Some(1), None) => Some(b),
            (None, Some(1)) => Some(a),
            _ => None,
        }
    }

    /// The operands of the unsigned high half of a 32 × 32-bit product (`UMul`, element 0).
    fn rv_umulh(&self, v: V) -> Option<(V, V)> {
        let &Op::Extract(pair, 0) = self.rv_op(v)? else { return None };
        let Op::Call(f, args) = self.rv_op(pair)? else { return None };
        if self.funcs.get(*f as usize).is_none_or(|func| func.name != "dx.op.binaryWithTwoOuts.i32") {
            return None;
        }
        if args.len() != 3 || self.int_value(args[0]) != Some(42) {
            return None;
        }
        Some((self.rv_plain(args[1]), self.rv_plain(args[2])))
    }

    fn rv_select(&self, v: V) -> Option<(V, V, V)> {
        match self.rv_op(v)? {
            &Op::Select(c, t, f) => Some((c, self.rv_plain(t), self.rv_plain(f))),
            _ => None,
        }
    }

    /// Whether `c` is `y <= r`, unsigned, in either spelling.
    fn rv_is_ule(&self, c: V, y: V, r: V) -> bool {
        let Some(&Op::Cmp(p, a, b)) = self.rv_op(c) else { return false };
        let (a, b) = (self.rv_plain(a), self.rv_plain(b));
        (p == pred::IULE && a == y && b == r) || (p == pred::IUGE && a == r && b == y)
    }

    /// `y` where `z` is the refined reciprocal estimate of `y`:
    /// `z0 + umulh(z0, (0 - y) * z0)` with `z0 = fptoui(RCP_SCALE * (1.0 / uitofp(y)))`.
    fn rv_reciprocal(&self, z: V) -> Option<V> {
        let (a, b) = self.rv_int_bin(z, Bin::Add)?;
        [(a, b), (b, a)].into_iter().find_map(|(z0, h)| {
            let &Op::Cast(Cast::FpToUi, scaled) = self.rv_op(z0)? else { return None };
            if !self.rv_is_i32(z0) {
                return None;
            }
            // h = umulh(z0, t), t = (0 - y) * z0
            let (h0, h1) = self.rv_umulh(h)?;
            let t = if h0 == z0 {
                h1
            } else if h1 == z0 {
                h0
            } else {
                return None;
            };
            let (t0, t1) = self.rv_int_bin(t, Bin::Mul)?;
            let neg = if t0 == z0 {
                t1
            } else if t1 == z0 {
                t0
            } else {
                return None;
            };
            let (zero, y) = self.rv_int_bin(neg, Bin::Sub)?;
            if self.int_value(zero) != Some(0) || !self.rv_is_i32(y) {
                return None;
            }
            // scaled = RCP_SCALE * rcp, rcp = 1.0 / uitofp(y)
            let scaled = self.rv_plain(scaled);
            let &Op::Bin(Bin::Mul, s0, s1, _) = self.rv_op(scaled)? else { return None };
            if !self.rv_is_f32(scaled) {
                return None;
            }
            let (s0, s1) = (self.rv_plain(s0), self.rv_plain(s1));
            let rcp = match (self.float_bits(s0), self.float_bits(s1)) {
                (Some(RCP_SCALE), None) => s1,
                (None, Some(RCP_SCALE)) => s0,
                _ => return None,
            };
            let f = self.rv_reciprocal_of(rcp)?;
            let &Op::Cast(Cast::UiToFp, of) = self.rv_op(f)? else { return None };
            (self.rv_plain(of) == y).then_some(y)
        })
    }

    /// `f` where `rcp` is the console's `1.0 / f`: the plain float divide, or what the lowerer marked
    /// as its correctly rounded form ([`Module::exact_rcps`]).
    fn rv_reciprocal_of(&self, rcp: V) -> Option<V> {
        let rcp = self.rv_plain(rcp);
        if !self.rv_is_f32(rcp) {
            return None;
        }
        if let V::Inst(i) = rcp {
            if let Some(&f) = self.exact_rcps.get(&i) {
                return Some(self.rv_plain(f));
            }
        }
        // The float divide shares its code with `SDiv`.
        let &Op::Bin(Bin::SDiv, one, f, _) = self.rv_op(rcp)? else { return None };
        (self.float_bits(self.rv_plain(one)) == Some(1.0f32.to_bits())).then_some(self.rv_plain(f))
    }

    /// `(x, y)` where `q0` is the first quotient estimate `umulh(x, reciprocal(y))`.
    fn rv_estimate(&self, q0: V) -> Option<(V, V)> {
        let (a, b) = self.rv_umulh(q0)?;
        [(a, b), (b, a)]
            .into_iter()
            .find_map(|(x, z)| self.rv_reciprocal(z).map(|y| (x, y)))
            .filter(|&(x, _)| self.rv_is_i32(x))
    }

    /// The divide whose first remainder `r0 = x - q0 * y` is `r0`.
    fn rv_first_remainder(&self, r0: V) -> Option<Div> {
        let r0 = self.rv_plain(r0);
        let (x, p) = self.rv_int_bin(r0, Bin::Sub)?;
        let (p0, p1) = self.rv_int_bin(p, Bin::Mul)?;
        [(p0, p1), (p1, p0)].into_iter().find_map(|(q0, y)| {
            (self.rv_estimate(q0)? == (x, y)).then_some(Div { x, y, q0, r0 })
        })
    }

    /// The divide whose remainder after one step, `r0 >= y ? r0 - y : r0`, is `r1`.
    fn rv_second_remainder(&self, r1: V) -> Option<Div> {
        let (c, taken, r0) = self.rv_select(r1)?;
        let d = self.rv_first_remainder(r0)?;
        (self.rv_int_bin(taken, Bin::Sub)? == (d.r0, d.y) && self.rv_is_ule(c, d.y, d.r0)).then_some(d)
    }

    /// The divide whose quotient after one step, `r0 >= y ? q0 + 1 : q0`, is `q1`.
    fn rv_second_quotient(&self, q1: V) -> Option<Div> {
        let (c, taken, q0) = self.rv_select(q1)?;
        if self.rv_plus_one(taken)? != q0 {
            return None;
        }
        let (x, y) = self.rv_estimate(q0)?;
        // The condition names the first remainder.
        let &Op::Cmp(p, a, b) = self.rv_op(c)? else { return None };
        let (a, b) = (self.rv_plain(a), self.rv_plain(b));
        let r0 = match p {
            pred::IULE if a == y => b,
            pred::IUGE if b == y => a,
            _ => return None,
        };
        let d = self.rv_first_remainder(r0)?;
        (d == Div { x, y, q0, r0: d.r0 }).then_some(d)
    }

    /// The second step's condition `y <= r1`, with `r1` the remainder after the first step of `d`.
    fn rv_second_step(&self, c: V, d: Div) -> Option<V> {
        let &Op::Cmp(p, a, b) = self.rv_op(c)? else { return None };
        let (a, b) = (self.rv_plain(a), self.rv_plain(b));
        let r1 = match p {
            pred::IULE if a == d.y => b,
            pred::IUGE if b == d.y => a,
            _ => return None,
        };
        (self.rv_second_remainder(r1)? == d).then_some(r1)
    }

    /// `(divide, true)` where `v` is the final quotient of a reciprocal divide, `(divide, false)` where
    /// it is the final remainder.
    fn rv_divide(&self, v: V) -> Option<(Div, bool)> {
        let (c, taken, kept) = self.rv_select(v)?;
        if let Some(q1) = self.rv_plus_one(taken).filter(|&q1| q1 == kept) {
            let d = self.rv_second_quotient(q1)?;
            self.rv_second_step(c, d)?;
            return Some((d, true));
        }
        let d = self.rv_second_remainder(kept)?;
        let r1 = self.rv_second_step(c, d)?;
        (r1 == kept && self.rv_int_bin(taken, Bin::Sub)? == (r1, d.y)).then_some((d, false))
    }

    /// `v` behind every bitcast between 32-bit types: the value whose bits `v` has.
    fn rv_bits(&self, mut v: V) -> V {
        loop {
            let V::Inst(i) = v else { return v };
            let Op::Cast(Cast::Bitcast, u) = self.insts[i as usize].op else { return v };
            let both = [self.insts[i as usize].ty, self.type_of(u)]
                .iter()
                .all(|t| matches!(self.types[t.0 as usize], TypeDef::Int(32) | TypeDef::Float));
            if !both {
                return v;
            }
            v = u;
        }
    }

    /// The code and operands of a call of the `dx.op` function `name`.
    fn rv_dx(&self, v: V, name: &str) -> Option<(i64, &[V])> {
        let V::Inst(i) = v else { return None };
        let Op::Call(f, args) = &self.insts[i as usize].op else { return None };
        if self.funcs.get(*f as usize).is_none_or(|func| func.name != name) {
            return None;
        }
        Some((self.int_value(*args.first()?)?, &args[1..]))
    }

    /// The value whose bits `c` tests for a NaN: `(bits & 0x7FFFFFFF) > 0x7F800000`, or the host's
    /// `IsNaN`.
    fn rv_nan_test(&self, c: V) -> Option<V> {
        if let Some((8, [f])) = self.rv_dx(c, "dx.op.isSpecialFloat.f32") {
            return Some(self.rv_bits(*f));
        }
        let V::Inst(i) = c else { return None };
        let Op::Cmp(pred::IUGT, abs, inf) = self.insts[i as usize].op else { return None };
        if self.int_value(inf) != Some(0x7F80_0000) {
            return None;
        }
        let V::Inst(a) = abs else { return None };
        let Op::Bin(Bin::And, l, r, _) = self.insts[a as usize].op else { return None };
        match (self.int_value(l), self.int_value(r)) {
            (None, Some(0x7FFF_FFFF)) => Some(self.rv_bits(l)),
            (Some(0x7FFF_FFFF), None) => Some(self.rv_bits(r)),
            _ => None,
        }
    }

    /// `v` as a tree of host minimums and maximums over the value with the bits of `x` and constants
    /// that are not NaN, nor a zero unless `zeros`.
    fn rv_min_max(&self, v: V, x: V, depth: u8, zeros: bool) -> Option<MinMax> {
        if !self.rv_is_f32(v) {
            return None;
        }
        if let Some(bits) = self.float_bits(v) {
            let k = f32::from_bits(bits);
            return (!k.is_nan() && (zeros || k != 0.0)).then_some(MinMax::K(k));
        }
        if self.rv_bits(v) == x {
            return Some(MinMax::X(v));
        }
        let (code, [a, b]) = self.rv_dx(v, "dx.op.binary.f32")? else { return None };
        if depth == 0 || (code != FMIN && code != FMAX) {
            return None;
        }
        let (a, b) = (self.rv_min_max(*a, x, depth - 1, zeros)?, self.rv_min_max(*b, x, depth - 1, zeros)?);
        Some(if code == FMIN { MinMax::Min(Box::new(a), Box::new(b)) } else { MinMax::Max(Box::new(a), Box::new(b)) })
    }

    /// `(x, lo, hi)` where the select `v` is `clamp(x, lo, hi)` with a NaN `x` giving `lo`: its condition
    /// tests `x` for a NaN, both arms are min/max trees over `x` and constants, and the trees are shown to
    /// be that clamp. A tree of minimums and maximums of `x` and constants is, between two neighbouring
    /// constants, either `x` or one constant; so it equals the clamp everywhere once it equals it at every
    /// constant, at one value inside each gap and beyond the outermost constants. Zero constants are
    /// taken only on a host whose minimum and maximum order -0 below +0 ([`zeros_ordered`]), and then
    /// both zeros are among the values compared; on another host they are refused (`Err(true)`): it
    /// orders the two zeros as it likes, so two spellings of one clamp may differ in a zero's sign.
    fn rv_clamp(&self, v: V) -> Result<(V, f32, f32), bool> {
        let V::Inst(i) = v else { return Err(false) };
        let Op::Select(c, nan_arm, arm) = self.insts[i as usize].op else { return Err(false) };
        if !self.rv_is_f32(v) {
            return Err(false);
        }
        let x = self.rv_nan_test(c).ok_or(false)?;
        let zero_bound = |v: V| self.float_bits(v).is_some_and(|bits| bits & 0x7FFF_FFFF == 0);
        let zeros = zeros_ordered();
        let (Some(of_nan), Some(tree)) = (self.rv_min_max(nan_arm, x, 6, zeros), self.rv_min_max(arm, x, 6, zeros)) else {
            // Told apart for the count: a tree that only a zero constant keeps from matching.
            let mut zero = false;
            let mut work = vec![nan_arm, arm];
            let mut budget = 64;
            while let Some(v) = work.pop() {
                budget -= 1;
                if budget == 0 {
                    break;
                }
                zero |= zero_bound(v);
                if let Some((FMIN | FMAX, [a, b])) = self.rv_dx(v, "dx.op.binary.f32") {
                    work.extend([*a, *b]);
                }
            }
            return Err(zero && !zeros);
        };
        let variable = tree.variable().ok_or(false)?;
        let (lo, hi) = (tree.at(f32::NEG_INFINITY), tree.at(f32::INFINITY));
        if !(lo.is_finite() && hi.is_finite() && lo <= hi) || of_nan.at(f32::NAN).to_bits() != lo.to_bits() {
            return Err(false);
        }
        let mut points = vec![
            f32::NEG_INFINITY, f32::INFINITY, f32::MAX, f32::MIN, 0.0, -0.0, f32::MIN_POSITIVE, -f32::MIN_POSITIVE,
            f32::from_bits(1), f32::from_bits(0x8000_0001), 1.0, -1.0,
        ];
        let mut constants = Vec::new();
        tree.constants(&mut constants);
        for k in constants {
            // The floats next to a zero are among the points already.
            if k.is_finite() && k != 0.0 {
                points.extend([k, float_above(k), float_below(k)]);
            }
        }
        let clamp = |x: f32| host_min(host_max(x, lo), hi);
        points
            .iter()
            .all(|&p| tree.at(p).to_bits() == clamp(p).to_bits())
            .then_some((variable, lo, hi))
            .ok_or(false)
    }

    /// Rule 2: `select(isnan(x), ..min/max.., ..min/max..)` that is a clamp becomes
    /// `FMin(FMax(x, lo), hi)`.
    pub(super) fn revert_clamp(&mut self) -> bool {
        let Some(binary) = self.funcs.iter().position(|f| f.name == "dx.op.binary.f32") else { return false };
        if self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let mut plans: Vec<(usize, u32, V, f32, f32)> = Vec::new();
        for (b, block) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &block.body {
                if !matches!(self.insts[i as usize].op, Op::Select(..)) {
                    continue;
                }
                match self.rv_clamp(V::Inst(i)) {
                    Ok((x, lo, hi)) => plans.push((b, i, x, lo, hi)),
                    Err(true) => {
                        CLAMPS_ZERO_BOUND.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(false) => {}
                }
            }
        }
        if plans.is_empty() {
            return false;
        }
        let f32t = self.float();
        let (max, min) = (self.i32(FMAX as u32), self.i32(FMIN as u32));
        for &(b, i, x, lo, hi) in &plans {
            let Some(mut pos) = self.blocks[b].body.iter().position(|&at| at == i) else { continue };
            let (lo, hi) = (self.f32(lo.to_bits()), self.f32(hi.to_bits()));
            let raised = self.rv_insert(b, &mut pos, f32t, Op::Call(binary as u32, vec![max, x, lo]));
            self.insts[i as usize].op = Op::Call(binary as u32, vec![min, raised, hi]);
            count(&CLAMPS);
        }
        true
    }

    /// Rule 3: `Ubfe(width, 0, x)`, the low `width` bits of `x` (what the 24-bit multiplies read of their
    /// operands), is `x` where `x` is proven to fit, and a plain mask of a constant.
    pub(super) fn revert_mask(&mut self) -> bool {
        if !self.funcs.iter().any(|f| f.name == "dx.op.tertiary.i32") || self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let mut plans: Vec<(u32, V, u32, bool)> = Vec::new();
        for (b, block) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &block.body {
                let Some((52, [width, offset, x])) = self.rv_dx(V::Inst(i), "dx.op.tertiary.i32") else { continue };
                let (Some(width @ 1..=31), Some(0)) = (self.int_value(*width), self.int_value(*offset)) else {
                    continue;
                };
                let mask = (1u32 << width) - 1;
                if self.int_value(*x).is_some() {
                    plans.push((i, *x, mask, true));
                } else if self.proven_most_whatever_lane(*x).is_some_and(|most| most <= mask) {
                    plans.push((i, *x, mask, false));
                }
            }
        }
        if plans.is_empty() {
            return false;
        }
        let zero = self.i32(0);
        for &(i, x, mask, constant) in &plans {
            let counter = if constant { &MASKS_CONSTANT } else { &MASKS };
            count(counter);
            self.insts[i as usize].op = if constant {
                let mask = self.i32(mask);
                Op::Bin(Bin::And, x, mask, 0)
            } else {
                Op::Bin(Bin::Or, x, zero, 0)
            };
        }
        true
    }

    /// Rule 5: `UMin(x, K)` is `x` where `x` is proven to be at most `K`.
    pub(super) fn revert_bound(&mut self) -> bool {
        if !self.funcs.iter().any(|f| f.name == "dx.op.binary.i32") || self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let mut plans: Vec<(u32, V)> = Vec::new();
        for (b, block) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &block.body {
                let Some((UMIN, [l, r])) = self.rv_dx(V::Inst(i), "dx.op.binary.i32") else { continue };
                let (x, k) = match (self.int_value(*l), self.int_value(*r)) {
                    (None, Some(k)) => (*l, k as u32),
                    (Some(k), None) => (*r, k as u32),
                    _ => continue,
                };
                if self.proven_most_whatever_lane(x).is_some_and(|most| most <= k) {
                    plans.push((i, x));
                }
            }
        }
        if plans.is_empty() {
            return false;
        }
        let zero = self.i32(0);
        for &(i, x) in &plans {
            self.insts[i as usize].op = Op::Bin(Bin::Or, x, zero, 0);
            count(&BOUNDS);
        }
        true
    }

    /// [`PC_NO_OFFSET_BOUND`]: every `UMin(x, K)` with one of the translator's offset limits for `K` is `x`,
    /// proven or not. Run last: the passes that join neighbouring reads group them by their bounded base
    /// (without the bounds at emission, 324 thousand reads became 268 thousand more single-word ones).
    pub(super) fn pc_drop_offset_bounds(&mut self) -> bool {
        if !self.funcs.iter().any(|f| f.name == "dx.op.binary.i32") || self.blocks.is_empty() {
            return false;
        }
        let mut plans: Vec<(u32, V)> = Vec::new();
        for block in &self.blocks {
            for &i in &block.body {
                let Some((UMIN, [l, r])) = self.rv_dx(V::Inst(i), "dx.op.binary.i32") else { continue };
                let (x, k) = match (self.int_value(*l), self.int_value(*r)) {
                    (None, Some(k)) => (*l, k as u32),
                    (Some(k), None) => (*r, k as u32),
                    _ => continue,
                };
                if matches!(k, 0x7fff_ffc0 | 0x7fff_0000 | 0x07ff_ffff) {
                    plans.push((i, x));
                }
            }
        }
        if plans.is_empty() {
            return false;
        }
        let replace: HashMap<V, V> = plans.iter().map(|&(i, x)| (V::Inst(i), x)).collect();
        for _ in &plans {
            count(&PC_BOUNDS_DROPPED);
        }
        // A bound's operand may itself be a bound (`UMin(UMin(base) + shift)` has an add between, but a
        // bound of a bound is written too).
        let resolve = |mut v: V| {
            for _ in 0..8 {
                match replace.get(&v) {
                    Some(&to) if to != v => v = to,
                    _ => break,
                }
            }
            v
        };
        for b in 0..self.blocks.len() {
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                self.blocks[b].term = Some(Term::CondBr(resolve(c), t, f));
            }
            for at in 0..self.blocks[b].phis.len() + self.blocks[b].body.len() {
                let phis = self.blocks[b].phis.len();
                let i = if at < phis { self.blocks[b].phis[at] } else { self.blocks[b].body[at - phis] };
                map_operands(&mut self.insts[i as usize].op, resolve);
            }
        }
        true
    }

    /// `v` as a sum: its terms that are not constants into `terms`, the constants into `k`. Through adds,
    /// and through an `or` of a constant into bits that are zero (an add written as an or).
    fn pc_addr_sum(&self, v: V, depth: u8, terms: &mut Vec<V>, k: &mut u32) {
        if let Some((32, c)) = self.int_k(v) {
            *k = k.wrapping_add(c as u32);
            return;
        }
        if depth > 0
            && let V::Inst(i) = v
        {
            match self.insts[i as usize].op {
                Op::Bin(Bin::Add, a, b, _) => {
                    self.pc_addr_sum(a, depth - 1, terms, k);
                    self.pc_addr_sum(b, depth - 1, terms, k);
                    return;
                }
                Op::Bin(Bin::Or, a, b, _) => {
                    let split = match (self.int_k(a), self.int_k(b)) {
                        (None, Some((32, c))) => Some((a, c as u32)),
                        (Some((32, c)), None) => Some((b, c as u32)),
                        _ => None,
                    };
                    if let Some((x, c)) = split
                        && (c == 0 || self.low_zero_bits(x) >= 32 - c.leading_zeros())
                    {
                        self.pc_addr_sum(x, depth - 1, terms, k);
                        *k = k.wrapping_add(c);
                        return;
                    }
                }
                _ => {}
            }
        }
        terms.push(v);
    }

    /// [`PC_JOIN_READS`]: in each block, between two writes, the reads of one raw buffer (not written
    /// by the program) whose offsets are the same sum but for a constant, and lie within sixteen bytes,
    /// become one read at the place of the first of them. A word between two of them that none read is
    /// read too. Run last, after the offset bounds are gone: the bound of each read is a different
    /// value and would keep their offsets apart.
    pub(super) fn pc_join_reads(&mut self) -> bool {
        if self.blocks.is_empty() || !self.funcs.iter().any(|f| f.name.starts_with("dx.op.rawBufferLoad.")) {
            return false;
        }
        let effects = self.effects();
        // A read whose result is used whole (a phi, a call) cannot have its words renumbered.
        let mut only_words = vec![true; self.insts.len()];
        for block in &self.blocks {
            for &i in block.phis.iter().chain(&block.body) {
                if matches!(self.insts[i as usize].op, Op::Extract(V::Inst(_), 0..=3)) {
                    continue;
                }
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(src) = v {
                        only_words[src as usize] = false;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = block.term {
                only_words[c as usize] = false;
            }
        }
        struct Read {
            pos: usize,
            inst: u32,
            k: i32,
            width: u32,
            addr: V,
        }
        let i32_ty = self.int(32);
        // (read, word) to (the joined read, its word).
        let mut words_of: HashMap<(u32, u32), (u32, u32)> = HashMap::default();
        for b in 0..self.blocks.len() {
            let mut region = 0u32;
            let mut order: Vec<(u32, V, u32, Vec<V>)> = Vec::new();
            let mut groups: HashMap<(u32, V, u32, Vec<V>), Vec<Read>> = HashMap::default();
            for (pos, &i) in self.blocks[b].body.iter().enumerate() {
                if self.has_effect(&effects, i) {
                    region += 1;
                    continue;
                }
                if !only_words[i as usize] {
                    continue;
                }
                let Some((f, args, _)) = self.raw_srv_load(i) else { continue };
                let [_, handle, index, element, mask, align] = args else { continue };
                if !matches!(element, V::Const(c) if matches!(self.consts[*c as usize].1, Const::Undef))
                    || self.int_k(*align) != Some((32, 4))
                {
                    continue;
                }
                let width = match self.int_k(*mask) {
                    Some((8, 1)) => 1,
                    Some((8, 3)) => 2,
                    Some((8, 7)) => 3,
                    _ => continue,
                };
                let (mut terms, mut k) = (Vec::new(), 0u32);
                self.pc_addr_sum(*index, 6, &mut terms, &mut k);
                terms.sort_unstable();
                let key = (region, *handle, f, terms);
                let read = Read { pos, inst: i, k: k as i32, width, addr: *index };
                match groups.get_mut(&key) {
                    Some(list) => list.push(read),
                    None => {
                        order.push(key.clone());
                        groups.insert(key, vec![read]);
                    }
                }
            }
            let body_len = self.blocks[b].body.len();
            let mut removed = vec![false; body_len];
            let mut inserted: Vec<(usize, u32)> = Vec::new();
            for key in order {
                let Some(mut reads) = groups.remove(&key) else { continue };
                if reads.len() < 2 {
                    continue;
                }
                reads.sort_by_key(|r| (r.k, std::cmp::Reverse(r.width), r.pos));
                let mut used = vec![false; reads.len()];
                for first in 0..reads.len() {
                    if used[first] {
                        continue;
                    }
                    let start = i64::from(reads[first].k);
                    let mut end = start + 4 * i64::from(reads[first].width);
                    let mut run = vec![first];
                    for next in first + 1..reads.len() {
                        if used[next] {
                            continue;
                        }
                        let from = i64::from(reads[next].k);
                        let to = from + 4 * i64::from(reads[next].width);
                        if from > end + 4 {
                            break;
                        }
                        if (from - start) % 4 != 0 || to - start > 16 {
                            continue;
                        }
                        end = end.max(to);
                        run.push(next);
                    }
                    if run.len() < 2 {
                        continue;
                    }
                    let words = ((end - start) / 4) as u32;
                    let anchor = *run.iter().min_by_key(|&&r| reads[r].pos).expect("a run has reads");
                    let (anchor_inst, anchor_pos, anchor_k, anchor_addr) =
                        (reads[anchor].inst, reads[anchor].pos, i64::from(reads[anchor].k), reads[anchor].addr);
                    // The first read's own offset is there before it; the run's lowest offset is that
                    // less a constant.
                    let addr = if anchor_k == start {
                        anchor_addr
                    } else {
                        let back = self.i32((start - anchor_k) as i32 as u32);
                        let id = self.insts.len() as u32;
                        self.insts.push(Inst { ty: i32_ty, op: Op::Bin(Bin::Add, anchor_addr, back, 0) });
                        inserted.push((anchor_pos, id));
                        V::Inst(id)
                    };
                    let mask = self.i8(((1u32 << words) - 1) as u8);
                    if let Op::Call(_, args) = &mut self.insts[anchor_inst as usize].op {
                        args[2] = addr;
                        args[4] = mask;
                    }
                    for &r in &run {
                        used[r] = true;
                        let read = &reads[r];
                        let word0 = ((i64::from(read.k) - start) / 4) as u32;
                        if read.inst != anchor_inst {
                            removed[read.pos] = true;
                            count(&PC_READS_JOINED);
                        }
                        for w in 0..read.width {
                            if read.inst != anchor_inst || word0 != 0 {
                                words_of.insert((read.inst, w), (anchor_inst, word0 + w));
                            }
                        }
                    }
                }
            }
            if inserted.is_empty() && !removed.iter().any(|&r| r) {
                continue;
            }
            inserted.sort_by_key(|&(pos, _)| pos);
            let old = std::mem::take(&mut self.blocks[b].body);
            let mut body = Vec::with_capacity(old.len() + inserted.len());
            let mut next = inserted.into_iter().peekable();
            for (pos, i) in old.into_iter().enumerate() {
                while let Some(&(at, id)) = next.peek()
                    && at == pos
                {
                    body.push(id);
                    next.next();
                }
                if !removed[pos] {
                    body.push(i);
                }
            }
            self.blocks[b].body = body;
        }
        if words_of.is_empty() {
            return false;
        }
        for inst in &mut self.insts {
            if let Op::Extract(V::Inst(src), w) = inst.op
                && let Some(&(to, word)) = words_of.get(&(src, w))
            {
                inst.op = Op::Extract(V::Inst(to), word);
            }
        }
        true
    }

    /// Whether instruction `i` computes the same from the same operands whenever and for whichever lanes
    /// it runs, and changes nothing: arithmetic, and reads through the `dx.op` calls that only read.
    /// Not group memory (another thread may write it between two passes), not anything that looks at
    /// other lanes.
    fn rv_repeatable(&self, i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) => true,
            Op::Call(f, args) => {
                let Some(func) = self.funcs.get(*f as usize) else { return false };
                // The derivatives (unary 83 to 86) are declared like arithmetic and read the neighbouring lanes.
                let derivative = func.name.starts_with("dx.op.unary.")
                    && !matches!(args.first().and_then(|&code| self.int_value(code)), Some(code) if !(83..=86).contains(&code));
                let lanes = func.name.starts_with("dx.op.wave") || func.name.starts_with("dx.op.quad");
                !derivative && !lanes && matches!(effect(func), Effect::Pure | Effect::Reads)
            }
            _ => false,
        }
    }

    /// The waterfall loop that is block `l`, if it is one that a single pass replaces exactly:
    /// `(first-lane read, value, exit block, carried values)`.
    ///
    /// The shape (AMD's `SIInsertWaterfall.cpp`, and upstream LLVM's loop for a per-lane operand of an
    /// instruction that wants it the same for the whole wave), as the lifter writes it: one block that
    /// loops to itself; `r = WaveReadLaneFirst(v)`; the lanes where `r == v` leave, the others go round
    /// again. Every value the loop carries is `select(r == v, new, old)`: a lane keeps what it came in
    /// with until its own pass. So for each lane the only pass that counts is the one it leaves in,
    /// where `r` is its own `v` and every carried value is still the one from before the loop. Running
    /// the body once with `r := v` gives every lane exactly those values, provided the body is
    /// [`Self::rv_repeatable`] (then a pass a lane does not leave in has no effect at all).
    ///
    /// A reverted waterfall over some lanes inside the body ([`Self::rv_guarded_reads`] with this
    /// loop's `r == v` for a guard) does not stand in the way: its `select(r == v, own, fallback)` is
    /// `own` in a lane's own pass, and that is all the one pass keeps of it.
    #[allow(clippy::type_complexity)]
    fn rv_waterfall(&self, l: usize, preds: &[Vec<usize>]) -> Result<(u32, V, usize, Vec<(V, V)>, Vec<u32>), bool> {
        let block = &self.blocks[l];
        let Some(Term::CondBr(V::Inst(c), exit, again)) = block.term else { return Err(false) };
        if again != l || exit == l || !block.body.contains(&c) {
            return Err(false);
        }
        let Op::Cmp(pred::EQ, a, b) = self.insts[c as usize].op else { return Err(false) };
        let first_lane = |r: V, v: V| -> Option<u32> {
            let V::Inst(ri) = r else { return None };
            let (118, [of]) = self.rv_dx(r, "dx.op.waveReadLaneFirst.i32")? else { return None };
            (*of == v && block.body.contains(&ri)).then_some(ri)
        };
        let Some((r, v)) = first_lane(a, b).map(|r| (r, b)).or_else(|| first_lane(b, a).map(|r| (r, a))) else {
            return Err(false);
        };
        // From here on it is a waterfall; what follows decides whether one pass replaces it.
        let inside = |x: V| matches!(x, V::Inst(i) if block.body.contains(&i) || block.phis.contains(&i));
        if self.pixel || inside(v) || preds[l].len() != 2 || !preds[l].contains(&l) {
            return Err(true);
        }
        let mut carried = Vec::new();
        for &p in &block.phis {
            let Op::Phi(incoming) = &self.insts[p as usize].op else { return Err(true) };
            let (mut before, mut back) = (None, None);
            for &(value, from) in incoming {
                if from == l {
                    back = Some(value);
                } else {
                    before = Some(value);
                }
            }
            let (Some(before), Some(back), 2) = (before, back, incoming.len()) else { return Err(true) };
            carried.push((V::Inst(p), before));
            if back == V::Inst(p) {
                continue;
            }
            // select(r == v, new, old): the lane's own pass gives `new`.
            let V::Inst(s) = back else { return Err(true) };
            match self.insts[s as usize].op {
                Op::Select(V::Inst(sc), new, old) if sc == c && old == V::Inst(p) && block.body.contains(&s) => {
                    carried.push((back, new));
                }
                _ => return Err(true),
            }
        }
        let Some((owns, fallbacks, _)) = self.rv_guarded_reads(l, None, |g| g == V::Inst(c)) else { return Err(true) };
        let repeatable = block.body.iter().all(|&i| i == r || fallbacks.contains(&i) || self.rv_repeatable(i));
        if repeatable && !fallbacks.contains(&r) { Ok((r, v, exit, carried, owns.into_iter().collect())) } else { Err(true) }
    }

    /// The instructions that make `any` "a lane where `of` holds is running" and `lane` "the lowest
    /// such lane" from `WaveActiveBallot(of)`, as the lifter writes them (`first_lane` in `lower.rs`):
    /// from the ballot's first word alone where the host's waves have at most 32 lanes (the second
    /// word is folded away then), else from its first two. `None` where they are not that.
    fn rv_lowest_lane(&self, any: V, lane: V, of: V) -> Option<Vec<u32>> {
        // Word `n` of the ballot: the extract and the ballot.
        let word = |w: V, n: u32| -> Option<[u32; 2]> {
            let V::Inst(wi) = w else { return None };
            let Op::Extract(ballot, k) = self.insts[wi as usize].op else { return None };
            let V::Inst(bi) = ballot else { return None };
            let over = matches!(self.rv_dx(ballot, "dx.op.waveActiveBallot"), Some((116, [x])) if *x == of);
            (k == n && over).then_some([wi, bi])
        };
        // The ballot word `c` tests for a lane: `word != 0`.
        let some_in = |c: V| -> Option<(u32, V)> {
            let V::Inst(ci) = c else { return None };
            match self.insts[ci as usize].op {
                Op::Cmp(pred::NE, w, zero) if self.int_value(zero) == Some(0) => Some((ci, w)),
                _ => None,
            }
        };
        let lowest_in = |x: V, w: V| -> Option<u32> {
            let V::Inst(xi) = x else { return None };
            matches!(self.rv_dx(x, "dx.op.unaryBits.i32"), Some((32, [y])) if *y == w).then_some(xi)
        };
        if let Some((any_i, lo)) = some_in(any) {
            let [word_i, ballot_i] = word(lo, 0)?;
            return Some(vec![any_i, word_i, ballot_i, lowest_in(lane, lo)?]);
        }
        let V::Inst(any_i) = any else { return None };
        let Op::Bin(Bin::Or, in_lo, in_hi, _) = self.insts[any_i as usize].op else { return None };
        let ((lo_i, lo), (hi_i, hi)) = (some_in(in_lo)?, some_in(in_hi)?);
        let V::Inst(lane_i) = lane else { return None };
        let Op::Select(c, low, high) = self.insts[lane_i as usize].op else { return None };
        let V::Inst(high_i) = high else { return None };
        let Op::Bin(Bin::Add, x, y, _) = self.insts[high_i as usize].op else { return None };
        let high_of = match (self.int_value(x), self.int_value(y)) {
            (Some(32), None) => y,
            (None, Some(32)) => x,
            _ => return None,
        };
        if c != in_lo {
            return None;
        }
        let ([w0, b0], [w1, b1]) = (word(lo, 0)?, word(hi, 1)?);
        Some(vec![any_i, lo_i, hi_i, lane_i, high_i, w0, b0, w1, b1, lowest_in(low, lo)?, lowest_in(high_of, hi)?])
    }

    /// `p` as "what `x` is in the lowest lane where `of` holds, and in the wave's first lane where it
    /// holds in none": `select(any, WaveReadLaneAt(x, select(any, lowest lane, _)), WaveReadLaneFirst(x))`.
    /// `(x, the instructions it is made of, p among them)`.
    fn rv_first_lane_read(&self, p: V, of: V) -> Option<(V, Vec<u32>)> {
        let V::Inst(pi) = p else { return None };
        let Op::Select(any, at, first) = self.insts[pi as usize].op else { return None };
        let (V::Inst(at_i), V::Inst(first_i)) = (at, first) else { return None };
        let (117, [read, lane]) = self.rv_dx(at, "dx.op.waveReadLaneAt.i32")? else { return None };
        let V::Inst(lane_i) = *lane else { return None };
        let Op::Select(lane_any, lane_first, _) = self.insts[lane_i as usize].op else { return None };
        let (118, [first_of]) = self.rv_dx(first, "dx.op.waveReadLaneFirst.i32")? else { return None };
        if read != first_of || lane_any != any {
            return None;
        }
        let mut made_of = self.rv_lowest_lane(any, lane_first, of)?;
        made_of.extend([pi, at_i, first_i, lane_i]);
        Some((*read, made_of))
    }

    /// What reverting a waterfall over some lanes leaves in block `l`, for the loop around it: each
    /// `select(guard, own, f)` with `f` the [`Self::rv_first_lane_read`] of a value over a guard
    /// `is_guard` accepts (a lane where the guard holds has its own value, another the one of the
    /// first lane where it holds). `(the selects, the instructions of their reads, the values read)`;
    /// `None` where an instruction of a read is used by anything but its read and its select's
    /// fallback arm. `form`: only reads made of this many instructions count (the form for waves of
    /// up to 32 lanes has fewer than the one for 64: a loop and a read inside it must not differ in
    /// which lanes their ballots see).
    #[allow(clippy::type_complexity)]
    fn rv_guarded_reads(
        &self,
        l: usize,
        form: Option<usize>,
        is_guard: impl Fn(V) -> bool,
    ) -> Option<(HashSet<u32>, HashSet<u32>, Vec<V>)> {
        let body = &self.blocks[l].body;
        let (mut selects, mut made_of, mut read) = (HashSet::default(), HashSet::default(), Vec::new());
        for &i in body {
            let Op::Select(guard, _, f) = self.insts[i as usize].op else { continue };
            if !is_guard(guard) {
                continue;
            }
            let Some((x, parts)) = self.rv_first_lane_read(f, guard) else { continue };
            if !parts.iter().all(|part| body.contains(part)) || form.is_some_and(|n| n != parts.len()) {
                continue;
            }
            selects.insert(i);
            made_of.extend(parts);
            read.push(x);
        }
        if made_of.is_empty() {
            return Some((selects, made_of, read));
        }
        let mut elsewhere = false;
        for block in &self.blocks {
            if let Some(Term::CondBr(V::Inst(c), ..)) = block.term {
                elsewhere |= made_of.contains(&c);
            }
            for &i in block.phis.iter().chain(&block.body) {
                if made_of.contains(&i) {
                    continue;
                }
                // A select of these reads its fallback in the third place only: its guard and its
                // own value are not made of a fallback.
                if selects.contains(&i) {
                    if let Op::Select(guard, own, _) = self.insts[i as usize].op {
                        elsewhere |= [guard, own].iter().any(|x| matches!(x, V::Inst(d) if made_of.contains(d)));
                    }
                    continue;
                }
                for_each_operand(&self.insts[i as usize].op, |x| {
                    elsewhere |= matches!(x, V::Inst(d) if made_of.contains(&d));
                });
            }
        }
        (!elsewhere).then_some((selects, made_of, read))
    }

    /// The conjuncts of `c`, a tree of `and`s in block `l` (at most six; more is `None`).
    fn rv_all_of(&self, c: V, l: usize) -> Option<Vec<V>> {
        let (mut parts, mut work) = (Vec::new(), vec![c]);
        while let Some(x) = work.pop() {
            if let V::Inst(i) = x
                && self.blocks[l].body.contains(&i)
                && let Op::Bin(Bin::And, a, b, _) = self.insts[i as usize].op
            {
                work.extend([a, b]);
                continue;
            }
            if !parts.contains(&x) {
                parts.push(x);
            }
            if parts.len() > 6 {
                return None;
            }
        }
        Some(parts)
    }

    /// The waterfall loop over some of the lanes that is block `l`, if a single pass replaces it exactly.
    ///
    /// The shape, as the lifter writes the console's loop inside a branch it has flattened: one block
    /// that loops to itself and carries `todo`, a lane's "still to do" (from before the loop: whether
    /// the lane takes part at all). A pass takes the value of the first lane still to do,
    /// `p = WaveReadLaneAt(v, FirstbitLo(WaveActiveBallot(todo)))` (`WaveReadLaneFirst(v)` when no lane
    /// is to do); the lanes to do whose `v` is `p` are served: each carried value becomes
    /// `select(p == v && todo, new, old)`; a lane goes round again while it was to do and was not served
    /// (and, where the lifter's bound is still there, the pass count is below it), and is then still to do.
    ///
    /// Why one pass is the same. A lane that does not take part leaves after its first pass with every
    /// carried value as it came in. A lane that takes part is served in exactly one pass, the one where
    /// `p` is its own `v` (the first lane to do always serves itself, so at least one lane leaves each
    /// pass and there are no more passes than lanes: the bound, 256 or more, is never reached), and
    /// until then its carried values are the ones from before the loop. So with a body that is
    /// [`Self::rv_repeatable`], each carried value after the loop is
    /// `select(takes part, new computed from the lane's own v, value from before)`.
    ///
    /// A lane that does not take part runs one pass, the first, and computes the body there from
    /// that pass's `p` (the value of the first lane that does take part; of the wave's first lane when
    /// none does). The one pass keeps exactly that: its value is
    /// `select(takes part, v, p of the first pass)`, where "p of the first pass" is the loop's own
    /// `p` with `todo` as it was before the loop. So every lane computes the body from the very value
    /// it computed it from in its last pass in the loop: whatever the body gives is the same for every
    /// lane (also where it is read after the loop), and no lane makes a descriptor from a value that
    /// no lane made one from before.
    fn rv_masked_waterfall(&self, l: usize, preds: &[Vec<usize>]) -> Result<Masked, bool> {
        let block = &self.blocks[l];
        let Some(Term::CondBr(cont, again, exit)) = block.term else { return Err(false) };
        if again != l || exit == l {
            return Err(false);
        }
        let in_body = |x: V| matches!(x, V::Inst(i) if block.body.contains(&i));
        let phi_of = |x: V| match x {
            V::Inst(i) if block.phis.contains(&i) => Some(i),
            _ => None,
        };
        let incoming = |p: u32| -> Option<(V, V)> {
            let Op::Phi(incoming) = &self.insts[p as usize].op else { return None };
            let before = incoming.iter().find(|&&(_, from)| from != l)?.0;
            let back = incoming.iter().find(|&&(_, from)| from == l)?.0;
            (incoming.len() == 2).then_some((before, back))
        };
        let Some(parts) = self.rv_all_of(cont, l) else { return Err(false) };
        // The lane's "still to do", and "the pass did not serve it".
        let mut todo = None;
        let mut served = None;
        let mut counter = None;
        for &part in &parts {
            let V::Inst(i) = part else { return Err(false) };
            if phi_of(part).is_some() {
                if todo.replace(i).is_some() {
                    return Err(false);
                }
                continue;
            }
            if !in_body(part) {
                return Err(false);
            }
            match self.insts[i as usize].op {
                // The lifter's bound: `count + 1 < K`.
                Op::Cmp(pred::IULT, next, k) => {
                    let (Some(k), Some(phi)) = (self.int_value(k), self.rv_plus_one(next).and_then(phi_of)) else {
                        return Err(false);
                    };
                    let Some((from, back)) = incoming(phi) else { return Err(false) };
                    if (k as u32) < 256 || self.int_value(from) != Some(0) || back != next || counter.replace(phi).is_some() {
                        return Err(false);
                    }
                }
                _ => {
                    if served.replace(part).is_some() {
                        return Err(false);
                    }
                }
            }
        }
        let (Some(todo), Some(not_served)) = (todo, served) else { return Err(false) };
        // not served: `select(served, !todo, true)` (with `todo` beside it that is `!served`), or `!served`.
        let is_true = |x: V| self.int_value(x).is_some_and(|k| k & 1 != 0);
        let not_of = |x: V| -> Option<V> {
            let V::Inst(i) = x else { return None };
            match self.insts[i as usize].op {
                Op::Bin(Bin::Xor, a, b, _) if is_true(b) => Some(a),
                Op::Bin(Bin::Xor, a, b, _) if is_true(a) => Some(b),
                _ => None,
            }
        };
        let V::Inst(ns) = not_served else { return Err(false) };
        let served = match self.insts[ns as usize].op {
            Op::Select(c, t, f) if is_true(f) && not_of(t) == Some(V::Inst(todo)) => c,
            _ => match not_of(not_served) {
                Some(c) => c,
                None => return Err(false),
            },
        };
        let V::Inst(served_i) = served else { return Err(false) };
        let Op::Cmp(pred::EQ, a, b) = self.insts[served_i as usize].op else { return Err(false) };
        // The pass's value and the per-lane value it is compared with.
        let pass_of = |p: V, v: V| -> Option<u32> {
            let V::Inst(pi) = p else { return None };
            let (x, _) = self.rv_first_lane_read(p, V::Inst(todo))?;
            (x == v && in_body(p)).then_some(pi)
        };
        let Some((pass, v)) = pass_of(a, b).map(|p| (p, b)).or_else(|| pass_of(b, a).map(|p| (p, a))) else {
            return Err(false);
        };
        // From here on it is such a waterfall; what follows decides whether one pass replaces it.
        // (`LARP_REVERT_WHY=1` prints which check left a loop: a number in the order of the checks below.)
        let left = |check: u32| -> Result<Masked, bool> {
            if std::env::var_os("LARP_REVERT_WHY").is_some() {
                eprintln!("revert: waterfall over some lanes in block {l} left by check {check}");
            }
            Err(true)
        };
        let inside = |x: V| in_body(x) || phi_of(x).is_some();
        let Some((held, todo_back)) = incoming(todo) else { return left(1) };
        if self.pixel || inside(v) || inside(held) || preds[l].len() != 2 || !preds[l].contains(&l) {
            return left(2);
        }
        // todo after the pass: todo and not served.
        let both = |x: V, p: V, q: V| {
            self.rv_all_of(x, l).is_some_and(|parts| parts.len() == 2 && parts.contains(&p) && parts.contains(&q))
        };
        // (Or "not served" alone: a lane that goes round again was to do and was not served, and for
        // such a lane the two are the same, true. What the others carry round is never read: the
        // phi's value after the loop is the one of the lane's last pass.)
        if todo_back != not_served && !both(todo_back, V::Inst(todo), not_served) {
            return left(3);
        }
        let (mut carried, mut taken) = (Vec::new(), Vec::new());
        for &p in &block.phis {
            if p == todo || Some(p) == counter {
                continue;
            }
            let Some((before, back)) = incoming(p) else { return left(4) };
            carried.push((p, before));
            if back == V::Inst(p) {
                continue;
            }
            let V::Inst(s) = back else { return left(5) };
            match self.insts[s as usize].op {
                Op::Select(take, _, old) if old == V::Inst(p) && in_body(back) && both(take, served, V::Inst(todo)) => {
                    taken.push((s, before));
                }
                _ => return left(6),
            }
        }
        // The body: what steers the loop (everything computed from `todo`, the counter or the other
        // lanes) and what the pass computes for a lane. The second must not read the first, except
        // the carried selects their condition; `from_pass` is what differs with the pass's value.
        //
        // A reverted waterfall over some lanes inside the body, one that ran for the lanes this loop
        // serves in a pass (`guard`: served and to do), has left `select(guard, own, fallback)` with
        // `fallback` the value in the lowest lane of the guard's ballot. In a lane's last pass that
        // select is: `own` where the lane takes part (its own pass); else the fallback of the first
        // pass, read from the first lane that takes part (it serves itself in the first pass, so it
        // is the guard's lowest lane there). The one pass gives the same: there the guard holds in
        // every lane that takes part, the lowest of which is that same lane, and what is read from
        // it is its value of its own pass in both. So such a select is a value like any the pass
        // computes, though what it is made of looks at the lanes.
        let form = self.rv_first_lane_read(V::Inst(pass), V::Inst(todo)).map(|(_, parts)| parts.len());
        let Some((owns, fallbacks, reads)) = self.rv_guarded_reads(l, form, |g| both(g, served, V::Inst(todo))) else {
            return left(11);
        };
        if fallbacks.contains(&pass) {
            return left(12);
        }
        let mut steering: HashSet<u32> = [todo].into_iter().chain(counter).collect();
        let mut from_pass: HashSet<u32> = HashSet::default();
        for &i in &block.body {
            let op = &self.insts[i as usize].op;
            if i == pass {
                from_pass.insert(i);
                continue;
            }
            if fallbacks.contains(&i) {
                continue;
            }
            if owns.contains(&i) {
                let Op::Select(_, own, _) = *op else { return left(13) };
                if matches!(own, V::Inst(n) if steering.contains(&n)) {
                    return left(14);
                }
                continue;
            }
            if taken.iter().any(|&(s, _)| s == i) {
                let Op::Select(_, new, _) = *op else { return left(7) };
                if matches!(new, V::Inst(n) if steering.contains(&n)) {
                    return left(8);
                }
                continue;
            }
            let lanes = matches!(op, Op::Call(f, _) if self.funcs.get(*f as usize).is_some_and(|f| {
                matches!(f.name.as_str(), "dx.op.waveActiveBallot" | "dx.op.waveReadLaneAt.i32" | "dx.op.waveReadLaneFirst.i32")
            }));
            let (mut steers, mut passes) = (lanes, false);
            for_each_operand(op, |x| {
                if let V::Inst(d) = x {
                    steers |= steering.contains(&d);
                    passes |= from_pass.contains(&d);
                }
            });
            if !lanes && !self.rv_repeatable(i) {
                return left(9);
            }
            if steers {
                steering.insert(i);
            } else if passes {
                from_pass.insert(i);
            }
        }
        if reads.iter().any(|&x| matches!(x, V::Inst(d) if steering.contains(&d))) {
            return left(15);
        }
        // Nothing that steers the loop is read after the loop (the lanes' last passes differ there
        // in ways the one pass does not keep: the counter, the ballot of the lanes still to do).
        // `todo` itself is, in a lane's last pass, what it was before the loop for that lane.
        let _ = &from_pass;
        let stays: HashSet<u32> = steering.iter().copied().filter(|&i| i != todo).collect();
        let mut leaves = false;
        for (b, other) in self.blocks.iter().enumerate() {
            if b == l {
                continue;
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = other.term {
                leaves |= stays.contains(&c);
            }
            for &i in other.phis.iter().chain(&other.body) {
                for_each_operand(&self.insts[i as usize].op, |x| {
                    leaves |= matches!(x, V::Inst(d) if stays.contains(&d));
                });
            }
        }
        if leaves {
            return left(10);
        }
        Ok(Masked { pass, v, todo: (todo, held), counter, exit, carried, taken })
    }

    /// Rule 4: every waterfall loop [`Self::rv_waterfall`] or [`Self::rv_masked_waterfall`] accepts
    /// becomes its body, once, with each lane's own value; descriptors made in it are marked as
    /// differing between lanes.
    pub(super) fn revert_waterfall(&mut self) -> bool {
        if !self.funcs.iter().any(|f| f.name == "dx.op.waveReadLaneFirst.i32") || self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let (_, preds, _) = self.analyze();
        let mut plans = Vec::new();
        let mut masked = Vec::new();
        for l in 0..self.blocks.len() {
            if !reached[l] {
                continue;
            }
            match self.rv_waterfall(l, &preds) {
                Ok(plan) => plans.push((l, plan)),
                Err(true) => {
                    WATERFALLS_LEFT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(false) => match self.rv_masked_waterfall(l, &preds) {
                    Ok(plan) => masked.push((l, plan)),
                    Err(true) => {
                        WATERFALLS_LEFT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(false) => {}
                },
            }
        }
        if plans.is_empty() && masked.is_empty() {
            return false;
        }
        let zero = self.i32(0);
        let differs = self.bool(true);
        let mut replace: HashMap<V, V> = HashMap::default();
        for (l, plan) in masked {
            // p of the first pass, then the pass's value itself: the lane's own where it takes part.
            let (ty, op) = (self.insts[plan.pass as usize].ty, self.insts[plan.pass as usize].op.clone());
            let mut at = self.blocks[l].body.iter().position(|&i| i == plan.pass).expect("the pass's value is in the block");
            let first_pass = self.rv_insert(l, &mut at, ty, op);
            self.insts[plan.pass as usize].op = Op::Select(plan.todo.1, plan.v, first_pass);
            for &(s, before) in &plan.taken {
                let Op::Select(_, new, _) = self.insts[s as usize].op else { unreachable!("a carried select") };
                self.insts[s as usize].op = Op::Select(plan.todo.1, new, before);
            }
            self.blocks[l].phis.clear();
            self.blocks[l].term = Some(Term::Br(plan.exit));
            replace.extend(plan.carried.iter().map(|&(p, before)| (V::Inst(p), before)));
            replace.insert(V::Inst(plan.todo.0), plan.todo.1);
            if let Some(counter) = plan.counter {
                replace.insert(V::Inst(counter), zero);
            }
            for at in 0..self.blocks[l].body.len() {
                let i = self.blocks[l].body[at] as usize;
                let heap = matches!(&self.insts[i].op, Op::Call(f, args)
                    if args.len() == 4 && self.funcs.get(*f as usize).is_some_and(|f| f.name == "dx.op.createHandleFromHeap"));
                if let (true, Op::Call(_, args)) = (heap, &mut self.insts[i].op) {
                    args[3] = differs;
                }
            }
            count(&WATERFALLS_MASKED);
        }
        for (l, (r, v, exit, carried, owns)) in plans {
            for own in owns {
                if let Op::Select(guard, value, _) = self.insts[own as usize].op {
                    self.insts[own as usize].op = Op::Select(guard, value, value);
                }
            }
            self.insts[r as usize].op = Op::Bin(Bin::Or, v, zero, 0);
            self.blocks[l].phis.clear();
            self.blocks[l].term = Some(Term::Br(exit));
            replace.extend(carried);
            for at in 0..self.blocks[l].body.len() {
                let i = self.blocks[l].body[at] as usize;
                let heap = matches!(&self.insts[i].op, Op::Call(f, args)
                    if args.len() == 4 && self.funcs.get(*f as usize).is_some_and(|f| f.name == "dx.op.createHandleFromHeap"));
                if let (true, Op::Call(_, args)) = (heap, &mut self.insts[i].op) {
                    args[3] = differs;
                }
            }
            count(&WATERFALLS);
        }
        // A carried value's replacement may itself be a carried value of the same or another loop.
        let resolve = |mut v: V| {
            for _ in 0..64 {
                match replace.get(&v) {
                    Some(&to) if to != v => v = to,
                    _ => break,
                }
            }
            v
        };
        for b in 0..self.blocks.len() {
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                self.blocks[b].term = Some(Term::CondBr(resolve(c), t, f));
            }
            for at in 0..self.blocks[b].phis.len() + self.blocks[b].body.len() {
                let phis = self.blocks[b].phis.len();
                let i = if at < phis { self.blocks[b].phis[at] } else { self.blocks[b].body[at - phis] };
                map_operands(&mut self.insts[i as usize].op, resolve);
            }
        }
        true
    }

    /// Puts `ty op` before position `*pos` of `block` and moves `*pos` past it.
    fn rv_insert(&mut self, block: usize, pos: &mut usize, ty: Ty, op: Op) -> V {
        let id = self.insts.len() as u32;
        self.insts.push(Inst { ty, op });
        self.blocks[block].body.insert(*pos, id);
        *pos += 1;
        V::Inst(id)
    }

    /// Rule 1: every final quotient and remainder of a reciprocal divide becomes `udiv` / `urem`.
    pub(super) fn revert_udiv(&mut self) -> bool {
        let scale = (0..self.consts.len() as u32).any(|k| self.float_bits(V::Const(k)) == Some(RCP_SCALE));
        if !scale || self.blocks.is_empty() {
            return false;
        }
        let reached = self.reached();
        let mut plans: Vec<(usize, u32, Div, bool)> = Vec::new();
        for (b, block) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &block.body {
                if !matches!(self.insts[i as usize].op, Op::Select(..)) || !self.rv_is_i32(V::Inst(i)) {
                    continue;
                }
                if let Some((d, quotient)) = self.rv_divide(V::Inst(i)) {
                    if self.int_value(d.y) != Some(0) {
                        plans.push((b, i, d, quotient));
                    }
                }
            }
        }
        if plans.is_empty() {
            return false;
        }
        let (i1, i32t) = (self.int(1), self.int(32));
        let (zero, one, two) = (self.i32(0), self.i32(1), self.i32(2));
        // UMax.
        let umax_ty = self.func_ty(i32t, vec![i32t; 3]);
        let V::Func(umax) = self.function("dx.op.binary.i32", umax_ty, Some(Attr::ReadNone), false) else {
            return false;
        };
        let umax_code = self.i32(UMAX as u32);
        for &(b, i, d, quotient) in &plans {
            let op = if quotient { Bin::UDiv } else { Bin::URem };
            let counter = if quotient { &UDIV_QUOTIENTS } else { &UDIV_REMAINDERS };
            count(counter);
            if self.int_value(d.y).is_some() {
                self.insts[i as usize].op = Op::Bin(op, d.x, d.y, 0);
                continue;
            }
            let Some(mut pos) = self.blocks[b].body.iter().position(|&at| at == i) else { continue };
            let by_zero = self.rv_insert(b, &mut pos, i1, Op::Cmp(pred::EQ, d.y, zero));
            let safe = self.rv_insert(b, &mut pos, i32t, Op::Call(umax, vec![umax_code, d.y, one]));
            let divided = self.rv_insert(b, &mut pos, i32t, Op::Bin(op, d.x, safe, 0));
            // The console's value for a zero divisor.
            let console = if quotient {
                let none = self.rv_insert(b, &mut pos, i1, Op::Cmp(pred::EQ, d.x, zero));
                let next = self.rv_insert(b, &mut pos, i32t, Op::Bin(Bin::Add, d.x, one, 0));
                self.rv_insert(b, &mut pos, i32t, Op::Select(none, two, next))
            } else {
                d.x
            };
            self.insts[i as usize].op = Op::Select(by_zero, console, divided);
        }
        true
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Values of a module's pure instructions for given inputs: the "same results" half of the
    /// reverter's tests. Integers are their bits, floats their bits, a two-result call `high << 32 | low`.
    pub(crate) struct Eval<'a> {
        pub m: &'a Module,
        pub inputs: Vec<(V, u64)>,
        /// Which neighbour of the true `1.0 / x` a divide flagged `arcp` returns: 0 the nearest float,
        /// -1 the float just below the true value, 1 the float just above. A hardware reciprocal is
        /// within one unit in the last place of the true value, so it is one of these.
        pub rcp_ulps: i32,
        memo: HashMap<u32, u64>,
    }

    impl<'a> Eval<'a> {
        pub(crate) fn new(m: &'a Module, inputs: Vec<(V, u64)>, rcp_ulps: i32) -> Self {
            Self { m, inputs, rcp_ulps, memo: HashMap::default() }
        }

        fn ty(&self, v: V) -> &TypeDef {
            &self.m.types[self.m.type_of(v).0 as usize]
        }

        pub(crate) fn value(&mut self, v: V) -> u64 {
            if let Some(&(_, bits)) = self.inputs.iter().find(|&&(input, _)| input == v) {
                return bits;
            }
            let i = match v {
                V::Inst(i) => i,
                V::Const(_) => {
                    if let Some(k) = self.m.int_value(v) {
                        return match self.ty(v) {
                            TypeDef::Int(1) => (k & 1) as u64,
                            TypeDef::Int(64) => k as u64,
                            _ => u64::from(k as u32),
                        };
                    }
                    return u64::from(self.m.float_bits(v).expect("a constant the evaluator knows"));
                }
                _ => panic!("the evaluator has no value for {v:?}"),
            };
            if let Some(&bits) = self.memo.get(&i) {
                return bits;
            }
            let op = self.m.insts[i as usize].op.clone();
            let float = matches!(self.ty(v), TypeDef::Float);
            let bits = match op {
                Op::Bin(op, a, b, flags) if float => {
                    let (a, b) = (f32::from_bits(self.value(a) as u32), f32::from_bits(self.value(b) as u32));
                    let r = match op {
                        Bin::Add => a + b,
                        Bin::Sub => a - b,
                        Bin::Mul => a * b,
                        Bin::SDiv => a / b,
                        other => panic!("float {other:?}"),
                    };
                    let mut bits = r.to_bits();
                    let reciprocal = op == Bin::SDiv && flags & crate::emit::bitcode::fmf::ARCP != 0 && a == 1.0;
                    if reciprocal && self.rcp_ulps != 0 && r.is_normal() && b.is_normal() && b > 0.0 {
                        // The product of two floats is exact in a double: where the nearest float lies.
                        let above = f64::from(r) * f64::from(b) > 1.0;
                        let exact = f64::from(r) * f64::from(b) == 1.0;
                        if !exact && self.rcp_ulps < 0 && above {
                            bits -= 1;
                        } else if !exact && self.rcp_ulps > 0 && !above {
                            bits += 1;
                        }
                    }
                    u64::from(bits)
                }
                Op::Bin(op, a, b, _) => {
                    let (a, b) = (self.value(a) as u32, self.value(b) as u32);
                    u64::from(match op {
                        Bin::Add => a.wrapping_add(b),
                        Bin::Sub => a.wrapping_sub(b),
                        Bin::Mul => a.wrapping_mul(b),
                        Bin::UDiv => a.checked_div(b).expect("a host divide by zero has no value"),
                        Bin::URem => a.checked_rem(b).expect("a host remainder by zero has no value"),
                        Bin::SDiv => (a as i32).checked_div(b as i32).expect("a host divide with no value") as u32,
                        Bin::Shl => a.wrapping_shl(b),
                        Bin::LShr => a.wrapping_shr(b),
                        Bin::AShr => (a as i32).wrapping_shr(b) as u32,
                        Bin::And => a & b,
                        Bin::Or => a | b,
                        Bin::Xor => a ^ b,
                    })
                }
                Op::Cast(cast, a) => {
                    let a = self.value(a);
                    match cast {
                        Cast::Bitcast | Cast::ZExt => a,
                        Cast::Trunc => match self.ty(v) {
                            TypeDef::Int(bits) if *bits < 64 => a & ((1u64 << bits) - 1),
                            _ => a,
                        },
                        Cast::SExt => u64::from(a as u32 as i32 as i64 as u32),
                        // As the console and D3D convert: saturating, NaN to 0.
                        Cast::FpToUi => u64::from(f32::from_bits(a as u32) as u32),
                        Cast::FpToSi => u64::from(f32::from_bits(a as u32) as i32 as u32),
                        Cast::UiToFp => u64::from((a as u32 as f32).to_bits()),
                        Cast::SiToFp => u64::from((a as u32 as i32 as f32).to_bits()),
                        other => panic!("cast {other:?}"),
                    }
                }
                Op::Cmp(p, a, b) => {
                    let float = matches!(self.ty(a), TypeDef::Float);
                    let (a, b) = (self.value(a) as u32, self.value(b) as u32);
                    let (fa, fb) = (f32::from_bits(a), f32::from_bits(b));
                    let (sa, sb) = (a as i32, b as i32);
                    let unordered = fa.is_nan() || fb.is_nan();
                    u64::from(match p {
                        pred::EQ => a == b,
                        pred::NE => a != b,
                        pred::IUGT => a > b,
                        pred::IUGE => a >= b,
                        pred::IULT => a < b,
                        pred::IULE => a <= b,
                        pred::SGT => sa > sb,
                        pred::SGE => sa >= sb,
                        pred::SLT => sa < sb,
                        pred::SLE => sa <= sb,
                        pred::OEQ if float => fa == fb,
                        pred::OGT if float => fa > fb,
                        pred::OGE if float => fa >= fb,
                        pred::OLT if float => fa < fb,
                        pred::OLE if float => fa <= fb,
                        pred::ORD if float => !unordered,
                        pred::UNO if float => unordered,
                        pred::UNE if float => unordered || fa != fb,
                        other => panic!("compare {other}"),
                    })
                }
                Op::Select(c, t, f) => {
                    if self.value(c) & 1 != 0 {
                        self.value(t)
                    } else {
                        self.value(f)
                    }
                }
                Op::Extract(pair, n) => {
                    let pair = self.value(pair);
                    if n == 0 { pair >> 32 } else { pair & 0xFFFF_FFFF }
                }
                Op::Call(f, args) => {
                    let name = self.m.funcs[f as usize].name.clone();
                    let opcode = self.m.int_value(args[0]).expect("a dx.op code");
                    match (name.as_str(), opcode) {
                        // UMul: {high, low}.
                        ("dx.op.binaryWithTwoOuts.i32", 42) => {
                            u64::from(self.value(args[1]) as u32) * u64::from(self.value(args[2]) as u32)
                        }
                        ("dx.op.binary.f32", FMAX | FMIN) => {
                            let (a, b) = (
                                f32::from_bits(self.value(args[1]) as u32),
                                f32::from_bits(self.value(args[2]) as u32),
                            );
                            u64::from(if opcode == FMAX { host_max(a, b) } else { host_min(a, b) }.to_bits())
                        }
                        ("dx.op.binary.i32", UMAX | UMIN) => {
                            let (a, b) = (self.value(args[1]) as u32, self.value(args[2]) as u32);
                            u64::from(if opcode == UMAX { a.max(b) } else { a.min(b) })
                        }
                        // FirstbitLo: the lowest set bit, -1 with none.
                        ("dx.op.unaryBits.i32", 32) => {
                            let x = self.value(args[1]) as u32;
                            u64::from(if x == 0 { u32::MAX } else { x.trailing_zeros() })
                        }
                        // IsNaN.
                        ("dx.op.isSpecialFloat.f32", 8) => u64::from(f32::from_bits(self.value(args[1]) as u32).is_nan()),
                        // Ubfe(width, offset, value).
                        ("dx.op.tertiary.i32", 52) => {
                            let (width, offset, value) =
                                (self.value(args[1]) as u32 & 31, self.value(args[2]) as u32 & 31, self.value(args[3]) as u32);
                            u64::from(if width == 0 { 0 } else { (value >> offset) & (u32::MAX >> (32 - width)) })
                        }
                        other => panic!("the evaluator has no {other:?}"),
                    }
                }
                other => panic!("the evaluator has no {other:?}"),
            };
            self.memo.insert(i, bits);
            bits
        }
    }

    /// A value the passes cannot see through: an input.
    pub(crate) fn input(m: &mut Module, block: usize, opcode: u32) -> V {
        let i32t = m.int(32);
        let ty = m.func_ty(i32t, vec![i32t, i32t]);
        let f = m.function("dx.op.threadId.i32", ty, Some(Attr::ReadNone), false);
        let (code, component) = (m.i32(93), m.i32(opcode));
        m.call(block, f, vec![code, component])
    }

    fn umulh(m: &mut Module, block: usize, a: V, b: V) -> V {
        let i32t = m.int(32);
        let pair = m.named_struct("dx.types.twoi32", vec![i32t; 2]);
        let ty = m.func_ty(pair, vec![i32t, i32t, i32t]);
        let f = m.function("dx.op.binaryWithTwoOuts.i32", ty, Some(Attr::ReadNone), false);
        let code = m.i32(42);
        let product = m.call(block, f, vec![code, a, b]);
        m.extract(block, product, 0)
    }

    /// The reciprocal divide as the lifter writes it: `(module, x, y, quotient, remainder)`.
    /// `y` is an input, or the constant `divisor`.
    pub(crate) fn lowered_divide(divisor: Option<u32>) -> (Module, V, V, V, V) {
        let mut m = Module::default();
        let b = m.new_block();
        let (f32t, i32t) = (m.float(), m.int(32));
        let x = input(&mut m, b, 0);
        let y = match divisor {
            Some(k) => m.i32(k),
            None => input(&mut m, b, 1),
        };
        let (zero, one) = (m.i32(0), m.i32(1));
        let fy = m.cast(b, Cast::UiToFp, y, f32t);
        let neg = m.bin(b, Bin::Sub, zero, y);
        let fone = m.f32(1.0f32.to_bits());
        let rcp = m.bin_fmf(b, Bin::SDiv, fone, fy, crate::emit::bitcode::fmf::ARCP);
        let scale = m.f32(RCP_SCALE);
        let scaled = m.bin(b, Bin::Mul, scale, rcp);
        let z0 = m.cast(b, Cast::FpToUi, scaled, i32t);
        let t = m.bin(b, Bin::Mul, neg, z0);
        let h = umulh(&mut m, b, z0, t);
        let z = m.bin(b, Bin::Add, z0, h);
        let q0 = umulh(&mut m, b, x, z);
        let p = m.bin(b, Bin::Mul, q0, y);
        let r0 = m.bin(b, Bin::Sub, x, p);
        let c1 = m.cmp(b, pred::IULE, y, r0);
        let s1 = m.bin(b, Bin::Sub, r0, y);
        let r1 = m.select(b, c1, s1, r0);
        let c2 = m.cmp(b, pred::IULE, y, r1);
        let s2 = m.bin(b, Bin::Sub, r1, y);
        let r2 = m.select(b, c2, s2, r1);
        let a1 = m.bin(b, Bin::Add, one, q0);
        let q1 = m.select(b, c1, a1, q0);
        let a2 = m.bin(b, Bin::Add, one, q1);
        let q2 = m.select(b, c2, a2, q1);
        m.terminate(b, Term::Ret);
        (m, x, y, q2, r2)
    }

    const EDGES: [u32; 34] = [
        0, 1, 2, 3, 4, 5, 7, 9, 10, 15, 16, 17, 100, 255, 256, 257, 1000, 0xFFFF, 0x1_0000, 0x1_0001,
        0xFF_FFFF, 0x100_0000, 0x100_0001, 0x7FFF_FFFE, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, 0xFFFF_FE00,
        0xFFFF_FF00, 0xFFFF_FFFD, 0xFFFF_FFFE, 0xFFFF_FFFF, 0x5555_5555, 0xAAAA_AAAA,
    ];

    /// A small fixed generator, so a failure repeats.
    pub(crate) struct Rng(pub u64);
    impl Rng {
        pub(crate) fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 32) as u32
        }
        /// Values of every size: the top bits are cleared by a random amount.
        pub(crate) fn sized(&mut self) -> u32 {
            let shift = self.next() % 33;
            if shift == 32 { 0 } else { self.next() >> shift }
        }
    }

    fn pairs(random: usize) -> Vec<(u32, u32)> {
        let mut pairs: Vec<(u32, u32)> = EDGES.iter().flat_map(|&x| EDGES.iter().map(move |&y| (x, y))).collect();
        let mut rng = Rng(0x5EED_0001);
        for n in 0..random {
            let (x, y) = (rng.sized(), rng.sized());
            pairs.push((x, y));
            // Numerators just around a multiple of the divisor: where a quotient is easiest to miss by one.
            if n % 4 == 0 && y != 0 {
                let k = rng.sized() % (u32::MAX / y).max(1);
                for delta in [u32::MAX, 0, 1] {
                    pairs.push((k.wrapping_mul(y).wrapping_add(delta), y));
                }
            }
        }
        pairs
    }

    /// The console's value for a zero divisor, worked out by hand in the module comment.
    fn console(x: u32, y: u32) -> (u32, u32) {
        if y == 0 {
            (if x == 0 { 2 } else { x.wrapping_add(1) }, x)
        } else {
            (x / y, x % y)
        }
    }

    /// The divisors for which the lowered divide is wrong when the reciprocal is the float just above
    /// the true `1 / uitofp(y)` (found by going through every divisor `uitofp` rounds down far enough;
    /// with the nearest float or the one below, none fails).
    const RECIPROCAL_ABOVE_FAILS: [u32; 34] = [
        24683721, 24826401, 24970741, 25873297, 26030105, 26188825, 26349493, 27012373, 28443493, 29217465,
        29417585, 29620465, 30034737, 30246249, 30460761, 31814573, 33294321, 46182445, 49367441, 49367442,
        49941481, 49941482, 51746594, 52377650, 55778797, 58835169, 58835170, 60492498, 91382283, 99882961,
        99882962, 99882963, 99882964, 104755300,
    ];

    #[test]
    fn the_lowered_divide_is_the_exact_divide_with_a_reciprocal_that_is_the_nearest_float_or_the_one_below() {
        let (m, x, y, q, r) = lowered_divide(None);
        let mut all = pairs(60_000);
        for py in RECIPROCAL_ABOVE_FAILS {
            for px in [u32::MAX, py - 1, py, py.wrapping_mul(7), py.wrapping_mul(7) - 1, 0x8000_0000, 1] {
                all.push((px, py));
            }
        }
        for (px, py) in all {
            for ulps in [0, -1] {
                if py == 0 && ulps != 0 {
                    continue;
                }
                let mut e = Eval::new(&m, vec![(x, u64::from(px)), (y, u64::from(py))], ulps);
                assert_eq!(
                    (e.value(q) as u32, e.value(r) as u32),
                    console(px, py),
                    "{px:#x} / {py:#x}, reciprocal neighbour {ulps}"
                );
            }
        }
    }

    /// Where the claim ends: a reciprocal one float above the true value makes the lowered divide
    /// wrong for the listed divisors (so "within one unit in the last place" is not enough), and the
    /// reverted divide is right there whatever the reciprocal is, as it no longer uses one.
    #[test]
    fn with_a_reciprocal_one_float_above_the_lowered_divide_misses_34_divisors_and_the_reverted_one_none() {
        let (lowered, x, y, q, _) = lowered_divide(None);
        let (mut reverted, ..) = lowered_divide(None);
        assert!(reverted.revert_udiv());
        for py in RECIPROCAL_ABOVE_FAILS {
            let inputs = vec![(x, u64::from(u32::MAX)), (y, u64::from(py))];
            assert_ne!(Eval::new(&lowered, inputs.clone(), 1).value(q) as u32, u32::MAX / py, "{py}");
            assert_eq!(Eval::new(&reverted, inputs, 1).value(q) as u32, u32::MAX / py, "{py}");
        }
        // Elsewhere the float above does no harm.
        for (px, py) in pairs(20_000) {
            if py == 0 || RECIPROCAL_ABOVE_FAILS.contains(&py) || (py > 1 && (py - 1).is_power_of_two()) {
                continue;
            }
            let mut e = Eval::new(&lowered, vec![(x, u64::from(px)), (y, u64::from(py))], 1);
            assert_eq!(e.value(q) as u32, px / py, "{px:#x} / {py:#x}");
        }
    }

    #[test]
    fn a_reverted_divide_gives_the_same_bits_for_every_input() {
        let (before, x, y, q, r) = lowered_divide(None);
        let (mut after, ..) = lowered_divide(None);
        assert!(after.revert_udiv());
        assert!(after.well_formed().is_ok());
        let has = |m: &Module, wanted: Bin| {
            let live = |v: V, m: &Module| -> bool {
                // Reached from the results.
                let mut seen = vec![false; m.insts.len()];
                let mut work = vec![q, r];
                while let Some(o) = work.pop() {
                    let V::Inst(i) = o else { continue };
                    if std::mem::replace(&mut seen[i as usize], true) {
                        continue;
                    }
                    for_each_operand(&m.insts[i as usize].op, |o| work.push(o));
                }
                matches!(v, V::Inst(i) if seen[i as usize])
            };
            (0..m.insts.len() as u32)
                .any(|i| matches!(m.insts[i as usize].op, Op::Bin(op, ..) if op == wanted) && live(V::Inst(i), m))
        };
        assert!(has(&after, Bin::UDiv) && has(&after, Bin::URem));
        let fptoui = |m: &Module| {
            let mut seen = vec![false; m.insts.len()];
            let mut work = vec![q, r];
            let mut found = false;
            while let Some(v) = work.pop() {
                let V::Inst(i) = v else { continue };
                if std::mem::replace(&mut seen[i as usize], true) {
                    continue;
                }
                found |= matches!(m.insts[i as usize].op, Op::Cast(Cast::FpToUi, _));
                for_each_operand(&m.insts[i as usize].op, |o| work.push(o));
            }
            found
        };
        assert!(fptoui(&before) && !fptoui(&after), "the reciprocal is no longer used");
        for (px, py) in pairs(60_000) {
            let inputs = vec![(x, u64::from(px)), (y, u64::from(py))];
            let mut was = Eval::new(&before, inputs.clone(), 0);
            let mut is = Eval::new(&after, inputs, 0);
            assert_eq!((was.value(q), was.value(r)), (is.value(q), is.value(r)), "{px:#x} / {py:#x}");
        }
    }

    #[test]
    fn a_constant_divisor_reverts_without_the_zero_case_and_a_zero_constant_is_left() {
        for k in [1u32, 3, 7, 10, 0x8000_0000, 0xFFFF_FFFF] {
            let (before, x, _, q, r) = lowered_divide(Some(k));
            let (mut after, ..) = lowered_divide(Some(k));
            assert!(after.revert_udiv());
            assert!(matches!(after.insts[match q { V::Inst(i) => i as usize, _ => 0 }].op, Op::Bin(Bin::UDiv, ..)));
            let mut rng = Rng(u64::from(k));
            for px in EDGES.into_iter().chain((0..20_000).map(|_| rng.sized())) {
                let mut was = Eval::new(&before, vec![(x, u64::from(px))], 0);
                let mut is = Eval::new(&after, vec![(x, u64::from(px))], 0);
                assert_eq!((was.value(q), was.value(r)), (is.value(q), is.value(r)), "{px:#x} / {k:#x}");
            }
        }
        let (mut zero, ..) = lowered_divide(Some(0));
        assert!(!zero.revert_udiv());
    }

    fn call(m: &mut Module, block: usize, name: &str, ret: Ty, code: u32, args: &[V]) -> V {
        let i32t = m.int(32);
        let mut params = vec![i32t];
        params.extend(args.iter().map(|&a| m.type_of(a)));
        let ty = m.func_ty(ret, params);
        let f = m.function(name, ty, Some(Attr::ReadNone), false);
        let mut all = vec![m.i32(code)];
        all.extend_from_slice(args);
        m.call(block, f, all)
    }

    fn fmin(m: &mut Module, b: usize, x: V, y: V) -> V {
        let f32t = m.float();
        call(m, b, "dx.op.binary.f32", f32t, FMIN as u32, &[x, y])
    }

    fn fmax(m: &mut Module, b: usize, x: V, y: V) -> V {
        let f32t = m.float();
        call(m, b, "dx.op.binary.f32", f32t, FMAX as u32, &[x, y])
    }

    fn is_nan(m: &mut Module, b: usize, bits: V) -> V {
        let (mask, inf) = (m.i32(0x7FFF_FFFF), m.i32(0x7F80_0000));
        let abs = m.bin(b, Bin::And, bits, mask);
        m.cmp(b, pred::IUGT, abs, inf)
    }

    /// The median of three as the lowerer writes it, after its constants folded: `(module, x bits, result)`.
    /// `place` is where the variable sits among the three operands.
    fn median(k0: f32, k1: f32, place: u8) -> (Module, V, V) {
        let mut m = Module::default();
        let b = m.new_block();
        let f32t = m.float();
        let bits = input(&mut m, b, 0);
        let x = m.cast(b, Cast::Bitcast, bits, f32t);
        let (c0, c1) = (m.f32(k0.to_bits()), m.f32(k1.to_bits()));
        let nan = is_nan(&mut m, b, bits);
        let r = if place < 2 {
            // lo = FMin(x, k0), hi = FMax(x, k0), least = FMin(lo, k1)
            let (lo, hi) = if place == 0 {
                (fmin(&mut m, b, x, c0), fmax(&mut m, b, x, c0))
            } else {
                (fmin(&mut m, b, c0, x), fmax(&mut m, b, c0, x))
            };
            let t = fmin(&mut m, b, hi, c1);
            let med = fmax(&mut m, b, lo, t);
            let least = fmin(&mut m, b, lo, c1);
            m.select(b, nan, least, med)
        } else {
            // The two constants' own minimum and maximum are constants by now.
            let (lo, hi) = (m.f32(k0.min(k1).to_bits()), m.f32(k0.max(k1).to_bits()));
            let t = fmin(&mut m, b, hi, x);
            let med = fmax(&mut m, b, lo, t);
            let least = fmin(&mut m, b, lo, x);
            m.select(b, nan, least, med)
        };
        m.terminate(b, Term::Ret);
        (m, bits, r)
    }

    fn floats(around: &[f32]) -> Vec<u32> {
        let mut bits: Vec<u32> = vec![
            0, 0x8000_0000, 1, 0x8000_0001, 0x007F_FFFF, 0x0080_0000, 0x8080_0000, 0x3F80_0000, 0xBF80_0000,
            0x7F7F_FFFF, 0xFF7F_FFFF, 0x7F80_0000, 0xFF80_0000, 0x7FC0_0000, 0xFFC0_0000, 0x7F80_0001, 0x7FFF_FFFF,
            0xFFFF_FFFF, 0xFF80_0001,
        ];
        for k in around {
            let at = k.to_bits();
            bits.extend([at, at.wrapping_add(1), at.wrapping_sub(1), at ^ 0x8000_0000]);
        }
        let mut rng = Rng(0xC1A4);
        bits.extend((0..40_000).map(|_| rng.next()));
        bits
    }

    #[test]
    fn a_median_with_constant_bounds_is_the_clamp_bit_for_bit_also_for_a_nan() {
        let bounds = [(-1.0f32, 1.0f32), (1.0, -1.0), (0.5, 4.0), (-8.0, -0.25), (3.0, 3.0), (1e-30, 1e30)];
        for (k0, k1) in bounds {
            for place in 0..3 {
                let (before, bits, r) = median(k0, k1, place);
                let (mut after, ..) = median(k0, k1, place);
                assert!(after.revert_clamp(), "{k0} {k1} at {place}");
                assert!(after.well_formed().is_ok());
                let V::Inst(ri) = r else { unreachable!() };
                assert!(matches!(after.insts[ri as usize].op, Op::Call(..)), "the select is the minimum now");
                for x in floats(&[k0, k1]) {
                    let mut was = Eval::new(&before, vec![(bits, u64::from(x))], 0);
                    let mut is = Eval::new(&after, vec![(bits, u64::from(x))], 0);
                    assert_eq!(was.value(r), is.value(r), "{x:#x} in [{k0}, {k1}] at {place}");
                }
            }
        }
    }

    #[test]
    fn a_median_with_a_zero_bound_is_the_clamp_on_a_host_that_orders_the_zeros() {
        let before_bits = crate::emit::lower::set_test_host_float_bits(Some(1));
        for (k0, k1) in [(0.0f32, 1.0f32), (-1.0, 0.0), (-0.0, 2.0), (0.0, 0.0), (-0.0, 0.0), (0.0, -0.0), (1.0, 0.0)] {
            for place in 0..3 {
                let (before, bits, r) = median(k0, k1, place);
                let (mut after, ..) = median(k0, k1, place);
                // Two zero bounds may or may not be taken; whatever is taken must give the same bits.
                let reverted = after.revert_clamp();
                assert!(reverted || (k0 == 0.0 && k1 == 0.0), "{k0} {k1} at {place}");
                assert!(after.well_formed().is_ok());
                for x in floats(&[k0, k1, 1.0e-40]) {
                    let mut was = Eval::new(&before, vec![(bits, u64::from(x))], 0);
                    let mut is = Eval::new(&after, vec![(bits, u64::from(x))], 0);
                    assert_eq!(was.value(r), is.value(r), "{x:#x} in [{k0}, {k1}] at {place}");
                }
            }
        }
        crate::emit::lower::set_test_host_float_bits(before_bits);
    }

    #[test]
    fn a_median_with_a_zero_bound_or_another_shape_is_left() {
        for (k0, k1) in [(0.0f32, 1.0f32), (-1.0, 0.0), (-0.0, 2.0)] {
            for place in 0..3 {
                let (mut m, ..) = median(k0, k1, place);
                assert!(!m.revert_clamp(), "{k0} {k1} at {place}");
            }
        }
        // The NaN arm is the other bound: not the hardware's median.
        let (mut m, _, r) = median(-1.0, 1.0, 2);
        let V::Inst(ri) = r else { unreachable!() };
        let Op::Select(c, _, med) = m.insts[ri as usize].op.clone() else { unreachable!() };
        let one = m.f32(1.0f32.to_bits());
        m.insts[ri as usize].op = Op::Select(c, one, med);
        assert!(!m.revert_clamp());
        // The test is of another value than the one clamped.
        let (mut m, _, r) = median(-1.0, 1.0, 0);
        let V::Inst(ri) = r else { unreachable!() };
        let Op::Select(_, least, med) = m.insts[ri as usize].op.clone() else { unreachable!() };
        // Before the select, so the module stays well formed.
        let b = m.new_block();
        let other = input(&mut m, b, 1);
        let nan = is_nan(&mut m, b, other);
        m.insts[ri as usize].op = Op::Select(nan, least, med);
        assert!(!m.revert_clamp());
    }

    /// `(module, x, [a mask of a value that fits, of any value, of a field off bit 0, of a constant])`.
    fn masks() -> (Module, V, [V; 4]) {
        let mut m = Module::default();
        let b = m.new_block();
        let i32t = m.int(32);
        let x = input(&mut m, b, 0);
        let (k24, zero, low, eight) = (m.i32(24), m.i32(0), m.i32(0xFFFF), m.i32(8));
        let small = m.bin(b, Bin::And, x, low);
        let fits = call(&mut m, b, "dx.op.tertiary.i32", i32t, 52, &[k24, zero, small]);
        let wide = call(&mut m, b, "dx.op.tertiary.i32", i32t, 52, &[k24, zero, x]);
        let shifted = call(&mut m, b, "dx.op.tertiary.i32", i32t, 52, &[k24, eight, small]);
        let three = m.i32(0x0500_0003);
        let constant = call(&mut m, b, "dx.op.tertiary.i32", i32t, 52, &[k24, zero, three]);
        m.terminate(b, Term::Ret);
        (m, x, [fits, wide, shifted, constant])
    }

    #[test]
    fn a_mask_of_a_value_proven_to_fit_is_the_value_and_others_stay() {
        let (before, x, values) = masks();
        let (mut after, ..) = masks();
        assert!(after.revert_mask());
        assert!(after.well_formed().is_ok());
        let op = |v: V| match v {
            V::Inst(i) => after.insts[i as usize].op.clone(),
            _ => unreachable!(),
        };
        let [fits, wide, shifted, constant] = values;
        assert!(matches!(op(fits), Op::Bin(Bin::Or, ..)));
        assert!(matches!(op(wide), Op::Call(..)), "nothing is known of x");
        assert!(matches!(op(shifted), Op::Call(..)), "a field that does not start at bit 0");
        assert!(matches!(op(constant), Op::Bin(Bin::And, ..)));
        let mut rng = Rng(24);
        for px in EDGES.into_iter().chain((0..20_000).map(|_| rng.next())) {
            for v in values {
                let mut was = Eval::new(&before, vec![(x, u64::from(px))], 0);
                let mut is = Eval::new(&after, vec![(x, u64::from(px))], 0);
                assert_eq!(was.value(v), is.value(v), "{px:#x}");
            }
        }
    }

    /// A wave of lanes run through a module: every lane's last value of every instruction. Blocks are
    /// run lowest index first, all the lanes waiting at a block together (so a loop finishes before
    /// what follows it, as the hardware runs it). `WaveReadLaneFirst` is the value in the first of the
    /// lanes running the block, `WaveActiveBallot` a bit for each of them (its words as [`Eval`] takes
    /// a two-result call apart: element 0 lanes 0 to 31, element 1 lanes 32 to 63), `WaveReadLaneAt`
    /// the value in the lane asked for (0 where that lane is not running the block: such a read is
    /// one the code does not use).
    fn run_wave(m: &Module, inputs: &[(V, Vec<u64>)], lanes: usize) -> Vec<HashMap<u32, u64>> {
        let mut values: Vec<HashMap<u32, u64>> = vec![HashMap::default(); lanes];
        // (block, the block it came from)
        let mut at: Vec<Option<(usize, usize)>> = vec![Some((0, usize::MAX)); lanes];
        for _ in 0..10_000 {
            let Some(block) = at.iter().flatten().map(|&(b, _)| b).min() else { return values };
            let here: Vec<usize> = (0..lanes).filter(|&l| at[l].is_some_and(|(b, _)| b == block)).collect();
            let value = |values: &Vec<HashMap<u32, u64>>, lane: usize, v: V, skip: u32| -> u64 {
                let mut known: Vec<(V, u64)> = inputs.iter().map(|(v, per_lane)| (*v, per_lane[lane])).collect();
                known.extend(values[lane].iter().filter(|&(&i, _)| i != skip).map(|(&i, &bits)| (V::Inst(i), bits)));
                Eval::new(m, known, 0).value(v)
            };
            let phis: Vec<Vec<(u32, u64)>> = here
                .iter()
                .map(|&lane| {
                    let from = at[lane].expect("a lane here").1;
                    m.blocks[block]
                        .phis
                        .iter()
                        .map(|&p| {
                            let Op::Phi(incoming) = &m.insts[p as usize].op else { unreachable!() };
                            let &(v, _) = incoming.iter().find(|&&(_, b)| b == from).expect("an incoming value");
                            (p, value(&values, lane, v, u32::MAX))
                        })
                        .collect()
                })
                .collect();
            for (&lane, phis) in here.iter().zip(phis) {
                values[lane].extend(phis);
            }
            for &i in &m.blocks[block].body {
                let wave = match &m.insts[i as usize].op {
                    Op::Call(f, args) => Some((m.funcs[*f as usize].name.as_str(), args.as_slice())),
                    _ => None,
                };
                let results: Vec<u64> = match wave {
                    Some(("dx.op.waveReadLaneFirst.i32", args)) => {
                        let first = value(&values, here[0], args[1], i);
                        here.iter().map(|_| first).collect()
                    }
                    Some(("dx.op.waveActiveBallot", args)) => {
                        let mut mask = 0u64;
                        for &lane in &here {
                            mask |= (value(&values, lane, args[1], i) & 1) << lane;
                        }
                        here.iter().map(|_| (mask & 0xFFFF_FFFF) << 32 | mask >> 32).collect()
                    }
                    Some(("dx.op.waveReadLaneAt.i32", args)) => here
                        .iter()
                        .map(|&lane| {
                            let of = value(&values, lane, args[2], i) as u32 as usize;
                            if here.contains(&of) { value(&values, of, args[1], i) } else { 0 }
                        })
                        .collect(),
                    _ => here.iter().map(|&lane| value(&values, lane, V::Inst(i), i)).collect(),
                };
                for (&lane, bits) in here.iter().zip(results) {
                    values[lane].insert(i, bits);
                }
            }
            for &lane in &here {
                at[lane] = match m.blocks[block].term.expect("a terminator") {
                    Term::Ret => None,
                    Term::Br(to) => Some((to, block)),
                    Term::CondBr(c, t, f) => Some((if value(&values, lane, c, u32::MAX) & 1 != 0 { t } else { f }, block)),
                };
            }
        }
        panic!("the wave did not finish");
    }

    /// A waterfall loop as the lifter writes it: `(module, the per-lane value, a value from before the
    /// loop, [what the code after the loop reads])`. With `side` a carried value is not held by the
    /// select; with `lanes` the body counts the lanes running it.
    fn waterfall(side: bool, lanes: bool) -> (Module, V, V, Vec<V>) {
        let mut m = Module::default();
        let [pre, l, exit] = std::array::from_fn(|_| m.new_block());
        let i32t = m.int(32);
        let v = input(&mut m, pre, 0);
        let before = input(&mut m, pre, 1);
        let seven = m.i32(7);
        let started = m.bin(pre, Bin::Add, before, seven);
        m.terminate(pre, Term::Br(l));
        let (carried, other) = (m.phi(l, i32t), m.phi(l, i32t));
        let r = call(&mut m, l, "dx.op.waveReadLaneFirst.i32", i32t, 118, &[v]);
        let served = m.cmp(l, pred::EQ, r, v);
        // What the access computes from the first lane's value and what the loop carries.
        let (k, last, mask) = (m.i32(0x9E37_79B1), m.i32(4095), m.i32(0xFFFF));
        let hashed = m.bin(l, Bin::Mul, r, k);
        let offset = call(&mut m, l, "dx.op.binary.i32", i32t, UMIN as u32, &[hashed, last]);
        let mixed = m.bin(l, Bin::Xor, offset, carried);
        let mut read = m.bin(l, Bin::Add, mixed, other);
        if lanes {
            let yes = m.bool(true);
            read = call(&mut m, l, "dx.op.waveActiveOp.i32", i32t, 119, &[read, yes]);
        }
        let low = m.bin(l, Bin::And, read, mask);
        let next = m.select(l, served, read, carried);
        let next_other = if side { m.bin(l, Bin::Add, other, low) } else { m.select(l, served, low, other) };
        m.terminate(l, Term::CondBr(served, exit, l));
        m.set_phi(carried, vec![(started, pre), (next, l)]);
        m.set_phi(other, vec![(before, pre), (next_other, l)]);
        let sum = m.bin(exit, Bin::Add, next, next_other);
        let with_body = m.bin(exit, Bin::Xor, sum, offset);
        let with_r = m.bin(exit, Bin::Add, with_body, r);
        m.terminate(exit, Term::Ret);
        (m, v, before, vec![next, next_other, sum, with_body, with_r])
    }

    #[test]
    fn a_waterfall_loop_is_one_pass_with_each_lane_s_own_value() {
        let (before, v, start, _) = waterfall(false, false);
        let (mut after, ..) = waterfall(false, false);
        assert!(after.revert_waterfall());
        assert!(after.well_formed().is_ok());
        assert!(matches!(after.blocks[1].term, Some(Term::Br(2))), "the loop is gone");
        assert!(after.blocks[1].phis.is_empty());
        let mut rng = Rng(0xFA11);
        for round in 0..400 {
            let lanes = 1 + (rng.next() as usize) % 32;
            // Few distinct values (several lanes a pass), many, or all alike.
            let distinct = [1, 2, 3, 5, 64][round % 5];
            let per_lane = |rng: &mut Rng| (0..lanes).map(|_| u64::from(rng.next() % distinct * 0x0101_0101)).collect::<Vec<_>>();
            let inputs = vec![(v, per_lane(&mut rng)), (start, (0..lanes).map(|_| u64::from(rng.next())).collect())];
            let was = run_wave(&before, &inputs, lanes);
            let is = run_wave(&after, &inputs, lanes);
            for lane in 0..lanes {
                // The exit block's own instructions read the replaced values: compare those.
                for &i in &before.blocks[2].body {
                    assert_eq!(was[lane][&i], is[lane][&i], "round {round}, lane {lane} of {lanes}, instruction {i}");
                }
            }
        }
    }

    #[test]
    fn a_waterfall_that_changes_something_each_pass_or_counts_lanes_is_left() {
        let (mut m, ..) = waterfall(true, false);
        assert!(!m.revert_waterfall(), "a value that grows each pass");
        let (mut m, ..) = waterfall(false, true);
        assert!(!m.revert_waterfall(), "a body that looks at the other lanes");
        // A pixel shader's loop: helper lanes take part in a first-lane read.
        let (mut m, ..) = waterfall(false, false);
        m.set_pixel(true);
        assert!(!m.revert_waterfall());
    }

    /// A waterfall over some of the lanes, as the lifter writes it: `(module, [the per-lane value, a
    /// value from before the loop, the bit that says whether a lane takes part, the lane's index],
    /// the exit block)`. `wide`: the form for hosts with waves of up to 64 lanes. `fault`: 0 none;
    /// 1 the code after the loop reads what the pass computed (no fault: every lane computes it from
    /// the value it had in its last pass); 6 it reads what steers the loop; 2 a carried value grows each pass;
    /// 3 the body sums over the lanes; 4 no bound on the passes (the lifter's own strip has run);
    /// 5 "still to do" carried round as "not served" alone (what the lifter's clean-up leaves).
    fn masked_waterfall(wide: bool, fault: u32) -> (Module, [V; 4], usize) {
        let mut m = Module::default();
        let [pre, l, exit] = std::array::from_fn(|_| m.new_block());
        let (i32t, i1t) = (m.int(32), m.int(1));
        let v = input(&mut m, pre, 0);
        let before = input(&mut m, pre, 1);
        let part = input(&mut m, pre, 2);
        let me = input(&mut m, pre, 3);
        let (zero, one, seven) = (m.i32(0), m.i32(1), m.i32(7));
        let low = m.bin(pre, Bin::And, part, one);
        let held = m.cmp(pre, pred::NE, low, zero);
        let started = m.bin(pre, Bin::Add, before, seven);
        m.terminate(pre, Term::Br(l));
        let count = (fault != 4).then(|| m.phi(l, i32t));
        let (carried, other, todo) = (m.phi(l, i32t), m.phi(l, i32t), m.phi(l, i1t));
        let first = call(&mut m, l, "dx.op.waveReadLaneFirst.i32", i32t, 118, &[v]);
        let four = m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let ballot = call(&mut m, l, "dx.op.waveActiveBallot", four, 116, &[todo]);
        let lo = m.extract(l, ballot, 0);
        let lowest = call(&mut m, l, "dx.op.unaryBits.i32", i32t, 32, &[lo]);
        let in_lo = m.cmp(l, pred::NE, lo, zero);
        let (any, lane) = if wide {
            let hi = m.extract(l, ballot, 1);
            let lowest_hi = call(&mut m, l, "dx.op.unaryBits.i32", i32t, 32, &[hi]);
            let k32 = m.i32(32);
            let lowest_hi = m.bin(l, Bin::Add, lowest_hi, k32);
            let in_hi = m.cmp(l, pred::NE, hi, zero);
            (m.bin(l, Bin::Or, in_lo, in_hi), m.select(l, in_lo, lowest, lowest_hi))
        } else {
            (in_lo, lowest)
        };
        let lane = m.select(l, any, lane, me);
        let at = call(&mut m, l, "dx.op.waveReadLaneAt.i32", i32t, 117, &[v, lane]);
        let pass = m.select(l, any, at, first);
        let served = m.cmp(l, pred::EQ, pass, v);
        let take = m.bin(l, Bin::And, served, todo);
        // What the access computes from the pass's value and what the loop carries.
        let (k, last, mask, yes) = (m.i32(0x9E37_79B1), m.i32(4095), m.i32(0xFFFF), m.bool(true));
        let hashed = m.bin(l, Bin::Mul, pass, k);
        let offset = call(&mut m, l, "dx.op.binary.i32", i32t, UMIN as u32, &[hashed, last]);
        let mixed = m.bin(l, Bin::Xor, offset, carried);
        let mut read = m.bin(l, Bin::Add, mixed, other);
        if fault == 3 {
            read = call(&mut m, l, "dx.op.waveActiveOp.i32", i32t, 119, &[read, yes]);
        }
        let low = m.bin(l, Bin::And, read, mask);
        let next = m.select(l, take, read, carried);
        let next_other = if fault == 2 { m.bin(l, Bin::Add, other, low) } else { m.select(l, take, low, other) };
        let not_todo = m.bin(l, Bin::Xor, todo, yes);
        let not_served = m.select(l, served, not_todo, yes);
        let todo_next = m.bin(l, Bin::And, todo, not_served);
        let again = match count {
            Some(count) => {
                let count_next = m.bin(l, Bin::Add, count, one);
                let limit = m.i32(4096);
                let below = m.cmp(l, pred::IULT, count_next, limit);
                m.set_phi(count, vec![(zero, pre), (count_next, l)]);
                m.bin(l, Bin::And, todo_next, below)
            }
            None => todo_next,
        };
        m.terminate(l, Term::CondBr(again, l, exit));
        m.set_phi(carried, vec![(started, pre), (next, l)]);
        m.set_phi(other, vec![(before, pre), (next_other, l)]);
        m.set_phi(todo, vec![(held, pre), (if fault == 5 { not_served } else { todo_next }, l)]);
        let sum = m.bin(exit, Bin::Add, next, next_other);
        let with_old = m.bin(exit, Bin::Xor, sum, carried);
        let with_todo = m.select(exit, todo, with_old, sum);
        if fault == 1 {
            let read = m.bin(exit, Bin::Add, with_todo, offset);
            let with_pass = m.bin(exit, Bin::Xor, read, pass);
            m.select(exit, served, with_pass, read);
        }
        if fault == 6 {
            m.select(exit, take, sum, with_old);
        }
        m.terminate(exit, Term::Ret);
        (m, [v, before, part, me], exit)
    }

    #[test]
    fn a_waterfall_over_some_lanes_is_one_pass_with_each_lane_s_own_value() {
        for (wide, fault) in [(false, 0), (true, 0), (false, 4), (true, 4), (false, 5), (true, 5), (false, 1), (true, 1)] {
            let (before, inputs, exit) = masked_waterfall(wide, fault);
            let (mut after, ..) = masked_waterfall(wide, fault);
            assert!(after.revert_waterfall(), "wide {wide}, form {fault}");
            assert!(after.well_formed().is_ok());
            assert!(matches!(after.blocks[1].term, Some(Term::Br(2))), "the loop is gone");
            assert!(after.blocks[1].phis.is_empty());
            let most = if wide { 64 } else { 32 };
            let mut rng = Rng(0x5EED + u64::from(wide));
            for round in 0..300 {
                let lanes = 1 + (rng.next() as usize) % most;
                // Few distinct values (several lanes a pass), many, or all alike; all, some or no lanes take part.
                let distinct = [1, 2, 3, 5, 64][round % 5];
                let takes_part = [1, 2, 4, u32::MAX][(round / 5) % 4];
                let per_lane: [Vec<u64>; 4] = [
                    (0..lanes).map(|_| u64::from(rng.next() % distinct * 0x0101_0101)).collect(),
                    (0..lanes).map(|_| u64::from(rng.next())).collect(),
                    (0..lanes).map(|_| u64::from(takes_part != u32::MAX && rng.next() % takes_part == 0)).collect(),
                    (0..lanes as u64).collect(),
                ];
                let given: Vec<(V, Vec<u64>)> = inputs.into_iter().zip(per_lane).collect();
                let was = run_wave(&before, &given, lanes);
                let is = run_wave(&after, &given, lanes);
                for lane in 0..lanes {
                    for &i in &before.blocks[exit].body {
                        assert_eq!(was[lane][&i], is[lane][&i], "wide {wide}, round {round}, lane {lane} of {lanes}, instruction {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_waterfall_over_some_lanes_whose_steering_is_read_afterwards_or_that_is_not_repeatable_is_left() {
        for fault in [2, 3, 6] {
            let (mut m, ..) = masked_waterfall(false, fault);
            assert!(!m.revert_waterfall(), "form {fault}");
        }
        let (mut m, ..) = masked_waterfall(false, 0);
        m.set_pixel(true);
        assert!(!m.revert_waterfall(), "a pixel shader's helper lanes");
    }

    /// "The lowest lane where `of` holds has `x`": the lifter's `first_lane`, for waves of up to 32
    /// lanes. `(the value, whether it is the lane's own x)`.
    fn first_lane_value(m: &mut Module, b: usize, x: V, of: V, me: V) -> (V, V) {
        let i32t = m.int(32);
        let zero = m.i32(0);
        let first = call(m, b, "dx.op.waveReadLaneFirst.i32", i32t, 118, &[x]);
        let four = m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let ballot = call(m, b, "dx.op.waveActiveBallot", four, 116, &[of]);
        let lo = m.extract(b, ballot, 0);
        let lowest = call(m, b, "dx.op.unaryBits.i32", i32t, 32, &[lo]);
        let any = m.cmp(b, pred::NE, lo, zero);
        let lane = m.select(b, any, lowest, me);
        let at = call(m, b, "dx.op.waveReadLaneAt.i32", i32t, 117, &[x, lane]);
        let pass = m.select(b, any, at, first);
        (pass, m.cmp(b, pred::EQ, pass, x))
    }

    /// A waterfall over some lanes (a texture's index) inside another waterfall (a sampler's index),
    /// as the lifter writes the pair; the outer one over all the lanes, or with `outer_some` over
    /// some as well. `(module, [the two per-lane values, a value from before, the bit that says
    /// whether a lane takes part, the lane's index], what the code after the loops computes)`.
    fn nested_waterfall(outer_some: bool) -> (Module, [V; 5], Vec<u32>) {
        let mut m = Module::default();
        let [pre, o, i, t, exit] = std::array::from_fn(|_| m.new_block());
        let (i32t, i1t) = (m.int(32), m.int(1));
        let inputs: [V; 5] = std::array::from_fn(|k| input(&mut m, pre, k as u32));
        let [v1, v2, before, part, me] = inputs;
        let (zero, one, seven, yes) = (m.i32(0), m.i32(1), m.i32(7), m.bool(true));
        let low = m.bin(pre, Bin::And, part, one);
        let held = m.cmp(pre, pred::NE, low, zero);
        let started = m.bin(pre, Bin::Add, before, seven);
        m.terminate(pre, Term::Br(o));
        // The outer loop's head: the sampler's pass.
        let carried_o = m.phi(o, i32t);
        let todo1 = outer_some.then(|| m.phi(o, i1t));
        let (pass1, served1) = match todo1 {
            Some(todo1) => first_lane_value(&mut m, o, v1, todo1, me),
            None => {
                let r = call(&mut m, o, "dx.op.waveReadLaneFirst.i32", i32t, 118, &[v1]);
                (r, m.cmp(o, pred::EQ, r, v1))
            }
        };
        let guard1 = match todo1 {
            Some(todo1) => m.bin(o, Bin::And, served1, todo1),
            None => served1,
        };
        let k1 = m.i32(0x85EB_CA6B);
        let sampler = m.bin(o, Bin::Mul, pass1, k1);
        m.terminate(o, Term::Br(i));
        // The inner loop: the texture's passes, for the lanes the outer pass serves.
        let (count, carried_i, todo2) = (m.phi(i, i32t), m.phi(i, i32t), m.phi(i, i1t));
        let (pass2, served2) = first_lane_value(&mut m, i, v2, todo2, me);
        let take2 = m.bin(i, Bin::And, served2, todo2);
        let (k2, last) = (m.i32(0x9E37_79B1), m.i32(4095));
        let hashed = m.bin(i, Bin::Mul, pass2, k2);
        let offset = call(&mut m, i, "dx.op.binary.i32", i32t, UMIN as u32, &[hashed, last]);
        let mixed = m.bin(i, Bin::Xor, offset, sampler);
        let read = m.bin(i, Bin::Add, mixed, carried_i);
        let next_i = m.select(i, take2, read, carried_i);
        let not_todo2 = m.bin(i, Bin::Xor, todo2, yes);
        let not_served2 = m.select(i, served2, not_todo2, yes);
        let again2 = m.bin(i, Bin::And, todo2, not_served2);
        let count_next = m.bin(i, Bin::Add, count, one);
        let limit = m.i32(4096);
        let below = m.cmp(i, pred::IULT, count_next, limit);
        let again2 = m.bin(i, Bin::And, again2, below);
        m.terminate(i, Term::CondBr(again2, i, t));
        m.set_phi(count, vec![(zero, o), (count_next, i)]);
        m.set_phi(carried_i, vec![(carried_o, o), (next_i, i)]);
        m.set_phi(todo2, vec![(guard1, o), (not_served2, i)]);
        // The outer loop's end.
        match todo1 {
            Some(todo1) => {
                let not_todo1 = m.bin(t, Bin::Xor, todo1, yes);
                let not_served1 = m.select(t, served1, not_todo1, yes);
                let again1 = m.bin(t, Bin::And, todo1, not_served1);
                m.terminate(t, Term::CondBr(again1, o, exit));
                m.set_phi(todo1, vec![(held, pre), (not_served1, t)]);
            }
            None => m.terminate(t, Term::CondBr(served1, exit, o)),
        }
        m.set_phi(carried_o, vec![(started, pre), (next_i, t)]);
        let sum = m.bin(exit, Bin::Add, next_i, one);
        let with_old = m.bin(exit, Bin::Xor, sum, carried_o);
        let with_pass = m.bin(exit, Bin::Add, with_old, pass2);
        m.terminate(exit, Term::Ret);
        let outs = [sum, with_old, with_pass].map(|v| match v {
            V::Inst(n) => n,
            _ => unreachable!(),
        });
        (m, inputs, outs.to_vec())
    }

    #[test]
    fn a_waterfall_inside_a_waterfall_is_one_pass_too() {
        for outer_some in [false, true] {
            let (before, inputs, outs) = nested_waterfall(outer_some);
            let (mut after, ..) = nested_waterfall(outer_some);
            assert!(after.revert_waterfall(), "the inner loop");
            assert!(after.well_formed().is_ok());
            // As the passes around the rule do: the straight blocks of the outer loop become one.
            for _ in 0..4 {
                after.simplify_cfg();
            }
            assert!(after.well_formed().is_ok());
            assert!(after.revert_waterfall(), "the outer loop (some lanes: {outer_some})");
            assert!(after.well_formed().is_ok());
            assert!(!after.blocks.iter().enumerate().any(|(b, block)| match block.term {
                Some(Term::CondBr(_, t, f)) => t == b || f == b,
                _ => false,
            }));
            let mut rng = Rng(0xC0FFEE + u64::from(outer_some));
            for round in 0..300 {
                let lanes = 1 + (rng.next() as usize) % 32;
                let distinct = [1, 2, 3, 5, 64][round % 5];
                let takes_part = [1, 2, 4, u32::MAX][(round / 5) % 4];
                let per_lane: [Vec<u64>; 5] = [
                    (0..lanes).map(|_| u64::from(rng.next() % distinct * 0x0101_0101)).collect(),
                    (0..lanes).map(|_| u64::from(rng.next() % (distinct + 1) * 0x0011_0011)).collect(),
                    (0..lanes).map(|_| u64::from(rng.next())).collect(),
                    (0..lanes).map(|_| u64::from(takes_part != u32::MAX && rng.next() % takes_part == 0)).collect(),
                    (0..lanes as u64).collect(),
                ];
                let given: Vec<(V, Vec<u64>)> = inputs.into_iter().zip(per_lane).collect();
                let was = run_wave(&before, &given, lanes);
                let is = run_wave(&after, &given, lanes);
                for lane in 0..lanes {
                    for i in &outs {
                        assert_eq!(was[lane][i], is[lane][i], "some {outer_some}, round {round}, lane {lane} of {lanes}, instruction {i}");
                    }
                }
            }
        }
    }

    /// What a reviewer found in the first version: `select(guard, f, f)` with `f` a first-lane read
    /// passed for "own value, else fallback". It is the first lane's value in every lane, in a lane's
    /// own pass too, so the loop around it must stay.
    #[test]
    fn a_waterfall_around_a_first_lane_read_that_is_also_the_own_value_is_left() {
        let mut m = Module::default();
        let [pre, l, exit] = std::array::from_fn(|_| m.new_block());
        let i32t = m.int(32);
        let v = input(&mut m, pre, 0);
        let x = input(&mut m, pre, 1);
        let me = input(&mut m, pre, 2);
        m.terminate(pre, Term::Br(l));
        let carried = m.phi(l, i32t);
        let r = call(&mut m, l, "dx.op.waveReadLaneFirst.i32", i32t, 118, &[v]);
        let served = m.cmp(l, pred::EQ, r, v);
        let (f, _) = first_lane_value(&mut m, l, x, served, me);
        let both = m.select(l, served, f, f);
        let read = m.bin(l, Bin::Add, both, r);
        let next = m.select(l, served, read, carried);
        m.terminate(l, Term::CondBr(served, exit, l));
        m.set_phi(carried, vec![(x, pre), (next, l)]);
        m.bin(exit, Bin::Add, next, v);
        m.terminate(exit, Term::Ret);
        assert!(!m.revert_waterfall());
    }

    #[test]
    fn a_bound_on_a_value_proven_within_it_is_the_value_and_a_tighter_one_stays() {
        let build = || {
            let mut m = Module::default();
            let b = m.new_block();
            let i32t = m.int(32);
            let x = input(&mut m, b, 0);
            let (low, wide, tight) = (m.i32(0xFFFF), m.i32(0x7FFF_FFC0), m.i32(0x7FFF));
            let small = m.bin(b, Bin::And, x, low);
            let loose = call(&mut m, b, "dx.op.binary.i32", i32t, UMIN as u32, &[small, wide]);
            let other_way = call(&mut m, b, "dx.op.binary.i32", i32t, UMIN as u32, &[wide, small]);
            let needed = call(&mut m, b, "dx.op.binary.i32", i32t, UMIN as u32, &[small, tight]);
            // A thread id is a small number to the range proof; its product with this is not.
            let k = m.i32(0x9E37_79B1);
            let any = m.bin(b, Bin::Mul, x, k);
            let unknown = call(&mut m, b, "dx.op.binary.i32", i32t, UMIN as u32, &[any, wide]);
            m.terminate(b, Term::Ret);
            (m, x, [loose, other_way, needed, unknown])
        };
        let (before, x, values) = build();
        let (mut after, ..) = build();
        assert!(after.revert_bound());
        assert!(after.well_formed().is_ok());
        let op = |v: V| match v {
            V::Inst(i) => after.insts[i as usize].op.clone(),
            _ => unreachable!(),
        };
        let [loose, other_way, needed, unknown] = values;
        assert!(matches!(op(loose), Op::Bin(Bin::Or, ..)) && matches!(op(other_way), Op::Bin(Bin::Or, ..)));
        assert!(matches!(op(needed), Op::Call(..)) && matches!(op(unknown), Op::Call(..)));
        let mut rng = Rng(5);
        for px in EDGES.into_iter().chain((0..20_000).map(|_| rng.next())) {
            for v in values {
                let mut was = Eval::new(&before, vec![(x, u64::from(px))], 0);
                let mut is = Eval::new(&after, vec![(x, u64::from(px))], 0);
                assert_eq!(was.value(v), is.value(v), "{px:#x}");
            }
        }
    }

    #[test]
    fn a_sequence_that_differs_in_one_place_is_left_alone() {

        // One refinement step only, another scale, a signed compare: none is the lowering.
        let (mut m, _, y, q, _) = lowered_divide(None);
        let V::Inst(qi) = q else { unreachable!() };
        let Op::Select(c2, a2, q1) = m.insts[qi as usize].op.clone() else { unreachable!() };
        let V::Inst(ci) = c2 else { unreachable!() };
        let Op::Cmp(_, a, b) = m.insts[ci as usize].op.clone() else { unreachable!() };
        assert_eq!(a, y);
        m.insts[ci as usize].op = Op::Cmp(pred::SLE, a, b);
        assert!(!m.revert_udiv(), "a signed compare is not the lowering's");
        m.insts[ci as usize].op = Op::Cmp(pred::IULE, a, b);
        m.insts[qi as usize].op = Op::Select(c2, q1, a2);
        assert!(m.rv_divide(q).is_none(), "the arms the other way round are not the lowering's");
        let (mut m, ..) = lowered_divide(None);
        let scale = m.f32(RCP_SCALE);
        let other = m.f32(RCP_SCALE + 1);
        for inst in &mut m.insts {
            if let Op::Bin(Bin::Mul, a, _, _) = &mut inst.op {
                if *a == scale {
                    *a = other;
                }
            }
        }
        assert!(!m.revert_udiv(), "another scale is not the lowering's");
    }
}
