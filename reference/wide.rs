use super::{
	Error, Reader, Result, crc32 as crc, decode,
	entropy::{Model as Table, Stream, models},
};
type Fits = [[[i16; TAPS]; 3]; 4];
const TAPS: usize = 6;
const FIT_SCALE: i32 = 256;
fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
	let (a, b) = src.split_at_checked(n).ok_or(Error::Invalid)?;
	*src = b;
	Ok(a)
}

fn byte(src: &mut &[u8]) -> Result<u8> {
	Ok(take(src, 1)?[0])
}

fn word(src: &mut &[u8]) -> Result<u32> {
	Ok(u32::from_le_bytes(
		take(src, 4)?.try_into().map_err(|_| Error::Invalid)?,
	))
}

fn reserved<T>(n: usize) -> Result<Vec<T>> {
	let mut v = Vec::new();
	v.try_reserve_exact(n).map_err(|_| Error::Limit)?;
	Ok(v)
}

fn filled<T: Clone>(n: usize, x: T) -> Result<Vec<T>> {
	let mut v = reserved(n)?;
	v.resize(n, x);
	Ok(v)
}

fn read_full_header(mut src: &[u8]) -> Result<([u32; 4], &[u8])> {
	if take(&mut src, 4)? != b"QR1D" {
		return Err(Error::Invalid);
	}
	Ok((
		[word(&mut src)?, word(&mut src)?, word(&mut src)?, word(&mut src)?],
		src,
	))
}

struct Symbols<'a> {
	tables: Vec<Table>,
	stream: Stream<'a>,
}

impl<'a> Symbols<'a> {
	fn open(src: &'a [u8], count: usize) -> Result<Self> {
		let mut input = Reader::new(src);
		Ok(Self {
			tables: models(&mut input, count)?,
			stream: Stream::open(input, 4)?,
		})
	}
	fn next(&mut self, k: usize) -> Result<u16> {
		self.stream.next(self.tables.get(k).ok_or(Error::Invalid)?)
	}
	fn triple(&mut self, [a, b, c]: [usize; 3]) -> Result<[u16; 3]> {
		Ok([self.next(a)?, self.next(b)?, self.next(c)?])
	}
	fn finish(self) -> Result<()> {
		self.stream.finish()
	}
}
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
		matches!(
			self,
			Self::Color | Self::FittedColor | Self::FloatColor | Self::FittedFloatColor
		)
	}

	fn sample_range(self, pixel: usize, channel: usize, word: usize) -> std::ops::Range<usize> {
		let pos = if self.has_color() && channel < 2 {
			1 - channel
		} else {
			channel
		};
		let start = (pixel + pos) * word;
		start..start + word
	}

	fn chroma(self, channel: usize) -> bool {
		self.has_color() && matches!(channel, 1 | 2)
	}

	fn uses_bytes(self) -> bool {
		matches!(
			self,
			Self::Bytes | Self::FloatColor | Self::FittedFloat | Self::FittedFloatColor
		)
	}

	fn fitted(self) -> bool {
		matches!(
			self,
			Self::Fitted | Self::FittedColor | Self::FittedFloat | Self::FittedFloatColor
		)
	}

	fn contexts(self) -> usize {
		if self.uses_bytes() {
			CONTEXTS
		} else {
			RESIDUAL_CONTEXTS
		}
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

	// If the sign bit is set we flip all the bits, otherwise we only flip the sign bit. This puts
	// -0 and +0 right next to each other.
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
		let rows = ((1usize << log) / self.width_samples)
			.max(1)
			.min(self.bytes / self.stride);
		Self {
			band_bytes: rows * self.stride,
			..self
		}
	}
}

fn geometry(width: u32, height: u32, format: SampleFormat, maximum_bytes: usize) -> Result<Geometry> {
	let word = format.word_len()?;
	if width == 0 || height == 0 {
		return Err(Error::Invalid);
	}
	let width_samples = (width as usize)
		.checked_mul(usize::from(format.channels))
		.ok_or(Error::Limit)?;
	let stride = width_samples.checked_mul(word).ok_or(Error::Limit)?;
	let bytes = stride.checked_mul(height as usize).ok_or(Error::Limit)?;
	if bytes > maximum_bytes {
		return Err(Error::Limit);
	}
	Ok(Geometry {
		width_samples,
		bytes,
		stride,
		band_bytes: 0,
	}
	.with_band_log(DEFAULT_BAND_LOG))
}

fn read_sample(data: &[u8]) -> u64 {
	let mut bytes = [0; 8];
	bytes[..data.len()].copy_from_slice(data);
	u64::from_le_bytes(bytes)
}

