use std::collections::HashMap;

use crate::{Error, Result, SYMBOLS, Symbols, byte, filled, pack_events, reserved};

pub(crate) const LAYOUT: u32 = u32::MAX - 2;
const MAX_PIXELS: usize = 1 << 24;
const MIN_MATCH: usize = 4;
const PALETTE: usize = 256;
const ESCAPE: u16 = 256;
const GAP: usize = 0;
const LENGTH: usize = 2;
const OFFSET: usize = 4;
const DISTANCE: usize = 6;
const SMALL_OFFSET: usize = 7;
const COLOR: usize = 8;
const LITERAL: usize = 12;
const CONTEXTS: usize = 28;

pub(crate) fn should_offer(raw: &[u8], width: usize) -> bool {
	let pixels = raw.len() / 4;
	let pixel = |at| pixel(raw, at);
	if !(64..=MAX_PIXELS).contains(&pixels) {
		return false;
	}
	let mut last_seen = [None; 256];
	let mut repeated = 0;
	let mut samples = 0;
	for at in (0..pixels).step_by(pixels.div_ceil(512)) {
		let sample = pixel(at);
		let key = u32::from_le_bytes(sample);
		let index = (key.wrapping_mul(0x9e37_79b1) >> 24) as usize;
		let near = (at != 0 && sample == pixel(at - 1)) || (at >= width && sample == pixel(at - width));
		repeated += usize::from(near || last_seen[index] == Some(key));
		samples += 1;
		last_seen[index] = Some(key);
	}
	repeated * 8 >= samples
}

pub(crate) fn continuous(raw: &[u8], width: usize) -> bool {
	classify_repeats(raw, width) == Some(true)
}

