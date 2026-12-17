use crate::{CONTEXTS, Error, MASKS, Result, filled, fitted_regimes};

pub(crate) fn transform([r, g, b, a]: [u8; 4]) -> [u16; 4] {
	let (r, g, b, a) = (u16::from(r), u16::from(g), u16::from(b), u16::from(a));
	[g, r + 255 - g, b + 255 - g, a]
}

pub(crate) fn restore([g, r, b, a]: [u16; 4]) -> Result<[u8; 4]> {
	let r = u8::try_from(i32::from(r) + i32::from(g) - 255).map_err(|_| Error::Invalid)?;
	let b = u8::try_from(i32::from(b) + i32::from(g) - 255).map_err(|_| Error::Invalid)?;
	Ok([r, g as u8, b, a as u8])
}

pub(crate) const TAPS: usize = 6;
pub(crate) const PREDICTION_TAPS: usize = TAPS + 3;
pub(crate) type Fits = [[[i16; TAPS]; 3]; 4];

pub(crate) type Pixel = [u16; 4];
pub(crate) const FITTED: u8 = 32;
pub(crate) const COLOR_LAYOUT: u8 = 8;
pub(crate) const FIT_SCALE: i32 = 256;
pub(crate) const FIT_PIXELS: usize = 32_768;

pub(crate) fn slope_steps<const N: usize>(t: [i32; N]) -> [i32; 2] {
	let (w, n) = (t[0], t[1]);
	let limit = |x: i32| x.clamp(w.min(n), w.max(n));
	[limit(2 * w - t[5]) - w, limit(2 * n - t[4]) - n]
}

pub(crate) fn slope_dot<const N: usize>(t: [i32; N], weights: [i8; 2], shift: u32) -> i32 {
	let [x, y] = slope_steps(t);
	(x * i32::from(weights[0]) + y * i32::from(weights[1])) << (shift - 7)
}

pub(crate) fn disagreement(prediction: i32, edge: i32) -> u16 {
	prediction.abs_diff(edge).min(128) as u16
}

pub(crate) fn fraction_activity(
	dot: i32,
	shift: u32,
	prediction: i32,
	west: i32,
	north: i32,
	corner: i32,
	activity: u16,
) -> i32 {
	let fraction = ((dot >> (shift - 2)) & 3) ^ 2;
	let edge = (west + north - corner).clamp(west.min(north), west.max(north));
	let adjusted = (fraction + (edge - prediction).signum()).clamp(0, 3);
	let phase = ((dot >> (shift - 6)) + 32) & 63;
	i32::from(activity + disagreement(prediction, edge))
		| (fraction << 14)
		| (adjusted << 30)
		| (phase << 16)
		| (((edge - prediction).signum() + 1) << 22)
}

#[derive(Clone, Copy)]
pub(crate) struct Color {
	pub(crate) cue: u8,
	pub(crate) slope: [[i8; 2]; 3],
	pub(crate) order: [usize; 4],
	pub(crate) blend: i16,
	pub(crate) id: u8,
	pub(crate) regimes: [fitted_regimes::Regime; 3],
	pub(crate) west3: [[i16; 3]; 3],
	pub(crate) above_left: [[i16; 3]; 3],
	pub(crate) envelope: [fitted_regimes::Envelope; 3],
	pub(crate) strips: bool,
	pub(crate) curves: [fitted_regimes::curves::Curve; 2],
}

impl Color {
	const ORDERS: [[usize; 4]; 6] =
		[[1, 0, 2, 3], [1, 2, 0, 3], [0, 1, 2, 3], [0, 2, 1, 3], [2, 1, 0, 3], [2, 0, 1, 3]];
	const BLENDS: [i16; 9] = [0, 2, 4, 6, 8, -2, 10, -4, 12];
	pub(crate) const BASE: Self = Self {
		cue: 0,
		slope: [[0; 2]; 3],
		order: Self::ORDERS[0],
		blend: 0,
		id: 0,
		regimes: [fitted_regimes::Regime::Orientation; 3],
		west3: [[0; 3]; 3],
		above_left: [[0; 3]; 3],
		envelope: [fitted_regimes::Envelope::Off; 3],
		strips: false,
		curves: [fitted_regimes::curves::Curve::IDENTITY; 2],
	};

	pub(crate) fn prediction_taps(
		self,
		channel: usize,
		groups: [[i16; TAPS]; 3],
	) -> [[i32; PREDICTION_TAPS]; 3] {
		let taps = groups.map(linear_taps);
		let taps = if let Some(&west3) = self.west3.get(channel) {
			std::array::from_fn(|group| extend_west(taps[group], west3[group]))
		} else {
			taps
		};
		if let Some(&left) = self.above_left.get(channel) {
			std::array::from_fn(|group| extend_above_left(taps[group], left[group]))
		} else {
			taps
		}
	}

	pub(crate) fn from_id(id: u8) -> Result<Self> {
		let id_usize = usize::from(id);
		let order = Self::ORDERS[id_usize % Self::ORDERS.len()];
		let blend = Self::BLENDS.get(id_usize / Self::ORDERS.len()).copied().ok_or(Error::Invalid)?;
		Ok(Self { order, blend, id, ..Self::BASE })
	}

	pub(crate) fn base_anchor(self, a: u16, d: i16) -> u16 {
		let step = (d * self.blend) >> 3;
		(a as i16 + step).clamp(0, 255) as u16
	}

	pub(crate) fn first_anchor(self, a: u16) -> u16 {
		self.curves[0].apply(a)
	}

	pub(crate) fn anchor(self, a: u16, d: i16) -> u16 {
		self.curves[1].apply(self.base_anchor(a, d))
	}

	pub(crate) fn apply(self, rgba: [u8; 4]) -> Pixel {
		let [a, b, c, alpha] = self.order.map(|index| u16::from(rgba[index]));
		let d = b as i16 - a as i16;
		[a, b + 255 - self.first_anchor(a), c + 255 - self.anchor(a, d), alpha]
	}

	pub(crate) fn lower(self, c: usize, [a, u, ..]: Pixel) -> u16 {
		match c {
			1 => 255 - self.first_anchor(a),
			2 => 255 - self.anchor(a, u as i16 - 255 + self.first_anchor(a) as i16 - a as i16),
			_ => 0,
		}
	}
}

pub(crate) fn sample_position(sample: usize, count: usize, len: usize) -> usize {
	let start = sample as u64 * len as u64 / count as u64;
	let end = (sample as u64 + 1) * len as u64 / count as u64;
	let jitter = (sample as u64 * 40503 + 19139) & 65535;
	(start + (((end - start) * jitter) >> 16)) as usize
}

pub(crate) fn sample_price(count: u32) -> u32 {
	let scale = count.ilog2();
	(scale << 5) + ((count << 5) >> scale) - 32
}

const COLOR_SAMPLES: usize = 448;

fn color_samples(raw: &[u8], width: usize, rows: usize) -> [[[u8; 4]; 4]; COLOR_SAMPLES] {
	let columns = width - 1;
	let count = columns * (rows - 1);
	let mut samples = [[[0u8; 4]; 4]; COLOR_SAMPLES];
	for (i, sample) in samples.iter_mut().enumerate() {
		let cell = (i as u64 * count as u64 / COLOR_SAMPLES as u64) as usize;
		let at = (1 + cell / columns) * width + 1 + cell % columns;
		*sample = [at, at - 1, at - width, at - width - 1].map(|j| {
			let p = &raw[j * 4..][..4];
			[p[0], p[1], p[2], p[3]]
		});
	}
	samples
}

fn scout_plane<const C: usize>(samples: &[[[u8; 4]; 4]], color: Color) -> u32 {
	let pixel = |sample: [u8; 4]| Color::apply(color, sample)[C];
	let mut counts = [[0u32; 256]; 4];
	let mut totals = [0u32; 4];
	let mut cost = 0;
	for &sample in samples {
		let [p, w, n, nw] = sample.map(pixel);
		let activity = n.abs_diff(nw).max(w.abs_diff(nw));
		let ctx = ((u16::BITS - activity.leading_zeros()) / 2).min(3) as usize;
		let lo = if C == 0 {
			0
		} else {
			let color_px = color.apply(sample[0]);
			color.lower(C, color_px)
		};
		let estimate = (w + n).saturating_sub(nw).clamp(w.min(n), w.max(n)).clamp(lo, lo + 255);
		let count = &mut counts[ctx][usize::from(p.wrapping_sub(estimate) as u8)];
		let total = &mut totals[ctx];
		cost += sample_price(256 + 2 * *total) - sample_price(1 + 2 * *count);
		*count += 1;
		*total += 1;
	}
	cost
}

