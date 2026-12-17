use crate::{
	Error, Result, filled,
	range::{self, Model},
};
type Color = [u8; 4];
pub(crate) const COPY_LAYOUT: u32 = u32::MAX - 32;
const PALETTE: usize = 256 + 512 * 40;
const AREA: std::ops::RangeInclusive<usize> = 1024..=1 << 21;

impl<F: FnMut(u16, bool) -> Result<bool>> Model<F> {
	fn symbol(&mut self, c: usize, pred: u8, v: u8) -> Result<u8> {
		let k = 256 + c * 40;
		let d = v.wrapping_sub(pred).cast_signed();
		if !self.bit(k, d != 0)? {
			return Ok(pred);
		}
		if self.bit(k + 1, matches!(v, 0 | 255))? {
			return Ok(if self.bit(k + 2, v == 255)? { 255 } else { 0 });
		}
		let neg = self.bit(k + 3, d < 0)?;
		let mag = self.integer::<7>(k + 4, usize::from(d.unsigned_abs()))? as u8;
		Ok(if neg { pred.wrapping_sub(mag) } else { pred.wrapping_add(mag) })
	}
}

fn med(a: i16, b: i16, c: i16) -> i16 {
	a + b - c.clamp(a.min(b), a.max(b))
}

#[inline]
pub(super) fn prediction([l, u, d, e]: [i16; 4], west: u8, above: u8) -> (i16, usize, usize) {
	let activity = l.abs_diff(d) + u.abs_diff(d) + u.abs_diff(e) + u16::from(west) + u16::from(above);
	let bucket = (1 + activity).ilog2().min(7) as usize;
	let orientation = 2 * usize::from(l != d) + usize::from(u != d);
	(med(l, u, d), bucket, orientation)
}

