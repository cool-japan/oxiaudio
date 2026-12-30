//! Generic [`Sample`] trait abstracting over PCM sample types.
//!
//! The trait converts each native sample type to and from a normalized `f32`
//! in `[-1.0, 1.0]`, and exposes the silence value ([`Sample::EQUILIBRIUM`]) and
//! peak value ([`Sample::MAX_AMPLITUDE`]). It is implemented for `u8`, `i16`,
//! `i32`, `f32`, and `f64`.
//!
//! # Integers and `f32`
//!
//! There is one rule in all of OxiAudio, kept by [`pcm_to_f32`] and [`f32_to_pcm`]: an integer `k` of `n` bits is
//! `k / 2^(n - 1)`. Integers of up to 24 bits therefore return bit for bit. `f32` holds 24 significant bits, so an
//! integer of 32 bits returns exactly only if it needs no more than these; others are rounded to 24 significant bits.
//!
//! `AudioBuffer<T>` does **not** require `T: Sample` — the trait is provided as
//! a building block for generic DSP and conversion code that opts in explicitly.

/// Convert a signed integer of `bits` (1 to 32) bits to `f32`: divided by `2^(bits - 1)`.
///
/// The lowest integer is `-1.0`; the highest one lies one step below `1.0`. Exact for up to 24 bits.
///
/// ```
/// use oxiaudio_core::pcm_to_f32;
///
/// assert_eq!(pcm_to_f32(-32_768, 16), -1.0);
/// assert_eq!(pcm_to_f32(16_384, 16), 0.5);
/// ```
#[inline]
#[must_use]
pub fn pcm_to_f32(value: i32, bits: u32) -> f32 {
    value as f32 / (1_u32 << (bits.clamp(1, 32) - 1)) as f32
}

/// Convert `f32` to a signed integer of `bits` (1 to 32) bits: times `2^(bits - 1)`, rounded to the nearest
/// integer, limited to the range.
///
/// This gives back every integer that [`pcm_to_f32`] converted without loss. `-1.0` is the lowest integer. `1.0`
/// lies one step above the highest one and is limited to it, as is everything beyond, infinity included.
/// NaN becomes 0.
///
/// ```
/// use oxiaudio_core::f32_to_pcm;
///
/// assert_eq!(f32_to_pcm(-1.0, 24), -8_388_608);
/// assert_eq!(f32_to_pcm(1.0, 24), 8_388_607);
/// assert_eq!(f32_to_pcm(1.0, 32), i32::MAX);
/// ```
#[inline]
#[must_use]
pub fn f32_to_pcm(value: f32, bits: u32) -> i32 {
    let one = 1_i64 << (bits.clamp(1, 32) - 1);
    let scaled = f64::from(value) * one as f64;
    // Exact in f64, and unlike `round` no function call on processors without an instruction for it.
    // The cast cuts, limits to 32 bits, and makes NaN 0.
    let rounded = (scaled + 0.5_f64.copysign(scaled)) as i32;
    rounded.clamp(-one as i32, (one - 1) as i32)
}

/// A PCM sample type convertible to/from a normalized `f32`.
pub trait Sample: Copy + Send + Sync + 'static {
    /// The silence value for this sample type (0.0 for float, midpoint for `u8`).
    const EQUILIBRIUM: Self;
    /// The maximum positive amplitude representable by this type.
    const MAX_AMPLITUDE: Self;

    /// Convert this sample to a normalized `f32` in `[-1.0, 1.0]`.
    fn to_f32(self) -> f32;

    /// Construct this sample from a normalized `f32` (rounded, and limited to the
    /// range of the type, for integer targets; see [`f32_to_pcm`]).
    fn from_f32(value: f32) -> Self;
}

impl Sample for f32 {
    const EQUILIBRIUM: Self = 0.0;
    const MAX_AMPLITUDE: Self = 1.0;

    #[inline]
    fn to_f32(self) -> f32 {
        self
    }

    #[inline]
    fn from_f32(value: f32) -> Self {
        value
    }
}

impl Sample for f64 {
    const EQUILIBRIUM: Self = 0.0;
    const MAX_AMPLITUDE: Self = 1.0;

    #[inline]
    fn to_f32(self) -> f32 {
        self as f32
    }

    #[inline]
    fn from_f32(value: f32) -> Self {
        value as f64
    }
}