pub(crate) fn scout_color(raw: &[u8], width: usize, rows: usize) -> Color {
	let samples = color_samples(raw, width, rows);
	let first: [u32; 3] = std::array::from_fn(|channel| {
		let order = if channel == 0 {
			Color::ORDERS[2]
		} else if channel == 1 {
			Color::ORDERS[0]
		} else {
			Color::ORDERS[4]
		};
		scout_plane::<0>(&samples, Color { order, ..Color::BASE })
	});
	let mut best = Color::BASE;
	let mut price = (u32::MAX, 0);
	for (id, order) in Color::ORDERS.into_iter().enumerate() {
		let mut color = Color { order, ..Color::BASE };
		let common = first[order[0]] + scout_plane::<1>(&samples, color);
		for (step, blend) in Color::BLENDS.into_iter().enumerate() {
			if step == 0 && id % 2 != 0 {
				continue;
			}
			color.blend = blend;
			color.id = (step * Color::ORDERS.len() + id) as u8;
			let overhead = u32::from(color.id != 0) * (2 * COLOR_SAMPLES) as u32;
			let next = (common + scout_plane::<2>(&samples, color) + overhead, color.id);
			if next < price {
				price = next;
				best = color;
			}
		}
	}
	best
}

pub(crate) fn direction(horizontal: u16, vertical: u16) -> usize {
	if horizontal > 2 * vertical {
		1
	} else if vertical > 2 * horizontal {
		2
	} else {
		0
	}
}

pub(crate) fn predictors(taps: [u16; TAPS + 1]) -> [i32; TAPS] {
	let [w, n, nw, ne, nn, ww, nww] = taps.map(i32::from);
	[n - w, nw - w, ne - n, nn - n, ww - w, nww - nw]
}

pub(crate) fn fit_weights(matrix: [[f64; TAPS + 1]; TAPS]) -> [i16; TAPS] {
	fit_weights_with_prior(matrix, [1.0, -1.0, 0.0, 0.0, 0.0, 0.0])
}

pub(crate) fn fit_weights_with_prior<const N: usize, const ROW: usize>(
	matrix: [[f64; ROW]; N],
	prior: [f64; N],
) -> [i16; N] {
	fit_with_prior_scale(matrix, prior, 1.0)
}

pub(crate) fn fit_with_prior_scale<const N: usize, const ROW: usize>(
	mut matrix: [[f64; ROW]; N],
	prior: [f64; N],
	prior_scale: f64,
) -> [i16; N] {
	let strength = prior_scale * (4.0 + (0..N).map(|i| matrix[i][i]).sum::<f64>() / 768.0);
	for (i, row) in matrix.iter_mut().enumerate() {
		row[i] += strength;
		row[N] += strength * prior[i];
	}
	for i in 0..N {
		let pivot = matrix[i];
		for row in &mut matrix[i + 1..] {
			let factor = row[i] / pivot[i];
			for j in i + 1..=N {
				row[j] -= factor * pivot[j];
			}
		}
	}
	let mut weights = [0.0; N];
	for i in (0..N).rev() {
		let rest = (i + 1..N).map(|j| matrix[i][j] * weights[j]).sum::<f64>();
		weights[i] = (matrix[i][N] - rest) / matrix[i][i];
	}
	weights.map(|weight| (weight * f64::from(FIT_SCALE)).round().clamp(-640.0, 640.0) as i16)
}

pub(crate) fn fit_band(
	raw: &[u8],
	width: usize,
	height: usize,
	channels: usize,
	color: Color,
	phased: bool,
) -> Option<Fits> {
	fit_samples(
		width,
		height,
		channels,
		phased,
		|at| {
			let p = &raw[at * 4..][..4];
			color.apply([p[0], p[1], p[2], p[3]])
		},
		|c, actual| {
			let lo = color.lower(c, actual);
			(lo, lo + 255)
		},
	)
}

fn fit_samples(
	width: usize,
	height: usize,
	channels: usize,
	phased: bool,
	pixel: impl Fn(usize) -> Pixel,
	bounds: impl Fn(usize, Pixel) -> (u16, u16),
) -> Option<Fits> {
	fit_samples_by(width, height, channels, phased, pixel, bounds, |_, _, _, _, h, v| [direction(h, v)])
		.map(|[fit]| fit)
}

pub(crate) fn fit_samples_by<const N: usize>(
	width: usize,
	height: usize,
	channels: usize,
	phased: bool,
	pixel: impl Fn(usize) -> Pixel,
	bounds: impl Fn(usize, Pixel) -> (u16, u16),
	group: impl Fn(usize, u16, u16, u16, u16, u16) -> [usize; N],
) -> Option<[Fits; N]> {
	if width < 32 || height < 16 || width * height < FIT_PIXELS {
		return None;
	}
	let left = 2;
	let columns = width - left - 1;
	let total = columns * (height - 2);
	let count = total.min(4096);
	let fit = |previous: Option<&[Fits; N]>| {
		let mut matrices = [[[[[0.0; TAPS + 1]; TAPS]; 3]; 4]; N];
		for i in 0..count {
			let at = (i as u64 * total as u64 / count as u64) as usize;
			let y = 2 + at / columns;
			let x = left + at % columns;
			let at = y * width + x;
			let [actual, w, n, nw, ne, nn, ww, nww] = [
				at,
				at - 1,
				at - width,
				at - width - 1,
				at - width + 1,
				at - 2 * width,
				at - 2,
				at - width - 2,
			]
			.map(&pixel);
			for c in 0..channels {
				let h = n[c].abs_diff(nw[c]);
				let v = w[c].abs_diff(nw[c]);
				let taps = predictors([w[c], n[c], nw[c], ne[c], nn[c], ww[c], nww[c]]).map(f64::from);
				let groups = if phased { [(x ^ y) & 1; N] } else { group(c, w[c], n[c], nw[c], h, v) };
				let activity_weight = (8.0 + f64::from(h.max(v))).recip();
				let response = f64::from(actual[c]) - f64::from(w[c]);
				let mut accumulate = |choice: usize, group: usize, weight: f64| {
					for (k, row) in matrices[choice][c][group].iter_mut().enumerate() {
						let basis = weight * taps[k];
						for j in k..TAPS {
							row[j] += basis * taps[j];
						}
						row[TAPS] += basis * response;
					}
				};
				if let Some(previous) = previous {
					let (lo, hi) = bounds(c, actual);
					for (choice, group) in groups.into_iter().enumerate() {
						let estimation = taps
							.into_iter()
							.zip(previous[choice][c][group])
							.map(|(tap, weight)| tap * f64::from(weight))
							.sum::<f64>() / f64::from(FIT_SCALE);
						let prediction = (f64::from(w[c]) + estimation).clamp(f64::from(lo), f64::from(hi));
						let error = f64::from(actual[c]) - prediction;
						let weight = activity_weight * (4.0 / (4.0 + error.abs()));
						accumulate(choice, group, weight);
					}
				} else {
					for (choice, group) in groups.into_iter().enumerate() {
						accumulate(choice, group, activity_weight);
					}
				}
			}
		}
		for matrix in matrices.iter_mut().flatten().flatten() {
			for row in 1..TAPS {
				let (previous, rest) = matrix.split_at_mut(row);
				for (value, upper) in rest[0].iter_mut().zip(previous) {
					*value = upper[row];
				}
			}
		}
		matrices.map(|choices| choices.map(|planes| planes.map(fit_weights)))
	};
	let fits = fit(Some(&fit(None)));

	Some(fits)
}

pub(crate) fn gamut(fitted: bool, c: usize, green: u16) -> (u16, u16) {
	if fitted && matches!(c, 1 | 2) { (255 - green, 255) } else { (0, MASKS[c]) }
}

pub(crate) struct Forecast {
	pub(crate) fractions: [u8; 4],
	pub(crate) pixels: Pixel,
	pub(crate) contexts: [usize; 4],
	pub(crate) neighbors: [Pixel; 3],
	pub(crate) reverse: [bool; 4],
}

const LANE_GUARDS: u64 = 0x8000_8000_8000_8000;
const LANE_ONES: u64 = 0x0001_0001_0001_0001;

fn pack_pixel([a, b, c, d]: Pixel) -> u64 {
	u64::from(a) | (u64::from(b) << 16) | (u64::from(c) << 32) | (u64::from(d) << 48)
}

fn lane(word: u64, channel: usize) -> u16 {
	(word >> (16 * channel)) as u16
}

fn lane_ge(a: u64, b: u64) -> u64 {
	(((a | LANE_GUARDS) - b) & LANE_GUARDS) >> 15
}

