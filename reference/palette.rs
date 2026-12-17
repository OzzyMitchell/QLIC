use super::{
	Error, Reader, Result,
	entropy::{Stream, models},
};

type Pixel = [u8; 4];

fn copy(pixels: &mut [Pixel], start: usize, count: usize, back: usize) -> Result<()> {
	if back == 0 || back > start || count > pixels.len() - start {
		return Err(Error::Invalid);
	}
	// Copying forwards lets us reuse the pixels we just wrote. A copy of 10
	// pixels from 2 pixels back repeats the same pair 5 times.
	for i in start..start + count {
		pixels[i] = pixels[i - back];
	}
	Ok(())
}

fn run_length(input: &mut Reader<'_>, nibble: u8) -> Result<usize> {
	if nibble < 15 {
		return Ok(usize::from(nibble) + 1);
	}
	let mut length = 16u128;
	for shift in (0..usize::BITS).step_by(7) {
		let digit = input.byte()?;
		length += u128::from(digit & 127) << shift;
		if digit < 128 {
			return length.try_into().map_err(|_| Error::Invalid);
		}
	}
	Err(Error::Invalid)
}

pub(crate) fn palette(mut input: Reader<'_>, pixels: &mut [Pixel], width: usize) -> Result<()> {
	let count = usize::from(input.byte()?);
	if !(1..=15).contains(&count) {
		return Err(Error::Invalid);
	}
	let colors = input.take(count * 4)?.as_chunks::<4>().0;
	let mut i = 0;
	while i < pixels.len() {
		let token = input.byte()?;
		let n = run_length(&mut input, token & 15)?;
		let color = usize::from(token >> 4);
		// We have up to 15 colors numbered 0 through 14, so we can use 15 to mean
		// copy from the row above.
		if color == 15 {
			copy(pixels, i, n, width)?;
		} else {
			let value = *colors.get(color).ok_or(Error::Invalid)?;
			pixels[i..].get_mut(..n).ok_or(Error::Invalid)?.fill(value);
		}
		i += n;
	}
	input.finish()
}

fn ones(bytes: &[u8]) -> usize {
	bytes.iter().map(|b| b.count_ones() as usize).sum()
}

pub(crate) fn toggles(mut input: Reader<'_>, pixels: &mut [Pixel], _width: usize) -> Result<()> {
	let bits = usize::from(input.byte()?);
	if bits > 6 {
		return Err(Error::Invalid);
	}
	let colors = input.take(8)?.as_chunks::<4>().0;
	let dictionary = input.take((1 << bits) - 1)?;
	let blocks = input.take(pixels.len().div_ceil(512))?;
	let groups = input.take(ones(blocks))?;
	let codes = input.take((ones(groups) * bits).div_ceil(8))?;
	let mut groups = Reader::new(groups);
	let mut bit = 0;
	let mut ink = 0;
	// If this bit is 0 we can fill the next group of up to 64 pixels with the current color.
	for (i, group) in pixels.chunks_mut(64).enumerate() {
		if blocks[i / 8] & (1 << (i % 8)) == 0 {
			group.fill(colors[ink]);
			continue;
		}
		let mut mask = groups.byte()?;
		for span in group.chunks_mut(8) {
			if mask & 1 == 0 {
				span.fill(colors[ink]);
			} else {
				let mut code = 0;
				for k in 0..bits {
					code |= usize::from((codes[bit / 8] >> (bit % 8)) & 1) << k;
					bit += 1;
				}
				let edges = match dictionary.get(code) {
					Some(&pattern) => pattern,
					None => input.byte()?,
				};
				for (x, pixel) in span.iter_mut().enumerate() {
					ink ^= usize::from((edges >> x) & 1);
					*pixel = colors[ink];
				}
			}
			mask >>= 1;
		}
		if mask != 0 {
			return Err(Error::Invalid);
		}
	}
	groups.finish()?;
	input.finish()
}

