use super::{
	Error, Image, MODULUS, ORIGIN, Reader, Result, context, crc32,
	entropy::{Stream, models},
	graphics, palette, pixel_count, predict,
};

pub fn decode(source: &[u8], max_pixels: usize) -> Result<Image> {
	let mut input = Reader::new(source);
	let (width, height, mut layout) = match input.take(4)? {
		b"QR1D" => (input.word()?, input.word()?, input.word()?),
		b"QC1D" => {
			// I'm relatively certain you can't have an image that's 0 pixels wide, so
			// we get to use 0 for 1 pixel and 255 for 256 pixels. Same goes for height.
			let w = u32::from(input.byte()?) + 1;
			let h = u32::from(input.byte()?) + 1;
			let tag = input.byte()?;
			let layout = match tag {
				0..=231 => u32::from(tag),
				232 => h,
				_ => u32::MAX - u32::from(255 - tag),
			};
			(w, h, layout)
		}
		_ => return Err(Error::Invalid),
	};
	let checksum = input.word()?;
	let count = pixel_count(width, height, max_pixels)?;
	let w = width as usize;
	let mut levels = None;
	// We read the level map first, but we need the decoded pixels before we can put the
	// original channel values back.
	if layout == u32::MAX - 33 {
		levels = Some(Reader::new(input.take(97)?));
		layout = input.word()?;
	}
	let mut alpha = None;
	if layout == u32::MAX - 27 {
		let len = input.word()? as usize;
		alpha = Some(Reader::new(input.take(len)?));
		layout = input.word()?;
	}
	let mut pixels = Vec::new();
	pixels.try_reserve_exact(count).map_err(|_| Error::Limit)?;
	pixels.resize(count, [0u8; 4]);
	// For a regular raster this tells us how many rows are in a band. We count down from u32::MAX
	// for the special layouts.
	match u32::MAX - layout {
		8 => palette::indexed(input, &mut pixels, w)?,
		28 => {
			graphics::opacity(alpha.take().ok_or(Error::Invalid)?, &mut pixels, w)?;
			graphics::graphics(input, &mut pixels, w, layout)?;
		}
		30..=32 if alpha.is_none() => graphics::graphics(input, &mut pixels, w, layout)?,
		1 => super::photo::decode(input, &mut pixels, w)?,
		26 => super::mask::decode(input, &mut pixels, w)?,
		29 if alpha.is_some() && width >= 64 && height >= 64 => {
			// The encoder added pixels at the top and left to line up the 8x8 blocks. Once we've
			// decoded the image we can crop those back out.
			let (&offset, body) = input.rest().split_last().ok_or(Error::Invalid)?;
			let dx = usize::from(offset & 15);
			let dy = usize::from(offset >> 4);
			let stride = w.checked_add(dx).ok_or(Error::Limit)?;
			let size = stride.checked_mul(height as usize + dy).ok_or(Error::Limit)?;
			pixels.try_reserve_exact(size - count).map_err(|_| Error::Limit)?;
			pixels.resize(size, [0; 4]);
			super::photo::decode(Reader::new(body), &mut pixels, stride)?;
			for y in 0..height as usize {
				let start = (y + dy) * stride + dx;
				pixels.copy_within(start..start + w, y * w);
			}
			pixels.truncate(count);
		}
		3..=7 | 27..=33 => return Err(Error::Invalid),
		_ => raster(input, &mut pixels, w, layout)?,
	}
	if let Some(stream) = alpha {
		graphics::opacity(stream, &mut pixels, w)?;
	}
	if let Some(mask) = levels {
		graphics::levels(mask, &mut pixels, w)?;
	}
	let rgba = pixels.into_flattened();
	if crc32(&rgba) != checksum {
		return Err(Error::Invalid);
	}
	Ok(Image { width, height, rgba })
}

pub(crate) fn raster(mut input: Reader<'_>, pixels: &mut [[u8; 4]], width: usize, layout: u32) -> Result<()> {
	if layout == u32::MAX {
		return palette::palette(input, pixels, width);
	}
	if layout == u32::MAX - 2 {
		return palette::repeat(input, pixels, width);
	}
	if layout == 0 {
		return raw(input, pixels);
	}
	let n = width.checked_mul(layout as usize).ok_or(Error::Limit)?;
	if n > pixels.len() || n > 1 << 21 {
		return Err(Error::Invalid);
	}
	for band in pixels.chunks_mut(n) {
		let len = input.word()? as usize;
		decode_band(Reader::new(input.take(len)?), band, width, false)?;
	}
	input.finish()
}

fn decode_band(mut packet: Reader<'_>, band: &mut [[u8; 4]], width: usize, grid: bool) -> Result<()> {
	let mode = packet.byte()?;
	match mode {
		0 => raw(packet, band),
		24 if !grid => palette::toggles(packet, band, width),
		25 if !grid => decode_grid(packet, band, width),
		160 | 168 => palette::spans(packet, band, width, mode == 168),
		2 | 66 | 130 | 194 if grid => plain(packet, band, width, mode),
		1 | 3 | 4 | 65 | 67 | 129 | 131 | 132 | 147 | 193 | 195 | 211 => plain(packet, band, width, mode),
		_ => super::planes::decode(packet, band, width, mode, grid),
	}
}

fn raw(input: Reader<'_>, pixels: &mut [[u8; 4]]) -> Result<()> {
	if input.rest().len() != pixels.len() * 4 {
		return Err(Error::Invalid);
	}
	pixels.as_flattened_mut().copy_from_slice(input.rest());
	Ok(())
}