fn transfer<const ENCODE: bool, const COPY: bool>(
	p: &[Color],
	dst: &mut [Color],
	w: usize,
	hidden: Color,
	io: impl FnMut(u16, bool) -> Result<bool>,
) -> Result<()> {
	let n = if ENCODE { p.len() } else { dst.len() };
	if w == 0 || !n.is_multiple_of(w) {
		return Err(Error::Invalid);
	}
	let mut m = Model::new(PALETTE + 512, io)?;
	let slots = if COPY { 1 << 16 } else { 0 };
	let mut green = filled(slots, ([0u8; 4], [0u8; 4]))?;
	let mut regions = filled(if COPY { w } else { 0 }, 0usize)?;
	let mut above = filled(w, [0u8; 4])?;
	let mut memory = [[0; 4]; 256];
	let mut seen = 0usize;
	let mut next = filled(if COPY { 1 << 15 } else { 1024 }, [[0u8; 4]; 2])?;
	let mut sequence = filled(slots, 0u32)?;
	let mut context = filled(slots, 0u32)?;
	let hash = |v: u32| (v.wrapping_mul(0x9e3779b1) >> 16) as usize;
	for row in (0..n).step_by(w) {
		let mut west = [0u8; 4];
		let mut prev = [0u8; 4];
		let mut diag = west;
		let mut x = 0;
		let mut distance = 0;

		while x < w {
			let i = row + x;
			let raw = if ENCODE { p } else { &dst[..] };
			if x % 16 == 0 && x + 16 <= w && row > 0 && raw[i - w..i - w + 16].iter().all(|&p| p == west) {
				let repeat = ENCODE && raw[i..i + 16].iter().all(|&p| p == west);
				if m.bit(PALETTE + 224 + usize::from(west[3] == 0), repeat)? {
					if !ENCODE {
						dst[i..i + 16].fill(west);
					}
					above[x..x + 16].fill([0; 4]);
					prev = [0; 4];
					diag = west;
					x += 16;
					continue;
				}
			}
			if COPY && distance > 0 && w - x >= 4 {
				let mut len = 0;
				if ENCODE {
					while len < 259.min(w - x) && raw[i + len] == raw[i + len - distance] {
						len += 1;
					}
				}
				let k = PALETTE + 416 + usize::from(raw[i - distance] == west);
				if m.bit(k, len >= 4)? {
					let len = m.integer::<8>(PALETTE + 420, len.saturating_sub(3))? + 3;
					if x + len > w {
						return Err(Error::Invalid);
					}
					if !ENCODE {
						for j in i..i + len {
							dst[j] = dst[j - distance];
						}
					}
					let raw = if ENCODE { p } else { &dst[..] };
					west = raw[i + len - 1];
					if row > 0 {
						diag = raw[i + len - w - 1];
					}
					prev = [0; 4];
					above[x..x + len].fill(prev);
					regions[x.saturating_sub(2)..x + len].fill(distance);
					x += len;
					if len != 259 {
						distance = 0;
					}
					continue;
				}
				distance = 0;
			}
			let up = if row > 0 { raw[i - w] } else { [0; 4] };
			let ne = if x + 1 < w && row > 0 { raw[i - w + 1] } else { up };
			let mut val = raw[i];
			if COPY {
				val[3] = 255;
			}
			let k = (west == up) as usize
				+ 2 * (west == diag) as usize
				+ 4 * (diag == up) as usize
				+ 8 * (up == ne) as usize
				+ 16 * usize::from(x > 1 && raw[i - 2] == west)
				+ 32 * usize::from(row >= 2 * w && raw[i - 2 * w] == up);
			let (first, second) = if west == diag { (up, west) } else { (west, up) };
			if m.bit(k, val == first)? {
				val = first;
				prev = [0; 4];
			} else if first != second && m.bit(64 + k, val == second)? {
				val = second;
				prev = [0; 4];
			} else {
				let slot = hash(u32::from_le_bytes(first)) >> if COPY { 1 } else { 6 };
				let key = (k & 15) + 16 * usize::from(prev == [0; 4]);
				let mut found = false;
				if COPY {
					let pattern = hash(
						u32::from_le_bytes(west)
							^ if i > 1 { u32::from_le_bytes(raw[i - 2]).rotate_left(13) } else { 0 },
					);
					let last = std::mem::replace(&mut sequence[pattern], i as u32) as usize;
					let pair = hash(
						u32::from_le_bytes(west)
							^ u32::from_le_bytes(up).rotate_left(13)
							^ u32::from_le_bytes(diag).rotate_left(20),
					);
					let at = std::mem::replace(&mut context[pair], i as u32) as usize;
					let third = if regions[x] > 0 { i - regions[x] } else { 0 };
					for (j, idx) in [third, at, last].into_iter().enumerate() {
						if idx > 0
							&& raw[idx] != first && raw[idx] != second
							&& m.bit(PALETTE + 256 + 32 * j + key, val == raw[idx])?
						{
							val = raw[idx];
							distance = i - idx;
							found = true;
							break;
						}
					}
				}
				for (j, c) in [diag, ne, next[slot][0], next[slot][1]].into_iter().enumerate() {
					if found {
						break;
					}
					if c != first && c != second && m.bit(128 + 32 * j + key, c == val)? {
						found = true;
						val = c;
						break;
					}
				}
				if !found && seen > 0 && seen < memory.len() {
					let rank = if ENCODE { memory[..seen].iter().position(|&c| c == val) } else { None };
					let base = PALETTE;
					if m.bit(base + key, rank.is_some())? {
						let at = m.integer::<7>(base + 32 + (key & 3) * 36, rank.unwrap_or(0) + 1)? - 1;
						val = *memory[..seen].get(at).ok_or(Error::Invalid)?;
						found = true;
					}
				}
				if !found {
					let mut exact = false;
					for (plane, c) in [3, 1, 0, 2].into_iter().enumerate().skip(usize::from(COPY)) {
						if c != 3 && val[3] == 0 {
							val[c] = hidden[c];
							prev[c] = 0;
							continue;
						}

						let samples = [west, up, diag, ne].map(|p| i16::from(p[c]));
						let (mut pred, bucket, mut class) = prediction(samples, prev[c], above[x][c]);
						if plane > 1 {
							let [l, u, d, e] = samples;
							let [a, b, y, f] = [west, up, diag, val].map(|p| i16::from(p[1]));
							class = if a == b {
								0
							} else if a == f || b == f {
								1
							} else if (a.min(b)..=a.max(b)).contains(&f) {
								2
							} else {
								3
							};
							pred = if COPY && class != 1 && y == f && y != a && y != b {
								class = 1;
								d
							} else if COPY && class != 1 && i16::from(ne[1]) == f && a != f && b != f {
								class = 1;
								e
							} else if class == 1 || class == 2 {
								l + ((2 * i32::from(u - l) * i32::from(f - a) / i32::from(b - a) + 1) >> 1)
									as i16
							} else {
								med(l - a, u - b, d - y) + f
							};
						}
						let pred = pred.clamp(0, 255) as u8;
						let edge = usize::from(pred == 0 || pred == 255);
						let key = plane * 128
							+ if plane < 2 {
								edge * 32 + bucket * 4 + class
							} else {
								class * 32 + edge * 16 + 8 * usize::from(exact) + bucket
							};
						val[c] = m.symbol(key, pred, val[c])?;
						prev[c] = val[c].wrapping_sub(pred).cast_signed().unsigned_abs();
						if plane == 1 {
							exact = val[c] == pred;
						}
						if COPY && matches!(plane, 1 | 3) {
							let mut code = first;
							code[3] = val[1];
							let entry = &mut green[hash(u32::from_le_bytes(code))];
							if plane == 3 {
								*entry = (code, val);
							} else if entry.0 == code
								&& m.bit(PALETTE + 352 + bucket * 4 + class, entry.1 == val)?
							{
								val = entry.1;
								prev[0] = 0;
								prev[2] = 0;
								break;
							}
						}
					}
				}
				if val != next[slot][0] {
					next[slot] = [val, next[slot][0]];
				}
				if seen < memory.len() {
					let k = memory[..seen].iter().position(|&p| p == val).unwrap_or(seen);
					memory.copy_within(0..k, 1);
					memory[0] = val;
					seen = seen.max(k + 1);
				}
			}
			if !ENCODE {
				dst[i] = val;
			}
			above[x] = prev;
			west = val;
			diag = up;
			x += 1;
		}
	}
	Ok(())
}