pub(crate) fn classify_repeats(raw: &[u8], width: usize) -> Option<bool> {
	const N: usize = 2048;
	let pixels = raw.as_chunks::<4>().0;
	if width < 64 || pixels.len() / width < 64 || !(65_537..=MAX_PIXELS).contains(&pixels.len()) {
		return None;
	}
	let mut colors = [0u64; 64];
	let mut runs = [0u128; N];
	let mut copies = 0;
	let span = pixels.len() - width - MIN_MATCH;
	for i in 0..N {
		let at = width + ((i as u64 * span as u64) / N as u64) as usize;
		let key = (u32::from_le_bytes(pixels[at]).wrapping_mul(0x9e37_79b1) >> 20) as usize;
		colors[key >> 6] |= 1 << (key & 63);
		let run = &pixels[at..at + MIN_MATCH];
		if run == &pixels[at - 1..at - 1 + MIN_MATCH] || run == &pixels[at - width..at - width + MIN_MATCH] {
			copies += 1;
		} else {
			runs[i - copies] = u128::from_le_bytes(*raw[at * 4..].first_chunk()?);
		}
	}
	if colors.iter().map(|word| word.count_ones()).sum::<u32>() <= PALETTE as u32
		|| pixels.iter().any(|p| p[3] != 255)
	{
		return None;
	}
	if copies * 8 >= N {
		return Some(false);
	}
	let runs = &mut runs[..N - copies];
	runs.sort_unstable();
	copies += runs.windows(2).filter(|pair| pair[0] == pair[1]).count();
	Some(copies * 8 < N)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopySpan {
	start: usize,
	length: usize,
	distance: usize,
}

fn pixel(raw: &[u8], at: usize) -> [u8; 4] {
	raw.as_chunks::<4>().0[at]
}

fn anchor(raw: &[u8], at: usize, mask: usize) -> usize {
	let a = u32::from_le_bytes(pixel(raw, at));
	let b = u32::from_le_bytes(pixel(raw, at + 1));
	let c = u32::from_le_bytes(pixel(raw, at + 2));
	let mixed = a.wrapping_mul(0x9e37_79b1) ^ b.rotate_left(13) ^ c.rotate_left(23);
	(mixed.wrapping_mul(0x85eb_ca6b) ^ (mixed >> 16)) as usize & mask
}

fn match_length(raw: &[u8], at: usize, previous: usize) -> usize {
	let a = &raw[at * 4..];
	let b = &raw[previous * 4..];
	if a[..16] != b[..16] {
		return 0;
	}
	common_prefix(a, b)
}

pub(super) fn common_prefix(mut a: &[u8], mut b: &[u8]) -> usize {
	let mut length = 0;
	while a.len() >= 32 && a[..32] == b[..32] {
		a = &a[32..];
		b = &b[32..];
		length += 8;
	}
	length + a.chunks_exact(4).zip(b.chunks_exact(4)).take_while(|(x, y)| x == y).count()
}

fn matches(raw: &[u8], width: usize) -> Result<(Vec<CopySpan>, usize)> {
	let pixels = raw.len() / 4;
	let slots = (pixels / 4).clamp(1024, 1 << 19).next_power_of_two();
	let mut history = filled(slots, [u32::MAX; 2])?;
	let mut copies = reserved((pixels / 128).max(1))?;
	let mut at = 0;
	let mut copied = 0;
	let mut last = 0;
	while pixels - at >= MIN_MATCH {
		let key = anchor(raw, at, slots - 1);
		let [recent, older] = history[key];
		history[key] = [at as u32, recent];
		let mut best_len = 0;
		let mut best_distance = 0;
		for distance in [last, 1, width, at.wrapping_sub(recent as usize), at.wrapping_sub(older as usize)] {
			if distance == 0 || distance > at || distance == best_distance {
				continue;
			}
			let length = match_length(raw, at, at - distance);
			if length > best_len {
				best_len = length;
				best_distance = distance;
				if length == pixels - at {
					break;
				}
			}
		}
		if best_len == 0 {
			at += 1;
			continue;
		}
		if copies.len() == copies.capacity() {
			copies.try_reserve(1).map_err(|_| Error::Allocation)?;
		}
		copies.push(CopySpan { start: at, length: best_len, distance: best_distance });
		at += best_len;
		copied += best_len;
		last = best_distance;
		for back in 1..=3 {
			let probe = at - back;
			if probe + 2 < pixels {
				let entry = &mut history[anchor(raw, probe, slots - 1)];
				*entry = [probe as u32, entry[0]];
			}
		}
	}
	Ok((copies, copied))
}

fn literal_ranges(copies: &[CopySpan], pixels: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
	let mut start = 0;
	copies
		.iter()
		.map(move |copy| {
			let gap = start..copy.start;
			start = copy.start + copy.length;
			gap
		})
		.chain(std::iter::once_with(move || {
			let end = copies.last().map_or(0, |c| c.start + c.length);
			end..pixels
		}))
}

fn make_palette(raw: &[u8], copies: &[CopySpan], literals: usize) -> Result<Vec<[u8; 4]>> {
	let mut counts = HashMap::<[u8; 4], u32>::new();
	let step = literals.div_ceil(32768).max(1);
	counts.try_reserve(literals.div_ceil(step)).map_err(|_| Error::Allocation)?;
	let mut sample = 0;
	for gap in literal_ranges(copies, raw.len() / 4) {
		for at in gap {
			if sample == 0 {
				*counts.entry(pixel(raw, at)).or_default() += 1;
				sample = step;
			}
			sample -= 1;
		}
	}
	let mut ranked = reserved(counts.len())?;
	ranked.extend(counts.into_iter().filter(|&(_, count)| count >= 3));
	ranked.sort_unstable_by_key(|&(color, count)| (std::cmp::Reverse(count), color));
	let mut palette = reserved(ranked.len().min(PALETTE))?;
	palette.extend(ranked.into_iter().take(PALETTE).map(|(color, _)| color));
	Ok(palette)
}

fn put_number(mut value: usize, kind: usize, push: &mut impl FnMut(usize, u16) -> Result<()>) -> Result<()> {
	if value < 256 {
		return push(kind, value as u16);
	}
	push(kind, 256 + (value & 255) as u16)?;
	value >>= 8;
	while value >= 128 {
		push(kind + 1, 128 + (value & 127) as u16)?;
		value >>= 7;
	}
	push(kind + 1, value as u16)
}

fn number(symbols: &mut Symbols<'_>, kind: usize) -> Result<usize> {
	let token = symbols.next(kind)?;
	if token < 256 {
		return Ok(usize::from(token));
	}
	let mut value = usize::from(token & 255);
	for shift in [8, 15, 22] {
		let digit = symbols.next(kind + 1)?;
		if digit > 255 {
			return Err(Error::Invalid);
		}
		value |= usize::from(digit & 127) << shift;
		if digit < 128 {
			return Ok(value);
		}
	}
	Err(Error::Invalid)
}

fn short_distances(last: usize, width: usize) -> [usize; 5] {
	[last, 1, width, width.saturating_sub(1), width + 1]
}

fn put_distance(
	d: usize,
	last: usize,
	width: usize,
	push: &mut impl FnMut(usize, u16) -> Result<()>,
) -> Result<()> {
	if let Some(token) = short_distances(last, width).iter().position(|&v| v == d) {
		push(DISTANCE, token as u16)
	} else {
		let rows = (d + width / 2) / width;
		let nominal = rows * width;
		if rows != 0 && nominal.abs_diff(d) <= 15 {
			push(DISTANCE, 5)?;
			put_number(rows - 1, OFFSET, push)?;
			push(SMALL_OFFSET, (d + 15 - nominal) as u16)
		} else {
			push(DISTANCE, 6)?;
			put_number(d - 1, OFFSET, push)
		}
	}
}

fn distance(symbols: &mut Symbols<'_>, last: usize, width: usize) -> Result<usize> {
	match symbols.next(DISTANCE)? {
		token @ 0..=4 => Ok(short_distances(last, width)[usize::from(token)]),
		5 => {
			let rows = number(symbols, OFFSET)? + 1;
			let x = usize::from(symbols.next(SMALL_OFFSET)?);
			if x > 30 {
				return Err(Error::Invalid);
			}
			rows.checked_mul(width)
				.and_then(|v| v.checked_add(x))
				.and_then(|v| v.checked_sub(15))
				.ok_or(Error::Invalid)
		},
		6 => Ok(number(symbols, OFFSET)? + 1),
		_ => Err(Error::Invalid),
	}
}

fn literal_neighbors(raw: &[u8], at: usize, width: usize) -> [[u8; 4]; 3] {
	let x = at % width;
	let top = if at >= width { pixel(raw, at - width) } else { [0, 0, 0, 255] };
	let left = if x != 0 { pixel(raw, at - 1) } else { top };
	let corner = if x != 0 && at >= width { pixel(raw, at - width - 1) } else { left };
	[left, top, corner]
}

fn literal_context([left, top, corner]: [[u8; 4]; 3]) -> usize {
	usize::from(left != top) + 2 * usize::from(left != corner)
}

fn median_edge([w, n, nw]: [i16; 3]) -> i16 {
	(w + n - nw).clamp(w.min(n), w.max(n))
}

fn literal_prediction(neighbors: [[u8; 4]; 3]) -> [u8; 4] {
	std::array::from_fn(|c| median_edge(neighbors.map(|p| i16::from(p[c]))) as u8)
}

pub(crate) fn encode(raw: &[u8], width: usize) -> Result<Option<Vec<u8>>> {
	let pixels = raw.len() / 4;
	if !(64..=MAX_PIXELS).contains(&pixels) {
		return Ok(None);
	}
	let (copies, copied) = matches(raw, width)?;
	let palette = make_palette(raw, &copies, pixels - copied)?;
	if copies.is_empty() && palette.is_empty() {
		return Ok(None);
	}
	let mut indices = HashMap::new();
	indices.try_reserve(palette.len()).map_err(|_| Error::Allocation)?;
	for (i, &color) in palette.iter().enumerate() {
		indices.insert(color, i as u16);
	}
	let opaque = raw.chunks_exact(4).all(|p| p[3] == 255);
	let channels = if opaque { 3 } else { 4 };
	let mut prefix = reserved(3 + palette.len() * 4)?;
	prefix.push(channels as u8);
	prefix.extend_from_slice(&(palette.len() as u16).to_le_bytes());
	prefix.extend_from_slice(palette.as_flattened());
	let mut counts = filled(CONTEXTS, [0; SYMBOLS])?;
	let mut events = reserved((pixels - copied) * (channels + 1) + copies.len() * 17 + 4)?;
	let mut push = |context: usize, token: u16| {
		counts[context][usize::from(token)] += 1;
		events.push((context as u16) << 9 | token);
		Ok(())
	};
	let mut last = 0;
	for (i, gap) in literal_ranges(&copies, pixels).enumerate() {
		if gap.start == pixels {
			break;
		}
		put_number(gap.len(), GAP, &mut push)?;
		for at in gap {
			let color = pixel(raw, at);
			let neighbors = literal_neighbors(raw, at, width);
			let context = literal_context(neighbors);
			let index = indices.get(&color).copied().unwrap_or(ESCAPE);
			push(COLOR + context, index)?;
			if index == ESCAPE {
				let predicted = literal_prediction(neighbors);
				let green = color[1].wrapping_sub(predicted[1]);
				for c in 0..channels {
					let delta = color[c].wrapping_sub(predicted[c]);
					let bias = if c == 0 || c == 2 { green } else { 0 };
					push(LITERAL + 4 * c + context, u16::from(delta.wrapping_sub(bias)))?;
				}
			}
		}
		if let Some(span) = copies.get(i) {
			put_number(span.length - MIN_MATCH, LENGTH, &mut push)?;
			put_distance(span.distance, last, width, &mut push)?;
			last = span.distance;
		}
	}
	let packet = pack_events(&prefix, &counts, &events)?;
	Ok((packet.len() < raw.len()).then_some(packet))
}

pub(crate) fn decode(mut input: &[u8], out: &mut [u8], width: usize) -> Result<()> {
	let pixels = out.len() / 4;
	if !(64..=MAX_PIXELS).contains(&pixels) {
		return Err(Error::Limit);
	}
	let channels = usize::from(byte(&mut input)?);
	let count = usize::from(byte(&mut input)?) | (usize::from(byte(&mut input)?) << 8);
	if !matches!(channels, 3 | 4) || count > PALETTE {
		return Err(Error::Invalid);
	}
	let (colors, body) = input.split_at_checked(count * 4).ok_or(Error::Invalid)?;
	let colors = colors.as_chunks::<4>().0;
	if channels == 3 && colors.iter().any(|color| color[3] != 255) {
		return Err(Error::Invalid);
	}
	let mut symbols = Symbols::open(body, CONTEXTS)?;
	let mut at = 0;
	let mut last = 0;
	while at < pixels {
		let gap = number(&mut symbols, GAP)?;
		if gap > pixels - at {
			return Err(Error::Invalid);
		}
		for _ in 0..gap {
			let neighbors = literal_neighbors(out, at, width);
			let context = literal_context(neighbors);
			let index = symbols.next(COLOR + context)?;
			let value = if index == ESCAPE {
				let mut value = literal_prediction(neighbors);
				let mut delta = [0; 4];
				for (c, channel) in delta.iter_mut().enumerate().take(channels) {
					*channel =
						u8::try_from(symbols.next(LITERAL + 4 * c + context)?).map_err(|_| Error::Invalid)?;
				}
				for c in 0..channels {
					let bias = if c == 0 || c == 2 { delta[1] } else { 0 };
					value[c] = value[c].wrapping_add(delta[c]).wrapping_add(bias);
				}
				if channels == 3 {
					value[3] = 255;
				}
				value
			} else {
				*colors.get(usize::from(index)).ok_or(Error::Invalid)?
			};
			out[at * 4..][..4].copy_from_slice(&value);
			at += 1;
		}
		if at == pixels {
			break;
		}
		let count = number(&mut symbols, LENGTH)? + MIN_MATCH;
		let back = distance(&mut symbols, last, width)?;
		copy_span(out.as_chunks_mut::<4>().0, at, count, back)?;
		at += count;
		last = back;
	}
	symbols.finish()?;
	Ok(())
}

pub(super) fn copy_span(out: &mut [[u8; 4]], mut at: usize, count: usize, back: usize) -> Result<()> {
	if back == 0 || back > at || at > out.len() || count > out.len() - at {
		return Err(Error::Invalid);
	}
	let end = at + count;
	let source = at - back;
	while at < end {
		let n = (at - source).min(end - at);
		out.copy_within(source..source + n, at);
		at += n;
	}
	Ok(())
}

pub(crate) mod spans {
	use super::{common_prefix, number, pixel as read, put_number};
	use crate::{
		COLOR_LAYOUT, CONTEXTS, Error, EventEncoder, FITTED, Histogram, JOINT, JOINT_CONTEXTS, REPEAT_CONTEXT,
		Result, SYMBOLS, Symbols, byte, gamut, joint_context, pack_events, reserved, take, transform, word,
	};

	pub(crate) const TAG: u8 = FITTED | JOINT;
	pub(crate) const SPLIT_TAG: u8 = FITTED | JOINT | COLOR_LAYOUT;
	const EXTENSION: usize = JOINT_CONTEXTS;
	const MODELS: usize = EXTENSION + 2;
	const START_ROW: usize = 4;
	const SPLIT_EXTENSION: usize = 5;
	const SPLIT_MODELS: usize = SPLIT_EXTENSION + 2;
	const MAX_INLINE: usize = 128;
	const ORIGIN: [u8; 4] = [0, 0, 0, 255];

	pub(crate) fn should_offer(raw: &[u8], width: usize) -> bool {
		let pixels = raw.len() / 4;
		let mut repeats = 0;
		let mut samples = 0;
		for at in (0..pixels).step_by(pixels.div_ceil(256).max(1)) {
			let value = read(raw, at);
			repeats += usize::from(
				(at % width != 0 && value == read(raw, at - 1))
					|| (at >= width && value == read(raw, at - width)),
			);
			samples += 1;
		}
		repeats * 4 >= samples
	}

	fn nearby(data: &[[u8; 4]], at: usize, x: usize, width: usize) -> [[u8; 4]; 3] {
		let left = if x > 0 { data[at - 1] } else { ORIGIN };
		let top = if at >= width { data[at - width] } else { ORIGIN };
		let corner = if at >= width && x > 0 { data[at - width - 1] } else { ORIGIN };
		[left, top, corner]
	}

	fn activity(a: u16, b: u16, c: u16) -> usize {
		let spread = a.abs_diff(c).max(b.abs_diff(c));
		(u16::BITS - spread.leading_zeros()).min(7) as usize
	}

	fn command_context([left, top, corner]: [[u8; 4]; 3]) -> usize {
		crate::REPEAT_CONTEXT
			+ 2 * activity(left[1].into(), top[1].into(), corner[1].into())
			+ usize::from(left == top)
	}

	fn literal([left, top, corner]: [crate::Pixel; 3], channel: usize) -> (u16, usize) {
		let (l, t, c) = (left[channel], top[channel], corner[channel]);
		(predict(l, t, c), channel * CONTEXTS + activity(l, t, c))
	}

	fn predict(left: u16, top: u16, corner: u16) -> u16 {
		(left + top).saturating_sub(corner).clamp(left.min(top), left.max(top))
	}

	fn longest(raw: &[u8], at: usize, width: usize, x: usize) -> (u16, usize) {
		let limit = width - x;
		let start = at * 4;
		let a = &raw[start..start + limit * 4];
		let mut best = (0, 0);
		for (kind, back, allowed) in
			[(1, 1, x != 0), (2, width, at >= width), (3, width + 1, x != 0 && at >= width)]
		{
			if !allowed {
				continue;
			}
			let b = &raw[start - 4 * back..][..a.len()];
			let len = common_prefix(a, b);
			if len > best.1 {
				best = (kind, len);
				if len == limit {
					break;
				}
			}
		}
		best
	}

	fn emit(events: &mut Vec<u16>, counts: &mut [Histogram], context: usize, value: u16) -> Result<()> {
		counts[context][usize::from(value)] += 1;
		if events.len() == events.capacity() {
			events.try_reserve(1).map_err(|_| Error::Allocation)?;
		}
		events.push((context as u16) << 9 | value);
		Ok(())
	}

	fn emit_command(
		context: usize,
		kind: u16,
		len: usize,
		extension: usize,
		push: &mut impl FnMut(usize, u16) -> Result<()>,
	) -> Result<()> {
		push(context, ((len.min(MAX_INLINE) - 1) as u16) << 2 | kind)?;
		if len >= MAX_INLINE {
			put_number(len - MAX_INLINE, extension, push)?;
		}
		Ok(())
	}

	fn command_length(
		symbols: &mut Symbols<'_>,
		token: u16,
		extension: usize,
		remaining: usize,
	) -> Result<usize> {
		let mut len = usize::from(token >> 2) + 1;
		if len == MAX_INLINE {
			len += number(symbols, extension)?;
		}
		if len > remaining {
			return Err(Error::Invalid);
		}
		Ok(len)
	}

	struct Commands {
		events: Vec<u16>,
		counts: [Histogram; SPLIT_MODELS],
		previous: usize,
	}

	impl Commands {
		fn push(&mut self, x: usize, kind: u16, len: usize) -> Result<()> {
			let context = if x == 0 { START_ROW } else { self.previous };
			self.previous = usize::from(kind);
			emit_command(context, kind, len, SPLIT_EXTENSION, &mut |context, value| {
				emit(&mut self.events, &mut self.counts, context, value)
			})
		}

		fn pack(
			self,
			literals: &[u16],
			counts: &[Histogram],
			channels: u8,
			alpha: u8,
			limit: usize,
		) -> Result<Option<Vec<u8>>> {
			let command_packet = pack_events(&[], &self.counts, &self.events)?;
			let header = command_packet.len().checked_add(7).ok_or(Error::Limit)?;
			if header >= limit {
				return Ok(None);
			}
			let mut prefix = reserved(header)?;
			prefix.extend_from_slice(&[SPLIT_TAG, channels, alpha]);
			let length = u32::try_from(command_packet.len()).map_err(|_| Error::Limit)?;
			prefix.extend_from_slice(&length.to_le_bytes());
			prefix.extend_from_slice(&command_packet);
			let count = counts.iter().flatten().map(|&n| u64::from(n)).sum::<u64>();
			let count = usize::try_from(count).map_err(|_| Error::Limit)?;
			let encoder = EventEncoder::new(&prefix, counts)?;
			if encoder.lower_bound() >= limit {
				return Ok(None);
			}
			let packet = encoder.pack(
				count,
				literals.iter().rev().copied().filter(|&event| usize::from(event >> 9) < REPEAT_CONTEXT),
			)?;
			Ok((packet.len() < limit).then_some(packet))
		}
	}

	pub(crate) fn encode(raw: &[u8], width: usize, channels: usize, alpha: u8) -> Result<(Vec<u8>, bool)> {
		let mut counts = [[0u32; SYMBOLS]; MODELS];
		let mut events = reserved(raw.len() / 4)?;
		let mut commands =
			Commands { events: reserved(raw.len() / 16)?, counts: [[0; SYMBOLS]; SPLIT_MODELS], previous: 0 };
		let mut copied = 0;
		let pixels = raw.as_chunks::<4>().0;
		for row in 0..raw.len() / (4 * width) {
			let mut x = 0;
			let mut pending = 0;
			while x < width {
				let at = row * width + x;
				let (kind, len) = longest(raw, at, width, x);
				let neighbors = nearby(pixels, at, x, width);
				let mut push = |context: usize, value: u16| emit(&mut events, &mut counts, context, value);
				if len == 0 {
					pending += 1;
					push(command_context(neighbors), 0)?;
					let color = transform(read(raw, at));
					let neighbors = neighbors.map(transform);
					let mut green = 0;
					for &c in crate::channel_order(channels, true) {
						let (guess, spatial) = literal(neighbors, c);
						let (low, mask) = gamut(true, c, color[0]);
						let symbol = color[c].wrapping_sub(guess.clamp(low, low + mask)) & mask;
						push(joint_context(c, spatial, green, color[3]), symbol)?;
						if c == 0 {
							green = symbol;
						}
					}
				} else {
					if pending != 0 {
						commands.push(x - pending, 0, pending)?;
						pending = 0;
					}
					commands.push(x, kind, len)?;
					emit_command(command_context(neighbors), kind, len, EXTENSION, &mut push)?;
				}
				copied += len;
				x += len.max(1);
			}
			if pending != 0 {
				commands.push(x - pending, 0, pending)?;
			}
		}
		let original = pack_events(&[TAG, channels as u8, alpha], &counts, &events)?;
		let split = commands.pack(&events, &counts[..REPEAT_CONTEXT], channels as u8, alpha, original.len())?;
		Ok((split.unwrap_or(original), copied * 8 >= raw.len()))
	}

	pub(crate) fn decode(mut source: &[u8], out: &mut [u8], width: usize, split: bool) -> Result<()> {
		let channels = byte(&mut source)?;
		let alpha = byte(&mut source)?;
		let pixels = out.as_chunks_mut::<4>().0;
		match channels {
			1 => decode_pixels::<1>(source, pixels, width, alpha, split),
			3 => decode_pixels::<3>(source, pixels, width, alpha, split),
			4 => decode_pixels::<4>(source, pixels, width, alpha, split),
			_ => Err(Error::Invalid),
		}
	}

	fn decode_pixels<const CHANNELS: usize>(
		source: &[u8],
		out: &mut [[u8; 4]],
		width: usize,
		alpha: u8,
		split: bool,
	) -> Result<()> {
		if split {
			return decode_split::<CHANNELS>(source, out, width, alpha);
		}
		let mut symbols = Symbols::open(source, MODELS)?;
		for row in 0..out.len() / width {
			let mut x = 0;
			while x < width {
				let at = row * width + x;
				let neighbors = nearby(out, at, x, width);
				let token = symbols.next(command_context(neighbors))?;
				if token != 0 {
					let len = command_length(&mut symbols, token, EXTENSION, width - x)?;
					copy(out, width, at, x, len, token & 3)?;
					x += len;
					continue;
				}
				out[at] = decode_literal::<CHANNELS>(&mut symbols, neighbors, alpha)?;
				x += 1;
			}
		}
		symbols.finish()
	}

	fn copy(out: &mut [[u8; 4]], width: usize, at: usize, x: usize, len: usize, kind: u16) -> Result<()> {
		match kind {
			1 if x != 0 => {
				let color = out[at - 1];
				out[at..at + len].fill(color);
			},
			2 if at >= width => {
				let start = at - width;
				out.copy_within(start..start + len, at);
			},
			3 if at >= width && x != 0 => {
				let start = at - width - 1;
				out.copy_within(start..start + len, at);
			},
			_ => return Err(Error::Invalid),
		}
		Ok(())
	}

	fn decode_split<const CHANNELS: usize>(
		mut source: &[u8],
		out: &mut [[u8; 4]],
		width: usize,
		alpha: u8,
	) -> Result<()> {
		let length = word(&mut source)? as usize;
		let mut commands = Symbols::open(take(&mut source, length)?, SPLIT_MODELS)?;
		let mut literals = Symbols::open(source, REPEAT_CONTEXT)?;
		for row in 0..out.len() / width {
			let mut x = 0;
			let mut previous = 0;
			while x < width {
				let context = if x == 0 { START_ROW } else { previous };
				let token = commands.next(context)?;
				let kind = token & 3;
				previous = usize::from(kind);
				let len = command_length(&mut commands, token, SPLIT_EXTENSION, width - x)?;
				let at = row * width + x;
				if kind == 0 {
					for i in 0..len {
						let pos = at + i;
						let neighbors = nearby(out, pos, x + i, width);
						out[pos] = decode_literal::<CHANNELS>(&mut literals, neighbors, alpha)?;
					}
				} else {
					copy(out, width, at, x, len, kind)?;
				}
				x += len;
			}
		}
		commands.finish()?;
		literals.finish()
	}

	fn decode_literal<const CHANNELS: usize>(
		symbols: &mut Symbols<'_>,
		neighbors: [[u8; 4]; 3],
		alpha: u8,
	) -> Result<[u8; 4]> {
		let residual = |symbols: &mut Symbols<'_>, context| {
			u8::try_from(symbols.next(context)?).map_err(|_| Error::Invalid)
		};
		if CHANNELS == 1 {
			let [l, n, nw] = neighbors.map(|p| u16::from(p[1]));
			let context = joint_context(0, activity(l, n, nw), 0, u16::from(alpha));
			let green = (predict(l, n, nw) as u8).wrapping_add(residual(symbols, context)?);
			return Ok([green, green, green, alpha]);
		}
		let neighbors = neighbors.map(transform);
		let alpha = if CHANNELS == 4 {
			let (estimate, context) = literal(neighbors, 3);
			(estimate as u8).wrapping_add(residual(symbols, context)?)
		} else {
			alpha
		};
		let (estimate, context) = literal(neighbors, 0);
		let delta = residual(symbols, joint_context(0, context, 0, u16::from(alpha)))?;
		let g = (estimate as u8).wrapping_add(delta);
		let (r, rc) = literal(neighbors, 1);
		let (b, bc) = literal(neighbors, 2);
		let origin = 255 - u16::from(g);
		let decode =
			|estimate: u16, delta: u8| (estimate.saturating_sub(origin).min(255) as u8).wrapping_add(delta);
		let r = decode(r, residual(symbols, joint_context(1, rc, u16::from(delta), 0))?);
		let b = decode(b, residual(symbols, joint_context(2, bc, u16::from(delta), 0))?);
		Ok([r, g, b, alpha])
	}
}

