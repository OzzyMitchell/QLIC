#![deny(unsafe_code)]

use std::{sync::Mutex, thread};

mod causal_context;
mod entropy;
mod fitted_regimes;
mod graphics;
mod photo;
mod prediction;
mod raster;
mod repeat;
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod simd;
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod wavefront;
mod wide;

use causal_context::{native_pool, spatial_tables};
use chroma::Links;
use entropy::{
	COST, COST_UNIT, EventEncoder, Histogram, Interval, Model, SymbolStream, Symbols, bank, fill_decode_model,
	model_tables, normalize_model, pack_events, range, ranked_residual, reverse_planes, staged_raster_write,
};
use graphics::{guided, levels, matte_color, opacity};
use model_tables::{read_model_entries, write_model};
use photo::regions;
use prediction::{
	COLOR_LAYOUT, Color, FIT_PIXELS, FIT_SCALE, FITTED, Fits, PREDICTION_TAPS, Pixel, TAPS, chroma, crossguide,
	direction, disagreement, encoder_scan, extend_above_left, extend_west, feedback, fit_band, fit_samples_by,
	fit_weights, fit_weights_with_prior, fit_with_prior_scale, fraction_activity, gamut, linear_taps,
	predictors, recent, restore, sample_price, saturation, scan, scout_color, slope_dot, slope_steps,
	transform,
};
use raster::{
	BandPackets, JOINT, JOINT_CONTEXTS, MASKS, REPEAT_CONTEXT, SOLID_ALPHA, channel_order, decode_band,
	encode_band, joint_context, joint_pixel,
};
use repeat::spans;
use repeat::{indexed, palette};
#[cfg(target_arch = "x86_64")]
use {raster::FittedRaster, simd::crc_fold};

pub use animation::{AnimationFrame, AnimationInfo, AnimationLimits, decode_animation, encode_animation};
pub use wide::{
	GainMap, GainMapLayer, SampleFormat, SampleKind, WideImage, decode_gain_map, decode_wide, encode_gain_map,
	encode_wide,
};

const MAGIC: &[u8; 4] = b"QR1D";

const COMPACT_MAGIC: &[u8; 4] = &[MAGIC[0], b'C', MAGIC[2], MAGIC[3]];
const WHOLE_BAND: u8 = 232;
const SCALE: u32 = 2048;
const LOWER: u64 = 1 << 16;
const UPPER: u64 = LOWER << 16;
const STATE_BYTES: usize = 4;
const CONTEXTS: usize = 8;
const SYMBOLS: usize = 512;
const BAND_PIXELS: usize = 512 * 1024;
const MAX_BAND_PIXELS: usize = BAND_PIXELS * 4;
const ROW_STREAMS: usize = 8;
const PALETTE_LAYOUT: u32 = u32::MAX;
const CRC_POLYNOMIAL: u32 = 0xedb8_8320;
const CRC: [[u32; 256]; 8] = crc_tables();
const CRC_POWERS: [u32; usize::BITS as usize] = crc_powers();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
	Invalid,
	Limit,
	Allocation,
	Worker,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Eq, PartialEq)]
pub struct Image {
	pub width: u32,
	pub height: u32,
	pub rgba: Vec<u8>,
}

const fn crc_tables() -> [[u32; 256]; 8] {
	let mut table = [[0; 256]; 8];
	let mut i = 0;
	while i < 256 {
		let mut c = i as u32;
		let mut bit = 0;
		while bit < 8 {
			c = (c >> 1) ^ ((0u32.wrapping_sub(c & 1)) & CRC_POLYNOMIAL);
			bit += 1;
		}
		table[0][i] = c;
		i += 1;
	}
	let mut slice = 1;
	while slice < table.len() {
		let mut byte = 0;
		while byte < 256 {
			let c = table[slice - 1][byte];
			table[slice][byte] = (c >> 8) ^ table[0][c as u8 as usize];
			byte += 1;
		}
		slice += 1;
	}
	table
}

fn crc(bytes: &[u8]) -> u32 {
	#[cfg(target_arch = "x86_64")]
	if bytes.len() >= 256
		&& let Some(checksum) = crc_fold::checksum(bytes)
	{
		return checksum;
	}
	if bytes.len() >= 8192 { crc_quarters(bytes) } else { !crc_update(!0, bytes) }
}

#[inline]
fn crc_word(state: u32, &[a, b, c, d, e, f, g, h]: &[u8; 8]) -> u32 {
	let [a, b, c, d] = (state ^ u32::from_le_bytes([a, b, c, d])).to_le_bytes();
	CRC[7][usize::from(a)]
		^ CRC[6][usize::from(b)]
		^ CRC[5][usize::from(c)]
		^ CRC[4][usize::from(d)]
		^ CRC[3][usize::from(e)]
		^ CRC[2][usize::from(f)]
		^ CRC[1][usize::from(g)]
		^ CRC[0][usize::from(h)]
}

fn crc_update(mut state: u32, mut bytes: &[u8]) -> u32 {
	while let Some((word, remaining)) = bytes.split_first_chunk::<8>() {
		state = crc_word(state, word);
		bytes = remaining;
	}
	bytes.iter().fold(state, |state, &b| (state >> 8) ^ CRC[0][usize::from(state as u8 ^ b)])
}

fn crc_quarters(bytes: &[u8]) -> u32 {
	let width = bytes.len() / 32 * 8;
	let (blocks, tail) = bytes.split_at(4 * width);
	let (ab, cd) = blocks.split_at(2 * width);
	let (a, b) = ab.split_at(width);
	let (c, d) = cd.split_at(width);
	let mut first = !0u32;
	let mut second = !0u32;
	let mut third = !0u32;
	let mut fourth = !0u32;
	let first_words = a.as_chunks::<8>().0;
	let second_words = b.as_chunks::<8>().0;
	let third_words = c.as_chunks::<8>().0;
	let fourth_words = d.as_chunks::<8>().0;
	for i in 0..first_words.len() {
		first = crc_word(first, &first_words[i]);
		second = crc_word(second, &second_words[i]);
		third = crc_word(third, &third_words[i]);
		fourth = crc_word(fourth, &fourth_words[i]);
	}
	fourth = crc_update(fourth, tail);
	let left = crc_combine(!first, !second, width);
	let right = crc_combine(!third, !fourth, width + tail.len());
	crc_combine(left, right, 2 * width + tail.len())
}