// We want the exact bits back here, including the sign of zero and the bits that
// distinguish one NaN from another.
fn widen_half(half: u16) -> u32 {
	let sign = u32::from(half & 0x8000) << 16;
	let exponent = u32::from((half >> 10) & 31);
	let fraction = u32::from(half & 1023);
	match (exponent, fraction) {
		(0, 0) => sign,
		(0, subnormal) => {
			let leading = subnormal.ilog2();
			sign | ((103 + leading) << 23) | ((subnormal << (23 - leading)) & 0x7f_ffff)
		}
		(31, payload) => sign | 0x7f80_0000 | (payload << 13),
		_ => sign | ((exponent + 112) << 23) | (fraction << 13),
	}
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
		}
		120 | 121 if fast_band::supported(format) => return fast_band::decode(coded, out, g, format, tag),
		122 if format.unsigned_rgb16() => return fast_band::decode_video(coded, out, g),
		regression::MODE
			if format.kind == SampleKind::FloatBits && format.bits == 16 && format.channels == 4 =>
		{
			return regression::decode::<4>(coded, out, g);
		}
		regression::MODE if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return regression::decode::<3>(coded, out, g);
		}
		147 | 148 if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return fast_band::unguided(coded, out, g, tag == 148);
		}
		fast_band::RANKED if format.rgb16() && format.kind == SampleKind::FloatBits => {
			return fast_band::rank_decode(coded, out, g);
		}
		124 | 125 if fast_band::supported(format) && format.kind == SampleKind::FloatBits => {
			return fast_band::decode(coded, out, g, format, tag);
		}
		126 if format.kind == SampleKind::FloatBits && format.bits == 16 && format.channels == 4 => {
			return fast_band::uncrop(coded, out, g, format);
		}
		127 if coded.is_empty()
			&& format.kind == SampleKind::FloatBits
			&& format.bits == 16
			&& format.channels == 4 =>
		{
			out.fill(0);
			return Ok(());
		}
		128 | 129 if format.channels == 3 && format.kind == SampleKind::FloatBits && format.bits == 32 => {
			return fast_band::join_words(coded, out, g, tag == 129);
		}
		130..=145 if format.unsigned_rgb16() => return fast_band::unmosaic(coded, out, g, tag - 130),
		color_lift::TAG => return color_lift::decode(coded, out, g, format),
		sample_split::TAG if sample_split::supported(format) => {
			return sample_split::decode(coded, out, g, format);
		}
		1 => Mode::Bytes,
		2 if format.kind == SampleKind::Unsigned => Mode::Residual,
		9 if format.kind == SampleKind::FloatBits && format.channels >= 3 => Mode::FloatColor,
		12 if format.kind == SampleKind::FloatBits && matches!(format.bits, 16 | 32) => Mode::FittedFloat,
		13 if format.kind == SampleKind::FloatBits
			&& matches!(format.bits, 16 | 32)
			&& format.channels >= 3 =>
		{
			Mode::FittedFloatColor
		}
		3 if format.kind == SampleKind::Unsigned && format.channels >= 3 => Mode::Color,
		4 if format.kind == SampleKind::Unsigned && (9..=16).contains(&format.bits) => Mode::Fitted,
		5 if format.kind == SampleKind::Unsigned
			&& (9..=16).contains(&format.bits)
			&& format.channels >= 3 =>
		{
			Mode::FittedColor
		}
		mode @ (6 | 7 | 16..=21) if format.unsigned_rgb16() => {
			return lattice::decode::<8>(coded, out, g, format, mode);
		}
		mode @ (14 | 15) if format.unsigned_rgb16() => {
			return lattice::decode::<7>(coded, out, g, format, mode);
		}
		mode @ (22..=29) if format.rgb16() => {
			return joint::decode(coded, out, g, format, mode);
		}
		joint::adaptive::TAG if format.rgb16() => {
			return joint::adaptive::decode(coded, out, g, format);
		}
		transfer::MODE if format.unsigned_rgb16() => {
			return transfer::decode(coded, out, g, curve.ok_or(Error::Invalid)?);
		}
		_ => return Err(Error::Invalid),
	};
	let fits = mode
		.fitted()
		.then(|| fit::read(&mut coded, format.channels))
		.transpose()?;
	decode_samples(coded, out, g, format, mode, fits.as_ref(), links)
}