fn lane_abs_diff(a: u64, b: u64) -> u64 {
	let difference = (a | LANE_GUARDS) - b;
	let negative = LANE_ONES ^ ((difference & LANE_GUARDS) >> 15);
	((difference & !LANE_GUARDS) ^ (negative * 32767)) + negative
}

fn fitted_contexts(north: u64, left: u64, corner: u64, a: u64, b: u64, zero: u64) -> (u64, u64, u64) {
	let h = lane_abs_diff(north, corner);
	let v = lane_abs_diff(left, corner);
	let use_h = lane_ge(h, v) * 65535;
	let activity = (h & use_h) | (v & !use_h);
	let orientation = lane_ge(h, (v << 1) + LANE_ONES) | (lane_ge(v, (h << 1) + LANE_ONES) << 1);
	let spread = activity + lane_abs_diff(a, zero) + lane_abs_diff(b, zero) + LANE_ONES;
	let reverse = LANE_ONES ^ lane_ge(a + b, zero << 1);
	(orientation, spread, reverse)
}

pub(crate) fn linear_taps(weights: [i16; TAPS]) -> [i32; PREDICTION_TAPS] {
	let [w0, w1, w2, w3, w4, w5] = weights.map(i32::from);
	[FIT_SCALE - w0 - w1 - w4, w0 - w2 - w3, w1 - w5, w2, w3, w4, w5, 0, 0]
}

pub(crate) fn extend_west(mut taps: [i32; PREDICTION_TAPS], west3: i16) -> [i32; PREDICTION_TAPS] {
	taps[5] -= i32::from(west3);
	taps[7] = i32::from(west3);
	taps
}

pub(crate) fn extend_above_left(mut taps: [i32; PREDICTION_TAPS], left: i16) -> [i32; PREDICTION_TAPS] {
	taps[4] -= i32::from(left);
	taps[8] = i32::from(left);
	taps
}

#[inline]
pub(crate) fn recent(state: &mut i32, neighbors: i32) -> i32 {
	let previous = *state;
	*state += neighbors - (previous >> 3);
	(previous >> 2).max(1)
}

fn scan_fitted<const PHASED: bool, const ERROR_BIAS: i16>(
	width: usize,
	rows: usize,
	channels: usize,
	weights: &Fits,
	mut pixel: impl FnMut(usize, Forecast) -> Result<(Pixel, [i16; 4])>,
) -> Result<()> {
	let weights = weights.map(|directions| directions.map(linear_taps));
	let origin = pack_pixel([0, 255, 255, 255]);
	let mut above = filled(width, origin)?;
	let mut two_above = filled(width, origin)?;
	let zero = LANE_ONES * ERROR_BIAS as u64;
	let mut upper_errors = filled(width, zero)?;
	for y in 0..rows {
		let mut left = origin;
		let mut nw = origin;
		let mut ww = origin;
		let mut nww = origin;
		let mut left_error = zero;
		let mut lag_sum = [0; 4];
		for x in 0..width {
			let north = above[x];
			let ne = above.get(x + 1).copied().unwrap_or(north);
			let (orientation, spread, signs) =
				fitted_contexts(north, left, nw, left_error, upper_errors[x], zero);
			let taps = [left, north, nw, ne, two_above[x], ww, nww];
			let mut prediction = [0; 4];
			let mut fractions = [0; 4];
			let mut contexts = [0; 4];
			let mut reverse = [false; 4];
			let phase = if PHASED { (x ^ y) & 1 } else { 0 };
			for c in 0..channels {
				let group = if PHASED { phase } else { usize::from(lane(orientation, c)) };
				let dot = taps
					.into_iter()
					.zip(weights[c][group])
					.map(|(tap, weight)| i32::from(lane(tap, c)) * weight)
					.sum::<i32>();
				prediction[c] = ((dot + FIT_SCALE / 2) >> 8).clamp(0, i32::from(MASKS[c])) as u16;
				fractions[c] = (((dot >> 2) + 32) & 63) as u8;
				reverse[c] = lane(signs, c) != 0;
				let dx = lane(north, c).abs_diff(lane(nw, c)) + lane(left, c).abs_diff(lane(ww, c));
				let dy = lane(left, c).abs_diff(lane(nw, c)) + lane(north, c).abs_diff(lane(two_above[x], c));
				let [w, n, k] = [left, north, nw].map(|x| i32::from(lane(x, c)));
				let edge = (w + n - k).clamp(w.min(n), w.max(n));
				let extra = disagreement((dot + FIT_SCALE / 2) >> 8, edge);
				let west = lane(left_error, c).abs_diff(ERROR_BIAS as u16);
				let above = lane(upper_errors[x], c).abs_diff(ERROR_BIAS as u16);
				let history = recent(&mut lag_sum[c], i32::from(west + above)) as u16;
				let local = lane(spread, c) + lane(ne, c).abs_diff(lane(north, c)) + dx.min(dy) + extra;
				let base = local - 1;
				let scale = (base + history.min(2 * base + 1)) >> 1;
				contexts[c] = (c + phase) * CONTEXTS + (u16::BITS - scale.leading_zeros()).min(7) as usize;
			}
			let (value, error) = pixel(
				y * width + x,
				Forecast {
					fractions,
					pixels: prediction,
					contexts,
					neighbors: [left, north, nw].map(|word| std::array::from_fn(|c| lane(word, c))),
					reverse,
				},
			)?;
			ww = left;
			nww = nw;
			left = pack_pixel(value);
			left_error = pack_pixel(error.map(|e| (e + ERROR_BIAS) as u16));
			upper_errors[x] = left_error;
			two_above[x] = north;
			nw = north;
			above[x] = left;
		}
	}
	Ok(())
}

pub(crate) fn scan(
	width: usize,
	rows: usize,
	channels: usize,
	fitted: Option<&Fits>,
	phased: bool,
	mut pixel: impl FnMut(usize, Forecast) -> Result<(Pixel, [i16; 4])>,
) -> Result<()> {
	if let Some(weights) = fitted {
		return if phased {
			scan_fitted::<true, 256>(width, rows, channels, weights, pixel)
		} else {
			scan_fitted::<false, 256>(width, rows, channels, weights, pixel)
		};
	}
	let origin: Pixel = [0, 255, 255, 255];
	let mut above = filled(width, origin)?;
	for y in 0..rows {
		let mut left = origin;
		let mut nw = origin;
		for (x, top) in above.iter_mut().enumerate() {
			let north = *top;
			let mut prediction = origin;
			let mut contexts = [0; 4];
			for c in 0..channels {
				let activity = north[c].abs_diff(nw[c]).max(left[c].abs_diff(nw[c]));
				prediction[c] = (left[c] + north[c])
					.saturating_sub(nw[c])
					.clamp(left[c].min(north[c]), left[c].max(north[c]));
				contexts[c] = c * CONTEXTS + (u16::BITS - activity.leading_zeros()).min(7) as usize;
			}
			let (value, _) = pixel(
				y * width + x,
				Forecast {
					pixels: prediction,
					contexts,
					neighbors: [left, north, nw],
					fractions: [0; 4],
					reverse: [false; 4],
				},
			)?;
			nw = north;
			left = value;
			*top = left;
		}
	}
	Ok(())
}

pub(crate) mod chroma {
	use crate::{Color, FIT_SCALE, Fits, direction, predictors, sample_price};

	#[derive(Clone, Copy, Default)]
	pub(crate) struct Links(pub [i8; 3]);

	impl Links {
		pub(crate) fn enabled(self) -> bool {
			self.0 != [0; 3]
		}

		pub(crate) fn first(self, green: i8) -> i32 {
			self.first_with(green, 0)
		}

		pub(crate) fn second(self, green: i8, opponent: i8) -> i8 {
			self.second_with(green, opponent, 0)
		}

		pub(crate) fn first_with(self, green: i8, adjustment: i8) -> i32 {
			(self.first_sum(green, adjustment) + 32) >> 6
		}

		pub(crate) fn first_sum(self, green: i8, adjustment: i8) -> i32 {
			(i32::from(self.0[0]) + i32::from(adjustment)) * i32::from(green)
		}

		pub(crate) fn second_with(self, green: i8, opponent: i8, adjustment: i8) -> i8 {
			byte_error((self.second_sum(green, opponent, adjustment) + 32) >> 6)
		}

		pub(crate) fn second_sum(self, green: i8, opponent: i8, adjustment: i8) -> i32 {
			(i32::from(self.0[1]) + i32::from(adjustment)) * i32::from(green)
				+ i32::from(self.0[2]) * i32::from(opponent)
		}
	}

