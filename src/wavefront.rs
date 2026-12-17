use std::{arch::x86_64::*, mem::transmute, sync::OnceLock};

use crate::{
	CONTEXTS, Error, FittedRaster, PREDICTION_TAPS, ROW_STREAMS, Result, SCALE, SymbolStream, filled,
	native_pool::Signal, ranked_residual, regions,
};

use entropy::Entropy;

macro_rules! fitted_groups {
	($regime:expr, $ordinary:expr, $h:expr, $v:expr, $w:expr, $n:expr, $corner:expr,
        $gt:ident, $max:ident, $min:ident, $splat:ident, $and:ident, $xor:ident) => {{
		use crate::fitted_regimes::Regime;
		match $regime {
			Regime::Orientation => $ordinary,
			Regime::Activity(lo, hi) => {
				let spread = $max($h, $v);
				($gt(spread, $splat(i32::from(lo))), $gt(spread, $splat(i32::from(hi))))
			},
			Regime::Polarity => ($gt($min($w, $n), $corner), $gt($corner, $max($w, $n))),
			Regime::Balanced(threshold) => {
				let active = $gt($max($h, $v), $splat(i32::from(threshold)));
				let horizontal = $and(active, $gt($h, $v));
				(horizontal, $xor(active, horizontal))
			},
			Regime::Gradient | Regime::Curvature => $ordinary,
		}
	}};
}

#[derive(Clone, Copy)]
pub(crate) enum Tier {
	Scalar,
	Sse,
	Avx,
}

#[cfg(test)]
thread_local! {
	static TEST_TIER: std::cell::Cell<Option<Tier>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn tier() -> Tier {
	#[cfg(test)]
	if let Some(tier) = TEST_TIER.get() {
		return tier;
	}
	static TIER: OnceLock<Tier> = OnceLock::new();
	*TIER.get_or_init(|| {
		if is_x86_feature_detected!("avx2") {
			Tier::Avx
		} else if is_x86_feature_detected!("sse4.2") {
			Tier::Sse
		} else {
			Tier::Scalar
		}
	})
}

pub(crate) fn decode_joint<'a>(
	pixels: &mut [u8],
	width: usize,
	alpha: u8,
	payload: &'a [u8],
	models: &[[u32; SCALE as usize]],
	streams: &mut [SymbolStream<'a>; ROW_STREAMS],
) -> Option<Result<()>> {
	if matches!(tier(), Tier::Avx) && payload.len() <= i32::MAX as usize {
		Some(unsafe { joint::decode(pixels, width, alpha, payload, models, streams) })
	} else {
		None
	}
}

pub(crate) fn decode<'a>(
	raster: &FittedRaster<'_>,
	models: &[[u32; SCALE as usize]],
	streams: &mut [SymbolStream<'a>; ROW_STREAMS],
	pixels: &mut [u8],
	payload: &'a [u8],
	ranked: bool,
) -> Option<Result<()>> {
	if raster.context_trees.is_some_and(|map| map.lookups.iter().any(Option::is_some)) {
		return decode_kind::<LOOKUP_RANK, false>(raster, models, streams, pixels, payload);
	}
	if raster.context_trees.is_some() {
		return decode_kind::<TREE_RANK, false>(raster, models, streams, pixels, payload);
	}
	if raster.spatial.is_some() {
		return decode_kind::<SPATIAL_RANK, false>(raster, models, streams, pixels, payload);
	}
	if raster.guide.is_some() {
		if raster.direct_symbols == crate::saturation::DIRECT_RANK_TAG {
			return decode_kind::<DIRECT_RANK, true>(raster, models, streams, pixels, payload);
		}
		return decode_kind::<0, true>(raster, models, streams, pixels, payload);
	}
	if raster.direct_symbols == crate::saturation::DIRECT_RANK_TAG {
		return decode_kind::<DIRECT_RANK, false>(raster, models, streams, pixels, payload);
	}
	if raster.direct_symbols == crate::saturation::TAG {
		return decode_kind::<LITERALS, false>(raster, models, streams, pixels, payload);
	}
	if ranked {
		decode_kind::<ESCAPED_RANK, false>(raster, models, streams, pixels, payload)
	} else {
		decode_kind::<0, false>(raster, models, streams, pixels, payload)
	}
}

const ESCAPED_RANK: u8 = 1;
const LITERALS: u8 = 2;
const DIRECT_RANK: u8 = 3;
const SPATIAL_RANK: u8 = 4;
const TREE_RANK: u8 = 5;
const LOOKUP_RANK: u8 = 6;
const BINNED_RANK: u8 = 8;

fn decode_kind<'a, const MODE: u8, const GUIDED: bool>(
	raster: &FittedRaster<'_>,
	models: &[[u32; SCALE as usize]],
	streams: &mut [SymbolStream<'a>; ROW_STREAMS],
	pixels: &mut [u8],
	payload: &'a [u8],
) -> Option<Result<()>> {
	if raster.linked() {
		decode_tier::<true, MODE, GUIDED>(raster, models, streams, pixels, payload)
	} else {
		decode_tier::<false, MODE, GUIDED>(raster, models, streams, pixels, payload)
	}
}

fn decode_tier<'a, const LINKED: bool, const MODE: u8, const GUIDED: bool>(
	raster: &FittedRaster<'_>,
	models: &[[u32; SCALE as usize]],
	streams: &mut [SymbolStream<'a>; ROW_STREAMS],
	pixels: &mut [u8],
	payload: &'a [u8],
) -> Option<Result<()>> {
	// tier() already checks what the cpu supports
	match tier() {
		Tier::Scalar => None,
		Tier::Sse => {
			Some(unsafe { decode_sse::<LINKED, MODE, GUIDED>(raster, models, streams, pixels, payload) })
		},
		Tier::Avx => {
			Some(unsafe { decode_avx::<LINKED, MODE, GUIDED>(raster, models, streams, pixels, payload) })
		},
	}
}

macro_rules! upper_lane {
	($value:expr, 4) => {
		_mm_slli_si128::<4>($value)
	};
	($value:expr, 8) => {
		_mm256_permutevar8x32_epi32($value, _mm256_set_epi32(6, 5, 4, 3, 2, 1, 0, 0))
	};
}

macro_rules! remap_context {
	($plane:expr, $classes:expr, $buckets:expr, 4) => {{
		let [a, b, c, d] = $plane.compact.map(|v| v as i32);
		let packed = _mm_setr_epi32(a, b, c, d);
		let index = _mm_or_si128(_mm_slli_epi32::<2>($classes), _mm_srli_epi32::<1>($buckets));
		let pairs = _mm_shuffle_epi8(packed, index);
		let labels = _mm_blendv_epi8(pairs, _mm_srli_epi32::<4>(pairs), _mm_slli_epi32::<7>($buckets));
		_mm_add_epi32(_mm_set1_epi32($plane.base as i32), _mm_and_si128(labels, _mm_set1_epi32(15)))
	}};
	($plane:expr, $classes:expr, $buckets:expr, 8) => {{
		let [a, b, c, d] = $plane.compact;
		let rows = _mm256_setr_epi32(a as i32, b as i32, c as i32, d as i32, 0, 0, 0, 0);
		let maps = _mm256_permutevar8x32_epi32(rows, $classes);
		let labels = _mm256_srlv_epi32(maps, _mm256_slli_epi32::<2>($buckets));
		_mm256_add_epi32(_mm256_set1_epi32($plane.base as i32), _mm256_and_si256(labels, _mm256_set1_epi32(15)))
	}};
}

macro_rules! remap_lookup {
	($plane:expr, $classes:expr, $buckets:expr, 4) => {{
		let class: [i32; 4] = unsafe { transmute($classes) };
		let bucket: [i32; 4] = unsafe { transmute($buckets) };
		let mapped: [i32; 4] =
			std::array::from_fn(|i| $plane.index(class[i] as usize, bucket[i] as usize) as i32);
		unsafe { transmute::<[i32; 4], __m128i>(mapped) }
	}};
	($plane:expr, $classes:expr, $buckets:expr, 8) => {{
		let [a, b, c, d, e, f, g, h] = $plane.rows.map(|v| v as i32);
		let rows = _mm256_setr_epi32(a, b, c, d, e, f, g, h);
		let maps = _mm256_permutevar8x32_epi32(rows, $classes);
		let labels = _mm256_srlv_epi32(maps, _mm256_slli_epi32::<2>($buckets));
		_mm256_add_epi32(_mm256_set1_epi32($plane.base as i32), _mm256_and_si256(labels, _mm256_set1_epi32(15)))
	}};
}

struct WavefrontBand<'a, 'b> {
	raster: &'b FittedRaster<'b>,
	models: &'b [[u32; SCALE as usize]],
	streams: &'b mut [SymbolStream<'a>; ROW_STREAMS],
	payload: &'a [u8],
	pixels: &'b mut [[u8; 4]],
	prior: Vec<u8>,
	guide: Option<crate::crossguide::Reader>,
}

const CHANNEL_FROM_ARGUMENT: usize = 4;
const TAP_PAIRS: usize = PREDICTION_TAPS.div_ceil(2);
const HISTORY_FIELDS: usize = 3;

fn coefficient_pair(taps: [i32; PREDICTION_TAPS], i: usize) -> i32 {
	let low = i32::from(taps[2 * i] as u16);
	let high = taps.get(2 * i + 1).copied().unwrap_or(0);
	low | (high << 16)
}

macro_rules! blend_index {
	($regime:expr, $h:expr, $v:expr, $taps:expr,
        $abs:ident, $sub:ident, $add:ident, $min:ident, $max:ident,
        $gt:ident, $and:ident, $splat:ident, $shift:ident $(,)?) => {{
		let (mut h, mut v) = ($h, $v);
		if $regime == crate::fitted_regimes::Regime::Curvature {
			h = $add(h, $abs($sub($taps[0], $taps[5])));
			v = $add(v, $abs($sub($taps[1], $taps[4])));
		}
		let weak = $min(h, v);
		let strong = $max(h, v);
		let bias = $splat(2);
		let a = $gt(strong, $add(weak, bias));
		let b = $gt(strong, $add($shift::<1>(weak), bias));
		let c = $gt(strong, $add($shift::<2>(weak), bias));
		$add($and($gt(v, h), $splat(4)), $sub($sub($sub($splat(0), a), b), c))
	}};
}

macro_rules! apply_envelope {
	($mode:expr, $value:expr, $w:expr, $n:expr, $ne:expr,
        $min:ident, $max:ident, $add:ident, $shift:ident, $splat:ident) => {{
		use crate::fitted_regimes::Envelope;
		if $mode == Envelope::Off {
			$value
		} else {
			let range_min = $min($min($w, $n), $ne);
			let range_max = $max($max($w, $n), $ne);
			let limited = $min($max($value, range_min), range_max);
			if $mode == Envelope::Hard { limited } else { $shift::<1>($add($add($value, limited), $splat(1))) }
		}
	}};
}

fn slope_pair(weights: [i8; 2], blend: bool) -> i32 {
	let [x, y] = weights.map(|v| i32::from(v) << if blend { 3 } else { 1 });
	(x & 65535) | (y << 16)
}

macro_rules! slope_product {
	($x:expr, $y:expr, $xx:expr, $yy:expr, $weights:expr,
     $or:ident, $sh:ident, $add:ident, $sub:ident, $min:ident, $max:ident, $madd:ident) => {{
		let near = $or($x, $sh::<16>($y));
		let swap = $or($y, $sh::<16>($x));
		let far = $or($xx, $sh::<16>($yy));
		let next = $sub($add(near, near), far);
		let limited = $max($min(near, swap), $min(next, $max(near, swap)));
		$madd($sub(limited, near), $weights)
	}};
}

#[target_feature(enable = "sse4.2")]
fn blend_weights_sse(groups: [[i32; PREDICTION_TAPS]; 3]) -> [[__m128i; 2]; TAP_PAIRS] {
	let groups = crate::fitted_regimes::blend_taps(groups);
	std::array::from_fn(|i| {
		let [a, b, c, d, e, f, g, h] = groups.map(|taps| coefficient_pair(taps, i));
		[_mm_setr_epi32(a, b, c, d), _mm_setr_epi32(e, f, g, h)]
	})
}

#[target_feature(enable = "sse4.2")]
fn blend_lookup_sse([a, b]: [__m128i; 2], index: __m128i) -> __m128i {
	let mask = _mm_or_si128(_mm_mullo_epi32(index, _mm_set1_epi32(0x0404_0404)), _mm_set1_epi32(0x0302_0100));
	_mm_blendv_epi8(
		_mm_shuffle_epi8(a, mask),
		_mm_shuffle_epi8(b, mask),
		_mm_cmpgt_epi32(index, _mm_set1_epi32(3)),
	)
}

