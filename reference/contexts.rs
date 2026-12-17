use super::{Error, Reader, Result};

pub(crate) struct Contexts {
	planes: Vec<(usize, Plane)>,
	count: usize,
	tiles: Vec<u8>,
	columns: usize,
	expand: bool,
}

enum Plane {
	Plain,
	Pool(u8, Vec<u8>),
	Tree(Vec<[u8; 2]>),
	Rules(Vec<u8>, Vec<u8>),
	Bins(u8, i32, u8, Vec<u8>),
}

fn labels(input: &mut Reader<'_>, n: usize, rows: usize, bits: usize) -> Result<Vec<u8>> {
	let mut result = Vec::with_capacity(rows * 8);
	for bytes in input.take(rows * bits)?.chunks_exact(bits) {
		let mut packed = [0; 4];
		packed[..bits].copy_from_slice(bytes);
		let row = u32::from_le_bytes(packed);
		for i in 0..8 {
			let label = (row >> (i * bits)) & ((1 << bits) - 1);
			if label as usize >= n {
				return Err(Error::Invalid);
			}
			result.push(label as u8);
		}
	}
	Ok(result)
}

fn pool(input: &mut Reader<'_>) -> Result<(usize, Plane)> {
	let id = input.byte()?;
	let max = match id {
		0 => return Ok((8, Plane::Plain)),
		3 | 4 | 7 | 9 | 10 => 8,
		11 | 13 | 14 => 16,
		_ => return Err(Error::Invalid),
	};
	let n = usize::from(input.byte()?);
	if !(1..=max).contains(&n) {
		return Err(Error::Invalid);
	}
	Ok((
		n,
		Plane::Pool(id, labels(input, n, 4, if n > 8 { 4 } else { 3 })?),
	))
}

fn lookup(input: &mut Reader<'_>) -> Result<(usize, Plane)> {
	let header = input.byte()?;
	let n = usize::from(header & !64);
	if !(1..=16).contains(&n) {
		return Err(Error::Invalid);
	}
	let valid = |rule: u8| matches!(rule>>4,1..=7|9..=13) && rule & 15 < 15;
	let plane = if header & 64 != 0 {
		let code = input.byte()?;
		let origin = i16::from_le_bytes([input.byte()?, input.byte()?]);
		let rule = input.byte()?;
		if !valid(code) || code & 15 > 9 || (rule != 255 && !valid(rule)) {
			return Err(Error::Invalid);
		}
		Plane::Bins(code, i32::from(origin), rule, labels(input, n, 8, 4)?)
	} else {
		let mut rules = input.take(3)?.to_vec();
		if rules[2] == 255 {
			rules.pop();
		}
		if !rules.iter().copied().all(valid) {
			return Err(Error::Invalid);
		}
		let map = labels(input, n, 1 << rules.len(), 4)?;
		Plane::Rules(rules, map)
	};
	Ok((n, plane))
}

fn tree(input: &mut Reader<'_>) -> Result<(usize, Plane)> {
	let n = usize::from(input.byte()?);
	if !(3..=63).contains(&n) || n & 1 == 0 {
		return Err(Error::Invalid);
	}
	let mut depth = [0; 63];
	let mut seen = [false; 32];
	let leaves = n.div_ceil(2);
	let mut nodes = Vec::with_capacity(n);
	for i in 0..n {
		if i != 0 && depth[i] == 0 {
			return Err(Error::Invalid);
		}
		let rule = input.byte()?;
		let value = input.byte()?;
		let j = usize::from(value);
		if rule == 255 {
			if j >= leaves || seen[j] {
				return Err(Error::Invalid);
			}
			seen[j] = true;
		} else {
			if rule & 15 == 15 || j <= i || j + 1 >= n || depth[i] >= 7 || depth[j] != 0 || depth[j + 1] != 0
			{
				return Err(Error::Invalid);
			}
			depth[j] = depth[i] + 1;
			depth[j + 1] = depth[i] + 1;
		}
		nodes.push([rule, value]);
	}
	Ok((leaves, Plane::Tree(nodes)))
}