	pub(crate) fn byte_error(error: i32) -> i8 {
		error.clamp(-128, 127) as i8
	}

	pub(crate) fn regress(errors: impl Iterator<Item = [i32; 3]>) -> Links {
		let mut gg = 2.0;
		let mut rr = 2.0;
		let mut gr = 0.0;
		let mut red = 0.0;
		let mut blue_green = 0.0;
		let mut blue_red = 0.0;
		for [g, r, b] in errors {
			let weight = (8.0 + f64::from(g.abs().max(r.abs()).max(b.abs()))).recip();
			let (gg_sample, rr_sample) = (f64::from(byte_error(g)), f64::from(byte_error(r)));
			gg += weight * gg_sample * gg_sample;
			rr += weight * rr_sample * rr_sample;
			gr += weight * gg_sample * rr_sample;
			red += weight * gg_sample * f64::from(r);
			blue_green += weight * gg_sample * f64::from(b);
			blue_red += weight * rr_sample * f64::from(b);
		}
		let determinant = gg * rr - gr * gr;
		let values = [
			red / gg,
			(blue_green * rr - gr * blue_red) / determinant,
			(gg * blue_red - gr * blue_green) / determinant,
		];
		Links(values.map(|weight| (64.0 * weight).round().clamp(-96.0, 96.0) as i8))
	}

	pub(crate) fn fit(raw: &[u8], width: usize, rows: usize, color: Color, weights: &Fits) -> Links {
		let columns = width - 3;
		let total = columns * (rows - 2);
		let count = total.min(2048);
		let pixel = |index: usize| color.apply(raw[index * 4..][..4].try_into().unwrap());
		let sample = |i: usize| {
			let cell = (i as u64 * total as u64 / count as u64) as usize;
			let index = (2 + cell / columns) * width + 2 + cell % columns;
			let [actual, w, n, nw, ne, nn, ww, nww] = [
				index,
				index - 1,
				index - width,
				index - width - 1,
				index - width + 1,
				index - 2 * width,
				index - 2,
				index - width - 2,
			]
			.map(pixel);
			std::array::from_fn::<_, 3, _>(|c| {
				let group = direction(n[c].abs_diff(nw[c]), w[c].abs_diff(nw[c]));
				let taps = predictors([w[c], n[c], nw[c], ne[c], nn[c], ww[c], nww[c]]);
				let delta = taps
					.into_iter()
					.zip(weights[c][group])
					.map(|(value, weight)| value * i32::from(weight))
					.sum::<i32>();
				let lower = i32::from(color.lower(c, actual));
				let raw = i32::from(actual[c]) - lower;
				let guess =
					(i32::from(w[c]) + (delta + FIT_SCALE / 2).div_euclid(FIT_SCALE) - lower).clamp(0, 255);
				(raw, guess)
			})
		};
		let links = regress((0..count).step_by(2).map(|index| sample(index).map(|(raw, guess)| raw - guess)));
		if !links.enabled() {
			return links;
		}

		let price = |raw: i32, guess: i32| sample_price(1 + u32::from(((raw - guess) as i8).unsigned_abs()));
		let mut saved = 0i64;
		for index in (1..count).step_by(2) {
			let [(g, pg), (r, pr), (b, pb)] = sample(index);
			let green_error = byte_error(g - pg);
			let opponent = byte_error(r - pr);
			let new_r = (pr + links.first(green_error)).clamp(0, 255);
			let new_b = (pb + i32::from(links.second(green_error, opponent))).clamp(0, 255);
			saved += i64::from(price(r, pr) + price(b, pb)) - i64::from(price(r, new_r) + price(b, new_b));
		}
		if saved > count as i64 / 2 { links } else { Links::default() }
	}

	pub(crate) const CUES: [[i32; 2]; 7] = [[0, 0], [1, 0], [2, 0], [4, 0], [0, 2], [1, 1], [0, 4]];

	impl Color {
		pub(crate) fn cue_weights(self, plane: usize) -> [i32; 2] {
			CUES[match plane {
				1 => self.cue as usize & 3,
				2 => self.cue as usize >> 2,
				_ => 0,
			}]
		}
	}

	pub(crate) fn activity([a, b]: [i32; 2], first: i8, second: i8) -> i32 {
		(a * i32::from(first).abs() + b * i32::from(second).abs() + 2) >> 2
	}
}

pub(crate) mod crossguide {
	use super::sample_position;
	use crate::{
		CONTEXTS, Color, EventEncoder, FIT_SCALE, Histogram, Result, SYMBOLS, TAPS, causal_context,
		fit_weights_with_prior, reserved, sample_price,
	};

	#[cfg(target_arch = "x86_64")]
	use crate::simd::crossguide as simd;

	#[derive(Clone, Copy)]
	pub(crate) struct Sample {
		pub(crate) center: u8,
		pub(crate) error: i16,
		pub(crate) reversed: bool,
	}

	#[derive(Clone, Copy)]
	pub(crate) enum Kind {
		Spatial = 1,
		PriorErrors = 2,
		Mixed = 3,
	}

	pub(crate) const TAG: u8 = 5;

	#[derive(Clone, Copy)]
	pub(crate) struct Fit {
		pub(crate) kind: Kind,
		pub(crate) weights: [i16; TAPS],
	}

