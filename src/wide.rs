use crate::{
	COST_UNIT, Error, EventEncoder, Histogram, Result, SYMBOLS, Symbols, byte, crc, decode, encode, extent,
	filled, frame_header, pack_events, read_full_header, read_header, reserved, take, word,
};

use crate::{Fits, TAPS};

const LAYOUT: u32 = u32::MAX - 3;
const GAIN_MAP: u32 = u32::MAX - 5;
const CONSTANT_ALPHA: u8 = 128;

const DEFAULT_BAND_LOG: u8 = 18;
const BAND_CODE_SHIFT: u8 = 4;
const BAND_CODE_MASK: u8 = 3 << BAND_CODE_SHIFT;

const LENGTH_CONTEXTS: usize = 12;
const CONTEXTS: usize = LENGTH_CONTEXTS + 4 * 8;
const RESIDUAL_CONTEXTS: usize = CONTEXTS + 4 * 8;
const ESCAPE: u64 = 511;

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
enum Mode {
	Bytes = 1,
	Residual = 2,
	Color = 3,
	Fitted = 4,
	FittedColor = 5,
	FloatColor = 9,
	FittedFloat = 12,
	FittedFloatColor = 13,
}

impl Mode {
	fn from_color(color: bool) -> Self {
		if color { Self::Color } else { Self::Residual }
	}

	fn has_color(self) -> bool {
		matches!(self, Self::Color | Self::FittedColor | Self::FloatColor | Self::FittedFloatColor)
	}

	fn sample_range(self, pixel: usize, channel: usize, word: usize) -> std::ops::Range<usize> {
		let pos = if self.has_color() && channel < 2 { 1 - channel } else { channel };
		let start = (pixel + pos) * word;
		start..start + word
	}

	fn chroma(self, channel: usize) -> bool {
		self.has_color() && matches!(channel, 1 | 2)
	}

	fn uses_bytes(self) -> bool {
		matches!(self, Self::Bytes | Self::FloatColor | Self::FittedFloat | Self::FittedFloatColor)
	}

	fn fitted(self) -> bool {
		matches!(self, Self::Fitted | Self::FittedColor | Self::FittedFloat | Self::FittedFloatColor)
	}

	fn contexts(self) -> usize {
		if self.uses_bytes() { CONTEXTS } else { RESIDUAL_CONTEXTS }
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SampleKind {
	Unsigned = 0,
	FloatBits = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleFormat {
	pub channels: u8,
	pub bits: u8,
	pub kind: SampleKind,
}

impl SampleFormat {
	fn word_len(self) -> Result<usize> {
		if !(1..=4).contains(&self.channels) {
			return Err(Error::Invalid);
		}
		let bytes = match (self.kind, self.bits) {
			(SampleKind::Unsigned, 1..=8) => 1,
			(SampleKind::Unsigned, 9..=16) | (SampleKind::FloatBits, 16) => 2,
			(SampleKind::Unsigned, 17..=32) | (SampleKind::FloatBits, 32) => 4,
			(SampleKind::Unsigned, 33..=64) | (SampleKind::FloatBits, 64) => 8,
			_ => return Err(Error::Invalid),
		};
		Ok(bytes)
	}

	fn rgb16(self) -> bool {
		self.bits == 16 && self.channels == 3
	}

	fn unsigned_rgb16(self) -> bool {
		self.rgb16() && self.kind == SampleKind::Unsigned
	}

	fn mask(self) -> u64 {
		u64::MAX >> (64 - self.bits)
	}

	fn sign(self) -> u64 {
		1 << (self.bits - 1)
	}

	fn order(self, sample: u64) -> u64 {
		match self.kind {
			SampleKind::Unsigned => sample,
			_ if sample & self.sign() != 0 => sample ^ self.mask(),
			_ => sample ^ self.sign(),
		}
	}

	fn unorder(self, sample: u64) -> u64 {
		match self.kind {
			SampleKind::Unsigned => sample,
			_ if sample & self.sign() == 0 => sample ^ self.mask(),
			_ => sample ^ self.sign(),
		}
	}
}

#[derive(Debug, Eq, PartialEq)]
pub struct WideImage<'a> {
	pub width: u32,
	pub height: u32,
	pub format: SampleFormat,
	pub little_endian_samples: Vec<u8>,
	pub metadata: &'a [u8],
}

#[derive(Clone, Copy)]
pub struct GainMapLayer<'a> {
	pub width: u32,
	pub height: u32,
	pub format: SampleFormat,
	pub little_endian_samples: &'a [u8],
	pub metadata: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub struct GainMap<'a> {
	pub base: WideImage<'a>,
	pub map: WideImage<'a>,
	pub metadata: &'a [u8],
}

#[derive(Clone, Copy)]
struct Geometry {
	width_samples: usize,
	bytes: usize,
	stride: usize,
	band_bytes: usize,
}

impl Geometry {
	fn with_band_log(self, log: u8) -> Self {
		let rows = ((1usize << log) / self.width_samples).max(1).min(self.bytes / self.stride);
		Self { band_bytes: rows * self.stride, ..self }
	}
}

fn geometry(width: u32, height: u32, format: SampleFormat, maximum_bytes: usize) -> Result<Geometry> {
	let word = format.word_len()?;
	if width == 0 || height == 0 {
		return Err(Error::Invalid);
	}
	let width_samples = (width as usize).checked_mul(usize::from(format.channels)).ok_or(Error::Limit)?;
	let stride = width_samples.checked_mul(word).ok_or(Error::Limit)?;
	let bytes = stride.checked_mul(height as usize).ok_or(Error::Limit)?;
	if bytes > maximum_bytes {
		return Err(Error::Limit);
	}
	Ok(Geometry { width_samples, bytes, stride, band_bytes: 0 }.with_band_log(DEFAULT_BAND_LOG))
}

fn read_sample(data: &[u8]) -> u64 {
	let mut bytes = [0; 8];
	bytes[..data.len()].copy_from_slice(data);
	u64::from_le_bytes(bytes)
}

fn widen_half(half: u16) -> u32 {
	let sign = u32::from(half & 0x8000) << 16;
	let exponent = u32::from((half >> 10) & 31);
	let fraction = u32::from(half & 1023);
	match (exponent, fraction) {
		(0, 0) => sign,
		(0, subnormal) => {
			let leading = subnormal.ilog2();
			sign | ((103 + leading) << 23) | ((subnormal << (23 - leading)) & 0x7f_ffff)
		},
		(31, payload) => sign | 0x7f80_0000 | (payload << 13),
		_ => sign | ((exponent + 112) << 23) | (fraction << 13),
	}
}

fn exact_half(single: u32) -> Option<u16> {
	let sign = ((single >> 16) & 0x8000) as u16;
	let exponent = (single >> 23) & 255;
	let fraction = single & 0x7f_ffff;
	match exponent {
		0 if fraction == 0 => Some(sign),
		113..=142 if fraction & 8191 == 0 => Some(sign | (((exponent - 112) << 10) | (fraction >> 13)) as u16),
		255 if fraction & 8191 == 0 => Some(sign | 0x7c00 | (fraction >> 13) as u16),
		103..=112 => {
			let shift = 126 - exponent;
			let bits = fraction | 0x80_0000;
			(bits & ((1 << shift) - 1) == 0).then_some(sign | (bits >> shift) as u16)
		},
		_ => None,
	}
}

fn compact_half(raw: &[u8]) -> Result<Option<Vec<u8>>> {
	let mut half = reserved(raw.len() / 2)?;
	for bytes in raw.chunks_exact(4) {
		let single = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
		let Some(value) = exact_half(single) else {
			return Ok(None);
		};
		half.extend_from_slice(&value.to_le_bytes());
	}
	Ok(Some(half))
}

fn walk(
	format: SampleFormat,
	g: &Geometry,
	rows: usize,
	mut restore: impl FnMut(usize, usize, u64, u64) -> Result<u64>,
) -> Result<()> {
	let zero = format.order(0);
	let mut top = filled(g.width_samples, zero)?;
	let channels = usize::from(format.channels);
	for y in 0..rows {
		let mut left = [zero; 4];
		let mut corner = [zero; 4];
		for (x, pixel) in top.chunks_exact_mut(channels).enumerate() {
			for (c, above) in pixel.iter_mut().enumerate() {
				let low = left[c].min(*above);
				let high = left[c].max(*above);
				let activity = high - low;
				let estimate = low + high.saturating_sub(corner[c]).min(activity);
				let restored = restore(y * g.width_samples + x * channels, c, estimate, activity)?;
				corner[c] = *above;
				*above = restored;
				left[c] = restored;
			}
		}
	}
	Ok(())
}

fn length_context(channel: usize, activity: u64) -> usize {
	channel * 3 + usize::from(activity > 1) + usize::from(activity > 255)
}

fn activity_class(activity: u64) -> usize {
	(64 - activity.leading_zeros()).div_ceil(2).min(7) as usize
}

fn residual_context(channel: usize, activity: u64) -> usize {
	CONTEXTS + channel * 8 + activity_class(activity)
}

fn collect_events(
	raw: &[u8],
	g: &Geometry,
	format: SampleFormat,
	mode: Mode,
	fits: Option<&Fits>,
) -> Result<(Vec<Histogram>, Vec<u16>)> {
	collect_with_links::<false>(raw, g, format, mode, fits, cross::Links::default())
}

fn collect_with_links<const LINKED: bool>(
	raw: &[u8],
	g: &Geometry,
	format: SampleFormat,
	mode: Mode,
	fits: Option<&Fits>,
	links: cross::Links,
) -> Result<(Vec<Histogram>, Vec<u16>)> {
	let width = format.word_len()?;
	let mask = format.mask();
	let sign = format.sign();
	let mut counts = filled(mode.contexts(), [0; SYMBOLS])?;
	let max_events =
		(raw.len() / width).checked_mul(width + 1 + usize::from(!mode.uses_bytes())).ok_or(Error::Limit)?;
	let mut events = reserved(max_events)?;
	let mut push = |ctx: usize, code: u16| {
		counts[ctx][usize::from(code)] += 1;
		events.push((ctx as u16) << 9 | code);
	};
	let mut green = 0;
	let mut errors = [0; 2];
	walk_model(format, g, raw.len() / g.stride, fits, |pixel, channel, estimate, activity| {
		let value = read_sample(&raw[mode.sample_range(pixel, channel, width)]);
		if value > mask {
			return Err(Error::Invalid);
		}
		let order = format.order(value);
		let order = if mode.chroma(channel) {
			order.wrapping_sub(green).wrapping_add(sign) & mask
		} else {
			if channel == 0 {
				green = order;
			}
			order
		};
		let center = if LINKED { links.center(channel, estimate, &errors, mask) } else { estimate };
		if LINKED {
			cross::Links::update(channel, order, estimate, &mut errors, format);
		}
		let difference = order.wrapping_sub(center) & mask;
		let folded = ((difference << 1) & mask) ^ if difference & sign == 0 { 0 } else { mask };
		let residual = if mode.uses_bytes() {
			folded
		} else {
			push(residual_context(channel, activity), folded.min(ESCAPE) as u16);
			if folded < ESCAPE {
				return Ok(order);
			}
			folded - ESCAPE
		};
		let used = (64 - residual.leading_zeros()).div_ceil(8) as usize;
		push(length_context(channel, activity), used as u16);
		for (j, &b) in residual.to_le_bytes()[..used].iter().enumerate() {
			push(LENGTH_CONTEXTS + channel * 8 + j, u16::from(b));
		}
		Ok(order)
	})?;
	Ok((counts, events))
}

fn choose_mode(raw: &[u8], g: &Geometry, format: SampleFormat) -> Result<Mode> {
	let pixel_bytes = format.word_len()? * usize::from(format.channels);
	let width = g.stride / pixel_bytes;
	let rows = raw.len() / g.stride;
	if raw.len() < 16 * 1024 || width < 16 || rows < 16 {
		return Ok(Mode::Bytes);
	}
	let modes: &[Mode] = if format.kind == SampleKind::FloatBits {
		if format.channels < 3 {
			return Ok(Mode::Bytes);
		}
		&[Mode::Bytes, Mode::FloatColor]
	} else {
		&[Mode::Bytes, Mode::Residual, Mode::Color]
	};
	let span = (width / 2).min(64);
	let height = (rows / 2).min(16);
	let stride = span * pixel_bytes * 2;
	let mut sample = filled(2 * height * stride, 0)?;
	for ty in 0..2 {
		let y = (rows - height) * (2 * ty + 1) / 4;
		for tx in 0..2 {
			let x = (width - span) * (2 * tx + 1) / 4;
			for row in 0..height {
				let from = (y + row) * g.stride + x * pixel_bytes;
				let to = (ty * height + row) * stride + tx * span * pixel_bytes;
				let bytes = span * pixel_bytes;
				sample[to..to + bytes].copy_from_slice(&raw[from..from + bytes]);
			}
		}
	}
	let atlas = geometry((2 * span) as u32, (2 * height) as u32, format, sample.len())?;
	let mut best = Mode::Bytes;
	let mut price = u128::MAX;
	for &mode in modes {
		if mode == Mode::Color && format.channels < 3 {
			continue;
		}
		let (counts, _) = collect_events(&sample, &atlas, format, mode, None)?;
		let model = EventEncoder::new(&[], &counts)?;
		let header = model.bytes.len() as u128;
		let payload =
			u128::from(model.cost) * raw.len() as u128 / (u128::from(8 * COST_UNIT) * sample.len() as u128);
		if header + payload < price {
			best = mode;
			price = header + payload;
		}
	}
	Ok(best)
}

fn linked_packet(
	raw: &[u8],
	g: &Geometry,
	format: SampleFormat,
	mode: Mode,
	fits: Option<&Fits>,
	header: &[u8],
	limit: usize,
) -> Result<Option<Vec<u8>>> {
	let links = cross::fit(raw, g, format, mode, fits)?;
	if !links.enabled() {
		return Ok(None);
	}
	let mut prefix = reserved(4 + header.len())?;
	prefix.push(cross::TAG);
	prefix.extend(links.0.map(|w| w as u8));
	prefix.extend_from_slice(header);
	let (counts, events) = collect_with_links::<true>(raw, g, format, mode, fits, links)?;
	let encoder = EventEncoder::new(&prefix, &counts)?;
	if encoder.lower_bound() >= limit {
		return Ok(None);
	}
	let candidate = encoder.pack(events.len(), events.iter().rev().copied())?;
	Ok((candidate.len() < limit).then_some(candidate))
}

fn encode_band(raw: &[u8], g: &Geometry, format: SampleFormat) -> Result<Vec<u8>> {
	let mode = choose_mode(raw, g, format)?;
	let (counts, events) = collect_events(raw, g, format, mode, None)?;
	let mut coded = pack_events(&[mode as u8], &counts, &events)?;
	if format.kind == SampleKind::FloatBits
		&& format.channels >= 3
		&& raw.len() >= 16 * 1024
		&& let Some(candidate) =
			linked_packet(raw, g, format, mode, None, &[mode as u8], coded.len().min(raw.len() + 1))?
	{
		coded = candidate;
	}
	let fitted = match (format.kind, format.bits, mode.has_color()) {
		(SampleKind::Unsigned, 9..=16, false) => Some(Mode::Fitted),
		(SampleKind::Unsigned, 9..=16, true) => Some(Mode::FittedColor),
		(SampleKind::FloatBits, 16 | 32, false) => Some(Mode::FittedFloat),
		(SampleKind::FloatBits, 16 | 32, true) => Some(Mode::FittedFloatColor),
		_ => None,
	};
	if let Some(mode) = fitted
		&& g.width_samples / usize::from(format.channels) >= 32
		&& raw.len() / g.stride >= 16
	{
		let fits = fit::train(raw, g, format, mode, None);
		let mut header = [0u8; 1 + 4 * 3 * TAPS * 2];
		header[0] = mode as u8;
		let used = 1 + usize::from(format.channels) * 3 * TAPS * 2;
		for (out, byte) in header[1..used].iter_mut().zip(fit::bytes(&fits, format.channels)) {
			*out = byte;
		}
		if format.channels >= 3
			&& let Some(candidate) = linked_packet(
				raw,
				g,
				format,
				mode,
				Some(&fits),
				&header[..used],
				coded.len().min(raw.len() + 1),
			)? {
			coded = candidate;
		}
		let (counts, events) = collect_events(raw, g, format, mode, Some(&fits))?;
		let encoder = EventEncoder::new(&header[..used], &counts)?;
		if encoder.lower_bound() < coded.len().min(raw.len() + 1) {
			let candidate = encoder.pack(events.len(), events.iter().rev().copied())?;
			if candidate.len() < coded.len() {
				coded = candidate;
			}
		}
		let color = mode.has_color();
		if format.unsigned_rgb16() {
			for encode in [lattice::encode::<8>, lattice::encode::<7>] {
				if let Some(candidate) = encode(raw, g, format, color, &fits, coded.len().min(raw.len() + 1))? {
					coded = candidate;
				}
			}
		}
		if format.rgb16() {
			let other = fit::train(raw, g, format, Mode::from_color(!color), None);
			let models = if color { [&other, &fits] } else { [&fits, &other] };
			if let Some(candidate) = joint::encode(raw, g, format, models, coded.len().min(raw.len() + 1))? {
				coded = candidate;
			}
		}
	}
	if coded.len() <= raw.len() {
		return Ok(coded);
	}
	let mut stored = reserved(raw.len() + 1)?;
	stored.push(0);
	stored.extend_from_slice(raw);
	Ok(stored)
}

fn decode_band(
	mut coded: &[u8],
	out: &mut [u8],
	g: &Geometry,
	format: SampleFormat,
	curve: Option<&[u8]>,
) -> Result<()> {
	let mut tag = byte(&mut coded)?;
	let links = if tag == cross::TAG {
		let values: [u8; 3] = take(&mut coded, 3)?.try_into().map_err(|_| Error::Invalid)?;
		let links = cross::Links(values.map(|w| w as i8));
		tag = byte(&mut coded)?;
		let linkable = match tag {
			1 | 9 => format.kind == SampleKind::FloatBits,
			4 | 5 | 12 | 13 => true,
			_ => false,
		};
		if format.channels < 3
			|| !linkable
			|| !links.enabled()
			|| links.0.iter().any(|c| !(-96..=96).contains(c))
		{
			return Err(Error::Invalid);
		}
		links
	} else {
		cross::Links::default()
	};
	let width = format.word_len()?;
	let mask = format.mask();
	let mode = match tag {
		0 if coded.len() == out.len() && coded.chunks_exact(width).all(|b| read_sample(b) <= mask) => {
			out.copy_from_slice(coded);
			return Ok(());
		},
		120 | 121 if fast_band::supported(format) => return fast_band::decode(coded, out, g, format, tag),
		122 if format.unsigned_rgb16() => return fast_band::decode_video(coded, out, g),
		regression::MODE if format.kind == SampleKind::FloatBits && format.bits == 16 && format.channels == 4 => {
			return regression::decode::<4>(coded, out, g);
		},
		regression::MODE if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return regression::decode::<3>(coded, out, g);
		},
		147 | 148 if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return fast_band::unguided(coded, out, g, tag == 148);
		},
		fast_band::RANKED if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return fast_band::rank_decode(coded, out, g);
		},
		124 | 125 if fast_band::supported(format) && format.kind == SampleKind::FloatBits => {
			return fast_band::decode(coded, out, g, format, tag);
		},
		126 if format.kind == SampleKind::FloatBits && format.bits == 16 && format.channels == 4 => {
			return fast_band::uncrop(coded, out, g, format);
		},
		127 if coded.is_empty() && format.kind == SampleKind::FloatBits && format.bits == 16 && format.channels == 4 => {
			out.fill(0);
			return Ok(());
		},
		128 | 129 if format.channels == 3 && format.kind == SampleKind::FloatBits && format.bits == 32 => {
			return fast_band::join_words(coded, out, g, tag == 129);
		},
		130..=145 if format.unsigned_rgb16() => return fast_band::unmosaic(coded, out, g, tag - 130),
		color_lift::TAG => return color_lift::decode(coded, out, g, format),
		sample_split::TAG if sample_split::supported(format) => {
			return sample_split::decode(coded, out, g, format);
		},
		1 => Mode::Bytes,
		2 if format.kind == SampleKind::Unsigned => Mode::Residual,
		9 if format.kind == SampleKind::FloatBits && format.channels >= 3 => Mode::FloatColor,
		12 if format.kind == SampleKind::FloatBits && matches!(format.bits, 16 | 32) => Mode::FittedFloat,
		13 if format.kind == SampleKind::FloatBits
			&& matches!(format.bits, 16 | 32)
			&& format.channels >= 3 =>
		{
			Mode::FittedFloatColor
		},
		3 if format.kind == SampleKind::Unsigned && format.channels >= 3 => Mode::Color,
		4 if format.kind == SampleKind::Unsigned && (9..=16).contains(&format.bits) => Mode::Fitted,
		5 if format.kind == SampleKind::Unsigned && (9..=16).contains(&format.bits) && format.channels >= 3 => {
			Mode::FittedColor
		},
		mode @ (6 | 7 | 16..=21) if format.unsigned_rgb16() => {
			return lattice::decode::<8>(coded, out, g, format, mode);
		},
		mode @ (14 | 15) if format.unsigned_rgb16() => {
			return lattice::decode::<7>(coded, out, g, format, mode);
		},
		mode @ (22..=29) if format.rgb16() => {
			return joint::decode(coded, out, g, format, mode);
		},
		joint::adaptive::TAG if format.rgb16() => {
			return joint::adaptive::decode(coded, out, g, format);
		},
		transfer::MODE if format.unsigned_rgb16() => {
			return transfer::decode(coded, out, g, curve.ok_or(Error::Invalid)?);
		},
		_ => return Err(Error::Invalid),
	};
	let fits = mode.fitted().then(|| fit::read(&mut coded, format.channels)).transpose()?;
	if links.enabled() {
		decode_samples::<true>(coded, out, g, format, mode, fits.as_ref(), links)
	} else {
		decode_samples::<false>(coded, out, g, format, mode, fits.as_ref(), links)
	}
}