pub(crate) fn encode(raw: &[u8], w: usize, limit: usize) -> Result<Option<Vec<u8>>> {
	let p = raw.as_chunks::<4>().0;
	if !AREA.contains(&p.len()) || limit <= 3 {
		return Ok(None);
	}
	let mut repeated = 0;
	let mut hidden = None;
	let mut visible = false;
	for j in 0..1024 {
		let i = j * p.len() / 1024;
		if p[i][3] == 0 {
			hidden = Some(p[i]);
		} else {
			visible = true;
		}
		repeated += usize::from((i > 0 && p[i] == p[i - 1]) || (i >= w && p[i] == p[i - w]));
	}
	let (hidden, limit) = if let Some(hidden) = hidden {
		let factor = if p.len() < 32768 { 3 } else { 2 };
		if !visible
			|| repeated * factor < 1024
			|| p.len() > 1 << 20
			|| p.iter().any(|q| q[3] == 0 && *q != hidden)
		{
			return Ok(None);
		}
		(hidden, limit.min(1 << 16))
	} else {
		if repeated < 768 || !(4096..=262144).contains(&limit) || p.iter().any(|q| q[3] != 255) {
			return Ok(None);
		}
		([0; 4], limit.min(1 << 17))
	};
	let mut enc = range::Encoder::new();
	transfer::<true, false>(p, &mut [], w, hidden, |p, v| enc.bit(p, v))?;
	let packet = enc.finish()?;
	if 3 + packet.len() >= limit {
		return Ok(None);
	}
	let mut result = crate::reserved(3 + packet.len())?;
	result.extend_from_slice(&hidden[..3]);
	result.extend_from_slice(&packet);
	Ok(Some(result))
}

pub(crate) fn opaque(
	raw: &[u8],
	w: usize,
	h: u32,
	layout: u32,
	limit: usize,
) -> Result<Option<(u32, Vec<u8>)>> {
	let p = raw.as_chunks::<4>().0;
	if !(65536..=1 << 21).contains(&p.len())
		|| !(4096..=p.len()).contains(&limit)
		|| w >= p.len()
		|| (layout > h && !matches!(layout, crate::GRAPHICS_LAYOUT | crate::repeat::LAYOUT))
	{
		return Ok(None);
	}
	let mut repeated = 0;
	let mut color = 0;
	for j in 0..512u32 {
		let sample = u64::from(j.wrapping_mul(0x9e37_79b1));
		let i = w + ((sample * (p.len() - w) as u64) >> 32) as usize;
		let [r, g, b, a] = p[i];
		if a != 255 {
			return Ok(None);
		}
		repeated += usize::from(p[i] == p[i - 1] || p[i] == p[i - w]);
		color += usize::from(r.max(g).max(b) - r.min(g).min(b) > 1);
	}
	let guided = layout != crate::GRAPHICS_LAYOUT && color >= 256 && limit * 512 >= p.len() * (512 - repeated);
	let copies = limit <= 1 << 19 && (color > 0 || layout > h);
	if repeated < 128 || !(guided || copies) || p.iter().any(|px| px[3] != 255) {
		return Ok(None);
	}
	if guided && let Some(body) = crate::guided::encode(p, w, limit)? {
		return Ok(Some((crate::guided::LAYOUT, body)));
	}
	if !copies {
		return Ok(None);
	}
	let mut enc = range::Encoder::new();
	transfer::<true, true>(p, &mut [], w, [0; 4], |p, v| enc.bit(p, v))?;
	let packet = enc.finish()?;
	Ok((packet.len() < limit - limit / 32).then_some((COPY_LAYOUT, packet)))
}

pub(crate) fn restore(src: &[u8], raw: &mut [u8], w: usize, layout: u32) -> Result<()> {
	if !AREA.contains(&(raw.len() / 4)) {
		return Err(Error::Invalid);
	}
	if layout == COPY_LAYOUT {
		let mut dec = range::Decoder::new(src)?;
		transfer::<false, true>(&[], raw.as_chunks_mut::<4>().0, w, [0; 4], |p, _| dec.bit(p))?;
		return dec.finish();
	}
	let (rgb, body) = src.split_first_chunk::<3>().ok_or(Error::Invalid)?;
	let hidden = [rgb[0], rgb[1], rgb[2], 0];
	let mut dec = range::Decoder::new(body)?;
	transfer::<false, false>(&[], raw.as_chunks_mut::<4>().0, w, hidden, |p, _| dec.bit(p))?;
	dec.finish()
}

pub(crate) mod guided {
	use crate::{Error, Result, Symbols, filled, pack_events, reserved};

	pub(crate) const LAYOUT: u32 = u32::MAX - 31;
	const PIXELS: usize = 1 << 21;
	const CONTEXTS: usize = 3 * 32768;
	const MODELS: usize = 64;
	const LABEL: usize = MODELS + MODELS / 16;
	const ESCAPE: usize = 31;
	type Pixel = [u8; 4];

