use super::{Error, Reader, Result};

#[derive(Default)]
struct Plane {
	weights: [[i32; 8]; 3],
	regime: u8,
	thresholds: [i32; 2],
	envelope: u8,
	slope: [i32; 2],
	adjustments: [[i32; 4]; 2],
}

#[derive(PartialEq, Clone, Copy)]
struct Curve {
	weights: [i32; 4],
	knots: [i32; 2],
}
impl Curve {
	const IDENTITY: Self = Self {
		weights: [256, 0, 0, 0],
		knots: [85, 170],
	};
	fn apply(self, x: i32) -> i32 {
		let [a, b, c, d] = self.weights;
		let [p, q] = self.knots;
		let sum = a * x + b * (x - p).max(0) + c * (x - q).max(0);
		(d + ((sum + 128) >> 8)).clamp(0, 255)
	}
}

pub(crate) struct Fit {
	pub order: [usize; 4],
	pub links: [i8; 3],
	pub phased: bool,
	pub extra_contexts: usize,
	width: usize,
	planes: [Plane; 4],
	cue: u8,
	blend: i32,
	curves: [Curve; 2],
	strips: Vec<u8>,
	regions: Vec<u8>,
}

fn weight(input: &mut Reader<'_>) -> Result<i32> {
	let code = i32::from(input.small()?);
	let w = (code >> 1) ^ -(code & 1);
	if w.abs() > 640 {
		return Err(Error::Invalid);
	}
	Ok(w)
}

impl Fit {
	pub fn read(input: &mut Reader<'_>, layout: u8, width: usize, rows: usize) -> Result<Self> {
		let channels = (layout & 7) as usize;
		if !(1..=4).contains(&channels) || layout & 32 == 0 {
			return Err(Error::Invalid);
		}
		let phased = channels == 1 && layout & 8 != 0;
		let mut model = Self {
			order: [1, 0, 2, 3],
			links: [0; 3],
			phased,
			extra_contexts: if phased { 8 } else { 0 },
			width,
			planes: Default::default(),
			cue: 0,
			blend: 0,
			curves: [Curve::IDENTITY; 2],
			strips: Vec::new(),
			regions: Vec::new(),
		};
		for plane in &mut model.planes[..channels] {
			for group in &mut plane.weights[..if phased { 2 } else { 3 }] {
				for tap in &mut group[..6] {
					*tap = weight(input)?;
				}
			}
		}
		if layout & 8 != 0 && !phased {
			let code = input.byte()?;
			let id = usize::from(code & 63);
			let orders = [
				[1, 0, 2, 3],
				[1, 2, 0, 3],
				[0, 1, 2, 3],
				[0, 2, 1, 3],
				[2, 1, 0, 3],
				[2, 0, 1, 3],
			];
			model.order = orders[id % 6];
			model.blend = *[0, 2, 4, 6, 8, -2, 10, -4, 12]
				.get(id / 6)
				.ok_or(Error::Invalid)?;
			if code & 128 != 0 {
				for link in &mut model.links {
					*link = input.byte()? as i8;
				}
				if layout & 128 == 0
					|| channels < 3 || model.links == [0; 3]
					|| model.links.iter().any(|v| v.unsigned_abs() > 96)
				{
					return Err(Error::Invalid);
				}
			}
			if code & 64 != 0 {
				if layout & 128 == 0 || channels != 3 {
					return Err(Error::Invalid);
				}
				model.extensions(input, rows)?;
			}
		}
		if layout & 16 != 0 {
			if phased {
				return Err(Error::Invalid);
			}
			let tiles = width.div_ceil(32) * rows.div_ceil(32);
			model.regions = input.take(tiles.div_ceil(8))?.to_vec();
			model.extra_contexts = channels.next_power_of_two() * 8;
		}
		Ok(model)
	}

	fn extensions(&mut self, input: &mut Reader<'_>, rows: usize) -> Result<()> {
		let mut tag = input.byte()?;
		if tag == 0 {
			return Err(Error::Invalid);
		}
		let strips = tag == 66;
		if strips {
			tag = input.byte()?;
		}
		if matches!(tag, 67 | 68) {
			for curve in &mut self.curves {
				if tag == 68 {
					let [p, q] = [input.byte()?, input.byte()?];
					if p == 0 || p >= q || q == 255 {
						return Err(Error::Invalid);
					}
					curve.knots = [p.into(), q.into()];
				}
				for w in &mut curve.weights {
					*w = weight(input)?;
				}
				let [a, b, c, _] = curve.weights;
				if [a, a + b, a + b + c].iter().any(|v| !(0..=640).contains(v)) {
					return Err(Error::Invalid);
				}
			}
			if self.curves == [Curve::IDENTITY; 2] {
				return Err(Error::Invalid);
			}
			tag = input.byte()?;
		}
		let planes = &mut self.planes[..3];
		for (id, tap) in [(65, 6), (69, 7)] {
			if tag == id {
				let mut any = false;
				for group in planes.iter_mut().flat_map(|p| &mut p.weights) {
					group[tap] = weight(input)?;
					any |= group[tap] != 0;
				}
				if !any {
					return Err(Error::Invalid);
				}
				tag = input.byte()?;
			}
		}
		if tag == 71 {
			let modes = input.byte()?;
			if !(1..64).contains(&modes) {
				return Err(Error::Invalid);
			}
			for (i, p) in planes.iter_mut().enumerate() {
				p.envelope = (modes >> (2 * i)) & 3;
				if p.envelope == 3 {
					return Err(Error::Invalid);
				}
			}
			tag = input.byte()?;
		}
		if tag == 72 {
			for w in planes.iter_mut().flat_map(|p| &mut p.slope) {
				*w = i32::from(input.byte()? as i8);
			}
			if planes.iter().all(|p| p.slope == [0, 0]) {
				return Err(Error::Invalid);
			}
			tag = input.byte()?;
		}
		if tag == 73 {
			self.cue = input.byte()?;
			if !(1..28).contains(&self.cue) {
				return Err(Error::Invalid);
			}
			tag = input.byte()?;
		}
		let (mut bits, step) = match tag {
			0..=63 => (u16::from(tag), 2),
			64 => (u16::from_le_bytes([input.byte()?, input.byte()?]), 3),
			_ => return Err(Error::Invalid),
		};
		for plane in planes.iter_mut() {
			plane.regime = (bits & ((1 << step) - 1)) as u8;
			bits >>= step;
			let [lo, hi] = match plane.regime {
				1 => [input.small()?, input.small()?],
				3 => [0, input.small()?],
				0 | 2 | 4 | 5 => [0, 0],
				_ => return Err(Error::Invalid),
			};
			if lo > hi || hi > 510 {
				return Err(Error::Invalid);
			}
			plane.thresholds = [lo.into(), hi.into()];
		}
		if bits != 0 || (step == 3 && planes.iter().all(|p| p.regime < 4)) {
			return Err(Error::Invalid);
		}
		if strips {
			for plane in planes {
				for w in plane.adjustments.iter_mut().flatten() {
					*w = weight(input)?;
				}
			}
			self.strips = input.take(rows.div_ceil(32))?.to_vec();
			if self.strips.len() < 2 || self.strips.iter().any(|&v| v >= 8) {
				return Err(Error::Invalid);
			}
		}
		Ok(())
	}

