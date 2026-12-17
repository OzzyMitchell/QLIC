use super::{
	Error, Reader, Result,
	entropy::{Stream, models},
};

type Pixel = [u8; 4];
const TABLE: usize = 256 + 512 * 40;
const LIMIT: usize = 1 << 21;

fn filled<T: Clone>(n: usize, value: T) -> Result<Vec<T>> {
	let mut v = Vec::new();
	v.try_reserve_exact(n).map_err(|_| Error::Limit)?;
	v.resize(n, value);
	Ok(v)
}

pub(crate) struct Range<'a> {
	input: Reader<'a>,
	low: u32,
	high: u32,
	value: u32,
	counts: Vec<[u32; 2]>,
}

impl<'a> Range<'a> {
	pub(crate) fn open(mut input: Reader<'a>, n: usize) -> Result<Self> {
		let value = input.word()?.swap_bytes();
		Ok(Self {
			input,
			low: 0,
			high: u32::MAX,
			value,
			counts: filled(n, [0; 2])?,
		})
	}

	pub(crate) fn bit(&mut self, context: usize) -> Result<bool> {
		let pair = self.counts.get_mut(context).ok_or(Error::Invalid)?;
		let total = pair[0] + pair[1];
		let p = ((4096 * pair[0] + 2048) / (1 + total)).clamp(1, 4095);
		let boundary = self.low + ((u64::from(self.high - self.low) * u64::from(p)) / 4096) as u32;
		let bit = self.value > boundary;
		if bit {
			self.low = boundary + 1;
		} else {
			self.high = boundary;
		}
		// Once the highest byte is the same at both ends, every value
		// inbetween has that same byte. We can shift it out.
		while self.high >> 24 == self.low >> 24 {
			self.low <<= 8;
			self.high = self.high << 8 | 255;
			self.value = self.value << 8 | u32::from(self.input.byte()?);
		}
		pair[bit as usize] += 1;
		// Halving both counts keeps roughly the same ratio but gives the next
		// few pixels more of a say.
		if total >= 4095 {
			*pair = pair.map(|v| v / 2);
		}
		Ok(bit)
	}

	pub(crate) fn integer(&mut self, start: usize, bits: usize) -> Result<usize> {
		let mut n = 0;
		let mut base = start + bits;
		while n < bits && self.bit(start + n)? {
			base += n;
			n += 1;
		}
		if n == 8 {
			return Ok(256);
		}
		let mut value = 1;
		for i in (0..n).rev() {
			value = 2 * value + self.bit(base + i)? as usize;
		}
		Ok(value)
	}

	fn component(&mut self, context: usize, prediction: u8) -> Result<u8> {
		let base = 256 + 40 * context;
		if !self.bit(base)? {
			return Ok(prediction);
		}
		if self.bit(base + 1)? {
			return Ok(255 * self.bit(base + 2)? as u8);
		}
		let negative = self.bit(base + 3)?;
		let magnitude = self.integer(base + 4, 7)? as u8;
		Ok(if negative {
			prediction.wrapping_sub(magnitude)
		} else {
			prediction.wrapping_add(magnitude)
		})
	}

	pub(crate) fn finish(self) -> Result<()> {
		if self.value != self.low {
			return Err(Error::Invalid);
		}
		self.input.finish()
	}
}

fn median(l: i32, n: i32, nw: i32) -> i32 {
	(l + n - nw).clamp(l.min(n), l.max(n))
}

fn neighbors(p: &[Pixel], i: usize, w: usize) -> [Pixel; 4] {
	let first = i.is_multiple_of(w);
	let left = if first { [0; 4] } else { p[i - 1] };
	if i < w {
		return [left, [0; 4], [0; 4], [0; 4]];
	}
	let n = p[i - w];
	let corner = if first { [0; 4] } else { p[i - w - 1] };
	let east = if (i + 1).is_multiple_of(w) {
		n
	} else {
		p[i - w + 1]
	};
	[left, n, corner, east]
}