	fn cluster(counts: &[[u32; ESCAPE + 1]]) -> Result<Vec<u8>> {
		let mut labels = reserved(counts.len())?;
		let mut rates = [[0f32; MODELS]; ESCAPE + 1];
		let magnitude = std::array::from_fn::<_, { ESCAPE + 1 }, _>(|i| (i as f64 + 1.).log2());
		for row in counts {
			let total = row.iter().sum::<u32>().max(1);
			let cost = row.iter().zip(magnitude).map(|(&n, price)| price * f64::from(n)).sum::<f64>();
			let level = (MODELS as f64 / 4.) * (3. * cost / f64::from(total) + 1.).log2();
			labels.push((level as u8).min(MODELS as u8 - 1));
		}
		for turn in 0..4 {
			let mut usage = [1u32; MODELS];
			usage[0] += (CONTEXTS + 1 - counts.len()) as u32;
			let mut pooled = [[0u32; ESCAPE + 1]; MODELS];
			for (&id, row) in labels.iter().zip(counts) {
				usage[id as usize] += 1;
				for (v, &n) in pooled[id as usize].iter_mut().zip(row) {
					*v += n;
				}
			}
			for (id, row) in pooled.into_iter().enumerate() {
				let total = row.iter().sum::<u32>() as f32 + (ESCAPE as f32 + 1.) * 0.25;
				for (v, n) in rates.iter_mut().zip(row) {
					v[id] = (total / (n as f32 + 0.25)).log2();
				}
			}
			let cost =
				usage.map(|n| if turn == 0 { 0f32 } else { ((CONTEXTS + MODELS) as f32 / n as f32).log2() });
			for (id, row) in labels.iter_mut().zip(counts).skip(1) {
				let mut costs = cost;
				for (i, &n) in row.iter().enumerate() {
					if n == 0 {
						continue;
					}
					for j in 0..MODELS {
						costs[j] += n as f32 * rates[i][j];
					}
				}
				let mut best = 0;
				for j in 1..MODELS {
					if costs[j] < costs[best] {
						best = j;
					}
				}
				*id = best as u8;
			}
		}
		Ok(labels)
	}

	#[inline]
	fn level(v: i32) -> usize {
		(32 - v.unsigned_abs().leading_zeros()).min(7) as usize
	}

	const WEIGHT: [i32; 256] = {
		let mut values = [0; 256];
		let mut i = 0;
		while i < 256 {
			values[i] = 256 / (2 + i as i32);
			i += 1;
		}
		values
	};

	#[inline]
	fn fit(samples: [i32; 4], g: i32, matches: usize) -> ([i32; 4], i32, i32) {
		let mut scale = [0; 4];
		if matches != 0 {
			return (scale, 0, 0);
		}
		let dx = samples.map(|v| v - g);
		let (mut weight, mut sum, mut square, mut nearest) = (0, 0, 0, 256);
		let weights = dx.map(|x| {
			let a = WEIGHT[x.unsigned_abs() as usize];
			nearest = nearest.min(x.abs());
			weight += a;
			sum += a * x;
			square += a * x * x;
			a
		});
		let det = i64::from(weight * square - sum * sum);
		scale[0] = 1024;
		if det == 0 {
			return (scale, g - samples[0], nearest);
		}
		let inv = ((1i64 << 37) + det / 2) / det;
		for i in 1..4 {
			let factor = i64::from(weights[i] * (square - dx[i] * sum));
			scale[i] = ((factor * inv + (1 << 26)) >> 27) as i32;
			scale[0] -= scale[i];
		}
		(scale, 0, nearest)
	}