const fn crc_product(mut a: u32, mut b: u32) -> u32 {
	let mut product = 0;
	while a != 0 {
		product ^= b & 0u32.wrapping_sub(a >> 31);
		a <<= 1;
		b = (b >> 1) ^ (CRC_POLYNOMIAL & 0u32.wrapping_sub(b & 1));
	}
	product
}

const fn crc_powers() -> [u32; usize::BITS as usize] {
	let mut powers = [1 << 23; usize::BITS as usize];
	let mut i = 1;
	while i < powers.len() {
		powers[i] = crc_product(powers[i - 1], powers[i - 1]);
		i += 1;
	}
	powers
}

fn crc_combine(mut first: u32, second: u32, mut bytes: usize) -> u32 {
	while bytes != 0 {
		first = crc_product(CRC_POWERS[bytes.trailing_zeros() as usize], first);
		bytes &= bytes - 1;
	}
	first ^ second
}

fn crc_parallel(bytes: &[u8], workers: usize) -> Result<u32> {
	let workers = workers.clamp(1, 4).min((bytes.len() / (1024 * 1024)).max(1));
	if workers == 1 {
		return Ok(crc(bytes));
	}
	let mut combined = 0;
	parallel_batch(
		bytes.chunks(bytes.len().div_ceil(workers)),
		|part| Ok((crc(part), part.len())),
		|(hash, len)| combined = crc_combine(combined, hash, len),
	)?;
	Ok(combined)
}

fn extent(width: u32, height: u32, max_pixels: usize) -> Result<usize> {
	let pixels = (width as usize)
		.checked_mul(height as usize)
		.filter(|&n| n > 0 && n <= max_pixels)
		.ok_or(Error::Limit)?;
	pixels.checked_mul(4).ok_or(Error::Limit)
}

fn reserved<T>(capacity: usize) -> Result<Vec<T>> {
	let mut output = Vec::new();
	output.try_reserve_exact(capacity).map_err(|_| Error::Allocation)?;
	Ok(output)
}

fn filled<T: Clone>(len: usize, value: T) -> Result<Vec<T>> {
	let mut output = reserved(len)?;
	output.resize(len, value);
	Ok(output)
}

fn byte(source: &mut &[u8]) -> Result<u8> {
	let (&value, rest) = source.split_first().ok_or(Error::Invalid)?;
	*source = rest;
	Ok(value)
}

fn word(source: &mut &[u8]) -> Result<u32> {
	let (&value, rest) = source.split_first_chunk::<4>().ok_or(Error::Invalid)?;
	*source = rest;
	Ok(u32::from_le_bytes(value))
}

fn take<'a>(source: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
	let (head, tail) = source.split_at_checked(len).ok_or(Error::Invalid)?;
	*source = tail;
	Ok(head)
}

fn parallel_batch<T: Send, U: Send>(
	mut items: impl ExactSizeIterator<Item = T>,
	apply: impl Fn(T) -> Result<U> + Sync,
	mut collect: impl FnMut(U),
) -> Result<()> {
	let Some(first) = items.next() else {
		return Ok(());
	};
	if items.len() == 0 {
		collect(apply(first)?);
		return Ok(());
	}
	let count = items.len() + 1;
	let mut pending = reserved(count)?;
	pending.extend(std::iter::once(first).chain(items).map(|item| Pending {
		item: Some(item),
		result: None,
		apply: &apply,
	}));
	let mut workers = reserved(count)?;
	workers.extend(pending.iter_mut().map(|job| job as &mut dyn Worker));
	run_workers(&mut workers)?;
	for job in pending {
		collect(job.result.ok_or(Error::Worker)?);
	}
	Ok(())
}

trait Worker: Send {
	fn run(&mut self) -> Result<()>;
}

struct Pending<'a, T, U, F> {
	item: Option<T>,
	result: Option<U>,
	apply: &'a F,
}

impl<T: Send, U: Send, F: Fn(T) -> Result<U> + Sync> Worker for Pending<'_, T, U, F> {
	fn run(&mut self) -> Result<()> {
		self.result = Some((self.apply)(self.item.take().ok_or(Error::Worker)?)?);
		Ok(())
	}
}

#[inline(never)]
fn run_workers(workers: &mut [&mut dyn Worker]) -> Result<()> {
	let (first, rest) = workers.split_first_mut().ok_or(Error::Worker)?;
	thread::scope(|scope| {
		let mut jobs = reserved(rest.len())?;
		let mut result = Ok(());
		for worker in rest {
			match thread::Builder::new().spawn_scoped(scope, move || worker.run()) {
				Ok(job) => jobs.push(job),
				Err(_) => {
					result = Err(Error::Worker);
					break;
				},
			}
		}
		if result.is_ok() {
			result = first.run();
		}
		for job in jobs {
			result = result.and(job.join().map_err(|_| Error::Worker).and_then(|inner| inner));
		}
		result
	})
}

fn small_bytes(value: u16) -> ([u8; 2], usize) {
	let long = value >= 128;
	([value as u8 | (u8::from(long) << 7), (value >> 7) as u8], 1 + usize::from(long))
}

fn put_small(out: &mut Vec<u8>, value: u16) {
	let (encoded, count) = small_bytes(value);
	out.extend_from_slice(&encoded[..count]);
}

fn small(source: &mut &[u8]) -> Result<u16> {
	let low = byte(source)?;
	if low < 128 {
		return Ok(low as u16);
	}
	let high = byte(source)?;
	if !(1..=16).contains(&high) {
		return Err(Error::Invalid);
	}
	Ok((u16::from(high) << 7) | u16::from(low & 127))
}

fn frame_header(width: u32, height: u32, layout: u32, checksum: u32, body: usize) -> Result<Vec<u8>> {
	let mut out = reserved(20usize.checked_add(body).ok_or(Error::Limit)?)?;
	out.extend_from_slice(MAGIC);
	for field in [width, height, layout, checksum] {
		out.extend_from_slice(&field.to_le_bytes());
	}
	Ok(out)
}

fn frame(width: u32, height: u32, layout: u32, checksum: u32, body: &[u8]) -> Result<Vec<u8>> {
	let mut out = frame_header(width, height, layout, checksum, body.len())?;
	out.extend_from_slice(body);
	Ok(out)
}