impl Contexts {
	pub(crate) fn read(input: &mut Reader<'_>, tag: u8, width: usize, pixels: usize) -> Result<Self> {
		let columns = width.div_ceil(32);
		let mut tiles = Vec::new();
		let mut mask = 0;
		let mut rules = false;
		match tag {
			6 => {}
			14 => {
				tiles = input.take(columns * (pixels / width).div_ceil(32))?.to_vec();
				if tiles[0] & 64 != 0 || tiles[1..].iter().any(|&v| v > 63) || input.take(2)? != [10, 6] {
					return Err(Error::Invalid);
				}
			}
			18 => {
				let code = input.byte()?;
				rules = code & 128 != 0;
				mask = code & 127;
				if !(1..=7).contains(&mask) || (mask != 7 && input.byte()? != 6) {
					return Err(Error::Invalid);
				}
			}
			_ => return Err(Error::Invalid),
		}
		let mut pools = Vec::new();
		if mask != 7 {
			for _ in 0..3 {
				pools.push(pool(input)?);
			}
		}
		let pooled = tiles.first().is_some_and(|t| t & 128 != 0);
		if pooled != pools.iter().any(|p| matches!(p.1, Plane::Pool(11, _))) {
			return Err(Error::Invalid);
		}
		let mut count = 0;
		let mut planes = Vec::new();
		let mut pools = pools.into_iter();
		// One channel can use a tree while another uses a lookup. We number their tables
		// consecutively so table 0 for one channel doesn't overlap table 0 for another.
		for c in 0..3 {
			let fallback = pools.next();
			let (size, plane) = if mask & (1 << c) == 0 {
				fallback.ok_or(Error::Invalid)?
			} else if rules {
				lookup(input)?
			} else {
				tree(input)?
			};
			planes.push((count, plane));
			count += size;
		}
		let expand = !tiles.is_empty() && !pooled;
		if expand {
			count *= 4;
		}
		Ok(Self {
			planes,
			count,
			tiles,
			columns,
			expand,
		})
	}
	pub(crate) fn count(&self) -> usize {
		self.count
	}

	#[allow(clippy::too_many_arguments)]
	pub(crate) fn table(
		&self,
		c: usize,
		x: usize,
		y: usize,
		bucket: usize,
		[w, n, nw]: [i32; 3],
		[a, b]: [i32; 2],
		center: u8,
		brightness: u8,
		prior_error: i32,
		phase: i32,
		predicted: i32,
		h: u16,
		v: u16,
	) -> usize {
		let (base, plane) = &self.planes[c];
		let tile = || usize::from((self.tiles[y / 32 * self.columns + x / 32] >> (2 * c)) & 3);
		let near = center.min(255 - center);
		let outside = nw < w.min(n) || nw > w.max(n);
		let raw = |id| match id {
			0 => bucket as i32,
			1 => (n - nw).abs(),
			2 => (w - nw).abs(),
			3 => w - n,
			4 => w + n - 2 * nw,
			5 => i32::from(near),
			6 => i32::from(center),
			7 => i32::from(brightness),
			8 => prior_error.abs(),
			9 => a.abs(),
			10 => b.abs(),
			11 => a + b,
			12 => a - b,
			13 => w + n,
			14 => (8 + magnitude(n - nw) - magnitude(w - nw)).clamp(0, 15),
			_ => i32::from(a * b < 0) + 2 * i32::from(w > n) + 4 * i32::from(outside),
		};
		let test = |rule: u8| {
			let id = rule >> 4;
			let z = raw(id);
			let level = match id {
				1 | 2 | 5 | 8 | 9 | 10 => magnitude(z),
				3 | 4 | 11 | 12 => {
					if z < 0 {
						7 - magnitude(z) / 2
					} else {
						8 + magnitude(z) / 2
					}
				}
				6 | 7 => z / 16,
				13 => (z / 64).min(15),
				_ => z,
			};
			usize::from(level > i32::from(rule & 15))
		};
		// If two different cases give us similar residuals we can have them use
		// the same probability table.
		let index = |map: &[u8], row: usize| usize::from(map[row * 8 + bucket]);
		let label = match plane {
			Plane::Plain => bucket,
			Plane::Pool(id, map) => {
				let class = match id {
					3 => [2, 8, 32].partition_point(|&t| near >= t),
					4 => usize::from(brightness) / 64,
					7 => {
						if c == 0 {
							0
						} else {
							[1, 3, 9].partition_point(|&t| prior_error.abs() >= t)
						}
					}
					9 => {
						if h | v == 0 {
							3
						} else if h > 2 * v {
							1
						} else if v > 2 * h {
							2
						} else {
							0
						}
					}
					10 => usize::from(outside) + 2 * usize::from(w > n),
					11 => tile(),
					_ => {
						let edge = (w + n - nw).clamp(w.min(n), w.max(n));
						let step = if *id == 14 { (edge - predicted).signum() } else { 0 };
						let f = (((phase >> 4) & 3) + step).clamp(0, 3) as usize;
						if a + b < 0 { 3 - f } else { f }
					}
				};
				index(map, class)
			}
			Plane::Rules(rules, map) => index(
				map,
				rules.iter().enumerate().map(|(i, &rule)| test(rule) << i).sum(),
			),
			Plane::Bins(code, origin, rule, map) => {
				let max = if *rule == 255 { 7 } else { 3 };
				let bin = ((raw(code >> 4) - origin) >> (code & 15)).clamp(0, max);
				index(map, bin as usize | (test(*rule) << 2))
			}
			Plane::Tree(nodes) => {
				let mut i = 0;
				loop {
					let [rule, next] = nodes[i];
					if rule == 255 {
						break usize::from(next);
					}
					i = usize::from(next) + test(rule);
				}
			}
		};
		let table = base + label;
		if self.expand { table * 4 + tile() } else { table }
	}
}