	pub fn offset(&self, pos: usize) -> usize {
		if self.regions.is_empty() {
			return 0;
		}
		let tile = (pos / self.width / 32) * self.width.div_ceil(32) + (pos % self.width) / 32;
		self.extra_contexts * usize::from((self.regions[tile / 8] >> (tile % 8)) & 1)
	}

	pub fn cue(&self, c: usize) -> [i32; 2] {
		let index = match c {
			1 => self.cue & 3,
			2 => self.cue >> 2,
			_ => 0,
		};
		[[0, 0], [1, 0], [2, 0], [4, 0], [0, 2], [1, 1], [0, 4]][index as usize]
	}

	pub fn predict(&self, c: usize, x: usize, y: usize, taps: [u16; 9], pixel: [u8; 4]) -> (i32, i32, u16) {
		let plane = &self.planes[c];
		let [w, n, nw, ne, nn, ww, nww, www, nnw] = taps.map(i32::from);
		let mut h = (n - nw).abs();
		let mut v = (w - nw).abs();
		let [lo, hi] = plane.thresholds;
		// If all the pixels around us are the same, all these differences are 0.
		// Regardless of the weights we end up predicting the pixel to our left.
		let features = [
			n - w,
			nw - w,
			ne - n,
			nn - n,
			ww - w,
			nww - nw,
			www - ww,
			nnw - nn,
		];
		let dot = |group: usize| {
			plane.weights[group]
				.iter()
				.zip(features)
				.map(|(a, b)| a * b)
				.sum::<i32>()
		};
		let mut value = 256 * w;
		// Every 32 rows we get to choose between two adjustments for each channel independently.
		if !self.strips.is_empty() {
			let class = (self.strips[y / 32] >> c) & 1;
			let [a, b, d, e] = plane.adjustments[usize::from(class)];
			value += a * (n - w) + b * (nw - w) + d * (nn - n) + e * (www - ww);
		}
		let limit = |p: i32| p.clamp(w.min(n), w.max(n));
		let [sx, sy] = plane.slope;
		value += 2 * (sx * (limit(2 * w - ww) - w) + sy * (limit(2 * n - nn) - n));
		let total = if plane.regime >= 4 {
			if plane.regime == 5 {
				h += (w - ww).abs();
				v += (n - nn).abs();
			}
			let level = [1, 2, 4]
				.into_iter()
				.filter(|scale| h.max(v) > scale * h.min(v) + 2)
				.count();
			let amount = [0, 1, 2, 4][level];
			4 * value + (4 - amount) * dot(0) + amount * dot(1 + usize::from(v > h))
		} else {
			let group = match plane.regime {
				_ if self.phased => (x ^ y) & 1,
				1 => usize::from(h.max(v) > lo) + usize::from(h.max(v) > hi),
				2 => usize::from(w.min(n) > nw) + 2 * usize::from(w.max(n) < nw),
				3 if h.max(v) <= hi => 0,
				3 => 1 + usize::from(h <= v),
				_ => usize::from(h > 2 * v) + 2 * usize::from(v > 2 * h),
			};
			4 * (value + dot(group))
		};
		let predicted = (total + 512) >> 10;
		let bounded = predicted.clamp(w.min(n).min(ne), w.max(n).max(ne));
		let predicted = match plane.envelope {
			1 => bounded,
			2 => (predicted + bounded + 1) >> 1,
			_ => predicted,
		};
		let a = i32::from(pixel[self.order[0]]);
		let lower = match c {
			1 => 255 - self.curves[0].apply(a),
			2 => {
				let d = i32::from(pixel[self.order[1]]) - a;
				255 - self.curves[1].apply((a + ((d * self.blend) >> 3)).clamp(0, 255))
			}
			_ => 0,
		};
		(predicted, ((total >> 4) + 32) & 63, lower as u16)
	}
}
