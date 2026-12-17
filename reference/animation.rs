use super::{Error, Reader, Result, crc32, decode, pixel_count};

pub struct AnimationLimits {
	pub max_pixels: usize,
	pub max_frames: u32,
	pub max_metadata_bytes: usize,
}

pub struct AnimationFrame<'a> {
	pub duration_ms: u32,
	pub rgba: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub struct AnimationInfo<'a> {
	pub width: u32,
	pub height: u32,
	pub frames: u32,
	pub loops: u32,
	pub metadata: &'a [u8],
}

pub fn encode_animation(
	width: u32,
	height: u32,
	loops: u32,
	frames: &[AnimationFrame<'_>],
	metadata: &[u8],
) -> Result<Vec<u8>> {
	if frames.is_empty() {
		return Err(Error::Invalid);
	}
	let size = |n| u32::try_from(n).map_err(|_| Error::Limit);
	let mut out = b"QR1D".to_vec();
	for value in [
		width,
		height,
		!4,
		0,
		loops,
		size(frames.len())?,
		size(metadata.len())?,
	] {
		out.extend_from_slice(&value.to_le_bytes());
	}
	out.extend_from_slice(metadata);
	// To keep the reference encoder simple we just encode every frame as a full image.
	for frame in frames {
		let data = super::encode(width, height, frame.rgba)?;
		out.extend_from_slice(&frame.duration_ms.to_le_bytes());
		out.push(0);
		out.extend_from_slice(&size(data.len())?.to_le_bytes());
		out.extend_from_slice(&data);
	}
	let checksum = crc32(&out[20..]);
	out[16..20].copy_from_slice(&checksum.to_le_bytes());
	Ok(out)
}

fn picture(input: &mut Reader<'_>, width: u32, height: u32) -> Result<Vec<u8>> {
	let size = input.word()? as usize;
	let image = decode(input.take(size)?, width as usize * height as usize)?;
	if image.width != width || image.height != height {
		return Err(Error::Invalid);
	}
	Ok(image.rgba)
}

pub fn decode_animation<'a>(
	source: &'a [u8],
	limits: &AnimationLimits,
	mut visit: impl FnMut(AnimationFrame<'_>) -> Result<()>,
) -> Result<AnimationInfo<'a>> {
	let mut input = Reader::new(source);
	if input.take(4)? != b"QR1D" {
		return Err(Error::Invalid);
	}
	let width = input.word()?;
	let height = input.word()?;
	if input.word()? != !4 || input.word()? != crc32(input.rest()) {
		return Err(Error::Invalid);
	}
	pixel_count(width, height, limits.max_pixels)?;
	let loops = input.word()?;
	let frames = input.word()?;
	let size = input.word()? as usize;
	if !(1..=limits.max_frames).contains(&frames) || size > limits.max_metadata_bytes {
		return Err(Error::Limit);
	}
	let metadata = input.take(size)?;
	if input.rest().len() / 5 < frames as usize {
		return Err(Error::Invalid);
	}

	let mut canvas = Vec::new();
	for index in 0..frames {
		let duration_ms = input.word()?;
		// If nothing changed we can show the same frame again. If only part of it changed we
		// can replace just that rectangle. Either way we need a full frame to start with so.
		match input.byte()? {
			0 => canvas = picture(&mut input, width, height)?,
			1 if index > 0 => (),
			2 if index > 0 => {
				let x = input.word()?;
				let y = input.word()?;
				let w = input.word()?;
				let h = input.word()?;
				if w == 0 || h == 0 || w > width.saturating_sub(x) || h > height.saturating_sub(y) {
					return Err(Error::Invalid);
				}
				let patch = picture(&mut input, w, h)?;
				let rows = canvas.chunks_exact_mut(width as usize * 4).skip(y as usize);
				let start = x as usize * 4;
				for (row, part) in rows.zip(patch.chunks_exact(w as usize * 4)) {
					row[start..start + part.len()].copy_from_slice(part);
				}
			}
			_ => return Err(Error::Invalid),
		}
		visit(AnimationFrame {
			duration_ms,
			rgba: &canvas,
		})?;
	}
	input.finish()?;
	Ok(AnimationInfo {
		width,
		height,
		frames,
		loops,
		metadata,
	})
}