	pub(crate) struct Guide<'a> {
		rgb: &'a [[u8; 4]],
		trial: &'a causal_context::Trial,
		width: usize,
		order: [usize; 4],
	}

	fn features(
		rgb: &[[u8; 4]],
		width: usize,
		base: usize,
		i: usize,
		channel: usize,
		kind: Kind,
		error: impl Fn(usize, usize) -> i32,
	) -> [i32; TAPS] {
		let x = i % width;
		let y = i / width;
		let l = x.saturating_sub(1);
		let r = (x + 1).min(width - 1);
		let a = y.saturating_sub(1) * width;
		let b = (y + 1).min(rgb.len() / width - 1) * width;
		let row = y * width;
		let g = |p: usize| i32::from(rgb[p][base]);
		let g0 = g(i);
		let preceding = |p| error(p, channel - 1);
		match kind {
			Kind::Spatial => [row + l, a + x, row + r, b + x, a + r, b + l].map(|p| g(p) - g0),
			Kind::PriorErrors => [i, row + l, a + x, row + r, b + x, a + r].map(preceding),
			Kind::Mixed => [
				error(i, 0),
				preceding(i) - preceding(row + l),
				preceding(i) - preceding(a + x),
				g(row + l) + g(row + r) - 2 * g0,
				g(a + x) + g(b + x) - 2 * g0,
				g(row + r) - g(row + l),
			],
		}
	}

	impl Fit {
		fn delta(self, features: [i32; TAPS]) -> i32 {
			let dot = features
				.into_iter()
				.zip(self.weights)
				.map(|(value, weight)| value * i32::from(weight))
				.sum::<i32>();
			(dot + FIT_SCALE / 2).div_euclid(FIT_SCALE)
		}
	}

	#[derive(Clone, Copy, Default)]
	pub(crate) struct Layout([Option<Fit>; 3]);

	impl Layout {
		pub(crate) fn read(source: &mut &[u8]) -> Result<Self> {
			use crate::{Error, byte, take};
			let mut layout = Self::default();
			for plane in &mut layout.0[1..] {
				let kind = match byte(source)? {
					0 => continue,
					1 => Kind::Spatial,
					2 => Kind::PriorErrors,
					3 => Kind::Mixed,
					_ => return Err(Error::Invalid),
				};
				let mut weights = [0; TAPS];
				for (weight, bytes) in weights.iter_mut().zip(take(source, 2 * TAPS)?.as_chunks::<2>().0) {
					*weight = i16::from_le_bytes(*bytes);
					if !(-640..=640).contains(weight) {
						return Err(Error::Invalid);
					}
				}
				*plane = Some(Fit { kind, weights });
			}
			if layout.0.iter().all(Option::is_none) {
				return Err(Error::Invalid);
			}
			Ok(layout)
		}
	}

	pub(crate) struct Reader {
		layout: Layout,
		errors: [Vec<i16>; 2],
		pub(crate) delta: Vec<i16>,
	}

	impl Reader {
		pub(crate) fn new(layout: Layout, pixels: usize) -> Result<Self> {
			let uses_prior_errors = |channel: usize| {
				layout.0[channel].is_some_and(|fit| matches!(fit.kind, Kind::PriorErrors | Kind::Mixed))
			};
			let mut errors = [Vec::new(), Vec::new()];
			if uses_prior_errors(1) || layout.0[2].is_some_and(|fit| matches!(fit.kind, Kind::Mixed)) {
				errors[0] = crate::filled(pixels, 0)?;
			}
			if uses_prior_errors(2) {
				errors[1] = crate::filled(pixels, 0)?;
			}
			let delta = if layout.0.iter().any(Option::is_some) { reserved(pixels)? } else { Vec::new() };
			Ok(Self { layout, errors, delta })
		}

		pub(crate) fn prepare(&mut self, rgb: &[[u8; 4]], width: usize, base: usize, channel: usize) {
			self.delta.clear();
			if let Some(fit) = self.layout.0.get(channel).copied().flatten() {
				self.delta.resize(rgb.len(), 0);
				let correction = Correction { rgb, errors: &self.errors, width, base, channel, fit };
				#[cfg(target_arch = "x86_64")]
				if simd::fill(&correction, &mut self.delta) {
					return;
				}
				correction.fill_scalar(0, &mut self.delta);
			}
		}

		pub(crate) fn plane_mut(&mut self, channel: usize) -> (&[i16], &mut [i16]) {
			let errors = self.errors.get_mut(channel).map_or(&mut [][..], Vec::as_mut_slice);
			(&self.delta, errors)
		}
	}

	pub(crate) struct Correction<'a> {
		pub(crate) rgb: &'a [[u8; 4]],
		pub(crate) errors: &'a [Vec<i16>; 2],
		pub(crate) width: usize,
		pub(crate) base: usize,
		pub(crate) channel: usize,
		pub(crate) fit: Fit,
	}

	impl Correction<'_> {
		pub(crate) fn fill_scalar(&self, start: usize, out: &mut [i16]) {
			let Self { rgb, errors, width, base, channel, fit } = *self;
			for (index, value) in (start..).zip(out) {
				let inputs = features(rgb, width, base, index, channel, fit.kind, |pixel, plane| {
					i32::from(errors[plane][pixel])
				});
				*value = fit.delta(inputs) as i16;
			}
		}
	}

	impl<'a> Guide<'a> {
		pub(crate) fn new(raw: &'a [u8], width: usize, color: Color, trial: &'a causal_context::Trial) -> Self {
			let rgb = raw.as_chunks::<4>().0;
			assert_eq!(rgb.len(), trial.tree_features.len() / 3);
			Self { rgb, trial, width, order: color.order }
		}

		#[inline]
		fn detail(&self, i: usize, c: usize) -> Sample {
			let word = self.trial.tree_features.as_chunks::<3>().0[i][c];
			let center = (word >> 45) as u8;
			let error = i16::from(self.rgb[i][self.order[c]]) - i16::from(center);
			let reversed = ((word >> 27) & 511) + ((word >> 36) & 511) < 512;
			Sample { center, error, reversed }
		}

		fn features(&self, i: usize, channel: usize, kind: Kind) -> [i32; TAPS] {
			features(self.rgb, self.width, self.order[0], i, channel, kind, |p, c| {
				i32::from(self.detail(p, c).error)
			})
		}

		fn correction(&self, at: usize, channel: usize, fit: Fit) -> i32 {
			let delta = fit.delta(self.features(at, channel, fit.kind));
			let center = i32::from(self.detail(at, channel).center);
			(center + delta).clamp(0, 255) - center
		}

		fn fit(&self, samples: usize, channel: usize, kind: Kind) -> Fit {
			let train = |prior: Option<Fit>| {
				let mut matrix = [[0.0; TAPS + 1]; TAPS];
				for sample in (0..samples).step_by(2) {
					let index = sample_position(sample, samples, self.rgb.len());
					let target = i32::from(self.detail(index, channel).error);
					let remaining = target - prior.map_or(0, |fit| self.correction(index, channel, fit));
					let weight = 1.0 / (4.0 + f64::from(remaining.abs()));
					let features = self.features(index, channel, kind).map(f64::from);
					for (j, row) in matrix.iter_mut().enumerate() {
						let scaled = features[j] * weight;
						for (term, value) in row[..TAPS].iter_mut().zip(features) {
							*term += scaled * value;
						}
						row[TAPS] += scaled * f64::from(target);
					}
				}
				Fit { kind, weights: fit_weights_with_prior(matrix, [0.0; TAPS]) }
			};
			train(Some(train(None)))
		}

		fn choose(&self, channel: usize, required: usize) -> Option<Fit> {
			let samples = self.rgb.len().min(4096);
			let price = |fit: Option<Fit>| {
				(1..samples)
					.step_by(2)
					.map(|sample| {
						let at = sample_position(sample, samples, self.rgb.len());
						let error = i32::from(self.detail(at, channel).error);
						let residual = error - fit.map_or(0, |f| self.correction(at, channel, f));
						u64::from(sample_price(1 + u32::from((residual as i8).unsigned_abs())))
					})
					.sum::<u64>()
			};
			let previous = price(None::<Fit>);
			let mut best = (previous, None);
			for kind in [Kind::Spatial, Kind::PriorErrors, Kind::Mixed] {
				let fitted = self.fit(samples, channel, kind);
				let cost = price(Some(fitted));
				if cost < best.0 {
					best = (cost, Some(fitted));
				}
			}
			let benefit = (previous - best.0) * self.rgb.len() as u64;
			let cost = required as u64 * (samples / 2) as u64 * (8 * 32);
			best.1.filter(|_| benefit > cost)
		}

		pub(crate) fn offer(
			&self,
			header: &[u8],
			events: &[u16],
			current: usize,
			layout: crate::native_pool::Layout,
		) -> Result<Option<Vec<u8>>> {
			let width = self.width;
			let required = self.rgb.len().div_ceil(160);
			let choices = [None, self.choose(1, required), self.choose(2, required)];
			let active = choices.iter().flatten().count();
			if active == 0 {
				return Ok(None);
			}
			let mut new_counts: [Histogram; 3 * CONTEXTS] = [[0; SYMBOLS]; 3 * CONTEXTS];
			let mut recoded = reserved(events.len())?;
			let mut ranks = reserved(events.len())?;
			let deltas = {
				let pixels = self.rgb.len();
				let mut reader = Reader::new(Layout(choices), pixels)?;
				for (c, plane) in reader.errors.iter_mut().enumerate() {
					for (i, target) in plane.iter_mut().enumerate() {
						*target = self.detail(i, c).error;
					}
				}
				let mut deltas = [Vec::new(), Vec::new(), Vec::new()];
				for c in [1, 2] {
					if choices[c].is_some() {
						reader.prepare(self.rgb, width, self.order[0], c);
						std::mem::swap(&mut reader.delta, &mut deltas[c]);
						if c == 1 && choices[2].is_some() {
							reader.delta = reserved(pixels)?;
						}
					}
				}
				deltas
			};
			for (index, &old) in events.iter().enumerate() {
				let channel = index % 3;
				let pixel = index / 3;
				let detail = self.detail(pixel, channel);
				let shift = {
					let center = i32::from(detail.center);
					let delta = i32::from(deltas[channel].get(pixel).copied().unwrap_or(0));
					(center + delta).clamp(0, 255) - center
				};
				let residual = (i32::from(detail.error) - shift) as u8;
				let event =
					(old & !511) | u16::from(if detail.reversed { residual.wrapping_neg() } else { residual });
				let new_center = (i32::from(detail.center) + shift) as u8;
				{
					let error = i32::from(detail.error) - shift;
					let left = i32::from(new_center);
					let right = 255 - left;
					let (error, left, right) =
						if detail.reversed { (-error, right, left) } else { (error, left, right) };
					ranks.push(crate::ranked_residual::rank(error, left, right));
				}
				debug_assert_eq!(new_center.wrapping_add(residual), detail.center.wrapping_add(detail.error as u8));
				let model = usize::from(old >> 9);
				new_counts[model][usize::from(event & 255)] += 1;
				recoded.push(event);
			}
			let extra = 3 + active * 2 * TAPS;
			let limit = current.saturating_sub(extra + active * required);
			let static_encoder = EventEncoder::new(header, &new_counts)?;
			let static_coded = if static_encoder.lower_bound() < limit {
				let coded = static_encoder.pack_rows(&recoded, width, 3, 0)?;
				(coded.len() < limit).then_some(coded)
			} else {
				None
			};
			let limit = static_coded.as_ref().map_or(limit, Vec::len);
			let pooled = self.trial.price_with_layout(header, &recoded, width, layout, limit)?;
			let chosen = pooled.or(static_coded);
			let chosen = crate::saturation::offer_rank(
				self.trial,
				header,
				events,
				&ranks,
				width,
				chosen.as_ref().map_or(limit, Vec::len),
				layout,
			)?
			.or(chosen);
			chosen.map(|packet| wrap(choices, packet, extra)).transpose()
		}
	}

	fn wrap(choices: [Option<Fit>; 3], packet: Vec<u8>, extra: usize) -> Result<Vec<u8>> {
		let mut body = reserved(packet.len() + extra)?;
		body.push(TAG);
		for fit in &choices[1..] {
			body.push(fit.map_or(0, |fit| fit.kind as u8));
			if let Some(fit) = fit {
				for weight in fit.weights {
					body.extend_from_slice(&weight.to_le_bytes());
				}
			}
		}
		body.extend_from_slice(&packet);
		Ok(body)
	}
}