fn compact_frame(mut frame: Vec<u8>, width: u32, height: u32) -> Result<Vec<u8>> {
	let ([_, _, layout, _], _) = read_full_header(&frame)?;
	let tag = if layout >= u32::MAX - 22 || layout < u32::from(WHOLE_BAND) {
		layout as u8
	} else if layout == height {
		WHOLE_BAND
	} else {
		return Ok(frame);
	};
	frame.copy_within(16.., 7);
	frame.truncate(frame.len() - 9);
	frame[..4].copy_from_slice(COMPACT_MAGIC);
	frame[4..7].copy_from_slice(&[(width - 1) as u8, (height - 1) as u8, tag]);
	Ok(frame)
}

#[inline]
fn color_run<const MIN: usize>(p: &[[u8; 4]], i: usize, w: usize, remaining: usize) -> Option<u16> {
	if remaining < MIN {
		return None;
	}
	let max = remaining.min(MIN + 127);
	for (axis, back) in [w, 1].into_iter().enumerate() {
		if i < back || p[i][..3] != p[i - back][..3] || p[i + MIN - 1][..3] != p[i + MIN - 1 - back][..3] {
			continue;
		}
		let mut n = 1;
		while n < max && p[i + n][..3] == p[i + n - back][..3] {
			n += 1;
		}
		if n >= MIN {
			return Some((256 + 2 * (n - MIN) + axis) as u16);
		}
	}
	None
}

#[inline]
fn run_extent<const MIN: usize>(symbol: u16, i: usize, w: usize, remaining: usize) -> Result<(usize, usize)> {
	let n = MIN + usize::from(symbol - 256) / 2;
	let back = if symbol & 1 == 0 { w } else { 1 };
	if i < back || n > remaining {
		return Err(Error::Invalid);
	}
	Ok((n, back))
}

const ALPHA_LAYOUT: u32 = u32::MAX - 27;
const MATTE_LAYOUT: u32 = u32::MAX - 28;
const ALIGNED_LAYOUT: u32 = u32::MAX - 29;
const GRAPHICS_LAYOUT: u32 = u32::MAX - 30;

fn alpha_planes(p: &[[u8; 4]], w: usize) -> (bool, bool) {
	const N: usize = 2048;
	if w < 64 || p.len() / w < 64 || !(65_536..=16_777_216).contains(&p.len()) {
		return (false, false);
	}
	let mut varies = false;
	let mut transparent = p[0][3] == 0;
	let mut texture = 0;
	for i in 0..N {
		if i == 64 && !varies {
			return (false, false);
		}
		let fraction = (i as u32).wrapping_mul(0x9e37_79b1);
		let at = w + ((u64::from(fraction) * (p.len() - w) as u64) >> 32) as usize;
		varies |= p[at][3] != p[0][3];
		transparent |= p[at][3] == 0;
		texture += usize::from(p[at][..3] != p[at - 1][..3] && p[at][..3] != p[at - w][..3]);
	}
	(texture * 5 > N, transparent)
}

pub fn encode(width: u32, height: u32, rgba: &[u8], workers: usize) -> Result<Vec<u8>> {
	if extent(width, height, usize::MAX)? != rgba.len() {
		return Err(Error::Invalid);
	}
	if let Some(frame) = photo::mask::encode(rgba, width, height)? {
		return Ok(frame);
	}
	let checksum = crc(rgba);
	let mut best = encode_color(width, height, rgba, workers, checksum)?;
	if let Some(body) = graphics::encode(rgba, width as usize, best.len() - 20)? {
		best = frame(width, height, GRAPHICS_LAYOUT, checksum, &body)?;
	}
	let layout = read_full_header(&best)?.0[2];
	if let Some(packet) = levels::offer(rgba, width, height, workers, checksum, layout, best.len())? {
		best = packet;
	} else if let Some((layout, body)) =
		graphics::opaque(rgba, width as usize, height, layout, best.len() - 20)?
	{
		best = frame(width, height, layout, checksum, &body)?;
	}
	if width <= 256 && height <= 256 { compact_frame(best, width, height) } else { Ok(best) }
}

fn encode_color(width: u32, height: u32, rgba: &[u8], workers: usize, checksum: u32) -> Result<Vec<u8>> {
	let w = width as usize;
	let p = rgba.as_chunks::<4>().0;
	let (split, matte) = alpha_planes(p, w);
	let mut rgb = Vec::new();
	if split {
		rgb = reserved(rgba.len())?;
		rgb.extend_from_slice(rgba);
		for px in rgb.as_chunks_mut::<4>().0 {
			px[3] = 255;
		}
	}
	let raw = if split { rgb.as_slice() } else { rgba };
	let mut best = choose_frame(width, height, raw, workers, checksum)?;
	if let Some(body) = indexed::encode(raw, width, height, workers, best.len() - 20)? {
		best = frame(width, height, indexed::LAYOUT, checksum, &body)?;
	}
	if !split && !matte {
		return Ok(best);
	}
	let alpha = opacity::encode(p, w)?;
	let limit = if split { rgba.len() } else { best.len() - 20 };
	let room = limit.saturating_sub(alpha.len() + 8);
	let cap = if split { room.min(best.len() - 20) } else { room };
	let projected = if matte && cap > 0 { matte_color::encode(p, w, cap)? } else { None };
	let limit = projected.as_ref().map_or(cap, Vec::len);
	let shifted = if limit > 0 { photo::aligned(raw, w, height as usize, workers, limit)? } else { None };
	let (layout, body) = if let Some(ref coded) = shifted {
		(ALIGNED_LAYOUT, coded.as_slice())
	} else if let Some(ref coded) = projected {
		(MATTE_LAYOUT, coded.as_slice())
	} else if split {
		let ([_, _, layout, _], body) = read_full_header(&best)?;
		if body.len() >= room {
			return frame(width, height, 0, checksum, rgba);
		}
		(layout, body)
	} else {
		return Ok(best);
	};
	let mut packet = frame_header(width, height, ALPHA_LAYOUT, checksum, 8 + alpha.len() + body.len())?;
	packet.extend_from_slice(&u32::try_from(alpha.len()).map_err(|_| Error::Limit)?.to_le_bytes());
	packet.extend_from_slice(&alpha);
	packet.extend_from_slice(&layout.to_le_bytes());
	packet.extend_from_slice(body);
	Ok(packet)
}