fn decode_samples<const LINKED: bool>(
	coded: &[u8],
	out: &mut [u8],
	g: &Geometry,
	format: SampleFormat,
	mode: Mode,
	fits: Option<&Fits>,
	links: cross::Links,
) -> Result<()> {
	let width = format.word_len()?;
	let mask = format.mask();
	let mut errors = [0; 2];
	let mut symbols = Symbols::open(coded, mode.contexts())?;
	let mut green = 0;
	walk_model(format, g, out.len() / g.stride, fits, |pixel, channel, estimate, activity| {
		let head = if mode.uses_bytes() {
			ESCAPE
		} else {
			u64::from(symbols.next(residual_context(channel, activity))?)
		};
		let folded = if head == ESCAPE {
			let used = usize::from(symbols.next(length_context(channel, activity))?);
			if used > width {
				return Err(Error::Invalid);
			}
			let mut bytes = [0; 8];
			for (j, b) in bytes[..used].iter_mut().enumerate() {
				*b = u8::try_from(symbols.next(LENGTH_CONTEXTS + channel * 8 + j)?)
					.map_err(|_| Error::Invalid)?;
			}
			u64::from_le_bytes(bytes)
				.checked_add(if mode.uses_bytes() { 0 } else { ESCAPE })
				.ok_or(Error::Invalid)?
		} else {
			head
		};
		if folded > mask {
			return Err(Error::Invalid);
		}
		let difference = (folded >> 1) ^ 0u64.wrapping_sub(folded & 1);
		let center = if LINKED { links.center(channel, estimate, &errors, mask) } else { estimate };
		let order = center.wrapping_add(difference) & mask;
		if LINKED {
			cross::Links::update(channel, order, estimate, &mut errors, format);
		}
		let color = if mode.chroma(channel) {
			order.wrapping_add(green).wrapping_sub(format.sign()) & mask
		} else {
			if channel == 0 {
				green = order;
			}
			order
		};
		let value = format.unorder(color);
		out[mode.sample_range(pixel, channel, width)].copy_from_slice(&value.to_le_bytes()[..width]);
		Ok(order)
	})?;
	symbols.finish()
}

fn restore_sample(
	out: &mut [u8],
	format: SampleFormat,
	mode: Mode,
	at: usize,
	channel: usize,
	value: u16,
	anchor: &mut u16,
) {
	if channel == 0 {
		*anchor = value;
	}
	let sample = if mode.chroma(channel) { value.wrapping_add(*anchor).wrapping_sub(32768) } else { value };
	let sample = format.unorder(u64::from(sample)) as u16;
	out[mode.sample_range(at, channel, 2)].copy_from_slice(&sample.to_le_bytes());
}

fn walk_model(
	format: SampleFormat,
	g: &Geometry,
	rows: usize,
	fits: Option<&Fits>,
	restore: impl FnMut(usize, usize, u64, u64) -> Result<u64>,
) -> Result<()> {
	if let Some(fits) = fits {
		fit::walk(format, g, rows, fits, restore)
	} else {
		walk(format, g, rows, restore)
	}
}

pub fn encode_wide(
	width: u32,
	height: u32,
	format: SampleFormat,
	little_endian_samples: &[u8],
	metadata: &[u8],
) -> Result<Vec<u8>> {
	let g = geometry(width, height, format, little_endian_samples.len())?;
	if g.bytes != little_endian_samples.len() {
		return Err(Error::Invalid);
	}
	let frame = WideFrame { width, height, format, metadata, checksum: crc(little_endian_samples) };
	if format.channels != 4 || g.bytes < 8192 {
		return frame.encode(little_endian_samples, None);
	}
	let word_bytes = format.word_len()?;
	let stride = 4 * word_bytes;
	let alpha_at = 3 * word_bytes;
	let alpha = &little_endian_samples[alpha_at..stride];
	let pixels = little_endian_samples.chunks_exact(stride);
	if !pixels.clone().all(|pixel| &pixel[alpha_at..] == alpha) {
		return frame.encode(little_endian_samples, None);
	}
	let mut color = reserved(g.bytes / 4 * 3)?;
	for pixel in pixels {
		color.extend_from_slice(&pixel[..alpha_at]);
	}
	let candidate = frame.encode(&color, Some(alpha))?;
	if format.kind == SampleKind::FloatBits && format.bits == 32 {
		return Ok(candidate);
	}
	let incumbent = frame.encode(little_endian_samples, None)?;
	Ok(if candidate.len() < incumbent.len() { candidate } else { incumbent })
}

struct WideFrame<'a> {
	width: u32,
	height: u32,
	format: SampleFormat,
	metadata: &'a [u8],
	checksum: u32,
}

impl WideFrame<'_> {
	fn encode(&self, samples: &[u8], alpha: Option<&[u8]>) -> Result<Vec<u8>> {
		let format = self.format;
		let rgb = format.channels == 3 || alpha.is_some();
		let compact = if format.kind == SampleKind::FloatBits && format.bits == 32
			&& !(rgb && fast_band::upper_only(samples))
		{
			compact_half(samples)?
		} else {
			None
		};
		let storage = SampleFormat {
			channels: if alpha.is_some() { 3 } else { format.channels },
			bits: if compact.is_some() { 16 } else { format.bits },
			..format
		};
		let words = compact.as_deref().unwrap_or(samples);
		let g = geometry(self.width, self.height, storage, words.len())?;
		if fast_band::supported(storage) {
			let code = if g.band_bytes == g.bytes { 0 } else { 2 };
			return self.encode_bands(storage, words, alpha, g.with_band_log(DEFAULT_BAND_LOG + code), code);
		}
		let mut best = self.encode_bands(storage, words, alpha, g, 0)?;
		if matches!(storage.bits, 16 | 32) {
			let mut previous = g.band_bytes;
			for code in 1..=3 {
				let bands = g.with_band_log(DEFAULT_BAND_LOG + code);
				if bands.band_bytes == previous {
					continue;
				}
				previous = bands.band_bytes;
				match self.encode_bands(storage, words, alpha, bands, code) {
					Ok(frame) if frame.len() < best.len() => best = frame,
					Ok(_) | Err(Error::Allocation | Error::Limit) => {},
					Err(error) => return Err(error),
				}
			}
		}
		Ok(best)
	}

	fn encode_bands(
		&self,
		storage: SampleFormat,
		words: &[u8],
		alpha: Option<&[u8]>,
		g: Geometry,
		band_code: u8,
	) -> Result<Vec<u8>> {
		let Self { width, height, format, metadata, checksum } = *self;
		let metadata_bytes = u32::try_from(metadata.len()).map_err(|_| Error::Limit)?;
		let mut bands = reserved(g.bytes.div_ceil(g.band_bytes))?;
		let mut size = metadata.len().checked_add(12 + alpha.map_or(0, <[u8]>::len)).ok_or(Error::Limit)?;
		let fast = fast_band::supported(storage);
		let model = if !fast && storage.unsigned_rgb16() && g.band_bytes > transfer::CURVE_BYTES {
			transfer::fit(words, metadata)?
		} else {
			None
		};
		let mut curve = None;
		for band in words.chunks(g.band_bytes) {
			if fast {
				let packet = fast_band::encode(band, &g, storage)?;
				size = size.checked_add(4 + packet.len()).ok_or(Error::Limit)?;
				bands.push(packet);
				continue;
			}
			let mut packet = encode_band(band, &g, storage)?;
			if let Some(model) = &model {
				let extra = if curve.is_some() { 0 } else { transfer::CURVE_BYTES };
				if let Some(limit) = packet.len().checked_sub(extra)
					&& let Some(candidate) = transfer::encode(model, band, &g, limit)?
				{
					size = size.checked_add(extra).ok_or(Error::Limit)?;
					curve = Some(model.curve.as_slice());
					packet = candidate;
				}
			}
			if let Some(candidate) = color_lift::encode(band, &g, storage, packet.len())? {
				packet = candidate;
			}
			if let Some(candidate) = sample_split::encode(band, &g, storage, packet.len())? {
				packet = candidate;
			}
			size = size.checked_add(4 + packet.len()).ok_or(Error::Limit)?;
			bands.push(packet);
		}
		if curve.is_some() && !bands.iter().any(|band| band[0] == transfer::MODE) {
			size -= transfer::CURVE_BYTES;
			curve = None;
		}
		let mut out = frame_header(width, height, LAYOUT, checksum, size)?;
		let header = out.len();
		out.extend_from_slice(&[
			format.channels | (band_code << BAND_CODE_SHIFT) | if alpha.is_some() { CONSTANT_ALPHA } else { 0 },
			format.bits,
			format.kind as u8,
			storage.bits | if curve.is_some() { transfer::FLAG } else { 0 },
		]);
		out.extend_from_slice(&metadata_bytes.to_le_bytes());
		out.extend_from_slice(metadata);
		if let Some(alpha) = alpha {
			out.extend_from_slice(alpha);
		}
		if let Some(curve) = curve {
			out.extend_from_slice(curve);
		}
		let check = crc(&out[header..]);
		out.extend_from_slice(&check.to_le_bytes());
		for band in bands {
			out.extend_from_slice(&u32::try_from(band.len()).map_err(|_| Error::Limit)?.to_le_bytes());
			out.extend_from_slice(&band);
		}
		Ok(out)
	}
}

pub fn decode_wide(frame: &[u8], maximum_bytes: usize, maximum_metadata_bytes: usize) -> Result<WideImage<'_>> {
	let ([width, height, layout, pixel_crc], mut frame) = read_full_header(frame)?;
	if layout != LAYOUT {
		return Err(Error::Invalid);
	}
	let header = frame;
	let (channel_flags, bits, kind) = (byte(&mut frame)?, byte(&mut frame)?, byte(&mut frame)?);
	let channels = channel_flags & !(CONSTANT_ALPHA | BAND_CODE_MASK);
	let band_code = (channel_flags & BAND_CODE_MASK) >> BAND_CODE_SHIFT;
	let elide_alpha = channel_flags & CONSTANT_ALPHA != 0;
	if elide_alpha && channels != 4 {
		return Err(Error::Invalid);
	}
	let kind = match kind {
		0 => SampleKind::Unsigned,
		1 => SampleKind::FloatBits,
		_ => return Err(Error::Invalid),
	};
	let format = SampleFormat { channels, bits, kind };
	let g = geometry(width, height, format, maximum_bytes)?;
	let stored = byte(&mut frame)?;
	let stored_bits = stored & !transfer::FLAG;
	let narrow = stored_bits != bits;
	if narrow && (kind != SampleKind::FloatBits || bits != 32 || stored_bits != 16) {
		return Err(Error::Invalid);
	}
	let storage =
		SampleFormat { channels: if elide_alpha { 3 } else { channels }, bits: stored_bits, ..format };
	if band_code != 0 && !matches!(storage.bits, 16 | 32) {
		return Err(Error::Invalid);
	}
	let g_stored = geometry(width, height, storage, maximum_bytes)?.with_band_log(DEFAULT_BAND_LOG + band_code);
	let count = word(&mut frame)? as usize;
	if count > maximum_metadata_bytes {
		return Err(Error::Limit);
	}
	let metadata = take(&mut frame, count)?;
	let alpha = if elide_alpha { take(&mut frame, format.word_len()?)? } else { &[] };
	let curve = if stored & transfer::FLAG != 0 {
		if !storage.unsigned_rgb16() {
			return Err(Error::Invalid);
		}
		Some(take(&mut frame, transfer::CURVE_BYTES)?)
	} else {
		None
	};
	if crc(&header[..header.len() - frame.len()]) != word(&mut frame)? {
		return Err(Error::Invalid);
	}
	let mut samples = filled(g_stored.bytes, 0)?;
	for band in samples.chunks_mut(g_stored.band_bytes) {
		let length = word(&mut frame)? as usize;
		let packet = take(&mut frame, length)?;
		decode_band(packet, band, &g_stored, storage, curve)?;
	}
	let little_endian_samples = if narrow && alpha.is_empty() {
		let mut expanded = filled(g.bytes, 0)?;
		for (dst, &v) in expanded.as_chunks_mut::<4>().0.iter_mut().zip(samples.as_chunks::<2>().0) {
			*dst = widen_half(u16::from_le_bytes(v)).to_le_bytes();
		}
		expanded
	} else if !narrow && alpha.len() == 4 {
		let mut expanded = filled(g.bytes, 0)?;
		for (dst, v) in expanded.as_chunks_mut::<16>().0.iter_mut().zip(samples.as_chunks::<12>().0) {
			dst[..12].copy_from_slice(v);
			dst[12..].copy_from_slice(alpha);
		}
		expanded
	} else if !alpha.is_empty() {
		let mut expanded = reserved(g.bytes)?;
		let stride = 3 * storage.word_len()?;
		for pixel in samples.chunks_exact(stride) {
			if narrow {
				for &bytes in pixel.as_chunks::<2>().0 {
					expanded.extend_from_slice(&widen_half(u16::from_le_bytes(bytes)).to_le_bytes());
				}
			} else {
				expanded.extend_from_slice(pixel);
			}
			expanded.extend_from_slice(alpha);
		}
		expanded
	} else {
		samples
	};
	if !frame.is_empty() || crc(&little_endian_samples) != pixel_crc {
		return Err(Error::Invalid);
	}
	Ok(WideImage { width, height, format, little_endian_samples, metadata })
}

fn encode_gain_layer(layer: GainMapLayer<'_>, workers: usize) -> Result<(u8, Vec<u8>)> {
	let GainMapLayer { width, height, format, little_endian_samples: raw, .. } = layer;
	if format.kind != SampleKind::Unsigned || format.bits != 8 || !matches!(format.channels, 3 | 4) {
		return Ok((0, encode_wide(width, height, format, raw, &[])?));
	}
	if geometry(width, height, format, raw.len())?.bytes != raw.len() {
		return Err(Error::Invalid);
	}
	let packed = if format.channels == 3 {
		let mut rgba = reserved(extent(width, height, usize::MAX)?)?;
		for pixel in raw.chunks_exact(3) {
			rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
		}
		encode(width, height, &rgba, workers)?
	} else {
		encode(width, height, raw, workers)?
	};
	Ok((format.channels, packed))
}

pub fn encode_gain_map(
	base: GainMapLayer<'_>,
	map: GainMapLayer<'_>,
	metadata: &[u8],
	workers: usize,
) -> Result<Vec<u8>> {
	let (base_kind, base_frame) = encode_gain_layer(base, workers)?;
	let (map_kind, map_frame) = encode_gain_layer(map, workers)?;
	let fields = [metadata, base.metadata, map.metadata, base_frame.as_slice(), map_frame.as_slice()];
	let size = fields.iter().try_fold(18usize, |n, field| n.checked_add(field.len()).ok_or(Error::Limit))?;
	let mut out = frame_header(base.width, base.height, GAIN_MAP, 0, size)?;
	let body_start = out.len();
	out.extend_from_slice(&[base_kind, map_kind]);
	for field in &fields[..4] {
		let size = u32::try_from(field.len()).map_err(|_| Error::Limit)?;
		out.extend_from_slice(&size.to_le_bytes());
	}
	for field in fields {
		out.extend_from_slice(field);
	}
	let integrity = crc(&out[body_start..]);
	out[16..20].copy_from_slice(&integrity.to_le_bytes());
	Ok(out)
}

fn decode_gain_layer<'a>(
	data: &[u8],
	metadata: &'a [u8],
	channels: u8,
	max_bytes: usize,
	workers: usize,
) -> Result<WideImage<'a>> {
	match channels {
		0 => Ok(WideImage { metadata, ..decode_wide(data, max_bytes, 0)? }),
		3 | 4 => {
			let mut restored = decode(data, max_bytes / usize::from(channels), workers)?;
			if channels == 3 {
				let pixels = restored.rgba.len() / 4;
				if restored.rgba.chunks_exact(4).any(|pixel| pixel[3] != 255) {
					return Err(Error::Invalid);
				}
				for i in 0..pixels {
					restored.rgba.copy_within(i * 4..i * 4 + 3, i * 3);
				}
				restored.rgba.truncate(pixels * 3);
			}
			Ok(WideImage {
				width: restored.width,
				height: restored.height,
				format: SampleFormat { channels, bits: 8, kind: SampleKind::Unsigned },
				little_endian_samples: restored.rgba,
				metadata,
			})
		},
		_ => Err(Error::Invalid),
	}
}

pub fn decode_gain_map(
	source: &[u8],
	max_sample_bytes: usize,
	max_metadata_bytes: usize,
	workers: usize,
) -> Result<GainMap<'_>> {
	let ([width, height, layout, checksum], mut body) = read_full_header(source)?;
	if layout != GAIN_MAP || crc(body) != checksum {
		return Err(Error::Invalid);
	}
	let (base_kind, map_kind) = (byte(&mut body)?, byte(&mut body)?);
	let lengths = [word(&mut body)? as usize, word(&mut body)? as usize, word(&mut body)? as usize];
	lengths.into_iter().try_fold(max_metadata_bytes, |left, len| left.checked_sub(len).ok_or(Error::Limit))?;
	let base_len = word(&mut body)? as usize;
	let [metadata, base_fields, map_fields] =
		[take(&mut body, lengths[0])?, take(&mut body, lengths[1])?, take(&mut body, lengths[2])?];
	let base_data = take(&mut body, base_len)?;
	let ([base_width, base_height, _, _], _) = read_header(base_data)?;
	if (base_width, base_height) != (width, height) {
		return Err(Error::Invalid);
	}
	let base = decode_gain_layer(base_data, base_fields, base_kind, max_sample_bytes, workers)?;
	let left = max_sample_bytes.checked_sub(base.little_endian_samples.len()).ok_or(Error::Limit)?;
	let map = decode_gain_layer(body, map_fields, map_kind, left, workers)?;
	Ok(GainMap { base, map, metadata })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn word_residuals_and_color_wrapping_round_trip() {
		for bits in [9, 16, 64] {
			let format = SampleFormat { channels: 4, bits, kind: SampleKind::Unsigned };
			let width = format.word_len().unwrap();
			let mask = format.mask();
			let source: Vec<_> = (0u64..33 * 17)
				.flat_map(|i| [i & mask, mask - (i & mask), (i * 4099) & mask, 0])
				.flat_map(|value| value.to_le_bytes().into_iter().take(width))
				.collect();
			let g = geometry(33, 17, format, source.len()).unwrap();
			for mode in [Mode::Residual, Mode::Color] {
				let (counts, events) = collect_events(&source, &g, format, mode, None).unwrap();
				let packet = pack_events(&[mode as u8], &counts, &events).unwrap();
				let mut decoded = vec![0; source.len()];
				decode_band(&packet, &mut decoded, &g, format, None).unwrap();
				assert_eq!(decoded, source);
			}
		}
	}

	#[test]
	fn gain_map_preserves_independent_geometry_metadata_and_hidden_color() {
		let rgba = [255, 17, 0, 0, 1, 88, 6, 0];
		let half = [0x8000u16, 0x7e09].into_iter().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
		let base = GainMapLayer {
			width: 2,
			height: 1,
			format: SampleFormat { channels: 4, bits: 8, kind: SampleKind::Unsigned },
			little_endian_samples: &rgba,
			metadata: b"base profile",
		};
		let map = GainMapLayer {
			width: 1,
			height: 2,
			format: SampleFormat { channels: 1, bits: 16, kind: SampleKind::FloatBits },
			little_endian_samples: &half,
			metadata: b"gain profile",
		};
		let encoded = encode_gain_map(base, map, b"gain fields", 2).unwrap();
		let total = rgba.len() + half.len();
		let decoded = decode_gain_map(&encoded, total, 35, 2).unwrap();
		assert_eq!(decoded.metadata, b"gain fields");
		assert_eq!(decoded.base.little_endian_samples, rgba);
		assert_eq!(decoded.base.metadata, base.metadata);
		assert_eq!(
			(decoded.map.width, decoded.map.height, decoded.map.format),
			(map.width, map.height, map.format)
		);
		assert_eq!(decoded.map.little_endian_samples, half);
		assert_eq!(decoded.map.metadata, map.metadata);
		assert_eq!(decode_gain_map(&encoded, total - 1, 35, 2), Err(Error::Limit));
		assert_eq!(decode_gain_map(&encoded, total, 34, 2), Err(Error::Limit));
	}

	#[test]
	fn every_half_bit_pattern_round_trips() {
		let format = SampleFormat { channels: 1, bits: 16, kind: SampleKind::FloatBits };
		let raw: Vec<_> = (0..=u16::MAX).flat_map(u16::to_le_bytes).collect();
		assert!((0..=u16::MAX).all(|bits| exact_half(widen_half(bits)) == Some(bits)));
		let expanded = (0..=u16::MAX).flat_map(|half| widen_half(half).to_le_bytes()).collect::<Vec<_>>();
		let single = SampleFormat { bits: 32, ..format };
		let compact = encode_wide(256, 256, single, &expanded, b"EXR").unwrap();
		assert_eq!(compact[23], 16);
		assert_eq!(decode_wide(&compact, expanded.len(), 3).unwrap().little_endian_samples, expanded);
		let packed = encode_wide(257, 255, format, &raw[..257 * 255 * 2], b"EXR").unwrap();
		let partial = decode_wide(&packed, raw.len(), 3).unwrap();
		assert_eq!(partial.little_endian_samples, raw[..257 * 255 * 2]);
		let packed = encode_wide(256, 256, format, &raw, b"EXR").unwrap();
		let recovered = decode_wide(&packed, raw.len(), 3).unwrap();
		assert_eq!(recovered.format, format);
		assert_eq!(recovered.little_endian_samples, raw);
		assert_eq!(recovered.metadata, b"EXR");
		assert_eq!(decode_wide(&packed, raw.len(), 2), Err(Error::Limit));
	}

	#[test]
	fn lattice_partitions_restore_each_color_order() {
		let format = SampleFormat { channels: 3, bits: 16, kind: SampleKind::Unsigned };
		let raw: Vec<_> = (0..77 * 19 * 3).flat_map(|i| (i as u16).wrapping_mul(509).to_le_bytes()).collect();
		let geometry = geometry(77, 19, format, raw.len()).unwrap();
		for color in [false, true] {
			let fits = fit::train(&raw, &geometry, format, Mode::from_color(color), None);
			let ordinary =
				lattice::encode::<8>(&raw, &geometry, format, color, &fits, usize::MAX).unwrap().unwrap();
			let narrow =
				lattice::encode::<7>(&raw, &geometry, format, color, &fits, usize::MAX).unwrap().unwrap();
			assert_eq!(ordinary[0], 6 + u8::from(color));
			assert_eq!(narrow[0], 14 + u8::from(color));
			for packet in [ordinary, narrow] {
				let mut out = vec![0; raw.len()];
				decode_band(&packet, &mut out, &geometry, format, None).unwrap();
				assert_eq!(out, raw);
			}
		}
	}

	#[test]
	fn constant_alpha_preserves_full_precision_with_compact_color() {
		let format = SampleFormat { channels: 4, bits: 32, kind: SampleKind::FloatBits };
		let alpha = 0x7fc1_2345u32.to_le_bytes();
		let mut raw = Vec::new();
		let mut color = Vec::new();
		for pixel in 0..71 * 17 {
			for lane in 0..3 {
				let sample = widen_half((pixel * 3 + lane) as u16).to_le_bytes();
				raw.extend_from_slice(&sample);
				color.extend_from_slice(&sample);
			}
			raw.extend_from_slice(&alpha);
		}
		let metadata = b"profile";
		let frame = WideFrame { width: 71, height: 17, format, metadata, checksum: crc(&raw) }
			.encode(&color, Some(&alpha))
			.unwrap();
		assert_eq!(frame[20], 4 | CONSTANT_ALPHA);
		assert_eq!(frame[23], 16);
		let decoded = decode_wide(&frame, raw.len(), metadata.len()).unwrap();
		assert_eq!(decoded.format, format);
		assert_eq!(decoded.little_endian_samples, raw);
		assert_eq!(decoded.metadata, metadata);
		assert_eq!(decode_wide(&frame, raw.len() - 1, metadata.len()), Err(Error::Limit));
		let automatic = encode_wide(71, 17, format, &raw, metadata).unwrap();
		assert_eq!(automatic, frame);
	}

	#[test]
	fn float_payloads_and_unsigned_precision() {
		let fp = SampleFormat { channels: 4, bits: 32, kind: SampleKind::FloatBits };
		let raw = [0x7f80_0000u32, 0x7f80_0091, 0x8000_0000, 0xffc0_1234].map(u32::to_le_bytes).concat();
		let raw = raw.repeat(73 * 19);
		let meta = [0, 9, 0, 16, 0, 9, 0];
		let packed = encode_wide(73, 19, fp, &raw, &meta).unwrap();
		let decoded = decode_wide(&packed, raw.len(), meta.len()).unwrap();
		assert_eq!(decoded.little_endian_samples, raw);
		assert_eq!(decoded.metadata, meta);
		let uint = SampleFormat { channels: 1, bits: 10, kind: SampleKind::Unsigned };
		assert_eq!(encode_wide(1, 1, uint, &[0, 4], b""), Err(Error::Invalid));
		let raw: Vec<_> = (0..1024u16).flat_map(u16::to_le_bytes).collect();
		let packed = encode_wide(32, 32, uint, &raw, &meta).unwrap();
		assert_eq!(decode_wide(&packed, raw.len(), meta.len()).unwrap().little_endian_samples, raw);
	}
}

