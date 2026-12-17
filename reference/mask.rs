use super::{
	Error, Reader, Result,
	entropy::{Stream, models},
};
use std::array::from_fn;

const BASIS: [[i64; 8]; 4] = [
	[8192, 11363, 10703, 9633, 8192, 6437, 4433, 2260],
	[8192, 9633, 4433, -2259, -8192, -11362, -10704, -6436],
	[8192, 6437, -4433, -11362, -8192, 2261, 10704, 9633],
	[8192, 2260, -10703, -6436, 8192, 9633, -4433, -11363],
];
const LUMA: [i32; 64] = [
	16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17,
	22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78,
	87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

pub(super) fn steps(q: u8, chroma: bool) -> Result<[i32; 64]> {
	if !(1..=100).contains(&q) {
		return Err(Error::Invalid);
	}
	let q = i32::from(q);
	let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
	let mut base = LUMA;
	if chroma {
		base.fill(99);
		for (i, row) in [&[17, 18, 24, 47][..], &[18, 21, 26, 66], &[24, 26, 56], &[47, 66]]
			.iter()
			.enumerate()
		{
			base[8 * i..8 * i + row.len()].copy_from_slice(row)
		}
	}
	Ok(base.map(|n| ((scale * n + 50) / 100).clamp(1, 255)))
}

fn transform(line: [i32; 8], shift: u32, inverse: bool) -> [i32; 8] {
	from_fn(|i| {
		let mut sum = 1i64 << (shift - 1);
		for (j, v) in line.into_iter().enumerate() {
			let (x, k) = if inverse { (i, j) } else { (j, i) };
			let weight = BASIS[x.min(7 - x)][k];
			let sign = if x >= 4 && k % 2 != 0 { -1 } else { 1 };
			sum += sign * weight * i64::from(v);
		}
		(sum >> shift) as i32
	})
}

pub(super) fn inverse(values: [i32; 64]) -> [[u8; 8]; 8] {
	let columns: [_; 8] = from_fn(|x| transform(from_fn(|y| values[y * 8 + x]), 11, true));
	from_fn(|y| {
		transform(from_fn(|x| columns[x][y]), 18, true)
			.map(|v| ((v + 512).rem_euclid(1024) - 384).clamp(0, 255) as u8)
	})
}

fn render(bits: u64, steps: &[i32; 64]) -> [[u8; 8]; 8] {
	// The mask itself is black and white, but after the transform and quantization we can get
	// shades of gray as well.
	let rows = bits
		.to_le_bytes()
		.map(|b| transform(from_fn(|x| if b & (1 << x) == 0 { 127 } else { -128 }), 11, false));
	let columns: [_; 8] = from_fn(|x| transform(from_fn(|y| rows[y][x]), 15, false));
	inverse(from_fn(|i| {
		let v = columns[i % 8][i / 8];
		let s = steps[i];
		v.signum() * ((v.abs() + 4 * s) / (8 * s)) * s
	}))
}

pub(crate) fn decode(mut input: Reader<'_>, pixels: &mut [[u8; 4]], width: usize) -> Result<()> {
	if pixels.len() > 1 << 24 {
		return Err(Error::Limit);
	}
	let height = pixels.len() / width;
	let table = steps(input.byte()?, false)?;
	let white = render(0, &table);
	let black = render(u64::MAX, &table);
	let cols = width.div_ceil(8);
	let tiles = cols * height.div_ceil(8);
	let present = input.take(tiles.div_ceil(8))?;
	let mut flags = 0u16;
	for i in 0..tiles {
		let block = if present[i / 8] & (1 << (i % 8)) == 0 {
			white
		} else {
			if flags <= 1 {
				flags = 256 + u16::from(input.byte()?)
			}
			let dark = flags & 1 != 0;
			flags >>= 1;
			if dark {
				black
			} else {
				let bits = u64::from_le_bytes(input.take(8)?.try_into().map_err(|_| Error::Invalid)?);
				if bits == 0 || bits == u64::MAX {
					return Err(Error::Invalid);
				}
				render(bits, &table)
			}
		};
		let x = i % cols * 8;
		let y = i / cols * 8;
		for (dy, row) in block.iter().take(height - y).enumerate() {
			for (dx, &v) in row.iter().take(width - x).enumerate() {
				pixels[(y + dy) * width + x + dx] = [v, v, v, 255];
			}
		}
	}
	input.finish()
}

pub(crate) fn correction(mut input: Reader<'_>, pixels: &mut [[u8; 4]]) -> Result<()> {
	let count = usize::from(input.byte()?);
	if count > 63 {
		return Err(Error::Invalid);
	}
	let colors = input.take(3 * count)?.as_chunks::<3>().0;
	let tables = models(&mut input, 4)?;
	let mut stream = Stream::open(input, 4)?;
	for pixel in pixels {
		let token = stream.next(&tables[0])?;
		// If the correction isn't in the palette we use 63 and store the correction itself.
		let [r, g, b] = if token == 63 {
			let mut byte =
				|index: usize| u8::try_from(stream.next(&tables[index])?).map_err(|_| Error::Invalid);
			let g = byte(1)?;
			[g.wrapping_add(byte(2)?), g, g.wrapping_add(byte(3)?)]
		} else {
			*colors.get(usize::from(token)).ok_or(Error::Invalid)?
		};
		*pixel = [r, g, b, 255];
	}
	stream.finish()
}