pub(crate) mod feedback {
	use crate::{Result, reserved};

	pub(crate) const TILE: usize = 32;
	pub(crate) const TILE_LINK_TAG: u8 = 17;
	type LinkBook = [[i8; 4]; 2];

	#[derive(Clone, Copy)]
	pub(crate) struct LinkGrid<'a> {
		cells: &'a [u8],
		columns: usize,
		book: LinkBook,
	}

	impl LinkGrid<'_> {
		pub(crate) fn weights(self, x: usize, y: usize) -> [i8; 2] {
			let tile = (y / TILE) * self.columns + x / TILE;
			let label = self.cells[tile / 2] >> ((tile & 1) * 4);
			[self.book[0][usize::from(label & 3)], self.book[1][usize::from((label >> 2) & 3)]]
		}
	}

	impl<'a> LinkGrid<'a> {
		pub(crate) fn read(source: &mut &'a [u8], width: usize, pixels: usize) -> Result<Self> {
			use crate::{Error, take};
			if width == 0 || pixels == 0 || !pixels.is_multiple_of(width) {
				return Err(Error::Invalid);
			}
			let columns = width.div_ceil(TILE);
			let tiles = columns.checked_mul((pixels / width).div_ceil(TILE)).ok_or(Error::Limit)?;
			let bytes = take(source, 8)?;
			let book = std::array::from_fn(|c| std::array::from_fn(|i| bytes[4 * c + i] as i8));
			if book
				.iter()
				.any(|plane| plane[0] != 0 || plane.iter().any(|&weight| !(-48..=48).contains(&weight)))
			{
				return Err(Error::Invalid);
			}
			let cells = take(source, tiles.div_ceil(2))?;
			if tiles & 1 != 0 && cells[cells.len() - 1] & 240 != 0 {
				return Err(Error::Invalid);
			}
			Ok(Self { cells, columns, book })
		}

		#[cfg(target_arch = "x86_64")]
		pub(crate) fn packed_weights(self, x: usize, y: usize, base: crate::chroma::Links) -> i32 {
			let [first, second] = self.weights(x, y).map(i32::from);
			let first = first + i32::from(base.0[0]);
			let second = second + i32::from(base.0[1]);
			i32::from(first as u16) | (second << 16)
		}
	}

	pub(crate) fn fit_link_book(moments: &[[[f64; 2]; 2]]) -> Result<(LinkBook, Vec<[u8; 2]>)> {
		let nearest = |ideal: f64, palette: &[i8; 4]| {
			(0..4)
				.min_by(|&a, &b| {
					(ideal - f64::from(palette[a])).abs().total_cmp(&(ideal - f64::from(palette[b])).abs())
				})
				.expect("four link coefficients")
		};
		let mut book = [[0i8; 4]; 2];
		let mut sorted = reserved(moments.len())?;
		for (c, palette) in book.iter_mut().enumerate() {
			sorted.clear();
			sorted.extend(
				moments
					.iter()
					.map(|tile| {
						let [xx, xy] = tile[c];
						(64.0 * xy / xx).round().clamp(-48.0, 48.0) as i8
					})
					.filter(|&weight| weight != 0),
			);
			sorted.sort_unstable();
			if !sorted.is_empty() {
				for (i, value) in palette[1..].iter_mut().enumerate() {
					*value = sorted[(2 * i + 1) * sorted.len() / 6];
				}
			}
			for _ in 0..4 {
				let mut mass = [0.0; 4];
				let mut sum = [0.0; 4];
				for tile in moments {
					let [xx, xy] = tile[c];
					let ideal = 64.0 * xy / xx;
					let nearest = nearest(ideal, palette);
					mass[nearest] += xx;
					sum[nearest] += 64.0 * xy;
				}
				for i in 1..4 {
					if mass[i] > 0.0 {
						palette[i] = (sum[i] / mass[i]).round().clamp(-48.0, 48.0) as i8;
					}
				}
			}
		}
		let mut map = reserved(moments.len())?;
		map.extend(moments.iter().map(|tile| {
			std::array::from_fn(|c| {
				let [xx, xy] = tile[c];
				nearest(64.0 * xy / xx, &book[c]) as u8
			})
		}));
		Ok((book, map))
	}

	fn pack_links(map: &[[u8; 2]]) -> Result<Vec<u8>> {
		let mut cells = reserved(map.len().div_ceil(2))?;
		cells.extend(map.chunks(2).map(|labels| {
			let [a, b] = labels[0];
			let [c, d] = labels.get(1).copied().unwrap_or([0, 0]);
			a | (b << 2) | (c << 4) | (d << 6)
		}));
		Ok(cells)
	}

	impl LinkGrid<'_> {
		pub(crate) fn header_bytes(self) -> usize {
			9 + self.cells.len()
		}

		pub(crate) fn wrap(self, packet: Vec<u8>) -> Result<Vec<u8>> {
			let mut band = reserved(self.header_bytes() + packet.len())?;
			band.push(TILE_LINK_TAG);
			band.extend(self.book.into_iter().flatten().map(|weight| weight as u8));
			band.extend_from_slice(self.cells);
			band.extend_from_slice(&packet);
			Ok(band)
		}
	}

	pub(crate) struct LocalLinks {
		cells: Vec<u8>,
		columns: usize,
		book: LinkBook,
	}

	impl LocalLinks {
		pub(crate) fn grid(&self) -> LinkGrid<'_> {
			LinkGrid { cells: &self.cells, columns: self.columns, book: self.book }
		}
	}

	pub(crate) fn local_links(columns: usize, book: LinkBook, labels: &[[u8; 2]]) -> Result<LocalLinks> {
		Ok(LocalLinks { cells: pack_links(labels)?, columns, book })
	}
}

pub(crate) mod encoder_scan {
	use crate::{Color, FIT_SCALE, Fits, MASKS, PREDICTION_TAPS, Result, causal_context, chroma, filled};

	const PADDING: usize = 3;

	fn apply_carry(record: &mut i32, sum: i32) -> i32 {
		let v = ((*record >> 16) & 63) + sum;
		let class = (v >> 4) & 3;
		let step = ((*record >> 22) & 3) - 1;
		*record = (*record & 0x3fff) | (class << 14) | ((class + step).clamp(0, 3) << 30);
		v >> 6
	}