#[test]
fn transfer_guards() {
	let mut raw = Vec::new();
	for i in 0..257u32 * 263 {
		let v = i.wrapping_mul(0x9e37_79b1).to_le_bytes();
		raw.extend_from_slice(&[v[1], v[2], v[3], 255]);
	}
	assert!(continuous(&raw, 257));
	*raw.last_mut().unwrap() = 0;
	assert!(!continuous(&raw, 257));
	for (i, p) in raw.chunks_exact_mut(4).enumerate() {
		p.copy_from_slice(&[i as u8, 0, 0, 255]);
	}
	assert!(!continuous(&raw, 257));
	raw.fill(255);
	assert!(!continuous(&raw, 257));
	assert!(!continuous(&raw[..4], 1));
	for (i, p) in raw.chunks_exact_mut(4).enumerate() {
		let rgb = ((i % 509) as u32).wrapping_mul(0x9e37_79b1).to_le_bytes();
		p.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
	}
	assert!(!continuous(&raw, 257));
}

pub(crate) mod palette {
	use crate::{CRC_POWERS, Error, Result, byte, crc, crc_combine, crc_product, repeat, reserved, take};

	const ABOVE: usize = 15;

	fn index(palette: &mut Vec<[u8; 4]>, pixel: [u8; 4]) -> Option<usize> {
		if let Some(i) = palette.iter().position(|&value| value == pixel) {
			return Some(i);
		}
		let i = palette.len();
		if i == ABOVE {
			return None;
		}
		palette.push(pixel);
		Some(i)
	}

