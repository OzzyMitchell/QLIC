use crate::{
	Error, EventEncoder, Result, SYMBOLS, Symbols, byte, filled, parallel_batch, reserved, take, word,
};
use std::thread;

#[cfg(target_arch = "x86_64")]
use crate::simd::photo::{self as simd, renderer};

pub(crate) const LAYOUT: u32 = u32::MAX - 1;
const MAX_PIXELS: usize = 1 << 24;
const CONTEXTS: usize = 18;
const ESCAPE: u16 = 511;
const END_BLOCK: u16 = 447;
const ZERO_RUN: u16 = END_BLOCK + 1;
const FIRST_QUALITY: u8 = 40;
const QUALITIES: usize = 60;
const CUSTOM_TABLE: u8 = 128;
const STRIPS: u8 = 128;
const VARIABLE_ALPHA: u8 = 64;
const SPARSE_LENGTH: u32 = 1 << 31;
const ZIGZAG: [usize; 64] = {
	let mut order = [0; 64];
	let mut diagonal = 0usize;
	let mut i = 0;
	while diagonal < 15 {
		let first = diagonal.saturating_sub(7);
		let last = if diagonal < 7 { diagonal } else { 7 };
		let mut row = first;
		while row <= last {
			let y = if diagonal & 1 == 0 { last - (row - first) } else { row };
			order[i] = y * 8 + diagonal - y;
			i += 1;
			row += 1;
		}
		diagonal += 1;
	}
	order
};
const FIT_BLOCKS: usize = 1024;
const FIT_STEPS: usize = 128;
pub(crate) const LATTICE: [[i32; 8]; 4] = [
	[8192, 11363, 10703, 9633, 8192, 6437, 4433, 2260],
	[8192, 9633, 4433, -2259, -8192, -11362, -10704, -6436],
	[8192, 6437, -4433, -11362, -8192, 2261, 10704, 9633],
	[8192, 2260, -10703, -6436, 8192, 9633, -4433, -11363],
];
const LUMA: [u8; 64] = [
	16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22,
	29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87,
	103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA: [u8; 64] = [
	17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99,
	99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
	99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Profile {
	quality: u8,
	sampling: u8,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Plan {
	profile: Profile,
	table: Option<[[u8; 64]; 2]>,
	recover: bool,
}

impl From<Profile> for Plan {
	fn from(profile: Profile) -> Self {
		Self { profile, table: None, recover: false }
	}
}

impl Plan {
	fn with_recovery(self) -> Option<Self> {
		(self.profile.sampling != 0).then_some(Self { recover: true, ..self })
	}

	fn steps(self, channel: usize) -> [i32; 64] {
		match self.table {
			Some(table) => table[usize::from(channel != 0)].map(i32::from),
			None => self.profile.quantization(channel),
		}
	}
}

impl Profile {
	fn valid(self) -> bool {
		(1..=100).contains(&self.quality) && self.sampling <= 2
	}

	fn quantization(self, channel: usize) -> [i32; 64] {
		let base = if channel == 0 { LUMA } else { CHROMA };
		let quality = i32::from(self.quality);
		let scale = if quality < 50 { 5000 / quality } else { 200 - 2 * quality };
		base.map(|step| ((i32::from(step) * scale + 50) / 100).clamp(1, 255))
	}

	fn steps(self, channel: usize) -> (usize, usize) {
		if channel == 0 {
			(1, 1)
		} else {
			(1 + usize::from(self.sampling != 0), 1 + usize::from(self.sampling == 2))
		}
	}
}

fn forward_line(line: [i32; 8], shift: u32) -> [i32; 8] {
	std::array::from_fn(|k| {
		let mut sum = 1 << (shift - 1);
		for i in 0..4 {
			let pair = if k & 1 == 0 { line[i] + line[7 - i] } else { line[i] - line[7 - i] };
			sum += LATTICE[i][k] * pair;
		}
		sum >> shift
	})
}

fn inverse_line(line: [i32; 8], shift: u32) -> [i32; 8] {
	let mut out = [0; 8];
	let round = 1i64 << (shift - 1);
	for (i, kernel) in LATTICE.iter().enumerate() {
		let mut even = round;
		let mut odd = 0;
		for k in (0..8).step_by(2) {
			even += i64::from(line[k]) * i64::from(kernel[k]);
			odd += i64::from(line[k + 1]) * i64::from(kernel[k + 1]);
		}
		out[i] = ((even + odd) >> shift) as i32;
		out[7 - i] = ((even - odd) >> shift) as i32;
	}
	out
}

fn reciprocals(steps: [i32; 64]) -> [u32; 64] {
	steps.map(|n| (1u32 << 20).div_ceil(n as u32))
}

fn quantize(block: [[i32; 8]; 8], steps: &[i32; 64], reciprocals: &[u32; 64]) -> [i32; 64] {
	let coefficients = forward(block);
	std::array::from_fn(|i| {
		let value = coefficients[i];
		let n = (value.unsigned_abs() + 4 * steps[i] as u32) >> 3;
		let k = ((n * reciprocals[i]) >> 20) as i32;
		if value < 0 { -k } else { k }
	})
}

fn forward(block: [[i32; 8]; 8]) -> [i32; 64] {
	let horizontal = block.map(|line| forward_line(line, 11));
	let columns: [[i32; 8]; 8] = std::array::from_fn(|x| std::array::from_fn(|y| horizontal[y][x]));
	let mut out = [0; 64];
	for (x, line) in columns.into_iter().enumerate() {
		for (y, value) in forward_line(line, 15).into_iter().enumerate() {
			out[y * 8 + x] = value;
		}
	}
	out
}

#[cfg(not(target_arch = "x86_64"))]
fn renderer<const FACTORED: bool>() -> impl Fn(&[i32; 64], &[i32; 64]) -> [[u8; 8]; 8] {
	render_scalar
}

pub(crate) fn sample(value: i32) -> u8 {
	(((value + 512) & 1023) - 384).clamp(0, 255) as u8
}

pub(crate) fn render_scalar(coefficients: &[i32; 64], steps: &[i32; 64]) -> [[u8; 8]; 8] {
	let columns: [[i32; 8]; 8] = std::array::from_fn(|x| {
		inverse_line(
			std::array::from_fn(|y| {
				let i = y * 8 + x;
				coefficients[i] * steps[i]
			}),
			11,
		)
	});
	std::array::from_fn(|y| inverse_line(std::array::from_fn(|x| columns[x][y]), 18).map(sample))
}

struct Plane {
	width: usize,
	height: usize,
	pitch: usize,
	dx: usize,
	dy: usize,
	data: Vec<u8>,
}

fn luma(r: i32, g: i32, b: i32) -> i32 {
	(19595 * r + 38470 * g + 7471 * b + 32768) >> 16
}

fn component(pixel: &[u8], channel: usize) -> i32 {
	let r = i32::from(pixel[0]);
	let g = i32::from(pixel[1]);
	let b = i32::from(pixel[2]);
	match channel {
		0 => luma(r, g, b),
		1 => (-11059 * r - 21709 * g + 32768 * b + 8421375) >> 16,
		_ => (32768 * r - 27439 * g - 5329 * b + 8421375) >> 16,
	}
}

fn quantization_table(quality: u8) -> [i32; 64] {
	Profile { quality, sampling: 0 }.quantization(0)
}

fn evidence(observed: usize, matching: usize, prior: f64, fitted: f64) -> f64 {
	let fit = fitted.clamp(prior, 0.98);
	matching as f64 * (fit / prior).log2() + (observed - matching) as f64 * ((1.0 - fit) / (1.0 - prior)).log2()
}

fn rank_qualities(raw: &[u8], width: usize, height: usize, grid: Option<usize>) -> Result<([u8; 2], [f64; 2])> {
	let mut samples = [reserved(256)?, reserved(256)?];
	let textured = grid.is_some();
	let offset = grid.unwrap_or(0);
	let border = usize::from(offset != 0);
	let columns = width / 8 - border;
	let blocks = columns * (height / 8 - border);
	let count = blocks.min(match grid {
		None => 512,
		Some(0) => 4096,
		_ => 2048,
	});
	let mut retained = 0;
	for i in 0..count {
		let seed = ((i as u32).wrapping_mul(2654435761) >> 16) as usize;
		let at = (i * blocks + ((seed as u64 * blocks as u64) >> 16) as usize) / count;
		let (x0, y0) = (offset % 8 + 8 * (at % columns), offset / 8 + 8 * (at / columns));
		let mut clipped = 0;
		let block = std::array::from_fn(|y| {
			std::array::from_fn(|x| {
				let p = &raw[((y0 + y) * width + x0 + x) * 4..][..3];
				clipped += usize::from(p.iter().any(|&value| !(2..=253).contains(&value)));
				component(p, 0) - 128
			})
		});
		if textured {
			if offset != 0 && clipped >= 48 || block.iter().flatten().all(|&v| v == block[0][0]) {
				continue;
			}
		} else if clipped > 3 {
			continue;
		}
		let fold = if textured { retained } else { i };
		samples[fold & 1].push(forward(block).map(|value| value.unsigned_abs() as u16));
		retained += 1;
		if retained == 512 {
			break;
		}
	}
	let mut qualities = [0; 2];
	let mut scores = [0.0; 2];
	if samples.iter().any(|fold| fold.len() < 24) {
		return Ok((qualities, scores));
	}
	let tables: [[i32; 64]; QUALITIES] = std::array::from_fn(|i| quantization_table(FIRST_QUALITY + i as u8));
	let mut totals = [[0.0; QUALITIES]; 2];
	for k in 1..64 {
		if k / 8 + k % 8 > 10 {
			continue;
		}
		let max = tables[0][k] as usize;
		let mut aligned = [[0; 256]; 2];
		let mut seen = [[0; 256]; 2];
		for (f, fold) in samples.iter().enumerate() {
			let mut hits = [0usize; 1026];
			let mut active = [0usize; 256];
			let mut high = 0;
			for sample in fold {
				let value = usize::from(sample[k]);
				let base = value / 8;
				let remainder = value & 7;
				active[(value / 4).min(max)] += 1;
				if base < 1025 {
					hits[base] += usize::from(remainder <= 6);
					hits[base + 1] += usize::from(remainder >= 2);
					high = high.max(base + 1);
				}
			}
			let mut population = 0;
			for step in (3..=max).rev() {
				population += active[step];
				seen[f][step] = population;
				aligned[f][step] = (step..=high).step_by(step).map(|i| hits[i]).sum();
			}
		}
		let mut gains = [[0.0; 256]; 2];
		for step in 3..=max {
			if seen.iter().any(|fold| fold[step] < 12) {
				continue;
			}
			let prior = 1.7 / step as f64;
			for (f, gain) in gains.iter_mut().enumerate() {
				let other = 1 - f;
				let fit = (aligned[other][step] as f64 + 8.0 * prior) / (seen[other][step] as f64 + 8.0);
				gain[step] = evidence(seen[f][step], aligned[f][step], prior, fit);
			}
		}
		for (i, table) in tables.iter().enumerate() {
			for f in 0..2 {
				totals[f][i] += gains[f][table[k] as usize];
			}
		}
	}
	for (i, score) in totals[0].iter().enumerate() {
		let score = score.min(totals[1][i]);
		let q = FIRST_QUALITY + i as u8;
		if score > scores[0] {
			(qualities, scores) = ([q, qualities[0]], [score, scores[0]]);
		} else if score > scores[1] {
			(qualities[1], scores[1]) = (q, score);
		}
	}
	if grid == Some(0) && scores[0] < samples[0].len() as f64 {
		scores = [0.0; 2];
	}
	Ok((qualities, scores))
}

fn fit_samples(raw: &[u8], w: usize, h: usize, profile: Profile, chroma: bool) -> Result<[Vec<[u16; 64]>; 2]> {
	let channels = if chroma { 1..3 } else { 0..1 };
	let (dx, dy) = profile.steps(channels.start);
	let columns = w / (8 * dx);
	let blocks = columns * (h / (8 * dy));
	let count = blocks.min(FIT_BLOCKS / channels.len());
	let mut folds = [reserved(FIT_BLOCKS / 2)?, reserved(FIT_BLOCKS / 2)?];
	if count < 2 {
		return Ok(folds);
	}
	let mut index = 0;
	for c in channels {
		for i in 0..count {
			let at = (i as u64 * (blocks - 1) as u64 / (count - 1) as u64) as usize;
			let x0 = at % columns * 8;
			let y0 = at / columns * 8;
			let mut clipped = 0;
			let block = std::array::from_fn(|y| {
				std::array::from_fn(|x| {
					let mut value = if dx == 2 { (x & 1) as i32 } else { 0 };
					value += i32::from(dy == 2);
					for yy in 0..dy {
						for xx in 0..dx {
							let at = (((y0 + y) * dy + yy) * w + (x0 + x) * dx + xx) * 4;
							let p = &raw[at..][..3];
							clipped += usize::from(p.iter().any(|&v| !(2..=253).contains(&v)));
							value += component(p, c);
						}
					}
					value / (dx * dy) as i32 - 128
				})
			});
			if clipped <= dx * dy {
				folds[index & 1].push(forward(block).map(|v| v.unsigned_abs() as u16));
				index += 1;
			}
		}
	}
	Ok(folds)
}

fn lattice_votes(
	samples: &[[u16; 64]],
	frequency: usize,
	minimum: usize,
	proportion: usize,
) -> [u16; FIT_STEPS] {
	let mut hits = [0usize; 1029];
	let mut active = [0usize; FIT_STEPS];
	let mut high = 0;
	let mut even = 0;
	for row in samples {
		let v = usize::from(row[frequency]);
		active[(v / 4).min(FIT_STEPS - 1)] += 1;
		let base = v / 8;
		if base + 1 < hits.len() {
			hits[base] += usize::from(v % 8 <= 6);
			hits[base + 1] += usize::from(v % 8 >= 2);
			high = high.max(base + 1);
		}
		if v >= 8 && (v % 16).min(16 - v % 16) <= 5 {
			even += 1;
		}
	}
	let mut valid = [0; FIT_STEPS];
	let mut seen = 0;
	for step in (2..FIT_STEPS).rev() {
		seen += active[step];
		if seen < if step == 2 { 3 * minimum } else { minimum } {
			continue;
		}
		let support = if step == 2 { even } else { (step..=high).step_by(step).map(|j| hits[j]).sum() };
		if support * 100 >= proportion * seen {
			valid[step] = seen as u16;
		}
	}
	valid
}

fn fit_steps(samples: &[Vec<[u16; 64]>; 2], prior: [i32; 64]) -> ([u8; 64], usize) {
	let mut fit = [0; 64];
	let mut observed = 0;
	let mut sum = 0.0;
	let mut weights = 0.0;
	for (i, step) in fit.iter_mut().enumerate() {
		let a = lattice_votes(&samples[0], i, 40, 80);
		let b = lattice_votes(&samples[1], i, 25, 76);
		if let Some(j) = (2..FIT_STEPS).rev().find(|&j| a[j] != 0 && b[j] != 0) {
			*step = j as u8;
			let weight = f64::from(a[j] + b[j]).sqrt();
			sum += weight * (j as f64 / f64::from(prior[i])).ln();
			weights += weight;
			observed += 1;
		}
	}
	let scale = if observed >= 6 { (sum / weights).exp() } else { 1.0 };
	for (step, base) in fit.iter_mut().zip(prior) {
		if *step == 0 {
			*step = (f64::from(base) * scale).round().clamp(1.0, 255.0) as u8;
		}
	}
	(fit, observed)
}

#[derive(Clone, Copy)]
pub(crate) struct PhotoChoices {
	pub plans: [Option<Plan>; 4],
	pub compare_spatial: bool,
}

fn sample_crop(raw: &[u8], w: usize, h: usize, allow_palette: bool) -> Result<Vec<u8>> {
	let mut crop = filled(64 * 64 * 4, 0)?;
	for ty in 0..2 {
		let y = ((2 * ty + 1) * (h - 32) / 4) & !15;
		for tx in 0..2 {
			let x = ((2 * tx + 1) * (w - 32) / 4) & !15;
			for j in 0..32 {
				let src = ((y + j) * w + x) * 4;
				let dst = ((ty * 32 + j) * 64 + tx * 32) * 4;
				crop[dst..dst + 128].copy_from_slice(&raw[src..src + 128]);
			}
		}
	}
	if !allow_palette {
		for p in crop.chunks_exact_mut(4) {
			p[3] = 255;
		}
	}
	Ok(crop)
}

fn variable_alpha(raw: &[u8]) -> bool {
	raw.chunks_exact(4).any(|p| p[3] != raw[3])
}

pub(crate) fn choose(raw: &[u8], width: u32, height: u32) -> Result<PhotoChoices> {
	if width < 64 || height < 64 || raw.len() / 4 > MAX_PIXELS {
		return Ok(PhotoChoices { plans: [None; 4], compare_spatial: true });
	}
	let (w, h) = (width as usize, height as usize);
	let plans = candidate_plans(raw, w, h)?;
	let mut choices = choose_variant(raw, w, h, &plans)?;
	if choices.plans.iter().all(Option::is_none)
		&& raw.len() / 4 >= crate::FIT_PIXELS
		&& crate::repeat::should_offer(raw, w)
	{
		let (quality, evidence) = rank_qualities(raw, w, h, Some(0))?;
		if evidence[0] >= 32.0 {
			choices.compare_spatial = true;
			choices.plans[0] = Some(Profile { quality: quality[0], sampling: 2 }.into());
		}
	}
	Ok(choices)
}

fn edge_phases(raw: &[u8], length: usize, lines: usize, stride: usize, step: usize) -> [usize; 2] {
	let mut strength = [0u32; 8];
	let count = lines.min(256);
	let blocks = (length - 2) / 8;
	for row in 0..count {
		let first = row * (lines - 1) / (count - 1) * stride;
		for block in (0..blocks).step_by((blocks / 64).max(1)) {
			let base = first + 8 * block * step + 1;
			for (k, total) in strength.iter_mut().enumerate() {
				let at = base + k * step;
				*total += u32::from(raw[at].abs_diff(raw[at + step]).min(8));
			}
		}
	}
	let mut offsets = [1, 2, 3, 4, 5, 6, 7, 0];
	offsets.sort_unstable_by_key(|&x| std::cmp::Reverse(strength[(x + 7) % 8]));
	[offsets[0], offsets[1]]
}

pub(crate) fn aligned(
	raw: &[u8],
	w: usize,
	h: usize,
	workers: usize,
	mut limit: usize,
) -> Result<Option<Vec<u8>>> {
	let mut best = (0., 0, 0);
	let mut second = 0.0;
	let xs = edge_phases(raw, w, h, w * 4, 4);
	let ys = edge_phases(raw, h, w, 4, w * 4);
	for k in ys.into_iter().flat_map(|y| xs.map(|x| x + 8 * y)).filter(|&k| k != 0) {
		let (q, score) = rank_qualities(raw, w, h, Some(k))?;
		if score[0] > best.0 {
			second = best.0;
			best = (score[0], q[0], k);
		} else if score[0] > second {
			second = score[0];
		}
	}
	let (score, quality, offset) = best;
	if score < 128.0 || score < 2.0 * second {
		return Ok(None);
	}
	let mut smallest = None;
	for k in 0..4 {
		let dx = (8 - offset % 8) % 8 + 8 * (k % 2);
		let dy = (8 - offset / 8) % 8 + 8 * (k / 2);
		let (width, height) = (w + dx, h + dy);
		if width * height > MAX_PIXELS {
			continue;
		}
		let stride = width * 4;
		let mut pixels = filled(stride * height, 0)?;
		for (dest, row) in
			pixels[dy * stride..].chunks_exact_mut(stride).zip(raw.as_chunks::<4>().0.chunks_exact(w))
		{
			let dst = dest.as_chunks_mut::<4>().0;
			dst[..dx].fill(row[0]);
			dst[dx..].copy_from_slice(row);
			for p in dst {
				p[3] = 255;
			}
		}
		for i in 0..dy {
			pixels.copy_within(dy * stride..(dy + 1) * stride, i * stride);
		}
		let width = width as u32;
		let height = height as u32;
		let plans = choose(&pixels, width, height)?.plans;
		let fallback = plans.iter().all(Option::is_none).then_some(Profile { quality, sampling: 2 }.into());
		for plan in plans.into_iter().flatten().chain(fallback) {
			if let Some(mut body) = encode(&pixels, width, height, workers, plan)?
				&& body.len() + 1 < limit
			{
				body.try_reserve(1).map_err(|_| Error::Allocation)?;
				body.push((dy * 16 + dx) as u8);
				limit = body.len();
				smallest = Some(body);
			}
		}
	}
	Ok(smallest)
}

pub(crate) fn restore_aligned(source: &[u8], width: u32, height: u32, workers: usize) -> Result<Vec<u8>> {
	let (&offset, body) = source.split_last().ok_or(Error::Invalid)?;
	let (dx, dy) = (u32::from(offset & 15), u32::from(offset >> 4));
	let w = width.checked_add(dx).ok_or(Error::Limit)?;
	let h = height.checked_add(dy).ok_or(Error::Limit)?;
	if width < 64 || height < 64 {
		return Err(Error::Invalid);
	}
	let mut pixels = decode(body, w, h, workers)?;
	let stride = width as usize * 4;
	for row in 0..height as usize {
		let start = 4 * ((row + dy as usize) * w as usize + dx as usize);
		pixels.copy_within(start..start + stride, row * stride);
	}
	pixels.truncate(stride * height as usize);
	Ok(pixels)
}

fn candidate_plans(raw: &[u8], w: usize, h: usize) -> Result<Vec<Plan>> {
	let (qualities, evidence) = rank_qualities(raw, w, h, None)?;
	let prior = Profile { quality: if evidence[0] < 32.0 { 75 } else { qualities[0] }, sampling: 0 };
	let fitted = if w * h >= 1 << 15 {
		let (luma, observed) = fit_steps(&fit_samples(raw, w, h, prior, false)?, prior.quantization(0));
		(observed >= 12).then_some(luma)
	} else {
		None
	};
	if evidence[0] < 32.0 && fitted.is_none() {
		return Ok(Vec::new());
	}
	let mut plans = reserved(9)?;
	if evidence[0] >= 32.0 {
		for (i, quality) in qualities.into_iter().enumerate() {
			if evidence[i] >= evidence[0] * 0.6 {
				for sampling in 0..=2 {
					plans.push(Profile { quality, sampling }.into());
				}
			}
		}
	}
	if let Some(luma) = fitted {
		for sampling in 0..=2 {
			let profile = Profile { sampling, ..prior };
			let (chroma, _) = fit_steps(&fit_samples(raw, w, h, profile, true)?, profile.quantization(1));
			plans.push(Plan { profile, table: Some([luma, chroma]), ..profile.into() });
		}
	}
	Ok(plans)
}

fn choose_variant(raw: &[u8], w: usize, h: usize, plans: &[Plan]) -> Result<PhotoChoices> {
	if plans.is_empty() {
		return Ok(PhotoChoices { plans: [None; 4], compare_spatial: true });
	}
	let allow_palette = !variable_alpha(raw);
	let crop = sample_crop(raw, w, h, allow_palette)?;
	let plain = crate::encode_spatial(64, 64, &crop, 1, 0)?.len();
	let price = |pixels: &[u8], width, plan, keep_alpha| -> Result<[usize; 2]> {
		let part = encode_part(pixels, width, 1, plan, keep_alpha, allow_palette)?;
		let basis = 20 + body_overhead(plan, 1) + part.basis.len();
		Ok([part.plain_bytes, part.correction.len()].map(|len| basis + len))
	};
	let mut choices = [[(plain, None), (usize::MAX, None)]; 2];
	for &plan in plans {
		for (best, score) in choices.iter_mut().zip(price(&crop, 64, plan, false)?) {
			if score < best[0].0 {
				*best = [(score, Some(plan)), best[0]];
			} else if score < best[1].0 {
				best[1] = (score, Some(plan));
			}
		}
	}
	let rows = crate::FIT_PIXELS.div_ceil(w).next_multiple_of(16).min(h);
	let first = ((h - rows) / 2) & !15;
	let stripe = &raw[first * w * 4..][..rows * w * 4];
	let keep_alpha = !allow_palette && variable_alpha(stripe);
	let stripe_price = |plan| price(stripe, w as u32, plan, keep_alpha);
	let mut plans = [None; 4];
	let compare_spatial = choices[0][0].0 + plain.div_ceil(20) >= plain;
	let mut previous = None;
	for (arm, mut best) in choices.into_iter().enumerate() {
		let nearby = best[1].0.saturating_sub(best[0].0) <= 16;
		if w <= 8192
			&& let Some(plan) = best[0].1
			&& let Some(recovered) = plan.with_recovery()
		{
			let (baseline, candidate) = if let Some((_, old, new)) = previous.filter(|(p, _, _)| *p == plan) {
				(old, new)
			} else {
				(stripe_price(plan)?, stripe_price(recovered)?)
			};
			previous = Some((plan, baseline, candidate));
			if candidate[arm] + 8 < baseline[arm] {
				best[0].1 = Some(recovered);
			}
		}
		for (slot, offer) in [best[0].1, if nearby { best[1].1 } else { None }].into_iter().enumerate() {
			let index = 2 * arm + slot;
			if offer.is_some() && !plans[..index].contains(&offer) {
				plans[index] = offer;
			}
		}
	}
	Ok(PhotoChoices { plans, compare_spatial })
}

impl Plane {
	fn new(width: usize, height: usize, profile: Profile, channel: usize) -> Result<Self> {
		let (dx, dy) = profile.steps(channel);
		let width = width.div_ceil(dx);
		let height = height.div_ceil(dy);
		let pitch = width.next_multiple_of(8);
		Ok(Self { width, height, pitch, dx, dy, data: filled(pitch * height.next_multiple_of(8), 0)? })
	}

	fn place(&mut self, x: usize, y: usize, block: [[u8; 8]; 8]) {
		for (i, row) in block.iter().enumerate() {
			let start = (y + i) * self.pitch + x;
			self.data[start..start + 8].copy_from_slice(row);
		}
	}

	fn row(&self, y: usize) -> &[u8] {
		&self.data[y * self.pitch..][..self.width]
	}

	fn expanded<'a>(&'a self, y: usize, out: &'a mut [u8], vertical: &mut [u16]) -> &'a [u8] {
		let near_y = y / self.dy;
		let near = self.row(near_y);
		if self.dx == 1 {
			return near;
		}
		let pairs = out[..near.len() * 2].chunks_exact_mut(2);
		if near.len() <= 2 {
			for (&value, pair) in near.iter().zip(pairs) {
				pair.fill(value);
			}
		} else if self.dy == 1 {
			for (i, (&value, pair)) in near.iter().zip(pairs).enumerate() {
				let center = 3 * u16::from(value);
				let left = u16::from(near[i.saturating_sub(1)]);
				let right = u16::from(near[(i + 1).min(near.len() - 1)]);
				pair[0] = ((center + left + 1) >> 2) as u8;
				pair[1] = ((center + right + 2) >> 2) as u8;
			}
		} else {
			let far_y = if y & 1 == 0 { near_y.saturating_sub(1) } else { (near_y + 1).min(self.height - 1) };
			let far = self.row(far_y);
			let filtered = &mut vertical[..near.len()];
			for ((v, &a), &b) in filtered.iter_mut().zip(near).zip(far) {
				*v = 3 * u16::from(a) + u16::from(b);
			}
			for (i, (&value, pair)) in filtered.iter().zip(pairs).enumerate() {
				let center = 3 * value;
				let left = filtered[i.saturating_sub(1)];
				let right = filtered[(i + 1).min(filtered.len() - 1)];
				pair[0] = ((center + left + 8) >> 4) as u8;
				pair[1] = ((center + right + 7) >> 4) as u8;
			}
		}
		out
	}
}

fn for_each_estimate<const RESTORE: bool>(
	planes: &[Plane; 3],
	width: usize,
	pixels: &mut [u8],
	workers: usize,
	alpha: Option<u8>,
) -> Result<()> {
	let stride = width * 4;
	let height = pixels.len() / stride;
	let workers = workers.clamp(1, 16).min((pixels.len() / (1 << 20)).max(1)).min(height);
	if workers == 1 {
		return estimate_rows::<RESTORE>(planes, width, pixels, 0, alpha);
	}
	let rows = height.div_ceil(workers);
	parallel_batch(
		pixels.chunks_mut(rows * stride).enumerate(),
		|(i, batch)| estimate_rows::<RESTORE>(planes, width, batch, i * rows, alpha),
		|()| {},
	)
}

fn estimate_rows<const RESTORE: bool>(
	planes: &[Plane; 3],
	width: usize,
	pixels: &mut [u8],
	first_y: usize,
	alpha: Option<u8>,
) -> Result<()> {
	let mut cb_row = filled(width.next_multiple_of(2), 0)?;
	let mut cr_row = filled(width.next_multiple_of(2), 0)?;
	let mut filtered = filled(width.div_ceil(2), 0)?;
	for (row, out) in pixels.chunks_exact_mut(width * 4).enumerate() {
		let y = first_y + row;
		let luma = planes[0].row(y);
		let cb = planes[1].expanded(y, &mut cb_row, &mut filtered);
		let cr = planes[2].expanded(y, &mut cr_row, &mut filtered);
		#[cfg(target_arch = "x86_64")]
		let start = if RESTORE { simd::restore_row(out, luma, cb, cr, alpha) } else { 0 };
		#[cfg(not(target_arch = "x86_64"))]
		let start = 0;
		for (((pixel, &yy), &cb), &cr) in
			out[start * 4..].chunks_exact_mut(4).zip(&luma[start..]).zip(&cb[start..]).zip(&cr[start..])
		{
			let cb = i32::from(cb) - 128;
			let cr = i32::from(cr) - 128;
			let estimate = [91881 * cr, -22554 * cb - 46802 * cr, 116130 * cb]
				.map(|delta| (i32::from(yy) + ((delta + 32768) >> 16)).clamp(0, 255) as u8);
			for (channel, predicted) in pixel[..3].iter_mut().zip(estimate) {
				*channel = if RESTORE {
					channel.wrapping_add(predicted).wrapping_sub(128)
				} else {
					channel.wrapping_sub(predicted).wrapping_add(128)
				};
			}
			if let Some(alpha) = alpha {
				pixel[3] = alpha;
			}
		}
	}
	Ok(())
}

fn input_plane(raw: &[u8], width: usize, height: usize, channel: usize, dst: &mut Plane) {
	let pixels = raw.as_chunks::<4>().0;
	let output = dst.data.chunks_exact_mut(dst.pitch).take(dst.height);
	if dst.dx == 1 {
		for (src, out) in pixels.chunks_exact(width).zip(output) {
			for (p, v) in src.iter().zip(out) {
				*v = component(p, channel) as u8;
			}
		}
		return;
	}
	let dy = dst.dy;
	let pair = |pair: &[[u8; 4]]| component(&pair[0], channel) + component(&pair[pair.len() - 1], channel);
	for (y, out) in output.enumerate() {
		let row = |i: usize| &pixels[i * width..][..width];
		let top = row(y * dy).chunks(2);
		if dy == 1 {
			for (x, (p, v)) in top.zip(out).enumerate() {
				*v = ((pair(p) + (x & 1) as i32) >> 1) as u8;
			}
		} else {
			let bottom = row((y * 2 + 1).min(height - 1)).chunks(2);
			for (x, ((p, q), v)) in top.zip(bottom).zip(out).enumerate() {
				*v = ((pair(p) + pair(q) + 1 + (x & 1) as i32) >> 2) as u8;
			}
		}
	}
}

fn undo_chroma_average(dst: &mut Plane) -> Result<()> {
	const UNIT: i32 = 256;
	let line = dst.width.max(dst.height);
	let mut samples = filled(dst.width * dst.height, 0i32)?;
	let mut source = filled(line, 0i32)?;
	let mut estimate = filled(line, 0i32)?;
	let mut next = filled(line, 0i32)?;
	for y in 0..dst.height {
		let row = &mut samples[y * dst.width..][..dst.width];
		for (q, &v) in row.iter_mut().zip(dst.row(y)) {
			*q = i32::from(v) * UNIT;
		}
	}
	let mut solve = |offset: usize, stride: usize, size: usize| {
		for i in 0..size {
			source[i] = samples[offset + i * stride];
		}
		estimate[..size].copy_from_slice(&source[..size]);
		for _ in 0..4 {
			for i in 0..size {
				let left = estimate[i.saturating_sub(1)];
				let right = estimate[(i + 1).min(size - 1)];
				next[i] = (8 * source[i] - left - right).div_euclid(6);
			}
			std::mem::swap(&mut estimate, &mut next);
		}
		for i in 0..size {
			samples[offset + i * stride] = estimate[i];
		}
	};
	for y in 0..dst.height {
		solve(y * dst.width, 1, dst.width);
	}
	if dst.dy == 2 && dst.height > 1 {
		for x in 0..dst.width {
			solve(x, dst.width, dst.height);
		}
	}
	for (y, row) in samples.chunks_exact(dst.width).enumerate() {
		let out = &mut dst.data[y * dst.pitch..][..dst.width];
		for (value, &q) in out.iter_mut().zip(row) {
			*value = ((q + UNIT / 2).div_euclid(UNIT)).clamp(0, 255) as u8;
		}
	}
	Ok(())
}

fn context(channel: usize, i: usize) -> usize {
	usize::from(channel != 0) * 8 + (i / 8 + i % 8).min(7)
}

struct Part {
	basis: Vec<u8>,
	correction: Vec<u8>,
	plain_bytes: usize,
	sparse: bool,
}

impl Part {
	fn basis_length(&self) -> Result<u32> {
		let length = u32::try_from(self.basis.len()).map_err(|_| Error::Limit)?;
		if length >= SPARSE_LENGTH {
			return Err(Error::Limit);
		}
		Ok(length | if self.sparse { SPARSE_LENGTH } else { 0 })
	}
}

fn body_overhead(plan: Plan, parts: usize) -> usize {
	7 + 128 * usize::from(plan.table.is_some()) + 8 * parts * usize::from(parts > 1)
}

fn output_body(plan: Plan, alpha: Option<u8>, rows: usize, packets: Vec<Part>) -> Result<Vec<u8>> {
	let split = packets.len() > 1;
	let overhead = body_overhead(plan, packets.len());
	let size = packets.iter().map(|part| part.basis.len() + part.correction.len()).sum::<usize>();
	let mut body = reserved(overhead + size)?;
	let quality = plan.profile.quality | if plan.table.is_some() { CUSTOM_TABLE } else { 0 };
	body.extend_from_slice(&[
		quality,
		plan.profile.sampling
			| if split { STRIPS } else { 0 }
			| if alpha.is_none() { VARIABLE_ALPHA } else { 0 },
		alpha.unwrap_or(255),
	]);
	let count =
		if split { u32::try_from(rows).map_err(|_| Error::Limit)? } else { packets[0].basis_length()? };
	body.extend_from_slice(&count.to_le_bytes());
	if let Some(table) = plan.table {
		body.extend_from_slice(table.as_flattened());
	}
	for part in packets {
		if split {
			body.extend_from_slice(&part.basis_length()?.to_le_bytes());
			body.extend_from_slice(
				&u32::try_from(part.correction.len()).map_err(|_| Error::Limit)?.to_le_bytes(),
			);
		}
		body.extend_from_slice(&part.basis);
		body.extend_from_slice(&part.correction);
	}
	Ok(body)
}

fn plane_set(width: usize, height: usize, profile: Profile) -> Result<[Plane; 3]> {
	Ok([
		Plane::new(width, height, profile, 0)?,
		Plane::new(width, height, profile, 1)?,
		Plane::new(width, height, profile, 2)?,
	])
}

pub(crate) fn encode(
	raw: &[u8],
	width: u32,
	height: u32,
	workers: usize,
	plan: Plan,
) -> Result<Option<Vec<u8>>> {
	if !plan.profile.valid() || width < 8 || height < 8 || raw.len() / 4 > MAX_PIXELS {
		return Ok(None);
	}
	let alpha = (!variable_alpha(raw)).then_some(raw[3]);
	let height = height as usize;
	let jobs = if raw.len() / 4 >= 512 * 1024 && height >= 128 { workers.clamp(1, 4) } else { 1 };
	let rows = height.div_ceil(jobs).next_multiple_of(16);
	let parts = raw.chunks(rows * width as usize * 4);
	let inner_workers = if parts.len() == 1 { workers } else { 1 };
	let mut packets = reserved(parts.len())?;
	parallel_batch(
		parts,
		|part| encode_part(part, width, inner_workers, plan, alpha.is_none(), true),
		|packet| packets.push(packet),
	)?;
	Ok(Some(output_body(plan, alpha, rows, packets)?))
}

struct CoefficientEvents {
	events: Vec<u16>,
	counts: [[u32; SYMBOLS]; CONTEXTS],
	sparse: bool,
}

impl CoefficientEvents {
	fn new(capacity: usize, sparse: bool) -> Result<Self> {
		Ok(Self { events: reserved(capacity)?, counts: [[0; SYMBOLS]; CONTEXTS], sparse })
	}

	fn block(&mut self, coefficients: &[i32; 64], channel: usize, dc: i32) -> Result<()> {
		const MAX_EVENTS: usize = 64 * 3;
		if self.events.capacity() - self.events.len() < MAX_EVENTS {
			self.events
				.try_reserve_exact((self.events.len() / 16).max(MAX_EVENTS))
				.map_err(|_| Error::Allocation)?;
		}
		let sparse = self.sparse;
		let mut push = |context: usize, symbol: u16| {
			self.counts[context][usize::from(symbol)] += 1;
			self.events.push((context as u16) << 9 | symbol);
		};
		let mut pos = 0;
		while pos < 64 {
			let i = if sparse { ZIGZAG[pos] } else { pos };
			let value = coefficients[i];
			let ctx = context(channel, i);
			if sparse && pos != 0 && value == 0 {
				let end = ZIGZAG[pos..].iter().position(|&at| coefficients[at] != 0);
				let Some(length) = end else {
					push(ctx, END_BLOCK);
					break;
				};
				if length >= 2 {
					push(ctx, ZERO_RUN + length as u16 - 1);
					pos += length;
					continue;
				}
			}
			let delta = if i == 0 { value - dc } else { value };
			let code = ((delta << 1) ^ (delta >> 31)) as u16;
			if code >= if sparse { END_BLOCK } else { ESCAPE } {
				push(ctx, ESCAPE);
				push(16, code & 255);
				push(17, code >> 8);
			} else {
				push(ctx, code);
			}
			pos += 1;
		}

		Ok(())
	}

	fn prepare(self) -> Result<CoefficientBasis> {
		let encoder = EventEncoder::new(&[], &self.counts)?;
		Ok(CoefficientBasis { events: self.events, encoder, sparse: self.sparse })
	}
}

struct CoefficientBasis {
	events: Vec<u16>,
	encoder: EventEncoder,
	sparse: bool,
}

impl CoefficientBasis {
	fn pack(self) -> Result<(Vec<u8>, bool)> {
		let data = self.encoder.pack(self.events.len(), self.events.iter().rev().copied())?;
		Ok((data, self.sparse))
	}
}

fn choose_basis(dense: CoefficientEvents, sparse: CoefficientEvents) -> Result<(Vec<u8>, bool)> {
	let dense = dense.prepare()?;
	let sparse = sparse.prepare()?;
	let (first, second) = if sparse.encoder.lower_bound() < dense.encoder.lower_bound() {
		(sparse, dense)
	} else {
		(dense, sparse)
	};
	let best = first.pack()?;
	if second.encoder.lower_bound() < best.0.len() {
		let backup = second.pack()?;
		if backup.0.len() < best.0.len() {
			return Ok(backup);
		}
	}
	Ok(best)
}

fn encode_part(
	raw: &[u8],
	width: u32,
	workers: usize,
	plan: Plan,
	keep_alpha: bool,
	allow_palette: bool,
) -> Result<Part> {
	let height = (raw.len() / (width as usize * 4)) as u32;
	let (w, h) = (width as usize, height as usize);
	let mut planes = plane_set(w, h, plan.profile)?;
	let words = planes.iter().map(|p| p.data.len()).sum::<usize>();
	let mut dense = CoefficientEvents::new(words, false)?;
	let mut sparse = CoefficientEvents::new(words.div_ceil(2), true)?;
	let render = renderer::<false>();
	for (channel, plane) in planes.iter_mut().enumerate() {
		input_plane(raw, w, h, channel, plane);
		if plan.recover && plane.dx == 2 && plane.width > 2 {
			undo_chroma_average(plane)?;
		}
		let steps = plan.steps(channel);
		let reciprocals = reciprocals(steps);
		for y in (0..plane.height).step_by(8) {
			let mut dc = 0;
			for x in (0..plane.width).step_by(8) {
				let block = std::array::from_fn(|j| {
					std::array::from_fn(|i| {
						i32::from(
							plane.data
								[(y + j).min(plane.height - 1) * plane.pitch + (x + i).min(plane.width - 1)],
						) - 128
					})
				});
				let coefficients = quantize(block, &steps, &reciprocals);
				dense.block(&coefficients, channel, dc)?;
				sparse.block(&coefficients, channel, dc)?;
				dc = coefficients[0];
				plane.place(x, y, render(&coefficients, &steps));
			}
		}
	}
	let (basis, sparse) = choose_basis(dense, sparse)?;
	let mut correction = reserved(raw.len())?;
	correction.extend_from_slice(raw);
	for_each_estimate::<false>(&planes, w, &mut correction, workers, (!keep_alpha).then_some(255))?;
	let checksum = crate::crc(&correction);
	let mut packet = crate::encode_spatial(width, height, &correction, workers, checksum)?;
	let plain_bytes = packet.len();
	if allow_palette
		&& !keep_alpha
		&& let Some(coded) = correction::encode(&correction, plain_bytes.saturating_sub(20))?
	{
		packet = crate::frame(width, height, correction::LAYOUT, checksum, &coded)?;
	}
	Ok(Part { basis, correction: packet, plain_bytes, sparse })
}

fn decode_basis(basis: &[u8], w: usize, h: usize, plan: Plan, sparse: bool) -> Result<[Plane; 3]> {
	let mut symbols = Symbols::open(basis, CONTEXTS)?;
	let mut planes = plane_set(w, h, plan.profile)?;
	let render = renderer::<true>();
	for (channel, plane) in planes.iter_mut().enumerate() {
		let steps = plan.steps(channel);
		let order = if sparse { ZIGZAG } else { std::array::from_fn(|i| i) };
		let contexts = order.map(|i| context(channel, i));
		let stop = if sparse { END_BLOCK } else { ESCAPE };
		for y in (0..plane.height).step_by(8) {
			let mut dc = 0;
			for x in (0..plane.width).step_by(8) {
				let mut coefficients = [0; 64];
				let mut pos = 0;
				while pos < 64 {
					if pos != 0
						&& let Some(four) = contexts[pos..].first_chunk::<4>()
						&& let Some(codes) = symbols.next_four_packed(*four, stop)?
					{
						for (i, code) in order[pos..pos + 4].iter().copied().zip(codes) {
							let value = i32::from(code >> 1) ^ -i32::from(code & 1);
							if (value * steps[i]).abs() > 2048 {
								return Err(Error::Invalid);
							}
							coefficients[i] = value;
						}
						pos += 4;
						continue;
					}
					let i = order[pos];
					let mut code = symbols.next(contexts[pos])?;
					if sparse && (END_BLOCK..ESCAPE).contains(&code) {
						if pos == 0 {
							return Err(Error::Invalid);
						}
						if code == END_BLOCK {
							break;
						}
						pos += usize::from(code - ZERO_RUN) + 1;
						if pos > 64 {
							return Err(Error::Invalid);
						}
						continue;
					}
					if code == ESCAPE {
						let low = symbols.next(16)?;
						let high = symbols.next(17)?;
						if low > 255 || high > 31 {
							return Err(Error::Invalid);
						}
						code = low | (high << 8);
					}
					let delta = i32::from(code >> 1) ^ -i32::from(code & 1);
					let value = if i == 0 {
						dc += delta;
						dc
					} else {
						delta
					};
					if (value * steps[i]).abs() > 2048 {
						return Err(Error::Invalid);
					}
					coefficients[i] = value;
					pos += 1;
				}
				plane.place(x, y, render(&coefficients, &steps));
			}
		}
	}
	symbols.finish()?;
	Ok(planes)
}

pub(crate) fn decode(mut body: &[u8], width: u32, height: u32, workers: usize) -> Result<Vec<u8>> {
	let w = width as usize;
	let h = height as usize;
	let pixels = w.checked_mul(h).ok_or(Error::Limit)?;
	if pixels > MAX_PIXELS || w < 8 || h < 8 {
		return Err(Error::Limit);
	}
	let encoded_quality = byte(&mut body)?;
	let sampling = byte(&mut body)?;
	let profile =
		Profile { quality: encoded_quality & !CUSTOM_TABLE, sampling: sampling & !(STRIPS | VARIABLE_ALPHA) };
	if !profile.valid() {
		return Err(Error::Invalid);
	}
	let alpha = byte(&mut body)?;
	let alpha = (sampling & VARIABLE_ALPHA == 0).then_some(alpha);
	let length = word(&mut body)?;
	let count = length as usize;
	let table = if encoded_quality & CUSTOM_TABLE != 0 {
		let data = take(&mut body, 128)?;
		if data.contains(&0) {
			return Err(Error::Invalid);
		}
		Some(data.as_chunks::<64>().0.try_into().map_err(|_| Error::Invalid)?)
	} else {
		None
	};
	let plan = Plan { table, ..profile.into() };
	let workers = workers.clamp(1, 16);
	if sampling & STRIPS == 0 {
		let basis = take(&mut body, (length & !SPARSE_LENGTH) as usize)?;
		let mut rgba = filled(pixels * 4, 0)?;
		decode_part((basis, body), width, &mut rgba, workers, plan, alpha, length & SPARSE_LENGTH != 0)?;
		return Ok(rgba);
	}
	if count == 0 || count >= h || !count.is_multiple_of(16) || h.div_ceil(count) > body.len() / 8 {
		return Err(Error::Invalid);
	}
	let mut rgba = filled(pixels * 4, 0)?;
	let strip_bytes = count * w * 4;
	for batch in rgba.chunks_mut(strip_bytes.saturating_mul(workers)) {
		let parts = batch.chunks_mut(strip_bytes).map(|dest| -> Result<_> {
			let basis_len = word(&mut body)?;
			let correction_len = word(&mut body)? as usize;
			let basis = take(&mut body, (basis_len & !SPARSE_LENGTH) as usize)?;
			let correction = take(&mut body, correction_len)?;
			Ok(((basis, correction), dest, basis_len & SPARSE_LENGTH != 0))
		});
		parallel_batch(
			parts,
			|part| {
				let (streams, dest, sparse) = part?;
				decode_part(streams, width, dest, 1, plan, alpha, sparse)
			},
			|()| {},
		)?;
	}
	if !body.is_empty() {
		return Err(Error::Invalid);
	}
	Ok(rgba)
}

fn decode_part(
	(basis, correction): (&[u8], &[u8]),
	width: u32,
	rgba: &mut [u8],
	workers: usize,
	plan: Plan,
	alpha: Option<u8>,
	sparse: bool,
) -> Result<()> {
	let w = width as usize;
	let h = rgba.len() / (w * 4);
	let height = h as u32;
	let planes = if workers > 1 && rgba.len() >= 65_536 * 4 {
		thread::scope(|scope| {
			let task = thread::Builder::new()
				.spawn_scoped(scope, move || decode_basis(basis, w, h, plan, sparse))
				.map_err(|_| Error::Worker)?;
			let repaired = crate::decode_correction(correction, rgba, width, height, workers - 1);
			let decoded = task.join().map_err(|_| Error::Worker)?;
			repaired?;
			decoded
		})?
	} else {
		crate::decode_correction(correction, rgba, width, height, workers)?;
		decode_basis(basis, w, h, plan, sparse)?
	};
	for_each_estimate::<true>(&planes, w, rgba, workers, alpha)
}

pub(crate) mod regions {
	use crate::{CONTEXTS, EventEncoder, Result, SYMBOLS, filled, reserved, reverse_planes, take};

	pub(crate) const FLAG: u8 = 16;
	pub(crate) const SIDE: usize = 32;
	pub(crate) fn context_offset(channels: usize) -> usize {
		channels.next_power_of_two() * CONTEXTS
	}

	#[derive(Clone, Copy)]
	struct Grid {
		width: usize,
		columns: usize,
		tiles: usize,
	}

	impl Grid {
		fn new(width: usize, height: usize) -> Self {
			let columns = width.div_ceil(SIDE);
			Self { width, columns, tiles: columns * height.div_ceil(SIDE) }
		}
	}

	fn tile_labels(events: &[u16], channels: usize, grid: Grid) -> Result<Vec<u8>> {
		let row_stride = grid.width * channels;
		let mut tiles = filled(grid.tiles, (0u32, 0u32))?;
		let mut sum = 0u32;
		let mut samples = 0u32;
		for (y, row) in events.chunks_exact(row_stride).enumerate().step_by(4) {
			let base = y / SIDE * grid.columns;
			for (x, chunk) in row.chunks(SIDE * channels).enumerate() {
				let start = (x + y / 4) & 3;
				let (weight, count) = &mut tiles[base + x];
				for pixel in chunk.chunks_exact(channels).skip(start).step_by(4) {
					for &event in pixel {
						let v = event as u8;
						let bits = u8::BITS - v.min(v.wrapping_neg()).leading_zeros();
						*weight += bits;
						sum += bits;
						*count += 1;
						samples += 1;
					}
				}
			}
		}
		let mut labels = reserved(grid.tiles)?;
		labels.extend(tiles.into_iter().map(|(weight, count)| {
			u8::from(u64::from(weight) * u64::from(samples) > u64::from(sum) * u64::from(count))
		}));
		Ok(labels)
	}

	pub(crate) fn encode(
		events: &mut [u16],
		width: usize,
		channels: usize,
		header: &[u8],
		limit: usize,
		split_rows: bool,
	) -> Result<Option<Vec<u8>>> {
		let Some(encoder) = prepare(events, width, channels, header)? else {
			return Ok(None);
		};
		if encoder.lower_bound() >= limit {
			return Ok(None);
		}
		let packet = if split_rows {
			encoder.pack_rows(events, width, channels, 0)?
		} else {
			encoder.pack(events.len(), reverse_planes(events, channels))?
		};
		Ok((packet.len() < limit).then_some(packet))
	}

	pub(crate) fn prepare(
		events: &mut [u16],
		width: usize,
		channels: usize,
		header: &[u8],
	) -> Result<Option<EventEncoder>> {
		let raster = events.len() / channels;
		if raster < 2 * crate::FIT_PIXELS {
			return Ok(None);
		}
		let grid = Grid::new(width, raster / width);
		let map = tile_labels(events, channels, grid)?;
		if !map.iter().any(|&label| label != map[0]) {
			return Ok(None);
		}
		let context_offset = context_offset(channels);
		let event_offset = (context_offset as u16) << 9;
		let mut counts = filled(context_offset + channels * CONTEXTS, [0; SYMBOLS])?;
		for (y, row) in events.chunks_exact_mut(width * channels).enumerate() {
			let row_tile = y / SIDE * grid.columns;
			for (x, row) in row.chunks_mut(SIDE * channels).enumerate() {
				let offset = u16::from(map[row_tile + x]) * event_offset;
				for symbol in row {
					*symbol |= offset;
					counts[usize::from(*symbol >> 9)][usize::from(*symbol & 511)] += 1;
				}
			}
		}
		let mut prefix = reserved(header.len() + map.len().div_ceil(8))?;
		prefix.extend_from_slice(header);
		prefix[0] |= FLAG;
		for labels in map.chunks(8) {
			prefix.push(labels.iter().enumerate().fold(0, |v, (i, &label)| v | (label << i)));
		}
		Ok(Some(EventEncoder::new(&prefix, &counts)?))
	}

	pub(crate) struct Regions<'a> {
		grid: Grid,
		labels: &'a [u8],
	}

	impl<'a> Regions<'a> {
		pub(crate) fn open(source: &mut &'a [u8], width: usize, height: usize) -> Result<Self> {
			let grid = Grid::new(width, height);
			let labels = take(source, grid.tiles.div_ceil(8))?;
			Ok(Self { grid, labels })
		}

		pub(crate) fn segment(&self, at: usize) -> (usize, usize) {
			let x = at % self.grid.width;
			let y = at / self.grid.width;
			let tile = y / SIDE * self.grid.columns + x / SIDE;
			let end = at + (SIDE - x % SIDE).min(self.grid.width - x);
			(end, usize::from((self.labels[tile / 8] >> (tile % 8)) & 1))
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{crc, decode, encode_photo_plan};

	#[test]
	fn photo_basis_restores_odd_edges_for_each_sampling() {
		let (w, h) = (37, 31);
		let rgba: Vec<u8> = (0..h)
			.flat_map(|y| {
				(0..w).flat_map(move |x| [(x * 11 + y * 3) as u8, (x + y * 9) as u8, (x * y) as u8, 128])
			})
			.collect();
		for sampling in 0..=2 {
			for quality in [1, 75, 100] {
				let plan = Profile { quality, sampling }.into();
				let frame = encode_photo_plan(w, h, &rgba, 2, plan, crc(&rgba)).unwrap().unwrap();
				assert_eq!(decode(&frame, (w * h) as usize, 2).unwrap().rgba, rgba);
			}
		}
	}

	#[test]
	fn photo_strips_decode_into_disjoint_odd_sized_regions() {
		let (width, height) = (1026, 513);
		let source: Vec<_> = (0..width * height)
			.flat_map(|i| [i as u8, (i >> 3) as u8, (i >> 5) as u8, (i / 1024) as u8])
			.collect();
		let plan = Plan { table: Some([[5; 64]; 2]), ..Profile { quality: 94, sampling: 2 }.into() };
		let frame = encode_photo_plan(width, height, &source, 4, plan, crc(&source)).unwrap().unwrap();
		assert_eq!(frame[21], 194);
		let pixels = source.len() / 4;
		for workers in [1, 3, 4] {
			assert_eq!(decode(&frame, pixels, workers).unwrap().rgba, source);
		}
		assert!(decode(&frame[..frame.len() - 1], pixels, 4).is_err());
	}
}

pub(crate) mod correction {
	use crate::{Error, EventEncoder, Result, SYMBOLS, Symbols, byte, reserved, take};
	use std::cmp::Reverse;

	pub(crate) const LAYOUT: u32 = u32::MAX - 7;
	const SIDE: usize = 15;
	const COLORS: usize = SIDE * SIDE * SIDE;
	const MAX_PALETTE: usize = 63;
	const ESCAPE: u16 = MAX_PALETTE as u16;
	const CONTEXTS: usize = 4;

	fn index([r, g, b, _]: [u8; 4]) -> Option<usize> {
		let [r, g, b] = [r, g, b].map(|c| usize::from(c.wrapping_sub(121)));
		(r < SIDE && g < SIDE && b < SIDE).then_some((r * SIDE + g) * SIDE + b)
	}

	fn rgb(index: usize) -> [u8; 4] {
		[
			(121 + index / (SIDE * SIDE)) as u8,
			(121 + index / SIDE % SIDE) as u8,
			(121 + index % SIDE) as u8,
			255,
		]
	}

	fn component_codes([r, g, b, _]: [u8; 4]) -> [usize; 3] {
		[usize::from(g), usize::from(r.wrapping_sub(g)), usize::from(b.wrapping_sub(g))]
	}

	fn weight(n: u32) -> f64 {
		if n == 0 {
			return 0.0;
		}
		f64::from(n) * f64::from(n).log2()
	}

	fn palette_len(
		order: &[usize],
		count_by_color: &[u32; COLORS],
		counts: &[[u32; SYMBOLS]; CONTEXTS],
		mut remaining: u32,
	) -> usize {
		let constant = weight(remaining);
		let mut removed_cost = 0.0;
		let mut tail_cost = counts[1..].iter().flatten().map(|&v| weight(v)).sum::<f64>();
		let mut tail = [counts[1], counts[2], counts[3]];
		let mut preferred = 0;
		let mut best_cost = 3.0 * constant - tail_cost;
		for (at, &candidate) in order.iter().take(MAX_PALETTE).enumerate() {
			let n = count_by_color[candidate];
			let values = component_codes(rgb(candidate));
			for (table, value) in tail.iter_mut().zip(values) {
				let left = table[value];
				table[value] -= n;
				tail_cost -= weight(left) - weight(table[value]);
			}
			remaining -= n;
			removed_cost += weight(n);
			let bits = constant + 2.0 * weight(remaining) - tail_cost - removed_cost;
			let transmitted = bits + 56.0 * (at + 1) as f64;
			if transmitted < best_cost {
				preferred = at + 1;
				best_cost = transmitted;
			}
		}
		preferred
	}

	pub(super) fn encode(raw: &[u8], limit: usize) -> Result<Option<Vec<u8>>> {
		let pixels = raw.as_chunks::<4>().0;
		if pixels.len() < 256 {
			return Ok(None);
		}
		let mut counts = [[0; SYMBOLS]; CONTEXTS];
		let mut by_color = [0u32; COLORS];
		for &pixel in pixels {
			if pixel[3] != 255 {
				return Ok(None);
			}
			if let Some(color) = index(pixel) {
				by_color[color] += 1;
			}
			for (hist, value) in counts[1..].iter_mut().zip(component_codes(pixel)) {
				hist[value] += 1;
			}
		}
		let mut order = reserved(COLORS)?;
		order.extend((0..COLORS).filter(|&c| by_color[c] != 0));
		order.sort_unstable_by_key(|&c| (Reverse(by_color[c]), c));
		let colors = &order[..palette_len(&order, &by_color, &counts, pixels.len() as u32)];
		let mut lookup = [ESCAPE; COLORS];
		let mut head = reserved(1 + 3 * colors.len())?;
		head.push(colors.len() as u8);
		let mut literal = pixels.len();
		for (token, &color) in colors.iter().enumerate() {
			let frequency = by_color[color];
			let color_bytes = rgb(color);
			lookup[color] = token as u16;
			head.extend_from_slice(&color_bytes[..3]);
			counts[0][token] = frequency;
			literal -= frequency as usize;
			for (hist, value) in counts[1..].iter_mut().zip(component_codes(color_bytes)) {
				hist[value] -= frequency;
			}
		}
		counts[0][usize::from(ESCAPE)] = literal as u32;
		let count = pixels.len() + 3 * literal;
		let encoder = EventEncoder::new(&head, &counts)?;
		if encoder.lower_bound() >= limit {
			return Ok(None);
		}
		let events = pixels.iter().rev().flat_map(|&pixel| {
			let token = index(pixel).map_or(ESCAPE, |color| lookup[color]);
			let [g, r, b] = component_codes(pixel).map(|v| v as u16);
			let group = [(3 << 9) | b, (2 << 9) | r, (1 << 9) | g, token];
			group.into_iter().skip(if token == ESCAPE { 0 } else { 3 })
		});
		let coded = encoder.pack(count, events)?;
		Ok((coded.len() < limit).then_some(coded))
	}

	pub(crate) fn decode(mut coded: &[u8], dest: &mut [u8]) -> Result<()> {
		let count = usize::from(byte(&mut coded)?);
		if count > MAX_PALETTE {
			return Err(Error::Invalid);
		}
		let colors = take(&mut coded, count * 3)?.as_chunks::<3>().0;
		let color = |token: u16| -> Result<[u8; 4]> {
			let &[r, g, b] = colors.get(usize::from(token)).ok_or(Error::Invalid)?;
			Ok([r, g, b, 255])
		};
		let mut symbols = Symbols::open(coded, CONTEXTS)?;
		let pixels = dest.as_chunks_mut::<4>().0;
		let mut i = 0;
		while i < pixels.len() {
			if let Some(group) = pixels[i..].first_chunk_mut::<4>()
				&& let Some(tokens) = symbols.next_four_packed([0; 4], ESCAPE)?
			{
				for (pixel, token) in group.iter_mut().zip(tokens) {
					*pixel = color(token)?;
				}
				i += 4;
				continue;
			}
			let code = symbols.next(0)?;
			pixels[i] = if code == ESCAPE {
				let [g, r, b] = symbols.next_rgb([1, 2, 3])?;
				if g | r | b > 255 {
					return Err(Error::Invalid);
				}
				let (g, r, b) = (g as u8, r as u8, b as u8);
				[r.wrapping_add(g), g, b.wrapping_add(g), 255]
			} else {
				color(code)?
			};
			i += 1;
		}
		symbols.finish()
	}
}

#[cfg(test)]
mod inverse {
	use super::{LATTICE, sample};

	fn render_scalar(coefficients: [i32; 64], steps: &[i32; 64]) -> [[u8; 8]; 8] {
		let columns: [[i32; 8]; 8] = std::array::from_fn(|x| {
			line::<11>(std::array::from_fn(|y| coefficients[y * 8 + x] * steps[y * 8 + x]))
		});
		std::array::from_fn(|y| line::<18>(columns.map(|column| column[y])).map(sample))
	}

	fn line<const SHIFT: u32>(input: [i32; 8]) -> [i32; 8] {
		let [a, b, c, d, e, f, g, h] = input.map(i64::from);
		let same = (a + e) * 8192;
		let opposite = (a - e) * 8192;
		let p = c * 10703 + g * 4433;
		let q = c * 4433 - g * 10704;
		let even = [same + p, opposite + q, opposite - q, same - p];
		let odd = if b | d | f | h == 0 {
			[0; 4]
		} else {
			LATTICE
				.map(|k| b * i64::from(k[1]) + d * i64::from(k[3]) + f * i64::from(k[5]) + h * i64::from(k[7]))
		};
		let round = 1 << (SHIFT - 1);
		let mut output = [0; 8];
		for (i, (even, odd)) in even.into_iter().zip(odd).enumerate() {
			output[i] = ((even + round + odd) >> SHIFT) as i32;
			output[7 - i] = ((even + round - odd) >> SHIFT) as i32;
		}
		output
	}

	#[test]
	fn factorization_keeps_all_dc_levels_and_mixed_blocks() {
		let steps = [1; 64];
		let render = super::renderer::<true>();
		for dc in -2048..=2048 {
			let mut values = [0; 64];
			values[0] = dc;
			let expected = super::render_scalar(&values, &steps);
			assert_eq!(render_scalar(values, &steps), expected);
			assert_eq!(render(&values, &steps), expected);
		}
		let mut state = 1u32;
		for block in 0..256 {
			let values = std::array::from_fn(|i| {
				state = state.wrapping_mul(1664525).wrapping_add(1013904223);
				if (block + i) % 3 == 0 { 0 } else { ((state >> 16) % 4097) as i32 - 2048 }
			});
			let expected = super::render_scalar(&values, &steps);
			assert_eq!(render_scalar(values, &steps), expected);
			assert_eq!(render(&values, &steps), expected);
		}
	}

	#[test]
	fn packed_refill_matches_all_masks_and_short_slices() {
		use crate::{LOWER, SymbolStream};
		let bytes = [8, 31, 9, 41, 7, 59, 6, 26, 3, 52];
		for mask in 0..16 {
			let states =
				std::array::from_fn(
					|i| {
						if mask & (1 << i) != 0 { LOWER - 1 - i as u64 } else { LOWER + i as u64 }
					},
				);
			for length in 0..=bytes.len() {
				let mut scalar = &bytes[..length];
				let mut packed = scalar;
				let expected = states.map(|state| SymbolStream::refill(&mut scalar, state));
				let actual = SymbolStream::refill_four(&mut packed, states);
				if expected.iter().all(Result::is_ok) {
					assert_eq!(actual.unwrap(), expected.map(Result::unwrap));
					assert_eq!(packed, scalar);
				} else {
					assert!(actual.is_err());
				}
			}
		}
	}
}

pub(crate) mod mask {
	use super::{MAX_PIXELS, quantization_table, quantize, reciprocals, renderer};
	use crate::{Error, Result, byte, crc, extent, filled, frame_header, take};

	pub(crate) const LAYOUT: u32 = u32::MAX - 26;
	type Block = [[u8; 32]; 8];

	fn predictor(quality: u8) -> impl Fn(u64) -> Block {
		let steps = quantization_table(quality);
		let inv = reciprocals(steps);
		let render = renderer::<false>();
		move |bits| {
			let planes = bits
				.to_le_bytes()
				.map(|row| std::array::from_fn(|x| if row & (1 << x) == 0 { 127 } else { -128 }));
			render(&quantize(planes, &steps, &inv), &steps)
				.map(|row| std::array::from_fn(|i| if i % 4 == 3 { 255 } else { row[i / 4] }))
		}
	}

	#[derive(Clone, Copy)]
	struct Tile {
		offset: usize,
		pitch: usize,
		bytes: usize,
		rows: usize,
	}

	impl Tile {
		fn at(x: usize, y: usize, w: usize, h: usize) -> Self {
			Self { offset: 4 * (y * w + x), pitch: w * 4, bytes: (w - x).min(8) * 4, rows: (h - y).min(8) }
		}

		fn all(w: usize, h: usize) -> impl Iterator<Item = Self> {
			(0..h).step_by(8).flat_map(move |y| (0..w).step_by(8).map(move |x| Self::at(x, y, w, h)))
		}

		fn mask(self, rgba: &[u8]) -> u64 {
			let mut bits = [0u8; 8];
			for (i, row) in bits.iter_mut().enumerate() {
				let start = self.offset + i.min(self.rows - 1) * self.pitch;
				let samples = &rgba[start..start + self.bytes];
				for x in 0..8 {
					*row |= u8::from(samples[(4 * x).min(self.bytes - 4)] < 128) << x;
				}
			}
			u64::from_le_bytes(bits)
		}

		fn matches(self, rgba: &[u8], predicted: &Block) -> bool {
			predicted[..self.rows].iter().enumerate().all(|(i, row)| {
				let start = self.offset + i * self.pitch;
				rgba[start..start + self.bytes] == row[..self.bytes]
			})
		}
	}

	fn fit(rgba: &[u8], w: usize, h: usize) -> Option<u8> {
		let mut candidates: u128 = (1 << 100) - 1;
		for i in (0..w * h).step_by((w * h / 1024).max(1)) {
			let p = &rgba[i * 4..i * 4 + 4];
			if p[0] != p[1] || p[1] != p[2] || p[3] != 255 {
				return None;
			}
			if matches!(p[0], 0 | 255) {
				continue;
			}
			let tile = Tile::at((i % w) & !7, (i / w) & !7, w, h);
			let bits = tile.mask(rgba);
			if matches!(bits, 0 | u64::MAX) {
				continue;
			}
			let mut todo = candidates;
			while todo != 0 {
				let bit = todo.trailing_zeros();
				todo &= todo - 1;
				let predict = predictor(bit as u8 + 1);
				if !tile.matches(rgba, &predict(bits)) {
					candidates &= !(1 << bit);
				}
			}
			match candidates.count_ones() {
				0 => return None,
				1 => return Some(candidates.trailing_zeros() as u8 + 1),
				_ => (),
			}
		}
		None
	}

	pub(crate) fn encode(rgba: &[u8], width: u32, height: u32) -> Result<Option<Vec<u8>>> {
		let (w, h) = (width as usize, height as usize);
		if w < 8 || h < 8 || w * h > MAX_PIXELS {
			return Ok(None);
		}
		let Some(q) = fit(rgba, w, h) else {
			return Ok(None);
		};
		let predict = predictor(q);
		let white = predict(0);
		let black = predict(u64::MAX);
		let count = w.div_ceil(8) * h.div_ceil(8);
		let maps = count.div_ceil(8);
		let mut frame = frame_header(width, height, LAYOUT, 0, 1 + 2 * maps + 8 * count)?;
		frame.push(q);
		let start = frame.len();
		frame.resize(start + maps, 0);
		let mut flag = 0;
		let mut active = 0;
		for (index, tile) in Tile::all(w, h).enumerate() {
			if tile.matches(rgba, &white) {
				continue;
			}
			frame[start + index / 8] |= 1 << (index % 8);
			if active % 8 == 0 {
				flag = frame.len();
				frame.push(0);
			}
			let bits = tile.mask(rgba);
			if bits == u64::MAX {
				if !tile.matches(rgba, &black) {
					return Ok(None);
				}
				frame[flag] |= 1 << (active % 8);
			} else {
				if bits == 0 || !tile.matches(rgba, &predict(bits)) {
					return Ok(None);
				}
				frame.extend_from_slice(&bits.to_le_bytes());
			}
			active += 1;
		}
		frame[16..20].copy_from_slice(&crc(rgba).to_le_bytes());
		Ok(Some(frame))
	}

	pub(crate) fn decode(mut body: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
		let bytes = extent(width, height, MAX_PIXELS)?;
		let (w, h) = (width as usize, height as usize);
		let q = byte(&mut body)?;
		if !(1..=100).contains(&q) {
			return Err(Error::Invalid);
		}
		let predict = predictor(q);
		let white = predict(0);
		let black = predict(u64::MAX);
		let count = w.div_ceil(8) * h.div_ceil(8);
		let map = take(&mut body, count.div_ceil(8))?;
		let mut rgba = filled(bytes, 0)?;
		let mut flag = 0;
		let mut active = 0;
		for (i, tile) in Tile::all(w, h).enumerate() {
			let pixels;
			let block = if map[i / 8] & (1 << (i % 8)) == 0 {
				&white
			} else {
				if active % 8 == 0 {
					flag = byte(&mut body)?;
				}
				let dark = flag & (1 << (active % 8)) != 0;
				active += 1;
				if dark {
					&black
				} else {
					let bits = u64::from_le_bytes(take(&mut body, 8)?.try_into().map_err(|_| Error::Invalid)?);
					if matches!(bits, 0 | u64::MAX) {
						return Err(Error::Invalid);
					}
					pixels = predict(bits);
					&pixels
				}
			};
			for (j, row) in block[..tile.rows].iter().enumerate() {
				let offset = tile.offset + j * tile.pitch;
				rgba[offset..offset + tile.bytes].copy_from_slice(&row[..tile.bytes]);
			}
		}
		if !body.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(rgba)
	}
}
