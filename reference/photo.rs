use super::{
	Error, Reader, Result, decoder,
	entropy::{Stream, models},
	mask,
};

const ZIGZAG: [usize; 64] = [
	0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7,
	14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39,
	46, 53, 60, 61, 54, 47, 55, 62, 63,
];

struct Profile {
	sampling: u8,
	alpha: Option<u8>,
	tables: [[i32; 64]; 2],
}

pub(crate) fn decode(mut input: Reader<'_>, pixels: &mut [[u8; 4]], width: usize) -> Result<()> {
	let height = pixels.len() / width;
	if width < 8 || height < 8 || pixels.len() > 1 << 24 {
		return Err(Error::Limit);
	}
	let quality = input.byte()?;
	let flags = input.byte()?;
	let sampling = flags & 63;
	if sampling > 2 {
		return Err(Error::Invalid);
	}
	// Even if we're going to ignore the alpha byte we still have to actually
	// read it, otherwise everything after it is off by one byte. Not ideal.
	let alpha = (flags & 64 == 0).then_some(input.byte()?);
	let n = input.word()?;
	let mut tables = [
		mask::steps(quality & 127, false)?,
		mask::steps(quality & 127, true)?,
	];
	if quality & 128 != 0 {
		for v in tables.iter_mut().flatten() {
			*v = input.byte()?.into();
			if *v == 0 {
				return Err(Error::Invalid);
			}
		}
	}
	let profile = Profile {
		sampling,
		alpha,
		tables,
	};
	let strips = flags & 128 != 0;
	let rows = if strips { n as usize } else { height };
	if strips && (rows == 0 || rows >= height || !rows.is_multiple_of(16)) {
		return Err(Error::Invalid);
	}
	for strip in pixels.chunks_mut(rows * width) {
		let length = if strips { input.word()? } else { n };
		let correction_size = if strips {
			Some(input.word()? as usize)
		} else {
			None
		};
		let basis = Reader(input.take((length & 0x7fff_ffff) as usize)?);
		let size = correction_size.unwrap_or(input.rest().len());
		// We already need space for the decoded image, so we put the corrections there first and
		// add the prediction to them directly.
		decoder::correction(Reader(input.take(size)?), strip, width)?;
		profile.restore(basis, strip, width, length >> 31 != 0)?;
	}
	input.finish()
}

impl Profile {
	fn restore(
		&self,
		mut basis: Reader<'_>,
		pixels: &mut [[u8; 4]],
		width: usize,
		sparse: bool,
	) -> Result<()> {
		let height = pixels.len() / width;
		let models = models(&mut basis, 18)?;
		let mut stream = Stream::open(basis, 4)?;
		let mut planes = [Vec::new(), Vec::new(), Vec::new()];
		for (channel, plane) in planes.iter_mut().enumerate() {
			let chroma = usize::from(channel != 0);
			let steps = &self.tables[chroma];
			let w = if chroma == 1 && self.sampling != 0 {
				width.div_ceil(2)
			} else {
				width
			};
			let h = if chroma == 1 && self.sampling == 2 {
				height.div_ceil(2)
			} else {
				height
			};
			plane.resize(w * h, 0u8);
			for y in (0..h).step_by(8) {
				// We store how much the DC coefficient changed from the block to the left. For the
				// first block in each row we use 0 as the previous value.
				let mut dc = 0;
				for x in (0..w).step_by(8) {
					let mut coefficients = [0; 64];
					let mut pos = 0;
					while pos < 64 {
						let i = if sparse { ZIGZAG[pos] } else { pos };
						let context = 8 * chroma + (i / 8 + i % 8).min(7);
						let mut code = stream.next(&models[context])?;
						if code == 511 {
							let lo = stream.next(&models[16])?;
							let hi = stream.next(&models[17])?;
							if lo > 255 || hi > 31 {
								return Err(Error::Invalid);
							}
							code = lo + 256 * hi;
						} else if sparse && code >= 447 {
							if pos == 0 {
								return Err(Error::Invalid);
							}
							if code == 447 {
								break;
							}
							pos += usize::from(code - 447);
							if pos > 64 {
								return Err(Error::Invalid);
							}
							continue;
						}
						let mut value = i32::from(code / 2) ^ -i32::from(code % 2);
						if i == 0 {
							dc += value;
							value = dc;
						}
						coefficients[i] = value * steps[i];
						if coefficients[i].abs() > 2048 {
							return Err(Error::Invalid);
						}
						pos += 1;
					}
					let len = (w - x).min(8);
					for (dy, row) in mask::inverse(coefficients).iter().take(h - y).enumerate() {
						let start = (y + dy) * w + x;
						plane[start..start + len].copy_from_slice(&row[..len]);
					}
				}
			}
		}
		stream.finish()?;
		let [luma, cb, cr] = planes;
		for (i, pixel) in pixels.iter_mut().enumerate() {
			let chroma = |plane: &[u8]| {
				let x = i % width;
				let y = i / width;
				let w = width.div_ceil(2);
				let at = |x, y| i32::from(plane[y * w + x]);
				let edge = |p: usize, n: usize| {
					if p.is_multiple_of(2) {
						(p / 2).saturating_sub(1)
					} else {
						(p / 2 + 1).min(n - 1)
					}
				};
				let left = x / 2;
				let right = edge(x, w);
				let parity = (x % 2) as i32;
				let v = match self.sampling {
					0 => i32::from(plane[i]),
					1 => (3 * at(left, y) + at(right, y) + 1 + parity) / 4,
					_ => {
						let near = y / 2;
						let far = edge(y, height.div_ceil(2));
						let vertical = |x| 3 * at(x, near) + at(x, far);
						(3 * vertical(left) + vertical(right) + 8 - parity) / 16
					}
				};
				v - 128
			};
			let (u, v) = (chroma(&cb), chroma(&cr));
			let offsets = [91881 * v, -22554 * u - 46802 * v, 116130 * u];
			for (c, d) in pixel.iter_mut().zip(offsets) {
				let prediction = (i32::from(luma[i]) + ((d + 32768) >> 16)).clamp(0, 255);
				// 128 means we got the prediction exactly right. If we predicted 100
				// and the actual value was 103, the correction we'd store is 131.
				*c = (i32::from(*c) + prediction - 128) as u8;
			}
			if let Some(alpha) = self.alpha {
				pixel[3] = alpha;
			}
		}
		Ok(())
	}
}