fn choose_frame(width: u32, height: u32, rgba: &[u8], workers: usize, checksum: u32) -> Result<Vec<u8>> {
	let choices = photo::choose(rgba, width, height)?;
	let mut photo = None;
	let mut confident = false;
	for (slot, plan) in choices.plans.into_iter().enumerate() {
		if let Some(plan) = plan
			&& let Some(packet) = encode_photo_plan(width, height, rgba, workers, plan, checksum)?
			&& packet.len() < rgba.len()
		{
			confident |= slot < 2 && !choices.compare_spatial;
			if photo.as_ref().is_none_or(|old: &Vec<u8>| packet.len() < old.len()) {
				photo = Some(packet);
			}
		}
	}
	if confident && let Some(packet) = photo {
		return Ok(packet);
	}
	let spatial = encode_spatial_with_policy(width, height, rgba, workers, checksum, true)?;
	let best = photo.filter(|packet| packet.len() < spatial.len()).unwrap_or(spatial);
	if repeat::should_offer(rgba, width as usize)
		&& !repeat::continuous(rgba, width as usize)
		&& let Some(body) = repeat::encode(rgba, width as usize)?
		&& body.len().saturating_add(20) < best.len()
	{
		return frame(width, height, repeat::LAYOUT, checksum, &body);
	}
	Ok(best)
}

fn encode_photo_plan(
	width: u32,
	height: u32,
	rgba: &[u8],
	workers: usize,
	plan: photo::Plan,
	checksum: u32,
) -> Result<Option<Vec<u8>>> {
	let Some(body) = photo::encode(rgba, width, height, workers, plan)? else {
		return Ok(None);
	};
	frame(width, height, photo::LAYOUT, checksum, &body).map(Some)
}

fn encode_spatial(width: u32, height: u32, rgba: &[u8], workers: usize, checksum: u32) -> Result<Vec<u8>> {
	encode_spatial_with_policy(width, height, rgba, workers, checksum, false)
}

fn encode_spatial_with_policy(
	width: u32,
	height: u32,
	rgba: &[u8],
	workers: usize,
	checksum: u32,
	fuse: bool,
) -> Result<Vec<u8>> {
	if extent(width, height, usize::MAX)? != rgba.len() {
		return Err(Error::Invalid);
	}
	let width_usize = width as usize;
	let workers = workers.clamp(1, 16);
	let rows = (height as usize).div_ceil(workers).min((BAND_PIXELS / width_usize).max(1));
	let stride = width_usize * 4;
	let band_bytes = rows * stride;
	if let Some(packed) = palette::encode(rgba, width_usize)?.filter(|p| p.len() < rgba.len()) {
		if packed[0] == 2 && width_usize <= BAND_PIXELS && rgba.len() >= 256 * 4 {
			let [a, b] = packed[1..9].as_chunks::<4>().0 else {
				return Err(Error::Invalid);
			};
			let mut bands = reserved(rgba.len().div_ceil(band_bytes))?;
			for batch in rgba.chunks(band_bytes.saturating_mul(workers)) {
				parallel_batch(
					batch.chunks(band_bytes),
					|band| palette::encode_toggles(band, [*a, *b]),
					|packet| bands.push(packet),
				)?;
			}
			let size = bands.iter().try_fold(0usize, |sum, band| {
				sum.checked_add(band.len()).and_then(|n| n.checked_add(4)).ok_or(Error::Limit)
			})?;
			if size < packed.len() {
				let mut out = frame_header(width, height, rows as u32, checksum, size)?;
				for band in bands {
					out.extend_from_slice(&(band.len() as u32).to_le_bytes());
					out.extend_from_slice(&band);
				}
				return Ok(out);
			}
		}
		return frame(width, height, PALETTE_LAYOUT, checksum, &packed);
	}
	// if we can't fit one row in a band just store the image raw
	let rows = if width_usize > BAND_PIXELS { 0 } else { rows };
	let mut packets = reserved(rgba.len().div_ceil(band_bytes))?;
	let mut packed_bytes = 0usize;
	if rows != 0 {
		for batch in rgba.chunks(band_bytes.saturating_mul(workers)) {
			let initial_count = packets.len();
			parallel_batch(
				batch.chunks(band_bytes),
				|band| encode_band(band, width_usize, fuse),
				|packet| packets.push(packet),
			)?;
			for band in &packets[initial_count..] {
				packed_bytes = packed_bytes.checked_add(band.packet.len() + 4).ok_or(Error::Limit)?;
			}
		}
	}
	let mut credit =
		packets.iter().try_fold(0usize, |sum, band| sum.checked_add(band.saved).ok_or(Error::Limit))?;
	for band in &mut packets {
		if let Some(span) = band.faster.take() {
			let extra = span.len() - band.packet.len();
			if extra <= credit {
				credit -= extra;
				packed_bytes = packed_bytes.checked_add(extra).ok_or(Error::Limit)?;
				band.packet = span;
			}
		}
	}
	let raw = rows == 0 || packed_bytes >= rgba.len();
	let body_len = if raw { rgba.len() } else { packed_bytes };
	let mut out = frame_header(width, height, if raw { 0 } else { rows as u32 }, checksum, body_len)?;
	if raw {
		out.extend_from_slice(rgba);
	} else {
		for BandPackets { packet, .. } in packets {
			out.extend_from_slice(&(packet.len() as u32).to_le_bytes());
			out.extend_from_slice(&packet);
		}
	}
	Ok(out)
}