	fn write_run(out: &mut Vec<u8>, symbol: usize, count: usize) {
		out.push(((symbol as u8) << 4) | ((count - 1).min(15) as u8));
		if count >= 16 {
			let mut extra = count - 16;
			while extra >= 128 {
				out.push(extra as u8 | 128);
				extra >>= 7;
			}
			out.push(extra as u8);
		}
	}

	fn run_count(source: &mut &[u8], token: u8) -> Result<usize> {
		let mut count = usize::from(token & 15) + 1;
		if count != 16 {
			return Ok(count);
		}
		for shift in (0..usize::BITS).step_by(7) {
			let value = byte(source)?;
			let amount = usize::from(value & 127);
			if amount > usize::MAX >> shift {
				return Err(Error::Invalid);
			}
			count = count.checked_add(amount << shift).ok_or(Error::Invalid)?;
			if value < 128 {
				return Ok(count);
			}
		}
		Err(Error::Invalid)
	}

	pub(crate) fn encode(raw: &[u8], width: usize) -> Result<Option<Vec<u8>>> {
		let pixels = raw.as_chunks::<4>().0;
		let mut palette = reserved(ABOVE)?;
		for &pixel in pixels.iter().step_by(pixels.len().div_ceil(256).max(1)) {
			if index(&mut palette, pixel).is_none() {
				return Ok(None);
			}
		}
		let mut stream = reserved(pixels.len().checked_add(1 + 4 * ABOVE).ok_or(Error::Limit)?)?;
		stream.resize(1 + 4 * ABOVE, 0);
		let mut i = 0;
		while i < pixels.len() {
			let (symbol, len) = if i >= width
				&& pixels.len() - i >= 2
				&& pixels[i..i + 2] == pixels[i - width..i - width + 2]
			{
				(ABOVE, repeat::common_prefix(&raw[4 * i..], &raw[4 * (i - width)..]))
			} else {
				let Some(color) = index(&mut palette, pixels[i]) else {
					return Ok(None);
				};
				(color, pixels[i..].iter().take_while(|&&p| p == pixels[i]).count())
			};
			write_run(&mut stream, symbol, len);
			i += len;
		}
		let header = 1 + 4 * palette.len();
		stream[0] = palette.len() as u8;
		stream[1..header].copy_from_slice(palette.as_flattened());
		let stop = stream.len() - (1 + 4 * ABOVE - header);
		stream.copy_within(1 + 4 * ABOVE.., header);
		stream.truncate(stop);
		Ok(Some(stream))
	}