fn features([l, n, d, e]: [i32; 4], west: u8, north: u8) -> (usize, usize) {
	let change = (l - d).abs() + (n - d).abs() + (n - e).abs() + i32::from(west) + i32::from(north);
	(
		(change + 1).ilog2().min(7) as usize,
		2 * (l != d) as usize + (n != d) as usize,
	)
}

fn signed(code: u16) -> i32 {
	if code.is_multiple_of(2) {
		i32::from(code / 2)
	} else {
		-1 - i32::from(code / 2)
	}
}

pub(crate) fn opacity(input: Reader<'_>, p: &mut [Pixel], w: usize) -> Result<()> {
	let mut range = Range::open(input, 8 + 96 * 40)?;
	let mut errors = filled(w, 0u8)?;
	let mut repeat = false;
	for y in (0..p.len()).step_by(w) {
		let mut west = 0;
		for (x, north) in errors.iter_mut().enumerate() {
			let i = y + x;
			let [l, n, d, e] = neighbors(p, i, w).map(|v| i32::from(v[3]));
			if x % 16 == 0 {
				repeat = range.bit(repeat as usize + 2 * (l == 255) as usize + 4 * (l == 0) as usize)?;
			}
			let pred = median(l, n, d);
			let value = if repeat {
				l as u8
			} else {
				let (band, orient) = features([l, n, d, e], west, *north);
				let group = match pred {
					0 => 0,
					255 => 2,
					_ => 1,
				};
				let base = 8 + 40 * (32 * group + 4 * band + orient);
				if group == 1 && range.bit(base + 36)? {
					255 * range.bit(base + 37)? as u8
				} else {
					(pred + signed((range.integer(base, 8)? - 1) as u16)) as u8
				}
			};
			p[i][3] = value;
			west = if repeat {
				0
			} else {
				value.wrapping_sub(pred as u8).cast_signed().unsigned_abs()
			};
			*north = west;
		}
	}
	range.finish()
}

pub(crate) fn levels(mut input: Reader<'_>, p: &mut [Pixel], _w: usize) -> Result<()> {
	let flags = input.byte()?;
	if flags > 7 {
		return Err(Error::Invalid);
	}
	for channel in 0..3 {
		// The positions of the set bits give us the original values. With bits
		// 0, 128 and 255 set, the second value in the table is 128.
		let mask = input.take(32)?;
		let mut values = [0u8; 256];
		let mut count = 0;
		for v in 0..=255 {
			if mask[v / 8] & (1 << (v % 8)) != 0 {
				values[count] = v as u8;
				count += 1;
			}
		}
		let start = if flags & (1 << channel) != 0 {
			256 - count
		} else {
			0
		};
		for px in &mut *p {
			let index = usize::from(px[channel])
				.checked_sub(start)
				.ok_or(Error::Invalid)?;
			px[channel] = *values[..count].get(index).ok_or(Error::Invalid)?;
		}
	}
	input.finish()
}

fn hash(x: u32) -> usize {
	(x.wrapping_mul(0x9e3779b1) >> 16) as usize
}

fn chroma(samples: [i32; 4], green: [i32; 4], g: i32, copy: bool) -> (i32, usize) {
	let [l, n, d, e] = samples;
	let [a, b, c, t] = green;
	if copy && g != a && g != b {
		if g == c {
			return (d, 1);
		}
		if g == t {
			return (e, 1);
		}
	}
	if a != b && (a.min(b)..=a.max(b)).contains(&g) {
		let tag = if g == a || g == b { 1 } else { 2 };
		return (l + ((2 * (n - l) * (g - a) / (b - a) + 1) >> 1), tag);
	}
	(g + median(l - a, n - b, d - c), if a == b { 0 } else { 3 })
}

struct Cache {
	colors: Vec<Pixel>,
	follow: Vec<[Pixel; 2]>,
	green: Vec<(Pixel, Pixel)>,
	pair: Vec<usize>,
	triple: Vec<usize>,
	distances: Vec<usize>,
}