pub fn decode(source: &[u8], max_pixels: usize, workers: usize) -> Result<Image> {
	let ([width, height, mut layout, checksum], mut body) = read_header(source)?;
	let bytes = extent(width, height, max_pixels)?;
	let levels = if layout == levels::LAYOUT {
		let mask = take(&mut body, levels::MASK)?;
		layout = word(&mut body)?;
		Some(mask)
	} else {
		None
	};
	let mut alpha = if layout == ALPHA_LAYOUT {
		let len = word(&mut body)? as usize;
		let stream = take(&mut body, len)?;
		layout = word(&mut body)?;
		Some(stream)
	} else {
		None
	};
	let mut actual = None;
	let mut rgba = match layout {
		ALPHA_LAYOUT | levels::LAYOUT => return Err(Error::Invalid),
		ALIGNED_LAYOUT if alpha.is_some() => photo::restore_aligned(body, width, height, workers)?,
		GRAPHICS_LAYOUT | graphics::COPY_LAYOUT if alpha.is_none() => {
			let mut rgba = filled(bytes, 0)?;
			graphics::restore(body, &mut rgba, width as usize, layout)?;
			rgba
		},
		guided::LAYOUT if alpha.is_none() => guided::decode(body, width as usize, bytes)?,
		GRAPHICS_LAYOUT | graphics::COPY_LAYOUT | ALIGNED_LAYOUT | guided::LAYOUT => {
			return Err(Error::Invalid);
		},
		MATTE_LAYOUT => {
			let stream = alpha.take().ok_or(Error::Invalid)?;
			let mut rgba = filled(bytes, 0)?;
			let p = rgba.as_chunks_mut::<4>().0;
			opacity::restore(stream, p, width as usize)?;
			matte_color::decode(body, p, width as usize)?;
			rgba
		},
		photo::mask::LAYOUT => photo::mask::decode(body, width, height)?,
		photo::LAYOUT => photo::decode(body, width, height, workers)?,
		indexed::LAYOUT => indexed::decode(body, width, height, bytes, workers)?,
		_ => {
			let mut rgba = filled(bytes, 0)?;
			if alpha.is_some() || levels.is_some() {
				decode_raster::<false>(body, &mut rgba, width, height, layout, workers)?;
			} else {
				actual = Some(decode_raster::<true>(body, &mut rgba, width, height, layout, workers)?);
			}
			rgba
		},
	};
	if let Some(stream) = alpha {
		opacity::restore(stream, rgba.as_chunks_mut::<4>().0, width as usize)?;
	}
	if let Some(mask) = levels {
		levels::restore(mask, &mut rgba)?;
	}
	let actual = match actual {
		Some(actual) => actual,
		None => crc_parallel(&rgba, workers)?,
	};
	if actual != checksum {
		return Err(Error::Invalid);
	}
	Ok(Image { width, height, rgba })
}

fn compact_child(mut packet: Vec<u8>) -> Vec<u8> {
	packet.copy_within(12..16, 16);
	packet.drain(..16);
	packet
}

fn payload_crc<const HASH: bool>(bytes: &[u8], workers: usize) -> Result<u32> {
	if HASH { crc_parallel(bytes, workers) } else { Ok(0) }
}

fn read_header(source: &[u8]) -> Result<([u32; 4], &[u8])> {
	if let Some(mut body) = source.strip_prefix(COMPACT_MAGIC) {
		let width = u32::from(byte(&mut body)?) + 1;
		let height = u32::from(byte(&mut body)?) + 1;
		let tag = byte(&mut body)?;
		let layout = match tag {
			WHOLE_BAND => height,
			tag if tag > WHOLE_BAND => u32::MAX - u32::from(u8::MAX - tag),
			tag => u32::from(tag),
		};
		let checksum = word(&mut body)?;
		return Ok(([width, height, layout, checksum], body));
	}
	read_full_header(source)
}

fn read_full_header(source: &[u8]) -> Result<([u32; 4], &[u8])> {
	let mut body = source.strip_prefix(MAGIC).ok_or(Error::Invalid)?;
	let fields = [word(&mut body)?, word(&mut body)?, word(&mut body)?, word(&mut body)?];
	Ok((fields, body))
}

fn decode_correction(source: &[u8], dest: &mut [u8], width: u32, height: u32, workers: usize) -> Result<()> {
	let ([w, h, layout, checksum], body) = read_full_header(source)?;
	if (w, h) != (width, height) {
		return Err(Error::Invalid);
	}
	let actual = if layout == photo::correction::LAYOUT {
		photo::correction::decode(body, dest)?;
		crc_parallel(dest, workers)?
	} else {
		decode_raster::<true>(body, dest, width, height, layout, workers)?
	};
	if actual != checksum {
		return Err(Error::Invalid);
	}
	Ok(())
}

fn decode_raster<const HASH: bool>(
	mut source: &[u8],
	dest: &mut [u8],
	width: u32,
	height: u32,
	rows: u32,
	workers: usize,
) -> Result<u32> {
	let width = width as usize;
	match rows {
		repeat::LAYOUT => {
			repeat::decode(source, dest, width)?;
			return payload_crc::<HASH>(dest, workers);
		},
		PALETTE_LAYOUT => {
			palette::decode(source, dest, width)?;
			return payload_crc::<HASH>(dest, workers);
		},
		0 => {
			if source.len() != dest.len() {
				return Err(Error::Invalid);
			}
			dest.copy_from_slice(source);
			return payload_crc::<HASH>(source, workers);
		},
		_ => (),
	}
	let band_bytes = raster_band_bytes(width, height, rows)?;
	let workers = workers.clamp(1, 16).min(dest.len().div_ceil(band_bytes));
	let mut hashes = if HASH { filled(dest.len().div_ceil(band_bytes), 0u32)? } else { Vec::new() };
	{
		let mut slots = hashes.iter_mut();
		let parts = Mutex::new(dest.chunks_mut(band_bytes).map(|band| -> Result<_> {
			let len = word(&mut source)? as usize;
			Ok((take(&mut source, len)?, band, slots.next()))
		}));
		parallel_batch(
			0..workers,
			|_| loop {
				let part = parts.lock().map_err(|_| Error::Worker)?.next();
				let Some(part) = part else {
					return Ok(());
				};
				let (packet, band, hash) = part?;
				let actual = decode_raster_band::<HASH>(packet, band, width)?;
				if let Some(slot) = hash {
					*slot = actual;
				}
			},
			|()| {},
		)?;
	}
	if !source.is_empty() {
		return Err(Error::Invalid);
	}
	if !HASH {
		return Ok(0);
	}
	let mut hashes = hashes.into_iter();
	let first = hashes.next().ok_or(Error::Invalid)?;
	Ok(hashes
		.zip(dest.chunks(band_bytes).skip(1))
		.fold(first, |combined, (hash, band)| crc_combine(combined, hash, band.len())))
}

fn raster_band_bytes(width: usize, height: u32, rows: u32) -> Result<usize> {
	if rows == 0 || rows > height {
		return Err(Error::Invalid);
	}
	width
		.checked_mul(rows as usize)
		.filter(|&n| n != 0 && n <= MAX_BAND_PIXELS)
		.map(|n| n * 4)
		.ok_or(Error::Invalid)
}

fn decode_raster_band<const HASH: bool>(packet: &[u8], band: &mut [u8], width: usize) -> Result<u32> {
	if let Some(body) = packet.strip_prefix(&[palette::TOGGLE_BAND]) {
		palette::decode_toggles::<HASH>(body, band)
	} else {
		decode_band(packet, band, width)?;
		Ok(if HASH { crc(band) } else { 0 })
	}
}

impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Invalid => "invalid QLIC input",
			Self::Limit => "QLIC limit exceeded",
			Self::Allocation => "QLIC allocation failed",
			Self::Worker => "QLIC worker failed",
		})
	}
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn repeated_screen_rows_keep_color_and_odd_edges() -> Result<()> {
		let w = 521;
		let raw: Vec<u8> = (0..w * 159)
			.flat_map(|i| {
				let u = ((i % w) / 4 % 23) as u8;
				let v = ((i / w) % 7) as u8;
				[u * 11, v * 33, u ^ v, 255]
			})
			.collect();
		let limit = raw.len() / 4;
		let (layout, body) = graphics::opaque(&raw, w, 159, GRAPHICS_LAYOUT, limit)?.unwrap();
		assert_eq!(layout, graphics::COPY_LAYOUT);
		let guided = guided::encode(raw.as_chunks::<4>().0, w, limit)?.unwrap();
		for (mode, bytes) in [(layout, body), (guided::LAYOUT, guided)] {
			let packet = frame(w as u32, 159, mode, crc(&raw), &bytes)?;
			assert_eq!(decode(&packet, limit, 1)?.rgba, raw);
		}
		Ok(())
	}

	#[test]
	fn opacity_preserves_endpoints_and_wrapped_differences() -> Result<()> {
		let w = 257;
		let pixels: Vec<_> = (0..256)
			.flat_map(|a| {
				(0..w).map(move |x| [a as u8, 99, x as u8, if x % 2 == 0 { a as u8 } else { x as u8 }])
			})
			.collect();
		let alpha = opacity::encode(&pixels, w)?;
		let mut output = filled(pixels.len(), [0u8; 4])?;
		opacity::restore(&alpha, &mut output, w)?;
		let color = matte_color::encode(&pixels, w, usize::MAX)?.unwrap();
		matte_color::decode(&color, &mut output, w)?;
		assert_eq!(output, pixels);
		Ok(())
	}

	#[test]
	fn sparse_art_preserves_constant_hidden_color() -> Result<()> {
		let w = 131;
		let pixels: Vec<_> = (0..w * 117)
			.flat_map(|i| if i % w < 70 { [17, 13, 9, 0] } else { [i as u8, 255, 0, 170] })
			.collect();
		let encoded = graphics::encode(&pixels, w, pixels.len())?.unwrap();
		let mut restored = filled(pixels.len(), 0)?;
		graphics::restore(&encoded, &mut restored, w, GRAPHICS_LAYOUT)?;
		assert_eq!(restored, pixels);
		Ok(())
	}

	#[test]
	fn generated_rows_match_the_interleaved_writer() -> Result<()> {
		for width in [1, 2, 3, 4, 15, 16, 17, 31, 32, 33] {
			for height in [1, 7, 8, 9, 15, 16, 17] {
				let mut events = Vec::new();
				let mut counts = [[0; SYMBOLS]; 4];
				let mut random = 1u32;
				for i in 0..width * height * 3 {
					random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
					let symbol = ((random >> 16) as usize) % (2 + 85 * (i % 4));
					let table = (i / 3 + i % 3) % counts.len();
					events.push(((table << 9) | symbol) as u16);
					counts[table][symbol] += 1;
				}
				let prefix = [3, 3];
				let expected = EventEncoder::new(&prefix, &counts)?.pack_rows_at(&events, width, 3, 0, 1)?;
				let actual = EventEncoder::new(&prefix, &counts)?.pack_generated_rows(
					events.len(),
					width,
					1,
					|y, c, row| {
						for (x, code) in row.iter_mut().enumerate() {
							*code = events[3 * (y * width + x) + c];
						}
					},
				)?;
				assert_eq!(actual, expected, "{width} by {height}");
			}
		}
		Ok(())
	}

	#[test]
	fn decode_table_offsets_match_rans_transition() {
		for frequencies in [&[2048][..], &[1, 1023, 1023, 1], &[857, 3, 641, 547]] {
			let mut model = [0; SCALE as usize];
			let mut start = 0;
			for (symbol, &frequency) in frequencies.iter().enumerate() {
				fill_decode_model(&mut model, symbol, start, frequency);
				start += frequency;
			}
			assert_eq!(start, SCALE as usize);
			let mut digit = 0;
			for (symbol, &frequency) in frequencies.iter().enumerate() {
				for offset in 0..frequency {
					for upper in [32u64, 524_291] {
						let state = upper * u64::from(SCALE) + digit;
						assert_eq!(
							SymbolStream::step(&model, state),
							(upper * frequency as u64 + offset as u64, symbol as u16)
						);
					}
					digit += 1;
				}
			}
		}
	}

	#[test]
	fn rate_bound_is_no_larger_than_the_packet() {
		for alphabet in [1, 3, 31, 255, SYMBOLS] {
			let mut histogram = [[0; SYMBOLS]; 3];
			let mut events = Vec::new();
			let mut random = 1u32;
			for i in 0..40_000 {
				random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
				let context = i % histogram.len();
				let symbol = if i % 3 == 0 { 0 } else { (random >> 16) as usize % alphabet };
				histogram[context][symbol] += 1;
				events.push(((context << 9) | symbol) as u16);
			}
			let model = EventEncoder::new(&[3], &histogram).unwrap();
			let bound = model.lower_bound();
			let upper = model.bytes.len() + model.payload_bound(events.len()).unwrap();
			let packet = model.pack(events.len(), events.iter().rev().copied()).unwrap();
			assert!(bound <= packet.len());
			assert!(packet.len() <= upper);
		}
	}

	#[test]
	fn row_rate_bound_includes_every_stream_header() {
		for height in [1, 7, 8, 13, 64] {
			for alphabet in [1, 2, 7, 31, 256, SYMBOLS] {
				let mut counts = [[0; SYMBOLS]; 3];
				let mut random = 927_199u32;
				let width = 103;
				let events: Vec<_> = (0..width * height * 3)
					.map(|i| {
						random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
						let context = i % 3;
						let symbol = if random & 3 == 0 { 0 } else { ((random >> 16) as usize) % alphabet };
						counts[context][symbol] += 1;
						((context << 9) | symbol) as u16
					})
					.collect();
				let model = EventEncoder::new(&[3], &counts).unwrap();
				let lower = model.row_size_lower_bound();
				let packet = model.pack_rows(&events, width, 3, 0).unwrap();
				assert!(lower <= packet.len());
			}
		}
	}

	#[test]
	fn floor_reciprocal_matches_quotients_at_renormalization_boundaries() {
		for frequency in 1..=SCALE as usize {
			let divisor = frequency as u64;
			for center in [0, LOWER, (UPPER / u64::from(SCALE)) * divisor, UPPER - 1] {
				let quotient = center / divisor;
				for multiple in quotient.saturating_sub(2)..=quotient + 2 {
					let value = multiple * divisor;
					for state in [value.saturating_sub(1), value, value + 1] {
						if state < UPPER {
							assert_eq!(entropy::rans_quotient(state, frequency), state / divisor);
						}
					}
				}
			}
		}
	}

	#[test]
	fn crc_slices_agree_with_byte_updates() {
		assert_eq!(crc(b"123456789"), 0xcbf4_3926);
		let samples: Vec<u8> = (0u32..16500).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 13) as u8).collect();
		for count in (0..2048).chain([4095, 8191, 8192, 8209, 16421]) {
			let offset = count % 8;
			let bytes = &samples[offset..offset + count];
			let slow =
				!bytes.iter().fold(!0u32, |state, &b| (state >> 8) ^ CRC[0][usize::from(state as u8 ^ b)]);
			assert_eq!(crc(bytes), slow);
		}
	}

	#[test]
	fn crc_of_chunks_preserves_the_raster_checksum() {
		let bytes: Vec<_> =
			(0..4 * 1024 * 1024 + 17).map(|i: u32| (i.wrapping_mul(2_163_631) >> 13) as u8).collect();
		for workers in [1, 2, 3, 4, 17] {
			assert_eq!(crc_parallel(&bytes, workers).unwrap(), crc(&bytes));
		}
		for cut in [0, 1, 111, bytes.len() - 1, bytes.len()] {
			let (first, second) = bytes.split_at(cut);
			assert_eq!(crc_combine(crc(first), crc(second), second.len()), crc(&bytes));
		}
	}

	#[test]
	fn repeated_spans_can_expand_past_their_copy_distance() {
		let row: Vec<u8> = (0..97).flat_map(|i| [i as u8, (i * 11) as u8, (i * 3) as u8, 0]).collect();
		let raster = row.repeat(71);
		let body = repeat::encode(&raster, 97).unwrap().unwrap();
		let frame = frame(97, 71, repeat::LAYOUT, crc(&raster), &body).unwrap();
		assert!(frame.len() < raster.len() / 16);
		assert_eq!(decode(&frame, 97 * 71, 3).unwrap().rgba, raster);
		assert_eq!(decode(&frame, 97 * 71 - 1, 3), Err(Error::Limit));
	}

	#[test]
	fn exact_hidden_rgb_and_odd_last_band() {
		let (w, h) = (257, 509);
		let samples: Vec<u8> = (0..h)
			.flat_map(|y| {
				(0..w).flat_map(move |x| [x as u8, y as u8, (x + y) as u8, if x > 32 { 255 } else { 0 }])
			})
			.collect();
		let frame = encode(w, h, &samples, 4).unwrap();
		assert!(frame.len() < samples.len() / 5);
		for workers in [1, 4, 16] {
			assert_eq!(
				decode(&frame, (w * h) as usize, workers).unwrap(),
				Image { width: w, height: h, rgba: samples.clone() }
			);
		}
		assert_eq!(decode(&frame, 1, 4), Err(Error::Limit));
		assert_eq!(decode(&frame[..frame.len() - 1], (w * h) as usize, 4), Err(Error::Invalid));
	}

	#[test]
	fn no_entropy_overhead_for_tiny_raw_frames() {
		let raw = [12, 34, 56, 0];
		let frame = encode(1, 1, &raw, 1).unwrap();
		assert_eq!(frame.len(), raw.len() + 11);
		assert_eq!(decode(&frame, 1, 1).unwrap().rgba, raw);
	}

	#[test]
	fn palette_copy_through_multiple_rows() {
		let row = [25, 99, 31, 0, 67, 78, 89, 255, 22, 32, 42, 128];
		let raw = row.repeat(1037);
		let frame = encode_spatial(3, 1037, &raw, 4, crc(&raw)).unwrap();
		assert_eq!(frame[12..16], u32::MAX.to_le_bytes());
		assert!(frame.len() < 50);
		assert_eq!(decode(&frame, 4_000, 4).unwrap().rgba, raw);
		let selected = encode(3, 1037, &raw, 4).unwrap();
		assert!(selected.len() <= frame.len());
		assert_eq!(decode(&selected, 4_000, 4).unwrap().rgba, raw);
	}
}
mod animation {
	use crate::{
		Error, Result, byte, crc, decode, encode, extent, frame_header, read_full_header, reserved, word,
	};