	pub(crate) fn decode(mut input: &[u8], rgba: &mut [u8], width: usize) -> Result<()> {
		let count = usize::from(byte(&mut input)?);
		if !(1..=ABOVE).contains(&count) {
			return Err(Error::Invalid);
		}
		let (palette, mut runs) = input.split_at_checked(count * 4).ok_or(Error::Invalid)?;
		let palette = palette.as_chunks::<4>().0;
		let (pixels, tail) = rgba.as_chunks_mut::<4>();
		if !tail.is_empty() {
			return Err(Error::Invalid);
		}
		let mut at = 0;
		while at < pixels.len() {
			let token = byte(&mut runs)?;
			let symbol = usize::from(token >> 4);
			let len = run_count(&mut runs, token)?;
			if symbol == ABOVE {
				repeat::copy_span(pixels, at, len, width)?;
			} else {
				let color = *palette.get(symbol).ok_or(Error::Invalid)?;
				pixels[at..].get_mut(..len).ok_or(Error::Invalid)?.fill(color);
			}
			at += len;
		}
		if !runs.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(())
	}

	pub(crate) const TOGGLE_BAND: u8 = 24;

	pub(crate) fn occupancy(values: &[u8]) -> u8 {
		values.iter().enumerate().fold(0, |mask, (i, &value)| mask | (u8::from(value != 0) << i))
	}