	fn walk<const READ: bool>(
		src: &[Pixel],
		dst: &mut [Pixel],
		w: usize,
		mut symbol: impl FnMut(usize, u16) -> Result<u16>,
	) -> Result<()> {
		const BASE: usize = 64;
		let mut previous = filled(w + 1, [0u8; 4])?;
		let mut error = filled(w, [0i32; 3])?;
		let len = if READ { dst.len() } else { src.len() };
		for start in (0..len).step_by(w) {
			let mut west = [0; 4];
			let mut corner = west;
			let mut ew = [0i32; 3];
			let mut lag = 0;
			let mut x = 0;
			while x < w {
				let i = start + x;
				let mut pixel = if READ { [255; 4] } else { src[i] };
				let neighbors = [west, previous[x], corner, previous[x + 1]];
				let en = error[x];
				let mut code = |key: usize, ch: usize, pred: i32, negative: bool| -> Result<i32> {
					let flip = 1 - 2 * i32::from(negative);
					let delta = ((i32::from(pixel[ch]) - pred) * flip) as i8;
					let mut v = ((delta << 1) ^ (delta >> 7)) as u8 as u16;
					if !READ
						&& ch == 1 && let Some(run) = crate::color_run::<BASE>(src, i, w, w - x)
					{
						v = run;
					}
					let v = symbol(key, v)?;
					if v >= 256 {
						return if ch == 1 { Ok(v as i32) } else { Err(Error::Invalid) };
					}
					if READ {
						let d = i32::from(v >> 1) ^ -i32::from(v & 1);
						pixel[ch] = (pred + d * flip) as u8;
					}
					Ok(i32::from(pixel[ch]) - pred)
				};
				let green = neighbors.map(|p| i32::from(p[1]));
				let [l, n, k, t] = green;
				let dx = n - k;
				let dy = l - k;
				let pred = (l + dx).clamp(l.min(n), l.max(n));
				let noise = ew[0].abs() + en[0].abs();
				let activity = level(2 * noise + dx.abs().min(dy.abs()) + (t - n).abs() / 2 + lag / 4);
				let flags = usize::from(ew[0] == 0)
					+ 2 * usize::from(en[0] == 0)
					+ 4 * usize::from(n == t)
					+ 8 * usize::from(pred == 0 || pred == 255)
					+ 16 * usize::from(l == n)
					+ 32 * usize::from(dx * dy > 0);
				let key = activity + 8 * (level(dx) + 8 * (level(dy) + 8 * flags));
				let negative = if l == n { ew[0] + en[0] < 0 } else { l + n < 2 * pred };
				let eg = code(key, 1, pred, negative)?;
				if eg >= 256 {
					let (n, back) = crate::run_extent::<BASE>(eg as u16, i, w, w - x)?;
					if READ {
						if back == 1 {
							let p = dst[i - 1];
							dst[i..i + n].fill(p);
						} else {
							dst.copy_within(i - w..i - w + n, i);
						}
					}
					corner = previous[x + n - 1];
					let p = if READ { &*dst } else { src };
					previous[x..x + n].copy_from_slice(&p[i..i + n]);
					west = p[i + n - 1];
					error[x..x + n].fill([0; 3]);
					lag = 0;
					ew = [0; 3];
					x += n;
					continue;
				}
				lag += eg.abs() - lag / 4;
				let g = pred + eg;
				let matches = usize::from(g == l)
					+ 2 * usize::from(g == n)
					+ 4 * usize::from(g == k)
					+ 8 * usize::from(g == t);
				let ([u, v, s, z], offset, nearest) = fit(green, g, matches);
				let nearest_px = neighbors[matches.trailing_zeros() as usize & 3];
				let mut prior = eg.abs();
				let mut current = [eg, 0, 0];
				for (j, ch) in [(1, 0), (2, 2)] {
					let [a, b, c, d] = neighbors.map(|p| i32::from(p[ch]));
					let pred = if matches != 0 {
						i32::from(nearest_px[ch])
					} else {
						let forecast = ((u * a + v * b + s * c + z * d + 512) >> 10) + offset;
						let (a, b, c, d) = (a - l, b - n, c - k, d - t);
						let diff = (forecast - g).clamp(a.min(b).min(c).min(d), a.max(b).max(c).max(d));
						(diff + g).clamp(0, 255)
					};
					let flags = (matches & 3)
						+ 4 * usize::from(a - l == b - n && b - n == c - k)
						+ 8 * usize::from(pred == 0 || pred == 255)
						+ 16 * usize::from(a == b)
						+ 32 * usize::from(b == c);
					let noise = level(ew[j].abs() + en[j].abs());
					let key = 32768 * j + level(prior) + 8 * (noise + 8 * (level(nearest) + 8 * flags));
					let trend = a + b - c - pred;
					let negative = if trend == 0 { ew[j] + en[j] < 0 } else { trend < 0 };
					current[j] = code(key, ch, pred, negative)?;
					prior = prior.max(current[j].abs());
				}
				ew = current;
				error[x] = current;
				west = pixel;
				corner = previous[x];
				previous[x] = pixel;
				if READ {
					dst[i] = pixel;
				}
				x += 1;
			}
		}
		Ok(())
	}

	pub(crate) fn encode(p: &[Pixel], w: usize, limit: usize) -> Result<Option<Vec<u8>>> {
		let mut work = reserved(3 * p.len())?;
		let mut counts = reserved(1024)?;
		let mut indices = filled(CONTEXTS, 0u32)?;
		counts.push([0u32; ESCAPE + 1]);
		walk::<false>(p, &mut [], w, |key, v| {
			let id = &mut indices[key];
			if *id == 0 {
				*id = counts.len() as u32;
				counts.try_reserve(1).map_err(|_| Error::Allocation)?;
				counts.push([0u32; ESCAPE + 1]);
			}
			counts[*id as usize][usize::from(v).min(ESCAPE)] += 1;
			work.push((*id << 9) | u32::from(v));
			Ok(v)
		})?;
		let classes = cluster(&counts)?;
		let escapes: usize = counts.iter().map(|v| v[ESCAPE] as usize).sum();
		drop(counts);
		let mut hist = filled(LABEL + 2, [0u32; crate::SYMBOLS])?;
		let mut events = reserved(work.len() + CONTEXTS + CONTEXTS / 8 + escapes)?;
		let mut push = |model: usize, value: usize| {
			hist[model][value] += 1;
			events.push(((model as u16) << 9) | value as u16);
		};
		for group in indices.as_chunks::<8>().0 {
			let labels = group.map(|id| classes[id as usize]);
			push(LABEL + 1, usize::from(crate::palette::occupancy(&labels)));
			for id in labels {
				if id != 0 {
					push(LABEL, id as usize);
				}
			}
		}
		for v in work {
			let id = classes[v as usize >> 9] as usize;
			let x = v as usize & 511;
			push(id, x.min(ESCAPE));
			if x >= ESCAPE {
				push(MODELS + id / 16, x);
			}
		}
		let packet = pack_events(&[], &hist, &events)?;
		Ok((packet.len() < limit - limit / 20).then_some(packet))
	}