impl Sample for i16 {
    const EQUILIBRIUM: Self = 0;
    const MAX_AMPLITUDE: Self = i16::MAX;

    #[inline]
    fn to_f32(self) -> f32 {
        pcm_to_f32(i32::from(self), 16)
    }

    #[inline]
    fn from_f32(value: f32) -> Self {
        f32_to_pcm(value, 16) as i16
    }
}

impl Sample for i32 {
    const EQUILIBRIUM: Self = 0;
    const MAX_AMPLITUDE: Self = i32::MAX;

    #[inline]
    fn to_f32(self) -> f32 {
        pcm_to_f32(self, 32)
    }

    #[inline]
    fn from_f32(value: f32) -> Self {
        f32_to_pcm(value, 32)
    }
}

impl Sample for u8 {
    /// 8-bit unsigned PCM is biased at 128 (the silence midpoint).
    const EQUILIBRIUM: Self = 128;
    const MAX_AMPLITUDE: Self = u8::MAX;

    #[inline]
    fn to_f32(self) -> f32 {
        pcm_to_f32(i32::from(self) - 128, 8)
    }

    #[inline]
    fn from_f32(value: f32) -> Self {
        (f32_to_pcm(value, 8) + 128) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_roundtrip_identity() {
        for &v in &[-1.0f32, -0.5, 0.0, 0.5, 1.0] {
            assert!((f32::from_f32(v).to_f32() - v).abs() < 1e-9);
        }
    }

    #[test]
    fn i16_roundtrip_within_lsb() {
        for &v in &[-1.0f32, -0.5, 0.0, 0.25, 1.0] {
            let s = i16::from_f32(v);
            assert!((s.to_f32() - v).abs() <= 1.0 / 32_768.0);
        }
    }

    #[test]
    fn u8_silence_is_midpoint() {
        assert_eq!(u8::EQUILIBRIUM, 128);
        assert!((u8::EQUILIBRIUM.to_f32()).abs() < 1e-2);
        assert_eq!(u8::from_f32(0.0), 128);
        assert_eq!(u8::from_f32(1.0), 255);
        assert_eq!(u8::from_f32(-1.0), 0);
    }

    #[test]
    fn clamping_saturates() {
        assert_eq!(i16::from_f32(2.0), i16::MAX);
        assert_eq!(i16::from_f32(-2.0), i16::MIN);
        assert_eq!(i32::from_f32(5.0), i32::MAX);
        assert_eq!(i32::from_f32(-5.0), i32::MIN);
    }

    #[test]
    fn every_depth_returns_and_is_limited() {
        for bits in 1..=32_u32 {
            let one = 1_i64 << (bits - 1);
            let (low, high) = (-one as i32, (one - 1) as i32);
            // Integers with at most 24 significant bits, both ends included
            let step = 1_i64 << bits.saturating_sub(24);
            for k in [-one, -one / 2, -step, 0, one / 2 - step, one - step] {
                let k = k as i32;
                assert_eq!(f32_to_pcm(pcm_to_f32(k, bits), bits), k, "{bits} bits");
            }
            for s in [1.0, 1.5, f32::MAX, f32::INFINITY] {
                assert_eq!(f32_to_pcm(s, bits), high, "{bits} bits, {s}");
                assert_eq!(f32_to_pcm(-s, bits), low, "{bits} bits, -{s}");
            }
            assert_eq!(f32_to_pcm(f32::NAN, bits), 0);
        }
    }

    #[test]
    fn halves_round_away_from_zero_and_less_does_not() {
        let step = 1.0 / 32_768.0_f32;
        for (steps, want) in [(0.5_f32, 1), (0.499_999_97, 0), (1.5, 2), (2.499_999_8, 2)] {
            assert_eq!(f32_to_pcm(steps * step, 16), want, "{steps}");
            assert_eq!(f32_to_pcm(-steps * step, 16), -want, "-{steps}");
        }
        assert_eq!(f32_to_pcm(f32::MIN_POSITIVE, 32), 0);
    }

    #[test]
    fn equilibrium_and_max_constants() {
        assert_eq!(f32::EQUILIBRIUM, 0.0);
        assert_eq!(f32::MAX_AMPLITUDE, 1.0);
        assert_eq!(i16::MAX_AMPLITUDE, i16::MAX);
        assert_eq!(i32::EQUILIBRIUM, 0);
    }
}