	pub(crate) fn encode_toggles(raw: &[u8], colors: [[u8; 4]; 2]) -> Result<Vec<u8>> {
		let pixels = raw.as_chunks::<4>().0;
		let mut edges = reserved(pixels.len().div_ceil(8))?;
		let mut counts = [0usize; 256];
		let mut ink = false;
		for group in pixels.chunks(8) {
			let mut mask = 0;
			for (i, &pixel) in group.iter().enumerate() {
				let next = pixel == colors[1];
				mask |= u8::from(next != ink) << i;
				ink = next;
			}
			counts[usize::from(mask)] += 1;
			edges.push(mask);
		}
		let mut ranked: [u8; 255] = std::array::from_fn(|i| (i + 1) as u8);
		ranked.sort_unstable_by_key(|&value| (std::cmp::Reverse(counts[usize::from(value)]), value));
		let present = edges.len() - counts[0];
		let (bits, dict_len, coded_bytes, literal_bytes) = (0..=6)
			.map(|bits| {
				let dict_len = (1usize << bits) - 1;
				let coded_bytes = (present * bits).div_ceil(8);
				let covered = ranked[..dict_len].iter().map(|&value| counts[usize::from(value)]).sum::<usize>();
				(bits, dict_len, coded_bytes, present - covered)
			})
			.min_by_key(|&(_, dict, codes, literals)| dict + codes + literals)
			.ok_or(Error::Invalid)?;
		let groups = edges.len().div_ceil(8);
		let mut masks = reserved(groups)?;
		masks.extend(edges.chunks(8).map(occupancy));
		let top_len = groups.div_ceil(8);
		let masks_len = masks.iter().filter(|&&mask| mask != 0).count();
		let mut out = reserved(10 + dict_len + top_len + masks_len + coded_bytes + literal_bytes)?;
		out.extend_from_slice(&[TOGGLE_BAND, bits as u8]);
		out.extend_from_slice(colors.as_flattened());
		out.extend_from_slice(&ranked[..dict_len]);
		out.extend(masks.chunks(8).map(occupancy));
		out.extend(masks.into_iter().filter(|&mask| mask != 0));
		let start = out.len();
		out.resize(start + coded_bytes, 0);
		let mut rank = [dict_len as u8; 256];
		for (i, &value) in ranked[..dict_len].iter().enumerate() {
			rank[usize::from(value)] = i as u8;
		}
		for (i, value) in edges.into_iter().filter(|&value| value != 0).enumerate() {
			let token = rank[usize::from(value)];
			let at = i * bits;
			let offset = at & 7;
			if bits != 0 {
				out[start + at / 8] |= token << offset;
				if offset + bits > 8 {
					out[start + at / 8 + 1] |= token >> (8 - offset);
				}
			}
			if usize::from(token) == dict_len {
				out.push(value);
			}
		}
		Ok(out)
	}

	fn pixel_masks(mut edges: u8) -> u8 {
		edges ^= edges << 1;
		edges ^= edges << 2;
		edges ^ (edges << 4)
	}

	const fn crc_shift_by_32() -> [[u32; 256]; 4] {
		let mut table = [[0; 256]; 4];
		let mut i = 0;
		while i < 4 * 256 {
			table[i / 256][i % 256] = crc_product(CRC_POWERS[5], ((i % 256) as u32) << (8 * (i / 256)));
			i += 1;
		}
		table
	}

	const SHIFT_32: [[u32; 256]; 4] = crc_shift_by_32();

	fn append_eight(first: u32, second: u32) -> u32 {
		let [a, b, c, d] = first.to_le_bytes().map(usize::from);
		SHIFT_32[0][a] ^ SHIFT_32[1][b] ^ SHIFT_32[2][c] ^ SHIFT_32[3][d] ^ second
	}