impl Cache {
	fn new(copy: bool, w: usize) -> Result<Self> {
		let slots = if copy { 65536 } else { 0 };
		Ok(Self {
			colors: Vec::with_capacity(256),
			follow: filled(if copy { 32768 } else { 1024 }, [[0; 4]; 2])?,
			green: filled(slots, ([0; 4], [0; 4]))?,
			pair: filled(slots, 0)?,
			triple: filled(slots, 0)?,
			distances: filled(if copy { w } else { 0 }, 0)?,
		})
	}

	fn match_distance(&mut self, i: usize, x: usize, p: &[Pixel], near: [Pixel; 4]) -> [usize; 3] {
		let [l, n, d, _] = near.map(u32::from_le_bytes);
		let before = if i > 1 { u32::from_le_bytes(p[i - 2]) } else { 0 };
		let pair = hash(l ^ before.rotate_left(13));
		let triple = hash(l ^ n.rotate_left(13) ^ d.rotate_left(20));
		let candidates = [
			if self.distances[x] > 0 {
				i - self.distances[x]
			} else {
				0
			},
			self.triple[triple],
			self.pair[pair],
		];
		self.triple[triple] = i;
		self.pair[pair] = i;
		candidates
	}

	fn remember(&mut self, slot: usize, color: Pixel) {
		let recent = &mut self.follow[slot];
		if color != recent[0] {
			*recent = [color, recent[0]];
		}
		if self.colors.len() < 256 {
			if let Some(pos) = self.colors.iter().position(|&v| v == color) {
				self.colors.remove(pos);
			}
			self.colors.insert(0, color);
		}
	}
}

fn literal(
	range: &mut Range<'_>,
	cache: &mut Cache,
	near: [Pixel; 4],
	errors: &mut Pixel,
	above: Pixel,
	first: Pixel,
	hidden: Pixel,
) -> Result<Pixel> {
	let copy = !cache.green.is_empty();
	let mut px = hidden;
	let mut green_exact = false;
	for (plane, c) in [3, 1, 0, 2].into_iter().enumerate() {
		if copy && plane == 0 {
			px[3] = 255;
			continue;
		}
		if plane != 0 && px[3] == 0 {
			errors[c] = 0;
			continue;
		}
		let samples = near.map(|v| i32::from(v[c]));
		let (band, orientation) = features(samples, errors[c], above[c]);
		let (value, tag) = if plane < 2 {
			(median(samples[0], samples[1], samples[2]), orientation)
		} else {
			chroma(samples, near.map(|v| v[1] as i32), px[1] as i32, copy)
		};
		let pred = value.clamp(0, 255) as u8;
		let endpoint = usize::from(pred == 0 || pred == 255);
		let sub = if plane < 2 {
			32 * endpoint + 4 * band + tag
		} else {
			32 * tag + 16 * endpoint + 8 * green_exact as usize + band
		};
		px[c] = range.component(128 * plane + sub, pred)?;
		errors[c] = px[c].wrapping_sub(pred).cast_signed().unsigned_abs();
		if plane == 1 {
			green_exact = pred == px[c];
		}
		if copy && (plane == 1 || plane == 3) {
			let mut key = first;
			key[3] = px[1];
			let item = &mut cache.green[hash(u32::from_le_bytes(key))];
			if plane == 3 {
				*item = (key, px);
			} else if item.0 == key && range.bit(TABLE + 352 + 4 * band + tag)? {
				errors[0] = 0;
				errors[2] = 0;
				return Ok(item.1);
			}
		}
	}
	Ok(px)
}