	const LAYOUT: u32 = u32::MAX - 4;

	pub struct AnimationFrame<'a> {
		pub duration_ms: u32,
		pub rgba: &'a [u8],
	}

	pub struct AnimationLimits {
		pub max_pixels: usize,
		pub max_frames: u32,
		pub max_metadata_bytes: usize,
	}

	#[derive(Debug, Eq, PartialEq)]
	pub struct AnimationInfo<'a> {
		pub width: u32,
		pub height: u32,
		pub frames: u32,
		pub loops: u32,
		pub metadata: &'a [u8],
	}

	#[derive(Clone, Copy)]
	struct Rect {
		x: u32,
		y: u32,
		w: u32,
		h: u32,
	}

	fn changed(old: &[u8], new: &[u8], width: u32, height: u32) -> Option<Rect> {
		let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
		let stride = width as usize * 4;
		for (y, (a, b)) in old.chunks_exact(stride).zip(new.chunks_exact(stride)).enumerate() {
			if a == b {
				continue;
			}
			top = top.min(y as u32);
			bottom = y as u32 + 1;
			for (x, (first, second)) in a.chunks_exact(4).zip(b.chunks_exact(4)).enumerate() {
				if first != second {
					left = left.min(x as u32);
					right = right.max(x as u32 + 1);
				}
			}
		}
		(right > left && bottom > top).then(|| Rect { x: left, y: top, w: right - left, h: bottom - top })
	}

	fn crop(raw: &[u8], width: u32, rect: Rect) -> Result<Vec<u8>> {
		let stride = width as usize * 4;
		let row = rect.w as usize * 4;
		let mut out = reserved(extent(rect.w, rect.h, usize::MAX)?)?;
		for y in rect.y..rect.y + rect.h {
			let start = y as usize * stride + rect.x as usize * 4;
			out.extend_from_slice(&raw[start..start + row]);
		}
		Ok(out)
	}

	pub fn encode_animation(
		width: u32,
		height: u32,
		loops: u32,
		frames: &[AnimationFrame<'_>],
		metadata: &[u8],
		workers: usize,
	) -> Result<Vec<u8>> {
		let extent = extent(width, height, usize::MAX)?;
		let count = u32::try_from(frames.len()).map_err(|_| Error::Limit)?;
		if count == 0 || frames.iter().any(|frame| frame.rgba.len() != extent) {
			return Err(Error::Invalid);
		}
		let metadata_bytes = u32::try_from(metadata.len()).map_err(|_| Error::Limit)?;
		let mut body = reserved(12usize.checked_add(metadata.len()).ok_or(Error::Limit)?)?;
		for value in [loops, count, metadata_bytes] {
			body.extend_from_slice(&value.to_le_bytes());
		}
		body.extend_from_slice(metadata);
		let mut previous = None;
		for frame in frames {
			body.try_reserve(25).map_err(|_| Error::Allocation)?;
			body.extend_from_slice(&frame.duration_ms.to_le_bytes());
			let bounds = previous.and_then(|prior| changed(prior, frame.rgba, width, height));
			if previous.is_some() && bounds.is_none() {
				body.push(1);
				continue;
			}
			let full = encode(width, height, frame.rgba, workers)?;
			let patch = if let Some(rect) = bounds
				&& (rect.w != width || rect.h != height)
			{
				Some((rect, encode(rect.w, rect.h, &crop(frame.rgba, width, rect)?, workers)?))
			} else {
				None
			};
			let packet = if let Some((rect, patch)) =
				patch.filter(|(_, data)| data.len().saturating_add(16) < full.len())
			{
				body.push(2);
				for field in [rect.x, rect.y, rect.w, rect.h] {
					body.extend_from_slice(&field.to_le_bytes());
				}
				patch
			} else {
				body.push(0);
				full
			};
			let size = u32::try_from(packet.len()).map_err(|_| Error::Limit)?;
			body.try_reserve(packet.len() + 4).map_err(|_| Error::Allocation)?;
			body.extend_from_slice(&size.to_le_bytes());
			body.extend_from_slice(&packet);
			previous = Some(frame.rgba);
		}
		let mut file = frame_header(width, height, LAYOUT, crc(&body), body.len())?;
		file.extend_from_slice(&body);
		Ok(file)
	}

	pub fn decode_animation<'a>(
		frame: &'a [u8],
		limits: &AnimationLimits,
		workers: usize,
		mut visit: impl FnMut(AnimationFrame<'_>) -> Result<()>,
	) -> Result<AnimationInfo<'a>> {
		let ([width, height, layout, checksum], mut frame) = read_full_header(frame)?;
		if layout != LAYOUT || crc(frame) != checksum {
			return Err(Error::Invalid);
		}
		let extent = extent(width, height, limits.max_pixels)?;
		let (loops, frames, meta_size) = (word(&mut frame)?, word(&mut frame)?, word(&mut frame)? as usize);
		if frames == 0 || frames > limits.max_frames || meta_size > limits.max_metadata_bytes {
			return Err(Error::Limit);
		}
		let (metadata, mut stream) = frame.split_at_checked(meta_size).ok_or(Error::Invalid)?;
		if frames as usize > stream.len() / 5 {
			return Err(Error::Invalid);
		}
		let mut canvas = Vec::new();
		for _ in 0..frames {
			let duration_ms = word(&mut stream)?;
			let layout = byte(&mut stream)?;
			match layout {
				1 if !canvas.is_empty() => (),
				0 | 2 => {
					let rect = if layout == 0 {
						Rect { x: 0, y: 0, w: width, h: height }
					} else {
						if canvas.is_empty() {
							return Err(Error::Invalid);
						}
						let rect = Rect {
							x: word(&mut stream)?,
							y: word(&mut stream)?,
							w: word(&mut stream)?,
							h: word(&mut stream)?,
						};
						if rect.x >= width
							|| rect.y >= height || rect.w == 0
							|| rect.h == 0 || rect.w > width - rect.x
							|| rect.h > height - rect.y
						{
							return Err(Error::Invalid);
						}
						rect
					};
					let size = word(&mut stream)? as usize;
					let (packet, remainder) = stream.split_at_checked(size).ok_or(Error::Invalid)?;
					stream = remainder;
					let image = decode(packet, rect.w as usize * rect.h as usize, workers)?;
					if (image.width, image.height) != (rect.w, rect.h) {
						return Err(Error::Invalid);
					}
					if layout == 0 {
						canvas = image.rgba;
					} else {
						let stride = width as usize * 4;
						let span = rect.w as usize * 4;
						let start = rect.y as usize * stride + rect.x as usize * 4;
						for (y, row) in image.rgba.chunks_exact(span).enumerate() {
							let start = start + y * stride;
							canvas[start..start + span].copy_from_slice(row);
						}
					}
				},
				_ => return Err(Error::Invalid),
			}
			if canvas.len() != extent {
				return Err(Error::Invalid);
			}
			visit(AnimationFrame { duration_ms, rgba: &canvas })?;
		}
		if !stream.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(AnimationInfo { width, height, frames, loops, metadata })
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn repeated_and_partial_frames_preserve_hidden_color_and_timing() {
			let first: Vec<u8> =
				(0..96 * 65).flat_map(|i| [i as u8, (i >> 4) as u8, (i >> 8) as u8, 0]).collect();
			let mut changed = first.clone();
			let last = changed.len() - 4;
			changed[last..].copy_from_slice(&[7, 89, 23, 0]);
			let frames = [
				AnimationFrame { duration_ms: 100, rgba: &first },
				AnimationFrame { duration_ms: 17, rgba: &first },
				AnimationFrame { duration_ms: 0, rgba: &changed },
			];
			let data = encode_animation(96, 65, 3, &frames, b"icc", 4).unwrap();
			let mut next = 0;
			let limit = AnimationLimits { max_pixels: 96 * 65, max_frames: 3, max_metadata_bytes: 3 };
			let info = decode_animation(&data, &limit, 4, |frame| {
				assert_eq!(frame.rgba, frames[next].rgba);
				assert_eq!(frame.duration_ms, frames[next].duration_ms);
				next += 1;
				Ok(())
			})
			.unwrap();
			assert_eq!(next, frames.len());
			assert_eq!((info.width, info.height, info.loops, info.metadata), (96, 65, 3, b"icc".as_slice()));
		}
	}
}