	fn fill_span<const PIXELS: usize, const HASH: bool>(
		out: &mut [[u8; 4]],
		color: [u8; 4],
		previous: u32,
		whole: u32,
	) -> u32 {
		out.fill(color);
		if !HASH {
			return 0;
		}
		let bytes = out.as_flattened();
		if out.len() == PIXELS {
			if PIXELS == 8 { append_eight(previous, whole) } else { crc_combine(previous, whole, PIXELS * 4) }
		} else {
			crc_combine(previous, crc(bytes), bytes.len())
		}
	}

	pub(crate) fn decode_toggles<const HASH: bool>(mut source: &[u8], rgba: &mut [u8]) -> Result<u32> {
		let bits = usize::from(byte(&mut source)?);
		if bits > 6 {
			return Err(Error::Invalid);
		}
		let mask = (1usize << bits) - 1;
		let colors = take(&mut source, 8)?.as_chunks::<4>().0;
		let palette = take(&mut source, mask)?;
		let table: [[[u8; 4]; 8]; 256] = std::array::from_fn(|i| std::array::from_fn(|j| colors[(i >> j) & 1]));
		// the same byte gives us 8 pixels and their crc
		// so we can combine crcs without reading the pixels again
		let checks = if HASH { table.each_ref().map(|pixels| crc(pixels.as_flattened())) } else { [0; 256] };
		let uniform64 = if HASH {
			[0u8, 255].map(|i| crc([table[usize::from(i)]; 8].as_flattened().as_flattened()))
		} else {
			[0; 2]
		};
		let uniform512 = if HASH {
			uniform64.map(|hash| (0..8).fold(0, |prev, _| crc_combine(prev, hash, 256)))
		} else {
			[0; 2]
		};
		let pixels = rgba.as_chunks_mut::<4>().0;
		let top = take(&mut source, pixels.len().div_ceil(512))?;
		let mut occupancy = take(&mut source, top.iter().map(|x| x.count_ones() as usize).sum())?;
		let codes_len = (occupancy.iter().map(|x| x.count_ones() as usize).sum::<usize>() * bits).div_ceil(8);
		let codes = take(&mut source, codes_len)?;
		let mut bit = 0;
		let mut ink = 0;
		let mut computed = 0;
		for (&block, batch) in top.iter().zip(pixels.chunks_mut(512)) {
			if block == 0 {
				computed = fill_span::<512, HASH>(batch, colors[ink], computed, uniform512[ink]);
				continue;
			}
			for (group, span) in batch.chunks_mut(64).enumerate() {
				if block & (1 << group) == 0 {
					computed = fill_span::<64, HASH>(span, colors[ink], computed, uniform64[ink]);
					continue;
				}
				let leaf = byte(&mut occupancy)?;
				if span.len().div_ceil(8) < 8 && leaf >> span.len().div_ceil(8) != 0 {
					return Err(Error::Invalid);
				}
				for (i, out) in span.chunks_mut(8).enumerate() {
					if leaf & (1 << i) == 0 {
						computed = fill_span::<8, HASH>(out, colors[ink], computed, checks[ink * 255]);
						continue;
					}
					let code = if bits == 0 {
						0
					} else {
						let offset = bit & 7;
						let mut code = usize::from(codes[bit / 8]) >> offset;
						if offset + bits > 8 {
							code |= usize::from(codes[bit / 8 + 1]) << (8 - offset);
						}
						bit += bits;
						code & mask
					};
					let edges = if code == mask { byte(&mut source)? } else { palette[code] };
					let expanded = usize::from(pixel_masks(edges) ^ (0u8.wrapping_sub(ink as u8)));
					out.copy_from_slice(&table[expanded][..out.len()]);
					if HASH {
						computed = if out.len() == 8 {
							append_eight(computed, checks[expanded])
						} else {
							let bytes = out.as_flattened();
							crc_combine(computed, crc(bytes), bytes.len())
						};
					}
					ink = expanded >> 7;
				}
			}
		}
		if !source.is_empty() || !occupancy.is_empty() || bit.div_ceil(8) != codes.len() {
			return Err(Error::Invalid);
		}
		Ok(computed)
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn toggle_groups_preserve_pixels_and_raster_checksum() {
			let colors = [[217, 9, 63, 0], [16, 155, 200, 255]];
			for len in [1, 7, 8, 9, 63, 64, 65, 511, 512, 513, 4093] {
				let rgba: Vec<u8> = (0..len)
					.flat_map(|i| {
						let bits = (i / 8) as u8;
						let ink = usize::from((i / 512) % 2 == 0 && bits & (1 << (i % 8)) != 0);
						colors[ink]
					})
					.collect();
				let packet = encode_toggles(&rgba, colors).unwrap();
				let mut decoded = vec![0; rgba.len()];
				assert_eq!(decode_toggles::<true>(&packet[1..], &mut decoded).unwrap(), crc(&rgba));
				assert_eq!(decoded, rgba);
			}
		}
	}
}

pub(crate) mod indexed {
	use std::collections::HashMap;

	use crate::{
		Error, Result, byte, compact_child, decode_raster, encode_spatial, filled, repeat, reserved, take, word,
	};

	pub(crate) const LAYOUT: u32 = u32::MAX - 8;
	const COLORS: usize = 256;