fn plain(mut input: Reader<'_>, pixels: &mut [[u8; 4]], width: usize, mode: u8) -> Result<()> {
	let channels = usize::from(mode & 7);
	let joint = mode & 128 != 0;
	let alpha = if mode & 64 != 0 { input.byte()? } else { 255 };
	let tables = models(&mut input, if joint { 104 } else { 8 * channels })?;
	let mut streams = Vec::new();
	if mode & 16 == 0 {
		streams.push(Stream::open(input, 4)?);
	} else {
		for _ in 0..8 {
			let n = input.word()? as usize;
			streams.push(Stream::open(Reader::new(input.take(n)?), 1)?);
		}
		input.finish()?;
	}
	let mut above = vec![ORIGIN; width];
	let order: &[usize] = if joint && channels == 4 {
		&[3, 0, 1, 2]
	} else {
		&[0, 1, 2, 3][..channels]
	};
	for (y, row) in pixels.chunks_mut(width).enumerate() {
		let index = y % streams.len();
		let stream = &mut streams[index];
		let mut left = ORIGIN;
		let mut corner = ORIGIN;
		for (p, top) in row.iter_mut().zip(&mut above) {
			let key = |c: usize| context(c, left[c], top[c], corner[c]);
			// If the entire pixel is the same as one of its neighbors we copy
			// it. Then only read residuals for command 3.
			let command = if joint {
				let k = 88 + 2 * key(0) + usize::from(left == *top);
				stream.next(&tables[k])?
			} else {
				3
			};
			let value = match command {
				0 => left,
				1 => *top,
				2 => corner,
				3 => {
					let mut color = ORIGIN;
					let mut green = 0;
					for &c in order {
						let mut k = key(c);
						if joint {
							k = palette::joint_context(k, green, color[3] as u8);
						}
						let residual = stream.next(&tables[k])?;
						if residual >= MODULUS[c] {
							return Err(Error::Invalid);
						}
						if c == 0 {
							green = residual as u8
						}
						color[c] = (predict(left[c], top[c], corner[c]) + residual) % MODULUS[c];
					}
					color
				}
				_ => return Err(Error::Invalid),
			};
			let [g, r, b, a] = value;
			// [255, 0, 0, 0] and [0, 0, 0, 0] look exactly the same. But we
			// still need that 255 back for this to be lossless.
			let restore =
				|v: u16| u8::try_from(i32::from(v) + i32::from(g) - 255).map_err(|_| Error::Invalid);
			*p = [
				restore(r)?,
				g as u8,
				restore(b)?,
				if channels == 4 { a as u8 } else { alpha },
			];
			corner = *top;
			*top = value;
			left = value;
		}
	}
	for stream in streams {
		stream.finish()?;
	}
	Ok(())
}

pub(crate) fn correction(mut input: Reader<'_>, pixels: &mut [[u8; 4]], width: usize) -> Result<()> {
	if input.take(4)? != b"QR1D"
		|| input.word()? as usize != width
		|| input.word()? as usize != pixels.len() / width
	{
		return Err(Error::Invalid);
	}
	let layout = input.word()?;
	let checksum = input.word()?;
	if layout == u32::MAX - 7 {
		super::mask::correction(input, pixels)?;
	} else {
		raster(input, pixels, width, layout)?;
	}
	if crc32(pixels.as_flattened()) != checksum {
		return Err(Error::Invalid);
	}
	Ok(())
}
fn decode_grid(mut r: Reader<'_>, pixels: &mut [[u8; 4]], w: usize) -> Result<()> {
	let mask = r.byte()?;
	let phases = r.byte()?;
	let alpha = r.byte()?;
	let h = pixels.len() / w;
	if !(1..=7).contains(&mask) || w < 2 || h < 2 || phases >= 64 {
		return Err(Error::Invalid);
	}
	let base = r.word()? as usize;
	let size = r.word()? as usize;
	if (base == 0) != (mask == 7) {
		return Err(Error::Invalid);
	}
	if base != 0 {
		decode_band(Reader::new(r.take(base)?), pixels, w, true)?
	}
	let stride = w.div_ceil(2);
	let mut anchors = vec![[0; 4]; stride * h.div_ceil(2)];
	decode_band(Reader::new(r.take(size)?), &mut anchors, stride, true)?;
	let order = [1, 0, 2];
	for (i, p) in pixels.iter_mut().enumerate() {
		let old = *p;
		let mut used = [0, 0];
		for c in order {
			let sampled = usize::from(mask & (1 << c) != 0);
			let channel = order[used[sampled]];
			used[sampled] += 1;
			p[c] = if sampled == 0 {
				old[channel]
			} else {
				// Red, green and blue can each line up with a different
				// pixel in the same 2x2 block.
				let phase = usize::from(phases >> (2 * c)) & 3;
				let x = (i % w).saturating_sub(phase & 1) / 2;
				let y = (i / w).saturating_sub(phase >> 1) / 2;
				anchors[y * stride + x][channel]
			};
		}
		p[3] = alpha;
	}
	// If only a handful of samples didn't fit the grid, we store where they
	// are and how far off they were.
	let mut pos = 0usize;
	while !r.rest().is_empty() {
		for shift in [0, 7, 14] {
			let byte = r.byte()?;
			pos += usize::from(byte & 127) << shift;
			if byte < 128 {
				break;
			}
			if shift == 14 {
				return Err(Error::Invalid);
			}
		}
		let delta = r.byte()?;
		if delta == 0 || mask & (1 << (pos % 3)) == 0 {
			return Err(Error::Invalid);
		}
		let v = &mut pixels.get_mut(pos / 3).ok_or(Error::Invalid)?[pos % 3];
		*v = v.wrapping_add(delta);
		pos += 1;
	}
	Ok(())
}