	pub(crate) struct Settings<'a> {
		pub(crate) weights: &'a Fits,
		pub(crate) color: Color,
		pub(crate) links: chroma::Links,
		pub(crate) local_links: Option<crate::feedback::LinkGrid<'a>>,
		pub(crate) strips: Option<crate::fitted_regimes::strips::Map<'a>>,
	}

	pub(crate) fn fitted_rgb(
		raw: &[u8],
		width: usize,
		settings: Settings<'_>,
		plain: &mut Vec<u16>,
		ranks: Option<&mut Vec<u16>>,
		trial: Option<&mut causal_context::Trial>,
	) -> Result<()> {
		let Settings { weights, color, strips, .. } = settings;
		let stride = width + PADDING + 1;
		const BANKS: usize = 3;
		let mut samples =
			[filled(BANKS * stride, 0)?, filled(BANKS * stride, 255)?, filled(BANKS * stride, 255)?];
		let mut events = row_events::RowEvents::new(width, plain, ranks, trial)?;
		let weights: [_; 3] = std::array::from_fn(|c| color.prediction_taps(c, weights[c]));
		let adapted = strips.map(|map| {
			(
				map,
				std::array::from_fn::<_, 3, _>(|plane| {
					[0, 1].map(|class| map.weights(plane, class, weights[plane]))
				}),
			)
		});
		let mut bank = std::array::from_fn::<_, BANKS, _>(|i| i * stride);
		for (y, row) in raw.as_chunks::<4>().0.chunks_exact(width).enumerate() {
			let [old, up, now] = bank;
			let [g, a, b] = samples.each_mut().map(|plane| &mut plane[now..][..stride]);
			for (x, rgba) in row.iter().enumerate() {
				let [luma, first, second, _] = color.apply(*rgba).map(i32::from);
				g[x + PADDING] = luma;
				a[x + PADDING] = first;
				b[x + PADDING] = second;
			}
			for plane in [g, a, b] {
				plane[width + PADDING] = plane[width + PADDING - 1];
			}
			for c in 0..3 {
				let p = &samples[c];
				let t = [
					&p[now + PADDING - 1..][..width],
					&p[up + PADDING..][..width],
					&p[up + PADDING - 1..][..width],
					&p[up + PADDING + 1..][..width],
					&p[old + PADDING..][..width],
					&p[now + PADDING - 2..][..width],
					&p[up + PADDING - 2..][..width],
					&p[now..][..width],
					&p[old + PADDING - 1..][..width],
				];
				let plane = adapted.as_ref().map_or(&weights[c], |(map, banks)| &banks[c][map.label(y, c)]);
				predict(t, plane, &mut events.centers[c], &mut events.records[c], &color, c);
			}
			events.collect(row, y, &settings, &samples, bank);
			bank.rotate_left(1);
		}
		Ok(())
	}

	fn predict(
		taps: [&[i32]; PREDICTION_TAPS],
		weights: &[[i32; PREDICTION_TAPS]; 3],
		predictions: &mut [i32],
		activity: &mut [i32],
		color: &Color,
		c: usize,
	) {
		#[cfg(target_arch = "x86_64")]
		let done = crate::wavefront::forward::predict(taps, weights, predictions, activity, color, c);
		#[cfg(not(target_arch = "x86_64"))]
		let done = 0;
		if done == predictions.len() {
			return;
		}
		let clamp = i32::from(MASKS[c]);
		let slope = color.slope[c];
		let regime = color.regimes[c];
		let envelope = color.envelope[c];
		let blended = regime.blend().then(|| crate::fitted_regimes::blend_taps(*weights));
		for x in done..predictions.len() {
			let samples = taps.map(|tap| tap[x]);
			let [west, north, corner, ..] = samples;
			let h = north.abs_diff(corner) as u16;
			let v = west.abs_diff(corner) as u16;
			let dx = h + west.abs_diff(samples[5]) as u16;
			let dy = v + north.abs_diff(samples[4]) as u16;
			let texture = h.max(v) + north.abs_diff(samples[3]) as u16 + dx.min(dy);
			if let Some(blended) = &blended {
				let index = regime.blend_index(samples.map(|v| v as u16), h, v);
				let dot = samples.into_iter().zip(blended[index]).map(|(a, b)| a * b).sum::<i32>();
				let dot = dot + crate::slope_dot(samples, slope, 10);
				let predicted = (dot + 512) >> 10;
				let predicted = envelope.center(predicted, west, north, samples[3]);
				predictions[x] = predicted.clamp(0, clamp);
				activity[x] = crate::fraction_activity(dot, 10, predicted, west, north, corner, texture);
				continue;
			}
			let group = regime.index(west as u16, north as u16, corner as u16, h, v);
			let dot = samples.into_iter().zip(weights[group]).map(|(a, b)| a * b).sum::<i32>();
			let dot = dot + crate::slope_dot(samples, slope, 8);
			let predicted = (dot + FIT_SCALE / 2) >> 8;
			let predicted = envelope.center(predicted, west, north, samples[3]);
			predictions[x] = predicted.clamp(0, clamp);
			activity[x] = crate::fraction_activity(dot, 8, predicted, west, north, corner, texture);
		}
	}

	mod row_events {
		use super::{PADDING, Settings};
		use crate::{CONTEXTS, Result, causal_context, chroma, filled};

		pub(super) struct RowEvents<'a> {
			pub(super) centers: [Vec<i32>; 3],
			pub(super) records: [Vec<i32>; 3],
			previous: [Vec<i32>; 3],
			current: [Vec<i32>; 3],
			plain: &'a mut Vec<u16>,
			ranks: Option<&'a mut Vec<u16>>,
			trial: Option<&'a mut causal_context::Trial>,
		}

		impl<'a> RowEvents<'a> {
			pub(super) fn new(
				width: usize,
				plain: &'a mut Vec<u16>,
				ranks: Option<&'a mut Vec<u16>>,
				trial: Option<&'a mut causal_context::Trial>,
			) -> Result<Self> {
				let planes = |n| -> Result<_> { Ok([filled(n, 0)?, filled(n, 0)?, filled(n, 0)?]) };
				Ok(Self {
					centers: planes(width)?,
					records: planes(width)?,
					previous: planes(width + 1)?,
					current: planes(width + 1)?,
					plain,
					ranks,
					trial,
				})
			}

			pub(super) fn collect(
				&mut self,
				row: &[[u8; 4]],
				y: usize,
				settings: &Settings<'_>,
				samples: &[Vec<i32>; 3],
				[_, up, now]: [usize; 3],
			) {
				let Self { centers, records, plain, ranks, trial, .. } = self;
				let width = row.len();
				let order = settings.color.order;
				let linked = settings.links.enabled() || settings.color.cue != 0;
				let planes = samples.each_ref().map(|p| &p[now + PADDING..][..width]);
				let mut prepare_range = |start: usize, end: usize, weights: [i8; 2]| {
					let input = &row[start..end];
					let colors = planes.map(|plane| &plane[start..end]);
					let centers = centers.each_mut().map(|plane| &mut plane[start..end]);
					let phases = records.each_mut().map(|plane| &mut plane[start..end]);
					let errors = self.current.each_mut().map(|plane| &mut plane[start + 1..end + 1]);
					if linked || weights != [0; 2] {
						prepare::<true>(input, settings, weights, colors, centers, errors, phases);
					} else {
						prepare::<false>(input, settings, weights, colors, centers, errors, phases);
					}
				};
				if let Some(grid) = settings.local_links {
					use crate::feedback::TILE;
					for x in (0..width).step_by(TILE) {
						prepare_range(x, (x + TILE).min(width), grid.weights(x, y));
					}
				} else {
					prepare_range(0, width, [0; 2]);
				}
				for c in 0..3 {
					let errors = &self.current[c];
					let north = &self.previous[c][1..];
					let phase = (c * CONTEXTS) as u16;
					if ranks.is_some() {
						classify::<true>(&mut records[c], &centers[c], errors, north, phase);
					} else {
						classify::<false>(&mut records[c], &centers[c], errors, north, phase);
					}
				}
				for (x, rgba) in row.iter().enumerate() {
					for c in 0..3 {
						let record = records[c][x];
						let event = record as u16 & 0x3fff;
						plain.push(event);
						if let Some(ranks) = ranks.as_mut() {
							ranks.push((record >> 16) as u16 & 0x3fff);
						}
						if let Some(trial) = trial.as_mut() {
							let left_error = self.current[c][x];
							let top_error = self.previous[c][x + 1];
							let center = centers[c][x];
							trial.observe(causal_context::Observation {
								fractions: [(record as usize >> 14) & 3, (record as usize >> 30) & 3],
								model: usize::from(event >> 9),
								colors: [
									samples[c][now + PADDING - 1 + x],
									samples[c][up + PADDING + x],
									samples[c][up + PADDING - 1 + x],
								],
								center,
								brightness: if c == 0 { center } else { planes[0][x] },
								errors: [left_error, top_error],
								prior_channel_error: if c == 0 { 0 } else { self.current[c - 1][x + 1] },
								#[cfg(test)]
								error: self.current[c][x + 1] as i16,
								#[cfg(test)]
								reversed: left_error + top_error < 0,
								endpoint: u16::from(rgba[order[c]] == 0) + 2 * u16::from(rgba[order[c]] == 255),
							});
						}
					}
				}
				std::mem::swap(&mut self.previous, &mut self.current);
			}
		}

		fn prepare<const LINKED: bool>(
			row: &[[u8; 4]],
			settings: &Settings<'_>,
			[a_weight, b_weight]: [i8; 2],
			[luma, first, second]: [&[i32]; 3],
			[green, a, b]: [&mut [i32]; 3],
			[eg, ea, eb]: [&mut [i32]; 3],
			[_, ra, rb]: [&mut [i32]; 3],
		) {
			let links = settings.links;
			let cues = [settings.color.cue_weights(1), settings.color.cue_weights(2)];
			let [luma_shift, first_shift, second_shift, _] = settings.color.order.map(|plane| plane * 8);
			for (x, rgba) in row.iter().enumerate() {
				let native = u32::from_le_bytes(*rgba);
				let gv = ((native >> luma_shift) & 255) as i32;
				let av = ((native >> first_shift) & 255) as i32;
				let bv = ((native >> second_shift) & 255) as i32;
				let g_center = (green[x] - (luma[x] - gv)).clamp(0, 255);
				let mut a_center = (a[x] - (first[x] - av)).clamp(0, 255);
				let mut b_center = (b[x] - (second[x] - bv)).clamp(0, 255);
				let g_error = gv - g_center;
				if LINKED {
					let green = chroma::byte_error(g_error);
					let opponent = chroma::byte_error(av - a_center);
					ra[x] += chroma::activity(cues[0], green, opponent);
					rb[x] += chroma::activity(cues[1], green, opponent);
					let first = super::apply_carry(&mut ra[x], links.first_sum(green, a_weight));
					let second = super::apply_carry(&mut rb[x], links.second_sum(green, opponent, b_weight));
					a_center = (a_center + first).clamp(0, 255);
					b_center = (b_center + second).clamp(0, 255);
				}
				green[x] = g_center;
				a[x] = a_center;
				b[x] = b_center;
				eg[x] = g_error;
				ea[x] = av - a_center;
				eb[x] = bv - b_center;
			}
		}

		fn classify<const RANKED: bool>(
			records: &mut [i32],
			centers: &[i32],
			errors: &[i32],
			north: &[i32],
			phase: u16,
		) {
			let mut lag_sum = 0;
			for (((record, &center), (&left, &current)), &top) in
				records.iter_mut().zip(centers).zip(errors.iter().zip(&errors[1..])).zip(north)
			{
				let neighbors = left.abs() + top.abs();
				let history = crate::recent(&mut lag_sum, neighbors);
				let spread = (*record & 0x3fff) + neighbors;
				let spread = spread + history.min(2 * spread + 1);
				let bucket = (((spread.min(128) as f32).to_bits() >> 23) - 127) as u16;
				let context = (phase + bucket) << 9;
				let reversed = left + top < 0;
				let delta = if reversed { -current } else { current };
				let fractions = (*record ^ -i32::from(reversed)) & (0xc000_c000u32 as i32);
				*record = fractions | i32::from(context | u16::from(delta as u8));
				if RANKED {
					let rank = crate::ranked_residual::rank(delta, center, 255 - center);
					*record |= i32::from(context | rank) << 16;
				}
			}
		}
	}
}