	pub(crate) fn encode(
		raw: &[u8],
		width: u32,
		height: u32,
		workers: usize,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let pixels = raw.as_chunks::<4>().0;
		if !(64..=1 << 22).contains(&pixels.len()) || limit < 12 {
			return Ok(None);
		}

		if pixels.len() >= crate::FIT_PIXELS
			&& pixels.iter().all(|p| p[0] == p[1] && p[1] == p[2] && p[3] == pixels[0][3])
		{
			return Ok(None);
		}
		let mut palette = reserved(COLORS)?;
		let mut assigned = HashMap::new();
		assigned.try_reserve(COLORS).map_err(|_| Error::Allocation)?;
		let mut indices = reserved(pixels.len().min(4096))?;
		for pixel in pixels {
			let index = if let Some(&index) = assigned.get(pixel) {
				index
			} else {
				let Ok(index) = u8::try_from(palette.len()) else {
					return Ok(None);
				};
				assigned.insert(*pixel, index);
				palette.push(*pixel);
				index
			};
			if indices.len() == indices.capacity() {
				indices.try_reserve(1).map_err(|_| Error::Allocation)?;
			}
			indices.push(index);
		}
		if palette.len() < 2 {
			return Ok(None);
		}
		let alpha = palette[0][3];
		let constant = palette.iter().all(|pixel| pixel[3] == alpha);
		let channels = if constant { 3 } else { 4 };
		let overhead = 2 + usize::from(constant) + channels * palette.len();
		if overhead + 4 >= limit {
			return Ok(None);
		}

		let mut order = reserved(palette.len())?;
		order.extend(0..palette.len());
		order.sort_unstable_by_key(|&color| {
			let [r, g, b, a] = palette[color].map(u32::from);
			(a, 77 * r + 150 * g + 29 * b, color)
		});
		let alternate = graph_order(&order, &indices, width as usize)?;
		let mut best: Option<(Vec<u8>, Vec<usize>)> = None;
		let mut gray = filled(raw.len(), 255u8)?;
		for order in [Some(order), alternate].into_iter().flatten() {
			let mut rank = [0; COLORS];
			for (label, &index) in order.iter().enumerate() {
				rank[index] = label as u8;
			}
			for (pixel, &index) in gray.as_chunks_mut::<4>().0.iter_mut().zip(&indices) {
				let value = rank[usize::from(index)];
				*pixel = [value, value, value, 255];
			}
			let mut packet = compact_child(encode_spatial(width, height, &gray, workers, 0)?);
			if repeat::should_offer(&gray, width as usize)
				&& let Some(span) = repeat::encode(&gray, width as usize)?
				&& span.len() + 4 < packet.len()
			{
				packet.clear();
				packet.extend_from_slice(&repeat::LAYOUT.to_le_bytes());
				packet.extend_from_slice(&span);
			}
			let limit = best.as_ref().map_or(limit - overhead, |(data, _)| data.len());
			if packet.len() < limit {
				best = Some((packet, order));
			}
		}
		let Some((packet, order)) = best else {
			return Ok(None);
		};
		let mut body = reserved(overhead + packet.len())?;
		body.extend_from_slice(&[(palette.len() - 1) as u8, u8::from(constant)]);
		if constant {
			body.push(alpha);
		}
		for color in order {
			body.extend_from_slice(&palette[color][..channels]);
		}
		body.extend_from_slice(&packet);
		Ok(Some(body))
	}

	fn graph_order(start: &[usize], indices: &[u8], width: usize) -> Result<Option<Vec<usize>>> {
		let n = start.len();
		if n < 3 {
			return Ok(None);
		}
		let mut counts = filled(n * n, 0u32)?;
		let mut connect = |a: u8, b: u8| {
			let (a, b) = (usize::from(a), usize::from(b));
			if a != b {
				counts[a * n + b] += 1;
				counts[b * n + a] += 1;
			}
		};
		for row in indices.chunks_exact(width) {
			for pair in row.windows(2) {
				connect(pair[0], pair[1]);
			}
		}
		for (&a, &b) in indices.iter().zip(&indices[width..]) {
			connect(a, b);
		}
		let mut degree = [0.0; COLORS];
		let mut edges = reserved(n * n)?;
		let mut offsets = [0; COLORS + 1];
		for (i, row) in counts.chunks_exact(n).enumerate() {
			let total = row.iter().sum::<u32>();
			if total == 0 {
				return Ok(None);
			}
			degree[i] = f64::from(total);
			for (j, &count) in row.iter().enumerate().filter(|(_, c)| **c != 0) {
				edges.push((j, f64::from(count) / (2.0 * degree[i])));
			}
			offsets[i + 1] = edges.len();
		}
		let mass: f64 = degree.iter().sum();
		let mut value = [0.0; COLORS];
		let mut next = [0.0; COLORS];
		for (rank, &color) in start.iter().enumerate() {
			value[color] = rank as f64;
		}
		for _ in 0..16 {
			for i in 0..n {
				next[i] = 0.5 * value[i]
					+ edges[offsets[i]..offsets[i + 1]]
						.iter()
						.map(|&(j, weight)| weight * value[j])
						.sum::<f64>();
			}
			let center = next.iter().zip(degree).map(|(x, d)| x * d).sum::<f64>() / mass;
			let scale = next[..n].iter().map(|x| (x - center).abs()).fold(0.0, f64::max);
			if scale == 0.0 {
				return Ok(None);
			}
			for i in 0..n {
				value[i] = (next[i] - center) / scale;
			}
		}
		let mut order = reserved(n)?;
		order.extend_from_slice(start);
		order.sort_unstable_by(|&a, &b| value[a].total_cmp(&value[b]).then(a.cmp(&b)));
		Ok((order != start).then_some(order))
	}

	pub(crate) fn decode(
		mut source: &[u8],
		width: u32,
		height: u32,
		bytes: usize,
		workers: usize,
	) -> Result<Vec<u8>> {
		let count = usize::from(byte(&mut source)?) + 1;
		let alpha = match byte(&mut source)? {
			0 => None,
			1 => Some(byte(&mut source)?),
			_ => return Err(Error::Invalid),
		};
		let channels = if alpha.is_some() { 3 } else { 4 };
		let data = take(&mut source, count * channels)?;
		let mut table = [[0; 4]; COLORS];
		for (color, bytes) in table.iter_mut().zip(data.chunks_exact(channels)) {
			color[..channels].copy_from_slice(bytes);
			if let Some(alpha) = alpha {
				color[3] = alpha;
			}
		}
		let layout = word(&mut source)?;
		let mut rgba = filled(bytes, 0)?;
		decode_raster::<false>(source, &mut rgba, width, height, layout, workers)?;
		for pixel in rgba.as_chunks_mut::<4>().0 {
			let index = usize::from(pixel[0]);
			*pixel = *table[..count].get(index).ok_or(Error::Invalid)?;
		}
		Ok(rgba)
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn indexed_raster_preserves_256_distinct_colors_and_alpha() {
			let (width, height) = (257, 5);
			let mut pixels = Vec::new();
			for index in 0..width * height {
				let i = index as u8;
				pixels.extend_from_slice(&[255 - i, i, i.wrapping_mul(19), i]);
			}
			let packet = encode(&pixels, width, height, 4, usize::MAX).unwrap().unwrap();
			assert_eq!(decode(&packet, width, height, pixels.len(), 1).unwrap(), pixels);
			assert!(decode(&packet[..packet.len() - 1], width, height, pixels.len(), 1).is_err());
			pixels[..4].copy_from_slice(&[7, 77, 19, 0]);
			assert!(encode(&pixels, width, height, 1, usize::MAX).unwrap().is_none());
		}
	}
}