fn decode_samples(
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
	walk_model(
		format,
		g,
		out.len() / g.stride,
		fits,
		|pixel, channel, estimate, activity| {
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
			// We use 0, 1, 2, 3, 4 for 0, -1, +1, -2, +2 and so on. That way small
			// differences get small codes regardless of the sign. ZigZag encoding.
			let difference = (folded >> 1) ^ 0u64.wrapping_sub(folded & 1);
			let center = if links.enabled() {
				links.center(channel, estimate, &errors, mask)
			} else {
				estimate
			};
			let order = center.wrapping_add(difference) & mask;
			if links.enabled() {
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
		},
	)?;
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
	let sample = if mode.chroma(channel) {
		value.wrapping_add(*anchor).wrapping_sub(32768)
	} else {
		value
	};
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

pub fn decode_wide(
	frame: &[u8],
	maximum_bytes: usize,
	maximum_metadata_bytes: usize,
) -> Result<WideImage<'_>> {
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
	let storage = SampleFormat {
		channels: if elide_alpha { 3 } else { channels },
		bits: stored_bits,
		..format
	};
	if band_code != 0 && !matches!(storage.bits, 16 | 32) {
		return Err(Error::Invalid);
	}
	let g_stored =
		geometry(width, height, storage, maximum_bytes)?.with_band_log(DEFAULT_BAND_LOG + band_code);
	let count = word(&mut frame)? as usize;
	if count > maximum_metadata_bytes {
		return Err(Error::Limit);
	}
	let metadata = take(&mut frame, count)?;
	let alpha = if elide_alpha {
		take(&mut frame, format.word_len()?)?
	} else {
		&[]
	};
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
	let little_endian_samples = if narrow || !alpha.is_empty() {
		let mut expanded = reserved(g.bytes)?;
		// We need the size of the pixel as we stored it. 3 half floats take up 6 bytes per pixel if
		// we store alpha once for the whole image, even when we're decoding to 16 bytes per pixel.
		let stride = usize::from(storage.channels) * storage.word_len()?;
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
	Ok(WideImage {
		width,
		height,
		format,
		little_endian_samples,
		metadata,
	})
}

fn decode_gain_layer<'a>(
	data: &[u8],
	metadata: &'a [u8],
	channels: u8,
	max_bytes: usize,
) -> Result<WideImage<'a>> {
	match channels {
		0 => Ok(WideImage {
			metadata,
			..decode_wide(data, max_bytes, 0)?
		}),
		3 | 4 => {
			let mut restored = decode(data, max_bytes / usize::from(channels))?;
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
				format: SampleFormat {
					channels,
					bits: 8,
					kind: SampleKind::Unsigned,
				},
				little_endian_samples: restored.rgba,
				metadata,
			})
		}
		_ => Err(Error::Invalid),
	}
}

pub fn decode_gain_map(
	source: &[u8],
	max_sample_bytes: usize,
	max_metadata_bytes: usize,
) -> Result<GainMap<'_>> {
	let ([width, height, layout, checksum], mut body) = read_full_header(source)?;
	if layout != GAIN_MAP || crc(body) != checksum {
		return Err(Error::Invalid);
	}
	let (base_kind, map_kind) = (byte(&mut body)?, byte(&mut body)?);
	let lengths = [
		word(&mut body)? as usize,
		word(&mut body)? as usize,
		word(&mut body)? as usize,
	];
	// There's one metadata limit for the entire file, so we have to count the metadata
	// for both images as well.
	lengths.into_iter().try_fold(max_metadata_bytes, |left, len| {
		left.checked_sub(len).ok_or(Error::Limit)
	})?;
	let base_len = word(&mut body)? as usize;
	let [metadata, base_fields, map_fields] = [
		take(&mut body, lengths[0])?,
		take(&mut body, lengths[1])?,
		take(&mut body, lengths[2])?,
	];
	let base_data = take(&mut body, base_len)?;
	// The dimensions in the header are for the base image. A 1920x1080 image can have a
	// 960x540 gain map for example.
	let base = decode_gain_layer(base_data, base_fields, base_kind, max_sample_bytes)?;
	if (base.width, base.height) != (width, height) {
		return Err(Error::Invalid);
	}
	let left = max_sample_bytes
		.checked_sub(base.little_endian_samples.len())
		.ok_or(Error::Limit)?;
	let map = decode_gain_layer(body, map_fields, map_kind, left)?;
	Ok(GainMap { base, map, metadata })
}

mod color_lift {
	use super::*;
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
			Ok(Self {
				gain,
				order: ORDERS[i % ORDERS.len()],
			})
		}

		fn blend(self, a: u64, b: u64, mask: u64) -> u64 {
			let x = i128::from(a);
			let y = i128::from(b);
			(x + ((i128::from(self.gain) * (y - x) + 128) >> 8)).clamp(0, i128::from(mask)) as u64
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
			store(
				pixel,
				word,
				lift.inverse(ordered, format.mask(), format.sign()),
				format,
			);
		}
		Ok(())
	}
}

mod cross {
	use super::*;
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
}

mod fit {
	use super::*;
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
	use super::*;
	pub(super) const TAG: u8 = 31;

	pub(super) fn supported(format: SampleFormat) -> bool {
		format.bits == 16 || (format.kind == SampleKind::FloatBits && format.bits == 32)
	}

	fn parts_geometry(g: &Geometry, format: SampleFormat, bytes: usize) -> Result<(Geometry, SampleFormat)> {
		let width = g.width_samples / usize::from(format.channels);
		let height = bytes / g.stride;
		let part = SampleFormat {
			kind: SampleKind::Unsigned,
			bits: format.bits / 2,
			..format
		};
		Ok((geometry(width as u32, height as u32, part, bytes / 2)?, part))
	}

