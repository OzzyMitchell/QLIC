#![forbid(unsafe_code)]

pub mod animation;
pub mod wide;
pub use wide::{GainMap, SampleFormat, SampleKind, WideImage, decode_gain_map, decode_wide};
mod contexts;
mod decoder;
mod encoder;
mod entropy;
mod fit;
mod graphics;
mod mask;
mod palette;
mod photo;
mod planes;

pub use decoder::decode;
use decoder::raster;
pub use encoder::encode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
	Invalid,
	Limit,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, PartialEq, Eq)]
pub struct Image {
	pub width: u32,
	pub height: u32,
	pub rgba: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
	fn new(bytes: &'a [u8]) -> Self {
		Self(bytes)
	}
	fn rest(&self) -> &'a [u8] {
		self.0
	}
	fn take(&mut self, n: usize) -> Result<&'a [u8]> {
		let (head, tail) = self.0.split_at_checked(n).ok_or(Error::Invalid)?;
		self.0 = tail;
		Ok(head)
	}
	fn byte(&mut self) -> Result<u8> {
		Ok(self.take(1)?[0])
	}
	fn word(&mut self) -> Result<u32> {
		Ok(u32::from_le_bytes(
			self.take(4)?.try_into().map_err(|_| Error::Invalid)?,
		))
	}
	fn small(&mut self) -> Result<u16> {
		let low = self.byte()?;
		if low < 128 {
			return Ok(low.into());
		}
		let high = self.byte()?;
		if !(1..=16).contains(&high) {
			return Err(Error::Invalid);
		}
		Ok(u16::from(high) * 128 + u16::from(low - 128))
	}
	fn finish(self) -> Result<()> {
		if self.0.is_empty() {
			Ok(())
		} else {
			Err(Error::Invalid)
		}
	}
}

fn pixel_count(w: u32, h: u32, limit: usize) -> Result<usize> {
	(w as usize)
		.checked_mul(h as usize)
		.filter(|&n| n > 0 && n <= limit && n <= isize::MAX as usize / 4)
		.ok_or(Error::Limit)
}

fn crc32(data: &[u8]) -> u32 {
	let mut crc = !0u32;
	for &byte in data {
		crc ^= u32::from(byte);
		for _ in 0..8 {
			crc = if crc & 1 == 0 {
				crc >> 1
			} else {
				(crc >> 1) ^ 0xedb88320
			};
		}
	}
	!crc
}

type Color = [u16; 4];
// Opaque black is [0, 255, 255, 255] here. R-G and B-G are both 0 and we've added 255 to each.
const ORIGIN: Color = [0, 255, 255, 255];
const MODULUS: Color = [256, 512, 512, 256];

fn predict(w: u16, n: u16, nw: u16) -> u16 {
	// We try to follow the change in the row above us. If it went up by 10 we add 10
	// to the value on our left, then clamp the result between the left and top values.
	(w + n).saturating_sub(nw).clamp(w.min(n), w.max(n))
}

fn context(c: usize, w: u16, n: u16, nw: u16) -> usize {
	// If the pixels around us are all the same we use table 0 for this
	// channel. And the more they differ, the further up the 8 tables we go.
	let change = w.abs_diff(nw).max(n.abs_diff(nw));
	let bits = if change == 0 { 0 } else { 1 + change.ilog2() };
	c * 8 + bits.min(7) as usize
}