fn raster(mut input: Reader<'_>, p: &mut [Pixel], w: usize, copy: bool) -> Result<()> {
	let mut hidden = [0; 4];
	if !copy {
		hidden[..3].copy_from_slice(input.take(3)?);
	}
	let mut cache = Cache::new(copy, w)?;
	let mut above = filled(w, [0u8; 4])?;
	let mut range = Range::open(input, TABLE + 512)?;
	for row in (0..p.len()).step_by(w) {
		let mut error = [0; 4];
		let mut distance = 0;
		let mut x = 0;
		while x < w {
			let i = row + x;
			let near = neighbors(p, i, w);
			let [l, n, d, e] = near;
			if x % 16 == 0
				&& w - x >= 16
				&& row > 0 && p[i - w..i - w + 16].iter().all(|&v| v == l)
				&& range.bit(TABLE + 224 + (l[3] == 0) as usize)?
			{
				p[i..i + 16].fill(l);
				above[x..x + 16].fill([0; 4]);
				error = [0; 4];
				x += 16;
				continue;
			}
			if distance != 0 && w - x >= 4 {
				if range.bit(TABLE + 416 + (p[i - distance] == l) as usize)? {
					let count = 3 + range.integer(TABLE + 420, 8)?;
					if count > w - x {
						return Err(Error::Invalid);
					}
					for j in i..i + count {
						p[j] = p[j - distance];
					}
					cache.distances[x.saturating_sub(2)..x + count].fill(distance);
					above[x..x + count].fill([0; 4]);
					error = [0; 4];
					x += count;
					if count != 259 {
						distance = 0;
					}
					continue;
				}
				distance = 0;
			}
			let flags = [
				l == n,
				l == d,
				d == n,
				n == e,
				x > 1 && p[i - 2] == l,
				row >= 2 * w && p[i - 2 * w] == n,
			];
			let key = bits(flags);
			let (a, b) = if l == d { (n, l) } else { (l, n) };
			if range.bit(key)? {
				p[i] = a;
				error = [0; 4];
			} else if a != b && range.bit(key + 64)? {
				p[i] = b;
				error = [0; 4];
			} else {
				let slot = hash(u32::from_le_bytes(a)) >> if copy { 1 } else { 6 };
				let context = key % 16 + 16 * (error == [0; 4]) as usize;
				let mut found = None;
				if copy {
					for (j, pos) in cache.match_distance(i, x, p, near).into_iter().enumerate() {
						if pos != 0
							&& p[pos] != a && p[pos] != b
							&& range.bit(TABLE + 256 + j * 32 + context)?
						{
							distance = i - pos;
							found = Some(p[pos]);
							break;
						}
					}
				}
				if found.is_none() {
					let [u, v] = cache.follow[slot];
					for (j, color) in [d, e, u, v].into_iter().enumerate() {
						if color != a && color != b && range.bit(128 + j * 32 + context)? {
							found = Some(color);
							break;
						}
					}
				}
				if found.is_none() && (1..256).contains(&cache.colors.len()) && range.bit(TABLE + context)? {
					let rank = range.integer(TABLE + 32 + 36 * (context % 4), 7)? - 1;
					found = Some(*cache.colors.get(rank).ok_or(Error::Invalid)?);
				}
				p[i] = match found {
					Some(color) => color,
					None => literal(&mut range, &mut cache, near, &mut error, above[x], a, hidden)?,
				};
				cache.remember(slot, p[i]);
			}
			above[x] = error;
			x += 1;
		}
	}
	range.finish()
}

fn bits<const N: usize>(flags: [bool; N]) -> usize {
	flags.into_iter().rev().fold(0, |n, b| 2 * n + b as usize)
}

pub(crate) fn graphics(input: Reader<'_>, p: &mut [Pixel], w: usize, layout: u32) -> Result<()> {
	if w == 0 || p.is_empty() || !p.len().is_multiple_of(w) {
		return Err(Error::Invalid);
	}
	match !layout {
		28 => matte(input, p, w),
		30 | 32 if (1024..=LIMIT).contains(&p.len()) => raster(input, p, w, !layout == 32),
		31 if p.len() <= LIMIT => guided(input, p, w),
		_ => Err(Error::Invalid),
	}
}

fn level(n: i32) -> usize {
	n.unsigned_abs()
		.checked_ilog2()
		.map_or(0, |v| (v + 1).min(7) as usize)
}

fn copy_run(p: &mut [Pixel], w: usize, i: usize, s: u16, base: usize) -> Result<usize> {
	let distance = if s.is_multiple_of(2) { w } else { 1 };
	let n = base + usize::from(s - 256) / 2;
	if n > w - i % w || i < distance {
		return Err(Error::Invalid);
	}
	for j in i..i + n {
		let [r, g, b, _] = p[j - distance];
		p[j] = [r, g, b, if base == 2 { p[j][3] } else { 255 }];
	}
	Ok(n)
}