pub(crate) mod saturation {
	use crate::{
		EventEncoder, Histogram, Result, SYMBOLS, causal_context::Trial, filled, native_pool::Layout, reserved,
	};

	pub(crate) const TAG: u8 = 8;
	pub(crate) const DIRECT_RANK_TAG: u8 = 10;

	fn choose_residual_packet(
		header: &[u8],
		limit: usize,
		layout: Layout,
		variants: &[(Option<u8>, &[Histogram])],
		mut pack: impl FnMut(EventEncoder, usize, usize, &[Histogram]) -> Result<Vec<u8>>,
	) -> Result<Option<Vec<u8>>> {
		let mut choices = reserved(variants.len())?;
		let mut prefix = reserved(1 + Layout::MAX_BYTES + header.len())?;
		prefix.push(0);
		layout.write(&mut prefix);
		let offset = prefix.len();
		prefix.extend_from_slice(header);
		for (variant, &(tag, counts)) in variants.iter().enumerate() {
			if counts.is_empty() {
				continue;
			}
			prefix[0] = tag.unwrap_or_default();
			let skip = usize::from(tag.is_none());
			let encoder = EventEncoder::new(&prefix[skip..], counts)?;
			if encoder.row_size_lower_bound() < limit {
				choices.push((variant, offset - skip, encoder));
			}
		}
		choices.sort_unstable_by_key(|(variant, _, encoder)| (encoder.row_size_estimate(), *variant));
		for (variant, offset, encoder) in choices {
			let packet = pack(encoder, offset, variant, variants[variant].1)?;
			if packet.len() < limit {
				return Ok(Some(packet));
			}
		}
		Ok(None)
	}

	pub(crate) fn offer_rank(
		trial: &Trial,
		header: &[u8],
		events: &[u16],
		ranks: &[u16],
		width: usize,
		maximum: usize,
		layout: Layout,
	) -> Result<Option<Vec<u8>>> {
		let mut counts = filled(layout.count(), [0; SYMBOLS])?;
		let mut endpoints = filled(if trial.has_endpoints { counts.len() } else { 0 }, [0; SYMBOLS])?;
		let mut codes = reserved(events.len())?;
		for (i, (&event, &rank)) in events.iter().zip(ranks).enumerate() {
			let context = trial.table_for(i, event, layout);
			let base = (context as u16) << 9;
			let rank = rank & 255;
			let mut with_endpoint = rank;
			if !endpoints.is_empty() {
				let endpoint = trial.endpoint_symbol(i, event);
				if endpoint >= 256 {
					with_endpoint = endpoint;
				}
				endpoints[context][usize::from(with_endpoint)] += 1;
			}
			counts[context][usize::from(rank)] += 1;
			codes.push([base | rank, base | with_endpoint]);
		}
		let tag = Some(DIRECT_RANK_TAG);
		choose_residual_packet(
			header,
			maximum,
			layout,
			&[(tag, &counts), (tag, &endpoints)],
			|encoder, offset, variant, _| {
				encoder.pack_generated_rows(codes.len(), width, offset, |y, channel, row| {
					let start = y * width * 3 + channel;
					for (dest, pair) in row.iter_mut().zip(codes[start..].iter().step_by(3)) {
						*dest = pair[variant];
					}
				})
			},
		)
	}

	pub(crate) struct PreparedRaster {
		pub(crate) codes: Vec<u16>,
		pub(crate) anchored_counts: Vec<Histogram>,
	}

	pub(crate) fn offer_with_plain(
		trial: &Trial,
		header: &[u8],
		events: &[u16],
		ranks: &[u16],
		width: usize,
		limit: usize,
		layout: Layout,
	) -> Result<(Option<Vec<u8>>, PreparedRaster)> {
		let n = layout.count();
		let extra = if trial.has_endpoints { n } else { 0 };
		let mut plain = filled(n, [0; SYMBOLS])?;
		let mut tagged = filled(extra, [0; SYMBOLS])?;
		let mut ranked = filled(n, [0; SYMBOLS])?;
		let mut anchored = filled(extra, [0; SYMBOLS])?;
		let mut codes = reserved(events.len())?;
		for (i, (&event, &rank)) in events.iter().zip(ranks).enumerate() {
			let table = trial.table_for(i, event, layout);
			let endpoint = trial.endpoint_symbol(i, event);
			let raw = usize::from(event & 255);
			let rank = rank & 255;
			plain[table][raw] += 1;
			ranked[table][usize::from(rank)] += 1;
			let symbol = if endpoint >= 256 {
				tagged[table][raw] += 1;
				tagged[table][usize::from(endpoint)] += 1;
				anchored[table][usize::from(rank)] += 1;
				endpoint
			} else {
				rank
			};
			codes.push((table as u16) << 9 | symbol);
		}
		for table in 0..extra {
			for i in 0..256 {
				tagged[table][i] = plain[table][i] - tagged[table][i];
				anchored[table][i] = ranked[table][i] - anchored[table][i];
			}
			anchored[table][256..258].copy_from_slice(&tagged[table][256..258]);
		}
		let variants: [(Option<u8>, &[Histogram]); 4] = [
			(None, &plain),
			(Some(TAG), &tagged),
			(Some(DIRECT_RANK_TAG), &ranked),
			(Some(DIRECT_RANK_TAG), &anchored),
		];
		let generate = |variant: usize, y: usize, c: usize, output: &mut [u16]| {
			let start = y * width * 3;
			let end = start + width * 3;
			let base = codes[start..end].as_chunks::<3>().0.iter().map(|code| code[c]);
			if variant == 3 {
				for (slot, code) in output.iter_mut().zip(base) {
					*slot = code;
				}
			} else {
				let source = if variant == 2 { ranks } else { events };
				let tokens = source[start..end].as_chunks::<3>().0;
				for ((slot, code), token) in output.iter_mut().zip(base).zip(tokens) {
					*slot = if variant == 1 && code & 511 >= 256 {
						code
					} else {
						(code & !511) | (token[c] & 255)
					};
				}
			}
		};
		let pack = |encoder, offset, variant, histograms: &[Histogram]| {
			crate::bank::pack(
				encoder,
				offset + header.len(),
				histograms,
				events.len(),
				width,
				offset,
				&mut |y, c, row| generate(variant, y, c, row),
			)
		};
		let packet = choose_residual_packet(header, limit, layout, &variants, pack)?;
		let anchored_counts = if extra == 0 { ranked } else { anchored };
		Ok((packet, PreparedRaster { codes, anchored_counts }))
	}
}