mod color_lift {
	use super::{Geometry, SampleFormat, SampleKind, decode_band, encode_band, read_sample};
	use crate::{Error, Result, byte, filled, reserved};

	pub(super) const TAG: u8 = 10;

	const ORDERS: [[usize; 3]; 6] = [[1, 0, 2], [1, 2, 0], [0, 1, 2], [0, 2, 1], [2, 0, 1], [2, 1, 0]];
	const GAINS: [i16; 9] = [-128, -64, 0, 64, 128, 192, 256, 320, 384];

	#[derive(Clone, Copy)]
	struct Lift {
		order: [usize; 3],
		gain: i16,
	}

	impl Lift {
		fn new(id: u8) -> Result<Self> {
			let i = usize::from(id);
			let gain = *GAINS.get(i / ORDERS.len()).ok_or(Error::Invalid)?;
			Ok(Self { gain, order: ORDERS[i % ORDERS.len()] })
		}

		fn blend(self, a: u64, b: u64, mask: u64) -> u64 {
			let x = i128::from(a);
			let y = i128::from(b);
			(x + ((i128::from(self.gain) * (y - x) + 128) >> 8)).clamp(0, i128::from(mask)) as u64
		}

		fn apply(self, pixel: [u64; 3], mask: u64, sign: u64) -> [u64; 3] {
			let [a, b, c] = self.order.map(|index| pixel[index]);
			let blend = self.blend(a, b, mask);
			let d = b.wrapping_sub(a).wrapping_add(sign) & mask;
			let e = c.wrapping_sub(blend).wrapping_add(sign) & mask;
			[a, d, e]
		}

		fn inverse(self, [a, d, e]: [u64; 3], mask: u64, sign: u64) -> [u64; 3] {
			let b = a.wrapping_add(d).wrapping_sub(sign) & mask;
			let c = self.blend(a, b, mask).wrapping_add(e).wrapping_sub(sign) & mask;
			let mut pixel = [0; 3];
			for (index, sample) in self.order.into_iter().zip([a, b, c]) {
				pixel[index] = sample;
			}
			pixel
		}
	}

	fn color(pixel: &[u8], word: usize, format: SampleFormat) -> [u64; 3] {
		std::array::from_fn(|channel| format.order(read_sample(&pixel[channel * word..][..word])))
	}

	fn store(pixel: &mut [u8], word: usize, values: [u64; 3], format: SampleFormat) {
		for (channel, value) in values.into_iter().enumerate() {
			pixel[channel * word..][..word].copy_from_slice(&format.unorder(value).to_le_bytes()[..word]);
		}
	}

	fn sample_cost(error: u64, mask: u64) -> u64 {
		let magnitude = error.min(error.wrapping_neg() & mask);
		let width = 64 - magnitude.leading_zeros();
		let fine = (magnitude >> width.saturating_sub(3)) & 7;
		u64::from(width) * 8 + fine
	}

	pub(super) fn encode(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		if format.channels < 3 || raw.len() < 8192 || (format.kind == SampleKind::Unsigned && format.bits < 9) {
			return Ok(None);
		}
		let word = format.word_len()?;
		let stride = word * usize::from(format.channels);
		let width = g.stride / stride;
		let rows = raw.len() / g.stride;
		if width < 16 || rows < 8 {
			return Ok(None);
		}
		let mask = format.mask();
		let sign = format.sign();
		let cells = (width - 1) * (rows - 1);
		let samples = cells.min(512);
		let mut sample = reserved(samples)?;
		for i in 0..samples {
			let at = (i as u64 * cells as u64 / samples as u64) as usize;
			let x = 1 + at % (width - 1);
			let y = 1 + at / (width - 1);
			let pixel = y * width + x;
			sample.push(
				[pixel, pixel - 1, pixel - width, pixel - width - 1]
					.map(|index| color(&raw[index * stride..][..stride], word, format)),
			);
		}
		let mut best = (u64::MAX, 0);
		for id in 0..(ORDERS.len() * GAINS.len()) as u8 {
			let lift = Lift::new(id)?;
			let mut cost = 0;
			for chunk in &sample {
				let [current, west, north, corner] = chunk.map(|px| lift.apply(px, mask, sign));
				for c in 0..3 {
					let lo = west[c].min(north[c]);
					let hi = west[c].max(north[c]);
					let predicted = lo + hi.saturating_sub(corner[c]).min(hi - lo);
					cost += sample_cost(current[c].wrapping_sub(predicted) & mask, mask);
				}
			}
			best = best.min((cost, id));
		}
		let (_, id) = best;
		let mut transformed = filled(raw.len(), 0u8)?;
		let lift = Lift::new(id)?;
		for (src, dest) in raw.chunks_exact(stride).zip(transformed.chunks_exact_mut(stride)) {
			dest.copy_from_slice(src);
			let source = color(src, word, format);
			store(dest, word, lift.apply(source, mask, sign), format);
		}
		let packet = encode_band(&transformed, g, format)?;
		if packet.len() + 2 >= limit {
			return Ok(None);
		}
		let mut outer = reserved(packet.len() + 2)?;
		outer.extend_from_slice(&[TAG, id]);
		outer.extend_from_slice(&packet);
		Ok(Some(outer))
	}

	pub(super) fn decode(mut coded: &[u8], out: &mut [u8], g: &Geometry, format: SampleFormat) -> Result<()> {
		let lift = Lift::new(byte(&mut coded)?)?;
		if format.channels < 3 || coded.first().is_none_or(|&tag| tag == TAG) {
			return Err(Error::Invalid);
		}
		decode_band(coded, out, g, format, None)?;
		let word = format.word_len()?;
		let stride = word * usize::from(format.channels);
		for pixel in out.chunks_exact_mut(stride) {
			let ordered = color(pixel, word, format);
			store(pixel, word, lift.inverse(ordered, format.mask(), format.sign()), format);
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::{GAINS, Lift, ORDERS};

		#[test]
		fn every_color_lift_reverses_boundary_values() {
			for bits in [16, 32, 64] {
				let sign = 1u64 << (bits - 1);
				let mask = sign | (sign - 1);
				let values = [0, 1, sign - 1, sign, sign + 1, mask - 1, mask];
				for id in 0..(ORDERS.len() * GAINS.len()) as u8 {
					let lift = Lift::new(id).unwrap();
					for &a in &values {
						for &b in &values {
							for &c in &values {
								let source = [a, b, c];
								let encoded = lift.apply(source, mask, sign);
								assert_eq!(lift.inverse(encoded, mask, sign), source);
							}
						}
					}
				}
			}
		}
	}
}

mod cross {
	use super::{Geometry, Mode, SampleFormat, read_sample, walk_model};
	use crate::{Fits, Result};

	pub(super) const TAG: u8 = 11;

	#[derive(Clone, Copy, Default)]
	pub(super) struct Links(pub [i8; 3]);

	fn signed(value: u64, center: u64, format: SampleFormat) -> i64 {
		let difference = value.wrapping_sub(center) & format.mask();
		((difference ^ format.sign()).wrapping_sub(format.sign())) as i64
	}

	impl Links {
		pub(super) fn enabled(self) -> bool {
			self.0 != [0; 3]
		}

		pub(super) fn center(self, channel: usize, estimate: u64, errors: &[i64; 2], mask: u64) -> u64 {
			let [green, red] = errors.map(i128::from);
			let [first, second, third] = self.0.map(i128::from);
			let delta = match channel {
				1 => first * green,
				2 => second * green + third * red,
				_ => 0,
			};
			estimate.wrapping_add(((delta + 32) >> 6) as u64) & mask
		}

		pub(super) fn update(
			channel: usize,
			order: u64,
			estimate: u64,
			errors: &mut [i64; 2],
			format: SampleFormat,
		) {
			if channel < 2 {
				errors[channel] = signed(order, estimate, format);
			}
		}
	}

	pub(super) fn fit(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		mode: Mode,
		fits: Option<&Fits>,
	) -> Result<Links> {
		let word = format.word_len()?;
		let channels = usize::from(format.channels);
		let step = (raw.len() / (word * channels)).div_ceil(1024).max(1);
		let mut green = 0;
		let mut errors = [0i64; 2];
		let mut aa = 64.0;
		let mut bb = 64.0;
		let mut ab = 0.0;
		let mut ac = 0.0;
		let mut bc = 0.0;
		walk_model(format, g, raw.len() / g.stride, fits, |at, c, estimate, _| {
			let mut current = format.order(read_sample(&raw[mode.sample_range(at, c, word)]));
			if c == 0 {
				green = current;
			} else if mode.chroma(c) {
				current = current.wrapping_sub(green).wrapping_add(format.sign()) & format.mask();
			}
			if (at / channels).is_multiple_of(step) {
				if c < 2 {
					Links::update(c, current, estimate, &mut errors, format);
				} else if c == 2 {
					let a = errors[0] as f64;
					let b = errors[1] as f64;
					let value = signed(current, estimate, format) as f64;
					let importance = 1.0 / (64.0 + a.abs().max(b.abs()).max(value.abs()));
					let ga = a * importance;
					let gb = b * importance;
					aa += ga * a;
					bb += gb * b;
					ab += ga * b;
					ac += ga * value;
					bc += gb * value;
				}
			}
			Ok(current)
		})?;
		let det = aa * bb - ab * ab;
		let guess = [ab / aa, (bb * ac - ab * bc) / det, (aa * bc - ab * ac) / det];
		Ok(Links(guess.map(|v| if v.is_finite() { (v * 64.0).round().clamp(-96.0, 96.0) as i8 } else { 0 })))
	}
}

mod fit {
	use super::{Geometry, Mode, SampleFormat, read_sample};
	use crate::{Error, FIT_SCALE, Fits, Result, TAPS, filled, fit_weights, fit_weights_with_prior, take};

	pub(super) fn bytes(fits: &Fits, channels: u8) -> impl Iterator<Item = u8> {
		fits[..usize::from(channels)].iter().flatten().flatten().flat_map(|w| w.to_le_bytes())
	}

	pub(super) fn read(coded: &mut &[u8], channels: u8) -> Result<Fits> {
		let mut fits = [[[0; TAPS]; 3]; 4];
		for w in fits[..usize::from(channels)].iter_mut().flatten().flatten() {
			*w = i16::from_le_bytes(take(coded, 2)?.try_into().map_err(|_| Error::Invalid)?);
			if !(-640..=640).contains(w) {
				return Err(Error::Invalid);
			}
		}
		Ok(fits)
	}

	pub(super) fn ordered(raw: &[u8], at: usize, channel: usize, format: SampleFormat, mode: Mode) -> u16 {
		ordered_word(raw, at, channel, format, mode, 2) as u16
	}

	fn ordered_word(
		raw: &[u8],
		at: usize,
		channel: usize,
		format: SampleFormat,
		mode: Mode,
		word: usize,
	) -> u32 {
		let sample = format.order(read_sample(&raw[mode.sample_range(at, channel, word)]));
		if mode.chroma(channel) {
			let green = format.order(read_sample(&raw[mode.sample_range(at, 0, word)]));
			(sample.wrapping_sub(green).wrapping_add(format.sign()) & format.mask()) as u32
		} else {
			sample as u32
		}
	}

	fn group(horizontal: u32, vertical: u32) -> usize {
		if horizontal > 2 * vertical {
			1
		} else if vertical > 2 * horizontal {
			2
		} else {
			0
		}
	}

	fn features(taps: [u32; TAPS + 1]) -> [i64; TAPS] {
		let [w, n, nw, ne, nn, ww, nww] = taps.map(i64::from);
		[n - w, nw - w, ne - n, nn - n, ww - w, nww - nw]
	}

	pub(super) fn train(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		mode: Mode,
		prior: Option<&Fits>,
	) -> Fits {
		let channels = usize::from(format.channels);
		let width = g.width_samples / channels;
		let rows = raw.len() / g.stride;
		let columns = width - 3;
		let total = columns * (rows - 2);
		let count = total.min(2048);
		let step = g.width_samples;
		let word = g.stride / step;
		let mut matrices = [[[[0.0f64; TAPS + 1]; TAPS]; 3]; 4];
		for i in 0..count {
			let offset = i * total / count;
			let at = (2 + offset / columns) * step + (2 + offset % columns) * channels;
			for (c, groups) in matrices[..channels].iter_mut().enumerate() {
				let [actual, west, north, corner, near, older, west2, corner2] = [
					at,
					at - channels,
					at - step,
					at - step - channels,
					at - step + channels,
					at - 2 * step,
					at - 2 * channels,
					at - step - 2 * channels,
				]
				.map(|index| ordered_word(raw, index, c, format, mode, word));
				let horizontal = north.abs_diff(corner) / 2;
				let vertical = west.abs_diff(corner) / 2;
				let direction = group(horizontal, vertical);
				let group = &mut groups[direction];
				let weight = (64.0 + f64::from(horizontal.max(vertical))).recip();
				let features = features([west, north, corner, near, older, west2, corner2]).map(|x| x as f64);
				let target = if let Some(prior) = prior {
					let coeffs = prior[c][direction];
					let predicted = f64::from(west)
						+ features.iter().zip(coeffs).map(|(&v, w)| v * f64::from(w)).sum::<f64>()
							/ f64::from(FIT_SCALE);
					// any prediction in this range gets the high byte right
					let min = if actual < 256 { 0 } else { actual - 128 };
					let max = if actual >= 65280 { 65535 } else { actual + 127 };
					predicted.clamp(f64::from(min), f64::from(max))
				} else {
					f64::from(actual)
				};
				let response = target - f64::from(west);
				for (i, row) in group.iter_mut().enumerate() {
					let factor = weight * features[i];
					for j in i..TAPS {
						row[j] += factor * features[j];
					}
					row[TAPS] += factor * response;
				}
			}
		}
		for data in matrices.iter_mut().flatten() {
			for i in 1..TAPS {
				let (upper, row) = data.split_at_mut(i);
				for (value, previous) in row[0].iter_mut().zip(upper) {
					*value = previous[i];
				}
			}
		}
		if let Some(prior) = prior {
			std::array::from_fn(|c| {
				std::array::from_fn(|direction| {
					let prior = prior[c][direction].map(|w| f64::from(w) / f64::from(FIT_SCALE));
					fit_weights_with_prior(matrices[c][direction], prior)
				})
			})
		} else {
			matrices.map(|groups| groups.map(fit_weights))
		}
	}

	pub(super) fn walk(
		format: SampleFormat,
		g: &Geometry,
		rows: usize,
		fits: &Fits,
		mut restore: impl FnMut(usize, usize, u64, u64) -> Result<u64>,
	) -> Result<()> {
		let mask = format.mask() as i64;
		let channels = usize::from(format.channels);
		let zero = format.order(0) as u32;
		let mut previous = filled(g.width_samples, zero)?;
		let mut older = filled(g.width_samples, zero)?;
		for y in 0..rows {
			let mut west = [zero; 4];
			let mut corner = [zero; 4];
			let mut west2 = [zero; 4];
			let mut corner2 = [zero; 4];
			for x in (0..g.width_samples).step_by(channels) {
				for c in 0..channels {
					let col = x + c;
					let north = previous[col];
					let near = previous.get(col + channels).copied().unwrap_or(north);
					let horizontal = north.abs_diff(corner[c]) / 2;
					let vertical = west[c].abs_diff(corner[c]) / 2;
					let group = group(horizontal, vertical);
					let features =
						features([west[c], north, corner[c], near, older[col], west2[c], corner2[c]]);
					let delta = features
						.into_iter()
						.zip(fits[c][group])
						.map(|(value, weight)| value * i64::from(weight))
						.sum::<i64>();
					let estimate =
						(i64::from(west[c]) + ((delta + i64::from(FIT_SCALE) / 2) >> 8)).clamp(0, mask);
					let activity = u64::from(horizontal.max(vertical)) * 2;
					let actual = restore(y * g.width_samples + x, c, estimate as u64, activity)? as u32;
					corner2[c] = corner[c];
					corner[c] = north;
					west2[c] = west[c];
					west[c] = actual;
					older[col] = north;
					previous[col] = actual;
				}
			}
		}
		Ok(())
	}
}

mod sample_split {
	use super::{Geometry, SampleFormat, SampleKind, decode_band, encode_band, geometry, read_sample, walk};
	use crate::{
		Error, Result, byte, compact_child, decode_raster, encode_spatial, filled, reserved, take, word,
	};

	pub(super) const TAG: u8 = 31;

	pub(super) fn supported(format: SampleFormat) -> bool {
		format.bits == 16 || (format.kind == SampleKind::FloatBits && format.bits == 32)
	}

	fn parts_geometry(g: &Geometry, format: SampleFormat, bytes: usize) -> Result<(Geometry, SampleFormat)> {
		let width = g.width_samples / usize::from(format.channels);
		let height = bytes / g.stride;
		let part = SampleFormat { kind: SampleKind::Unsigned, bits: format.bits / 2, ..format };
		Ok((geometry(width as u32, height as u32, part, bytes / 2)?, part))
	}

	fn encode_part(raw: &[u8], g: &Geometry, format: SampleFormat) -> Result<Vec<u8>> {
		if format.bits != 8 || format.channels < 3 {
			return encode_band(raw, g, format);
		}
		let channels = usize::from(format.channels);
		let width = g.width_samples / channels;
		let height = raw.len() / g.stride;
		if channels == 4 {
			return encode_spatial(width as u32, height as u32, raw, 1, 0).map(compact_child);
		}
		let mut rgba = reserved(raw.len() / channels * 4)?;
		for pixel in raw.chunks_exact(3) {
			rgba.extend_from_slice(pixel);
			rgba.push(255);
		}
		encode_spatial(width as u32, height as u32, &rgba, 1, 0).map(compact_child)
	}

	fn decode_part(mut packet: &[u8], out: &mut [u8], g: &Geometry, format: SampleFormat) -> Result<()> {
		if format.bits != 8 || format.channels < 3 {
			return decode_band(packet, out, g, format, None);
		}
		let channels = usize::from(format.channels);
		let width = (g.width_samples / channels) as u32;
		let height = (out.len() / g.stride) as u32;
		let layout = word(&mut packet)?;
		if channels == 4 {
			return decode_raster::<false>(packet, out, width, height, layout, 1).map(|_| ());
		}
		let mut rgba = filled(out.len() / channels * 4, 0)?;
		decode_raster::<false>(packet, &mut rgba, width, height, layout, 1)?;
		for (dest, pixel) in out.chunks_exact_mut(3).zip(rgba.as_chunks::<4>().0) {
			dest.copy_from_slice(&pixel[..3]);
		}
		Ok(())
	}

	pub(super) fn encode(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		if !supported(format) || raw.len() < 32768 {
			return Ok(None);
		}
		let (part_geometry, part_format) = parts_geometry(g, format, raw.len())?;
		let shift = part_format.bits;
		let limb = usize::from(shift / 8);
		let word_bytes = 2 * limb;
		let mask = part_format.mask();
		let sign = part_format.sign();
		let mut high = reserved(raw.len() / 2)?;
		let mut low = reserved(raw.len() / 2)?;
		for sample in raw.chunks_exact(word_bytes) {
			let ordered = format.order(read_sample(sample));
			high.extend_from_slice(&(ordered >> shift).to_le_bytes()[..limb]);
			low.extend_from_slice(&ordered.to_le_bytes()[..limb]);
		}
		let high = encode_part(&high, &part_geometry, part_format)?;
		let Some(remaining) = limit.checked_sub(6 + high.len()) else {
			return Ok(None);
		};
		if remaining < 8 {
			return Ok(None);
		}
		let mut low_packet = encode_part(&low, &part_geometry, part_format)?;
		walk(format, g, raw.len() / g.stride, |pixel, c, prediction, _| {
			let i = (pixel + c) * word_bytes;
			let ordered = format.order(read_sample(&raw[i..i + word_bytes]));
			let base = ordered & !mask;
			let delta = ordered.wrapping_sub(prediction.clamp(base, base | mask)) ^ sign;
			let at = (pixel + c) * limb;
			low[at..at + limb].copy_from_slice(&delta.to_le_bytes()[..limb]);
			Ok(ordered)
		})?;
		let conditioned = encode_part(&low, &part_geometry, part_format)?;
		let predictive = conditioned.len() < low_packet.len();
		if predictive {
			low_packet = conditioned;
		}
		if low_packet.len() >= remaining {
			return Ok(None);
		}
		let length = u32::try_from(high.len()).map_err(|_| Error::Limit)?;
		let mut packet = reserved(6 + high.len() + low_packet.len())?;
		packet.extend_from_slice(&[TAG, u8::from(predictive)]);
		packet.extend_from_slice(&length.to_le_bytes());
		packet.extend_from_slice(&high);
		packet.extend_from_slice(&low_packet);
		Ok(Some(packet))
	}

