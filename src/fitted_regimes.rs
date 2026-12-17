use crate::{
	COLOR_LAYOUT, Color, Error, FIT_PIXELS, Fits, Links, PREDICTION_TAPS, Result, SOLID_ALPHA, TAPS, byte,
	direction, fit_samples_by, linear_taps, put_small, ranked_residual, reserved, sample_price, small,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Regime {
	Orientation,
	Activity(u16, u16),
	Polarity,
	Balanced(u16),
	Gradient,
	Curvature,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Envelope {
	#[default]
	Off = 0,
	Hard = 1,
	Half = 2,
}

impl Envelope {
	pub(crate) fn center(self, predicted: i32, west: i32, north: i32, east: i32) -> i32 {
		match self {
			Self::Off => predicted,
			Self::Hard | Self::Half => {
				let limited = predicted.clamp(west.min(north).min(east), west.max(north).max(east));
				if self == Self::Hard { limited } else { (predicted + limited + 1) >> 1 }
			},
		}
	}
}

impl Regime {
	pub(crate) fn index(self, west: u16, north: u16, corner: u16, h: u16, v: u16) -> usize {
		match self {
			Self::Orientation => direction(h, v),
			Self::Activity(lo, hi) => usize::from(h.max(v) > lo) + usize::from(h.max(v) > hi),
			Self::Polarity => usize::from(west.min(north) > corner) + 2 * usize::from(west.max(north) < corner),
			Self::Balanced(threshold) => {
				if h.max(v) <= threshold {
					0
				} else {
					1 + usize::from(h <= v)
				}
			},
			Self::Gradient | Self::Curvature => unreachable!(),
		}
	}

	pub(crate) fn blend(self) -> bool {
		matches!(self, Self::Gradient | Self::Curvature)
	}

	pub(crate) fn blend_index<const N: usize>(self, taps: [u16; N], mut h: u16, mut v: u16) -> usize {
		if self == Self::Curvature {
			h += taps[0].abs_diff(taps[5]);
			v += taps[1].abs_diff(taps[4]);
		}
		let weak = h.min(v);
		let strong = h.max(v);
		let amount = usize::from(strong > weak + 2)
			+ usize::from(strong > 2 * weak + 2)
			+ usize::from(strong > 4 * weak + 2);
		amount + 4 * usize::from(v > h)
	}
}

const BLEND_AMOUNT: [i32; 4] = [0, 1, 2, 4];

pub(crate) fn blend_taps(weights: [[i32; PREDICTION_TAPS]; 3]) -> [[i32; PREDICTION_TAPS]; 8] {
	std::array::from_fn(|index| {
		let direction = 1 + index / 4;
		let amount = BLEND_AMOUNT[index % 4];
		std::array::from_fn(|tap| (4 - amount) * weights[0][tap] + amount * weights[direction][tap])
	})
}

const WEST3: u8 = 65;
const STRIPS: u8 = 66;
const CURVES: u8 = 67;
const CURVES_WITH_KNOTS: u8 = 68;
const ABOVE_LEFT: u8 = 69;
const ENVELOPE: u8 = 71;
const SLOPE: u8 = 72;
const CUE: u8 = 73;

fn read_tap(source: &mut &[u8], tap: &mut [[i16; 3]; 3]) -> Result<u8> {
	for weight in tap.iter_mut().flatten() {
		let code = small(source)?;
		*weight = ((code >> 1) as i16) ^ -((code & 1) as i16);
		if !(-640..=640).contains(weight) {
			return Err(Error::Invalid);
		}
	}
	if *tap == [[0; 3]; 3] {
		return Err(Error::Invalid);
	}
	byte(source)
}

pub(crate) fn read(source: &mut &[u8], color: &mut Color) -> Result<()> {
	let Color { cue, slope, west3, above_left, envelope, strips, curves, .. } = color;
	let kinds = byte(source)?;
	let kinds = if kinds == STRIPS {
		*strips = true;
		byte(source)?
	} else {
		kinds
	};
	let custom_knots = kinds == CURVES_WITH_KNOTS;
	let kinds = if kinds == CURVES || custom_knots {
		for curve in curves.iter_mut() {
			let knots = if custom_knots { [byte(source)?, byte(source)?] } else { curves::KNEES };
			*curve = curves::Curve::read(source, knots)?;
		}
		if *curves == [curves::Curve::IDENTITY; 2] {
			return Err(Error::Invalid);
		}
		byte(source)?
	} else {
		kinds
	};
	let (kinds, extended) = if kinds == WEST3 { (read_tap(source, west3)?, true) } else { (kinds, false) };
	let (kinds, extended) =
		if kinds == ABOVE_LEFT { (read_tap(source, above_left)?, true) } else { (kinds, extended) };
	let (kinds, extended) = if kinds == ENVELOPE {
		let packed = byte(source)?;
		if !(1..64).contains(&packed) {
			return Err(Error::Invalid);
		}
		for (i, mode) in envelope.iter_mut().enumerate() {
			*mode = match (packed >> (2 * i)) & 3 {
				0 => Envelope::Off,
				1 => Envelope::Hard,
				2 => Envelope::Half,
				_ => return Err(Error::Invalid),
			};
		}
		(byte(source)?, true)
	} else {
		(kinds, extended)
	};
	let (kinds, extended) = if kinds == SLOPE {
		for w in slope.iter_mut().flatten() {
			*w = byte(source)? as i8;
		}
		if *slope == [[0; 2]; 3] {
			return Err(Error::Invalid);
		}
		(byte(source)?, true)
	} else {
		(kinds, extended)
	};
	let (kinds, extended) = if kinds == CUE {
		*cue = byte(source)?;
		if *cue == 0 || usize::from(*cue >> 2) >= crate::chroma::CUES.len() {
			return Err(Error::Invalid);
		}
		(byte(source)?, true)
	} else {
		(kinds, extended)
	};
	let extended = extended || *strips;
	let extended = extended || *curves != [curves::Curve::IDENTITY; 2];
	let (bits, width) = match kinds {
		0 if extended => (0, 2),
		1..=63 => (u16::from(kinds), 2),
		64 => {
			let bits = u16::from_le_bytes([byte(source)?, byte(source)?]);
			if bits >= 512 || !(0..3).any(|plane| (4..=5).contains(&((bits >> (3 * plane)) & 7))) {
				return Err(Error::Invalid);
			}
			(bits, 3)
		},
		_ => return Err(Error::Invalid),
	};
	let mut regimes = [Regime::Orientation; 3];
	for (plane, regime) in regimes.iter_mut().enumerate() {
		*regime = match (bits >> (width * plane)) & ((1 << width) - 1) {
			0 => Regime::Orientation,
			1 => {
				let lo = small(source)?;
				let hi = small(source)?;
				if lo > hi || hi > 510 {
					return Err(Error::Invalid);
				}
				Regime::Activity(lo, hi)
			},
			2 => Regime::Polarity,
			3 => {
				let threshold = small(source)?;
				if threshold > 510 {
					return Err(Error::Invalid);
				}
				Regime::Balanced(threshold)
			},
			4 => Regime::Gradient,
			5 => Regime::Curvature,
			_ => return Err(Error::Invalid),
		};
	}
	color.regimes = regimes;
	Ok(())
}

fn write(regimes: [Regime; 3], out: &mut Vec<u8>) {
	let width = if regimes.iter().any(|r| r.blend()) { 3 } else { 2 };
	let kinds = regimes.into_iter().enumerate().fold(0, |kinds, (plane, regime)| {
		let id = match regime {
			Regime::Orientation => 0,
			Regime::Activity(..) => 1,
			Regime::Polarity => 2,
			Regime::Balanced(..) => 3,
			Regime::Gradient => 4,
			Regime::Curvature => 5,
		};
		kinds | id << (width * plane)
	});
	if width == 2 {
		out.push(kinds as u8);
	} else {
		out.push(64);
		out.extend_from_slice(&u16::to_le_bytes(kinds));
	}
	for regime in regimes {
		match regime {
			Regime::Activity(lo, hi) => {
				put_small(out, lo);
				put_small(out, hi);
			},
			Regime::Balanced(t) => put_small(out, t),
			_ => {},
		}
	}
}

const SAMPLE_COUNT: usize = 2048;

fn position(width: usize, height: usize, i: usize, fold: usize) -> (usize, usize) {
	let columns = width - 3;
	let interior = (height - 2) * columns;
	let cell = ((4 * i + fold) as u64 * interior as u64 / (4 * SAMPLE_COUNT) as u64) as usize;
	(2 + cell % columns, 2 + cell / columns)
}

struct Sample {
	taps: [u16; TAPS + 1],
	west3: u16,
	above_left: u16,
	strip: usize,
	value: u16,
	lower: u16,
	noise: u16,
}

impl Sample {
	fn activity(&self) -> u16 {
		let [w, n, nw, ..] = self.taps;
		w.abs_diff(nw).max(n.abs_diff(nw))
	}

	fn dot(
		&self,
		regime: Regime,
		weights: &[[i32; PREDICTION_TAPS]; 3],
		blended: &[[i32; PREDICTION_TAPS]; 8],
	) -> (i32, u32) {
		let [w, n, nw, ..] = self.taps;
		let h = n.abs_diff(nw);
		let v = w.abs_diff(nw);
		let (coefficients, shift) = if regime.blend() {
			(&blended[regime.blend_index(self.taps, h, v)], 10)
		} else {
			(&weights[regime.index(w, n, nw, h, v)], 8)
		};
		let dot: i32 = self.taps.into_iter().zip(coefficients).map(|(x, w)| i32::from(x) * w).sum();
		let dot = dot + i32::from(self.west3) * coefficients[7];
		let dot = dot + i32::from(self.above_left) * coefficients[8];
		(dot, shift)
	}

	fn center(&self, dot: i32, shift: u32) -> i32 {
		let lower = i32::from(self.lower);
		((dot + (1 << (shift - 1))) >> shift).clamp(lower, lower + 255)
	}

	fn enveloped_center(&self, raw: i32, envelope: Envelope) -> i32 {
		let [w, n, _, ne, ..] = self.taps.map(i32::from);
		let low = i32::from(self.lower);
		envelope.center(raw, w, n, ne).clamp(low, low + 255)
	}

	fn symbol(&self, center: i32) -> (usize, usize) {
		let lower = i32::from(self.lower);
		let rank = ranked_residual::rank(i32::from(self.value) - center, center - lower, lower + 255 - center);
		(activity_context(u32::from(self.activity())), usize::from(rank))
	}
}

fn activity_context(activity: u32) -> usize {
	usize::from(activity > 2) + usize::from(activity > 8) + usize::from(activity > 32)
}

fn sample_at(raw: &[[u8; 4]], width: usize, color: Color, x: usize, y: usize) -> [Sample; 3] {
	let read = |i| color.apply(raw[i]);
	let at = y * width + x;
	let value = read(at);
	let taps =
		[at - 1, at - width, at - width - 1, at - width + 1, at - 2 * width, at - 2, at - width - 2].map(read);
	let west3 = if x < 3 { [0, 255, 255, 255] } else { read(at - 3) };
	let above_left = read(at - 2 * width - 1);
	let mut row = std::array::from_fn(|plane| Sample {
		taps: taps.map(|t| t[plane]),
		west3: west3[plane],
		above_left: above_left[plane],
		strip: y / strips::ROWS,
		value: value[plane],
		lower: color.lower(plane, value),
		noise: 0,
	});
	for p in &mut row {
		p.noise = conditional::noise(p);
	}
	row
}

fn price(
	samples: &[[Sample; 3]],
	plane: usize,
	regime: Regime,
	weights: [[i32; PREDICTION_TAPS]; 3],
	pixels: usize,
) -> u64 {
	let blended = blend_taps(weights);
	let mut cost = 0u64;
	for row in &samples[SAMPLE_COUNT..] {
		let p = &row[plane];
		let (dot, shift) = p.dot(regime, &weights, &blended);
		let lo = i32::from(p.lower) << 6;
		let predicted = (dot >> (shift - 6)).clamp(lo, lo + (255 << 6));
		let error = (i32::from(p.value) << 6) - predicted;
		let scale = (i32::from(p.noise) * 16 + 1) / 3;
		let loss = (scale * scale + error * error) as f32;
		cost += u64::from((loss.to_bits() - 1.0f32.to_bits()) >> 18);
	}
	cost * pixels as u64 / SAMPLE_COUNT as u64
}

fn price_by<T>(samples: &[T], pixels: usize, code: impl Fn(&T) -> (usize, usize)) -> u64 {
	price_with_alphabet::<256, _>(samples, pixels, code)
}

fn price_with_alphabet<const N: usize, T>(
	samples: &[T],
	pixels: usize,
	code: impl Fn(&T) -> (usize, usize),
) -> u64 {
	price_with_contexts::<N, 4, _>(samples, pixels, code)
}

fn price_with_contexts<const N: usize, const C: usize, T>(
	samples: &[T],
	pixels: usize,
	code: impl Fn(&T) -> (usize, usize),
) -> u64 {
	let mut counts = [[0u32; N]; C];
	let mut totals = [0u32; C];
	for sample in &samples[..SAMPLE_COUNT] {
		let (context, symbol) = code(sample);
		counts[context][symbol] += 1;
		totals[context] += 1;
	}
	let scale = samples[SAMPLE_COUNT..]
		.iter()
		.map(|sample| {
			let (context, symbol) = code(sample);
			u64::from(
				sample_price(N as u32 + 2 * totals[context]) - sample_price(1 + 2 * counts[context][symbol]),
			)
		})
		.sum::<u64>();
	scale * pixels as u64 / SAMPLE_COUNT as u64
}

struct LinkFit {
	changed: bool,
	grid: Option<crate::feedback::LocalLinks>,
}

fn refit_links(
	samples: &[[Sample; 3]],
	color: &mut Color,
	weights: &mut Fits,
	strips: Option<strips::Map<'_>>,
	pixels: usize,
	links: &mut Links,
	width: usize,
) -> Result<LinkFit> {
	use crate::chroma::byte_error;

	let banks = std::array::from_fn::<_, 3, _>(|plane| {
		let weights = color.prediction_taps(plane, weights[plane]);
		[0, 1].map(|class| {
			let weights = strips.map_or(weights, |map| map.weights(plane, class, weights));
			(weights, blend_taps(weights))
		})
	});
	let mut points = reserved(samples.len())?;
	for row in samples {
		let center = std::array::from_fn::<_, 3, _>(|plane| {
			let sample = &row[plane];
			let class = strips.map_or(0, |strips| strips.label(sample.strip * strips::ROWS, plane));
			let (weights, blended) = &banks[plane][class];
			let (dot, shift) = sample.dot(color.regimes[plane], weights, blended);
			(dot >> (shift - 6)) + 32
		});
		points.push((row, center, [0; 3]));
	}
	for plane in 0..3 {
		let price = |mode: Envelope| {
			price_with_alphabet::<258, _>(&points, pixels, |&(row, center, _)| {
				let sample = &row[plane];
				let (context, rank) = sample.symbol(sample.enveloped_center(center[plane] >> 6, mode));
				let symbol = match sample.value - sample.lower {
					0 => 256,
					255 => 257,
					_ => rank,
				};
				(context, symbol)
			}) + u64::from(mode != Envelope::Off) * 2 * 8 * 32
		};
		let mode = [Envelope::Off, Envelope::Hard, Envelope::Half]
			.into_iter()
			.min_by_key(|&mode| price(mode))
			.unwrap_or(Envelope::Off);
		color.envelope[plane] = mode;
		for (row, center, error) in &mut points {
			let sample = &row[plane];
			let base = sample.enveloped_center(center[plane] >> 6, mode);
			center[plane] = base * 64 + (center[plane] & 63);
			error[plane] = i32::from(sample.value) - base;
		}
	}
	let trained = crate::chroma::regress(points[..SAMPLE_COUNT].iter().map(|p| p.2));
	let price = |links: Links| {
		(1..3)
			.map(|plane| {
				price_with_alphabet::<258, _>(&points, pixels, |&(row, center, error)| {
					let green = byte_error(error[0]);
					let delta = if plane == 1 {
						links.first_sum(green, 0)
					} else {
						links.second_sum(green, byte_error(error[1]), 0)
					};
					let sample = &row[plane];
					let lower = i32::from(sample.lower);
					let (context, rank) =
						sample.symbol(((center[plane] + delta) >> 6).clamp(lower, lower + 255));
					let symbol = match sample.value - sample.lower {
						0 => 256,
						255 => 257,
						_ => rank,
					};
					(context, symbol)
				})
			})
			.sum::<u64>()
			+ u64::from(links.enabled()) * 4 * 8 * 32
	};
	let selected = [*links, trained, Links::default()].into_iter().min_by_key(|&v| price(v)).unwrap_or(*links);
	let updated = links.0 != selected.0;
	*links = selected;
	let fitted = conditional::refine(&mut points, pixels, color, weights, strips, links)?;
	let grid = conditional::local(&points, pixels, width, *links)?;
	color.cue = conditional::choose_cue(&points[SAMPLE_COUNT..], pixels, *links);
	Ok(LinkFit { changed: fitted || updated || color.cue != 0, grid })
}

fn learn_blend(samples: &[[Sample; 3]], plane: usize, regime: Regime) -> [[i16; TAPS]; 3] {
	let weights = learn_prediction::<TAPS, { 3 * TAPS }, { 3 * TAPS + 1 }>(samples, plane, regime, None);
	std::array::from_fn(|group| std::array::from_fn(|tap| weights[group * TAPS + tap]))
}

fn learn_prediction<const STRIDE: usize, const TERMS: usize, const ROW: usize>(
	samples: &[[Sample; 3]],
	plane: usize,
	regime: Regime,
	seed: Option<[i16; TERMS]>,
) -> [i16; TERMS] {
	let seed = seed.unwrap_or_else(|| {
		let matrix = prediction_stats::<STRIDE, TERMS, ROW>(samples, plane, regime, None);
		solve_prediction::<STRIDE, TERMS, ROW>(matrix)
	});
	let matrix = prediction_stats::<STRIDE, TERMS, ROW>(samples, plane, regime, Some(seed));
	solve_prediction::<STRIDE, TERMS, ROW>(matrix)
}

fn prediction_stats<const STRIDE: usize, const TERMS: usize, const ROW: usize>(
	samples: &[[Sample; 3]],
	plane: usize,
	regime: Regime,
	previous: Option<[i16; TERMS]>,
) -> [[f64; ROW]; TERMS] {
	let mut matrix = [[0.0; ROW]; TERMS];
	for row in samples {
		let sample = &row[plane];
		let [w, n, nw, ..] = sample.taps;
		let h = n.abs_diff(nw);
		let v = w.abs_diff(nw);
		let (primary_group, secondary_group, amount) = if regime.blend() {
			let index = regime.blend_index(sample.taps, h, v);
			(0, 1 + index / 4, f64::from(BLEND_AMOUNT[index % 4]) / 4.0)
		} else {
			let group = regime.index(w, n, nw, h, v);
			(group, group, 0.0)
		};
		let taps = crate::predictors(sample.taps).map(f64::from);
		let tap: [f64; STRIDE] = std::array::from_fn(|i| {
			if i == TAPS {
				return f64::from(i32::from(sample.west3) - i32::from(sample.taps[5]));
			}
			if i == TAPS + 1 {
				return f64::from(i32::from(sample.above_left) - i32::from(sample.taps[4]));
			}
			taps[i]
		});
		let basis: [f64; TERMS] = std::array::from_fn(|i| {
			tap[i % STRIDE]
				* if i / STRIDE == primary_group {
					1.0 - amount
				} else if i / STRIDE == secondary_group {
					amount
				} else {
					0.0
				}
		});
		let given = f64::from(sample.value) - f64::from(w);
		let mut weight = (8.0 + f64::from(h.max(v))).recip();
		if let Some(previous) = previous {
			let delta = basis.iter().zip(previous).map(|(&x, b)| x * f64::from(b)).sum::<f64>()
				/ f64::from(crate::FIT_SCALE);
			let low = f64::from(sample.lower);
			let center = (f64::from(w) + delta).clamp(low, low + 255.0);
			weight *= 4.0 / (4.0 + (f64::from(sample.value) - center).abs());
		}
		{
			let primary = STRIDE * if amount == 1.0 { secondary_group } else { primary_group };
			let secondary = secondary_group * STRIDE;
			let mixed = amount > 0.0 && amount < 1.0;
			for i in primary..primary + STRIDE {
				let weighted = weight * basis[i];
				let row = &mut matrix[i];
				for j in i..primary + STRIDE {
					row[j] += weighted * basis[j];
				}
				if mixed {
					for j in secondary..secondary + STRIDE {
						row[j] += weighted * basis[j];
					}
				}
				row[TERMS] += weighted * given;
			}
			if mixed {
				for i in secondary..secondary + STRIDE {
					let weighted = weight * basis[i];
					let row = &mut matrix[i];
					for j in i..secondary + STRIDE {
						row[j] += weighted * basis[j];
					}
					row[TERMS] += weighted * given;
				}
			}
		}
	}
	mirror_upper(&mut matrix);
	matrix
}

fn mirror_upper<const N: usize, const ROW: usize>(matrix: &mut [[f64; ROW]; N]) {
	for row in 1..N {
		let (previous, rest) = matrix.split_at_mut(row);
		for (value, upper) in rest[0].iter_mut().zip(previous) {
			*value = upper[row];
		}
	}
}

fn solve_prediction<const STRIDE: usize, const TERMS: usize, const ROW: usize>(
	matrix: [[f64; ROW]; TERMS],
) -> [i16; TERMS] {
	let prior = [1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
	crate::fit_weights_with_prior(matrix, std::array::from_fn(|i| prior[i % STRIDE]))
}

const LUMA_STENCIL: usize = TAPS + 2;
const LUMA_TERMS: usize = 3 * LUMA_STENCIL;
const LUMA_ROW: usize = LUMA_TERMS + 1;

fn solve_luma_prior(matrix: [[f64; LUMA_ROW]; LUMA_TERMS], strength: f64) -> [i16; LUMA_TERMS] {
	let prior = std::array::from_fn(|i| match i % LUMA_STENCIL {
		0 => 1.0,
		1 => -1.0,
		_ => 0.0,
	});
	crate::fit_with_prior_scale(matrix, prior, strength)
}

fn offer_luma_fit(
	samples: &[[Sample; 3]],
	pixels: usize,
	color: &mut Color,
	weights: &mut Fits,
	seed: [i16; LUMA_TERMS],
) -> Result<bool> {
	let regime = color.regimes[0];
	let train = &samples[..SAMPLE_COUNT];
	let candidate = solve_luma_prior(
		prediction_stats::<LUMA_STENCIL, LUMA_TERMS, LUMA_ROW>(train, 0, regime, Some(seed)),
		1.0 / 16.0,
	);
	let group = std::array::from_fn(|g| std::array::from_fn(|i| candidate[g * LUMA_STENCIL + i]));
	let mut proposed = *color;
	proposed.west3[0] = std::array::from_fn(|g| candidate[g * LUMA_STENCIL + TAPS]);
	proposed.above_left[0] = std::array::from_fn(|g| candidate[g * LUMA_STENCIL + TAPS + 1]);

	let control = color.prediction_taps(0, weights[0]);
	let offered = proposed.prediction_taps(0, group);
	if offered == control {
		return Ok(false);
	}
	let mut proposed_weights = *weights;
	proposed_weights[0] = group;
	let model_price = |color, weights| -> Result<u64> {
		Ok(header(&[crate::FITTED | 3], color, Links::default(), weights)?.len() as u64 * 8 * 32)
	};
	if price(samples, 0, regime, offered, pixels) + model_price(proposed, &proposed_weights)?
		>= price(samples, 0, regime, control, pixels) + model_price(*color, weights)?
	{
		return Ok(false);
	}
	*color = proposed;
	*weights = proposed_weights;
	Ok(true)
}

fn sub_stencil_seed<const STRIDE: usize, const TERMS: usize, const ROW: usize>(
	full: &[[f64; 3 * LUMA_STENCIL + 1]; 3 * LUMA_STENCIL],
) -> [i16; TERMS] {
	let at = |i| (i / STRIDE) * LUMA_STENCIL + i % STRIDE;
	let matrix = std::array::from_fn(|i| {
		std::array::from_fn(|j| if j == TERMS { full[at(i)][3 * LUMA_STENCIL] } else { full[at(i)][at(j)] })
	});
	solve_prediction::<STRIDE, TERMS, ROW>(matrix)
}

pub(crate) fn choose(
	raw: &[u8],
	width: usize,
	color: Color,
	incumbent: &Fits,
	strip_fit: &mut Option<strips::Fit>,
	links: &mut Links,
	grid: &mut Option<crate::feedback::LocalLinks>,
) -> Result<Option<(Color, Fits)>> {
	if color.west3 != [[0; 3]; 3] {
		return Ok(None);
	}
	if color.above_left != [[0; 3]; 3] {
		return Ok(None);
	}
	let raw = raw.as_chunks::<4>().0;
	if width < 32 || raw.len() < FIT_PIXELS {
		return Ok(None);
	}
	let height = raw.len() / width;
	if height < 16 {
		return Ok(None);
	}
	let read = |i| color.apply(raw[i]);
	let mut samples = reserved(2 * SAMPLE_COUNT)?;
	for fold in [1, 3] {
		for i in 0..SAMPLE_COUNT {
			let (x, y) = position(width, height, i, fold);
			samples.push(sample_at(raw, width, color, x, y));
		}
	}
	let mut texture = reserved(SAMPLE_COUNT)?;
	let mut thresholds = [(0, 0); 3];
	for (plane, threshold) in thresholds.iter_mut().enumerate() {
		texture.clear();
		texture.extend(samples[..SAMPLE_COUNT].iter().map(|row| row[plane].activity()));
		{
			let lower = SAMPLE_COUNT / 3;
			let (_, lo, above) = texture.select_nth_unstable(lower);
			let (_, hi, _) = above.select_nth_unstable(2 * SAMPLE_COUNT / 3 - lower - 1);
			*threshold = (*lo, *hi);
		}
	}
	let mut prices = std::array::from_fn::<_, 3, _>(|c| {
		price(&samples, c, Regime::Orientation, incumbent[c].map(linear_taps), raw.len())
	});
	let mut selected = color;
	let mut weights = *incumbent;
	let choices = [
		thresholds.map(|(lo, hi)| Regime::Activity(lo, hi)),
		[Regime::Polarity; 3],
		thresholds.map(|(lo, _)| Regime::Balanced(lo)),
	];
	let bounds = |plane, pixel| {
		let lo = color.lower(plane, pixel);
		(lo, lo + 255)
	};
	let fitted = fit_samples_by(width, height, 3, false, read, bounds, |c, w, n, nw, h, v| {
		choices.map(|regimes| regimes[c].index(w, n, nw, h, v))
	})
	.ok_or(Error::Invalid)?
	.into_iter()
	.map(Ok);
	for (regimes, fit) in choices.into_iter().zip(fitted) {
		let fitted = fit?;
		for c in 0..3 {
			let cost = price(&samples, c, regimes[c], fitted[c].map(linear_taps), raw.len());
			// the selector costs another 4 bytes at 32 units per bit
			if cost + 4 * 8 * 32 < prices[c] {
				prices[c] = cost;
				selected.regimes[c] = regimes[c];
				weights[c] = fitted[c];
			}
		}
	}
	for c in 0..3 {
		for regime in [Regime::Gradient, Regime::Curvature] {
			let fitted = learn_blend(&samples[..SAMPLE_COUNT], c, regime);
			let cost = price(&samples, c, regime, fitted.map(linear_taps), raw.len());
			if cost + 4 * 8 * 32 < prices[c] {
				prices[c] = cost;
				selected.regimes[c] = regime;
				weights[c] = fitted;
			}
		}
	}
	let mut weak_luma_seed = [0; LUMA_TERMS];
	let seeds = std::array::from_fn::<_, 3, _>(|c| {
		let full = prediction_stats::<LUMA_STENCIL, LUMA_TERMS, LUMA_ROW>(
			&samples[..SAMPLE_COUNT],
			c,
			selected.regimes[c],
			None,
		);
		if c == 0 {
			weak_luma_seed = solve_luma_prior(full, 1.0 / 256.0);
		}
		(
			sub_stencil_seed::<{ TAPS + 1 }, { 3 * (TAPS + 1) }, { 3 * (TAPS + 1) + 1 }>(&full),
			sub_stencil_seed::<{ TAPS + 2 }, { 3 * (TAPS + 2) }, { 3 * (TAPS + 2) + 1 }>(&full),
		)
	});
	for c in 0..3 {
		const STRIDE: usize = TAPS + 1;
		let regime = selected.regimes[c];
		let fitted = learn_prediction::<STRIDE, { 3 * STRIDE }, { 3 * STRIDE + 1 }>(
			&samples[..SAMPLE_COUNT],
			c,
			regime,
			Some(seeds[c].0),
		);
		let west = std::array::from_fn(|group| fitted[group * STRIDE + TAPS]);
		if west == [0; 3] {
			continue;
		}
		let groups = std::array::from_fn(|group| std::array::from_fn(|tap| fitted[group * STRIDE + tap]));
		let taps = std::array::from_fn(|g| crate::extend_west(linear_taps(groups[g]), west[g]));
		let cost = price(&samples, c, regime, taps, raw.len());
		if cost + 19 * 8 * 32 < prices[c] {
			selected.west3[c] = west;
			weights[c] = groups;
			{
				prices[c] = cost + 19 * 8 * 32;
			}
		}
	}
	for c in 0..3 {
		const STRIDE: usize = TAPS + 2;
		let regime = selected.regimes[c];
		let fitted = learn_prediction::<STRIDE, { 3 * STRIDE }, { 3 * STRIDE + 1 }>(
			&samples[..SAMPLE_COUNT],
			c,
			regime,
			Some(seeds[c].1),
		);
		let west = std::array::from_fn(|group| fitted[group * STRIDE + TAPS]);
		let left = std::array::from_fn(|group| fitted[group * STRIDE + TAPS + 1]);
		if left == [0; 3] {
			continue;
		}
		let groups = std::array::from_fn(|group| std::array::from_fn(|tap| fitted[group * STRIDE + tap]));
		let taps = std::array::from_fn(|g| {
			crate::extend_above_left(crate::extend_west(linear_taps(groups[g]), west[g]), left[g])
		});
		let cost = price(&samples, c, regime, taps, raw.len());
		let header = if west == [0; 3] { 19 } else { 2 * 19 };
		if cost + header * 8 * 32 < prices[c] {
			selected.west3[c] = west;
			selected.above_left[c] = left;
			weights[c] = groups;
		}
	}
	let adjusted_luma = offer_luma_fit(&samples, raw.len(), &mut selected, &mut weights, weak_luma_seed)?;
	let changed = selected.regimes != color.regimes;
	let changed = changed || adjusted_luma;
	let changed = changed || selected.west3 != color.west3;
	let changed = changed || selected.above_left != color.above_left;
	{
		*strip_fit = strips::fit(&samples, selected, &weights, height, raw.len())?;
		selected.strips = strip_fit.is_some();
	}
	let changed = changed || selected.strips;
	let fit = refit_links(
		&samples,
		&mut selected,
		&mut weights,
		strip_fit.as_ref().map(strips::Fit::map),
		raw.len(),
		links,
		width,
	)?;
	*grid = fit.grid;
	let changed = fit.changed || changed || selected.envelope != color.envelope;
	Ok(changed.then_some((selected, weights)))
}

pub(crate) fn header(header: &[u8], color: Color, links: Links, weights: &Fits) -> Result<Vec<u8>> {
	let mut prefix = reserved(176)?;
	prefix.extend_from_slice(&header[..1 + usize::from(header[0] & SOLID_ALPHA != 0)]);
	prefix[0] |= COLOR_LAYOUT;
	for &weight in weights[..3].iter().flatten().flatten() {
		put_small(&mut prefix, ((weight << 1) ^ (weight >> 15)) as u16);
	}
	let extension = color.regimes != [Regime::Orientation; 3] || color.west3 != [[0; 3]; 3] || color.strips;
	let extension = extension || color.curves != [curves::Curve::IDENTITY; 2];
	let extension = extension || color.above_left != [[0; 3]; 3];
	let extension = extension || color.envelope != [Envelope::Off; 3];
	let extension = extension || color.slope != [[0; 2]; 3] || color.cue != 0;
	prefix.push(color.id | (u8::from(extension) << 6) | (u8::from(links.enabled()) << 7));
	if links.enabled() {
		prefix.extend(links.0.map(|weight| weight as u8));
	}
	if !extension {
		return Ok(prefix);
	}
	if color.strips {
		prefix.push(STRIPS);
	}
	if color.curves != [curves::Curve::IDENTITY; 2] {
		let tag =
			if color.curves.iter().any(|curve| curve.1 != curves::KNEES) { CURVES_WITH_KNOTS } else { CURVES };
		prefix.push(tag);
		for curve in color.curves {
			if tag != CURVES {
				prefix.extend_from_slice(&curve.1);
			}
			curve.write(&mut prefix);
		}
	}
	if color.west3 != [[0; 3]; 3] {
		prefix.push(WEST3);
		for weight in color.west3.into_iter().flatten() {
			put_small(&mut prefix, ((weight << 1) ^ (weight >> 15)) as u16);
		}
	}
	if color.above_left != [[0; 3]; 3] {
		prefix.push(ABOVE_LEFT);
		for weight in color.above_left.into_iter().flatten() {
			put_small(&mut prefix, ((weight << 1) ^ (weight >> 15)) as u16);
		}
	}
	if color.envelope != [Envelope::Off; 3] {
		let [a, b, c] = color.envelope.map(|mode| mode as u8);
		prefix.extend([ENVELOPE, a | b << 2 | c << 4]);
	}
	if color.slope != [[0; 2]; 3] {
		prefix.push(SLOPE);
		prefix.extend(color.slope.into_iter().flatten().map(|v| v as u8));
	}
	if color.cue != 0 {
		prefix.extend([CUE, color.cue]);
	}
	write(color.regimes, &mut prefix);
	Ok(prefix)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn subset_solve_matches_direct_fit() {
		let mut raw = vec![[0; 4]; 67 * 65];
		for (i, p) in raw.iter_mut().enumerate() {
			*p = (i as u32).wrapping_mul(0x9e37_79b9).to_le_bytes();
		}
		let rows: Vec<_> = (0..SAMPLE_COUNT)
			.map(|i| {
				let (x, y) = position(67, 65, i, 1);
				sample_at(&raw, 67, Color::BASE, x, y)
			})
			.collect();
		for regime in [Regime::Orientation, Regime::Gradient, Regime::Curvature] {
			let full = prediction_stats::<LUMA_STENCIL, LUMA_TERMS, LUMA_ROW>(&rows, 0, regime, None);
			let small = prediction_stats::<7, 21, 22>(&rows, 0, regime, None);
			assert_eq!(sub_stencil_seed::<7, 21, 22>(&full), solve_prediction::<7, 21, 22>(small));
		}
	}

	fn parse(mut source: &[u8]) -> Result<[Regime; 3]> {
		let mut color = Color::BASE;
		read(&mut source, &mut color)?;
		Ok(color.regimes)
	}

	#[test]
	fn activity_marker_has_bounded_choices() {
		for id in 0..=255 {
			assert_eq!(parse(&[CUE, id, 0]).is_ok(), (1..28).contains(&id));
		}
		assert!(parse(&[CUE, 1]).is_err());
	}

	#[test]
	fn slope_header_checks_payload_and_defaults() {
		let v = [SLOPE, 127, 128, 7, 0, 0, 0, 0];
		assert_eq!(parse(&v), Ok([Regime::Orientation; 3]));
		for len in 0..v.len() {
			assert!(parse(&v[..len]).is_err());
		}
		assert!(parse(&[SLOPE, 0, 0, 0, 0, 0, 0, 0]).is_err());
	}

	#[test]
	fn third_west_header_keeps_orientation_and_signed_weights() {
		let west3 = [[0, 127, -640], [0; 3], [640, -1, 0]];
		let color = Color { west3, ..Color::BASE };
		let encoded = header(&[0], color, Links::default(), &[[[0; TAPS]; 3]; 4]).unwrap();
		let mut source = &encoded[2 + 9 * TAPS..];
		let mut parsed = Color::BASE;
		read(&mut source, &mut parsed).unwrap();
		assert_eq!(parsed.regimes, [Regime::Orientation; 3]);
		assert_eq!(parsed.west3, west3);
		assert!(source.is_empty());
		assert!(parse(&[WEST3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
		assert!(parse(&encoded[2 + 9 * TAPS..encoded.len() - 1]).is_err());
	}

	#[test]
	fn regime_header_preserves_groups_and_thresholds() {
		let regimes = [Regime::Activity(0, 510), Regime::Polarity, Regime::Balanced(128)];
		let mut encoded = Vec::new();
		write(regimes, &mut encoded);
		assert_eq!(parse(&encoded).unwrap(), regimes);
		assert!(parse(&[1, 3, 2]).is_err());
		assert!(parse(&[0]).is_err());
	}

	#[test]
	fn blended_regime_header_keeps_hard_regimes_and_rejects_unknown_groups() {
		let regimes = [Regime::Gradient, Regime::Activity(3, 17), Regime::Curvature];
		let mut encoded = Vec::new();
		write(regimes, &mut encoded);
		assert_eq!(parse(&encoded), Ok(regimes));
		assert!(parse(&[64, 4]).is_err());
		assert!(parse(&[64, 4 | 6 << 3, 0]).is_err());
		assert!(parse(&[64, 4, 2]).is_err());
	}
}

mod conditional {
	use super::*;
	use crate::chroma::byte_error;

	const STEP: usize = TAPS + 2;
	const EXTRA: usize = STEP * 3;
	const BEND: usize = EXTRA + 2;
	const N: usize = BEND + 2;

	fn slopes(p: &Sample, regime: Regime) -> [(usize, f64); 2] {
		let [w, n, nw, ..] = p.taps;
		let (h, v) = (n.abs_diff(nw), w.abs_diff(nw));
		if regime.blend() {
			let b = regime.blend_index(p.taps, h, v);
			let a = f64::from(BLEND_AMOUNT[b % 4]) / 4.0;
			[(0, 1.0 - a), (1 + b / 4, a)]
		} else {
			[(regime.index(w, n, nw, h, v), 1.0), (0, 0.0)]
		}
	}

	pub(super) fn noise(p: &Sample) -> u16 {
		let [w, n, nw, ne, nn, ww, nww] = p.taps.map(i32::from);
		let dx = (n - nw).abs() + (w - ww).abs();
		let dy = (w - nw).abs() + (n - nn).abs();
		let curvature =
			(ne - 2 * n + nw).abs() + (n - 2 * nw + nww).abs() + (w - 2 * nw + i32::from(p.above_left)).abs();
		(12 + 2 * dx.min(dy) + curvature) as u16
	}

	fn uncertainty(p: &Sample) -> f64 {
		f64::from(p.noise) / 12.0
	}

	fn bank(color: Color, weights: Fits, c: usize, strip: Option<strips::Map<'_>>) -> impl Fn(&Sample) -> i32 {
		let taps = color.prediction_taps(c, weights[c]);
		let banks = [0, 1].map(|k| {
			let taps = strip.map_or(taps, |m| m.weights(c, k, taps));
			(taps, blend_taps(taps))
		});
		move |p| {
			let k = strip.map_or(0, |m| m.label(p.strip * strips::ROWS, c));
			let (dot, shift) = p.dot(color.regimes[c], &banks[k].0, &banks[k].1);
			let dot = dot + crate::slope_dot(p.taps.map(i32::from), color.slope[c], shift);
			let q = (dot >> (shift - 6)) + 32;
			(p.enveloped_center(q >> 6, color.envelope[c]) << 6) + (q & 63)
		}
	}

	type Point<'a> = (&'a [Sample; 3], [i32; 3], [i32; 3]);
	type Matrix = [[f64; N + 1]; N];

	fn correction(c: usize, links: Links, errors: [i32; 3]) -> i32 {
		let green = byte_error(errors[0]);
		match c {
			0 => 0,
			1 => links.first_sum(green, 0),
			_ => links.second_sum(green, byte_error(errors[1]), 0),
		}
	}

	fn delta(p: &Sample, q: i32) -> f64 {
		let low = i32::from(p.lower) * 64;
		f64::from(i32::from(p.value) * 64 - (q - 32).clamp(low, low + 255 * 64)) / 64.0
	}

	fn log_gain(noise: f64, before: f64, after: f64) -> f64 {
		let a = noise * noise + before * before;
		let b = noise * noise + after * after;
		let t = (a - b) / (a + b);
		(2.0 * std::f64::consts::LOG2_E) * t * (1.0 + t * t / 3.0)
	}

	fn block<const ROWS: usize, const COLS: usize>(
		mat: &mut Matrix,
		start: usize,
		col: usize,
		x: &[f64; ROWS],
		y: &[f64; COLS],
		wt: f64,
	) {
		for (row, &v) in mat[start..start + ROWS].iter_mut().zip(x) {
			let z = v * wt;
			for (cell, &b) in row[col..col + COLS].iter_mut().zip(y) {
				*cell += z * b;
			}
		}
	}

	pub(super) fn refine(
		points: &mut [Point<'_>],
		pixels: usize,
		color: &mut Color,
		weights: &mut Fits,
		strip: Option<strips::Map<'_>>,
		links: &mut Links,
	) -> Result<bool> {
		let mut changed = false;
		for c in 0..3 {
			let regime = color.regimes[c];
			let mut mat = [[0.0; N + 1]; N];
			for &(row, center, errors) in &points[..SAMPLE_COUNT] {
				let p = &row[c];
				let q = center[c] + correction(c, *links, errors);
				let low = i32::from(p.lower);
				if (q >> 6) < low || (q >> 6) > low + 255 {
					continue;
				}
				let err = delta(p, q);
				let noise = uncertainty(p);
				let wt = (noise * noise + err * err).recip();
				let [x, y] = crate::slope_steps(p.taps.map(i32::from));
				let side = [
					if c > 0 { f64::from(byte_error(errors[0])) } else { 0.0 },
					if c > 1 { f64::from(byte_error(errors[1])) } else { 0.0 },
					f64::from(x),
					f64::from(y),
				];
				let rhs = [side[0], side[1], side[2], side[3], err];
				let [a, b, d, e, f, g] = crate::predictors(p.taps).map(f64::from);
				let taps = [
					a,
					b,
					d,
					e,
					f,
					g,
					f64::from(p.west3) - f64::from(p.taps[5]),
					f64::from(p.above_left) - f64::from(p.taps[4]),
				];
				let [(i, primary), (j, secondary)] = slopes(p, regime);
				for (group, scale) in [(i, primary), (j, secondary)] {
					if scale == 0.0 {
						continue;
					}
					let start = group * STEP;
					block(&mut mat, start, start, &taps, &taps, wt * scale * scale);
					block(&mut mat, start, EXTRA, &taps, &rhs, wt * scale);
				}
				if primary * secondary != 0.0 {
					block(&mut mat, i * STEP, j * STEP, &taps, &taps, wt * primary * secondary);
				}
				block(&mut mat, EXTRA, EXTRA, &side, &rhs, wt);
			}
			mirror_upper(&mut mat);
			let adjust = crate::fit_with_prior_scale(mat, [0.0; N], 1.0);
			let mut candidate = *color;
			let mut groups = *weights;
			let mut slope = *links;
			let add = |v: i16, d: i16| (v + d).clamp(-640, 640);
			for (g, group) in groups[c].iter_mut().enumerate() {
				let first = g * STEP;
				for (tap, &delta) in group.iter_mut().zip(&adjust[first..first + TAPS]) {
					*tap = add(*tap, delta);
				}
				candidate.west3[c][g] = add(candidate.west3[c][g], adjust[first + TAPS]);
				candidate.above_left[c][g] = add(candidate.above_left[c][g], adjust[first + TAPS + 1]);
			}
			for k in 0..c {
				let i = c - 1 + k;
				let d = adjust[EXTRA + k];
				slope.0[i] = (i16::from(slope.0[i]) + (d + 2).div_euclid(4)).clamp(-96, 96) as i8;
			}
			candidate.slope[c] = [0, 1].map(|k| ((adjust[BEND + k] + 1) >> 1).clamp(-128, 127) as i8);
			let proposed = bank(candidate, groups, c, strip);
			let bytes = |color, weights, links| {
				header(&[crate::FITTED | 3], color, links, weights).map(|h| h.len() as f64)
			};
			let extra = bytes(candidate, &groups, slope)? - bytes(*color, weights, *links)?;
			let mut gain = 0.0;
			for (row, center, errors) in &mut points[SAMPLE_COUNT..] {
				let p = &row[c];
				let v = proposed(p);
				let before = delta(p, center[c] + correction(c, *links, *errors));
				let after = delta(p, v + correction(c, slope, *errors));
				gain += log_gain(uncertainty(p), before, after);
				errors[c] = v;
			}
			if gain * pixels as f64 > 8.0 * extra * SAMPLE_COUNT as f64 {
				for (i, (row, center, errors)) in points.iter_mut().enumerate() {
					let p = &row[c];
					center[c] = if i < SAMPLE_COUNT { proposed(p) } else { errors[c] };
					errors[c] = i32::from(p.value) - (center[c] >> 6);
				}
				*color = candidate;
				*weights = groups;
				*links = slope;
				changed = true;
			} else {
				for (row, center, errors) in &mut points[SAMPLE_COUNT..] {
					errors[c] = i32::from(row[c].value) - (center[c] >> 6);
				}
			}
		}
		Ok(changed)
	}

	pub(super) fn local(
		points: &[Point<'_>],
		pixels: usize,
		width: usize,
		links: Links,
	) -> Result<Option<crate::feedback::LocalLinks>> {
		use crate::feedback::{self, TILE};
		let height = pixels / width;
		let columns = width.div_ceil(TILE);
		let rows = height.div_ceil(TILE);
		let cells = columns * rows;
		if cells < 8 {
			return Ok(None);
		}
		let mut side = 1;
		while columns.div_ceil(side) * rows.div_ceil(side) > SAMPLE_COUNT / 8 {
			side *= 2;
		}
		let stride = columns.div_ceil(side);
		let region = |x: usize, y: usize| (y / side) * stride + x / side;
		let index = |i: usize, fold: usize| {
			let (x, y) = position(width, height, i, fold);
			region(x / TILE, y / TILE)
		};
		let mut moments = crate::filled(stride * rows.div_ceil(side), [[16.0, 0.0]; 2])?;
		for (i, &(row, center, errors)) in points[..SAMPLE_COUNT].iter().enumerate() {
			let green = f64::from(byte_error(errors[0]));
			if green == 0.0 {
				continue;
			}
			let moment = &mut moments[index(i, 1)];
			for c in 1..3 {
				let p = &row[c];
				if matches!(p.value - p.lower, 0 | 255) {
					continue;
				}
				let err = delta(p, center[c] + correction(c, links, errors));
				let noise = uncertainty(p);
				let weight = green / (noise * noise + err * err);
				moment[c - 1][0] += weight * green;
				moment[c - 1][1] += weight * err;
			}
		}
		let (book, groups) = feedback::fit_link_book(&moments)?;
		let mut gain = 0.0;
		for (i, &(row, center, errors)) in points[SAMPLE_COUNT..].iter().enumerate() {
			let label = groups[index(i, 3)];
			let green = i32::from(byte_error(errors[0]));
			for c in 1..3 {
				let w = book[c - 1][usize::from(label[c - 1])];
				if w == 0 || green == 0 {
					continue;
				}
				let p = &row[c];
				let q = center[c] + correction(c, links, errors);
				gain += log_gain(uncertainty(p), delta(p, q), delta(p, q + i32::from(w) * green));
			}
		}
		let bytes = 9 + cells.div_ceil(2);
		if gain * pixels as f64 <= (bytes * 8 * SAMPLE_COUNT) as f64 {
			return Ok(None);
		}
		let mut map = reserved(cells)?;
		for y in 0..rows {
			map.extend((0..columns).map(|x| groups[region(x, y)]));
		}
		feedback::local_links(columns, book, &map).map(Some)
	}

	pub(super) fn choose_cue(points: &[Point<'_>], pixels: usize, links: Links) -> u8 {
		use crate::chroma::{CUES, activity};
		let mut choice = 0;
		for c in 1..=2 {
			let mut counts = [[[0u32; 8]; 8]; CUES.len()];
			let active = if c == 1 { 4 } else { CUES.len() };
			for &(row, center, errors) in points {
				let p = &row[c];
				let [w, n, k, ne, nn, ww, ..] = p.taps.map(i32::from);
				let h = (n - k).abs();
				let v = (w - k).abs();
				let rough = (h + (w - ww).abs()).min(v + (n - nn).abs());
				let edge = (n + w - k).clamp(w.min(n), w.max(n));
				let spread = 1 + h.max(v) + (n - ne).abs() + rough + ((center[c] >> 6) - edge).abs();
				let low = i32::from(p.lower);
				let guess = ((center[c] + correction(c, links, errors)) >> 6).clamp(low, low + 255);
				let target = (1 + (i32::from(p.value) - guess).unsigned_abs()).ilog2().min(7) as usize;
				let g = byte_error(errors[0]);
				let o = byte_error(errors[1]);
				for (model, cue) in counts[..active].iter_mut().zip(CUES) {
					let level = (spread + activity(cue, g, o)).ilog2().min(7) as usize;
					model[level][target] += 1;
				}
			}
			let price = |bins: &[[u32; 8]; 8]| -> u64 {
				bins.iter()
					.map(|hist| {
						let total = sample_price(8 + 2 * hist.iter().sum::<u32>());
						hist.iter().map(|&n| u64::from(n * (total - sample_price(1 + 2 * n)))).sum::<u64>()
					})
					.sum()
			};
			let base = price(&counts[0]);
			let (id, cost) = (1..active).map(|i| (i, price(&counts[i]))).min_by_key(|p| p.1).unwrap();
			let bytes = if choice == 0 { 2 } else { 0 };
			if base.saturating_sub(cost) * pixels as u64 > bytes * 8 * 32 * points.len() as u64 {
				choice |= (id as u8) << (2 * (c - 1));
			}
		}
		choice
	}
}

pub(crate) mod curves {
	use super::SAMPLE_COUNT;
	use super::price_with_alphabet;
	use crate::{Color, Error, Result, fit_weights_with_prior, put_small, ranked_residual, reserved, small};

	pub(crate) const KNEES: [u8; 2] = [85, 170];

	#[derive(Clone, Copy, PartialEq, Eq)]
	pub(crate) struct Curve(pub(crate) [i16; 4], pub(crate) [u8; 2]);

	impl Curve {
		pub(crate) const IDENTITY: Self = Self([256, 0, 0, 0], KNEES);

		pub(crate) fn segments(self) -> [[i32; 2]; 3] {
			let [a, b, c, offset] = self.0.map(i32::from);
			let [k0, k1] = self.1.map(i32::from);
			let offset = offset * 256 + 128;
			[[a, offset], [a + b, offset - b * k0], [a + b + c, offset - b * k0 - c * k1]]
		}

		fn numerator(self, value: i32) -> i32 {
			let [a, b, c, offset] = self.0.map(i32::from);
			let [k0, k1] = self.1.map(i32::from);
			a * value + b * (value - k0).max(0) + c * (value - k1).max(0) + offset * 256 + 128
		}

		pub(crate) fn apply(self, value: u16) -> u16 {
			if self == Self::IDENTITY {
				value
			} else {
				(self.numerator(i32::from(value)) >> 8).clamp(0, 255) as u16
			}
		}

		pub(super) fn read(source: &mut &[u8], knots: [u8; 2]) -> Result<Self> {
			if knots[0] == 0 || knots[0] >= knots[1] || knots[1] == 255 {
				return Err(Error::Invalid);
			}
			let mut curve = Self([0; 4], knots);
			for coefficient in &mut curve.0 {
				let code = small(source)?;
				*coefficient = ((code >> 1) as i16) ^ -((code & 1) as i16);
				if !(-640..=640).contains(coefficient) {
					return Err(Error::Invalid);
				}
			}
			if curve.segments().iter().any(|[slope, _]| !(0..=640).contains(slope)) {
				return Err(Error::Invalid);
			}
			Ok(curve)
		}

		pub(super) fn write(self, output: &mut Vec<u8>) {
			for coefficient in self.0 {
				put_small(output, ((coefficient << 1) ^ (coefficient >> 15)) as u16);
			}
		}
	}

	const POSITIONS: usize = 4;

	struct Sample {
		base: [u16; POSITIONS],
		target: [u16; POSITIONS],
	}

	fn train(samples: &[Sample], hinged: bool, knots: [u8; 2]) -> Result<Curve> {
		let basis = |value: u16| {
			let value = i32::from(value);
			[
				value,
				if hinged { (value - i32::from(knots[0])).max(0) } else { 0 },
				if hinged { (value - i32::from(knots[1])).max(0) } else { 0 },
			]
		};
		let update = |prior: Curve| {
			let mut matrix = [[0.0; 4]; 3];
			for sample in samples {
				let b = std::array::from_fn::<_, 3, _>(|i| basis(sample.base[i]));
				for neighbor in 1..=2 {
					let terms: [f64; 3] = std::array::from_fn(|i| f64::from(b[0][i] - b[neighbor][i]));
					let target = i32::from(sample.target[0]) - i32::from(sample.target[neighbor]);
					let prediction = (prior.numerator(i32::from(sample.base[0]))
						- prior.numerator(i32::from(sample.base[neighbor])))
						>> 8;
					let weight =
						(8.0 + terms[0].abs()).recip() / (4.0 + f64::from((target - prediction).abs()));
					for (i, row) in matrix.iter_mut().enumerate() {
						let value = weight * terms[i];
						for (j, term) in terms.iter().enumerate() {
							row[j] += value * term;
						}
						row[3] += value * f64::from(target);
					}
				}
			}
			let [a, b, c] = fit_weights_with_prior(matrix, [1.0, 0.0, 0.0]);
			let [first, middle, last] = [a, a + b, a + b + c].map(|v| v.clamp(0, 640));
			Curve([first, middle - first, last - middle, 0], knots)
		};
		center_offsets(samples, update(update(Curve::IDENTITY)))
	}

	fn center_offsets(samples: &[Sample], mut curve: Curve) -> Result<Curve> {
		let mut offsets = reserved(samples.len())?;
		offsets.extend(
			samples.iter().map(|s| i32::from(s.target[0]) - (curve.numerator(i32::from(s.base[0])) >> 8)),
		);
		let middle = offsets.len() / 2;
		curve.0[3] = (*offsets.select_nth_unstable(middle).1).clamp(-640, 640) as i16;
		Ok(curve)
	}

	fn percentile_knots(samples: &[Sample]) -> [u8; 2] {
		let mut histogram = [0usize; 256];
		for sample in samples {
			histogram[usize::from(sample.base[0])] += 1;
		}
		let [first, second] = [1, 2].map(|third| {
			let rank = (samples.len() - 1) * third / 3;
			let mut count = 0;
			histogram
				.iter()
				.position(|&frequency| {
					count += frequency;
					count > rank
				})
				.unwrap_or(255) as u8
		});
		let first = first.clamp(1, 253);
		[first, second.clamp(first + 1, 254)]
	}

	fn estimate(samples: &[Sample], pixels: usize, curve: Curve) -> u64 {
		price_with_alphabet::<258, _>(samples, pixels, |sample| {
			let anchors = sample.base.map(|value| i32::from(curve.apply(value)));
			let [value, west, north, corner] =
				std::array::from_fn(|i| i32::from(sample.target[i]) - anchors[i]);
			let low = -anchors[0];
			let center = (west + north - corner.clamp(west.min(north), west.max(north))).clamp(low, low + 255);
			let activity = west.abs_diff(corner).max(north.abs_diff(corner));
			let symbol = match sample.target[0] {
				0 => 256,
				255 => 257,
				_ => usize::from(ranked_residual::rank(value - center, center - low, low + 255 - center)),
			};
			(super::activity_context(activity), symbol)
		})
	}

	pub(crate) fn choose(raw: &[u8], width: usize, color: Color) -> Result<Color> {
		let raw = raw.as_chunks::<4>().0;
		if raw.len() < crate::FIT_PIXELS || width < 32 {
			return Ok(color);
		}
		let height = raw.len() / width;
		if height < 16 {
			return Ok(color);
		}
		let mut selected = color;
		let first_x = 1;
		let first_y = 1;
		let columns = width - first_x;
		let interior = columns * (height - first_y);
		let mut samples = reserved(2 * SAMPLE_COUNT)?;
		for plane in 0..2 {
			samples.clear();
			for fold in [0, 1] {
				for i in 0..SAMPLE_COUNT {
					let position =
						((2 * i + fold) as u64 * interior as u64 / (2 * SAMPLE_COUNT) as u64) as usize;
					let y = first_y + position / columns;
					let x = first_x + position % columns;
					let at = y * width + x;
					let indices = [at, at - 1, at - width, at - width - 1];
					let pixels = indices.map(|i| color.order.map(|c| u16::from(raw[i][c])));
					let base =
						pixels.map(
							|[a, b, ..]| if plane == 0 { a } else { color.base_anchor(a, b as i16 - a as i16) },
						);
					let target = pixels.map(|p| p[plane + 1]);
					samples.push(Sample { base, target });
				}
			}
			let price = |curve: Curve| {
				estimate(&samples, raw.len(), curve) + u64::from(curve != Curve::IDENTITY) * 17 * 8 * 32
			};
			let first = train(&samples[..SAMPLE_COUNT], false, KNEES)?;
			let piecewise = train(&samples[..SAMPLE_COUNT], true, KNEES)?;
			selected.curves[plane] = [Curve::IDENTITY, first, piecewise]
				.into_iter()
				.min_by_key(|&curve| price(curve))
				.unwrap_or(Curve::IDENTITY);
			{
				let knots = percentile_knots(&samples[..SAMPLE_COUNT]);
				if knots != KNEES {
					let adaptive = train(&samples[..SAMPLE_COUNT], true, knots)?;
					if price(adaptive) + 4 * 8 * 32 < price(selected.curves[plane]) {
						selected.curves[plane] = adaptive;
					}
				}
			}
		}
		Ok(selected)
	}
}

pub(crate) mod strips {
	use super::{SAMPLE_COUNT, Sample, blend_taps, price_by};
	use crate::{
		Color, Error, Fits, PREDICTION_TAPS, Result, filled, fit_weights_with_prior, put_small, reserved,
		sample_price, small, take,
	};

	pub(crate) const ROWS: usize = 32;
	const TERMS: usize = 4;
	type Coefficients = [i16; TERMS];
	type Bank = [[Coefficients; 2]; 3];
	type Groups = [[i32; PREDICTION_TAPS]; 3];

	#[derive(Clone, Copy)]
	pub(crate) struct Map<'a> {
		pub(crate) labels: &'a [u8],
		pub(crate) corrections: Bank,
	}

	impl<'a> Map<'a> {
		pub(crate) fn read(source: &mut &'a [u8], rows: usize) -> Result<Self> {
			let mut corrections = [[[0; TERMS]; 2]; 3];
			for weight in corrections.iter_mut().flatten().flatten() {
				let code = small(source)?;
				*weight = ((code >> 1) as i16) ^ -((code & 1) as i16);
				if !(-640..=640).contains(weight) {
					return Err(Error::Invalid);
				}
			}
			let labels = take(source, rows.div_ceil(ROWS))?;
			if labels.len() < 2 || labels.iter().any(|&label| label >= 8) {
				return Err(Error::Invalid);
			}
			Ok(Self { labels, corrections })
		}

		pub(crate) fn label(self, row: usize, plane: usize) -> usize {
			usize::from((self.labels[row / ROWS] >> plane) & 1)
		}

		pub(crate) fn weights(self, plane: usize, class: usize, groups: Groups) -> Groups {
			let [north, corner, older, west] = self.corrections[plane][class].map(i32::from);
			groups.map(|mut taps| {
				taps[0] -= north + corner;
				taps[1] += north - older;
				taps[2] += corner;
				taps[4] += older;
				taps[5] -= west;
				taps[7] += west;
				taps
			})
		}

		pub(crate) fn write(self, out: &mut Vec<u8>) -> Result<()> {
			out.try_reserve(self.labels.len() + 2 * 3 * 2 * TERMS).map_err(|_| Error::Limit)?;
			for weight in self.corrections.into_iter().flatten().flatten() {
				put_small(out, ((weight << 1) ^ (weight >> 15)) as u16);
			}
			out.extend_from_slice(self.labels);
			Ok(())
		}
	}

	pub(crate) struct Fit {
		labels: Vec<u8>,
		corrections: Bank,
	}

	impl Fit {
		pub(crate) fn map(&self) -> Map<'_> {
			Map { labels: &self.labels, corrections: self.corrections }
		}
	}

	struct Point<'a> {
		sample: &'a Sample,
		difference: [i32; TERMS],
		dot: i32,
		shift: u32,
		residual: i32,
	}

	impl Point<'_> {
		fn correction(&self, weights: Coefficients) -> i32 {
			self.difference.into_iter().zip(weights).map(|(x, weight)| x * i32::from(weight)).sum()
		}
	}

	fn learn(points: &[Point<'_>], classes: &[bool], class: bool) -> Coefficients {
		let fit = |weights| {
			let mut matrix = [[0.0; TERMS + 1]; TERMS];
			for p in points.iter().filter(|p| classes[p.sample.strip] == class) {
				let error = (f64::from(p.residual) - f64::from(p.correction(weights)) / 256.0).abs();
				let weight = (8.0 + f64::from(p.sample.activity())).recip() / (4.0 + error);
				let terms = p.difference.map(f64::from);
				for (i, row) in matrix.iter_mut().enumerate() {
					let scaled = terms[i] * weight;
					for (cell, term) in row[..TERMS].iter_mut().zip(terms) {
						*cell += scaled * term;
					}
					row[TERMS] += scaled * f64::from(p.residual);
				}
			}
			fit_weights_with_prior(matrix, [0.0; TERMS])
		};
		fit(fit([0; TERMS]))
	}

	pub(super) fn fit(
		samples: &[[Sample; 3]],
		color: Color,
		weights: &Fits,
		height: usize,
		pixels: usize,
	) -> Result<Option<Fit>> {
		let strips = height.div_ceil(ROWS);
		if strips < 2 {
			return Ok(None);
		}
		let mut labels = filled(strips, 0u8)?;
		let mut corrections: Bank = [[[0; TERMS]; 2]; 3];
		let mut points = reserved(2 * SAMPLE_COUNT)?;
		let mut scores = filled(strips, (0u32, 0u32))?;
		let mut ranking = reserved(strips)?;
		let mut classes = filled(strips, false)?;
		for (plane, coefficients) in corrections.iter_mut().enumerate() {
			let weights = color.prediction_taps(plane, weights[plane]);
			let blended = blend_taps(weights);
			points.clear();
			scores.fill((0, 0));
			for row in samples {
				let sample = &row[plane];
				let (dot, shift) = sample.dot(color.regimes[plane], &weights, &blended);
				let residual = i32::from(sample.value) - sample.center(dot, shift);
				if points.len() < SAMPLE_COUNT {
					let (spent, count) = &mut scores[sample.strip];
					*spent += sample_price(1 + residual.unsigned_abs());
					*count += 1;
				}
				let [w, n, nw, _, nn, ww, _] = sample.taps.map(i32::from);
				points.push(Point {
					sample,
					dot,
					shift,
					residual,
					difference: [n - w, nw - w, nn - n, i32::from(sample.west3) - ww],
				});
			}
			ranking.clear();
			ranking.extend(scores.iter().filter_map(|&(sum, count)| sum.checked_div(count)));
			if ranking.len() < 2 {
				continue;
			}
			let middle = (ranking.len() - 1) / 2;
			let boundary = *ranking.select_nth_unstable(middle).1;
			for (class, &(sum, count)) in classes.iter_mut().zip(&scores) {
				*class = sum > boundary * count;
			}
			if !classes.contains(&true) {
				continue;
			}
			let offered = [false, true].map(|class| learn(&points[..SAMPLE_COUNT], &classes, class));
			let control = price_by(&points, pixels, |p| p.sample.symbol(p.sample.center(p.dot, p.shift)));
			let adapted = price_by(&points, pixels, |p| {
				let weights = offered[usize::from(classes[p.sample.strip])];
				let dot = p.dot + (p.correction(weights) << (p.shift - 8));
				p.sample.symbol(p.sample.center(dot, p.shift))
			});
			let header = (1 + 2 * 3 * 2 * TERMS + labels.len()) as u64 * 8 * 32;
			if adapted + header < control {
				*coefficients = offered;
				for (label, &class) in labels.iter_mut().zip(&classes) {
					*label |= u8::from(class) << plane;
				}
			}
		}
		Ok((corrections != [[[0; TERMS]; 2]; 3]).then_some(Fit { labels, corrections }))
	}
}