	fn decode_part(mut packet: &[u8], out: &mut [u8], g: &Geometry, format: SampleFormat) -> Result<()> {
		if format.bits != 8 || format.channels < 3 {
			return decode_band(packet, out, g, format, None);
		}
		let channels = usize::from(format.channels);
		let width = (g.width_samples / channels) as u32;

		let layout = word(&mut packet)?;
		if channels == 4 {
			return crate::raster(
				Reader::new(packet),
				out.as_chunks_mut::<4>().0,
				width as usize,
				layout,
			);
		}
		let mut rgba = filled(out.len() / channels * 4, 0)?;
		crate::raster(
			Reader::new(packet),
			rgba.as_chunks_mut::<4>().0,
			width as usize,
			layout,
		)?;
		for (dest, pixel) in out.chunks_exact_mut(3).zip(rgba.as_chunks::<4>().0) {
			dest.copy_from_slice(&pixel[..3]);
		}
		Ok(())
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
				// Knowing just the upper byte already narrows down the prediction. An
				// upper byte of 1 puts a 16-bit sample somewhere between 256 and 511.
				let delta = read_sample(&lower[i..i + limb]) ^ sign;
				let value = base | ((prediction.clamp(base, base | mask) + delta) & mask);
				let at = 2 * i;
				output[at..at + word_bytes]
					.copy_from_slice(&format.unorder(value).to_le_bytes()[..word_bytes]);
				Ok(value)
			})
		} else {
			for ((destination, high), low) in output
				.chunks_exact_mut(word_bytes)
				.zip(upper.chunks_exact(limb))
				.zip(lower.chunks_exact(limb))
			{
				let value = (read_sample(high) << shift) | read_sample(low);
				destination.copy_from_slice(&format.unorder(value).to_le_bytes()[..word_bytes]);
			}
			Ok(())
		}
	}
}