	pub(super) fn decode(
		mut packet: &[u8],
		output: &mut [u8],
		g: &Geometry,
		format: SampleFormat,
	) -> Result<()> {
		let predictive = match byte(&mut packet)? {
			0 => false,
			1 => true,
			_ => return Err(Error::Invalid),
		};
		let length = word(&mut packet)? as usize;
		let upper_packet = take(&mut packet, length)?;
		let (part_geometry, part_format) = parts_geometry(g, format, output.len())?;
		let shift = part_format.bits;
		let limb = usize::from(shift / 8);
		let word_bytes = limb * 2;
		let mask = part_format.mask();
		let sign = part_format.sign();
		let mut upper = filled(output.len() / 2, 0u8)?;
		let mut lower = filled(output.len() / 2, 0u8)?;
		decode_part(upper_packet, &mut upper, &part_geometry, part_format)?;
		decode_part(packet, &mut lower, &part_geometry, part_format)?;
		if predictive {
			let rows = output.len() / g.stride;
			walk(format, g, rows, |pixel, c, prediction, _| {
				let i = (pixel + c) * limb;
				let base = read_sample(&upper[i..i + limb]) << shift;
				let delta = read_sample(&lower[i..i + limb]) ^ sign;
				let value = base | ((prediction.clamp(base, base | mask) + delta) & mask);
				let at = 2 * i;
				output[at..at + word_bytes].copy_from_slice(&format.unorder(value).to_le_bytes()[..word_bytes]);
				Ok(value)
			})
		} else {
			for ((destination, high), low) in
				output.chunks_exact_mut(word_bytes).zip(upper.chunks_exact(limb)).zip(lower.chunks_exact(limb))
			{
				let value = (read_sample(high) << shift) | read_sample(low);
				destination.copy_from_slice(&format.unorder(value).to_le_bytes()[..word_bytes]);
			}
			Ok(())
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn split_packet_preserves_integer_words() {
			for channels in 1..=4 {
				let (width, height) = (129, 133);
				let format = SampleFormat { kind: SampleKind::Unsigned, bits: 16, channels };
				let raw: Vec<_> = (0..width * height * usize::from(channels))
					.flat_map(|i| (i as u16).wrapping_mul(18191).to_le_bytes())
					.collect();
				let g = geometry(width as u32, height as u32, format, raw.len()).unwrap();
				let packet = encode(&raw, &g, format, usize::MAX).unwrap().unwrap();
				let mut decoded = vec![0; raw.len()];
				decode_band(&packet, &mut decoded, &g, format, None).unwrap();
				assert_eq!(decoded, raw);
			}
		}

		#[test]
		fn split_packet_preserves_float_words() {
			let (width, height) = (101, 83);
			let format = SampleFormat { kind: SampleKind::FloatBits, bits: 32, channels: 3 };
			let values = [0u32, 1, 0x8000_0000, 0x7f80_0000, 0x7fc0_1234, 0xff80_0000, 0xff90_0001];
			let raw: Vec<_> = (0..width * height * 3)
				.flat_map(|i| (values[i % values.len()] ^ (i as u32 & 65535)).to_le_bytes())
				.collect();
			let g = geometry(width as u32, height as u32, format, raw.len()).unwrap();
			let packet = encode(&raw, &g, format, usize::MAX).unwrap().unwrap();
			let mut restored = vec![0; raw.len()];
			decode_band(&packet, &mut restored, &g, format, None).unwrap();
			assert_eq!(restored, raw);
			assert!(decode_band(&packet[..packet.len() - 1], &mut restored, &g, format, None).is_err());
		}
	}
}

mod joint {
	use super::{Geometry, Mode, SampleFormat, activity_class, fit, fit::ordered, restore_sample, walk_model};
	use crate::{Error, EventEncoder, Fits, Histogram, Result, SYMBOLS, Symbols, TAPS, filled, reserved};

	const BOUNDS: [u32; 9] = [0, 1, 2, 4, 8, 32, 256, 4096, 65536];
	const FIRST: u8 = 22;
	const EXTENDED: u8 = 26;
	const PREFIX_CONTEXTS: usize = 8;
	const TAIL_CONTEXTS: usize = 3 * 8 + 3 * 2;

	#[derive(Clone, Copy)]
	#[repr(usize)]
	enum Heads {
		Joint,
		Pair,
		Sequential,
	}

	struct Neighbors {
		north: Vec<[i16; 3]>,
		west: [i16; 3],
	}

	impl Neighbors {
		fn new(width: usize) -> Result<Self> {
			Ok(Self { north: filled(width, [0; 3])?, west: [0; 3] })
		}

		fn guides(&self, pixel: usize, c: usize, activity: u64) -> (u64, bool) {
			let column = pixel % self.north.len();
			let west = if column == 0 { 0 } else { self.west[c] };
			let north = self.north[column][c];
			let spread = (activity + u64::from(west.unsigned_abs()) + u64::from(north.unsigned_abs()) + 1) / 3;
			(spread, i32::from(west) + i32::from(north) < 0)
		}

		fn update(&mut self, pixel: usize, c: usize, error: u16) {
			let column = pixel % self.north.len();
			self.north[column][c] = error as i16;
			self.west[c] = error as i16;
		}
	}

	impl Heads {
		const ALL: [Self; 3] = [Self::Joint, Self::Pair, Self::Sequential];

		fn contexts(self) -> usize {
			match self {
				Self::Joint => PREFIX_CONTEXTS,
				Self::Pair => PREFIX_CONTEXTS + 32,
				Self::Sequential => PREFIX_CONTEXTS + 64,
			}
		}

		fn follow(activity: usize, preceding: usize) -> usize {
			PREFIX_CONTEXTS + activity * 4 + preceding / 2
		}

		fn write(self, activity: usize, [a, b, c]: [usize; 3], mut push: impl FnMut(usize, u16)) {
			match self {
				Self::Joint => push(activity, (a | b << 3 | c << 6) as u16),
				Self::Pair => {
					push(activity, a as u16);
					push(Self::follow(activity, a), (b | c << 3) as u16);
				},
				Self::Sequential => {
					push(activity, a as u16);
					push(Self::follow(activity, a), b as u16);
					push(32 + Self::follow(activity, a.max(b)), c as u16);
				},
			}
		}

		fn read(self, activity: usize, symbols: &mut Symbols<'_>) -> Result<[usize; 3]> {
			let first = usize::from(symbols.next(activity)?);
			if matches!(self, Self::Joint) {
				return Ok([first & 7, first >> 3 & 7, first >> 6]);
			}
			if first >= 8 {
				return Err(Error::Invalid);
			}
			let second = usize::from(symbols.next(Self::follow(activity, first))?);
			if matches!(self, Self::Pair) && second < 64 {
				return Ok([first, second & 7, second >> 3]);
			}
			if !matches!(self, Self::Sequential) || second >= 8 {
				return Err(Error::Invalid);
			}
			let third = usize::from(symbols.next(32 + Self::follow(activity, first.max(second)))?);
			if third >= 8 {
				return Err(Error::Invalid);
			}
			Ok([first, second, third])
		}
	}

	fn class(symbol: u16) -> usize {
		BOUNDS.partition_point(|&bound| bound <= u32::from(symbol)) - 1
	}

	fn tail_context(channel: usize, class: usize) -> usize {
		channel * 8 + class
	}

	fn high_context(channel: usize, class: usize) -> usize {
		24 + channel * 2 + class - 6
	}

	fn push_tail(channel: usize, class: usize, folded: u16, mut push: impl FnMut(usize, u16)) {
		let start = BOUNDS[class];
		if BOUNDS[class + 1] == start + 1 {
			return;
		}
		let tail = folded - start as u16;
		if class >= 6 {
			push(high_context(channel, class), tail >> 8);
		}
		push(tail_context(channel, class), u16::from(tail as u8));
	}

	fn read_tail(heads: Heads, symbols: &mut Symbols<'_>, c: usize, class: usize) -> Result<u16> {
		let start = BOUNDS[class];
		let end = BOUNDS[class + 1];
		if end == start + 1 {
			return Ok(start as u16);
		}
		let high = if class >= 6 {
			u8::try_from(symbols.next(heads.contexts() + high_context(c, class))?)
				.map_err(|_| Error::Invalid)?
		} else {
			0
		};
		let low = u8::try_from(symbols.next(heads.contexts() + tail_context(c, class))?)
			.map_err(|_| Error::Invalid)?;
		let folded = start + (u32::from(low) | u32::from(high) << 8);
		if folded >= end {
			return Err(Error::Invalid);
		}
		Ok(folded as u16)
	}

	#[derive(Clone, Copy)]
	struct Residuals {
		words: [u16; 3],
		head: u16,
	}

	impl Residuals {
		fn classes(self) -> [usize; 3] {
			[self.head & 7, self.head >> 3 & 7, self.head >> 6 & 7].map(usize::from)
		}

		fn activity(self) -> usize {
			usize::from(self.head >> 9)
		}

		fn tails(self, classes: [usize; 3], mut push: impl FnMut(usize, u16)) {
			for (c, (code, class)) in self.words.into_iter().zip(classes).enumerate() {
				push_tail(c, class, code, &mut push);
			}
		}

		fn reverse_events(self, heads: Heads) -> impl Iterator<Item = u16> {
			let mut events = [0u16; 9];
			let mut len = 0;
			let mut push = |context: usize, code| {
				events[len] = ((context as u16) << 9) | code;
				len += 1;
			};
			let classes = self.classes();
			heads.write(self.activity(), classes, &mut push);
			self.tails(classes, |context, code| push(heads.contexts() + context, code));
			events.into_iter().take(len).rev()
		}
	}

	struct Samples {
		pixels: Vec<Residuals>,
		heads: [Vec<Histogram>; 3],
		tails: Vec<Histogram>,
		tail_events: usize,
	}

	impl Samples {
		fn new(pixels: usize) -> Result<Self> {
			Ok(Self {
				pixels: reserved(pixels)?,
				heads: [
					filled(Heads::Joint.contexts(), [0; SYMBOLS])?,
					filled(Heads::Pair.contexts(), [0; SYMBOLS])?,
					filled(Heads::Sequential.contexts(), [0; SYMBOLS])?,
				],
				tails: filled(TAIL_CONTEXTS, [0; SYMBOLS])?,
				tail_events: 0,
			})
		}

		fn push(&mut self, activity: usize, words: [u16; 3]) {
			let [a, b, c] = words.map(class);
			let head = (activity << 9 | a | b << 3 | c << 6) as u16;
			let sample = Residuals { words, head };
			for (heads, counts) in Heads::ALL.into_iter().zip(&mut self.heads) {
				heads.write(activity, [a, b, c], |ctx, code| counts[ctx][usize::from(code)] += 1);
			}
			sample.tails([a, b, c], |ctx, code| {
				self.tails[ctx][usize::from(code)] += 1;
				self.tail_events += 1;
			});
			self.pixels.push(sample);
		}
	}

	fn collect(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		mode: Mode,
		fits: Option<&Fits>,
	) -> Result<[Samples; 2]> {
		let mut samples = [Samples::new(raw.len() / 6)?, Samples::new(raw.len() / 6)?];
		let mut context = [0; 2];
		let mut words = [[0; 3]; 2];
		let mut neighbors = Neighbors::new(g.width_samples / 3)?;
		walk_model(format, g, raw.len() / g.stride, fits, |at, c, estimate, activity| {
			let value = ordered(raw, at, c, format, mode);
			let delta = value.wrapping_sub(estimate as u16);
			let pixel = at / 3;
			let (spread, reverse) = neighbors.guides(pixel, c, activity);
			neighbors.update(pixel, c, delta);
			let guided = if reverse { delta.wrapping_neg() } else { delta };
			for (residuals, signed) in words.iter_mut().zip([delta, guided]) {
				residuals[c] = (signed << 1) ^ 0u16.wrapping_sub(signed >> 15);
			}
			if c == 0 {
				context = [activity_class(activity), activity_class(spread)];
			}
			if c == 2 {
				for i in 0..2 {
					samples[i].push(context[i], words[i]);
				}
			}
			Ok(u64::from(value))
		})?;
		Ok(samples)
	}

	fn packet(
		samples: &Samples,
		tail_tables: &EventEncoder,
		mode: Mode,
		fits: Option<&Fits>,
		heads: Heads,
		feedback: bool,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let mut prefix = reserved(2 + 3 * 3 * TAPS * 2)?;
		let flags = u8::from(mode.has_color()) + 2 * u8::from(fits.is_some());
		match (heads, feedback) {
			(Heads::Joint, false) => prefix.push(FIRST + flags),
			(Heads::Pair, adaptive) => {
				prefix.extend_from_slice(&[EXTENDED + flags, if adaptive { 128 } else { 0 }])
			},
			(Heads::Sequential, adaptive) => {
				prefix.extend_from_slice(&[EXTENDED + flags, if adaptive { 129 } else { 1 }])
			},
			(Heads::Joint, true) => prefix.extend_from_slice(&[EXTENDED + flags, 130]),
		}
		if let Some(fits) = fits {
			prefix.extend(fit::bytes(fits, 3));
		}
		let head_events = heads as usize + 1;
		let count = samples.pixels.len() * head_events + samples.tail_events;
		let mut encoder = EventEncoder::new(&prefix, &samples.heads[heads as usize])?;
		encoder.append_tables(tail_tables)?;
		if encoder.lower_bound() >= limit {
			return Ok(None);
		}
		let reversed = samples.pixels.iter().rev().flat_map(|sample| sample.reverse_events(heads));
		let bytes = encoder.pack(count, reversed)?;
		Ok((bytes.len() < limit).then_some(bytes))
	}

	pub(super) fn encode(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		models: [&Fits; 2],
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let mut best = None::<Vec<u8>>;
		let modes = [Mode::Residual, Mode::Color].into_iter().zip(models);
		for (mode, fits) in modes.clone() {
			for fits in [None, Some(fits)] {
				let samples = collect(raw, g, format, mode, fits)?;
				let tables =
					[EventEncoder::new(&[], &samples[0].tails)?, EventEncoder::new(&[], &samples[1].tails)?];
				for heads in Heads::ALL {
					for (i, set) in samples.iter().enumerate() {
						let bound = best.as_ref().map_or(limit, Vec::len);
						if let Some(candidate) = packet(set, &tables[i], mode, fits, heads, i != 0, bound)? {
							best = Some(candidate);
						}
					}
				}
			}
		}
		for (mode, fits) in modes {
			let bound = best.as_ref().map_or(limit, Vec::len);
			if let Some(packet) = adaptive::encode_mode(raw, g, format, mode, fits, bound)? {
				best = Some(packet);
			}
		}
		Ok(best)
	}

	pub(super) fn decode(
		mut coded: &[u8],
		out: &mut [u8],
		g: &Geometry,
		format: SampleFormat,
		tag: u8,
	) -> Result<()> {
		let mode = Mode::from_color(tag & 1 != 0);
		let (heads, fitted, feedback) = if tag >= EXTENDED {
			let options = crate::byte(&mut coded)?;
			let heads = match options {
				0 | 128 => Heads::Pair,
				1 | 129 => Heads::Sequential,
				130 => Heads::Joint,
				_ => return Err(Error::Invalid),
			};
			(heads, tag >= EXTENDED + 2, options >= 128)
		} else {
			(Heads::Joint, tag >= FIRST + 2, false)
		};
		let fits = fitted.then(|| fit::read(&mut coded, 3)).transpose()?;
		let mut symbols = Symbols::open(coded, heads.contexts() + TAIL_CONTEXTS)?;
		let mut classes = [0; 3];
		let mut anchor = 0u16;
		let mut neighbors = feedback.then(|| Neighbors::new(g.width_samples / 3)).transpose()?;
		walk_model(format, g, out.len() / g.stride, fits.as_ref(), |at, c, estimate, activity| {
			let (activity, reverse) = if let Some(neighbors) = &neighbors {
				neighbors.guides(at / 3, c, activity)
			} else {
				(activity, false)
			};
			if c == 0 {
				classes = heads.read(activity_class(activity), &mut symbols)?;
			}
			let folded = read_tail(heads, &mut symbols, c, classes[c])?;
			let delta = (folded >> 1) ^ 0u16.wrapping_sub(folded & 1);
			let delta = if reverse { delta.wrapping_neg() } else { delta };
			if let Some(neighbors) = &mut neighbors {
				neighbors.update(at / 3, c, delta);
			}
			let value = (estimate as u16).wrapping_add(delta);
			restore_sample(out, format, mode, at, c, value, &mut anchor);
			Ok(u64::from(value))
		})?;
		symbols.finish()
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use crate::SampleKind;
		use crate::wide::geometry;

		#[test]
		fn joint_packets_restore_float_words_in_every_head_layout() {
			let width = 40;
			let height = 18;
			let format = SampleFormat { channels: 3, bits: 16, kind: SampleKind::FloatBits };
			let words = [0, 1, 32768, 31744, 64512, 31745, 65535, 15360, 48128, 1023, 32769];
			let raw: Vec<u8> = (0..width * height * 3)
				.flat_map(|x| {
					let word: u16 = words[(x as usize * 7 + (x / width) as usize) % words.len()];
					word.to_le_bytes()
				})
				.collect();
			let g = geometry(width, height, format, raw.len()).unwrap();
			let mut decoded = vec![0; raw.len()];
			for mode in [Mode::Residual, Mode::Color] {
				let fits = fit::train(&raw, &g, format, mode, None);
				let samples = collect(&raw, &g, format, mode, Some(&fits)).unwrap();
				for heads in Heads::ALL {
					for (i, set) in samples.iter().enumerate() {
						let tails = EventEncoder::new(&[], &set.tails).unwrap();
						let encoded =
							packet(set, &tails, mode, Some(&fits), heads, i != 0, usize::MAX).unwrap().unwrap();
						decode(&encoded[1..], &mut decoded, &g, format, encoded[0]).unwrap();
						assert_eq!(decoded, raw);
						assert!(
							packet(set, &tails, mode, Some(&fits), heads, i != 0, encoded.len())
								.unwrap()
								.is_none()
						);
						assert_eq!(
							packet(set, &tails, mode, Some(&fits), heads, i != 0, encoded.len() + 1)
								.unwrap()
								.unwrap(),
							encoded
						);
					}
				}
			}
		}
	}

	pub(super) mod adaptive {
		use super::{
			Geometry, Mode, Neighbors, SampleFormat, activity_class, fit, ordered, restore_sample, walk_model,
		};
		use crate::{Error, Fits, Result, TAPS, byte, filled, reserved};

		use crate::range::{Decoder, Encoder, adapt};

		pub(in crate::wide) const TAG: u8 = 33;
		const SLOTS: usize = 80;
		const CONTEXTS: usize = 8 * 4;

		struct Model {
			band: [[u16; SLOTS]; 3],
			local: Vec<[u16; SLOTS]>,
		}

		impl Model {
			fn new() -> Result<Self> {
				Ok(Self { band: [[2048; SLOTS]; 3], local: filled(3 * CONTEXTS, [2048; SLOTS])? })
			}

			fn sample(
				&mut self,
				original: i16,
				context: ResidualContext,
				mut transfer: impl FnMut(u16, bool) -> Result<bool>,
			) -> Result<i16> {
				let band = &mut self.band[context.channel];
				let local = &mut self.local[context.channel * CONTEXTS + context.context];
				let mut bit = |slot: usize, value: bool| -> Result<bool> {
					if slot == SLOTS {
						return transfer(2048, value);
					}
					let band = &mut band[slot];
					let fine = slot < 20;
					let prior = if fine { (3 * local[slot] + *band + 2) >> 2 } else { *band };
					let value = transfer(prior, value)?;
					adapt(band, value, 8);
					if fine {
						adapt(&mut local[slot], value, 6);
					}
					Ok(value)
				};
				let magnitude = original.unsigned_abs();
				let original_width = (u16::BITS - magnitude.leading_zeros()) as usize;
				let mut width = 0;
				while width < 16 && bit(width, width < original_width)? {
					width += 1;
				}
				if width == 0 {
					return Ok(0);
				}
				if width == 16 {
					return Ok(i16::MIN);
				}
				let mut result = 1u16 << (width - 1);
				for (rank, shift) in (0..width - 1).rev().enumerate() {
					let value = (magnitude >> shift) & 1 != 0;
					let set =
						if rank < 4 { bit(20 + (width - 1) * 4 + rank, value)? } else { bit(SLOTS, value)? };
					result |= u16::from(set) << shift;
				}
				let slot = 16 + usize::from(width >= 4) + 2 * usize::from(width >= 9);
				let sign = bit(slot, (original < 0) ^ context.reverse)? ^ context.reverse;
				Ok(if sign { -(result as i16) } else { result as i16 })
			}
		}

		struct ResidualContext {
			channel: usize,
			context: usize,
			reverse: bool,
		}

		fn context(neighbors: &Neighbors, pixel: usize, channel: usize, activity: u64) -> ResidualContext {
			let (spread, reverse) = neighbors.guides(pixel, channel, activity);
			let prior = if channel == 0 { 0 } else { neighbors.west[channel - 1].unsigned_abs() };
			let scale = usize::from(prior != 0) + usize::from(prior >= 8) + usize::from(prior >= 64);
			ResidualContext { channel, context: activity_class(spread) * 4 + scale, reverse }
		}

		pub(super) fn encode_mode(
			raw: &[u8],
			g: &Geometry,
			format: SampleFormat,
			mode: Mode,
			fits: &Fits,
			limit: usize,
		) -> Result<Option<Vec<u8>>> {
			let mut model = Model::new()?;
			let mut encoder = Encoder::new();
			let mut neighbors = Neighbors::new(g.width_samples / 3)?;
			walk_model(format, g, raw.len() / g.stride, Some(fits), |at, c, predict, activity| {
				let value = ordered(raw, at, c, format, mode);
				let delta = value.wrapping_sub(predict as u16);
				let ctx = context(&neighbors, at / 3, c, activity);
				model.sample(delta as i16, ctx, |p, b| encoder.bit(p, b))?;
				neighbors.update(at / 3, c, delta);
				Ok(u64::from(value))
			})?;
			let coded = encoder.finish()?;
			let size = 2 + 3 * 3 * TAPS * 2 + coded.len();
			if size >= limit {
				return Ok(None);
			}
			let mut output = reserved(size)?;
			output.extend_from_slice(&[TAG, u8::from(mode.has_color())]);
			output.extend(fit::bytes(fits, 3));
			output.extend_from_slice(&coded);
			Ok(Some(output))
		}