fn matte(mut input: Reader<'_>, p: &mut [Pixel], w: usize) -> Result<()> {
	if w > LIMIT {
		return Err(Error::Limit);
	}
	for band in p.chunks_mut((LIMIT / w) * w) {
		let length = input.word()? as usize;
		let mut part = Reader::new(input.take(length)?);
		let tables = models(&mut part, 120)?;
		let mut stream = Stream::open(part, 4)?;
		let mut errors = filled(w, [0i32; 3])?;
		let mut i = 0;
		'pixel: while i < band.len() {
			let x = i % w;
			let west = if x == 0 { [0; 3] } else { errors[x - 1] };
			let mut near = neighbors(band, i, w);
			if x == 0 {
				near[0] = if i < w { [128; 4] } else { near[1] };
			}
			if i < w {
				near[1] = near[0];
				near[3] = near[0];
			}
			if i < w || x == 0 {
				near[2] = near[0];
			}
			let mut residual = [0i32; 3];
			let mut green = [0i32; 4];
			let mut gain = 0i64;
			for (slot, c) in [1, 0, 2].into_iter().enumerate() {
				let samples = near.map(|v| i32::from(v[c]));
				let [l, n, d, e] = samples;
				let mut pred = median(l, n, d);
				let top = errors[x][slot];
				let left = west[slot];
				let noise = level(top.abs() + left.abs() + ((l - n).abs() + (e - n).abs()) / 2);
				let table = if band[i][3] == 0 {
					96 + 8 * slot
				} else if slot == 0 {
					8 * (level(pred.min(255 - pred)) / 2)
				} else {
					32 * slot + 8 * (level(residual[0]) / 2)
				};
				let code = stream.next(&tables[table + noise])?;
				if code >= 256 {
					if slot != 0 {
						return Err(Error::Invalid);
					}
					let count = copy_run(band, w, i, code, 2)?;
					errors[x..x + count].fill([0; 3]);
					i += count;
					continue 'pixel;
				}
				if slot != 0 {
					let cov = 4 + (0..4).map(|j| (samples[j] - pred) * green[j]).sum::<i32>();
					pred = (pred + (gain * i64::from(cov) / (1i64 << 32)) as i32).clamp(0, 255);
				}
				let delta = if left + top < 0 {
					-i32::from(code)
				} else {
					i32::from(code)
				};
				let value = (pred + delta) as u8;
				band[i][c] = value;
				residual[slot] = i32::from(value) - pred;
				if slot == 0 {
					green = samples.map(|v| v - pred);
					let variance = 4 + green.iter().map(|v| v * v).sum::<i32>();
					gain = i64::from(residual[0]) * (1 + (i64::from(u32::MAX) / i64::from(variance)));
				}
			}
			errors[x] = residual;
			i += 1;
		}
		stream.finish()?;
	}
	input.finish()
}

fn color_fit(green: [i32; 4], g: i32, values: [i32; 4]) -> (i32, i32) {
	if let Some(idx) = green.iter().position(|&v| v == g) {
		return (values[idx], 0);
	}
	let delta = green.map(|v| i64::from(v - g));
	let weights = delta.map(|v| 256 / (2 + v.abs()));
	let sum = |power: u32| (0..4).map(|j| weights[j] * delta[j].pow(power)).sum::<i64>();
	let det = sum(0) * sum(2) - sum(1) * sum(1);
	let mut result = i64::from(values[0]) * 1024;
	if det == 0 {
		result -= delta[0] * 1024;
	} else {
		let inv = ((1i64 << 37) + det / 2) / det;
		for j in 1..4 {
			let coefficient = (weights[j] * (sum(2) - delta[j] * sum(1)) * inv + (1 << 26)) >> 27;
			result += coefficient * i64::from(values[j] - values[0]);
		}
	}
	let forecast = ((result + 512) >> 10) as i32;
	let offsets = std::array::from_fn::<_, 4, _>(|i| values[i] - green[i]);
	let lo = offsets.into_iter().min().unwrap_or(0);
	let hi = offsets.into_iter().max().unwrap_or(0);
	let nearest = delta.map(i64::abs).into_iter().min().unwrap_or(0) as i32;
	((g + (forecast - g).clamp(lo, hi)).clamp(0, 255), nearest)
}