fn magnitude(value: i32) -> i32 {
	let v = value.unsigned_abs() + 1;
	let k = v.ilog2();
	(2 * k + (((v * 2) >> k) & 1)).min(15) as i32
}

pub(crate) struct Guide([(u8, [i32; 6]); 3]);

impl Guide {
	pub(crate) fn read(input: &mut Reader<'_>) -> Result<Self> {
		let mut planes = [(0, [0; 6]); 3];
		for (kind, weights) in &mut planes[1..] {
			*kind = input.byte()?;
			if *kind == 0 {
				continue;
			}
			if *kind > 3 {
				return Err(Error::Invalid);
			}
			for weight in weights {
				*weight = i32::from(i16::from_le_bytes([input.byte()?, input.byte()?]));
				if weight.abs() > 640 {
					return Err(Error::Invalid);
				}
			}
		}
		if planes.iter().all(|p| p.0 == 0) {
			return Err(Error::Invalid);
		}
		Ok(Self(planes))
	}

	pub(crate) fn corrections(
		&self,
		c: usize,
		pixels: &[[u8; 4]],
		width: usize,
		first: usize,
		errors: &[i16],
		first_errors: &[i16],
	) -> Vec<i16> {
		let (kind, weights) = self.0[c];
		if kind == 0 {
			return Vec::new();
		}
		let g = |i: usize| i32::from(pixels[i][first]);
		let e = |i: usize| i32::from(errors[i]);
		(0..pixels.len())
			.map(|i| {
				let x = i % width;
				let l = usize::from(x > 0);
				let r = usize::from(x + 1 < width);
				let n = if i >= width { i - width } else { i };
				let s = if i + width < pixels.len() { i + width } else { i };
				let features = match kind {
					1 => [i - l, n, i + r, s, n + r, s - l].map(|j| g(j) - g(i)),
					2 => [i, i - l, n, i + r, s, n + r].map(e),
					_ => [
						i32::from(first_errors[i]),
						e(i) - e(i - l),
						e(i) - e(n),
						g(i - l) + g(i + r) - 2 * g(i),
						g(n) + g(s) - 2 * g(i),
						g(i + r) - g(i - l),
					],
				};
				let sum = features.into_iter().zip(weights).map(|(x, w)| x * w).sum::<i32>();
				((sum + 128) >> 8) as i16
			})
			.collect()
	}
}