		pub(in crate::wide) fn decode(
			mut packet: &[u8],
			out: &mut [u8],
			g: &Geometry,
			format: SampleFormat,
		) -> Result<()> {
			let mode = match byte(&mut packet)? {
				0 => Mode::Residual,
				1 => Mode::Color,
				_ => return Err(Error::Invalid),
			};
			let fits = fit::read(&mut packet, 3)?;
			let mut model = Model::new()?;
			let mut decoder = Decoder::new(packet)?;
			let mut anchor = 0;
			let mut neighbors = Neighbors::new(g.width_samples / 3)?;
			walk_model(format, g, out.len() / g.stride, Some(&fits), |at, c, predict, activity| {
				let ctx = context(&neighbors, at / 3, c, activity);
				let delta = model.sample(0, ctx, |p, _| decoder.bit(p))? as u16;
				neighbors.update(at / 3, c, delta);
				let value = (predict as u16).wrapping_add(delta);
				restore_sample(out, format, mode, at, c, value, &mut anchor);
				Ok(u64::from(value))
			})?;
			decoder.finish()
		}

		#[cfg(test)]
		mod tests {
			use super::*;
			use crate::wide::{SampleKind, decode_band, geometry};

			#[test]
			fn adaptive_band_preserves_unsigned_and_half_bit_patterns() {
				let (width, height) = (64, 33);
				let raw: Vec<u8> = (0..width * height * 3)
					.flat_map(|i| ((i as u16).wrapping_mul(217) ^ (i as u16 >> 3)).to_le_bytes())
					.collect();
				for kind in [SampleKind::Unsigned, SampleKind::FloatBits] {
					let format = SampleFormat { kind, bits: 16, channels: 3 };
					let geometry = geometry(width as u32, height as u32, format, raw.len()).unwrap();
					for mode in [Mode::Residual, Mode::Color] {
						let fits = fit::train(&raw, &geometry, format, mode, None);
						let packet =
							encode_mode(&raw, &geometry, format, mode, &fits, usize::MAX).unwrap().unwrap();
						let mut restored = vec![0; raw.len()];
						decode_band(&packet, &mut restored, &geometry, format, None).unwrap();
						assert_eq!(restored, raw);
					}
				}
			}
		}
	}
}

mod lattice {
	use super::{Geometry, Mode, SampleFormat, fit, fit::ordered, walk_model};
	use crate::{
		Error, Fits, Result, SYMBOLS, Symbols, TAPS, crc, decode as decode_rgba, encode_spatial, filled,
		pack_events, reserved, take, word,
	};

	const CONTEXTS: usize = 8;

	pub(super) const FIRST_FITTED: u8 = 16;
	pub(super) const FIRST_PHASE: u8 = 18;
	pub(super) const FIRST_PHASE_ONLY: u8 = 20;

	fn high_guess<const LOW_BITS: u8>(prediction: u64, low: u16) -> u16 {
		let rounded = prediction as i32 + (1 << (LOW_BITS - 1)) - i32::from(low);
		let high_mask = u16::MAX >> LOW_BITS;
		((rounded.max(0) >> LOW_BITS) as u16).min(high_mask)
	}

	fn choose_context<const LOW_BITS: u8>(
		c: usize,
		activity: u64,
		phase: bool,
		prediction: u64,
		low: u16,
		high: u16,
	) -> (usize, bool) {
		let base = c * CONTEXTS + super::activity_class(activity);
		if !phase {
			return (base, false);
		}
		let remainder = prediction as i32 - i32::from(low) - (i32::from(high) << LOW_BITS);
		let near_boundary = remainder.unsigned_abs() >= 96;
		(base * 2 + usize::from(near_boundary), remainder < 0)
	}

	pub(super) fn encode<const LOW_BITS: u8>(
		raw: &[u8],
		g: &Geometry,
		format: SampleFormat,
		color: bool,
		fits: &Fits,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let rows = raw.len() / g.stride;
		let width = g.width_samples / 3;
		let pixels = width * rows;
		let mode = Mode::from_color(color);
		let low_mask = (1 << LOW_BITS) - 1;
		let high_mask = u16::MAX >> LOW_BITS;
		let mut lows = filled(pixels * 4, 255u8)?;
		for at in 0..pixels {
			for c in 0..3 {
				lows[4 * at + c] = (ordered(raw, 3 * at, c, format, mode) & low_mask) as u8;
			}
		}
		let low_frame = encode_spatial(width as u32, rows as u32, &lows, 1, crc(&lows))?;
		let overhead = low_frame.len().checked_add(5).ok_or(Error::Limit)?;
		if overhead >= limit {
			return Ok(None);
		}
		let length = u32::try_from(low_frame.len()).map_err(|_| Error::Limit)?;
		let mut best = None::<Vec<u8>>;
		let mut offer = |tag, phase, fits: Option<&Fits>| -> Result<()> {
			let mut counts = filled(3 * CONTEXTS * (1 + usize::from(phase)), [0; SYMBOLS])?;
			let mut events = reserved(pixels * 3)?;
			walk_model(format, g, rows, fits, |at, c, prediction, activity| {
				let sample = ordered(raw, at, c, format, mode);
				let low = sample & low_mask;
				let guess = high_guess::<LOW_BITS>(prediction, low);
				let (ctx, reverse) = choose_context::<LOW_BITS>(c, activity, phase, prediction, low, guess);
				let delta = (sample >> LOW_BITS).wrapping_sub(guess);
				let delta = (if reverse { delta.wrapping_neg() } else { delta }) & high_mask;
				let sign = 0u16.wrapping_sub(delta >> (15 - LOW_BITS));
				let fold = ((delta << 1) ^ sign) & high_mask;
				counts[ctx][usize::from(fold)] += 1;
				events.push(((ctx as u16) << 9) | fold);
				Ok(u64::from(sample))
			})?;
			let extra = fits.map_or(0, |_| 3 * 3 * TAPS * 2);
			let mut prefix = reserved(overhead + extra)?;
			prefix.push(tag + u8::from(color));
			prefix.extend_from_slice(&length.to_le_bytes());
			prefix.extend_from_slice(&low_frame);
			if let Some(fits) = fits {
				prefix.extend(fit::bytes(fits, 3));
			}
			let packet = pack_events(&prefix, &counts, &events)?;
			if packet.len() < best.as_ref().map_or(limit, Vec::len) {
				best = Some(packet);
			}
			Ok(())
		};
		offer(if LOW_BITS == 8 { 6 } else { 14 }, false, None)?;
		if LOW_BITS == 8 {
			let lattice_fits = fit::train(raw, g, format, mode, Some(fits));
			offer(FIRST_FITTED, false, Some(fits))?;
			offer(FIRST_PHASE, true, Some(fits))?;
			offer(FIRST_PHASE, true, Some(&lattice_fits))?;
			offer(FIRST_PHASE_ONLY, true, None)?;
		}
		Ok(best)
	}

	pub(super) fn decode<const LOW_BITS: u8>(
		mut coded: &[u8],
		out: &mut [u8],
		g: &Geometry,
		format: SampleFormat,
		tag: u8,
	) -> Result<()> {
		let rows = out.len() / g.stride;
		let width = g.width_samples / 3;
		let length = word(&mut coded)? as usize;
		let low_frame = take(&mut coded, length)?;
		let lows = decode_rgba(low_frame, width * rows, 1)?;
		if (lows.width as usize, lows.height as usize) != (width, rows) {
			return Err(Error::Invalid);
		}
		let mode = Mode::from_color(tag & 1 != 0);
		let phase = tag >= FIRST_PHASE;
		let fits =
			(FIRST_FITTED..FIRST_PHASE_ONLY).contains(&tag).then(|| fit::read(&mut coded, 3)).transpose()?;
		let high_mask = u16::MAX >> LOW_BITS;
		let mut anchor = 0;
		let mut symbols = Symbols::open(coded, 3 * CONTEXTS * (1 + usize::from(phase)))?;
		walk_model(format, g, rows, fits.as_ref(), |at, c, prediction, activity| {
			let low = u16::from(lows.rgba[4 * (at / 3) + c]);
			let guess = high_guess::<LOW_BITS>(prediction, low);
			let (ctx, reverse) = choose_context::<LOW_BITS>(c, activity, phase, prediction, low, guess);
			let fold = symbols.next(ctx)?;
			if low >= 1 << LOW_BITS || fold > high_mask {
				return Err(Error::Invalid);
			}
			let delta = (fold >> 1) ^ 0u16.wrapping_sub(fold & 1);
			let delta = if reverse { delta.wrapping_neg() } else { delta };
			let high = guess.wrapping_add(delta) & high_mask;
			let sample = (high << LOW_BITS) | low;
			super::restore_sample(out, format, mode, at, c, sample, &mut anchor);
			Ok(u64::from(sample))
		})?;
		symbols.finish()
	}
}

mod transfer {
	use super::Geometry;
	use crate::{
		Error, Histogram, Result, Symbols, crc, decode as decode_rgba, encode_spatial, filled, pack_events,
		reserved, take, word,
	};

	pub(super) const MODE: u8 = 8;
	pub(super) const FLAG: u8 = 128;
	const MIN_EXPONENT: i32 = -40;
	const MAX_EXPONENT: i32 = 8;
	const BINS: usize = 128;
	pub(super) const CURVE_BYTES: usize = 3 * ((MAX_EXPONENT - MIN_EXPONENT) as usize * BINS + 1);
	const BLEND: [[u32; 3]; 3] = [[657881, 345277, 45418], [72453, 964208, 11915], [17187, 92288, 939101]];
	const INVERSE: [[f64; 3]; 3] =
		[[1.660491, -0.587641, -0.072850], [-0.124550, 1.132900, -0.008349], [-0.018151, -0.100579, 1.118730]];
	const M1: f64 = 2610.0 / 16384.0;
	const M2: f64 = 2523.0 / 32.0;
	const C1: f64 = 3424.0 / 4096.0;
	const C2: f64 = 2413.0 / 128.0;
	const C3: f64 = 2392.0 / 128.0;
	const A: f64 = 0.17883277;
	const B: f64 = 1.0 - 4.0 * A;
	const C: f64 = 0.55991073;
	const ESCAPE: u16 = 511;
	const ROUNDING_NOISE_LIMIT: f64 = 0.75 / 12.0;

	#[derive(Clone, Copy)]
	enum Transfer {
		Pq,
		Hlg,
	}

	impl Transfer {
		fn parse(mut metadata: &[u8]) -> Option<Self> {
			while let Some((length, rest)) = metadata.split_first_chunk::<4>() {
				let size = u32::from_be_bytes(*length) as usize;
				let (tag, chunk) = rest.split_first_chunk::<4>()?;
				let (content, rest) = chunk.split_at_checked(size)?;
				metadata = rest.get(4..)?;
				if tag == b"cICP" {
					return match content {
						[9, 16, 0, 1] => Some(Self::Pq),
						[9, 18, 0, 1] => Some(Self::Hlg),
						_ => None,
					};
				}
			}
			None
		}

		fn linear(self, code: f64) -> f64 {
			match self {
				Self::Pq => {
					let p = code.powf(1.0 / M2);
					((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
				},
				Self::Hlg if code <= 0.5 => code * code / 3.0,
				Self::Hlg => (((code - C) / A).exp() + B) / 12.0,
			}
		}

		fn code(self, linear: f64) -> f64 {
			let v = linear.clamp(0.0, 1.0);
			match self {
				Self::Pq => {
					let p = v.powf(M1);
					((C1 + C2 * p) / (1.0 + C3 * p)).powf(M2)
				},
				Self::Hlg if v <= 1.0 / 12.0 => (3.0 * v).sqrt(),
				Self::Hlg => A * (12.0 * v - B).ln() + C,
			}
		}
	}

	pub(super) struct Model {
		gain: f64,
		linear: Vec<f64>,
		pub(super) curve: Vec<u8>,
	}

	fn words(pixel: &[u8; 6]) -> [u16; 3] {
		[
			u16::from_le_bytes([pixel[0], pixel[1]]),
			u16::from_le_bytes([pixel[2], pixel[3]]),
			u16::from_le_bytes([pixel[4], pixel[5]]),
		]
	}

	fn rgb(pixel: &[u8; 6], linear: &[f64]) -> [f64; 3] {
		let [r, g, b] = words(pixel).map(|v| linear[usize::from(v)]);
		INVERSE.map(|[a, d, c]| (r * a + g * d + b * c).max(0.0))
	}

	fn mantissa(rgb: [f64; 3], peak: f64, gain: f64) -> ([f64; 3], i32) {
		if peak == 0.0 {
			return ([0.0; 3], 0);
		}
		let exponent = ((peak * gain) / 255.5).log2().ceil() as i32;
		let scale = gain * 2.0f64.powi(-exponent);
		(rgb.map(|v| v * scale), exponent)
	}

	fn rounding_error(color: [f64; 3], maximum: f64, gain: f64) -> f64 {
		mantissa(color, maximum, gain).0.into_iter().map(|m| (m - m.round()).powi(2)).sum()
	}

	pub(super) fn fit(raw: &[u8], metadata: &[u8]) -> Result<Option<Model>> {
		let Some(transfer) = Transfer::parse(metadata) else {
			return Ok(None);
		};
		let mut linear = filled(65536, 0.0)?;
		for (i, value) in linear.iter_mut().enumerate() {
			*value = transfer.linear(i as f64 / 65535.0);
		}
		let pixels = raw.as_chunks::<6>().0;
		let stride = pixels.len().div_ceil(4096).max(1);
		let mut samples = reserved(pixels.len().div_ceil(stride))?;
		let mut peak = 0.0f64;
		for (i, pixel) in pixels.iter().enumerate() {
			let color = rgb(pixel, &linear);
			let maximum = color.into_iter().fold(0.0, f64::max);
			peak = peak.max(maximum);
			if i % stride == stride / 2 {
				samples.push((color, maximum));
			}
		}
		if peak == 0.0 || samples.len() < 2 {
			return Ok(None);
		}
		let training = samples.iter().step_by(2);
		let mut gain = 128.0 / peak;
		let mut best = f64::INFINITY;
		for phase in 128..256 {
			let trial = f64::from(phase) / peak;
			let error =
				training.clone().map(|&(color, maximum)| rounding_error(color, maximum, trial)).sum::<f64>();
			if error < best {
				best = error;
				gain = trial;
			}
		}
		for _ in 0..6 {
			let mut numerator = 0.0;
			let mut denominator = 0.0;
			for &(color, maximum) in training.clone() {
				let (m, _) = mantissa(color, maximum, gain);
				for v in m {
					let integer = v.round();
					let weight = 1.0 / (v - integer).abs().max(0.04);
					numerator += weight * v * integer;
					denominator += weight * v * v;
				}
			}
			if denominator == 0.0 || numerator == 0.0 {
				return Ok(None);
			}
			gain *= numerator / denominator;
		}
		let holdout_error = samples
			.iter()
			.skip(1)
			.step_by(2)
			.map(|&(color, maximum)| rounding_error(color, maximum, gain))
			.sum::<f64>();
		// uniform rounding noise gives us a mean squared error of 1/12
		if holdout_error >= (samples.len() / 2 * 3) as f64 * ROUNDING_NOISE_LIMIT {
			return Ok(None);
		}
		let mut curve = reserved(CURVE_BYTES)?;
		for index in 0..CURVE_BYTES / 3 {
			let exponent = MIN_EXPONENT + (index / BINS) as i32;
			let value = (1.0 + (index % BINS) as f64 / BINS as f64) * 2.0f64.powi(exponent) / gain;
			let code = (transfer.code(value).clamp(0.0, 1.0) * (65535.0 * 256.0)).round() as u32;
			curve.extend_from_slice(&code.to_le_bytes()[..3]);
		}
		Ok(Some(Model { gain, linear, curve }))
	}

	fn predict(curve: &[u8], pixel: &[u8; 4], channel: usize) -> u16 {
		let [r, g, b, exponent] = *pixel;
		let [a, d, c] = BLEND[channel];
		let mix = u32::from(r) * a + u32::from(g) * d + u32::from(b) * c;
		if mix == 0 {
			return 0;
		}
		let highest = mix.ilog2();
		let exponent = i32::from(exponent as i8) + highest as i32 - 20;
		if exponent >= MAX_EXPONENT {
			return 65535;
		}
		if exponent < MIN_EXPONENT {
			return 0;
		}
		let fraction = (((u64::from(mix) << 20) >> highest) as usize) & ((1 << 20) - 1);
		let index = (exponent - MIN_EXPONENT) as usize * BINS + (fraction >> 13);
		let t = (fraction & 8191) as u64;
		let knot = |n: usize| {
			let data = &curve[3 * n..][..3];
			u64::from(u32::from_le_bytes([data[0], data[1], data[2], 0]))
		};
		let result = (knot(index) * (8192 - t) + knot(index + 1) * t + (1 << 20)) >> 21;
		result.min(65535) as u16
	}

	pub(super) fn encode(model: &Model, raw: &[u8], g: &Geometry, limit: usize) -> Result<Option<Vec<u8>>> {
		let width = g.width_samples / 3;
		let height = raw.len() / g.stride;
		let source = raw.as_chunks::<6>().0;
		if source.len() > 1 << 18 {
			return Ok(None);
		}
		let mut packed = reserved(source.len() * 4)?;
		for pixel in source {
			let color = rgb(pixel, &model.linear);
			let peak = color.into_iter().fold(0.0, f64::max);
			let (m, exponent) = mantissa(color, peak, model.gain);
			let [r, g, b] = m.map(|v| v.round().clamp(0.0, 255.0) as u8);
			let Ok(exponent) = i8::try_from(exponent) else {
				return Ok(None);
			};
			packed.extend_from_slice(&[r, g, b, exponent as u8]);
		}
		let mantissas = encode_spatial(width as u32, height as u32, &packed, 1, crc(&packed))?;
		let overhead = mantissas.len().checked_add(5).ok_or(Error::Limit)?;
		if overhead >= limit {
			return Ok(None);
		}
		let mut counts = [[0; 512]; 5];
		let mut events = reserved(source.len() * 9)?;
		let mut emit = |context: usize, value: u16| {
			let histogram: &mut Histogram = &mut counts[context];
			histogram[usize::from(value)] += 1;
			events.push(((context as u16) << 9) | value);
		};
		for (original, packed) in source.iter().zip(packed.as_chunks::<4>().0) {
			for (channel, actual) in words(original).into_iter().enumerate() {
				let delta = actual.wrapping_sub(predict(&model.curve, packed, channel));
				let folded = (delta << 1) ^ if delta & 32768 != 0 { 65535 } else { 0 };
				if folded < ESCAPE {
					emit(channel, folded);
				} else {
					emit(channel, ESCAPE);
					let [low, high] = folded.to_le_bytes();
					emit(3, u16::from(low));
					emit(4, u16::from(high));
				}
			}
		}
		let mut prefix = reserved(overhead)?;
		prefix.push(MODE);
		let size = u32::try_from(mantissas.len()).map_err(|_| Error::Limit)?;
		prefix.extend_from_slice(&size.to_le_bytes());
		prefix.extend_from_slice(&mantissas);
		let band = pack_events(&prefix, &counts, &events)?;
		Ok((band.len() < limit).then_some(band))
	}

	pub(super) fn decode(mut band: &[u8], out: &mut [u8], g: &Geometry, curve: &[u8]) -> Result<()> {
		let width = g.width_samples / 3;
		let height = out.len() / g.stride;
		let size = word(&mut band)? as usize;
		let packed = decode_rgba(take(&mut band, size)?, width * height, 1)?;
		if (packed.width as usize, packed.height as usize) != (width, height) {
			return Err(Error::Invalid);
		}
		let mut decoder = Symbols::open(band, 5)?;
		for (dst, pixel) in out.as_chunks_mut::<6>().0.iter_mut().zip(packed.rgba.as_chunks::<4>().0) {
			for (channel, sample) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
				let symbol = decoder.next(channel)?;
				let folded = if symbol == ESCAPE {
					let low = u8::try_from(decoder.next(3)?).map_err(|_| Error::Invalid)?;
					let high = u8::try_from(decoder.next(4)?).map_err(|_| Error::Invalid)?;
					u16::from_le_bytes([low, high])
				} else {
					symbol
				};
				let delta = (folded >> 1) ^ if folded & 1 != 0 { 65535 } else { 0 };
				*sample = predict(curve, pixel, channel).wrapping_add(delta).to_le_bytes();
			}
		}
		decoder.finish()
	}
}

mod fast_band {
	use super::*;
	pub(super) fn supported(f: SampleFormat) -> bool {
		matches!(f.bits, 16 | 32) && matches!(f.channels, 3 | 4)
	}

	#[inline(always)]
	fn narrow<const B: usize>(x: i32) -> i32 {
		if B == 2 { x as i16 as i32 } else { x }
	}
	#[inline(always)]
	fn order<const B: usize>(x: i32, float: bool) -> i32 {
		if float {
			x ^ ((x >> 31) & (if B == 2 { 32767 } else { i32::MAX }))
		} else if B == 2 {
			x ^ -32768
		} else {
			x ^ i32::MIN
		}
	}
	#[inline(always)]
	fn read<const B: usize>(b: &[u8], float: bool) -> i32 {
		let x = if B == 2 {
			i16::from_le_bytes([b[0], b[1]]) as i32
		} else {
			i32::from_le_bytes([b[0], b[1], b[2], b[3]])
		};
		order::<B>(x, float)
	}
	#[inline(always)]
	fn pixel<const C: usize, const B: usize>(p: &[u8], float: bool) -> [i32; C] {
		std::array::from_fn(|i| read::<B>(&p[B * i..B * (i + 1)], float))
	}
	#[inline(always)]
	pub(super) fn pred(w: i32, n: i32, nw: i32) -> i32 {
		let lo = w.min(n);
		let hi = w.max(n);
		w.wrapping_add(n).wrapping_sub(nw.clamp(lo, hi))
	}

	fn decorrelate<const C: usize, const B: usize>(raw: &[u8], float: bool) -> bool {
		let count = raw.len() / (C * B);
		let mut plain = 0;
		let mut lifted = 0;
		for i in (1..count).step_by((count / 2048).max(1)) {
			let a = pixel::<C, B>(&raw[i * C * B..], float);
			let b = pixel::<C, B>(&raw[(i - 1) * C * B..], float);
			let green = a[1].wrapping_sub(b[1]);
			for j in [0, 2] {
				let diff = a[j].wrapping_sub(b[j]);
				plain += diff.unsigned_abs().leading_zeros();
				lifted += diff.wrapping_sub(green).unsigned_abs().leading_zeros();
			}
		}
		lifted > plain
	}