	pub(crate) fn decode(data: &[u8], w: usize, bytes: usize) -> Result<Vec<u8>> {
		if w == 0
			|| bytes == 0
			|| bytes > PIXELS * 4
			|| !bytes.is_multiple_of(4)
			|| !(bytes / 4).is_multiple_of(w)
		{
			return Err(Error::Invalid);
		}
		let mut labels = filled(CONTEXTS, 0u8)?;
		let mut reader = Symbols::open(data, LABEL + 2)?;
		for group in labels.chunks_exact_mut(8) {
			let mut mask = reader.next(LABEL + 1)?;
			if mask > 255 {
				return Err(Error::Invalid);
			}
			while mask != 0 {
				let id = reader.next(LABEL)?;
				if id == 0 || id >= MODELS as u16 {
					return Err(Error::Invalid);
				}
				group[mask.trailing_zeros() as usize] = id as u8;
				mask &= mask - 1;
			}
		}
		let mut result = filled(bytes, 255)?;
		walk::<true>(&[], result.as_chunks_mut::<4>().0, w, |ctx, _| {
			let id = labels[ctx] as usize;
			let mut value = reader.next_dense(id)?;
			if value > ESCAPE as u16 {
				return Err(Error::Invalid);
			}
			if value == ESCAPE as u16 {
				value = reader.next_dense(MODELS + id / 16)?;
				if !(ESCAPE as u16..=511).contains(&value) {
					return Err(Error::Invalid);
				}
			}
			Ok(value)
		})?;
		reader.finish()?;
		Ok(result)
	}
}

pub(crate) mod opacity {
	use crate::{
		Result, filled,
		range::{self, Model},
	};

	impl<F: FnMut(u16, bool) -> Result<bool>> Model<F> {
		fn alpha(&mut self, ctx: usize, pred: u8, value: u8) -> Result<u8> {
			let base = 8 + ctx * 40;
			if pred != 0 && pred != 255 && self.bit(base + 36, matches!(value, 0 | 255))? {
				return Ok(if self.bit(base + 37, value == 255)? { 255 } else { 0 });
			}
			let d = value.wrapping_sub(pred);
			let code = 1 + usize::from((d << 1) ^ ((d as i8 >> 7) as u8));
			let u = self.integer::<8>(base, code)?;
			let n = (u - 1) as u8;
			Ok(pred.wrapping_add((n >> 1) ^ 0u8.wrapping_sub(n & 1)))
		}
	}

	fn transfer<const WRITE: bool>(
		src: &[[u8; 4]],
		dst: &mut [[u8; 4]],
		w: usize,
		io: impl FnMut(u16, bool) -> Result<bool>,
	) -> Result<()> {
		let mut model = Model::new(8 + 96 * 40, io)?;
		let size = if WRITE { src.len() } else { dst.len() };
		let mut errors = filled(w, 0u8)?;
		let mut last = false;
		for start in (0..size).step_by(w) {
			let mut left = 0u8;
			let mut prev = 0u8;
			let mut diag = 0u8;
			for x in (0..w).step_by(16) {
				let end = (x + 16).min(w);
				let i = start + x;
				let flat = WRITE && src[i..start + end].iter().all(|q| q[3] == left);
				let key = usize::from(last) + 2 * usize::from(left == 255) + 4 * usize::from(left == 0);
				last = model.bit(key, flat)?;
				if last {
					if !WRITE {
						for q in &mut dst[i..start + end] {
							q[3] = left;
						}
					}
					errors[x..end].fill(0);
					prev = 0;
					if start > 0 {
						let p = if WRITE { src } else { &*dst };
						diag = p[start - w + end - 1][3];
					}
					continue;
				}
				for (col, error) in (x..end).zip(&mut errors[x..end]) {
					let i = start + col;
					let p = if WRITE { src } else { &*dst };
					let up = if start > 0 { p[i - w][3] } else { 0 };
					let ne = if start > 0 && col + 1 < w { p[i - w + 1][3] } else { up };
					let samples = [left, up, diag, ne].map(i16::from);
					let (pred, bucket, orientation) = crate::graphics::prediction(samples, prev, *error);
					let pred = pred as u8;
					let group = usize::from(pred > 0) + usize::from(pred == 255);
					let ctx = group * 32 + bucket * 4 + orientation;
					let value = model.alpha(ctx, pred, p[i][3])?;
					if !WRITE {
						dst[i][3] = value;
					}
					prev = value.wrapping_sub(pred).cast_signed().unsigned_abs();
					*error = prev;
					left = value;
					diag = up;
				}
			}
		}
		Ok(())
	}

	pub(crate) fn encode(p: &[[u8; 4]], w: usize) -> Result<Vec<u8>> {
		let mut enc = range::Encoder::new();
		transfer::<true>(p, &mut [], w, |prob, value| enc.bit(prob, value))?;
		enc.finish()
	}

	pub(crate) fn restore(src: &[u8], p: &mut [[u8; 4]], w: usize) -> Result<()> {
		let mut dec = range::Decoder::new(src)?;
		transfer::<false>(&[], p, w, |prob, _| dec.bit(prob))?;
		dec.finish()
	}
}

pub(crate) mod matte_color {
	use crate::{Error, Result, Symbols, filled, pack_events, reserved, take, word};
	type Pixel = [u8; 4];
	const MODELS: usize = 120;
	const AREA: usize = 1 << 21;