pub(crate) fn indexed(mut input: Reader<'_>, pixels: &mut [Pixel], width: usize) -> Result<()> {
	let n = usize::from(input.byte()?) + 1;
	let mut table = [[0; 4]; 256];
	let colors = &mut table[..n];
	match input.byte()? {
		0 => colors.as_flattened_mut().copy_from_slice(input.take(4 * n)?),
		1 => {
			let alpha = input.byte()?;
			for color in colors.iter_mut() {
				color[..3].copy_from_slice(input.take(3)?);
				color[3] = alpha;
			}
		}
		_ => return Err(Error::Invalid),
	}
	let layout = input.word()?;
	if layout == u32::MAX - 8 {
		return Err(Error::Invalid);
	}
	super::raster(input, pixels, width, layout)?;
	for p in pixels {
		*p = *colors.get(p[0] as usize).ok_or(Error::Invalid)?;
	}
	Ok(())
}

fn number(next: &mut impl FnMut(usize) -> Result<u16>, context: usize) -> Result<usize> {
	let first = next(context)?;
	if first < 256 {
		return Ok(usize::from(first));
	}
	let mut n = usize::from(first & 255);
	for shift in [8, 15, 22] {
		let digit = u8::try_from(next(context + 1)?).map_err(|_| Error::Invalid)?;
		n |= usize::from(digit & 127) << shift;
		if digit < 128 {
			return Ok(n);
		}
	}
	Err(Error::Invalid)
}

pub(crate) fn repeat(mut input: Reader<'_>, pixels: &mut [Pixel], width: usize) -> Result<()> {
	if !(64..=1 << 24).contains(&pixels.len()) {
		return Err(Error::Limit);
	}
	let channels = usize::from(input.byte()?);
	let count = usize::from(u16::from_le_bytes([input.byte()?, input.byte()?]));
	if !(3..=4).contains(&channels) || count > 256 {
		return Err(Error::Invalid);
	}
	let colors = input.take(4 * count)?.as_chunks::<4>().0;
	if channels == 3 && colors.iter().any(|p| p[3] != 255) {
		return Err(Error::Invalid);
	}
	let tables = models(&mut input, 28)?;
	let mut stream = Stream::open(input, 4)?;
	let mut next = |context: usize| stream.next(&tables[context]);
	let mut i = 0;
	let mut back = 0;
	while i < pixels.len() {
		let literals = number(&mut next, 0)?;
		if literals > pixels.len() - i {
			return Err(Error::Invalid);
		}
		for _ in 0..literals {
			let north = if i >= width {
				pixels[i - width]
			} else {
				[0, 0, 0, 255]
			};
			let left = if i.is_multiple_of(width) {
				north
			} else {
				pixels[i - 1]
			};
			let corner = if i >= width && !i.is_multiple_of(width) {
				pixels[i - width - 1]
			} else {
				left
			};
			let class = usize::from(left != north) + 2 * usize::from(left != corner);
			let code = next(8 + class)?;
			if code == 256 {
				let mut delta = [0u8; 4];
				for (c, d) in delta.iter_mut().enumerate().take(channels) {
					*d = u8::try_from(next(12 + 4 * c + class)?).map_err(|_| Error::Invalid)?;
				}
				delta[0] = delta[0].wrapping_add(delta[1]);
				delta[2] = delta[2].wrapping_add(delta[1]);
				pixels[i] = std::array::from_fn(|c| {
					let [w, n, k] = [left[c], north[c], corner[c]].map(u16::from);
					(super::predict(w, n, k) as u8).wrapping_add(delta[c])
				});
			} else {
				pixels[i] = *colors.get(usize::from(code)).ok_or(Error::Invalid)?;
			}
			i += 1;
		}
		if i == pixels.len() {
			break;
		}
		let count = 4 + number(&mut next, 2)?;
		back = match next(6)? {
			0 => back,
			1 => 1,
			2 => width,
			3 => width - 1,
			4 => width + 1,
			5 => {
				let rows = number(&mut next, 4)? + 1;
				let offset = usize::from(next(7)?);
				if offset > 30 {
					return Err(Error::Invalid);
				}
				rows.checked_mul(width)
					.and_then(|v| v.checked_add(offset))
					.and_then(|v| v.checked_sub(15))
					.ok_or(Error::Invalid)?
			}
			6 => number(&mut next, 4)? + 1,
			_ => return Err(Error::Invalid),
		};
		copy(pixels, i, count, back)?;
		i += count;
	}
	stream.finish()
}