	#[derive(Clone, Copy)]
	struct State<const C: usize> {
		value: [i32; C],
		mag: [u8; C],
	}
	#[inline(always)]
	const fn magnitude(s: u8) -> u8 {
		s + (if s < 5 { s } else { 5 }) * 8
	}
	const TAILS: [(u32, u32, u32, u8); 256] = {
		let mut table = [(0, 0, 0, 0); 256];
		let mut s = 0u32;
		while s <= 192 {
			let n = s >> 4;
			table[s as usize] = (((16 + (s & 15)) << n) - 16, (1 << n) - 1, n, magnitude(s as u8));
			s += 1;
		}
		table
	};
	#[inline(always)]
	pub(super) fn window<const N: usize>(bytes: &[u8]) -> [u8; N] {
		if let Some(w) = bytes.first_chunk::<N>() {
			return *w;
		}
		let mut w = [0; N];
		w[..bytes.len()].copy_from_slice(bytes);
		w
	}

	#[inline(always)]
	fn context<const CFA: bool, const C: usize>(
		plan: u8,
		x: usize,
		y: usize,
		c: usize,
		west: &State<C>,
		north: &State<C>,
	) -> usize {
		let wm = west.mag[c] as usize;
		let nm = north.mag[c] as usize;
		if CFA && c != 1 {
			let anchor = ((plan >> c) & 3) == ((x & 1) + 2 * (y & 1)) as u8;
			c * 16 + 8 * (anchor as usize) + ((wm + nm) >> 6)
		} else if C == 3 {
			16 * c + ((wm + nm) >> 5)
		} else {
			let edge = 32 - west.value[c].abs_diff(north.value[c]).leading_zeros() as usize;
			let score = (wm + nm + edge + 1) / 3;
			c * 16 + if score < 8 { score } else { (8 + (score - 8) / 3).min(15) }
		}
	}

	#[inline]
	fn compress<const CFA: bool, const C: usize, const B: usize>(
		plan: u8,
		raw: &[u8],
		g: &Geometry,
		float: bool,
	) -> Result<Vec<u8>> {
		let color = if float { plan != 0 } else { !CFA && decorrelate::<C, B>(raw, float) };
		let mask = -(color as i32);
		let mut counts = filled(C * 16, [0; SYMBOLS])?;
		let mut events = reserved(raw.len() / B)?;
		let mut extra = reserved::<u8>(raw.len() + 8)?;
		let mut bits = 0u64;
		let mut nbits = 0u32;
		let zero = State { value: [0; C], mag: [0; C] };
		let mut prior = filled(g.width_samples / C, zero)?;
		for (y, row) in raw.chunks_exact(g.stride).enumerate() {
			let mut w = zero;
			let mut nw = [0; C];
			for (x, (buf, n)) in row.chunks_exact(C * B).zip(&mut prior).enumerate() {
				let mut v = pixel::<C, B>(buf, float);
				if float && plan == 2 {
					v.swap(1, 0);
				}
				if float && plan == 3 {
					v.swap(1, 2);
				}
				let green = v[1] & mask;
				v[0] = narrow::<B>(v[0].wrapping_sub(green));
				v[2] = narrow::<B>(v[2].wrapping_sub(green));
				for c in 0..C {
					let k = context::<CFA, C>(plan, x, y, c, &w, n);
					let d = narrow::<B>(v[c].wrapping_sub(if CFA && c != 1 {
						0
					} else {
						pred(w.value[c], n.value[c], nw[c])
					}));
					let z = ((d << 1) ^ (d >> 31)) as u32;
					let len = 32 - z.leading_zeros();
					let shift =
						if B == 2 && C == 3 { 27 - (z + 16).leading_zeros() } else { len.saturating_sub(5) };
					let symbol = if B == 2 && C == 3 {
						(shift << 4) + (((z + 16) >> shift) - 16)
					} else {
						(shift << 4) + (z >> shift)
					};
					counts[k][symbol as usize] += 1;
					events.push(((k as u16) << 9) | symbol as u16);
					bits |= (((if B == 2 && C == 3 { z + 16 } else { z }) & ((1 << shift) - 1)) as u64) << nbits;
					nbits += shift;
					if nbits >= 32 {
						extra.extend_from_slice(&(bits as u32).to_le_bytes());
						bits >>= 32;
						nbits -= 32;
					}
					w.mag[c] = if B == 2 && C == 3 {
						magnitude(symbol as u8)
					} else if C == 3 {
						(symbol >> 1) as u8
					} else {
						len as u8
					};
				}
				nw = n.value;
				w.value = v;
				*n = w;
			}
		}
		if nbits != 0 {
			extra.extend_from_slice(&(bits as u32).to_le_bytes());
		}
		let mut head = [0u8; 5];
		head[0] = if float && plan > 1 {
			124 + plan - 2
		} else if color {
			121
		} else {
			120
		};
		head[1..].copy_from_slice(&(extra.len() as u32).to_le_bytes());
		let mut ans = pack_events(&head, &counts, &events)?;
		if ans.len() + extra.len() > raw.len() {
			let mut packet = reserved(raw.len() + 1)?;
			packet.push(0);
			packet.extend_from_slice(raw);
			return Ok(packet);
		}
		ans.try_reserve_exact(extra.len()).map_err(|_| Error::Allocation)?;
		ans.extend_from_slice(&extra);
		Ok(ans)
	}
	#[inline]
	fn expand<const CFA: bool, const C: usize, const B: usize>(
		plan: u8,
		mut src: &[u8],
		out: &mut [u8],
		g: &Geometry,
		float: bool,
		color: bool,
	) -> Result<()> {
		let tail = word(&mut src)? as usize;
		if !tail.is_multiple_of(4) {
			return Err(Error::Invalid);
		}
		let split = src.len().checked_sub(tail).ok_or(Error::Invalid)?;
		let mut ans = if B == 2 && C == 3 {
			Symbols::open_wide_rgb(&src[..split], C * 16)?
		} else {
			Symbols::open(&src[..split], C * 16)?
		};
		let mut extra = &src[split..];
		let mut bits = 0u64;
		let mut nbits = 0u32;
		let mask = -(color as i32);
		let zero = State { value: [0; C], mag: [0; C] };
		let mut prior = filled(g.width_samples / C, zero)?;
		for (y, row) in out.chunks_exact_mut(g.stride).enumerate() {
			let mut w = zero;
			let mut nw = [0; C];
			for (x, (buf, n)) in row.chunks_exact_mut(C * B).zip(&mut prior).enumerate() {
				let keys: [usize; C] = std::array::from_fn(|c| context::<CFA, C>(plan, x, y, c, &w, n));
				let first = if C == 3 {
					ans.next_wide_rgb([keys[0], keys[1], keys[2]])?
				} else {
					ans.next_rgb([keys[0], keys[1], keys[2]])?
				};

				if C == 3 {
					let ds = if B == 2 {
						let [s0, s1, s2] = first.map(|s| TAILS[s as u8 as usize]);
						let [n0, n1, n2] = [s0.2, s1.2, s2.2];
						let win = u64::from_le_bytes(window(extra)) >> nbits;
						let total = nbits + n0 + n1 + n2;
						extra = extra.get((total >> 3) as usize..).ok_or(Error::Invalid)?;
						nbits = total & 7;
						let z0 = s0.0 + (win as u32 & s0.1);
						let z1 = s1.0 + ((win >> n0) as u32 & s1.1);
						let z2 = s2.0 + ((win >> (n0 + n1)) as u32 & s2.1);
						if (z0 | z1 | z2) > 65535 {
							return Err(Error::Invalid);
						}
						w.mag[0] = s0.3;
						w.mag[1] = s1.3;
						w.mag[2] = s2.3;
						[z0, z1, z2]
					} else {
						let [s0, s1, s2] = first.map(u32::from);
						let [n0, n1, n2] = [s0, s1, s2].map(|s| (s >> 4).saturating_sub(1));
						if n0.max(n1).max(n2) > 27 {
							return Err(Error::Invalid);
						}
						let win = u128::from_le_bytes(window(extra)) >> nbits;
						let total = nbits + n0 + n1 + n2;
						extra = extra.get((total >> 3) as usize..).ok_or(Error::Invalid)?;
						nbits = total & 7;
						let unfold =
							|s: u32, n: u32, v: u128| ((s - (n << 4)) << n) | ((v as u32) & ((1 << n) - 1));
						for (mag, symbol) in w.mag.iter_mut().zip(first) {
							*mag = (symbol >> 1) as u8;
						}
						[unfold(s0, n0, win), unfold(s1, n1, win >> n0), unfold(s2, n2, win >> (n0 + n1))]
					};
					for c in 0..3 {
						let z = ds[c];
						let d = ((z >> 1) as i32) ^ -((z & 1) as i32);
						let p = if CFA && c != 1 { 0 } else { pred(w.value[c], n.value[c], nw[c]) };
						w.value[c] = narrow::<B>(p.wrapping_add(d));
					}
				} else {
					for c in 0..C {
						let s = if c < 3 { first[c] } else { ans.next_dense(keys[c])? } as u32;
						let shift = (s >> 4).saturating_sub(1);
						if shift > 8 * B as u32 - 5 {
							return Err(Error::Invalid);
						}
						if nbits < shift {
							bits |= (word(&mut extra)? as u64) << nbits;
							nbits += 32;
						}
						let z = ((s - (shift << 4)) << shift) | (bits as u32 & ((1 << shift) - 1));
						bits >>= shift;
						nbits -= shift;
						let d = ((z >> 1) as i32) ^ -((z & 1) as i32);
						let p = if CFA && c != 1 { 0 } else { pred(w.value[c], n.value[c], nw[c]) };
						w.value[c] = narrow::<B>(p.wrapping_add(d));
						w.mag[c] = (32 - z.leading_zeros()) as u8;
					}
				}
				nw = n.value;
				*n = w;
				let mut q = w.value;
				let green = w.value[1] & mask;
				q[0] = q[0].wrapping_add(green);
				q[2] = q[2].wrapping_add(green);
				if float && plan == 2 {
					q.swap(1, 0);
				}
				if float && plan == 3 {
					q.swap(1, 2);
				}
				for c in 0..C {
					let x = q[c];
					buf[B * c..B * (c + 1)].copy_from_slice(&order::<B>(narrow::<B>(x), float).to_le_bytes()[..B]);
				}
			}
		}
		if C == 3 {
			if extra.len() > 4
				|| nbits as usize > extra.len() * 8
				|| extra.len() * 8 - nbits as usize >= 32
				|| extra.iter().enumerate().any(|(i, b)| *b >> if i == 0 { nbits } else { 0 } != 0)
			{
				return Err(Error::Invalid);
			}
		} else if bits != 0 || nbits >= 32 || !extra.is_empty() {
			return Err(Error::Invalid);
		}
		ans.finish()
	}

	fn float_plan<const C: usize, const B: usize>(src: &[u8], g: &Geometry) -> Result<Vec<u8>> {
		let mut best = compress::<false, C, B>(0, src, g, true)?;
		for plan in 1..=3 {
			let packet = compress::<false, C, B>(plan, src, g, true)?;
			if packet.len() < best.len() {
				best = packet
			}
		}
		Ok(best)
	}

	pub(super) fn upper_only(raw: &[u8]) -> bool {
		raw.as_chunks::<4>().0.iter().all(|p| p[..2] == [0; 2])
	}

	fn word_geometry(g: &Geometry) -> Geometry {
		Geometry {
			width_samples: g.width_samples,
			stride: g.stride / 2,
			bytes: g.bytes / 2,
			band_bytes: g.band_bytes / 2,
		}
	}

	fn split_words(src: &[u8], g: &Geometry) -> Result<Vec<u8>> {
		let low = !upper_only(src);
		let other = if low {
			let packet = float_plan::<3, 4>(src, g)?;
			if packet.len() <= src.len() / 2 {
				return Ok(packet);
			}
			Some(packet)
		} else {
			None
		};
		let mut upper = filled(src.len() / 2, 0)?;
		let words = src.as_chunks::<4>().0;
		for (dst, v) in upper.as_chunks_mut::<2>().0.iter_mut().zip(words) {
			*dst = [v[2], v[3]];
		}
		let mut packet = compress::<false, 3, 2>(0, &upper, &word_geometry(g), false)?;
		let tail = if low { upper.len() } else { 0 };
		if let Some(other) = other
			&& packet.len() + 1 + tail >= other.len()
		{
			return Ok(other);
		}
		packet.try_reserve_exact(1 + tail).map_err(|_| Error::Allocation)?;
		packet.insert(0, 128 + u8::from(low));
		if low {
			let i = packet.len();
			packet.resize(i + tail, 0);
			for (dst, v) in packet[i..].as_chunks_mut::<2>().0.iter_mut().zip(words) {
				*dst = [v[0], v[1]];
			}
		}
		Ok(packet)
	}

	pub(super) fn join_words(mut src: &[u8], out: &mut [u8], g: &Geometry, low: bool) -> Result<()> {
		let tag = byte(&mut src)?;
		let len = out.len() / 2;
		let n = src.len().checked_sub(if low { len } else { 0 }).ok_or(Error::Invalid)?;
		let (data, lo) = src.split_at(n);
		let mut tmp;
		let upper = match tag {
			0 if data.len() == len => data,
			120 | 121 => {
				tmp = filled(len, 0)?;
				expand::<false, 3, 2>(0, data, &mut tmp, &word_geometry(g), false, tag == 121)?;
				&tmp
			}
			_ => return Err(Error::Invalid),
		};
		let dst = out.as_chunks_mut::<4>().0;
		let words = upper.as_chunks::<2>().0;
		if low {
			for ((d, h), l) in dst.iter_mut().zip(words).zip(lo.as_chunks::<2>().0) {
				*d = [l[0], l[1], h[0], h[1]];
			}
		} else {
			for (d, h) in dst.iter_mut().zip(words) {
				*d = [0, 0, h[0], h[1]];
			}
		}
		Ok(())
	}

	pub(super) fn encode(src: &[u8], g: &Geometry, f: SampleFormat) -> Result<Vec<u8>> {
		if f.unsigned_rgb16()
			&& let Some(packet) = video(src, g)?
		{
			return Ok(packet);
		}
		let float = f.kind == SampleKind::FloatBits;
		if f.unsigned_rgb16()
			&& let Some(plan) = pattern(src, g)
			&& let Some(packet) = mosaic(src, g, plan)?
		{
			return Ok(packet);
		}
		if f.channels == 3 && f.bits == 16 && float {
			let packet = if regression::prefer(src, g) {
				regression::encode::<3>(src, g)?.ok_or(Error::Invalid)?
			} else {
				let best = guided_best(src, g)?;
				rank_encode(src, g, best.len().min(src.len() + 1))?.unwrap_or(best)
			};
			if packet.len() <= src.len() {
				return Ok(packet);
			}
			let mut raw = reserved(src.len() + 1)?;
			raw.push(0);
			raw.extend_from_slice(src);
			return Ok(raw);
		}
		if float
			&& f.channels == 4
			&& f.bits == 16
			&& let Some(p) = regression::encode::<4>(src, g)?
			&& p.len() <= src.len()
		{
			return Ok(p);
		}
		if float
			&& f.channels == 4
			&& f.bits == 16
			&& let Some(p) = cropped(src, g)?
		{
			return Ok(p);
		}
		if float {
			return match (f.channels, f.bits) {
				(4, 16) => float_plan::<4, 2>(src, g),
				(3, 32) => split_words(src, g),
				(4, 32) => float_plan::<4, 4>(src, g),
				_ => Err(Error::Invalid),
			};
		}
		match (f.channels, f.bits) {
			(3, 16) => compress::<false, 3, 2>(0, src, g, float),
			(4, 16) => compress::<false, 4, 2>(0, src, g, float),
			(3, 32) => compress::<false, 3, 4>(0, src, g, float),
			(4, 32) => compress::<false, 4, 4>(0, src, g, float),
			_ => Err(Error::Invalid),
		}
	}

	pub(super) fn decode(src: &[u8], out: &mut [u8], g: &Geometry, f: SampleFormat, tag: u8) -> Result<()> {
		let color = tag != 120;
		let plan = if tag >= 124 { tag - 122 } else { 0 };
		let float = f.kind == SampleKind::FloatBits;
		match (f.channels, f.bits) {
			(3, 16) => expand::<false, 3, 2>(plan, src, out, g, float, color),
			(4, 16) => expand::<false, 4, 2>(plan, src, out, g, float, color),
			(3, 32) => expand::<false, 3, 4>(plan, src, out, g, float, color),
			(4, 32) => expand::<false, 4, 4>(plan, src, out, g, float, color),
			_ => Err(Error::Invalid),
		}
	}

	// BT.2020, limited 10-bit to full 16-bit. Q26 inverse and Q24 forward.
	fn recover([r, g, b]: [u16; 3]) -> [i32; 3] {
		let [r, g, b] = [r, g, b].map(i64::from);
		let round = |x: i64| ((x + (1 << 25)) >> 26) as i32;
		[
			round(235652 * r + 608192 * g + 53194 * b),
			round(458759 * (b - g) - 128113 * (r - g)),
			round(458759 * (r - g) - 36897 * (b - g)),
		]
	}

	fn restore([y, u, v]: [i32; 3]) -> [u16; 3] {
		let l = 1255131108 * i64::from(y) + (1 << 23);
		let (u, v) = (i64::from(u), i64::from(v));
		[l + 1809503467 * v, l - 201925575 * u - 701115871 * v, l + 2308693763 * u]
			.map(|x| (x >> 24).clamp(0, 65535) as u16)
	}

	fn rgb(src: &[u8; 6]) -> [u16; 3] {
		let [a, b, c, d, e, f] = *src;
		[[a, b], [c, d], [e, f]].map(u16::from_le_bytes)
	}

	fn video(raw: &[u8], g: &Geometry) -> Result<Option<Vec<u8>>> {
		let pixels = raw.as_chunks::<6>().0;
		if pixels.len() < 256 || raw.len() / 2 > 1 << 20 {
			return Ok(None);
		}
		let mut total = 0;
		let mut errors = 0;
		for p in pixels.iter().step_by(pixels.len().div_ceil(1024)) {
			let c = rgb(p);
			if c == [0; 3] || c == [65535; 3] {
				continue;
			}
			total += 1;
			errors += usize::from(restore(recover(c)) != c);
		}
		if total < 32 || errors * 10 > total {
			return Ok(None);
		}
		let mut values = reserved(raw.len())?;
		// 20 bits for the sample index and 12 for the signed correction.
		let mut patches = reserved(raw.len() / 16 + 4)?;
		for (i, p) in pixels.iter().enumerate() {
			let c = rgb(p);
			let yuv = recover(c);
			let d = restore(yuv);
			for k in 0..3 {
				values.extend_from_slice(&((yuv[k] + 32768) as u16).to_le_bytes());
				if c[k] != d[k] {
					let delta = i32::from(c[k]) - i32::from(d[k]);
					if !(-2048..2048).contains(&delta) || patches.len() >= raw.len() / 16 {
						return Ok(None);
					}
					let entry = ((delta as u32) << 20) | ((3 * i + k) as u32);
					patches.extend_from_slice(&entry.to_le_bytes());
				}
			}
		}
		let payload = compress::<false, 3, 2>(0, &values, g, false)?;
		if payload[0] == 0 || payload.len() + 5 + patches.len() > raw.len() {
			return Ok(None);
		}
		let mut coded = reserved(5 + payload.len() + patches.len())?;
		coded.push(122);
		coded.extend_from_slice(&(payload.len() as u32).to_le_bytes());
		coded.extend_from_slice(&payload);
		coded.extend_from_slice(&patches);
		Ok(Some(coded))
	}

	pub(super) fn decode_video(mut src: &[u8], out: &mut [u8], g: &Geometry) -> Result<()> {
		let n = word(&mut src)? as usize;
		let mut payload = take(&mut src, n)?;
		let tag = byte(&mut payload)?;
		if !matches!(tag, 120 | 121) || !src.len().is_multiple_of(4) || out.len() / 2 > 1 << 20 {
			return Err(Error::Invalid);
		}
		expand::<false, 3, 2>(0, payload, out, g, false, tag == 121)?;
		for p in out.as_chunks_mut::<6>().0 {
			let samples = restore(rgb(p).map(|v| i32::from(v) - 32768));
			for (dst, x) in p.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
				*dst = x.to_le_bytes();
			}
		}
		let mut start = 0;
		let samples = out.as_chunks_mut::<2>().0;
		for &bytes in src.as_chunks::<4>().0 {
			let entry = u32::from_le_bytes(bytes);
			let index = (entry & 0xfffff) as usize;
			let delta = (entry as i32) >> 20;
			if index < start || delta == 0 {
				return Err(Error::Invalid);
			}
			let dst = samples.get_mut(index).ok_or(Error::Invalid)?;
			*dst = u16::try_from(i32::from(u16::from_le_bytes(*dst)) + delta)
				.map_err(|_| Error::Invalid)?
				.to_le_bytes();
			start = index + 1;
		}
		Ok(())
	}

	// The three lanes hold green at x, red at x-1 and blue at x-2.
	#[inline(always)]
	fn guided_pass(
		g: &Geometry,
		rows: usize,
		mut visit: impl FnMut(usize, usize, [usize; 3], [i32; 3], i32, i32, i32) -> Result<State<3>>,
	) -> Result<()> {
		let zero = State { value: [0; 3], mag: [0; 3] };
		let width = g.width_samples / 3;
		let mut prior = filled(width + 2, zero)?;
		for y in 0..rows {
			let mut w = zero;
			let mut nw = zero;
			let mut switch = 0u8;
			let mut switch2 = 0u8;
			let mut green = 0;
			for (x, n) in prior.iter_mut().enumerate() {
				let mut pv = std::array::from_fn(|c| pred(w.value[c], n.value[c], nw.value[c]));
				let activity = |c: usize| w.mag[c] as usize + n.mag[c] as usize;
				let edge = 32 - w.value[0].abs_diff(n.value[0]).leading_zeros() as usize;
				let mut keys = [((activity(0) + 16 * edge) / 48).min(15), 0, 0];
				for (c, m) in [(1, switch), (2, switch2)] {
					keys[c] = 16
						+ 32 * (c - 1) + 16 * usize::from(m >= 2)
						+ ((activity(c) + 2 * w.mag[c - 1] as usize) >> 6);
					pv[c] = match m {
						0 => w.value[c],
						1 => n.value[c],
						2 => nw.value[c],
						_ => pv[c],
					};
				}
				if x == 0 || x > width {
					keys[1] = 80;
					pv[1] = 0;
				}
				if x < 2 {
					keys[2] = 80;
					pv[2] = 0;
				}
				if x >= width {
					keys[0] = 80;
					pv[0] = 0;
				}
				let cur = visit(y * width, x, keys, pv, w.value[0], green, w.value[1])?;
				switch2 = switch;
				switch = if cur.value[0] == w.value[0] {
					0
				} else if cur.value[0] == n.value[0] {
					1
				} else if cur.value[0] == nw.value[0] {
					2
				} else {
					3
				};
				green = w.value[0];
				nw = *n;
				w = cur;
				*n = cur;
			}
		}
		Ok(())
	}