	#[inline]
	fn nearby(p: &[Pixel], i: usize, x: usize, w: usize, c: usize) -> (i32, [i32; 4]) {
		let read = |j: usize| i32::from(p[j][c]);
		let mut west = if x > 0 { read(i - 1) } else { 128 };
		let north = if i >= w { read(i - w) } else { west };
		if x == 0 {
			west = north;
		}
		let corner = if i >= w && x > 0 { read(i - w - 1) } else { west };
		let east = if i >= w && x + 1 < w { read(i - w + 1) } else { north };
		let center = west + north - corner.clamp(west.min(north), west.max(north));
		(center, [west, north, corner, east])
	}

	#[inline]
	fn activity([l, n, _, e]: [i32; 4], left: i32, top: i32) -> usize {
		level(left.abs() + top.abs() + (((l - n).abs() + (e - n).abs()) >> 1))
	}

	#[inline]
	fn level(value: i32) -> usize {
		(32 - value.leading_zeros()).min(7) as usize
	}

	#[inline(always)]
	fn encode_symbol(pred: i32, actual: u8, sign: bool) -> u16 {
		if sign { (pred as u8).wrapping_sub(actual) as u16 } else { actual.wrapping_sub(pred as u8) as u16 }
	}

	#[inline(always)]
	fn decode_symbol(pred: i32, s: u16, sign: bool) -> u8 {
		if sign { (pred as u8).wrapping_sub(s as u8) } else { (pred as u8).wrapping_add(s as u8) }
	}

	fn pass<const READ: bool>(
		source: &[Pixel],
		dest: &mut [Pixel],
		w: usize,
		mut io: impl FnMut(usize, u16) -> Result<u16>,
	) -> Result<()> {
		let mut above = filled(w, [0i32; 3])?;
		let count = if READ { dest.len() } else { source.len() };
		for start in (0..count).step_by(w) {
			let mut west = [0i32; 3];
			let end = start + w;
			let mut i = start;
			while i < end {
				let x = i - start;
				let p = if READ { &*dest } else { source };
				let mut pixel = p[i];
				let vis = pixel[3] != 0;
				let (anchor, green) = nearby(p, i, x, w, 1);
				let z = west[0];
				let t = above[x][0];
				let base = activity(green, z, t);
				let ctx = base + if vis { (level(anchor.min(255 - anchor)) / 2) * 8 } else { 96 };
				let mut s = encode_symbol(anchor, pixel[1], z + t < 0);
				if !READ && let Some(run) = crate::color_run::<2>(p, i, w, end - i) {
					s = run;
				}
				let symbol = io(ctx, s)?;
				if symbol >= 256 {
					let (length, back) = crate::run_extent::<2>(symbol, i, w, end - i)?;
					if READ {
						let (before, after) = dest.split_at_mut(i);
						if back == 1 {
							let [r, g, b, _] = before[i - 1];
							for v in &mut after[..length] {
								*v = [r, g, b, v[3]];
							}
						} else {
							for (dst, src) in after[..length].iter_mut().zip(&before[i - w..]) {
								dst[..3].copy_from_slice(&src[..3]);
							}
						}
					}
					above[x..x + length].fill([0; 3]);
					west = [0; 3];
					i += length;
					continue;
				}
				if READ {
					pixel[1] = decode_symbol(anchor, symbol, z + t < 0);
				}
				let delta = i32::from(pixel[1]) - anchor;
				let dg = green.map(|v| v - anchor);
				let var = dg.iter().map(|g| g * g).sum::<i32>();
				let more = level(delta.abs()) / 2 * 8;
				let gain = i64::from(delta) * i64::from(u32::MAX / (var + 4) as u32 + 1);
				let mut cur = [delta, 0, 0];
				for (slot, c) in [(1, 0), (2, 2)] {
					let (mut pred, samples) = nearby(p, i, x, w, c);
					let [left, north, corner, east] = samples;
					let cross = (left - pred) * dg[0]
						+ (north - pred) * dg[1]
						+ (corner - pred) * dg[2]
						+ (east - pred) * dg[3];
					let product = gain * i64::from(cross + 4);
					let offset = (product / (1i64 << 32)) as i32;
					pred = (pred + offset).clamp(0, 255);
					let a = west[slot];
					let t = above[x][slot];
					let scale = activity(samples, a, t);
					let table = scale + if vis { 32 * slot + more } else { 96 + 8 * slot };
					let sym = io(table, encode_symbol(pred, pixel[c], a + t < 0))?;
					if sym >= 256 {
						return Err(Error::Invalid);
					}
					if READ {
						pixel[c] = decode_symbol(pred, sym, a + t < 0);
					}
					cur[slot] = i32::from(pixel[c]) - pred;
				}
				if READ {
					dest[i] = pixel;
				}
				above[x] = cur;
				west = cur;
				i += 1;
			}
		}
		Ok(())
	}

	fn band_size(p: &[Pixel], w: usize) -> Result<usize> {
		if w == 0 || w > AREA || p.is_empty() || !p.len().is_multiple_of(w) {
			return Err(Error::Limit);
		}
		Ok(AREA / w * w)
	}