fn guided(mut input: Reader<'_>, p: &mut [Pixel], w: usize) -> Result<()> {
	let tables = models(&mut input, 70)?;
	let mut stream = Stream::open(input, 4)?;
	let mut labels = filled(3 * 32768, 0usize)?;
	for group in labels.chunks_exact_mut(8) {
		let mask = u8::try_from(stream.next(&tables[69])?).map_err(|_| Error::Invalid)?;
		for (j, label) in group.iter_mut().enumerate() {
			if mask & (1 << j) != 0 {
				*label = usize::from(stream.next(&tables[68])?);
				if !(1..64).contains(label) {
					return Err(Error::Invalid);
				}
			}
		}
	}
	let mut symbol = |context: usize| -> Result<u16> {
		let table = labels[context];
		let code = stream.next(&tables[table])?;
		match code {
			0..=30 => Ok(code),
			31 => {
				let extended = stream.next(&tables[64 + table / 16])?;
				if extended < 31 {
					return Err(Error::Invalid);
				}
				Ok(extended)
			}
			_ => Err(Error::Invalid),
		}
	};
	let mut err = filled(w, [0i32; 3])?;
	let mut i = 0;
	let mut lag = 0i32;
	'pixel: while i < p.len() {
		let x = i % w;
		if x == 0 {
			lag = 0;
		}
		let west = if x == 0 { [0; 3] } else { err[x - 1] };
		let mut near = neighbors(p, i, w);
		if x == w - 1 {
			near[3] = [0; 4];
		}
		let green = near.map(|v| i32::from(v[1]));
		let [l, n, d, e] = green;
		let mut prior = 0i32;
		let mut g = 0;
		let mut current = [0i32; 3];
		p[i][3] = 255;
		for (slot, c) in [1, 0, 2].into_iter().enumerate() {
			let a = west[slot];
			let b = err[x][slot];
			let noise = a.abs() + b.abs();
			let (pred, negative, ctx) = if slot == 0 {
				let dx = n - d;
				let dy = l - d;
				let pred = median(l, n, d);
				let flags = bits([
					a == 0,
					b == 0,
					n == e,
					pred == 0 || pred == 255,
					l == n,
					dx * dy > 0,
				]);
				let activity = level(2 * noise + dx.abs().min(dy.abs()) + (e - n).abs() / 2 + lag / 4);
				let key = flags * 512 + level(dy) * 64 + level(dx) * 8 + activity;
				(pred, if l == n { a + b < 0 } else { l + n < 2 * pred }, key)
			} else {
				let color = near.map(|v| i32::from(v[c]));
				let (pred, distance) = color_fit(green, g, color);
				let [u, v, k, _] = color;
				let flags = bits([
					g == l,
					g == n,
					u - l == v - n && v - n == k - d,
					pred == 0 || pred == 255,
					u == v,
					v == k,
				]);
				let key = slot * 32768 + flags * 512 + level(distance) * 64 + level(noise) * 8 + level(prior);
				let trend = u + v - k - pred;
				(pred, if trend == 0 { a + b < 0 } else { trend < 0 }, key)
			};
			let code = symbol(ctx)?;
			if code >= 256 {
				if slot != 0 {
					return Err(Error::Invalid);
				}
				let count = copy_run(p, w, i, code, 64)?;
				err[x..x + count].fill([0; 3]);
				lag = 0;
				i += count;
				continue 'pixel;
			}
			let delta = signed(code);
			let value = (pred + if negative { -delta } else { delta }) as u8;
			p[i][c] = value;
			current[slot] = i32::from(value) - pred;
			prior = prior.max(current[slot].abs());
			if slot == 0 {
				g = i32::from(value);
				lag = lag - lag / 4 + prior;
			}
		}
		err[x] = current;
		i += 1;
	}
	stream.finish()
}