	fn guided(raw: &[u8], g: &Geometry, color: bool) -> Result<Vec<u8>> {
		let mut counts = filled(81, [0; SYMBOLS])?;
		let rows = raw.len() / g.stride;
		let mut events = reserved(raw.len() / 2 + 6 * rows)?;
		let mut extra = reserved::<u8>(raw.len() + 4)?;
		let mut bits = 0u64;
		let mut used = 0;
		let pixels = raw.as_chunks::<6>().0;
		let width = g.width_samples / 3;
		guided_pass(g, rows, |start, x, keys, pv, g1, g2, _| {
			let get =
				|x: usize, c: usize| i16::from_le_bytes([pixels[start + x][c], pixels[start + x][c + 1]]) as i32;
			let vals = [
				if x < width { get(x, 2) } else { 0 },
				if x > 0 && x <= width { narrow::<2>(get(x - 1, 0) - if color { g1 } else { 0 }) } else { 0 },
				if x >= 2 { narrow::<2>(get(x - 2, 4) - if color { g2 } else { 0 }) } else { 0 },
			];
			let mut mag = [0u8; 3];
			for c in 0..3 {
				let d = narrow::<2>(vals[c] - pv[c]);
				let z = ((d << 1) ^ (d >> 31)) as u32 + 16;
				let n = 27 - z.leading_zeros();
				let s = (n << 4) + (z >> n) - 16;
				let k = keys[c];
				counts[k][s as usize] += 1;
				events.push(((k as u16) << 9) | s as u16);
				bits |= u64::from(z & ((1 << n) - 1)) << used;
				used += n;
				if used >= 32 {
					extra.extend_from_slice(&(bits as u32).to_le_bytes());
					bits >>= 32;
					used -= 32;
				}
				mag[c] = magnitude(s as u8);
			}
			Ok(State { value: vals, mag })
		})?;
		if used != 0 {
			extra.extend_from_slice(&(bits as u32).to_le_bytes());
		}
		let mut prefix = [0u8; 5];
		prefix[0] = 147 + u8::from(color);
		prefix[1..].copy_from_slice(&u32::try_from(extra.len()).map_err(|_| Error::Limit)?.to_le_bytes());
		let mut packet = pack_events(&prefix, &counts, &events)?;
		packet.try_reserve_exact(extra.len()).map_err(|_| Error::Allocation)?;
		packet.extend_from_slice(&extra);
		Ok(packet)
	}

	pub(super) fn unguided(mut src: &[u8], out: &mut [u8], g: &Geometry, color: bool) -> Result<()> {
		let tail = word(&mut src)? as usize;
		if !tail.is_multiple_of(4) {
			return Err(Error::Invalid);
		}
		let n = src.len().checked_sub(tail).ok_or(Error::Invalid)?;
		let mut ans = Symbols::open_wide_rgb(&src[..n], 81)?;
		let mut extra = &src[n..];
		let mut used = 0;
		let rows = out.len() / g.stride;
		let pixels = out.as_chunks_mut::<6>().0;
		guided_pass(g, rows, |start, x, keys, pv, _, g2, r1| {
			let [a, b, c] = ans.next_wide_rgb(keys)?.map(|s| TAILS[s as u8 as usize]);
			let win = u64::from_le_bytes(window(extra)) >> used;
			let total = used + a.2 + b.2 + c.2;
			extra = extra.get((total >> 3) as usize..).ok_or(Error::Invalid)?;
			used = total & 7;
			let z0 = a.0 + (win as u32 & a.1);
			let z1 = b.0 + ((win >> a.2) as u32 & b.1);
			let z2 = c.0 + ((win >> (a.2 + b.2)) as u32 & c.1);
			if (z0 | z1 | z2) > 65535 {
				return Err(Error::Invalid);
			}
			let ds = [z0, z1, z2].map(|z| ((z >> 1) as i32) ^ -((z & 1) as i32));
			let v = std::array::from_fn(|i| narrow::<2>(pv[i] + ds[i]));
			if x >= 2 {
				let delta = if color { g2 } else { 0 };
				let dst = &mut pixels[start + x - 2];
				for (o, val) in dst.as_chunks_mut::<2>().0.iter_mut().zip([r1 + delta, g2, v[2] + delta]) {
					*o = (val as u16).to_le_bytes();
				}
			}
			Ok(State { value: v, mag: [a.3, b.3, c.3] })
		})?;
		if extra.len() > 4
			|| used as usize > extra.len() * 8
			|| extra.len() * 8 - used as usize >= 32
			|| extra.iter().enumerate().any(|(i, b)| *b >> if i == 0 { used } else { 0 } != 0)
		{
			return Err(Error::Invalid);
		}
		ans.finish()
	}
	fn guided_best(raw: &[u8], g: &Geometry) -> Result<Vec<u8>> {
		let a = guided(raw, g, false)?;
		let b = guided(raw, g, true)?;
		Ok(if a.len() < b.len() { a } else { b })
	}

	pub(super) const RANKED: u8 = 149;
	fn strip(n: usize) -> usize {
		(6144 / n.max(1)).clamp(16, 2048) * 3
	}
	// Code ordered ranks within a strip when they save more than the palette costs.
	fn rank_encode(raw: &[u8], g: &Geometry, limit: usize) -> Result<Option<Vec<u8>>> {
		let samples = raw.as_chunks::<2>().0;
		let stride = g.width_samples;
		let rows = samples.len() / stride;
		if samples.len() < 8192 || rows < 8 {
			return Ok(None);
		}
		let width = strip(rows);
		let mut support = [0u64; 1024];
		let mut lookup = filled(65536, [0u8; 2])?;
		let mut indices = filled(raw.len(), 0u8)?;
		let mut header = reserved(limit.checked_add(10).ok_or(Error::Limit)?)?;
		header.extend_from_slice(&[RANKED, 0, 0, 0, 0]);
		for left in (0..stride).step_by(width) {
			let right = (left + width).min(stride);
			let mut low = 1024;
			let mut high = 0;
			for row in samples.chunks_exact(stride) {
				for &val in &row[left..right] {
					let x = usize::from(u16::from_le_bytes(val));
					let key = x >> 6;
					low = low.min(key);
					high = high.max(key);
					support[key] |= 1u64 << (x & 63);
				}
			}
			let mut count = 0u32;
			let mut prev = 0u32;
			let marker = header.len();
			header.extend_from_slice(&[0; 2]);
			let (mut bits, mut used) = (0u64, 0u32);
			for (index, bits_set) in support[low..=high].iter_mut().enumerate() {
				let i = low + index;
				let mut set = std::mem::take(bits_set);
				while set != 0 {
					let x = i as u32 * 64 + set.trailing_zeros();
					set &= set - 1;
					lookup[x as usize] = (count as u16).to_le_bytes();
					count += 1;
					let diff = x + 1 - prev;
					prev = x + 1;
					let n = diff.ilog2();
					bits |= u64::from(1 | ((diff ^ (1 << n)) << 1)) << (n + used);
					used += 2 * n + 1;
					if used >= 32 {
						header.extend_from_slice(&(bits as u32).to_le_bytes());
						bits >>= 32;
						used -= 32;
						if header.len() >= limit {
							return Ok(None);
						}
					}
				}
			}
			header[marker..marker + 2].copy_from_slice(&((count - 1) as u16).to_le_bytes());
			if used > 0 {
				header.extend_from_slice(&(bits as u32).to_le_bytes());
			}
			if header.len() >= limit {
				return Ok(None);
			}
			for (src, dst) in
				samples.chunks_exact(stride).zip(indices.as_chunks_mut::<2>().0.chunks_exact_mut(stride))
			{
				for (v, out) in src[left..right].iter().zip(&mut dst[left..right]) {
					*out = lookup[u16::from_le_bytes(*v) as usize];
				}
			}
		}
		let packet = guided_best(&indices, g)?;
		if header.len() + packet.len() >= limit {
			return Ok(None);
		}
		let len = (header.len() - 5) as u32;
		header[1..5].copy_from_slice(&len.to_le_bytes());
		header.extend_from_slice(&packet);
		Ok(Some(header))
	}

	pub(super) fn rank_decode(mut src: &[u8], out: &mut [u8], g: &Geometry) -> Result<()> {
		let n = word(&mut src)? as usize;
		let mut palette = take(&mut src, n)?;
		let tag = byte(&mut src)?;
		if !matches!(tag, 147 | 148) {
			return Err(Error::Invalid);
		}
		unguided(src, out, g, tag == 148)?;
		let samples = out.as_chunks_mut::<2>().0;
		let stride = g.width_samples;
		let width = strip(samples.len() / stride);
		let mut table = filled(65536, [0u8; 2])?;
		for left in (0..stride).step_by(width) {
			let right = (left + width).min(stride);
			let count = u16::from_le_bytes([byte(&mut palette)?, byte(&mut palette)?]) as usize + 1;
			let active = &mut table[..count];
			let mut prev = 0u32;
			let (mut buf, mut used) = (0u64, 0u32);
			for value in active.iter_mut() {
				if buf == 0 && used < 17 {
					buf |= u64::from(word(&mut palette)?) << used;
					used += 32;
				}
				let n = buf.trailing_zeros();
				if n > 16 {
					return Err(Error::Invalid);
				}
				if used < 2 * n + 1 {
					buf |= u64::from(word(&mut palette)?) << used;
					used += 32;
				}
				let suffix = ((buf >> (n + 1)) as u32) & ((1 << n) - 1);
				prev += (1 << n) + suffix;
				*value = u16::try_from(prev - 1).map_err(|_| Error::Invalid)?.to_le_bytes();
				buf >>= 2 * n + 1;
				used -= 2 * n + 1;
			}
			if buf != 0 || used >= 32 {
				return Err(Error::Invalid);
			}
			for row in samples.chunks_exact_mut(stride) {
				for item in &mut row[left..right] {
					*item = *active.get(u16::from_le_bytes(*item) as usize).ok_or(Error::Invalid)?;
				}
			}
		}
		if !palette.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(())
	}

	// Look for a repeating 2x2 interpolation pattern in red and blue relative to green.
	fn pattern(src: &[u8], g: &Geometry) -> Option<u8> {
		let a = src.as_chunks::<6>().0;
		let w = g.stride / 6;
		let h = a.len() / w;
		if w < 12 || h < 12 {
			return None;
		}
		let mut scores = [[0i64; 4]; 2];
		let mut plain = 0i64;
		let mut chroma = 0i64;
		let len = (w / 2 - 1) * (h / 2 - 1);
		let step = len.div_ceil(512);
		for k in (0..len).step_by(step) {
			let i = (2 * (k / (w / 2 - 1)) + 1) * w + 2 * (k % (w / 2 - 1)) + 1;
			for dy in 0..2 {
				for dx in 0..2 {
					let p = i + dy * w + dx;
					let [c, l, r, t, b] = [p, p - 1, p + 1, p - w, p + w].map(|j| rgb(&a[j]).map(i32::from));
					let mut e = [0; 3];
					for j in 0..3 {
						e[j] = 4 * c[j] - l[j] - r[j] - t[j] - b[j];
					}
					for (lane, j) in [0, 2].into_iter().enumerate() {
						let rate = |m: i32| i64::from(32 - m.unsigned_abs().leading_zeros());
						let v = rate(e[j] - e[1]);
						scores[lane][3 - 2 * dy - dx] += v;
						chroma += v;
						plain += rate(e[j]);
					}
				}
			}
		}
		if chroma >= plain {
			return None;
		}
		let mut plan = 0;
		let mut spread = 0;
		for (i, s) in scores.into_iter().enumerate() {
			let phase = (0..4).max_by_key(|&k| s[k])?;
			plan |= (phase as u8) << (2 * i);
			spread += 4 * s[phase] - s.iter().sum::<i64>();
		}
		(spread > len.div_ceil(step) as i64 * 2).then_some(plan)
	}

	#[inline(always)]
	fn exchange<const BACK: bool>(pixels: &mut [[u8; 6]], stride: usize, code: u8) -> Result<()> {
		let h = pixels.len() / stride;
		let w = stride;
		for (lane, c) in [0, 4].into_iter().enumerate() {
			let phase = ((code >> (lane * 2)) & 3) as usize;
			let a = phase & 1;
			let b = phase >> 1;
			let get = |p: &[u8; 6]| u16::from_le_bytes([p[c], p[c + 1]]) as i32 - 32768;
			let apply = |p: &mut [u8; 6], guess: i32| {
				let value = if BACK { get(p) + guess } else { get(p) - guess };
				[p[c], p[c + 1]] = ((value + 32768) as u16).to_le_bytes();
			};
			for step in 0..3 {
				if step == (if BACK { 0 } else { 2 }) {
					let mut lastcol = filled(w, 0i32)?;
					for y in (b..h).step_by(2) {
						let row = &mut pixels[y * w..(y + 1) * w];
						let mut left = 0;
						let mut nw = 0;
						for x in (a..w).step_by(2) {
							let n = lastcol[x];
							let prior = get(&row[x]);
							apply(&mut row[x], pred(left, n, nw));
							left = if BACK { get(&row[x]) } else { prior };
							lastcol[x] = left;
							nw = n;
						}
					}
					continue;
				}
				if (!BACK && step == 0) || (BACK && step == 2) {
					for y in (1 - b..h).step_by(2) {
						let u = y.saturating_sub(1);
						let d = (y + 1).min(h - 1);
						let u = if u == y { d } else { u };
						let d = if d == y { u } else { d };
						for x in (1 - a..w).step_by(2) {
							let l = x.saturating_sub(1);
							let r = (x + 1).min(w - 1);
							let l = if l == x { r } else { l };
							let r = if r == x { l } else { r };
							let v = (get(&pixels[y * w + l])
								+ get(&pixels[y * w + r])
								+ get(&pixels[u * w + x])
								+ get(&pixels[d * w + x])
								+ 2) >> 2;
							apply(&mut pixels[y * w + x], v);
						}
					}
				} else {
					for y in (b..h).step_by(2) {
						let row = &mut pixels[y * w..(y + 1) * w];
						for x in (1 - a..w).step_by(2) {
							let l = x.saturating_sub(1);
							let r = (x + 1).min(w - 1);
							let l = if l == x { r } else { l };
							let r = if r == x { l } else { r };
							let v = (get(&row[l]) + get(&row[r]) + 1) >> 1;
							apply(&mut row[x], v);
						}
					}
					for y in (1 - b..h).step_by(2) {
						let u = y.saturating_sub(1);
						let d = (y + 1).min(h - 1);
						let u = if u == y { d } else { u };
						let d = if d == y { u } else { d };
						for x in (a..w).step_by(2) {
							let v = (get(&pixels[u * w + x]) + get(&pixels[d * w + x]) + 1) >> 1;
							apply(&mut pixels[y * w + x], v);
						}
					}
				}
			}
		}
		Ok(())
	}

	fn mosaic(src: &[u8], g: &Geometry, plan: u8) -> Result<Option<Vec<u8>>> {
		let mut scratch = reserved(src.len())?;
		scratch.extend_from_slice(src);
		let values = scratch.as_chunks_mut::<6>().0;
		for p in values.iter_mut() {
			let [r, g, b] = rgb(p);
			p[..2].copy_from_slice(&r.wrapping_sub(g).wrapping_add(32768).to_le_bytes());
			p[4..].copy_from_slice(&b.wrapping_sub(g).wrapping_add(32768).to_le_bytes());
		}
		exchange::<false>(values, g.stride / 6, plan)?;

		let mut packet = compress::<true, 3, 2>(plan, &scratch, g, false)?;
		if packet[0] == 0 {
			return Ok(None);
		}
		packet[0] = 130 + plan;
		Ok(Some(packet))
	}

	pub(super) fn unmosaic(src: &[u8], out: &mut [u8], g: &Geometry, plan: u8) -> Result<()> {
		if g.stride < 12 || out.len() / g.stride < 2 {
			return Err(Error::Invalid);
		}
		expand::<true, 3, 2>(plan, src, out, g, false, false)?;
		let values = out.as_chunks_mut::<6>().0;

		exchange::<true>(values, g.stride / 6, plan)?;
		for p in values.iter_mut() {
			let [r, g, b] = rgb(p);
			p[..2].copy_from_slice(&r.wrapping_add(g).wrapping_sub(32768).to_le_bytes());
			p[4..].copy_from_slice(&b.wrapping_add(g).wrapping_sub(32768).to_le_bytes());
		}
		Ok(())
	}

	fn bounds(raw: &[u8], g: &Geometry) -> Option<(usize, usize, usize, usize)> {
		let w = g.stride / 8;
		let mut left = w;
		let mut right = 0;
		let mut top = raw.len() / g.stride;
		let mut bottom = 0;
		for (y, row) in raw.chunks_exact(g.stride).enumerate() {
			let a = row.as_chunks::<8>().0;
			if let Some(start) = a.iter().position(|v| *v != [0; 8]) {
				left = left.min(start);
				right = right.max(1 + a.iter().rposition(|v| *v != [0; 8]).unwrap_or(start));
				top = top.min(y);
				bottom = y + 1;
			}
		}
		if bottom == 0 {
			return Some((0, 0, 0, 0));
		}
		if (bottom - top) * (right - left) * 8 >= raw.len() * 7 / 8 {
			return None;
		}
		Some((left, top, right - left, bottom - top))
	}

	fn cropped(raw: &[u8], g: &Geometry) -> Result<Option<Vec<u8>>> {
		let Some((x, y, w, h)) = bounds(raw, g) else { return Ok(None) };
		if w == 0 {
			return Ok(Some(vec![127]));
		}
		let mut data = reserved(w * h * 8)?;
		for row in raw.chunks_exact(g.stride).skip(y).take(h) {
			data.extend_from_slice(&row[x * 8..(x + w) * 8]);
		}
		let geo = Geometry { width_samples: w * 4, stride: w * 8, bytes: data.len(), band_bytes: data.len() };
		let body = float_plan::<4, 2>(&data, &geo)?;
		if body[0] == 0 {
			return Ok(None);
		}
		let mut packet = reserved(body.len() + 17)?;
		packet.push(126);
		for v in [x, y, w, h] {
			packet.extend_from_slice(&(v as u32).to_le_bytes())
		}
		packet.extend_from_slice(&body);
		Ok(Some(packet))
	}