	pub(crate) fn encode(p: &[Pixel], w: usize, limit: usize) -> Result<Option<Vec<u8>>> {
		let mut out = Vec::new();
		for src in p.chunks(band_size(p, w)?) {
			let mut hist = filled(MODELS, [0; crate::SYMBOLS])?;
			let mut events = reserved(src.len() * 3)?;
			pass::<false>(src, &mut [], w, |t, s| {
				hist[t][s as usize] += 1;
				events.push((t as u16) << 9 | s);
				Ok(s)
			})?;
			let packet = pack_events(&[], &hist, &events)?;
			if packet.len() + 4 >= limit.saturating_sub(out.len()) {
				return Ok(None);
			}
			out.try_reserve(packet.len() + 4).map_err(|_| Error::Allocation)?;
			out.extend_from_slice(&(packet.len() as u32).to_le_bytes());
			out.extend_from_slice(&packet);
		}
		Ok(Some(out))
	}

	pub(crate) fn decode(mut body: &[u8], p: &mut [Pixel], w: usize) -> Result<()> {
		for dst in p.chunks_mut(band_size(p, w)?) {
			let len = word(&mut body)? as usize;
			let mut stream = Symbols::open(take(&mut body, len)?, MODELS)?;
			pass::<true>(&[], dst, w, |t, _| stream.next_dense(t))?;
			stream.finish()?;
		}
		if !body.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(())
	}
}

pub(crate) mod levels {
	use crate::{Error, Result, encode_color, frame_header, read_full_header, reserved};

	pub(crate) const LAYOUT: u32 = u32::MAX - 33;
	pub(crate) const MASK: usize = 97;

	pub(crate) fn offer(
		rgba: &[u8],
		w: u32,
		h: u32,
		workers: usize,
		checksum: u32,
		layout: u32,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let pixels = rgba.as_chunks::<4>().0;
		if !(32768..=1 << 24).contains(&pixels.len()) || limit <= MASK + 24 {
			return Ok(None);
		}
		if !matches!(layout, crate::ALPHA_LAYOUT | crate::repeat::LAYOUT) && layout > h {
			return Ok(None);
		}
		let mut histogram = [[0u32; 256]; 3];
		for p in pixels {
			for c in 0..3 {
				histogram[c][p[c] as usize] += 1;
			}
		}
		let mut gain = 0u32;
		let mut map = [[0u8; 256]; 3];
		let mut mask = [0u8; MASK];
		for (c, bins) in histogram.iter().enumerate() {
			let high = bins[255] > bins[0];
			mask[0] |= (high as u8) << c;
			let mut rank = if high { bins.iter().filter(|&&n| n == 0).count() } else { 0 };
			let mut prev = 0;
			for (v, &n) in bins.iter().enumerate() {
				if n == 0 {
					continue;
				}
				if v > prev + 1 && bins[prev] != 0 {
					gain += n.min(bins[prev]) * (v - prev).ilog2();
				}
				mask[1 + c * 32 + v / 8] |= 1 << (v % 8);
				map[c][v] = rank as u8;
				rank += 1;
				prev = v;
			}
		}
		if gain as usize <= (MASK + 4) * 8 + pixels.len() / 32 {
			return Ok(None);
		}
		let mut raw = reserved(rgba.len())?;
		for &[r, g, b, a] in pixels {
			raw.extend_from_slice(&[map[0][r as usize], map[1][g as usize], map[2][b as usize], a]);
		}
		let color = encode_color(w, h, &raw, workers, checksum)?;
		if color.len() + MASK + 4 >= limit {
			return Ok(None);
		}
		let ([_, _, inner, _], body) = read_full_header(&color)?;
		let mut frame = frame_header(w, h, LAYOUT, checksum, MASK + 4 + body.len())?;
		frame.extend_from_slice(&mask);
		frame.extend_from_slice(&inner.to_le_bytes());
		frame.extend_from_slice(body);
		Ok(Some(frame))
	}

	pub(crate) fn restore(mask: &[u8], rgba: &mut [u8]) -> Result<()> {
		if mask[0] > 7 {
			return Err(Error::Invalid);
		}
		let mut map = [[256u16; 256]; 3];
		for (c, bits) in mask[1..].chunks_exact(32).enumerate() {
			let mut rank =
				if mask[0] & (1 << c) != 0 { bits.iter().map(|b| b.count_zeros() as usize).sum() } else { 0 };
			for v in 0..256 {
				if bits[v / 8] & (1 << (v % 8)) != 0 {
					map[c][rank] = v as u16;
					rank += 1;
				}
			}
		}
		for p in rgba.as_chunks_mut::<4>().0 {
			for c in 0..3 {
				p[c] = u8::try_from(map[c][p[c] as usize]).map_err(|_| Error::Invalid)?;
			}
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		#[test]
		fn sparse_levels_keep_endpoints_and_alpha() -> Result<()> {
			let mut raw = Vec::new();
			for i in 0u32..65536 {
				raw.extend_from_slice(&[
					(i as u8 & 31) * 8,
					255 - (i as u8 & 7) * 4,
					(i >> 5) as u8 & 248,
					if i % 4 == 0 { 0 } else { 255 },
				]);
			}
			let uncompressed = crate::frame(256, 256, 0, crate::crc(&raw), &raw)?;
			let packet = offer(&raw, 256, 256, 1, crate::crc(&raw), 0, uncompressed.len())?.unwrap();
			assert_eq!(crate::decode(&packet, 65536, 1)?.rgba, raw);
			Ok(())
		}
	}
}