#[target_feature(enable = "avx2")]
fn blend_weights_avx(groups: [[i32; PREDICTION_TAPS]; 3]) -> [__m256i; TAP_PAIRS] {
	let groups = crate::fitted_regimes::blend_taps(groups);
	std::array::from_fn(|i| {
		let [a, b, c, d, e, f, g, h] = groups.map(|taps| coefficient_pair(taps, i));
		_mm256_setr_epi32(a, b, c, d, e, f, g, h)
	})
}

struct FourRows<'a> {
	states: [[u32; 4]; 4],
	bytes: [&'a [u8]; 4],
}

impl<'a> FourRows<'a> {
	fn open(rows: &[SymbolStream<'a>; 4]) -> Self {
		let states = std::array::from_fn(|slot| {
			std::array::from_fn(|i| rows[i].state[(rows[i].lane + slot + 2 * i) & 3] as u32)
		});
		Self {
			states,
			bytes: std::array::from_fn(|i| rows[i].source),
		}
	}

	fn finish(self, rows: &mut [SymbolStream<'a>; 4], width: usize) {
		for (i, row) in rows.iter_mut().enumerate() {
			for slot in 0..4 {
				row.state[(row.lane + slot + 2 * i) & 3] = u64::from(self.states[slot][i]);
			}
			row.source = self.bytes[i];
			row.lane = (row.lane + width) & 3;
		}
	}

	#[inline(always)]
	fn next(
		&mut self,
		slot: usize,
		contexts: [i32; 4],
		models: &[[u32; SCALE as usize]],
		first: usize,
		end: usize,
		limit: u16,
	) -> Result<[i32; 4]> {
		let states = &mut self.states[slot];
		let bytes = &mut self.bytes;
		if first == 0 && end == 4 && bytes.iter().all(|b| b.len() >= 2) {
			let words = bytes
				.each_ref()
				.map(|src| u32::from(u16::from_le_bytes([src[0], src[1]])));
			let entries = std::array::from_fn::<_, 4, _>(|i| {
				models[contexts[i] as usize][(states[i] & (SCALE - 1)) as usize]
			});
			let symbols = entries.map(|v| (v & 511) as i32);
			if symbols.iter().any(|&v| v > i32::from(limit)) {
				return Err(Error::Invalid);
			}
			let next = std::array::from_fn::<_, 4, _>(|i| {
				let v = entries[i];
				(states[i] >> 11) * (v >> 20) + ((v >> 9) & (SCALE - 1))
			});
			for i in 0..4 {
				let need = next[i] < crate::LOWER as u32;
				bytes[i] = &bytes[i][2 * usize::from(need)..];
				states[i] = if need { (next[i] << 16) | words[i] } else { next[i] };
			}
			return Ok(symbols);
		}
		let mut symbols = [0; 4];
		for i in first..end {
			let (value, symbol) = SymbolStream::step(&models[contexts[i] as usize], u64::from(states[i]));
			if symbol > limit {
				return Err(Error::Invalid);
			}
			states[i] = SymbolStream::refill(&mut bytes[i], value)? as u32;
			symbols[i] = i32::from(symbol);
		}
		Ok(symbols)
	}
}

macro_rules! decoder {
    ($name:ident, $plane:ident, $feature:literal, $vector:ty, $lanes:tt, $blend_weights:ident, $lookup:ident; $($ops:tt)*) => {
        #[target_feature(enable = $feature)]
        unsafe fn $name<'a, const LINKED: bool, const MODE: u8, const GUIDED: bool>(
            raster: &FittedRaster<'_>,
            models: &[[u32; SCALE as usize]],
            streams: &mut [SymbolStream<'a>; ROW_STREAMS],
            bytes: &mut [u8],
            payload: &'a [u8],

        ) -> Result<()> {
            let needs_prior = raster.pool.is_some_and(|pool| (!LINKED && pool.needs_prior(1)) || pool.needs_prior(2));
            let needs_prior = needs_prior || (MODE == TREE_RANK
                && raster.context_trees.is_some_and(|map| map.needs_prior(1) || map.needs_prior(2)));
            let prior = if needs_prior {
                filled(bytes.len() / 4, 0u8)?
            } else {
                Vec::new()
            };
            let guide = if GUIDED {
                Some(crate::crossguide::Reader::new(raster.guide.ok_or(Error::Invalid)?, bytes.len() / 4)?)
            } else {
                None
            };
            let mut band = WavefrontBand {
                raster,
                models,
                streams,
                payload,
                pixels: bytes.as_chunks_mut::<4>().0,
                prior,
                guide,
            };
            let mut history = [filled(raster.width, [0i32; HISTORY_FIELDS])?,
                               filled(raster.width, [0i32; HISTORY_FIELDS])?];
            macro_rules! plane {
                ($alternate:literal, $channel:expr, $mode:ident) => {{
                    let channel = $channel;
                    unsafe {
                        if $lanes == 4 && $mode != DIRECT_RANK {
                            $plane::<CHANNEL_FROM_ARGUMENT, LINKED, $mode, GUIDED, $alternate>(
                                &mut band, &mut history, channel,
                            )
                        } else {
                            match channel {
                                0 => $plane::<0, LINKED, $mode, GUIDED, $alternate>(&mut band, &mut history, channel),
                                1 => $plane::<1, LINKED, $mode, GUIDED, $alternate>(&mut band, &mut history, channel),
                                2 => $plane::<2, LINKED, $mode, GUIDED, $alternate>(&mut band, &mut history, channel),
                                _ => $plane::<3, LINKED, $mode, GUIDED, $alternate>(&mut band, &mut history, channel),
                            }
                        }
                    }
                }};
            }
            macro_rules! plane_with_regime {
                ($channel:expr, $mode:ident) => {{
                    let channel = $channel;
                    let alternate = raster.color.regimes.get(channel).is_some_and(|regime| {
                        *regime != crate::fitted_regimes::Regime::Orientation
                    });
                    if alternate { plane!(true, channel, $mode) } else { plane!(false, channel, $mode) }
                }};
            }
            for channel in 0..raster.weights.len() {
                if MODE == LOOKUP_RANK && raster.context_trees
                    .and_then(|map| map.lookups[channel]).is_some_and(|plan| plan.bins.is_some())
                {
                    plane_with_regime!(channel, BINNED_RANK)?;
                    continue;
                }
                plane_with_regime!(channel, MODE)?;
            }
            Ok(())
        }

        #[target_feature(enable = $feature)]
        unsafe fn $plane<
            const CHANNEL: usize, const LINKED: bool, const MODE: u8,
            const GUIDED: bool, const ALTERNATE: bool,
        >(
            band: &mut WavefrontBand<'_, '_>,
            history: &mut [Vec<[i32; HISTORY_FIELDS]>; 2],
            channel: usize,
        ) -> Result<()> {
            use std::arch::x86_64::{$($ops)*};

            let channel = if CHANNEL == CHANNEL_FROM_ARGUMENT { channel } else { CHANNEL };
            let WavefrontBand { raster, models, streams, payload, pixels, prior,
                guide } = band;
            let width = raster.width;
            let height = pixels.len() / width;
            let local_grid = if LINKED && matches!(channel, 1 | 2) { raster.local_links } else { None };
            let channels = raster.weights.len();
            let pooled = raster.pool.map(|pool| pool.0[channel]);
            let tree = if MODE == TREE_RANK { raster.context_trees.and_then(|map| map.trees[channel]) } else { None };
            let pooled = pooled.filter(|_| tree.is_none());
            let context_lookup = if MODE == LOOKUP_RANK {
                raster.context_trees.and_then(|map| map.lookups[channel])
                    .map(|plan| {
                        let rules = plan.rules.map(|rule| (rule.id, splat(rule.bound)));
                        (plan, rules)
                    })
            } else {
                None
            };
            let cue_bins = if MODE == BINNED_RANK {
                let plan = raster.context_trees.and_then(|map| map.lookups[channel]).ok_or(Error::Invalid)?;
                let bins = plan.bins.ok_or(Error::Invalid)?;
                Some((plan, bins.id, splat(i32::from(bins.origin)),
                    _mm_cvtsi32_si128(i32::from(bins.shift)), splat(bins.maximum()),
                    (bins.second.id, splat(bins.second.bound))))
            } else {
                None
            };
            let pooled = pooled.filter(|_| MODE != BINNED_RANK);
            let pooled = pooled.filter(|_| context_lookup.is_none());
            let context_base = splat(pooled.map_or(channel * CONTEXTS, |plane| plane.base) as i32);
            let remap = pooled.filter(|plane| plane.signal != Signal::Activity);
            let expanded_spatial = MODE == SPATIAL_RANK
                && raster.spatial.is_some_and(crate::spatial_tables::Map::expanded);
            let use_tile_labels = expanded_spatial || remap.is_some_and(|plane| plane.signal.uses_tile());
            let save_error_class = !(LINKED && channel == 0)
                && raster.pool.is_some_and(|pool| pool.needs_prior(channel + 1));
            let save_tree_prior = MODE == TREE_RANK
                && raster.context_trees.is_some_and(|map| map.needs_prior(channel + 1));
            let region_step = regions::context_offset(channels);
            let order = raster.color.order;
            let carry_first = LINKED && channel == 1;
            let carry_second = LINKED && channel == 2;
            let regime = raster.color.regimes.get(channel)
                .copied().unwrap_or(crate::fitted_regimes::Regime::Orientation);
            let (corrections, guide_errors) = if GUIDED {
                let guide = guide.as_mut().ok_or(Error::Invalid)?;
                guide.prepare(pixels, width, order[0], channel);
                guide.plane_mut(channel)
            } else {
                (&[][..], &mut [][..])
            };
            let color_shift = order.map(|index| _mm_cvtsi32_si128((8 * index) as i32));
            let color_weight = splat(i32::from(raster.color.blend));
            let curve = raster.color.curves.get(channel.wrapping_sub(1))
                .filter(|&&curve| curve != crate::fitted_regimes::curves::Curve::IDENTITY)
                .map(|curve| (curve.1.map(|value| splat(i32::from(value))),
                     curve.segments().map(|segment| segment.map(|value| splat(value)))));
            let link_weights = raster.links.0.map(|weight| splat(i32::from(weight)));
            let [a,b] = raster.color.cue_weights(channel);
            let cue = splat(a | b << 16);
            let steps: [i32; $lanes] = std::array::from_fn(|lane| 2 * lane as i32);
            let steps: $vector = unsafe { transmute(steps) };
            let zero = splat(0);
            let limit = splat(width as i32);
            let edge = splat(width as i32 - 1);
            let byte_mask = splat(255);
            let bias = splat(128);
            let [mut above, mut below] = history.each_mut();
            let base_weights = raster.color.prediction_taps(channel, raster.weights[channel]);
            let envelope = raster.color.envelope.get(channel).copied().unwrap_or_default();
            let use_above_left = base_weights.iter().any(|weights| weights[8] != 0);
            let use_north3 = false;
            let pair_count = 4;
            let pair_count = pair_count + usize::from(use_above_left || use_north3);
            let pack = |sets: [[i32; PREDICTION_TAPS]; 3]| sets.map(|taps| {
                std::array::from_fn::<_, TAP_PAIRS, _>(|i| splat(coefficient_pair(taps, i)))
            });
            let weights = pack(base_weights);
            let blended = (ALTERNATE && regime.blend()).then(|| $blend_weights(base_weights));
            let slope = raster.color.slope.get(channel).copied().unwrap_or_default();
            let slope_weights = splat(slope_pair(slope, blended.is_some()));
            let adapted = raster.strips.map(|map| (map, [0, 1].map(|class| {
                let coefficients = map.weights(channel, class, base_weights);
                let blend = (ALTERNATE && regime.blend()).then(|| $blend_weights(coefficients));
                (pack(coefficients), blend)
            })));
            let origin = if channel == 0 { 0 } else { 255 };
            let start = splat(origin);
            let origin_row = [origin, origin, 0];
            above.fill(origin_row);

            let bank = raster.banks.get(channel).copied().unwrap_or_default();
            let tiled_bank = bank.step != 0 && !bank.repeated;
            let mut phases = [[zero; 8]; 8 / $lanes];
            if bank.repeated {
                for (block, row) in phases.iter_mut().enumerate() {
                    for (time, slot) in row.iter_mut().enumerate() {
                        let offsets: [i32; $lanes] = std::array::from_fn(|lane| {
                            bank.offset((time + 16 - 2 * lane) & 7, block * $lanes + lane) as i32
                        });
                        *slot = unsafe { transmute::<[i32; $lanes], $vector>(offsets) };
                    }
                }
            }
            for y in (0..height).step_by($lanes) {
                let (weights, blended) = adapted.as_ref().map_or((&weights, &blended), |(map, banks)| {
                    let (weights, blended) = &banks[map.label(y, channel)];
                    (weights, blended)
                });
                let phases = &phases[(y & 7) / $lanes];
                let mut bank_now = if tiled_bank { splat(bank.offset(0, y) as i32) } else { zero };
                let mut bank_before = bank_now;
                let mut bank_edge = zero;
                let mut bank_next = if tiled_bank && width > 32 { 32 } else { usize::MAX };
                let rows = (height - y).min($lanes);
                let mut link_weights_now = splat(local_grid.map_or(0, |grid| grid.packed_weights(0, y, raster.links)));
                let mut link_weights_prev = link_weights_now;
                let mut link_boundary = zero;
                let mut next_link = if local_grid.is_some() && width > crate::feedback::TILE {
                    crate::feedback::TILE
                } else {
                    usize::MAX
                };
                let (tile_row, tile_shift) = if use_tile_labels {
                    raster.spatial.ok_or(Error::Invalid)?.row(y)
                } else {
                    (&[][..], 0)
                };
                let read_tile = |cell: u8| splat(i32::from((cell >> (2 * channel)) & 3));
                let mut tile_label = read_tile(tile_row.first().copied().unwrap_or(0));
                let mut previous_tile_label = tile_label;
                let mut tile_boundary = zero;
                let mut next_tile = if tile_row.len() > 1 { 1 << tile_shift } else { usize::MAX };
                let mut entropy = if $lanes == ROW_STREAMS && rows == ROW_STREAMS {
                    Some(Entropy::open(streams, *payload)?)
                } else {
                    None
                };
                let mut four = if $lanes == 4 && rows == 4 && MODE != ESCAPED_RANK {
                    let group = streams[y % ROW_STREAMS..].first_chunk::<4>().ok_or(Error::Invalid)?;
                    Some(FourRows::open(group))
                } else {
                    None
                };
                let (mut left, mut left2) = (start, start);
                let mut left3 = start;
                let [mut up1, mut up2, mut up3, mut up4] = [start; 4];
                let mut up5 = start;
                let (mut error, mut up_error1, mut up_error2) = (zero, zero, zero);
                let mut lag_sum = zero;
                let mut offsets = [0i32; $lanes];
                let mut region = zero;

                macro_rules! step {
                    ($step_time:expr, $begin_lane:expr, $end_lane:expr) => {{
                        let time = $step_time;
                            let seed = |x: usize| above.get(x).copied().unwrap_or(origin_row);
                            let row_seed = seed(time);
                            let [older, top, top_err, ..] = row_seed;
                            let north = insert::<0>(up2, top);
                            let corner = insert::<0>(up3, seed(time.wrapping_sub(1))[1]);
                            let corner2 = insert::<0>(up4, seed(time.wrapping_sub(2))[1]);
                            let older_row = insert::<0>(upper_lane!(up4, $lanes), older);
                            let older_row = insert::<1>(older_row, seed(time.wrapping_sub(2))[1]);
                            let above_left = if use_above_left {
                                let older_left = seed(time.wrapping_sub(1))[0];
                                let top_left = seed(time.wrapping_sub(3))[1];
                                insert::<1>(insert::<0>(upper_lane!(up5, $lanes), older_left), top_left)
                            } else {
                                zero
                            };
                            let column = sub(splat(time as i32), steps);
                            let bank_delta = if tiled_bank {
                                if time == bank_next {
                                    bank_before = bank_now;
                                    bank_now = splat(bank.offset(time, y) as i32);
                                    bank_edge = splat(time as i32);
                                    bank_next = if time + 32 < width { time + 32 } else { usize::MAX };
                                }
                                blend(bank_now, bank_before, gt(bank_edge, column))
                            } else {
                                phases[time & 7]
                            };
                            let near = insert::<0>(up1, seed((time + 1).min(width - 1))[1]);
                            let full = $begin_lane == 0 && $end_lane == $lanes;
                            let east = if full { near } else { blend(near, north, eq(column, edge)) };
                            let top_error = insert::<0>(up_error2, top_err);

                            let h = abs(sub(north, corner));
                            let v = abs(sub(left, corner));
                            let horizontal = gt(h, add(v, v));
                            let vertical = gt(v, add(h, h));
                            let (group_one, group_two) =
                                if ALTERNATE {
                                    fitted_groups!(
                                        regime, (horizontal, vertical), h, v, left, north, corner,
                                        gt, max, min, splat, and, xor
                                    )
                                } else {
                                    (horizontal, vertical)
                                };
                            let first = $begin_lane;
                            let end = $end_lane;
                            let taps = [left, north, corner, east, older_row, left2, corner2,
                                left3,
                                above_left];
                            let lookup = blended.as_ref().map(|table| (table, blend_index!(
                                regime, h, v, taps, abs, sub, add, min, max, gt, and, splat, shift_left,
                            )));
                            let mut dot = if slope == [0; 2] { zero } else {
                                slope_product!(left, north, left2, older_row, slope_weights,
                                               or, shift_left, add16, sub16, min16, max16, madd)
                            };
                            for i in 0..pair_count {
                                let packed = taps.get(2 * i + 1).map_or(taps[2 * i], |&high| {
                                    or(taps[2 * i], shift_left::<16>(high))
                                });
                                let ordinary = || blend(
                                    blend(weights[0][i], weights[1][i], group_one),
                                    weights[2][i], group_two,
                                );
                                let chosen = lookup.map_or_else(ordinary, |(table, index)| {
                                    $lookup(table[i], index)
                                });
                                dot = add(dot, madd(packed, chosen));
                            }

                            if $lanes == 4 {
                                if let Some(map) = raster.regions
                                    && (time & 1) == 0
                                {
                                    for (lane, offset) in offsets.iter_mut().enumerate().take(end).skip(first) {
                                        let x = time - 2 * lane;
                                        if x % regions::SIDE == 0 {
                                            let pos = (y + lane) * width + x;
                                            *offset = (map.segment(pos).1 * region_step) as i32;
                                        }
                                    }
                                    region = unsafe { transmute::<[i32; $lanes], $vector>(offsets) };
                                }
                            } else {
                                let boundary_lane = (time / 2) % (regions::SIDE / 2);
                                if let Some(map) = raster.regions
                                    && (time & 1) == 0
                                    && (first..end).contains(&boundary_lane)
                                {
                                    let x = time - 2 * boundary_lane;
                                    let pos = (y + boundary_lane) * width + x;
                                    offsets[boundary_lane] = (map.segment(pos).1 * region_step) as i32;
                                    region = unsafe { transmute::<[i32; $lanes], $vector>(offsets) };
                                }
                            }
                            let dx = add(h, abs(sub(left, left2)));
                            let dy = add(v, abs(sub(north, older_row)));
                            let texture = add(max(h, v), add(abs(sub(east, north)), min(dx, dy)));
                            let neighbors = add(abs(error), abs(top_error));
                            let history = max(shift::<2>(lag_sum), splat(1));
                            lag_sum = add(sub(lag_sum, shift::<3>(lag_sum)), neighbors);
                            let spread = add(texture, neighbors);
                            let packed_chroma: Option<$vector> = None;
                            let (low, hint, brightness) = if let Some(packed) = packed_chroma {
                                (and(packed, byte_mask), shift::<24>(shift_left::<16>(packed)),
                                 and(shift::<19>(packed), splat(192)))
                            } else if matches!(channel, 1 | 2) {
                                let mut packed = [0i32; $lanes];
                                for lane in first..end {
                                    let pixel = pixels[(y + lane) * width + time - 2 * lane];
                                    packed[lane] = i32::from_le_bytes(pixel);
                                }
                                let color: $vector = unsafe { transmute(packed) };
                                let brightness = and(shift_color(color, color_shift[0]), byte_mask);
                                let anchor = if channel == 2 {
                                    let second = and(shift_color(color, color_shift[1]), byte_mask);
                                    let adjust = shift::<3>(multiply(sub(second, brightness), color_weight));
                                    min(max(add(brightness, adjust), zero), byte_mask)
                                } else {
                                    brightness
                                };
                                let anchor = if let Some(([k0, k1], [first, middle, last])) = curve {
                                    let above_first = gt(anchor, k0);
                                    let above_last = gt(anchor, k1);
                                    let [slope, intercept] = std::array::from_fn(|i| {
                                        blend(blend(first[i], middle[i], above_first), last[i], above_last)
                                    });
                                    min(max(shift::<8>(add(multiply(anchor, slope), intercept)), zero), byte_mask)
                                } else {
                                    anchor
                                };
                                let hint = if LINKED { shift::<24>(color) } else { zero };
                                let hint = if carry_second {
                                    let other = shift_color(color, color_shift[2]);
                                    let high = shift::<8>(shift_left::<24>(other));
                                    or(and(hint, splat(65535)), high)
                                } else { hint };
                                (sub(byte_mask, anchor), hint, brightness)
                            } else {
                                (zero, zero, zero)
                            };
                            let biased = add(dot, if blended.is_some() { splat(512) } else { bias });
                            let prediction = if blended.is_some() { shift::<10>(biased) } else { shift::<8>(biased) };
                            let prediction = apply_envelope!(envelope, prediction, left, north, east,
                                                             min, max, add, shift, splat);
                            let gradient = sub(add(left, north), corner);
                            let edge = min(max(left, north), max(min(left, north), gradient));
                            let spread = if carry_first || carry_second {
                                let cue_error = madd(abs16(hint), cue);
                                add(spread, shift::<2>(add(cue_error, splat(2))))
                            } else { spread };
                            let spread = add(spread, abs(sub(prediction, edge)));
                            let spread = add(spread, min(add(add(spread, spread), splat(1)), history));
                            let exponent = cast(to_float(min(spread, splat(128))));
                            let bucket = sub(shift::<23>(exponent), splat(127));
                            let mut context = add(add(bucket, context_base), region);

                            let base = min(max(sub(prediction, low), zero), byte_mask);
                            let (first_link, second_link) = if let Some(grid) = local_grid {
                                if time == next_link {
                                    link_weights_prev = link_weights_now;
                                    link_weights_now = splat(grid.packed_weights(time, y, raster.links));
                                    link_boundary = splat(time as i32);
                                    next_link = time + crate::feedback::TILE;
                                    if next_link >= width {
                                        next_link = usize::MAX;
                                    }
                                }
                                let packed = blend(link_weights_now, link_weights_prev, gt(link_boundary, column));
                                (shift::<16>(shift_left::<16>(packed)), shift::<16>(packed))
                            } else {
                                (link_weights[0], link_weights[1])
                            };
                            let carried = if carry_first || carry_second {
                                let part = if blended.is_some() { shift::<4>(biased) } else { shift::<2>(biased) };
                                let phase = and(part, splat(63));
                                let pair = if carry_first { and(first_link, splat(65535)) } else {
                                    or(and(second_link, splat(65535)), shift_left::<16>(link_weights[2]))
                                };
                                Some(add(phase, madd(hint, pair)))
                            } else { None };
                            let center = if let Some(v) = carried {
                                min(max(add(base, shift::<6>(v)), zero), byte_mask)
                            } else {
                                base
                            };
                            let tile_labels = if use_tile_labels {
                                let labels = {
                                    if time == next_tile {
                                        previous_tile_label = tile_label;
                                        tile_label = read_tile(tile_row[time >> tile_shift]);
                                        tile_boundary = splat(time as i32);
                                        next_tile = time + (1 << tile_shift);
                                        if next_tile >= width {
                                            next_tile = usize::MAX;
                                        }
                                    }
                                    blend(tile_label, previous_tile_label, gt(tile_boundary, column))
                                };
                                labels
                            } else {
                                zero
                            };
                            if let Some(plane) = remap {
                                let class = match plane.signal {
                                    Signal::Activity => zero,
                                    Signal::Fraction | Signal::FractionEdge => {
                                        let remainder = if blended.is_some() { shift::<8>(biased) } else { shift::<6>(biased) };
                                        let fraction = if let Some(v) = carried { and(shift::<4>(v), splat(3)) }
                                            else { and(remainder, splat(3)) };
                                        let class = if plane.signal == Signal::FractionEdge {
                                            let step = sub(gt(prediction, edge), gt(edge, prediction));
                                            max(zero, min(splat(3), add(fraction, step)))
                                        } else {
                                            fraction
                                        };
                                        and(xor(class, gt(zero, add(error, top_error))), splat(3))
                                    }
                                    Signal::Edge => {
                                        let near = min(center, sub(byte_mask, center));
                                        sub(sub(sub(zero, gt(near, splat(1))), gt(near, splat(7))), gt(near, splat(31)))
                                    },
                                    Signal::Brightness => shift::<6>(if channel == 0 { center } else { brightness }),
                                    Signal::Direction => {
                                        let flat = eq(max(h, v), zero);
                                        or(or(and(horizontal, splat(1)), and(vertical, splat(2))), and(flat, splat(3)))
                                    },
                                    Signal::Corner => {
                                        let outer = or(gt(min(left, north), corner), gt(corner, max(left, north)));
                                        or(and(outer, splat(1)), and(gt(left, north), splat(2)))
                                    },
                                    Signal::Tile => tile_labels,
                                    Signal::PriorError if channel == 0 => zero,
                                    Signal::PriorError if LINKED && channel == 1 => {
                                        let magnitude = abs(hint);
                                        sub(
                                            sub(sub(zero, gt(magnitude, zero)), gt(magnitude, splat(2))),
                                            gt(magnitude, splat(8)),
                                        )
                                    }
                                    Signal::PriorError if packed_chroma.is_some() => {
                                        and(shift::<27>(packed_chroma.unwrap_or(zero)), splat(3))
                                    }
                                    Signal::PriorError => {
                                        let mut classes = [0i32; $lanes];
                                        for lane in first..end {
                                            let pos = (y + lane) * width + time - 2 * lane;
                                            classes[lane] = i32::from(prior[pos] & 3);
                                        }
                                        unsafe { transmute::<[i32; $lanes], $vector>(classes) }
                                    }
                                };
                                context = remap_context!(plane, class, bucket, $lanes);
                            }
                            if expanded_spatial {
                                context = add(shift_left::<2>(context), tile_labels);
                            }
                            let context_value = |id, tree| match id {
                                0 if tree => bucket,
                                1 => h,
                                2 => v,
                                3 => sub(left, north),
                                4 => sub(add(left, north), add(corner, corner)),
                                5 => min(center, sub(byte_mask, center)),
                                6 => center,
                                7 => if channel == 0 { center } else { brightness },
                                9 => abs(error),
                                10 => abs(top_error),
                                11 => add(error, top_error),
                                12 => sub(error, top_error),
                                13 => add(left, north),
                                15 if tree => {
                                    let opposite = gt(zero, multiply(error, top_error));
                                    let outer = or(gt(min(left, north), corner), gt(corner, max(left, north)));
                                    or(and(opposite, splat(1)),
                                        or(and(gt(left, north), splat(2)), and(outer, splat(4))))
                                },
                                _ => zero,
                            };
                            let test_context = |(id, bound), bit, tree| {
                                and(gt(context_value(id, tree), bound), splat(bit))
                            };
                            if let Some((plan, id, origin, shift, maximum, second)) = &cue_bins {
                                let positive = max(sub(context_value(*id, false), *origin), zero);
                                let primary = min(shift_color(positive, *shift), *maximum);
                                let label = if second.0 == 255 {
                                    primary
                                } else {
                                    or(primary, test_context(*second, 4, false))
                                };
                                context = remap_lookup!(plan, label, bucket, $lanes);
                            }
                            if let Some(entry) = &context_lookup {
                                let (lookup, rules) = (&entry.0, &entry.1);
                                let test = |rule, bit| test_context(rule, bit, false);
                                let label = or(or(test(rules[0], 1), test(rules[1], 2)), test(rules[2], 4));
                                context = remap_lookup!(lookup, label, bucket, $lanes);
                            }
                            let context: [i32; $lanes] = unsafe { transmute(context) };
                            let context = if let Some(tree) = tree {
                                use crate::causal_context::context_tree::Cues;
                                let values = |vector: $vector| unsafe { transmute::<$vector, [i32; $lanes]>(vector) };
                                let [west, north, corner, previous, above] = [left, north, corner, error, top_error].map(values);
                                let [center, brightness, bucket] = [center, brightness, bucket].map(values);
                                let mut tables = context;
                                for lane in first..end {
                                    let pos = (y + lane) * width + time - 2 * lane;
                                    tables[lane] = tree.table(Cues {
                                        bucket: bucket[lane] as u8,
                                        colors: [west[lane], north[lane], corner[lane]],
                                        errors: [previous[lane], above[lane]],
                                        center: center[lane],
                                        brightness: if channel == 0 { center[lane] } else { brightness[lane] },
                                        prior: prior.get(pos).copied().unwrap_or(0) >> 4,
                                    }) as i32;
                                }
                                tables
                            } else {
                                context
                            };
                            let context: [i32; $lanes] = unsafe {
                                transmute(add(transmute::<[i32; $lanes], $vector>(context), bank_delta))
                            };
                            let alphabet_checked = MODE == SPATIAL_RANK;
                            let max_symbol = if alphabet_checked {
                                (crate::SYMBOLS - 1) as u16
                            } else if MODE >= LITERALS {
                                257
                            } else {
                                255
                            };
                            let residuals: [i32; $lanes] = if let Some(entropy) = entropy.as_mut() {
                                let context = context.as_slice().try_into().map_err(|_| Error::Invalid)?;
                                let result = if MODE == ESCAPED_RANK {
                                    unsafe { entropy.next_escaped(first..end, time & 3, context, models, streams) }?
                                } else if alphabet_checked {
                                    if first == 0 && end == ROW_STREAMS {
                                        unsafe { entropy.next::<{ (crate::SYMBOLS - 1) as u16 }>(
                                            time & 3, context, models, streams,
                                        ) }?
                                    } else {
                                        entropy.next_edge::<{ (crate::SYMBOLS - 1) as u16 }>(
                                            first..end, time & 3, context, models, streams,
                                        )?
                                    }
                                } else if MODE >= LITERALS {
                                    if first == 0 && end == ROW_STREAMS {
                                        unsafe { entropy.next::<257>(time & 3, context, models, streams) }?
                                    } else {
                                        entropy.next_edge::<257>(first..end, time & 3, context, models, streams)?
                                    }
                                } else if first == 0 && end == ROW_STREAMS {
                                    unsafe { entropy.next::<255>(time & 3, context, models, streams) }?
                                } else {
                                    entropy.next_edge::<255>(first..end, time & 3, context, models, streams)?
                                };
                                result.as_slice().try_into().map_err(|_| Error::Invalid)
                            } else if let Some(rows) = four.as_mut() {
                                let keys = context.as_slice().try_into().map_err(|_| Error::Invalid)?;
                                let result = rows.next(time & 3, keys, models, first, end, max_symbol)?;
                                result.as_slice().try_into().map_err(|_| Error::Invalid)
                            } else {
                                let mut residuals = [0i32; $lanes];
                                for lane in first..end {
                                    let row = y + lane;
                                    let stream = &mut streams[row % ROW_STREAMS];
                                    let context = context[lane] as usize;
                                    let code = if MODE == ESCAPED_RANK {
                                        ranked_residual::next(models, stream, context)?
                                    } else {
                                        stream.next(&models[context])?
                                    };
                                    if code > max_symbol {
                                        return Err(Error::Invalid);
                                    }
                                    residuals[lane] = i32::from(code);
                                }
                                Ok(residuals)
                            }?;
                            let wire: $vector = unsafe { transmute(residuals) };
                            let reverse = gt(zero, add(error, top_error));
                            let corrected = if let Some(packed) = packed_chroma {
                                let delta = sub(and(shift::<16>(packed), splat(511)), splat(255));
                                min(max(add(center, delta), zero), byte_mask)
                            } else if !GUIDED || corrections.is_empty() {
                                center
                            } else {
                                let gather = || {
                                    let mut delta = [0i32; $lanes];
                                    for lane in first..end {
                                        let pos = (y + lane) * width + time - 2 * lane;
                                        delta[lane] = i32::from(corrections[pos]);
                                    }
                                    delta
                                };
                                let delta = gather();
                                let delta: $vector = unsafe { transmute(delta) };
                                min(max(add(center, delta), zero), byte_mask)
                            };
                            let ranked = MODE == ESCAPED_RANK || MODE == DIRECT_RANK;
                            let ranked = ranked || MODE == SPATIAL_RANK;
                            let ranked = ranked || MODE == TREE_RANK;
                            let ranked = ranked || MODE == LOOKUP_RANK;
                            let ranked = ranked || MODE == BINNED_RANK;
                            let output = if ranked {
                                let common = min(corrected, sub(byte_mask, corrected));
                                let beyond = gt(wire, add(common, common));
                                let odd = sub(zero, and(wire, splat(1)));
                                let normal = add(sub(corrected, reverse), xor(shift::<1>(wire), xor(odd, reverse)));
                                let tail = xor(wire, gt(corrected, splat(127)));
                                blend(normal, tail, beyond)
                            } else {
                                add(corrected, sub(xor(wire, reverse), reverse))
                            };
                            let output = and(output, byte_mask);
                            let output = if MODE >= LITERALS {
                                let endpoint = and(sub(zero, and(wire, splat(1))), byte_mask);
                                blend(output, endpoint, gt(wire, byte_mask))
                            } else {
                                output
                            };
                            let current;
                            if full {
                                current = add(low, output);
                                error = sub(output, center);
                            } else {
                                let active = and(gt(column, splat(-1)), gt(limit, column));
                                current = blend(start, add(low, output), active);
                                error = and(sub(output, center), active);
                            }
                            let raw: [i32; $lanes] = unsafe { transmute(output) };
                            let values: [i32; $lanes] = unsafe { transmute(current) };
                            let errors: [i32; $lanes] = unsafe { transmute(error) };
                            let prior_class: [i32; $lanes] = if save_error_class {
                                let magnitude = abs(error);
                                let classes = sub(
                                    sub(sub(zero, gt(magnitude, zero)), gt(magnitude, splat(2))),
                                    gt(magnitude, splat(8)),
                                );
                                unsafe { transmute::<$vector, [i32; $lanes]>(classes) }
                            } else {
                                [0; $lanes]
                            };
                            let next_hint = if LINKED && channel < 2 {
                                min(max(sub(output, base), splat(-128)), splat(127))
                            } else {
                                zero
                            };
                            let next_hint: [i32; $lanes] = unsafe { transmute(next_hint) };
                            for lane in first..end {
                                let x = time - 2 * lane;
                                let pos = (y + lane) * width + x;
                                let pixel = &mut pixels[pos];
                                if save_error_class {
                                    prior[pos] = prior_class[lane] as u8;
                                }
                                if save_tree_prior {
                                    prior[pos] = prior_class[lane] as u8 | (crate::causal_context::context_tree::magnitude(
                                        errors[lane].unsigned_abs(),
                                    ) << 4);
                                }
                                if GUIDED && !guide_errors.is_empty() {
                                    guide_errors[pos] = errors[lane] as i16;
                                }
                                pixel[order[channel]] = raw[lane] as u8;
                                if channel == 0 {
                                    pixel[3] = if LINKED { next_hint[lane] as u8 } else { raster.alpha };
                                    if channels == 1 {
                                        pixel[0] = pixel[1];
                                        pixel[2] = pixel[1];
                                    }
                                } else if LINKED && channel == 1 {
                                    pixel[order[2]] = next_hint[lane] as u8;
                                } else if LINKED && channel == 2 {
                                    pixel[3] = raster.alpha;
                                }
                                if lane + 1 == rows {
                                    below[x][1] = values[lane];
                                    below[x][2] = errors[lane];
                                } else if lane + 2 == rows {
                                    below[x][0] = values[lane];
                                }
                            }

                            { left3 = left2; }
                            left2 = left;
                            left = current;
                            { up5 = up4; }
                            up4 = up3;
                            up3 = up2;
                            up2 = up1;
                            up1 = upper_lane!(current, $lanes);
                            up_error2 = up_error1;
                            up_error1 = upper_lane!(error, $lanes);
                    }};
                }
                let flank = 2 * (rows - 1);
                let step_count = width + flank;
                let active = |time: usize| (time.saturating_sub(width - 1).div_ceil(2), (time / 2 + 1).min(rows));
                macro_rules! edges {
                    ($range:expr) => {
                        for step_time in $range {
                            let (first, end) = active(step_time);
                            step!(step_time, first, end);
                        }
                    };
                }
                if rows == $lanes && flank < width {
                    edges!(0..flank);
                    for time in flank..width {
                        step!(time, 0, $lanes);
                    }
                    edges!(width..step_count);
                } else {
                    edges!(0..step_count);
                }
                if let Some(entropy) = entropy {
                    entropy.finish(streams, width)?;
                }
                if let Some(rows) = four {
                    let group = streams[y % ROW_STREAMS..].first_chunk_mut::<4>().ok_or(Error::Invalid)?;
                    rows.finish(group, width);
                }
                std::mem::swap(&mut above, &mut below);
            }
            Ok(())
        }
    };
}

decoder!(decode_sse, plane_sse, "sse4.2", __m128i, 4, blend_weights_sse, blend_lookup_sse;
	_mm_abs_epi16 as abs16, _mm_abs_epi32 as abs, _mm_add_epi32 as add, _mm_and_si128 as and,
	_mm_blendv_epi8 as blend, _mm_cmpeq_epi32 as eq, _mm_cmpgt_epi32 as gt,
	_mm_insert_epi32 as insert, _mm_madd_epi16 as madd, _mm_max_epi32 as max,
	_mm_min_epi32 as min, _mm_mullo_epi32 as multiply, _mm_or_si128 as or, _mm_set1_epi32 as splat,
	_mm_srl_epi32 as shift_color, _mm_slli_epi32 as shift_left, _mm_srai_epi32 as shift, _mm_sub_epi32 as sub,
	_mm_cvtepi32_ps as to_float, _mm_castps_si128 as cast,
	_mm_add_epi16 as add16, _mm_sub_epi16 as sub16,
	_mm_min_epi16 as min16, _mm_max_epi16 as max16,
	_mm_xor_si128 as xor
);

decoder!(decode_avx, plane_avx, "avx2", __m256i, 8, blend_weights_avx, _mm256_permutevar8x32_epi32;
	_mm256_abs_epi16 as abs16, _mm256_abs_epi32 as abs, _mm256_add_epi32 as add, _mm256_and_si256 as and,
	_mm256_blendv_epi8 as blend, _mm256_cmpeq_epi32 as eq, _mm256_cmpgt_epi32 as gt,
	_mm256_insert_epi32 as insert, _mm256_madd_epi16 as madd, _mm256_max_epi32 as max,
	_mm256_min_epi32 as min, _mm256_mullo_epi32 as multiply, _mm256_or_si256 as or, _mm256_set1_epi32 as splat,
	_mm256_srl_epi32 as shift_color, _mm256_slli_epi32 as shift_left, _mm256_srai_epi32 as shift, _mm256_sub_epi32 as sub,
	_mm256_cvtepi32_ps as to_float, _mm256_castps_si256 as cast,
	_mm256_add_epi16 as add16, _mm256_sub_epi16 as sub16,
	_mm256_min_epi16 as min16, _mm256_max_epi16 as max16,
	_mm256_xor_si256 as xor
);

#[cfg(test)]
mod blend_tests {
	use super::*;

	#[test]
	fn learned_contexts_match_at_every_tier() -> Result<()> {
		use crate::{causal_context::context_tree, decode_band};
		let (width, height) = (71, 19);
		let mut raw = Vec::new();
		for y in 0..height {
			for x in 0..width {
				let g = (x * x + y * 13 + x * y * 3) as u8;
				raw.extend_from_slice(&[(g / 3).wrapping_add((y * 9) as u8), g, g.wrapping_add(x as u8), 177]);
			}
		}
		let restore = |packet: &[u8], property, mixed| {
			for (supported, tier) in [
				(true, Tier::Scalar),
				(is_x86_feature_detected!("sse4.2"), Tier::Sse),
				(is_x86_feature_detected!("avx2"), Tier::Avx),
			] {
				if supported {
					TEST_TIER.set(Some(tier));
					let mut decoded = vec![0; raw.len()];
					let result = decode_band(packet, &mut decoded, width);
					TEST_TIER.set(None);
					let tier_id = tier as u8;
					assert!(result.is_ok(), "{property} {mixed} {tier_id}: {result:?}");
					assert_eq!(decoded, raw, "{property} {mixed} {tier_id}");
				}
			}
		};
		for property in 0..16 {
			for mixed in [false, true] {
				let packet = context_tree::test_packet(&raw, width, property, mixed, false)?;
				restore(&packet, property, mixed);
				if matches!(property, 1..=7 | 9..=13) {
					let packet = context_tree::test_packet(&raw, width, property, mixed, true)?;
					restore(&packet, property, mixed);
				}
			}
		}
		Ok(())
	}

	#[test]
	fn packed_local_links_restore_tile_boundaries_across_x86_tiers() -> Result<()> {
		use crate::{
			Color, EventEncoder, FITTED, JOINT, Links, SOLID_ALPHA, SYMBOLS, decode_band, encoder_scan,
			feedback::{LinkGrid, TILE_LINK_TAG},
			fitted_regimes,
			saturation::DIRECT_RANK_TAG,
		};

		let (width, height) = (91, 65);
		let mut raw = Vec::new();
		for y in 0..height {
			for x in 0..width {
				let g = (x * x + y * 13 + x * y * 3) as u8;
				raw.extend_from_slice(&[(g / 3).wrapping_add((y * 9) as u8), g, g.wrapping_add(x as u8), 177]);
			}
		}
		let mut prefix = vec![TILE_LINK_TAG, 0, 208, 27, 48, 0, 216, 17, 45, 0x91, 0xc3, 0x6e, 0xb5, 0x08];
		let mut bytes = &prefix[1..];
		let grid = LinkGrid::read(&mut bytes, width, width * height)?;
		assert!(bytes.is_empty());
		let color = Color::BASE;
		let weights = [[[204, -178, 2, 29, -118, 61]; 3]; 4];
		let restore = |packet: &[u8]| -> Result<()> {
			for (supported, tier) in [
				(true, Tier::Scalar),
				(is_x86_feature_detected!("sse4.2"), Tier::Sse),
				(is_x86_feature_detected!("avx2"), Tier::Avx),
			] {
				if supported {
					TEST_TIER.set(Some(tier));
					let mut decoded = vec![0; raw.len()];
					let result = decode_band(packet, &mut decoded, width);
					TEST_TIER.set(None);
					assert!(result.is_ok(), "tile boundary decode failed on tier {}: {result:?}", tier as u8);
					assert_eq!(decoded, raw);
				}
			}
			Ok(())
		};
		for links in [Links::default(), Links([96, -96, 84])] {
			let header =
				fitted_regimes::header(&[FITTED | JOINT | SOLID_ALPHA | 3, 177], color, links, &weights)?;
			let (mut events, mut ranks) = (Vec::new(), Vec::new());
			let mut trial = crate::causal_context::Trial::new(width * height)?;
			encoder_scan::fitted_rgb(
				&raw,
				width,
				encoder_scan::Settings {
					weights: &weights,
					color,
					links,
					strips: None,
					local_links: Some(grid),
				},
				&mut events,
				Some(&mut ranks),
				Some(&mut trial),
			)?;
			for (ranked, symbols) in [(false, &events), (true, &ranks)] {
				let mut counts = [[0; SYMBOLS]; 3 * CONTEXTS];
				for &event in symbols {
					counts[usize::from(event >> 9)][usize::from(event & 511)] += 1;
				}
				let mut prefix = prefix.clone();
				if ranked {
					prefix.push(DIRECT_RANK_TAG);
				} else {
					crate::native_pool::Layout(std::array::from_fn(crate::native_pool::Plane::plain))
						.write(&mut prefix);
				}
				let offset = prefix.len();
				prefix.extend_from_slice(&header);
				let packet = EventEncoder::new(&prefix, &counts)?.pack_rows_at(symbols, width, 3, 0, offset)?;
				restore(&packet)?;
			}
			{
				let layout = crate::native_pool::Layout(std::array::from_fn(crate::native_pool::Plane::plain));
				let prepared = crate::causal_context::context_lookup::test_raster(&trial, &events, &ranks, layout)?;
				for mixed in [false, true] {
					let packet = crate::causal_context::context_lookup::test_packet(
						&trial, &header, &prepared, width, layout, 10, mixed,
					)?;
					restore(&grid.wrap(packet)?)?;
				}
			}
		}
		prefix[1] = 1;
		assert!(LinkGrid::read(&mut &prefix[1..], width, width * height).is_err());
		prefix[1] = 0;
		prefix[13] |= 0x80;
		assert!(LinkGrid::read(&mut &prefix[1..], width, width * height).is_err());
		Ok(())
	}

	#[test]
	fn third_west_bands_match_across_x86_tiers() {
		use crate::{
			Color, EventEncoder, FITTED, JOINT, Links, SOLID_ALPHA, SYMBOLS, decode_band, encoder_scan,
			fitted_regimes::{self, Regime},
		};

		let width = 71;
		let mut raw = Vec::new();
		let height = 73;
		for y in 0..height {
			for x in 0..width {
				let g = (x * x + 37 * y + 61 * (x % 3)) as u8;
				raw.extend_from_slice(&[(g / 2).wrapping_add((y * 3) as u8), g, g.wrapping_add(x as u8), 255]);
			}
		}
		let color = Color {
			cue: 23,
			slope: [[127, -128], [41, 53], [-32, 91]],
			regimes: [Regime::Orientation, Regime::Gradient, Regime::Curvature],
			west3: [[-120, 124, 250], [256, -384, 640], [74, -640, 34]],
			above_left: [[-29, 127, -300], [80, -640, 40], [18, 384, 22]],
			envelope: [
				fitted_regimes::Envelope::Off,
				fitted_regimes::Envelope::Hard,
				fitted_regimes::Envelope::Half,
			],
			strips: true,
			curves: [
				fitted_regimes::curves::Curve([180, 200, -120, 32], [47, 150]),
				fitted_regimes::curves::Curve([340, -189, 365, -57], fitted_regimes::curves::KNEES),
			],
			..Color::BASE
		};
		let weights = [[[204, -178, 2, 29, -118, 61]; 3]; 4];
		let links = Links::default();
		let header =
			fitted_regimes::header(&[FITTED | JOINT | SOLID_ALPHA | 3, 255], color, links, &weights).unwrap();
		let strips = fitted_regimes::strips::Map {
			labels: &[2, 5, 4],
			corrections: [[[132, -51, -255, 127], [-540, 40, 11, -128]]; 3],
		};
		let header = {
			let mut header = header;
			strips.write(&mut header).unwrap();
			header
		};
		let pack = || {
			let mut counts = [[0; SYMBOLS]; 3 * CONTEXTS];
			let mut events = Vec::new();
			encoder_scan::fitted_rgb(
				&raw,
				width,
				encoder_scan::Settings {
					weights: &weights,
					color,
					links,
					local_links: None,
					strips: Some(strips),
				},
				&mut events,
				None,
				None,
			)
			.unwrap();
			for &event in &events {
				counts[usize::from(event >> 9)][usize::from(event & 511)] += 1;
			}
			EventEncoder::new(&header, &counts).unwrap().pack_rows(&events, width, 3, 0).unwrap()
		};
		TEST_TIER.set(Some(Tier::Scalar));
		let packet = pack();
		for (supported, tier) in [
			(true, Tier::Scalar),
			(is_x86_feature_detected!("sse4.2"), Tier::Sse),
			(is_x86_feature_detected!("avx2"), Tier::Avx),
		] {
			if !supported {
				continue;
			}
			TEST_TIER.set(Some(tier));
			assert_eq!(pack(), packet);
			let mut decoded = vec![0; raw.len()];
			decode_band(&packet, &mut decoded, width).unwrap();
			assert_eq!(decoded, raw);
		}
		TEST_TIER.set(None);
	}

	#[test]
	fn coefficient_lookup_agrees_across_x86_tiers() {
		let groups = [
			[256, 0, 0, 0, 0, 0, 0, 48, -60],
			[384, -256, 128, 320, -192, 64, -192, -19, 240],
			[-192, 224, 352, 0, -224, 192, -96, 98, -120],
		];
		let expected = crate::fitted_regimes::blend_taps(groups);
		if is_x86_feature_detected!("sse4.2") {
			unsafe { check_sse(groups, expected) };
		}
		if is_x86_feature_detected!("avx2") {
			unsafe { check_avx(groups, expected) };
		}
	}

	#[target_feature(enable = "sse4.2")]
	fn check_sse(groups: [[i32; PREDICTION_TAPS]; 3], expected: [[i32; PREDICTION_TAPS]; 8]) {
		let tables = blend_weights_sse(groups);
		for (i, table) in tables.into_iter().enumerate() {
			for positions in [[0, 7, 1, 6], [2, 5, 3, 4]] {
				let [a, b, c, d] = positions.map(|v| v as i32);
				let chosen = blend_lookup_sse(table, _mm_setr_epi32(a, b, c, d));
				let lanes = unsafe { transmute::<__m128i, [i32; 4]>(chosen) };
				assert_eq!(lanes, positions.map(|id| coefficient_pair(expected[id], i)));
			}
		}
	}

	#[target_feature(enable = "avx2")]
	fn check_avx(groups: [[i32; PREDICTION_TAPS]; 3], expected: [[i32; PREDICTION_TAPS]; 8]) {
		let positions = [0, 7, 1, 6, 2, 5, 3, 4];
		let index = _mm256_setr_epi32(0, 7, 1, 6, 2, 5, 3, 4);
		for (i, table) in blend_weights_avx(groups).into_iter().enumerate() {
			let chosen = _mm256_permutevar8x32_epi32(table, index);
			let lanes = unsafe { transmute::<__m256i, [i32; 8]>(chosen) };
			assert_eq!(lanes, positions.map(|id| coefficient_pair(expected[id], i)));
		}
	}
}

mod entropy {
	use std::{arch::x86_64::*, mem::transmute};

	use crate::{Error, LOWER, ROW_STREAMS, Result, SCALE, SymbolStream, ranked_residual};

	#[derive(Clone, Copy)]
	struct Lanes {
		all: __m256i,
	}

	impl Lanes {
		fn from_rows(rows: [u64; ROW_STREAMS]) -> Self {
			{
				let rows = rows.map(|value| value as u32);
				Self { all: unsafe { transmute::<[u32; ROW_STREAMS], __m256i>(rows) } }
			}
		}

		fn rows(self) -> [u64; ROW_STREAMS] {
			{
				let rows = unsafe { transmute::<__m256i, [u32; ROW_STREAMS]>(self.all) };
				rows.map(u64::from)
			}
		}
	}

	pub(super) struct Entropy<'a> {
		states: [Lanes; 4],
		cursors: Option<Cursors<'a>>,
	}

	impl<'a> Entropy<'a> {
		fn state_slot(stream: &SymbolStream<'_>, slot: usize, row: usize) -> usize {
			(stream.lane + slot + 2 * (row % 2)) & 3
		}

		pub(super) fn open(streams: &[SymbolStream<'a>; ROW_STREAMS], payload: &'a [u8]) -> Result<Self> {
			let states = std::array::from_fn(|slot| {
				let row = |lane: usize| {
					let stream = &streams[lane];
					stream.state[Self::state_slot(stream, slot, lane)]
				};
				Lanes::from_rows(std::array::from_fn(row))
			});
			let cursors = if payload.len() <= i32::MAX as usize {
				let rows = Cursors::open(payload, streams)?;
				rows.positions().iter().all(|&p| p >= 4).then_some(rows)
			} else {
				None
			};
			Ok(Self { states, cursors })
		}

		pub(super) fn finish(self, streams: &mut [SymbolStream<'a>; ROW_STREAMS], width: usize) -> Result<()> {
			for (slot, lanes) in self.states.into_iter().enumerate() {
				for (row, (stream, state)) in streams.iter_mut().zip(lanes.rows()).enumerate() {
					stream.state[Self::state_slot(stream, slot, row)] = state;
				}
			}
			if let Some(cursors) = self.cursors {
				let starts = cursors.positions();
				for (lane, stream) in streams.iter_mut().enumerate() {
					stream.source = cursors
						.payload
						.get(starts[lane] as usize..cursors.ends[lane] as usize)
						.ok_or(Error::Invalid)?;
				}
			}
			for stream in streams {
				stream.lane = (stream.lane + width) & 3;
			}
			Ok(())
		}

		pub(super) fn next_edge<const LIMIT: u16>(
			&mut self,
			columns: std::ops::Range<usize>,
			slot: usize,
			contexts: [i32; ROW_STREAMS],
			models: &[[u32; SCALE as usize]],
			streams: &mut [SymbolStream<'_>; ROW_STREAMS],
		) -> Result<[i32; ROW_STREAMS]> {
			self.next_with(columns, slot, streams, |lane, state| {
				let (next, symbol) = SymbolStream::step(&models[contexts[lane] as usize], state);
				if symbol > LIMIT {
					return Err(Error::Invalid);
				}
				Ok((next, symbol))
			})
		}

		#[target_feature(enable = "avx2")]
		pub(super) unsafe fn next_escaped(
			&mut self,
			active: std::ops::Range<usize>,
			slot: usize,
			contexts: [i32; ROW_STREAMS],
			models: &[[u32; SCALE as usize]],
			streams: &mut [SymbolStream<'_>; ROW_STREAMS],
		) -> Result<[i32; ROW_STREAMS]> {
			const ESCAPE: u16 = ranked_residual::ESCAPE as u16;
			let heads = if active.len() == ROW_STREAMS {
				unsafe { self.next::<ESCAPE>(slot, contexts, models, streams) }?
			} else {
				self.next_edge::<ESCAPE>(active.clone(), slot, contexts, models, streams)?
			};
			if !heads.contains(&i32::from(ESCAPE)) {
				return Ok(heads);
			}
			let tails = &models[models.len() / 2..];
			if active.len() == ROW_STREAMS {
				let head: __m256i = unsafe { transmute(heads) };
				let mask = _mm256_cmpeq_epi32(head, _mm256_set1_epi32(i32::from(ESCAPE)));
				let tail = unsafe { self.next_masked::<255>(slot, contexts, tails, streams, Some(mask)) }?;
				let tail: __m256i = unsafe { transmute(tail) };
				let result = _mm256_blendv_epi8(head, tail, mask);
				Ok(unsafe { transmute::<__m256i, [i32; ROW_STREAMS]>(result) })
			} else {
				self.next_with(active, slot, streams, |lane, state| {
					if heads[lane] as u16 == ESCAPE {
						Ok(SymbolStream::step(&tails[contexts[lane] as usize], state))
					} else {
						Ok((state, heads[lane] as u16))
					}
				})
			}
		}

		pub(super) fn next_with(
			&mut self,
			columns: std::ops::Range<usize>,
			slot: usize,
			streams: &mut [SymbolStream<'_>; ROW_STREAMS],
			mut step: impl FnMut(usize, u64) -> Result<(u64, u16)>,
		) -> Result<[i32; ROW_STREAMS]> {
			let mut states = self.states[slot].rows();
			let mut residuals = [0i32; ROW_STREAMS];
			let mut positions = self.cursors.as_ref().map(Cursors::positions);
			for lane in columns {
				let state = &mut states[lane];
				let (next, symbol) = step(lane, *state)?;
				residuals[lane] = i32::from(symbol);
				if let Some((cursors, positions)) = self.cursors.as_ref().zip(positions.as_mut()) {
					*state = if next < LOWER {
						let word = cursors.word(positions[lane], lane)?;
						positions[lane] += 2;
						(next << 16) | u64::from(word)
					} else {
						next
					};
				} else {
					*state = SymbolStream::refill(&mut streams[lane].source, next)?;
				}
			}
			if let Some((cursors, positions)) = self.cursors.as_mut().zip(positions) {
				cursors.current = unsafe { transmute::<[i32; ROW_STREAMS], __m256i>(positions) };
			}
			self.states[slot] = Lanes::from_rows(states);
			Ok(residuals)
		}

		#[inline(always)]
		pub(super) unsafe fn next<const LIMIT: u16>(
			&mut self,
			slot: usize,
			contexts: [i32; ROW_STREAMS],
			models: &[[u32; SCALE as usize]],
			streams: &mut [SymbolStream<'_>; ROW_STREAMS],
		) -> Result<[i32; ROW_STREAMS]> {
			unsafe { self.next_masked::<LIMIT>(slot, contexts, models, streams, None) }
		}

		#[inline(always)]
		unsafe fn next_masked<const LIMIT: u16>(
			&mut self,
			slot: usize,
			contexts: [i32; ROW_STREAMS],
			models: &[[u32; SCALE as usize]],
			streams: &mut [SymbolStream<'_>; ROW_STREAMS],
			active: Option<__m256i>,
		) -> Result<[i32; ROW_STREAMS]> {
			unsafe {
				let peek = self.cursors.as_ref().map(|c| {
					let ends = transmute::<[i32; ROW_STREAMS], __m256i>(c.ends);
					let start = _mm256_min_epi32(
						_mm256_sub_epi32(c.current, _mm256_set1_epi32(2)),
						_mm256_sub_epi32(ends, _mm256_set1_epi32(4)),
					);
					let legal = _mm256_cmpgt_epi32(_mm256_sub_epi32(ends, _mm256_set1_epi32(1)), c.current);
					let data = _mm256_i32gather_epi32::<1>(c.payload.as_ptr().cast(), start);
					(legal, _mm256_srli_epi32::<16>(data))
				});
				let state = self.states[slot];
				let mask = _mm256_set1_epi32(2047);
				let digits = _mm256_and_si256(state.all, mask);
				let context_vector: __m256i = transmute(contexts);
				let sign = _mm256_set1_epi32(i32::MIN);
				let limit = _mm256_set1_epi32((models.len() as i32) ^ i32::MIN);
				let valid = _mm256_cmpgt_epi32(limit, _mm256_xor_si256(context_vector, sign));
				if _mm256_movemask_epi8(valid) != -1 {
					return Err(Error::Invalid);
				}
				let offsets = _mm256_or_si256(_mm256_slli_epi32::<11>(context_vector), digits);
				let base = models.as_flattened().as_ptr().cast();
				let intervals = if let Some(active) = active {
					let identity = _mm256_or_si256(
						_mm256_set1_epi32((SCALE << 20) as i32),
						_mm256_slli_epi32::<9>(digits),
					);
					_mm256_mask_i32gather_epi32::<4>(identity, base, offsets, active)
				} else {
					_mm256_i32gather_epi32::<4>(base, offsets)
				};
				let symbols = _mm256_and_si256(intervals, _mm256_set1_epi32(511));
				if usize::from(LIMIT) < crate::SYMBOLS - 1
					&& _mm256_movemask_epi8(_mm256_cmpgt_epi32(symbols, _mm256_set1_epi32(i32::from(LIMIT))))
						!= 0
				{
					return Err(Error::Invalid);
				}
				let mut next = {
					let (offset, frequency) = interval_parts(intervals);
					let product = _mm256_mullo_epi32(_mm256_srli_epi32::<11>(state.all), frequency);
					_mm256_add_epi32(product, offset)
				};
				let needs_refill = _mm256_cmpeq_epi32(_mm256_srli_epi32::<16>(next), _mm256_setzero_si256());
				let words = if let Some((c, (legal, data))) = self.cursors.as_mut().zip(peek) {
					if _mm256_movemask_epi8(_mm256_andnot_si256(legal, needs_refill)) != 0 {
						return Err(Error::Invalid);
					}
					let advance = _mm256_and_si256(needs_refill, _mm256_set1_epi32(2));
					c.current = _mm256_add_epi32(c.current, advance);
					data
				} else {
					let pending = _mm256_movemask_ps(_mm256_castsi256_ps(needs_refill)) as u32;
					transmute::<[u32; ROW_STREAMS], __m256i>(refill_streams(streams, pending)?)
				};
				{
					{
						let filled = _mm256_or_si256(_mm256_slli_epi32::<16>(next), words);
						next = _mm256_blendv_epi8(next, filled, needs_refill);
					}
				}
				{
					self.states[slot] = Lanes { all: next };
				}
				let symbols: [i32; ROW_STREAMS] = transmute(symbols);
				Ok(symbols)
			}
		}
	}

	#[cold]
	fn refill_streams(
		streams: &mut [SymbolStream<'_>; ROW_STREAMS],
		mut pending: u32,
	) -> Result<[u32; ROW_STREAMS]> {
		let mut words = [0; ROW_STREAMS];
		while pending != 0 {
			let lane = pending.trailing_zeros() as usize;
			pending &= pending - 1;
			let (word, tail) = streams[lane].source.split_first_chunk::<2>().ok_or(Error::Invalid)?;
			words[lane] = u32::from(u16::from_le_bytes(*word));
			streams[lane].source = tail;
		}
		Ok(words)
	}

	pub(super) struct JointStreams<'a> {
		cursors: Cursors<'a>,
		even: __m256i,
		odd: __m256i,
	}

	impl<'a> JointStreams<'a> {
		pub(super) fn open(payload: &'a [u8], streams: &[SymbolStream<'a>; ROW_STREAMS]) -> Result<Self> {
			let even = std::array::from_fn::<_, 4, _>(|i| streams[2 * i].state[0]);
			let odd = std::array::from_fn::<_, 4, _>(|i| streams[2 * i + 1].state[0]);
			Ok(Self {
				cursors: Cursors::open(payload, streams)?,
				even: unsafe { transmute::<[u64; 4], __m256i>(even) },
				odd: unsafe { transmute::<[u64; 4], __m256i>(odd) },
			})
		}

		pub(super) fn finish(self, streams: &mut [SymbolStream<'a>; ROW_STREAMS]) -> Result<()> {
			let even: [u64; 4] = unsafe { transmute(self.even) };
			let odd: [u64; 4] = unsafe { transmute(self.odd) };
			let starts = self.cursors.positions();
			for (lane, stream) in streams.iter_mut().enumerate() {
				stream.state[0] = if lane % 2 == 0 { even[lane / 2] } else { odd[lane / 2] };
				stream.source = self
					.cursors
					.payload
					.get(starts[lane] as usize..self.cursors.ends[lane] as usize)
					.ok_or(Error::Invalid)?;
			}
			Ok(())
		}

		#[inline]
		#[target_feature(enable = "avx2")]
		pub(super) unsafe fn next(
			&mut self,
			models: &[[u32; SCALE as usize]],
			context: __m256i,
			active: __m256i,
			max_symbol: i32,
		) -> Result<__m256i> {
			let sign = _mm256_set1_epi32(i32::MIN);
			let limit = _mm256_set1_epi32((models.len() as i32) ^ i32::MIN);
			let valid = _mm256_cmpgt_epi32(limit, _mm256_xor_si256(context, sign));
			if _mm256_movemask_epi8(_mm256_andnot_si256(valid, active)) != 0 {
				return Err(Error::Invalid);
			}
			let digits = _mm256_and_si256(combine(self.even, self.odd), _mm256_set1_epi32(2047));
			let offsets = _mm256_or_si256(_mm256_slli_epi32::<11>(context), digits);
			// we checked each active context and the digit only uses 11 bits
			let intervals = unsafe {
				_mm256_mask_i32gather_epi32::<4>(
					_mm256_setzero_si256(),
					models.as_flattened().as_ptr().cast(),
					offsets,
					active,
				)
			};
			let symbols = _mm256_and_si256(intervals, _mm256_set1_epi32(511));
			let invalid = _mm256_cmpgt_epi32(symbols, _mm256_set1_epi32(max_symbol));
			if _mm256_movemask_epi8(_mm256_and_si256(invalid, active)) != 0 {
				return Err(Error::Invalid);
			}
			let (mut even, mut odd) = transition(self.even, self.odd, intervals);
			let all = _mm256_set1_epi64x(i64::from(u32::MAX));
			let active_even = _mm256_cmpeq_epi64(low_words(active), all);
			let active_odd = _mm256_cmpeq_epi64(_mm256_srli_epi64::<32>(active), all);
			let lower = _mm256_set1_epi64x(LOWER as i64);
			let refill_even = _mm256_and_si256(active_even, _mm256_cmpgt_epi64(lower, even));
			let refill_odd = _mm256_and_si256(active_odd, _mm256_cmpgt_epi64(lower, odd));
			let needs_refill = combine(refill_even, refill_odd);
			let pending = _mm256_movemask_ps(_mm256_castsi256_ps(needs_refill)) as u32;
			if pending != 0 {
				let words = unsafe { self.cursors.refill(needs_refill, pending) }?;
				even = _mm256_blendv_epi8(
					even,
					_mm256_or_si256(_mm256_slli_epi64::<16>(even), low_words(words)),
					refill_even,
				);
				odd = _mm256_blendv_epi8(
					odd,
					_mm256_or_si256(_mm256_slli_epi64::<16>(odd), _mm256_srli_epi64::<32>(words)),
					refill_odd,
				);
			}
			self.even = _mm256_blendv_epi8(self.even, even, active_even);
			self.odd = _mm256_blendv_epi8(self.odd, odd, active_odd);
			Ok(symbols)
		}
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn interval_parts(intervals: __m256i) -> (__m256i, __m256i) {
		let position = _mm256_and_si256(_mm256_srli_epi32::<9>(intervals), _mm256_set1_epi32(2047));
		let frequency = _mm256_srli_epi32::<20>(intervals);
		(position, frequency)
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn transition(even: __m256i, odd: __m256i, intervals: __m256i) -> (__m256i, __m256i) {
		let (offset, freq) = interval_parts(intervals);
		let product_even = _mm256_mul_epu32(_mm256_srli_epi64::<11>(even), freq);
		let product_odd = _mm256_mul_epu32(_mm256_srli_epi64::<11>(odd), _mm256_srli_epi64::<32>(freq));
		(
			_mm256_add_epi64(product_even, low_words(offset)),
			_mm256_add_epi64(product_odd, _mm256_srli_epi64::<32>(offset)),
		)
	}

	struct Cursors<'a> {
		payload: &'a [u8],
		current: __m256i,
		ends: [i32; ROW_STREAMS],
	}

	impl<'a> Cursors<'a> {
		fn open(payload: &'a [u8], streams: &[SymbolStream<'a>; ROW_STREAMS]) -> Result<Self> {
			let base = payload.as_ptr().addr();
			let mut starts = [0i32; ROW_STREAMS];
			let mut ends = [0i32; ROW_STREAMS];
			for (lane, stream) in streams.iter().enumerate() {
				let start = stream.source.as_ptr().addr().checked_sub(base).ok_or(Error::Invalid)?;
				let end = start.checked_add(stream.source.len()).ok_or(Error::Invalid)?;
				if end > payload.len() {
					return Err(Error::Invalid);
				}
				starts[lane] = i32::try_from(start).map_err(|_| Error::Invalid)?;
				ends[lane] = i32::try_from(end).map_err(|_| Error::Invalid)?;
			}
			let current: __m256i = unsafe { transmute(starts) };
			Ok(Self { payload, current, ends })
		}

		fn positions(&self) -> [i32; ROW_STREAMS] {
			unsafe { transmute::<__m256i, [i32; ROW_STREAMS]>(self.current) }
		}

		fn word(&self, start: i32, lane: usize) -> Result<u16> {
			let remaining = self.payload.get(start as usize..self.ends[lane] as usize).ok_or(Error::Invalid)?;
			let word = remaining.first_chunk::<2>().ok_or(Error::Invalid)?;
			Ok(u16::from_le_bytes(*word))
		}

		#[inline]
		#[target_feature(enable = "avx2")]
		unsafe fn refill(&mut self, mask: __m256i, pending: u32) -> Result<__m256i> {
			let ends = unsafe { transmute::<[i32; ROW_STREAMS], __m256i>(self.ends) };
			let legal = _mm256_and_si256(
				_mm256_cmpgt_epi32(_mm256_sub_epi32(ends, _mm256_set1_epi32(1)), self.current),
				_mm256_cmpgt_epi32(self.current, _mm256_set1_epi32(-1)),
			);
			if _mm256_movemask_epi8(_mm256_andnot_si256(legal, mask)) != 0 {
				return Err(Error::Invalid);
			}
			let word_spans = _mm256_cmpgt_epi32(_mm256_set1_epi32(self.payload.len() as i32 - 3), self.current);
			let readable = _mm256_and_si256(mask, word_spans);
			// we only need 2 bytes but the gather reads 4
			// so only enable lanes where all 4 are in bounds
			let gathered = unsafe {
				_mm256_mask_i32gather_epi32::<1>(
					_mm256_setzero_si256(),
					self.payload.as_ptr().cast(),
					self.current,
					readable,
				)
			};
			let mut words = _mm256_and_si256(gathered, _mm256_set1_epi32(65535));
			let mut tails = pending & !(_mm256_movemask_ps(_mm256_castsi256_ps(readable)) as u32);
			if tails != 0 {
				let positions = self.positions();
				let mut tail_words = [0u32; ROW_STREAMS];
				while tails != 0 {
					let lane = tails.trailing_zeros() as usize;
					tails &= tails - 1;
					tail_words[lane] = u32::from(self.word(positions[lane], lane)?);
				}
				words = _mm256_or_si256(words, unsafe { transmute::<[u32; ROW_STREAMS], __m256i>(tail_words) });
			}
			self.current = _mm256_add_epi32(self.current, _mm256_and_si256(mask, _mm256_set1_epi32(2)));
			Ok(words)
		}
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn combine(even: __m256i, odd: __m256i) -> __m256i {
		_mm256_or_si256(low_words(even), _mm256_slli_epi64::<32>(odd))
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn low_words(values: __m256i) -> __m256i {
		_mm256_and_si256(values, _mm256_set1_epi64x(i64::from(u32::MAX)))
	}
}

mod joint {
	use std::{arch::x86_64::*, mem::transmute};

	use super::entropy::JointStreams;
	use crate::{Error, MASKS, REPEAT_CONTEXT, ROW_STREAMS, Result, SCALE, SymbolStream, filled};

	#[target_feature(enable = "avx2")]
	pub(super) unsafe fn decode<'a>(
		dest: &mut [u8],
		width: usize,
		alpha: u8,
		payload: &'a [u8],
		models: &[[u32; SCALE as usize]],
		streams: &mut [SymbolStream<'a>; ROW_STREAMS],
	) -> Result<()> {
		let pixels = dest.as_chunks_mut::<4>().0;
		let height = pixels.len() / width;
		let mut entropy = JointStreams::open(payload, streams)?;
		let mut above = filled(width, [0i32, 255, 255])?;
		let mut below = filled(width, [0i32, 255, 255])?;
		let lanes = _mm256_set_epi32(7, 6, 5, 4, 3, 2, 1, 0);
		let zero = _mm256_setzero_si256();
		let one = _mm256_set1_epi32(1);
		let byte_mask = _mm256_set1_epi32(255);
		let origin = [zero, byte_mask, byte_mask];
		let width_vector = _mm256_set1_epi32(width as i32);
		for y in (0..height).step_by(ROW_STREAMS) {
			let rows = (height - y).min(ROW_STREAMS);
			let row_mask = _mm256_cmpgt_epi32(_mm256_set1_epi32(rows as i32), lanes);
			let mut left = origin;
			let mut up = origin;
			let mut up2 = origin;
			for time in 0..width + rows - 1 {
				let top = above.get(time).copied().unwrap_or([0, 255, 255]);
				let top_left = above.get(time.wrapping_sub(1)).copied().unwrap_or([0, 255, 255]);
				let north = [
					_mm256_insert_epi32::<0>(up[0], top[0]),
					_mm256_insert_epi32::<0>(up[1], top[1]),
					_mm256_insert_epi32::<0>(up[2], top[2]),
				];
				let corner = [
					_mm256_insert_epi32::<0>(up2[0], top_left[0]),
					_mm256_insert_epi32::<0>(up2[1], top_left[1]),
					_mm256_insert_epi32::<0>(up2[2], top_left[2]),
				];
				let x = _mm256_sub_epi32(_mm256_set1_epi32(time as i32), lanes);
				let active = _mm256_and_si256(
					row_mask,
					_mm256_and_si256(
						_mm256_cmpgt_epi32(x, _mm256_set1_epi32(-1)),
						_mm256_cmpgt_epi32(width_vector, x),
					),
				);
				let same0 = _mm256_cmpeq_epi32(left[0], north[0]);
				let same1 = _mm256_cmpeq_epi32(left[1], north[1]);
				let same2 = _mm256_cmpeq_epi32(left[2], north[2]);
				let same = _mm256_and_si256(one, _mm256_and_si256(same0, _mm256_and_si256(same1, same2)));
				let green_bucket = bucket(left[0], north[0], corner[0]);
				let command_context = _mm256_add_epi32(
					_mm256_set1_epi32(REPEAT_CONTEXT as i32),
					_mm256_add_epi32(_mm256_slli_epi32::<1>(green_bucket), same),
				);
				let command = unsafe { entropy.next(models, command_context, active, 3) }?;
				let west = _mm256_cmpeq_epi32(command, zero);
				let top = _mm256_cmpeq_epi32(command, one);
				let literal = _mm256_and_si256(active, _mm256_cmpeq_epi32(command, _mm256_set1_epi32(3)));
				let mut values: [__m256i; 3] = std::array::from_fn(|c| {
					_mm256_blendv_epi8(_mm256_blendv_epi8(corner[c], left[c], west), north[c], top)
				});
				if _mm256_movemask_epi8(literal) != 0 {
					let green = unsafe { entropy.next(models, green_bucket, literal, 255) }?;
					let magnitude =
						_mm256_min_epi32(green, _mm256_and_si256(_mm256_sub_epi32(zero, green), byte_mask));
					let chroma = _mm256_and_si256(one, _mm256_cmpgt_epi32(magnitude, zero));
					let chroma = _mm256_add_epi32(
						chroma,
						_mm256_and_si256(one, _mm256_cmpgt_epi32(magnitude, _mm256_set1_epi32(7))),
					);
					for c in 0..3 {
						let symbol = if c == 0 {
							green
						} else {
							let bucket = bucket(left[c], north[c], corner[c]);
							let base = _mm256_set1_epi32(32 + ((c - 1) * 24) as i32);
							let context = _mm256_add_epi32(
								_mm256_add_epi32(base, chroma),
								_mm256_add_epi32(bucket, _mm256_slli_epi32::<1>(bucket)),
							);
							unsafe { entropy.next(models, context, literal, 511) }?
						};
						let floor = _mm256_min_epi32(left[c], north[c]);
						let ceiling = _mm256_max_epi32(left[c], north[c]);
						let cap = _mm256_min_epi32(_mm256_max_epi32(corner[c], floor), ceiling);
						let predict = _mm256_sub_epi32(_mm256_add_epi32(left[c], north[c]), cap);
						let value = _mm256_and_si256(
							_mm256_add_epi32(predict, symbol),
							_mm256_set1_epi32(i32::from(MASKS[c])),
						);
						values[c] = _mm256_blendv_epi8(values[c], value, literal);
					}
				}
				let channels = [
					_mm256_sub_epi32(_mm256_add_epi32(values[1], values[0]), byte_mask),
					values[0],
					_mm256_sub_epi32(_mm256_add_epi32(values[2], values[0]), byte_mask),
				];
				let overflow = _mm256_or_si256(
					_mm256_andnot_si256(byte_mask, channels[0]),
					_mm256_andnot_si256(byte_mask, channels[2]),
				);
				let invalid = _mm256_andnot_si256(_mm256_cmpeq_epi32(overflow, zero), active);
				if _mm256_movemask_epi8(invalid) != 0 {
					return Err(Error::Invalid);
				}
				let rgb = _mm256_or_si256(channels[0], _mm256_slli_epi32::<8>(channels[1]));
				let rgba = _mm256_or_si256(
					_mm256_or_si256(rgb, _mm256_slli_epi32::<16>(channels[2])),
					_mm256_set1_epi32(i32::from(alpha) << 24),
				);
				let packed: [[u8; 4]; ROW_STREAMS] = unsafe { transmute(rgba) };
				let values_by_channel: [[i32; ROW_STREAMS]; 3] = unsafe { transmute(values) };
				let first = (time + 1).saturating_sub(width);
				let end = (time + 1).min(rows);
				for lane in first..end {
					let x = time - lane;
					pixels[(y + lane) * width + x] = packed[lane];
					if lane + 1 == rows {
						below[x] = values_by_channel.map(|channel| channel[lane]);
					}
				}
				left = std::array::from_fn(|c| _mm256_blendv_epi8(origin[c], values[c], active));
				up2 = up;
				let shift = _mm256_set_epi32(6, 5, 4, 3, 2, 1, 0, 0);
				up = left.map(|value| _mm256_permutevar8x32_epi32(value, shift));
			}
			std::mem::swap(&mut above, &mut below);
		}
		entropy.finish(streams)
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn bucket(left: __m256i, north: __m256i, corner: __m256i) -> __m256i {
		let spread = _mm256_max_epi32(
			_mm256_abs_epi32(_mm256_sub_epi32(left, corner)),
			_mm256_abs_epi32(_mm256_sub_epi32(north, corner)),
		);
		let high = _mm256_cmpgt_epi32(spread, _mm256_set1_epi32(15));
		let compact = _mm256_blendv_epi8(spread, _mm256_srli_epi32::<4>(spread), high);
		let middle = _mm256_cmpgt_epi32(compact, _mm256_set1_epi32(3));
		let compact = _mm256_blendv_epi8(compact, _mm256_srli_epi32::<2>(compact), middle);
		let low = _mm256_cmpgt_epi32(compact, _mm256_set1_epi32(1));
		let positive = _mm256_cmpgt_epi32(spread, _mm256_setzero_si256());
		let levels = _mm256_or_si256(
			_mm256_or_si256(
				_mm256_and_si256(high, _mm256_set1_epi32(4)),
				_mm256_and_si256(middle, _mm256_set1_epi32(2)),
			),
			_mm256_and_si256(low, _mm256_set1_epi32(1)),
		);
		_mm256_min_epi32(_mm256_sub_epi32(levels, positive), _mm256_set1_epi32(7))
	}
}

pub(crate) mod forward {
	use std::{arch::x86_64::*, mem::transmute};

	use super::{TAP_PAIRS, Tier, coefficient_pair, tier};
	use crate::{Color, FIT_SCALE, MASKS, PREDICTION_TAPS};

	pub(crate) fn predict(
		taps: [&[i32]; PREDICTION_TAPS],
		groups: &[[i32; PREDICTION_TAPS]; 3],
		predictions: &mut [i32],
		activity: &mut [i32],
		color: &Color,
		c: usize,
	) -> usize {
		if !matches!(tier(), Tier::Avx) {
			return 0;
		}
		unsafe { predict_avx(taps, groups, predictions, activity, color, c) }
	}

	#[target_feature(enable = "avx2")]
	unsafe fn predict_avx(
		taps: [&[i32]; PREDICTION_TAPS],
		groups: &[[i32; PREDICTION_TAPS]; 3],
		predictions: &mut [i32],
		activity: &mut [i32],
		color: &Color,
		c: usize,
	) -> usize {
		let clamp = i32::from(MASKS[c]);
		let slope = color.slope[c];
		let regime = color.regimes[c];
		let envelope = color.envelope[c];
		let taps = taps.map(|part| part.as_chunks::<8>().0);
		let (out, _) = predictions.as_chunks_mut::<8>();
		let (spread, _) = activity.as_chunks_mut::<8>();
		let weights = groups.map(|taps| {
			std::array::from_fn::<_, TAP_PAIRS, _>(|i| _mm256_set1_epi32(coefficient_pair(taps, i)))
		});
		let pair_count = 4;
		let pair_count =
			pair_count + usize::from(groups.iter().any(|taps| taps[8..].iter().any(|&tap| tap != 0)));
		let blended = regime.blend().then(|| super::blend_weights_avx(*groups));
		let slope_weights = _mm256_set1_epi32(super::slope_pair(slope, blended.is_some()));
		let floor = _mm256_setzero_si256();
		let ceiling = _mm256_set1_epi32(clamp);
		let round = _mm256_set1_epi32(FIT_SCALE / 2);
		let done = out.len() * 8;
		for (at, (prediction, activity)) in out.iter_mut().zip(spread).enumerate() {
			let samples = taps.map(|part| unsafe { transmute::<[i32; 8], __m256i>(part[at]) });
			let [west, north, corner, ..] = samples;
			let h = _mm256_abs_epi32(_mm256_sub_epi32(north, corner));
			let v = _mm256_abs_epi32(_mm256_sub_epi32(west, corner));
			let horizontal = _mm256_cmpgt_epi32(h, _mm256_add_epi32(v, v));
			let vertical = _mm256_cmpgt_epi32(v, _mm256_add_epi32(h, h));
			let (horizontal, vertical) = fitted_groups!(
				regime,
				(horizontal, vertical),
				h,
				v,
				west,
				north,
				corner,
				_mm256_cmpgt_epi32,
				_mm256_max_epi32,
				_mm256_min_epi32,
				_mm256_set1_epi32,
				_mm256_and_si256,
				_mm256_xor_si256
			);
			let [w, n, nw, ne, nn, ww, nww, ..] = samples;
			let nww = _mm256_or_si256(nww, _mm256_slli_epi32::<16>(samples[7]));
			let far = samples[8];
			let packed = [
				_mm256_or_si256(w, _mm256_slli_epi32::<16>(n)),
				_mm256_or_si256(nw, _mm256_slli_epi32::<16>(ne)),
				_mm256_or_si256(nn, _mm256_slli_epi32::<16>(ww)),
				nww,
				far,
			];
			let lookup = blended.as_ref().map(|table| {
				use std::arch::x86_64::{
					_mm256_abs_epi32 as abs, _mm256_add_epi32 as add, _mm256_and_si256 as and,
					_mm256_cmpgt_epi32 as gt, _mm256_max_epi32 as max, _mm256_min_epi32 as min,
					_mm256_set1_epi32 as splat, _mm256_slli_epi32 as shift, _mm256_sub_epi32 as sub,
				};
				(table, blend_index!(regime, h, v, samples, abs, sub, add, min, max, gt, and, splat, shift))
			});
			let mut dot = if slope == [0; 2] {
				floor
			} else {
				slope_product!(
					w,
					n,
					ww,
					nn,
					slope_weights,
					_mm256_or_si256,
					_mm256_slli_epi32,
					_mm256_add_epi16,
					_mm256_sub_epi16,
					_mm256_min_epi16,
					_mm256_max_epi16,
					_mm256_madd_epi16
				)
			};
			for (i, pair) in packed.into_iter().take(pair_count).enumerate() {
				let ordinary = || {
					let first = _mm256_blendv_epi8(weights[0][i], weights[1][i], horizontal);
					_mm256_blendv_epi8(first, weights[2][i], vertical)
				};
				let chosen =
					lookup.map_or_else(ordinary, |(table, index)| _mm256_permutevar8x32_epi32(table[i], index));
				dot = _mm256_add_epi32(dot, _mm256_madd_epi16(pair, chosen));
			}
			let forecast = if blended.is_some() {
				_mm256_srai_epi32::<10>(_mm256_add_epi32(dot, _mm256_set1_epi32(512)))
			} else {
				_mm256_srai_epi32::<8>(_mm256_add_epi32(dot, round))
			};
			let forecast = apply_envelope!(
				envelope,
				forecast,
				west,
				north,
				ne,
				_mm256_min_epi32,
				_mm256_max_epi32,
				_mm256_add_epi32,
				_mm256_srai_epi32,
				_mm256_set1_epi32
			);
			let value = _mm256_min_epi32(ceiling, _mm256_max_epi32(floor, forecast));
			*prediction = unsafe { transmute::<__m256i, [i32; 8]>(value) };
			let remainder =
				if blended.is_some() { _mm256_srai_epi32::<8>(dot) } else { _mm256_srai_epi32::<6>(dot) };
			let three = _mm256_set1_epi32(3);
			let fraction = _mm256_xor_si256(_mm256_and_si256(remainder, three), _mm256_set1_epi32(2));
			let gradient = _mm256_sub_epi32(_mm256_add_epi32(west, north), corner);
			let edge = _mm256_min_epi32(
				_mm256_max_epi32(west, north),
				_mm256_max_epi32(_mm256_min_epi32(west, north), gradient),
			);
			let step = _mm256_sub_epi32(_mm256_cmpgt_epi32(forecast, edge), _mm256_cmpgt_epi32(edge, forecast));
			let adjusted = _mm256_max_epi32(floor, _mm256_min_epi32(three, _mm256_add_epi32(fraction, step)));
			let phase =
				if blended.is_some() { _mm256_srai_epi32::<4>(dot) } else { _mm256_srai_epi32::<2>(dot) };
			let phase = _mm256_and_si256(_mm256_add_epi32(phase, _mm256_set1_epi32(32)), _mm256_set1_epi32(63));
			let extra = _mm256_or_si256(
				_mm256_slli_epi32::<16>(phase),
				_mm256_slli_epi32::<22>(_mm256_add_epi32(step, _mm256_set1_epi32(1))),
			);
			let packed = _mm256_or_si256(
				extra,
				_mm256_or_si256(_mm256_slli_epi32::<14>(fraction), _mm256_slli_epi32::<30>(adjusted)),
			);
			let change = _mm256_abs_epi32(_mm256_sub_epi32(samples[3], north));
			let dx = _mm256_add_epi32(h, _mm256_abs_epi32(_mm256_sub_epi32(w, ww)));
			let dy = _mm256_add_epi32(v, _mm256_abs_epi32(_mm256_sub_epi32(n, nn)));
			let spread =
				_mm256_add_epi32(_mm256_max_epi32(h, v), _mm256_add_epi32(change, _mm256_min_epi32(dx, dy)));
			let disagreement =
				_mm256_min_epi32(_mm256_abs_epi32(_mm256_sub_epi32(forecast, edge)), _mm256_set1_epi32(128));
			let spread = _mm256_add_epi32(spread, disagreement);
			*activity = unsafe { transmute::<__m256i, [i32; 8]>(_mm256_or_si256(spread, packed)) };
		}
		done
	}
}