	pub(super) fn uncrop(mut src: &[u8], out: &mut [u8], g: &Geometry, f: SampleFormat) -> Result<()> {
		let x = word(&mut src)? as usize;
		let y = word(&mut src)? as usize;
		let w = word(&mut src)? as usize;
		let h = word(&mut src)? as usize;
		let tag = byte(&mut src)?;
		if !matches!(tag, 120 | 121 | 124 | 125)
			|| w == 0 || h == 0
			|| x >= g.stride / 8
			|| w > g.stride / 8 - x
			|| y >= out.len() / g.stride
			|| h > out.len() / g.stride - y
		{
			return Err(Error::Invalid);
		}
		let geo = Geometry { width_samples: w * 4, stride: w * 8, bytes: w * h * 8, band_bytes: w * h * 8 };
		let mut tmp = filled(geo.bytes, 0u8)?;
		decode(src, &mut tmp, &geo, f, tag)?;
		out.fill(0);
		for (row, from) in out.chunks_exact_mut(g.stride).skip(y).zip(tmp.chunks_exact(geo.stride)) {
			row[x * 8..(x + w) * 8].copy_from_slice(from)
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		#[test]
		fn float_word_planes() {
			let f = SampleFormat { channels: 3, bits: 32, kind: SampleKind::FloatBits };
			let mut seed = 7u32;
			let mut src = vec![0; 257 * 31 * 12];
			let g = geometry(257, 31, f, src.len()).unwrap();
			for tag in [128, 129] {
				for p in src.as_chunks_mut::<4>().0 {
					seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
					let value = if tag == 128 { seed & 0xffff0000 } else { 0x3f800000 | (seed >> 16) };
					*p = value.to_le_bytes();
				}
				let packet = split_words(&src, &g).unwrap();
				assert_eq!(packet[0], tag);
				let mut out = vec![255; src.len()];
				decode_band(&packet, &mut out, &g, f, None).unwrap();
				assert_eq!(out, src);
				assert!(decode_band(&packet[..packet.len() - 1], &mut out, &g, f, None).is_err());
				let coded = encode_wide(257, 31, f, &src, b"profile").unwrap();
				let v = decode_wide(&coded, src.len(), 7).unwrap();
				assert_eq!(v.little_endian_samples, src);
				assert_eq!(v.metadata, b"profile");
			}
		}

		#[test]
		fn single_low_bit_with_constant_alpha() {
			let f = SampleFormat { channels: 4, bits: 32, kind: SampleKind::FloatBits };
			let mut src = [0x80000000u32, 0x7fc10000, 0x3f800000, 0x7fc12345]
				.into_iter()
				.flat_map(u32::to_le_bytes)
				.collect::<Vec<_>>()
				.repeat(67 * 17);
			let last = src.len() - 8;
			src[last] = 1;
			let coded = encode_wide(67, 17, f, &src, &[]).unwrap();
			assert_ne!(coded[20] & CONSTANT_ALPHA, 0);
			let v = decode_wide(&coded, src.len(), 0).unwrap();
			assert_eq!(v.little_endian_samples, src);
		}

		#[test]
		fn all_mosaic_phases() {
			for width in [12, 13] {
				for height in [12, 13] {
					let src: Vec<_> =
						(0..width * height).map(|i| [0, (i * 41) as u8, 127, 255, (i * 73) as u8, 255]).collect();
					for phase in 0..16 {
						let mut pixels = src.clone();
						exchange::<false>(&mut pixels, width, phase).unwrap();
						exchange::<true>(&mut pixels, width, phase).unwrap();
						assert_eq!(pixels, src);
					}
				}
			}
		}

		#[test]
		fn strip_palettes() {
			let f = SampleFormat { channels: 3, bits: 16, kind: SampleKind::FloatBits };
			let src: Vec<u8> =
				(0..193 * 64 * 3).flat_map(|i| [0u16, 1, 32767, 32768, 65535][i / 13 % 5].to_le_bytes()).collect();
			let g = geometry(193, 64, f, src.len()).unwrap();
			let packet = rank_encode(&src, &g, src.len()).unwrap().unwrap();
			assert_eq!(packet[0], RANKED);
			let mut out = vec![0; src.len()];
			decode_band(&packet, &mut out, &g, f, None).unwrap();
			assert_eq!(src, out);
			for end in [1, 4, 7, packet.len() - 1] {
				assert!(decode_band(&packet[..end], &mut out, &g, f, None).is_err());
			}
		}

		#[test]
		fn guided_color_extremes() {
			let f = SampleFormat { channels: 3, bits: 16, kind: SampleKind::FloatBits };
			let samples = [0u16, 0x8000, 0x7fff, 0x7c00, 0xfc00, 0x7e33, 0xffff];
			let src: Vec<_> =
				(0..17 * 13 * 3).flat_map(|i| samples[(i * i + i / 5) % samples.len()].to_le_bytes()).collect();
			let g = geometry(17, 13, f, src.len()).unwrap();
			for color in [false, true] {
				let packet = guided(&src, &g, color).unwrap();
				let mut out = vec![0; src.len()];
				decode_band(&packet, &mut out, &g, f, None).unwrap();
				assert_eq!(out, src);
				assert!(decode_band(&packet[..packet.len() - 1], &mut out, &g, f, None).is_err());
			}
		}

		#[test]
		fn sparse_hidden_rgb() {
			let f = SampleFormat { channels: 4, bits: 16, kind: SampleKind::FloatBits };
			let mut src = vec![0; 128 * 64 * 8];
			let g = geometry(128, 64, f, src.len()).unwrap();
			let mut out = vec![255; src.len()];
			let empty = cropped(&src, &g).unwrap().unwrap();
			decode_band(&empty, &mut out, &g, f, None).unwrap();
			assert_eq!(src, out);
			for row in src.chunks_exact_mut(g.stride).skip(5).take(36) {
				for p in row.chunks_exact_mut(8).skip(12).take(72) {
					p[0] = 19;
					p[5] = 128;
				}
			}
			let mut packet = cropped(&src, &g).unwrap().unwrap();
			assert_eq!(packet[0], 126);
			out.fill(255);
			decode_band(&packet, &mut out, &g, f, None).unwrap();
			assert_eq!(src, out);
			packet[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
			assert!(decode_band(&packet, &mut out, &g, f, None).is_err());
		}

		#[test]
		fn video_corrections() {
			let f = SampleFormat { channels: 3, bits: 16, kind: SampleKind::Unsigned };
			let mut src = Vec::new();
			for i in 0..8192 {
				for x in restore([128 + i % 620, i % 80 - 40, i % 49 - 24]) {
					src.extend_from_slice(&x.to_le_bytes());
				}
			}
			src[0] ^= 1;
			let g = geometry(128, 64, f, src.len()).unwrap();
			let enc = video(&src, &g).unwrap().unwrap();
			let mut out = vec![0; src.len()];
			decode_band(&enc, &mut out, &g, f, None).unwrap();
			assert_eq!(out, src);
			let mut malformed = enc.clone();
			malformed.extend_from_slice(&u32::MAX.to_le_bytes());
			assert!(decode_band(&malformed, &mut out, &g, f, None).is_err());
			assert!(decode_band(&enc[..enc.len() - 1], &mut out, &g, f, None).is_err());
		}
	}
}

mod regression {
	use super::*;
	pub(super) const MODE: u8 = 146;
	const TILE: usize = 8;

	// Fit once per tile. Only the three signed Q5 slopes go into the stream.
	fn tile_slopes(raw: &[u8], g: &Geometry) -> Result<Vec<[u8; 3]>> {
		let w = g.width_samples / 3;
		let h = raw.len() / g.stride;
		let columns = w.div_ceil(TILE);
		let mut ret = reserved(columns * h.div_ceil(TILE))?;
		let data = raw.as_chunks::<6>().0;
		let read = |p: [u8; 6]| [1, 0, 2].map(|i| i16::from_le_bytes([p[i * 2], p[i * 2 + 1]]) as i32);
		let mut prev = filled(w + 1, [0i32; 3])?;
		let mut rowbuf = filled(columns, [[0i32; 3]; TILE * TILE])?;
		for (y, row) in data.chunks_exact(w).enumerate() {
			let mut l = [0; 3];
			let mut ul = l;
			for (x, &pixel) in row.iter().enumerate() {
				let u = prev[x];
				let ur = prev[x + 1];
				let v = read(pixel);
				rowbuf[x / TILE][(y % TILE) * TILE + x % TILE] =
					std::array::from_fn(|c| v[c] - ((l[c] + u[c] + ul[c] + ur[c] + 2) >> 2));
				l = v;
				ul = u;
				prev[x] = v;
			}
			if !(y + 1).is_multiple_of(TILE) && y + 1 < h {
				continue;
			}
			for block in rowbuf.iter_mut() {
				let (mut ir, mut ib, mut k) = (1.0, 1.0, 0.0);
				for pass in 0..3 {
					let (mut gg, mut gr, mut gb, mut rr, mut rb) = (0.5, 0., 0., 0.5, 0.);
					for &[g, r, b] in block.iter() {
						let (g, r, b) = (g as f64, r as f64, b as f64);
						let wt = if pass == 0 {
							1.0 / (16. + g.abs() + r.abs() + b.abs())
						} else {
							let x: f64 = r - ir * g;
							let y: f64 = b - ib * g - k * r;
							3. / (9. + x * x + y * y)
						};
						gg += g * g * wt;
						gr += g * r * wt;
						gb += g * b * wt;
						rr += r * r * wt;
						rb += r * b * wt;
					}
					ir = (gr / gg).clamp(-2., 2.);
					let slope = (gb / gg).clamp(-2., 2.);
					k = ((rb - ir * gb) / (rr + ir * (ir * gg - 2. * gr))).clamp(-2., 2.);
					ib = slope - ir * k;
				}
				ret.push([ir, ib, k].map(|x| (x * 32.).round().clamp(-128., 127.) as i8 as u8));
				block.fill([0; 3]);
			}
		}
		Ok(ret)
	}

	const N: usize = 61;
	#[derive(Clone, Copy, Default)]
	struct Cell {
		v: [i32; 3],
		m: [u8; 3],
		a: u16,
	}
	#[inline(always)]
	fn fit(q: [Cell; 6]) -> ([i32; 3], [i32; 3]) {
		let center = std::array::from_fn(|c| (q.iter().map(|p| p.v[c]).sum::<i32>() + 3).div_euclid(6));
		let mut gg = 12i64;
		let mut rr = 12i64;
		let (mut gr, mut gb, mut rb) = (0i64, 0i64, 0i64);
		for p in q {
			let [g, r, b] = std::array::from_fn(|i| i64::from(p.v[i] - center[i]));
			gg += g * g;
			gr += g * r;
			gb += g * b;
			rr += r * r;
			rb += r * b;
		}
		// Q10 slopes, first on green, then on the remaining red error.
		let ir = ((gr << 10) / gg).clamp(-2048, 2048);
		let ib = ((gb << 10) / gg).clamp(-2048, 2048);
		let var = rr + ((ir * (ir * gg - (gr << 11))) >> 20);
		let k = (((rb << 10) - ir * gb) / var.max(12)).clamp(-2048, 2048);
		(center, [ir as i32, (ib - ((ir * k) >> 10)) as i32, k as i32])
	}

	#[inline(always)]
	fn prediction(c: usize, center: [i32; 3], [ir, ib, k]: [i32; 3], pixel: [i32; 3]) -> i32 {
		let dg = pixel[0] - center[0];
		match c {
			0 => center[0],
			1 => center[1] + ((ir * dg + 512) >> 10),
			_ => center[2] + ((ib * dg + k * (pixel[1] - center[1]) + 512) >> 10),
		}
	}

	// Compare residual lengths on evenly spaced interior pixels.
	pub(super) fn prefer(raw: &[u8], g: &Geometry) -> bool {
		let p = raw.as_chunks::<6>().0;
		let w = g.width_samples / 3;
		if w < 4 || p.len() / w < 3 {
			return false;
		}
		let valid = (w - 3) * (p.len() / w - 2);
		let read = |i: usize| Cell {
			v: [1, 0, 2].map(|c| i16::from_le_bytes([p[i][c * 2], p[i][c * 2 + 1]]) as i32),
			..Cell::default()
		};
		let mut costs = [0u32; 3];
		for j in (0..valid).step_by(valid.div_ceil(1024)) {
			let i = 2 * w + 2 + j / (w - 3) * w + j % (w - 3);
			let near = [i - 1, i - w, i - 1 - w, i + 1 - w, i - 2, i - 2 * w].map(read);
			let q = read(i).v;
			let (center, slopes) = fit(near);
			let l = near[0].v;
			let u = near[1].v;
			let nw = near[2].v;
			let copy = [l, u, nw].into_iter().find(|a| a[0] == q[0]);
			let price = |x: i32| 32 - ((x as i16 as i32).unsigned_abs() * 2).leading_zeros();
			for c in 0..3 {
				costs[0] += price(q[c] - prediction(c, center, slopes, q));
				for (d, acc) in costs[1..].iter_mut().enumerate() {
					let value = |v: [i32; 3]| if d == 1 && c != 0 { v[c] - v[0] } else { v[c] };
					let pred = if let Some(a) = copy
						&& c != 0
					{
						value(a)
					} else {
						super::fast_band::pred(value(l), value(u), value(nw))
					};
					*acc += price(value(q) - pred);
				}
			}
		}
		costs[0] < costs[1].min(costs[2])
	}

	#[inline(always)]
	fn walk<const C: usize, const ENC: bool>(
		raw: &[u8],
		out: &mut [u8],
		g: &Geometry,
		pal: &[u16],
		fits: &[[u8; 3]],
		mut event: impl FnMut([usize; 3], [u16; 3], bool) -> Result<[u16; 3]>,
		mut tail: impl FnMut([u32; 3], [u32; 3]) -> Result<[u32; 3]>,
	) -> Result<()> {
		let width = g.width_samples / C;
		let count = if ENC { raw.len() } else { out.len() } / (2 * C);
		let mut row = filled(width + 1, Cell::default())?;
		let mut older = filled(if C == 4 { width } else { 0 }, Cell::default())?;
		let mut off = 0;
		let mut blocks = filled(if C == 4 { width.div_ceil(16) } else { 0 }, 0usize)?;
		for y in 0..count / width {
			let mut l = Cell::default();
			let mut ul = l;
			let mut ll = l;
			let mut x = 0;
			let mut prev = 0;
			while x < width {
				if C == 4 && x.is_multiple_of(16) {
					let n = (width - x).min(16);
					let active = ENC && raw[off..off + n * 8].as_chunks::<8>().0.iter().any(|v| *v != [0; 8]);
					let bit = event([57 + 2 * prev + blocks[x / 16], 0, 0], [active as u16, 0, 0], false)?[0];
					if bit > 1 {
						return Err(Error::Invalid);
					}
					prev = bit as usize;
					blocks[x / 16] = prev;
					if bit == 0 {
						if !ENC {
							out[off..off + 8 * n].fill(0)
						}
						ul = row[x + n - 1];
						older[x..x + n].copy_from_slice(&row[x..x + n]);
						ll = Cell::default();
						row[x..x + n].fill(Cell::default());
						l = Cell::default();
						x += n;
						off += 8 * n;
						continue;
					}
				}
				let u = row[x];
				let uu = if C == 4 { std::mem::replace(&mut older[x], u) } else { Cell::default() };
				let ur = row[x + 1];
				let mut p = Cell::default();
				let mut pixel = [0i32; 3];
				if ENC {
					for (c, q) in pixel.iter_mut().enumerate() {
						*q = i16::from_le_bytes([raw[off + c * 2], raw[off + c * 2 + 1]]) as i32;
					}
					pixel.swap(0, 1);
				}
				if C == 4 {
					let full = pal.len() as u16 - 1;
					let key = |v| {
						if v == 0 {
							0
						} else if v == full {
							1
						} else {
							2
						}
					};
					let ctx = key(l.a) * 3 + key(u.a);
					let mut symbol = 0u16;
					if ENC {
						let a = u16::from_le_bytes([raw[off + 6], raw[off + 7]]);
						if a != 0 {
							symbol = if a == pal[full as usize] {
								full
							} else {
								pal.binary_search(&a).map_err(|_| Error::Invalid)? as u16
							};
						}
					}
					p.a = event([ctx, 0, 0], [symbol, 0, 0], false)?[0];
					if p.a > full {
						return Err(Error::Invalid);
					}
					if p.a == 0 {
						if !ENC {
							out[off..off + 8].fill(0)
						}
						ll = l;
						l = p;
						ul = u;
						row[x] = p;
						x += 1;
						off += 8;
						continue;
					}
					if !ENC {
						out[off + 6..off + 8].copy_from_slice(&pal[p.a as usize].to_le_bytes());
					}
				}
				{
					let (center, slopes) = if C == 3 {
						let center = std::array::from_fn(|c| (l.v[c] + u.v[c] + ul.v[c] + ur.v[c] + 2) >> 2);
						let slopes =
							fits[y / TILE * width.div_ceil(TILE) + x / TILE].map(|v| (v as i8 as i32) << 5);
						(center, slopes)
					} else {
						fit([l, u, ul, ur, ll, uu])
					};

					let keys = std::array::from_fn(|c| {
						let score =
							(l.m[c] as usize + u.m[c] as usize + ul.m[c] as usize + ur.m[c] as usize + 2) >> 2;
						9 + c * 16 + score.min(15)
					});
					let z = std::array::from_fn(|c| {
						let d = (pixel[c] - prediction(c, center, slopes, pixel)) as i16 as i32;
						((d << 1) ^ (d >> 31)) as u32
					});
					let symbols = event(
						keys,
						z.map(|v| {
							let shift = (32 - v.leading_zeros()).saturating_sub(3);
							((shift << 2) + (v >> shift)) as u16
						}),
						true,
					)?
					.map(u32::from);
					let shifts = symbols.map(|sym| (sym >> 2).saturating_sub(1));
					if shifts[0].max(shifts[1]).max(shifts[2]) > 13 {
						return Err(Error::Invalid);
					}
					let lo = tail(z, shifts)?;
					for c in 0..3 {
						let n = shifts[c];
						let v = ((symbols[c] - (n << 2)) << n) | lo[c];
						let d = ((v >> 1) as i32) ^ -((v & 1) as i32);
						p.v[c] = (prediction(c, center, slopes, p.v) + d) as i16 as i32;
						p.m[c] = (32 - v.leading_zeros()) as u8;
					}
				}
				if !ENC {
					let [g, r, b] = p.v;
					for (i, v) in [r, g, b].into_iter().enumerate() {
						out[off + 2 * i..off + 2 * i + 2].copy_from_slice(&(v as u16).to_le_bytes());
					}
				}
				off += 2 * C;
				row[x] = p;
				ll = l;
				l = p;
				ul = u;
				x += 1;
			}
		}
		Ok(())
	}

	pub(super) fn encode<const C: usize>(raw: &[u8], g: &Geometry) -> Result<Option<Vec<u8>>> {
		let fits = if C == 3 { tile_slopes(raw, g)? } else { Vec::new() };
		let mut pal = reserved(64)?;
		if C == 4 {
			for p in raw.as_chunks::<8>().0 {
				let a = u16::from_le_bytes([p[6], p[7]]);
				if a == 0 && *p != [0; 8] {
					return Ok(None);
				}
				if pal.first() == Some(&a) || pal.last() == Some(&a) {
					continue;
				}
				if let Err(i) = pal.binary_search(&a) {
					if pal.len() == 64 {
						return Ok(None);
					}
					pal.insert(i, a);
				}
			}
			if pal.first() != Some(&0) {
				return Ok(None);
			}
			if pal.len() == 1 {
				return Ok(Some(vec![127]));
			}
		}
		let mut counts = filled(N, [0; SYMBOLS])?;
		let blocks = if C == 4 { (g.width_samples / 4).div_ceil(16) * (raw.len() / g.stride) } else { 0 };
		let mut events = reserved(raw.len() / 2 + blocks + fits.len() * 3)?;
		for triplet in &fits {
			for (c, &v) in triplet.iter().enumerate() {
				counts[c][v as usize] += 1;
				events.push((c as u16) << 9 | v as u16);
			}
		}
		let mut extra = reserved(raw.len() + 4)?;
		let mut bits = 0u64;
		let mut used = 0;
		walk::<C, true>(
			raw,
			&mut [],
			g,
			&pal,
			&fits,
			|keys, syms, triple| {
				for c in 0..if triple { 3 } else { 1 } {
					let k = keys[c];
					let s = syms[c];
					counts[k][s as usize] += 1;
					events.push(((k as u16) << 9) | s);
				}
				Ok(syms)
			},
			|z, shifts| {
				let mut lo = [0; 3];
				for c in 0..3 {
					let n = shifts[c];
					lo[c] = z[c] & ((1 << n) - 1);
					bits |= u64::from(lo[c]) << used;
					used += n;
					if used >= 32 {
						extra.extend_from_slice(&(bits as u32).to_le_bytes());
						bits >>= 32;
						used -= 32;
					}
				}
				Ok(lo)
			},
		)?;
		if used != 0 {
			extra.extend_from_slice(&(bits as u32).to_le_bytes());
		}
		let mut head = reserved(6 + pal.len() * 2)?;
		head.extend_from_slice(&[MODE, pal.len() as u8]);
		head.extend_from_slice(&u32::try_from(extra.len()).map_err(|_| Error::Limit)?.to_le_bytes());
		for a in pal {
			head.extend_from_slice(&a.to_le_bytes());
		}

		let mut result = pack_events(&head, &counts, &events)?;
		result.try_reserve_exact(extra.len()).map_err(|_| Error::Allocation)?;
		result.extend_from_slice(&extra);
		Ok(Some(result))
	}

	pub(super) fn decode<const C: usize>(mut src: &[u8], out: &mut [u8], g: &Geometry) -> Result<()> {
		let n = byte(&mut src)? as usize;
		if (C == 3 && n != 0) || (C == 4 && !(2..=64).contains(&n)) {
			return Err(Error::Invalid);
		}
		let num = word(&mut src)? as usize;
		if !num.is_multiple_of(4) {
			return Err(Error::Invalid);
		}
		let mut pal = reserved(n)?;
		for _ in 0..n {
			let a = u16::from_le_bytes([byte(&mut src)?, byte(&mut src)?]);
			if (pal.is_empty() && a != 0) || pal.last().is_some_and(|&v| a <= v) {
				return Err(Error::Invalid);
			}
			pal.push(a);
		}
		let (ans, mut extra) = src.split_at(src.len().checked_sub(num).ok_or(Error::Invalid)?);
		let mut ans = Symbols::open(ans, N)?;
		let count =
			if C == 3 { (g.width_samples / 3).div_ceil(TILE) * (out.len() / g.stride).div_ceil(TILE) } else { 0 };
		let mut fits = filled(count, [0u8; 3])?;
		for triplet in &mut fits {
			let symbols = ans.next_wide_rgb([0, 1, 2])?;
			for (dst, v) in triplet.iter_mut().zip(symbols) {
				*dst = u8::try_from(v).map_err(|_| Error::Invalid)?;
			}
		}
		let mut offset = 0;
		walk::<C, false>(
			&[],
			out,
			g,
			&pal,
			&fits,
			|keys, _, triple| {
				if C == 3 {
					ans.next_wide_rgb(keys)
				} else if triple {
					ans.next_rgb(keys)
				} else {
					Ok([ans.next_dense(keys[0])?, 0, 0])
				}
			},
			|_, [n0, n1, n2]| {
				let bits = u64::from_le_bytes(super::fast_band::window(extra)) >> offset;
				let total = offset + n0 + n1 + n2;
				extra = extra.get((total >> 3) as usize..).ok_or(Error::Invalid)?;
				offset = total & 7;
				Ok([
					bits as u32 & ((1 << n0) - 1),
					(bits >> n0) as u32 & ((1 << n1) - 1),
					(bits >> (n0 + n1)) as u32 & ((1 << n2) - 1),
				])
			},
		)?;
		if extra.len() > 4
			|| offset as usize > extra.len() * 8
			|| extra.len() * 8 - offset as usize >= 32
			|| extra.iter().enumerate().any(|(i, b)| *b >> if i == 0 { offset } else { 0 } != 0)
		{
			return Err(Error::Invalid);
		}
		ans.finish()
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		#[test]
		fn coverage_and_odd_block_tail() {
			let f = SampleFormat { channels: 4, bits: 16, kind: SampleKind::FloatBits };
			let mut raw = vec![0; 73 * 23 * 8];
			let g = geometry(73, 23, f, raw.len()).unwrap();
			for (i, p) in raw.as_chunks_mut::<8>().0.iter_mut().enumerate() {
				if (i % 73) / 16 != i / 73 % 5 && i % 5 != 0 {
					let v = if i % 2 == 0 { 0x8000u16 } else { 0x7fff };
					p[..2].copy_from_slice(&v.to_le_bytes());
					p[2..4].copy_from_slice(&(v ^ 0xffff).to_le_bytes());
					p[4..6].copy_from_slice(&(i as u16).to_le_bytes());
					p[6..].copy_from_slice(&((i % 7 + 1) as u16).to_le_bytes());
				}
			}
			let packet = encode::<4>(&raw, &g).unwrap().unwrap();
			let mut out = vec![255; raw.len()];
			decode::<4>(&packet[1..], &mut out, &g).unwrap();
			assert_eq!(raw, out);
			assert!(decode::<4>(&packet[1..packet.len() - 1], &mut out, &g).is_err());
			raw[3] = 1;
			assert!(encode::<4>(&raw, &g).unwrap().is_none());
		}

		#[test]
		fn local_fit_extremes() {
			let f = SampleFormat { channels: 3, bits: 16, kind: SampleKind::FloatBits };
			for w in [1, 2, 3, 17, 64] {
				let src: Vec<_> = (0..w * 31 * 3)
					.flat_map(|i| [0x8000u16, 0x7fff, 0, 65535][(i ^ (i >> 3)) as usize & 3].to_le_bytes())
					.collect();
				let g = geometry(w, 31, f, src.len()).unwrap();
				let packet = encode::<3>(&src, &g).unwrap().unwrap();
				let mut out = vec![0; src.len()];
				decode_band(&packet, &mut out, &g, f, None).unwrap();
				assert_eq!(out, src);
			}
		}
	}
}