fn span_neighbors(pixels: &[Pixel], i: usize, width: usize) -> [super::Color; 3] {
	let color = |back: usize| {
		let [r, g, b, a] = pixels[i - back].map(u16::from);
		[g, r + 255 - g, b + 255 - g, a]
	};
	let x = i % width;
	[
		if x > 0 { color(1) } else { super::ORIGIN },
		if i >= width { color(width) } else { super::ORIGIN },
		if i >= width && x > 0 {
			color(width + 1)
		} else {
			super::ORIGIN
		},
	]
}

pub(crate) fn joint_context(spatial: usize, green: u8, alpha: u8) -> usize {
	match spatial {
		0..=7 if alpha == 0 => 80 + spatial,
		8..=23 => {
			let level = match (green as i8).unsigned_abs() {
				0 => 0,
				1..=7 => 1,
				_ => 2,
			};
			32 + 3 * (spatial - 8) + level
		}
		_ => spatial,
	}
}

fn span_literal(
	neighbors: [super::Color; 3],
	channels: u8,
	alpha: u8,
	next: &mut impl FnMut(usize) -> Result<u16>,
) -> Result<Pixel> {
	let read = |c: usize| {
		let [w, n, k] = neighbors.map(|p| p[c]);
		(super::predict(w, n, k), super::context(c, w, n, k))
	};
	let mut residual = |ctx| u8::try_from(next(ctx)?).map_err(|_| Error::Invalid);
	let mut a = alpha;
	if channels == 4 {
		let (pred, ctx) = read(3);
		a = (pred as u8).wrapping_add(residual(ctx)?);
	}
	let (pred, ctx) = read(0);
	let dg = residual(joint_context(ctx, 0, a))?;
	let g = (pred as u8).wrapping_add(dg);
	if channels == 1 {
		return Ok([g, g, g, a]);
	}
	let mut chroma = |c| -> Result<u8> {
		let (pred, ctx) = read(c);
		let center = (pred + u16::from(g)).clamp(255, 510) - 255;
		Ok((center as u8).wrapping_add(residual(joint_context(ctx, dg, a))?))
	};
	Ok([chroma(1)?, g, chroma(2)?, a])
}

pub(crate) fn spans(mut input: Reader<'_>, pixels: &mut [Pixel], width: usize, split: bool) -> Result<()> {
	let channels = input.byte()?;
	let alpha = input.byte()?;
	if !matches!(channels, 1 | 3 | 4) {
		return Err(Error::Invalid);
	}
	let mut commands = if split {
		let len = input.word()? as usize;
		let mut block = Reader::new(input.take(len)?);
		let tables = models(&mut block, 7)?;
		Some((Stream::open(block, 4)?, tables))
	} else {
		None
	};
	let tables = models(&mut input, if split { 88 } else { 106 })?;
	let mut stream = Stream::open(input, 4)?;
	let mut next = |ctx: usize| stream.next(&tables[ctx]);
	let mut prev = 0;
	let mut i = 0;
	while i < pixels.len() {
		let x = i % width;
		let (token, extra) = if let Some((ref mut cmds, ref models)) = commands {
			let token = cmds.next(&models[if x == 0 { 4 } else { prev }])?;
			let extra = if token >= 508 {
				number(&mut |c| cmds.next(&models[c]), 5)?
			} else {
				0
			};
			(token, extra)
		} else {
			let [w, n, k] = span_neighbors(pixels, i, width);
			let token = next(88 + 2 * super::context(0, w[0], n[0], k[0]) + usize::from(w == n))?;
			if token != 0 && token % 4 == 0 {
				return Err(Error::Invalid);
			}
			let extra = if token >= 508 { number(&mut next, 104)? } else { 0 };
			(token, extra)
		};
		let length = 1 + usize::from(token / 4) + extra;
		if length > width - x {
			return Err(Error::Invalid);
		}
		prev = usize::from(token % 4);
		if prev == 0 {
			for pos in i..i + length {
				pixels[pos] = span_literal(span_neighbors(pixels, pos, width), channels, alpha, &mut next)?;
			}
		} else {
			let back = match prev {
				1 if x > 0 => 1,
				2 => width,
				3 if x > 0 => width + 1,
				_ => return Err(Error::Invalid),
			};
			copy(pixels, i, length, back)?;
		}
		i += length;
	}
	if let Some((cmds, _)) = commands {
		cmds.finish()?;
	}
	stream.finish()
}