mod joint {
	use super::*;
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
			Ok(Self {
				north: filled(width, [0; 3])?,
				west: [0; 3],
			})
		}

		fn guides(&self, pixel: usize, c: usize, activity: u64) -> (u64, bool) {
			let column = pixel % self.north.len();
			let west = if column == 0 { 0 } else { self.west[c] };
			let north = self.north[column][c];
			let spread =
				(activity + u64::from(west.unsigned_abs()) + u64::from(north.unsigned_abs()) + 1) / 3;
			(spread, i32::from(west) + i32::from(north) < 0)
		}

		fn update(&mut self, pixel: usize, c: usize, error: u16) {
			let column = pixel % self.north.len();
			self.north[column][c] = error as i16;
			self.west[c] = error as i16;
		}
	}

	impl Heads {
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

	fn tail_context(channel: usize, class: usize) -> usize {
		channel * 8 + class
	}

	fn high_context(channel: usize, class: usize) -> usize {
		24 + channel * 2 + class - 6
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
	pub(super) fn decode(
		mut coded: &[u8],
		out: &mut [u8],
		g: &Geometry,
		format: SampleFormat,
		tag: u8,
	) -> Result<()> {
		let mode = Mode::from_color(tag & 1 != 0);
		let (heads, fitted, feedback) = if tag >= EXTENDED {
			let options = byte(&mut coded)?;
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
		let mut neighbors = feedback
			.then(|| Neighbors::new(g.width_samples / 3))
			.transpose()?;
		walk_model(
			format,
			g,
			out.len() / g.stride,
			fits.as_ref(),
			|at, c, estimate, activity| {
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
			},
		)?;
		symbols.finish()
	}
	pub(super) mod adaptive {
		use super::*;
		pub(in crate::wide) const TAG: u8 = 33;
		const SLOTS: usize = 80;
		const CONTEXTS: usize = 8 * 4;

		struct Model {
			band: [[u16; SLOTS]; 3],
			local: Vec<[u16; SLOTS]>,
		}

		impl Model {
			fn new() -> Result<Self> {
				Ok(Self {
					band: [[2048; SLOTS]; 3],
					local: filled(3 * CONTEXTS, [2048; SLOTS])?,
				})
			}

			fn sample(&mut self, context: ResidualContext, decoder: &mut Decoder<'_>) -> Result<i16> {
				let band = &mut self.band[context.channel];
				let local = &mut self.local[context.channel * CONTEXTS + context.context];
				let mut bit = |slot: usize| -> Result<bool> {
					if slot == SLOTS {
						return decoder.bit(2048);
					}
					let band = &mut band[slot];
					let fine = slot < 20;
					let prior = if fine {
						(3 * local[slot] + *band + 2) >> 2
					} else {
						*band
					};
					let value = decoder.bit(prior)?;
					adapt(band, value, 8);
					if fine {
						adapt(&mut local[slot], value, 6);
					}
					Ok(value)
				};
				let mut width = 0;
				while width < 16 && bit(width)? {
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
					let set = if rank < 4 {
						bit(20 + (width - 1) * 4 + rank)?
					} else {
						bit(SLOTS)?
					};
					result |= u16::from(set) << shift;
				}
				let slot = 16 + usize::from(width >= 4) + 2 * usize::from(width >= 9);
				let sign = bit(slot)? ^ context.reverse;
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
			let prior = if channel == 0 {
				0
			} else {
				neighbors.west[channel - 1].unsigned_abs()
			};
			let scale = usize::from(prior != 0) + usize::from(prior >= 8) + usize::from(prior >= 64);
			ResidualContext {
				channel,
				context: activity_class(spread) * 4 + scale,
				reverse,
			}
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
			walk_model(
				format,
				g,
				out.len() / g.stride,
				Some(&fits),
				|at, c, predict, activity| {
					let ctx = context(&neighbors, at / 3, c, activity);
					let delta = model.sample(ctx, &mut decoder)? as u16;
					neighbors.update(at / 3, c, delta);
					let value = (predict as u16).wrapping_add(delta);
					restore_sample(out, format, mode, at, c, value, &mut anchor);
					Ok(u64::from(value))
				},
			)?;
			decoder.finish()
		}

		struct Decoder<'a> {
			input: Reader<'a>,
			low: u32,
			high: u32,
			code: u32,
		}
		impl<'a> Decoder<'a> {
			fn new(src: &'a [u8]) -> Result<Self> {
				let mut input = Reader::new(src);
				let code = input.word()?.swap_bytes();
				Ok(Self {
					input,
					low: 0,
					high: u32::MAX,
					code,
				})
			}
			fn bit(&mut self, p: u16) -> Result<bool> {
				let mid = self.low + ((u64::from(self.high - self.low) * u64::from(p)) >> 12) as u32;
				let b = self.code > mid;
				if b {
					self.low = mid + 1
				} else {
					self.high = mid
				}
				while self.low ^ self.high < (1 << 24) {
					self.code = (self.code << 8) | u32::from(self.input.byte()?);
					self.low <<= 8;
					self.high = (self.high << 8) | 255;
				}
				Ok(b)
			}
			fn finish(self) -> Result<()> {
				if self.low != self.code {
					return Err(Error::Invalid);
				}
				self.input.finish()
			}
		}
		fn adapt(p: &mut u16, b: bool, shift: u32) {
			if b {
				*p -= *p >> shift
			} else {
				*p += (4096 - *p) >> shift
			}
		}
	}
}

mod lattice {
	use super::*;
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
		// We actually store the low bits as a separate QLIC image. Once we know those bits we can
		// use them to make a better guess at the high bits.
		let lows = crate::decode(low_frame, width * rows)?;
		if (lows.width as usize, lows.height as usize) != (width, rows) {
			return Err(Error::Invalid);
		}
		let mode = Mode::from_color(tag & 1 != 0);
		let phase = tag >= FIRST_PHASE;
		let fits = (FIRST_FITTED..FIRST_PHASE_ONLY)
			.contains(&tag)
			.then(|| fit::read(&mut coded, 3))
			.transpose()?;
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
	use super::*;
	pub(super) const MODE: u8 = 8;
	pub(super) const FLAG: u8 = 128;
	const MIN_EXPONENT: i32 = -40;
	const MAX_EXPONENT: i32 = 8;
	const BINS: usize = 128;
	pub(super) const CURVE_BYTES: usize = 3 * ((MAX_EXPONENT - MIN_EXPONENT) as usize * BINS + 1);
	const BLEND: [[u32; 3]; 3] = [
		[657881, 345277, 45418],
		[72453, 964208, 11915],
		[17187, 92288, 939101],
	];
	const ESCAPE: u16 = 511;
	fn predict(curve: &[u8], pixel: &[u8; 4], channel: usize) -> u16 {
		// This looks like RGBA but the fourth byte is an exponent shared by red, green and blue.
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

	pub(super) fn decode(mut band: &[u8], out: &mut [u8], g: &Geometry, curve: &[u8]) -> Result<()> {
		let width = g.width_samples / 3;
		let height = out.len() / g.stride;
		let size = word(&mut band)? as usize;
		let packed = crate::decode(take(&mut band, size)?, width * height)?;
		if (packed.width as usize, packed.height as usize) != (width, height) {
			return Err(Error::Invalid);
		}
		let mut decoder = Symbols::open(band, 5)?;
		for (dst, pixel) in out
			.as_chunks_mut::<6>()
			.0
			.iter_mut()
			.zip(packed.rgba.as_chunks::<4>().0)
		{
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
				// The curve only has to get us close. We store exactly how far off it was so we can
				// get the original 16-bit value back.
				*sample = predict(curve, pixel, channel).wrapping_add(delta).to_le_bytes();
			}
		}
		decoder.finish()
	}
}

struct Tail<'a> {
	bytes: Reader<'a>,
	bits: u64,
	left: u32,
}

impl<'a> Tail<'a> {
	fn new(bytes: &'a [u8]) -> Self {
		Self {
			bytes: Reader::new(bytes),
			bits: 0,
			left: 0,
		}
	}
	fn read(&mut self, n: u32) -> Result<u32> {
		if self.left < n {
			self.bits |= u64::from(self.bytes.word()?) << self.left;
			self.left += 32;
		}
		let v = self.bits as u32 & ((1 << n) - 1);
		self.bits >>= n;
		self.left -= n;
		Ok(v)
	}
	fn packed(&mut self, s: u32) -> Result<(u32, u8)> {
		if s > 192 {
			return Err(Error::Invalid);
		}
		let n = s >> 4;
		let value = ((16 + (s & 15)) << n) - 16 + self.read(n)?;
		if value > 65535 {
			return Err(Error::Invalid);
		}
		Ok((value, (s + s.min(5) * 8) as u8))
	}
	fn finish(self) -> Result<()> {
		if self.bits != 0 {
			return Err(Error::Invalid);
		}
		self.bytes.finish()
	}
}

mod fast_band {
	use super::*;
	pub(super) fn supported(f: SampleFormat) -> bool {
		matches!(f.bits, 16 | 32) && matches!(f.channels, 3 | 4)
	}

	fn narrow<const B: usize>(x: i32) -> i32 {
		if B == 2 { x as i16 as i32 } else { x }
	}

	fn order<const B: usize>(x: i32, float: bool) -> i32 {
		if float {
			x ^ ((x >> 31) & (if B == 2 { 32767 } else { i32::MAX }))
		} else if B == 2 {
			x ^ -32768
		} else {
			x ^ i32::MIN
		}
	}

	pub(super) fn pred(w: i32, n: i32, nw: i32) -> i32 {
		let lo = w.min(n);
		let hi = w.max(n);
		w.wrapping_add(n).wrapping_sub(nw.clamp(lo, hi))
	}
	#[derive(Clone, Copy)]
	struct State<const C: usize> {
		value: [i32; C],
		mag: [u8; C],
	}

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
			c * 16
				+ if score < 8 {
					score
				} else {
					(8 + (score - 8) / 3).min(15)
				}
		}
	}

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
		// For larger residuals some of the bits are stored separately at the end of
		// the band, we need to know where those start before we can read both streams.
		let split = src.len().checked_sub(tail).ok_or(Error::Invalid)?;
		let mut ans = Symbols::open(&src[..split], C * 16)?;
		let mut tail = Tail::new(&src[split..]);
		let mask = -(color as i32);
		let zero = State {
			value: [0; C],
			mag: [0; C],
		};
		let mut prior = filled(g.width_samples / C, zero)?;
		for (y, row) in out.chunks_exact_mut(g.stride).enumerate() {
			let mut w = zero;
			let mut nw = [0; C];
			for (x, (buf, n)) in row.chunks_exact_mut(C * B).zip(&mut prior).enumerate() {
				let keys: [usize; C] = std::array::from_fn(|c| context::<CFA, C>(plan, x, y, c, &w, n));
				for c in 0..C {
					let s = u32::from(ans.next(keys[c])?);

					let (z, mag) = if C == 3 && B == 2 {
						tail.packed(s)?
					} else {
						let shift = (s >> 4).saturating_sub(1);
						if shift > 8 * B as u32 - 5 {
							return Err(Error::Invalid);
						}
						let z = ((s - (shift << 4)) << shift) | tail.read(shift)?;
						(
							z,
							if C == 3 {
								(s >> 1) as u8
							} else {
								(32 - z.leading_zeros()) as u8
							},
						)
					};
					let d = ((z >> 1) as i32) ^ -((z & 1) as i32);
					let p = if CFA && c != 1 {
						0
					} else {
						pred(w.value[c], n.value[c], nw[c])
					};
					w.value[c] = narrow::<B>(p.wrapping_add(d));
					w.mag[c] = mag;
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
					buf[B * c..B * (c + 1)]
						.copy_from_slice(&order::<B>(narrow::<B>(x), float).to_le_bytes()[..B]);
				}
			}
		}
		tail.finish()?;
		ans.finish()
	}
	fn word_geometry(g: &Geometry) -> Geometry {
		Geometry {
			width_samples: g.width_samples,
			stride: g.stride / 2,
			bytes: g.bytes / 2,
			band_bytes: g.band_bytes / 2,
		}
	}
	pub(super) fn join_words(mut src: &[u8], out: &mut [u8], g: &Geometry, low: bool) -> Result<()> {
		let tag = byte(&mut src)?;
		let len = out.len() / 2;
		let n = src
			.len()
			.checked_sub(if low { len } else { 0 })
			.ok_or(Error::Invalid)?;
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

	fn restore([y, u, v]: [i32; 3]) -> [u16; 3] {
		let l = 1255131108 * i64::from(y) + (1 << 23);
		let (u, v) = (i64::from(u), i64::from(v));
		[
			l + 1809503467 * v,
			l - 201925575 * u - 701115871 * v,
			l + 2308693763 * u,
		]
		.map(|x| (x >> 24).clamp(0, 65535) as u16)
	}

	fn rgb(src: &[u8; 6]) -> [u16; 3] {
		let [a, b, c, d, e, f] = *src;
		[[a, b], [c, d], [e, f]].map(u16::from_le_bytes)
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
			// Each correction fits in 32 bits, 20 for which sample to change and 12 for how
			// much to add or subtract.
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

	fn guided_pass(
		g: &Geometry,
		rows: usize,
		mut visit: impl FnMut(usize, usize, [usize; 3], [i32; 3], i32, i32, i32) -> Result<State<3>>,
	) -> Result<()> {
		let zero = State {
			value: [0; 3],
			mag: [0; 3],
		};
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
	pub(super) fn unguided(mut src: &[u8], out: &mut [u8], g: &Geometry, color: bool) -> Result<()> {
		let tail = word(&mut src)? as usize;
		if !tail.is_multiple_of(4) {
			return Err(Error::Invalid);
		}
		let n = src.len().checked_sub(tail).ok_or(Error::Invalid)?;
		let mut ans = Symbols::open(&src[..n], 81)?;
		let mut tail = Tail::new(&src[n..]);
		let rows = out.len() / g.stride;
		let pixels = out.as_chunks_mut::<6>().0;
		guided_pass(g, rows, |start, x, keys, pv, _, g2, r1| {
			let mut ds = [0; 3];
			let mut mag = [0; 3];
			for i in 0..3 {
				let (z, m) = tail.packed(u32::from(ans.next(keys[i])?))?;
				ds[i] = ((z >> 1) as i32) ^ -((z & 1) as i32);
				mag[i] = m;
			}
			let v = std::array::from_fn(|i| narrow::<2>(pv[i] + ds[i]));
			if x >= 2 {
				let delta = if color { g2 } else { 0 };
				let dst = &mut pixels[start + x - 2];
				for (o, val) in dst
					.as_chunks_mut::<2>()
					.0
					.iter_mut()
					.zip([r1 + delta, g2, v[2] + delta])
				{
					*o = (val as u16).to_le_bytes();
				}
			}
			Ok(State { value: v, mag })
		})?;
		tail.finish()?;
		ans.finish()
	}
	pub(super) const RANKED: u8 = 149;
	fn strip(n: usize) -> usize {
		(6144 / n.max(1)).clamp(16, 2048) * 3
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
					*item = *active
						.get(u16::from_le_bytes(*item) as usize)
						.ok_or(Error::Invalid)?;
				}
			}
		}
		if !palette.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(())
	}

	fn exchange(pixels: &mut [[u8; 6]], stride: usize, code: u8) -> Result<()> {
		let h = pixels.len() / stride;
		let w = stride;
		for (lane, c) in [0, 4].into_iter().enumerate() {
			let phase = ((code >> (lane * 2)) & 3) as usize;
			let a = phase & 1;
			let b = phase >> 1;
			let get = |p: &[u8; 6]| u16::from_le_bytes([p[c], p[c + 1]]) as i32 - 32768;
			let apply = |p: &mut [u8; 6], guess: i32| {
				let value = get(p) + guess;
				[p[c], p[c + 1]] = ((value + 32768) as u16).to_le_bytes();
			};
			for step in 0..3 {
				if step == 0 {
					let mut lastcol = filled(w, 0i32)?;
					for y in (b..h).step_by(2) {
						let row = &mut pixels[y * w..(y + 1) * w];
						let mut left = 0;
						let mut nw = 0;
						for x in (a..w).step_by(2) {
							let n = lastcol[x];

							apply(&mut row[x], pred(left, n, nw));
							left = get(&row[x]);
							lastcol[x] = left;
							nw = n;
						}
					}
					continue;
				}
				if step == 2 {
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

	pub(super) fn unmosaic(src: &[u8], out: &mut [u8], g: &Geometry, plan: u8) -> Result<()> {
		if g.stride < 12 || out.len() / g.stride < 2 {
			return Err(Error::Invalid);
		}
		expand::<true, 3, 2>(plan, src, out, g, false, false)?;
		let values = out.as_chunks_mut::<6>().0;

		exchange(values, g.stride / 6, plan)?;
		for p in values.iter_mut() {
			let [r, g, b] = rgb(p);
			p[..2].copy_from_slice(&r.wrapping_add(g).wrapping_sub(32768).to_le_bytes());
			p[4..].copy_from_slice(&b.wrapping_add(g).wrapping_sub(32768).to_le_bytes());
		}
		Ok(())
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
		let geo = Geometry {
			width_samples: w * 4,
			stride: w * 8,
			bytes: w * h * 8,
			band_bytes: w * h * 8,
		};
		let mut tmp = filled(geo.bytes, 0u8)?;
		decode(src, &mut tmp, &geo, f, tag)?;
		out.fill(0);
		for (row, from) in out
			.chunks_exact_mut(g.stride)
			.skip(y)
			.zip(tmp.chunks_exact(geo.stride))
		{
			row[x * 8..(x + w) * 8].copy_from_slice(from)
		}
		Ok(())
	}
}

mod regression {
	use super::*;
	pub(super) const MODE: u8 = 146;
	const TILE: usize = 8;
	const N: usize = 61;
	#[derive(Clone, Copy, Default)]
	struct Cell {
		v: [i32; 3],
		m: [u8; 3],
		a: u16,
	}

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

		let ir = ((gr << 10) / gg).clamp(-2048, 2048);
		let ib = ((gb << 10) / gg).clamp(-2048, 2048);
		let var = rr + ((ir * (ir * gg - (gr << 11))) >> 20);
		let k = (((rb << 10) - ir * gb) / var.max(12)).clamp(-2048, 2048);
		(center, [ir as i32, (ib - ((ir * k) >> 10)) as i32, k as i32])
	}

	fn prediction(c: usize, center: [i32; 3], [ir, ib, k]: [i32; 3], pixel: [i32; 3]) -> i32 {
		let dg = pixel[0] - center[0];
		match c {
			0 => center[0],
			1 => center[1] + ((ir * dg + 512) >> 10),
			_ => center[2] + ((ib * dg + k * (pixel[1] - center[1]) + 512) >> 10),
		}
	}

	fn walk<const C: usize>(
		out: &mut [u8],
		g: &Geometry,
		pal: &[u16],
		fits: &[[u8; 3]],
		ans: &mut Symbols<'_>,
		tail: &mut Tail<'_>,
	) -> Result<()> {
		let width = g.width_samples / C;
		let count = out.len() / (2 * C);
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
					let bit = ans.next(57 + 2 * prev + blocks[x / 16])?;
					if bit > 1 {
						return Err(Error::Invalid);
					}
					prev = bit as usize;
					blocks[x / 16] = prev;
					if bit == 0 {
						out[off..off + 8 * n].fill(0);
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
				let uu = if C == 4 {
					std::mem::replace(&mut older[x], u)
				} else {
					Cell::default()
				};
				let ur = row[x + 1];
				let mut p = Cell::default();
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
					p.a = ans.next(ctx)?;
					if p.a > full {
						return Err(Error::Invalid);
					}
					if p.a == 0 {
						out[off..off + 8].fill(0);
						ll = l;
						l = p;
						ul = u;
						row[x] = p;
						x += 1;
						off += 8;
						continue;
					}
					out[off + 6..off + 8].copy_from_slice(&pal[p.a as usize].to_le_bytes());
				}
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
				let symbols = ans.triple(keys)?.map(u32::from);
				let shifts = symbols.map(|sym| (sym >> 2).saturating_sub(1));
				if shifts[0].max(shifts[1]).max(shifts[2]) > 13 {
					return Err(Error::Invalid);
				}

				for c in 0..3 {
					let n = shifts[c];
					let v = ((symbols[c] - (n << 2)) << n) | tail.read(n)?;
					let d = ((v >> 1) as i32) ^ -((v & 1) as i32);
					p.v[c] = (prediction(c, center, slopes, p.v) + d) as i16 as i32;
					p.m[c] = (32 - v.leading_zeros()) as u8;
				}
				let [g, r, b] = p.v;
				for (i, v) in [r, g, b].into_iter().enumerate() {
					out[off + 2 * i..off + 2 * i + 2].copy_from_slice(&(v as u16).to_le_bytes());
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
		let (ans, extra) = src.split_at(src.len().checked_sub(num).ok_or(Error::Invalid)?);
		let mut ans = Symbols::open(ans, N)?;
		let count = if C == 3 {
			(g.width_samples / 3).div_ceil(TILE) * (out.len() / g.stride).div_ceil(TILE)
		} else {
			0
		};
		let mut fits = filled(count, [0u8; 3])?;
		for triplet in &mut fits {
			let symbols = ans.triple([0, 1, 2])?;
			for (dst, v) in triplet.iter_mut().zip(symbols) {
				*dst = u8::try_from(v).map_err(|_| Error::Invalid)?;
			}
		}
		let mut tail = Tail::new(extra);
		walk::<C>(out, g, &pal, &fits, &mut ans, &mut tail)?;
		tail.finish()?;
		ans.finish()
	}
}
