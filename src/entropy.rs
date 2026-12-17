use crate::{
	Error, FIT_PIXELS, JOINT, LOWER, ROW_STREAMS, Result, SCALE, STATE_BYTES, SYMBOLS, UPPER, filled,
	joint_pixel, put_small, read_model_entries, regions, reserved, small, take, word, write_model,
};

#[derive(Clone, Copy, Default)]
pub(crate) struct Interval {
	start: u16,
	pub(crate) frequency: u16,
}

pub(crate) type Histogram = [u32; SYMBOLS];
pub(crate) type Model = [Interval; SYMBOLS];

pub(crate) fn normalize_model(counts: &Histogram) -> (Model, u32) {
	let total: u64 = counts.iter().map(|&n| u64::from(n)).sum();
	let used = counts.iter().filter(|&&n| n != 0).count() as u32;
	let mut model = [Interval::default(); SYMBOLS];
	if used == 0 {
		model[0].frequency = SCALE as u16;
	} else {
		marginal_frequencies::assign(counts, total, used as usize, &mut model);
	}
	let mut start = 0;
	for interval in &mut model {
		if interval.frequency != 0 {
			interval.start = start;
			start += interval.frequency;
		}
	}
	(model, used)
}

pub(crate) fn read_model_with_limit<const MAX_SYMBOL: usize>(
	source: &mut &[u8],
) -> Result<[u32; SCALE as usize]> {
	let mut table = [0; SCALE as usize];
	let mut allowed = true;
	read_model_entries(source, |symbol, start, frequency| {
		allowed &= symbol <= MAX_SYMBOL;
		fill_decode_model(&mut table, symbol, start, frequency);
	})?;
	allowed.then_some(table).ok_or(Error::Invalid)
}

pub(crate) fn fill_decode_model(
	table: &mut [u32; SCALE as usize],
	symbol: usize,
	start: usize,
	frequency: usize,
) {
	let slots = &mut table[start..start + frequency];
	{
		let fixed = symbol as u32 | (frequency as u32) << 20;
		for (offset, slot) in slots.iter_mut().enumerate() {
			*slot = fixed | (offset as u32) << 9;
		}
	}
}

pub(crate) fn reverse_planes(events: &[u16], channels: usize) -> impl Iterator<Item = u16> {
	(0..channels).rev().flat_map(move |channel| events.iter().skip(channel).step_by(channels).rev().copied())
}

pub(crate) fn pack_events(prefix: &[u8], histograms: &[Histogram], events: &[u16]) -> Result<Vec<u8>> {
	EventEncoder::new(prefix, histograms)?.pack(events.len(), events.iter().rev().copied())
}

pub(crate) const COST_UNIT: u64 = 1 << 12;
pub(crate) const COST: [u16; SCALE as usize + 1] = symbol_costs();
// the quotient is at least 32 so each step is off by at most
// log2(33/32) bits plus rounding
const RATE_ERROR: u64 = 192;

const RATE_ERROR_BY_FREQUENCY: [u8; SCALE as usize + 1] = {
	let mut errors = [0; SCALE as usize + 1];
	let mut f = 1;
	let scale = SCALE as u64;
	while f <= scale {
		// without a refill the relative error is at most f * (scale - f) / (scale * LOWER)
		errors[f as usize] = (3 * COST_UNIT * f * (scale - f)).div_ceil(2 * scale * LOWER) as u8;
		f += 1;
	}
	errors
};

static FLOOR_RECIPROCALS: [u64; SCALE as usize + 1] = {
	let mut reciprocals = [0; SCALE as usize + 1];
	let mut frequency = 1;
	while frequency < reciprocals.len() {
		reciprocals[frequency] = u64::MAX / frequency as u64;
		frequency += 1;
	}
	reciprocals
};

pub(crate) fn rans_quotient(state: u64, frequency: usize) -> u64 {
	let reciprocal = FLOOR_RECIPROCALS[frequency];
	((u128::from(state + 1) * u128::from(reciprocal)) >> 64) as u64
}

#[cfg(test)]
#[inline]
fn write_rans_symbol(bytes: &mut Vec<u8>, mut state: u64, interval: Interval) -> u64 {
	let frequency = u64::from(interval.frequency);
	if state >= (UPPER / u64::from(SCALE)) * frequency {
		bytes.extend_from_slice(&(state as u16).to_be_bytes());
		state >>= 16;
	}
	let quotient = rans_quotient(state, usize::from(interval.frequency));
	state + quotient * (u64::from(SCALE) - frequency) + u64::from(interval.start)
}

const fn symbol_costs() -> [u16; SCALE as usize + 1] {
	const PRECISION: u64 = 1 << 24;
	const LN_2_UPPER: u64 = 11_629_081;
	let mut costs = [0; SCALE as usize + 1];
	let mut frequency = 1;
	while frequency <= SCALE {
		let power = frequency.next_power_of_two();
		let ratio = (power - frequency) as u64 * PRECISION / (power + frequency) as u64;
		let square = ratio * ratio / PRECISION;
		let mut term = ratio;
		let mut sum = 0;
		let mut odd = 1;
		while odd <= 9 {
			sum += term / odd;
			term = term * square / PRECISION;
			odd += 2;
		}
		costs[frequency as usize] =
			((SCALE.ilog2() - power.ilog2()) as u64 * COST_UNIT + 2 * sum * COST_UNIT / LN_2_UPPER) as u16;
		frequency += 1;
	}
	costs
}

pub(crate) struct EventEncoder {
	pub(crate) bytes: Vec<u8>,
	models: Vec<Model>,
	pub(crate) cost: u64,
	rate_error: u64,
}

impl EventEncoder {
	pub(crate) fn new(prefix: &[u8], histograms: &[Histogram]) -> Result<Self> {
		let table_bytes = histograms
			.iter()
			.map(|counts| 2 + 4 * counts.iter().filter(|&&n| n != 0).count().max(1))
			.sum::<usize>();
		let mut bytes = reserved(prefix.len() + table_bytes)?;
		bytes.extend_from_slice(prefix);
		let mut models = reserved(histograms.len())?;
		let mut cost = 0;
		let mut rate_error = 0;
		for counts in histograms {
			let (model, used) = normalize_model(counts);
			write_model(&model, used, &mut bytes);
			cost += model
				.iter()
				.zip(counts)
				.map(|(interval, &samples)| {
					let frequency = usize::from(interval.frequency);
					rate_error += u64::from(samples) * u64::from(RATE_ERROR_BY_FREQUENCY[frequency]);
					u64::from(samples) * u64::from(COST[frequency])
				})
				.sum::<u64>();
			models.push(model);
		}
		Ok(Self { bytes, models, cost, rate_error })
	}

	pub(crate) fn append_tables(&mut self, tables: &Self) -> Result<()> {
		self.bytes.try_reserve(tables.bytes.len()).map_err(|_| Error::Allocation)?;
		self.models.try_reserve(tables.models.len()).map_err(|_| Error::Allocation)?;
		self.bytes.extend_from_slice(&tables.bytes);
		self.models.extend_from_slice(&tables.models);
		self.cost += tables.cost;
		self.rate_error += tables.rate_error;
		Ok(())
	}

	fn min_refill_bytes(&self, states: usize) -> usize {
		let terminal = states as u64 * 16 * COST_UNIT;
		let cost = self.cost.saturating_sub(self.rate_error.saturating_add(terminal));
		2 * cost.div_ceil(16 * COST_UNIT + RATE_ERROR) as usize
	}

	pub(crate) fn lower_bound(&self) -> usize {
		self.bytes.len() + 4 * STATE_BYTES + self.min_refill_bytes(4)
	}

	pub(crate) fn row_size_lower_bound(&self) -> usize {
		self.bytes.len() + ROW_STREAMS * (4 + 4 * STATE_BYTES) + self.min_refill_bytes(ROW_STREAMS * 4)
	}

	pub(crate) fn row_size_estimate(&self) -> u64 {
		self.bytes.len() as u64 * 8 * COST_UNIT + self.cost
	}

	pub(crate) fn payload_bound(&self, count: usize) -> Result<usize> {
		let cost = (count as u64)
			.checked_mul(4)
			.and_then(|rounding| rounding.checked_add(self.rate_error))
			.and_then(|slack| self.cost.checked_add(slack))
			.ok_or(Error::Limit)?;
		usize::try_from(4 * STATE_BYTES as u64 + 2 * cost.div_ceil(16 * COST_UNIT - RATE_ERROR))
			.map_err(|_| Error::Limit)
	}

	pub(crate) fn pack(mut self, count: usize, reversed: impl Iterator<Item = u16>) -> Result<Vec<u8>> {
		self.bytes.try_reserve_exact(self.payload_bound(count)?).map_err(|_| Error::Allocation)?;
		self.write_stream::<4>(count, reversed);
		Ok(self.bytes)
	}

	pub(crate) fn pack_rows(
		self,
		events: &[u16],
		width: usize,
		channels: usize,
		clear_bits: u16,
	) -> Result<Vec<u8>> {
		self.pack_rows_at(events, width, channels, clear_bits, 0)
	}

	pub(crate) fn pack_rows_at(
		mut self,
		events: &[u16],
		width: usize,
		channels: usize,
		clear_bits: u16,
		header_offset: usize,
	) -> Result<Vec<u8>> {
		self.bytes[header_offset] |= JOINT;
		self.pack_lanes::<4>(events.len(), |encoder, lane| {
			let (count, reversed) = Self::reverse_lane(events, width, channels, lane);
			encoder.write_stream::<4>(count, reversed.map(|event| event & !clear_bits));
		})
	}

	fn reverse_lane(
		events: &[u16],
		width: usize,
		channels: usize,
		lane: usize,
	) -> (usize, impl Iterator<Item = &u16>) {
		let stride = width * channels;
		let rows = events.chunks_exact(stride).skip(lane).step_by(ROW_STREAMS);
		let count = rows.len() * stride;
		let reversed = (0..channels).rev().flat_map(move |c| {
			rows.clone().rev().flat_map(move |row| row.iter().skip(c).step_by(channels).rev())
		});
		(count, reversed)
	}

	fn pack_lanes<const STATES: usize>(
		mut self,
		count: usize,
		mut write: impl FnMut(&mut Self, usize),
	) -> Result<Vec<u8>> {
		let extra = ROW_STREAMS * (4 + STATES * STATE_BYTES);
		let capacity = self.payload_bound(count)?.checked_add(extra).ok_or(Error::Limit)?;
		self.bytes.try_reserve_exact(capacity).map_err(|_| Error::Allocation)?;
		for lane in 0..ROW_STREAMS {
			let start = self.bytes.len();
			self.bytes.extend_from_slice(&[0; 4]);
			write(&mut self, lane);
			let length = u32::try_from(self.bytes.len() - start - 4).map_err(|_| Error::Limit)?;
			self.bytes[start..start + 4].copy_from_slice(&length.to_le_bytes());
		}
		Ok(self.bytes)
	}

	pub(crate) fn pack_joint_rows(
		mut self,
		plain: &[u16],
		flags: &[u8],
		width: usize,
		count: usize,
	) -> Result<Vec<u8>> {
		self.bytes[0] |= regions::FLAG;
		self.pack_lanes::<1>(count, |encoder, lane| {
			let rows = plain.chunks_exact(width * 3).zip(flags.chunks_exact(width));
			let reversed = rows.skip(lane).step_by(ROW_STREAMS).rev().flat_map(|(pixels, flags)| {
				pixels
					.chunks_exact(3)
					.zip(flags.iter().copied())
					.rev()
					.flat_map(|(pixel, state)| joint_pixel(pixel, state).rev())
			});
			encoder.write_stream::<1>(count, reversed);
		})
	}

	pub(crate) fn pack_generated_rows(
		mut self,
		size: usize,
		width: usize,
		offset: usize,
		mut generate: impl FnMut(usize, usize, &mut [u16]),
	) -> Result<Vec<u8>> {
		let height = size / (width * 3);
		self.bytes[offset] |= JOINT;
		let mut row = filled(width, 0u16)?;
		self.pack_lanes::<4>(size, |encoder, lane| {
			let models = &encoder.models;
			let interval = |code: u16| models[usize::from(code >> 9)][usize::from(code & 511)];
			let bytes = &mut encoder.bytes;
			let start = bytes.len();
			bytes.extend_from_slice(&[0; 4 * STATE_BYTES]);
			let rows =
				(0..3).rev().flat_map(|c| (lane..height).step_by(ROW_STREAMS).rev().map(move |y| (y, c)));
			let state = staged_raster_write::generated(bytes, rows, &mut row, interval, &mut generate);
			let (header, payload) = bytes[start..].split_at_mut(4 * STATE_BYTES);
			payload.reverse();
			for (slot, value) in header.chunks_exact_mut(STATE_BYTES).zip(state.into_iter().rev()) {
				slot.copy_from_slice(&value.to_le_bytes()[..STATE_BYTES]);
			}
		})
	}

	fn write_stream<const STATES: usize>(&mut self, count: usize, reversed: impl Iterator<Item = u16>) {
		let intervals = reversed.map(|event| self.models[usize::from(event >> 9)][usize::from(event & 511)]);
		Self::write_intervals::<STATES, 1>(&mut self.bytes, count, intervals);
	}

	fn write_intervals<const STATES: usize, const EVENTS: usize>(
		bytes: &mut Vec<u8>,
		count: usize,
		reversed: impl Iterator<Item = Interval>,
	) {
		if STATES == 4 && EVENTS == 1 {
			staged_raster_write::intervals(bytes, count, reversed);
			return;
		}
		let mut state = [LOWER; 4];
		let offset = bytes.len();
		let header = STATES * STATE_BYTES;
		bytes.extend_from_slice(&[0; 4 * STATE_BYTES][..header]);
		for (i, interval) in reversed.enumerate() {
			let f = u64::from(interval.frequency);
			let x = &mut state[if STATES == 1 { 0 } else { (count - 1 - i / EVENTS) & 3 }];
			if *x >= (UPPER / u64::from(SCALE)) * f {
				bytes.extend_from_slice(&(*x as u16).to_be_bytes());
				*x >>= 16;
			}
			{
				let q = rans_quotient(*x, usize::from(interval.frequency));
				*x += q * (u64::from(SCALE) - f) + u64::from(interval.start);
			}
		}
		bytes[offset + header..].reverse();
		for (dest, x) in bytes[offset..offset + header].chunks_exact_mut(STATE_BYTES).zip(state) {
			dest.copy_from_slice(&x.to_le_bytes()[..STATE_BYTES]);
		}
	}

	#[cfg(test)]
	fn write_striped_symbols<S>(
		bytes: &mut Vec<u8>,
		count: usize,
		mut reversed: impl Iterator<Item = S>,
		mut write: impl FnMut(&mut Vec<u8>, u64, S) -> u64,
	) {
		let offset = bytes.len();
		let header = 4 * STATE_BYTES;
		bytes.extend_from_slice(&[0; 4 * STATE_BYTES]);
		let (mut a, mut b, mut c, mut d) = (LOWER, LOWER, LOWER, LOWER);
		while let Some(first) = reversed.next() {
			a = write(bytes, a, first);
			let Some(second) = reversed.next() else { break };
			b = write(bytes, b, second);
			let Some(third) = reversed.next() else { break };
			c = write(bytes, c, third);
			let Some(fourth) = reversed.next() else { break };
			d = write(bytes, d, fourth);
		}
		bytes[offset + header..].reverse();
		let values = [a, b, c, d];
		let phase = count.wrapping_sub(1) & 3;
		for (lane, dest) in bytes[offset..offset + header].chunks_exact_mut(STATE_BYTES).enumerate() {
			let state = values[phase.wrapping_sub(lane) & 3];
			dest.copy_from_slice(&state.to_le_bytes()[..STATE_BYTES]);
		}
	}
}

pub(crate) struct Symbols<'a> {
	models: Vec<[u32; SCALE as usize]>,
	stream: SymbolStream<'a>,
}

impl<'a> Symbols<'a> {
	#[inline(always)]
	pub(crate) fn next_wide_rgb(&mut self, ctx: [usize; 3]) -> Result<[u16; 3]> {
		let ss = &mut self.stream;
		let [a, b, c, w] = ss.state;
		let (a, sa) = SymbolStream::step(&self.models[ctx[0]], a);
		let (b, sb) = SymbolStream::step(&self.models[ctx[1]], b);
		let (c, sc) = SymbolStream::step(&self.models[ctx[2]], c);
		let src = &mut ss.source;
		let (a, b, c) = if let Some(bytes) = src.first_chunk::<6>() {
			let x = usize::from(a < LOWER) * 2;
			let y = usize::from(b < LOWER) * 2;
			let z = usize::from(c < LOWER) * 2;
			let load = |s: u64, i: usize| {
				let t = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
				if s < LOWER { (s << 16) | u64::from(t) } else { s }
			};
			let states = (load(a, 0), load(b, x), load(c, x + y));
			*src = &src[x + y + z..];
			states
		} else {
			(SymbolStream::refill(src, a)?, SymbolStream::refill(src, b)?, SymbolStream::refill(src, c)?)
		};
		ss.state = [w, a, b, c];
		Ok([sa, sb, sc])
	}
	pub(crate) fn open_wide_rgb(mut src: &'a [u8], count: usize) -> Result<Self> {
		let models = Self::read_models::<192>(&mut src, count)?;
		Ok(Self { models, stream: SymbolStream::open::<4>(src)? })
	}

	pub(crate) fn open(mut source: &'a [u8], count: usize) -> Result<Self> {
		let models = Self::read_models::<{ SYMBOLS - 1 }>(&mut source, count)?;
		Ok(Self { models, stream: SymbolStream::open::<4>(source)? })
	}

	pub(crate) fn read_models<const MAX: usize>(
		source: &mut &[u8],
		count: usize,
	) -> Result<Vec<[u32; SCALE as usize]>> {
		let mut models = reserved(count)?;
		for _ in 0..count {
			models.push(read_model_with_limit::<MAX>(source)?);
		}
		Ok(models)
	}

	pub(crate) fn next(&mut self, context: usize) -> Result<u16> {
		self.stream.next(&self.models[context])
	}

	#[inline]
	pub(crate) fn next_dense(&mut self, context: usize) -> Result<u16> {
		self.stream.next_dense(&self.models[context])
	}

	pub(crate) fn next_four_packed(&mut self, contexts: [usize; 4], stop: u16) -> Result<Option<[u16; 4]>> {
		let stream = &mut self.stream;
		let lanes = std::array::from_fn::<_, 4, _>(|i| (stream.lane + i) & 3);
		let steps = std::array::from_fn::<_, 4, _>(|i| {
			SymbolStream::step(&self.models[contexts[i]], stream.state[lanes[i]])
		});
		if steps.iter().any(|&(_, code)| code >= stop) {
			return Ok(None);
		}
		let states = SymbolStream::refill_four(&mut stream.source, steps.map(|step| step.0))?;
		for (lane, state) in lanes.into_iter().zip(states) {
			stream.state[lane] = state;
		}
		Ok(Some(steps.map(|(_, code)| code)))
	}

	pub(crate) fn next_rgb(&mut self, contexts: [usize; 3]) -> Result<[u16; 3]> {
		let start = self.stream.lane;
		let lanes = [start, (start + 1) & 3, (start + 2) & 3];
		let steps: [(u64, u16); 3] =
			std::array::from_fn(|i| SymbolStream::step(&self.models[contexts[i]], self.stream.state[lanes[i]]));
		for (lane, (state, _)) in lanes.into_iter().zip(steps) {
			self.stream.state[lane] = SymbolStream::refill(&mut self.stream.source, state)?;
		}
		self.stream.lane = (start + 3) & 3;
		Ok(steps.map(|(_, symbol)| symbol))
	}

	pub(crate) fn finish(self) -> Result<()> {
		self.stream.finish()
	}
}

#[derive(Default)]
pub(crate) struct SymbolStream<'a> {
	pub(crate) source: &'a [u8],
	pub(crate) state: [u64; 4],
	pub(crate) lane: usize,
}

impl<'a> SymbolStream<'a> {
	pub(crate) fn rows<const STATES: usize>(mut source: &'a [u8]) -> Result<[Self; ROW_STREAMS]> {
		let mut streams: [Self; ROW_STREAMS] = Default::default();
		for stream in &mut streams {
			let length = word(&mut source)? as usize;
			*stream = Self::open::<STATES>(take(&mut source, length)?)?;
		}
		if !source.is_empty() {
			return Err(Error::Invalid);
		}
		Ok(streams)
	}

	fn open<const STATES: usize>(mut source: &'a [u8]) -> Result<Self> {
		let mut state = [LOWER; 4];
		for x in &mut state[..STATES] {
			*x = u64::from(word(&mut source)?);
			if !(LOWER..UPPER).contains(x) {
				return Err(Error::Invalid);
			}
		}
		Ok(Self { source, state, lane: 0 })
	}

	pub(crate) fn next_single(&mut self, model: &[u32; SCALE as usize]) -> Result<u16> {
		let (state, symbol) = Self::step(model, self.state[0]);
		self.state[0] = Self::refill(&mut self.source, state)?;
		Ok(symbol)
	}

	pub(crate) fn next(&mut self, model: &[u32; SCALE as usize]) -> Result<u16> {
		self.next_with(model, Self::refill)
	}

	#[inline(always)]
	pub(crate) fn next_dense(&mut self, model: &[u32; SCALE as usize]) -> Result<u16> {
		self.next_with(model, |source, state| {
			if let Some(bytes) = source.first_chunk::<2>() {
				let next = (state << 16) | u64::from(u16::from_le_bytes(*bytes));
				let need = state < LOWER;
				*source = &source[usize::from(need) * 2..];
				Ok(if need { next } else { state })
			} else {
				SymbolStream::refill(source, state)
			}
		})
	}

	#[inline]
	fn next_with(
		&mut self,
		model: &[u32; SCALE as usize],
		refill: impl FnOnce(&mut &[u8], u64) -> Result<u64>,
	) -> Result<u16> {
		let x = &mut self.state[self.lane];
		self.lane = (self.lane + 1) & 3;
		let (state, symbol) = Self::step(model, *x);
		*x = refill(&mut self.source, state)?;
		Ok(symbol)
	}

	pub(crate) fn step(model: &[u32; SCALE as usize], state: u64) -> (u64, u16) {
		let digit = state as u32 % SCALE;
		let interval = model[digit as usize];
		let position = (interval >> 9) & (SCALE - 1);
		let offset = position;
		let frequency = interval >> 20;
		let next = (state / u64::from(SCALE)) * u64::from(frequency) + u64::from(offset);
		(next, (interval & 511) as u16)
	}

	pub(crate) fn refill(source: &mut &[u8], state: u64) -> Result<u64> {
		if state >= LOWER {
			return Ok(state);
		}
		let (&bytes, rest) = source.split_first_chunk::<2>().ok_or(Error::Invalid)?;
		*source = rest;
		Ok((state << 16) | u64::from(u16::from_le_bytes(bytes)))
	}

	pub(crate) fn refill_four(source: &mut &[u8], states: [u64; 4]) -> Result<[u64; 4]> {
		let needed = states.map(|state| u32::from(state < LOWER));
		let [a, b, c, d] = needed;
		if a | b | c | d == 0 {
			return Ok(states);
		}
		let preview = source.first_chunk::<8>().copied();
		let bytes = take(source, (2 * (a + b + c + d)) as usize)?;
		let word = u64::from_le_bytes(preview.unwrap_or_else(|| {
			let mut packed = [0u8; 8];
			packed[..bytes.len()].copy_from_slice(bytes);
			packed
		}));
		let offsets = [0, a, a + b, a + b + c];
		Ok(std::array::from_fn(|i| {
			let tail = (word >> (16 * offsets[i])) & 65535;
			let mask = 0u64.wrapping_sub(u64::from(needed[i]));
			(states[i] << (16 * needed[i])) | (tail & mask)
		}))
	}

	pub(crate) fn finish(self) -> Result<()> {
		if self.source.is_empty() && self.state == [LOWER; 4] { Ok(()) } else { Err(Error::Invalid) }
	}
}

pub(crate) fn model_price(model: &Model, counts: &Histogram) -> (u64, u64) {
	let mut cost = 0;
	let mut used = 0;
	for (&k, m) in counts.iter().zip(model) {
		used += u32::from(m.frequency != 0);
		cost += u64::from(k) * u64::from(COST[m.frequency as usize]);
	}
	(cost + model_tables::model_size(model, used) as u64 * 8 * COST_UNIT, cost)
}

pub(crate) mod bank {
	use super::*;

	const PERIOD: usize = 8;
	const SIDE: usize = 32;
	const FLAG: u16 = 1024;

	#[derive(Clone, Copy, Default)]
	pub(crate) struct Plane<'a> {
		pub(crate) step: usize,
		pub(crate) repeated: bool,
		cols: usize,
		bits: &'a [u8],
	}

	impl Plane<'_> {
		#[inline]
		pub(crate) fn offset(self, x: usize, y: usize) -> usize {
			if self.step == 0 {
				return 0;
			}
			let i = if self.repeated { (y & 7) * 8 + (x & 7) } else { (y / SIDE) * self.cols + x / SIDE };
			usize::from((self.bits[i >> 3] >> (i & 7)) & 1) * self.step
		}
	}

	fn mask<'a>(src: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
		let bits = take(src, count.div_ceil(8))?;
		if count & 7 != 0 && bits[bits.len() - 1] >> (count & 7) != 0 {
			return Err(Error::Invalid);
		}
		Ok(bits)
	}

	pub(crate) fn read<'a>(
		src: &mut &'a [u8],
		width: usize,
		height: usize,
		count: usize,
	) -> Result<([Plane<'a>; 3], u64)> {
		let mut planes = [Plane::default(); 3];
		let mut rest = *src;
		let tag = small(&mut rest)?;
		if tag < FLAG {
			return Ok((planes, 0));
		}
		if tag >= FLAG + 8 || !(1..=64).contains(&count) {
			return Err(Error::Invalid);
		}
		let mut bytes = [0; 8];
		bytes[..count.div_ceil(8)].copy_from_slice(mask(&mut rest, count)?);
		let selected = u64::from_le_bytes(bytes);
		if selected == 0 {
			return Err(Error::Invalid);
		}
		let cols = width.div_ceil(SIDE);
		let tiles = cols.checked_mul(height.div_ceil(SIDE)).ok_or(Error::Limit)?;
		for (c, plane) in planes.iter_mut().enumerate() {
			let repeated = tag & (1 << c) != 0;
			let bits = mask(&mut rest, if repeated { PERIOD * PERIOD } else { tiles })?;
			*plane = Plane { step: count, repeated, cols, bits };
		}
		*src = rest;
		Ok((planes, selected))
	}

	pub(crate) fn expand(
		src: &mut &[u8],
		selected: u64,
		models: &mut Vec<[u32; SCALE as usize]>,
		limit: usize,
	) -> Result<()> {
		if selected == 0 {
			return Ok(());
		}
		let n = models.len();
		models.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
		for i in 0..n {
			let second = if (selected >> i) & 1 == 0 {
				models[i]
			} else if limit == 255 {
				read_model_with_limit::<255>(src)?
			} else {
				read_model_with_limit::<257>(src)?
			};
			models.push(second);
		}
		Ok(())
	}

	fn mark(values: &[i64], bits: &mut Vec<u8>) {
		for group in values.chunks(8) {
			bits.push(group.iter().enumerate().fold(0, |m, (i, &v)| m | (u8::from(v > 0) << i)));
		}
	}

	fn partition(
		data: &mut [u16],
		width: usize,
		weights: &[i16],
		delta: u16,
		high: &mut [u32],
		bits: &mut Vec<u8>,
	) -> Result<bool> {
		let cols = width.div_ceil(SIDE);
		let mut tiles = filled(cols * (data.len() / width).div_ceil(SIDE), 0i64)?;
		let mut grid = [[0i64; PERIOD]; PERIOD];
		for (y, row) in data.chunks_exact(width).enumerate() {
			let p = &mut grid[y & 7];
			let t = &mut tiles[y / SIDE * cols..][..cols];
			for (chunk, dest) in row.chunks(SIDE).zip(t) {
				let (full, tail) = chunk.as_chunks::<PERIOD>();
				let mut sum = [0i32; PERIOD];
				for group in full {
					for i in 0..PERIOD {
						sum[i] += i32::from(weights[group[i] as usize]);
					}
				}
				for (a, &code) in sum.iter_mut().zip(tail) {
					*a += i32::from(weights[code as usize]);
				}
				for i in 0..PERIOD {
					p[i] += i64::from(sum[i]);
				}
				*dest += i64::from(sum.iter().sum::<i32>());
			}
		}
		let phase = grid.as_flattened();
		let energy = |x: &[i64]| x.iter().map(|v| v.abs()).sum::<i64>();
		let repeated = energy(phase) > energy(&tiles);
		let len = bits.len();
		mark(if repeated { phase } else { &tiles }, bits);
		let labels = &bits[len..];
		if repeated {
			for (y, row) in data.chunks_exact_mut(width).enumerate() {
				let f = labels[y & 7];
				let offsets: [u16; 8] = std::array::from_fn(|i| u16::from((f >> i) & 1) * delta);
				for (x, slot) in row.iter_mut().enumerate() {
					let code = *slot;
					let step = offsets[x & 7];
					if step != 0 {
						high[code as usize] += 1;
					}
					*slot = code + step;
				}
			}
		} else {
			for (y, row) in data.chunks_exact_mut(width).enumerate() {
				for (x, run) in row.chunks_mut(SIDE).enumerate() {
					let i = y / SIDE * cols + x;
					if labels[i >> 3] >> (i & 7) & 1 != 0 {
						for code in run {
							high[*code as usize] += 1;
							*code += delta;
						}
					}
				}
			}
		}
		Ok(repeated)
	}

	fn refine(
		data: &mut [u16],
		width: usize,
		odds: &[i32],
		high: &mut [u32],
		labels: &mut [u8],
		repeated: bool,
	) -> Result<bool> {
		let cols = width.div_ceil(SIDE);
		let mut scores = filled(labels.len() * 8, 0i64)?;
		for (y, row) in data.chunks_exact(width).enumerate() {
			if repeated {
				let v = &mut scores[(y & 7) * 8..][..8];
				for group in row.chunks(8) {
					for (a, &code) in v.iter_mut().zip(group) {
						*a += i64::from(odds[code as usize]);
					}
				}
			} else {
				let bins = &mut scores[y / SIDE * cols..];
				for (dest, run) in bins.iter_mut().zip(row.chunks(SIDE)) {
					*dest += run.iter().map(|&code| i64::from(odds[code as usize])).sum::<i64>();
				}
			}
		}
		let step = high.len() as u16;
		let mut changed = false;
		for (i, score) in scores.into_iter().enumerate() {
			let bit = 1 << (i & 7);
			let up = score > 0;
			if score == 0 || (labels[i >> 3] & bit != 0) == up {
				continue;
			}
			labels[i >> 3] ^= bit;
			changed = true;
			let mut flip = |v: &mut u16| {
				if up {
					high[*v as usize] += 1;
					*v += step;
				} else {
					*v -= step;
					high[*v as usize] -= 1;
				}
			};
			if repeated {
				for row in data.chunks_exact_mut(width).skip(i / 8).step_by(8) {
					row.iter_mut().skip(i & 7).step_by(8).for_each(&mut flip);
				}
			} else {
				let x = i % cols * SIDE;
				for row in data.chunks_exact_mut(width).skip(i / cols * SIDE).take(SIDE) {
					row[x..width.min(x + SIDE)].iter_mut().for_each(&mut flip);
				}
			}
		}
		Ok(changed)
	}

	fn fit(
		models: &mut [Model],
		original: &EventEncoder,
		counts: &[Histogram],
		baseline: &[(u64, u64)],
		high: &[Histogram],
	) -> (u64, u64, u64) {
		let n = counts.len();
		let mut selected = 0u64;
		let mut saving = 0u64;
		let mut payload = original.cost;
		for i in 0..n {
			let upper = &high[i];
			let lower: Histogram = std::array::from_fn(|j| counts[i][j] - upper[j]);
			let (lo, _) = normalize_model(&lower);
			let (hi, _) = normalize_model(upper);
			let (old, base) = baseline[i];
			let (p, x) = model_price(&lo, &lower);
			let (q, y) = model_price(&hi, upper);
			if p + q < old {
				selected |= 1 << i;
				saving += old - p - q;
				payload = payload - base + x + y;
				models[i] = lo;
				models[i + n] = hi;
			} else {
				models[i] = original.models[i];
				models[i + n] = original.models[i];
			}
		}
		(selected, saving, payload)
	}

	fn likelihood(counts: &[Histogram], high: &[Histogram], mut selected: u64) -> Result<Vec<i32>> {
		let shift = counts.len() * SYMBOLS;
		let mut odds = filled(2 * shift, 0i32)?;
		while selected != 0 {
			let i = selected.trailing_zeros() as usize;
			selected &= selected - 1;
			let total = f64::from(counts[i].iter().sum::<u32>());
			let upper = f64::from(high[i].iter().sum::<u32>());
			let lower = total - upper;
			let prior = 32.0;
			for (j, &k) in counts[i].iter().enumerate() {
				if k == 0 {
					continue;
				}
				let common = prior * f64::from(k) / total;
				let p = (f64::from(k - high[i][j]) + common) / (lower + prior);
				let q = (f64::from(high[i][j]) + common) / (upper + prior);
				odds[i * SYMBOLS + j] = (COST_UNIT as f64 * (q / p).log2()).round() as i32;
			}
		}
		odds.copy_within(..shift, shift);
		Ok(odds)
	}

	pub(crate) fn pack(
		mut original: EventEncoder,
		prefix: usize,
		counts: &[Histogram],
		size: usize,
		width: usize,
		offset: usize,
		generate: &mut dyn FnMut(usize, usize, &mut [u16]),
	) -> Result<Vec<u8>> {
		let n = counts.len();
		let pixels = size / 3;
		let height = pixels / width;
		if n > 64 || pixels < FIT_PIXELS {
			return original.pack_generated_rows(size, width, offset, generate);
		}
		let shift = n * SYMBOLS;
		let mut baseline = reserved(n)?;
		let mut weights = filled(shift, 0i16)?;
		for ((dest, hist), model) in weights.chunks_exact_mut(SYMBOLS).zip(counts).zip(&original.models) {
			let count = u64::from(hist.iter().sum::<u32>()).max(1);
			let rate = model_price(model, hist);
			baseline.push(rate);
			let mean = (rate.1 + count / 2) / count;
			for (slot, m) in dest.iter_mut().zip(model) {
				*slot = ((i32::from(COST[m.frequency as usize]) - mean as i32) >> 2) as i16;
			}
		}
		let side = width.div_ceil(SIDE) * height.div_ceil(SIDE);
		let mut flags = reserved(3 * side.div_ceil(8).max(8))?;
		let mut high = filled(n, [0u32; SYMBOLS])?;
		let mut data = filled(size, 0u16)?;
		let mut tag = FLAG;
		for (c, plane) in data.chunks_exact_mut(pixels).enumerate() {
			for (y, row) in plane.chunks_exact_mut(width).enumerate() {
				generate(y, c, row);
			}
			if partition(plane, width, &weights, shift as u16, high.as_flattened_mut(), &mut flags)? {
				tag |= 1 << c;
			}
		}
		let mut models = reserved(2 * n)?;
		models.extend_from_slice(&original.models);
		models.extend_from_slice(&original.models);
		let (mut selected, mut saving, mut payload) = fit(&mut models, &original, counts, &baseline, &high);
		let extra = 2 + n.div_ceil(8) + flags.len();
		let overhead = extra as u64 * 8 * COST_UNIT;
		if saving > overhead {
			let odds = likelihood(counts, &high, selected)?;
			let mut rest = flags.as_mut_slice();
			let mut changed = false;
			for (c, plane) in data.chunks_exact_mut(pixels).enumerate() {
				let repeated = tag & (1 << c) != 0;
				let len = if repeated { 8 } else { side.div_ceil(8) };
				let (labels, next) = rest.split_at_mut(len);
				changed |= refine(plane, width, &odds, high.as_flattened_mut(), labels, repeated)?;
				rest = next;
			}
			if changed {
				(selected, saving, payload) = fit(&mut models, &original, counts, &baseline, &high);
			}
		}
		if saving <= overhead {
			return original.pack_generated_rows(size, width, offset, generate);
		}
		original.bytes.truncate(prefix);
		original.bytes.try_reserve_exact(extra + 2 * n * (2 + 4 * SYMBOLS)).map_err(|_| Error::Allocation)?;
		put_small(&mut original.bytes, tag);
		original.bytes.extend_from_slice(&selected.to_le_bytes()[..n.div_ceil(8)]);
		original.bytes.extend_from_slice(&flags);
		for (k, m) in models.iter().enumerate() {
			if k < n || (selected >> (k - n)) & 1 != 0 {
				write_model(m, m.iter().filter(|a| a.frequency != 0).count() as u32, &mut original.bytes);
			}
		}
		original.models = models;
		original.cost = payload;
		original.rate_error = size as u64 * u64::from(*RATE_ERROR_BY_FREQUENCY.iter().max().unwrap());
		original.pack_generated_rows(size, width, offset, |y, c, out| {
			out.copy_from_slice(&data[c * pixels + y * width..][..width]);
		})
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		#[test]
		fn masks_and_boundaries() -> Result<()> {
			for count in [1, 7, 8, 9, 47, 48, 63, 64] {
				for (w, h) in [(1, 1), (31, 32), (32, 33), (33, 31), (63, 63), (65, 65), (1025, 255)] {
					for pattern in 0..8 {
						let mut bytes = Vec::new();
						put_small(&mut bytes, FLAG + pattern);
						bytes.extend_from_slice(
							&(1u64 << (count - 1)).to_le_bytes()[..usize::div_ceil(count, 8)],
						);
						for c in 0..3 {
							let n = if pattern & (1 << c) != 0 {
								64
							} else {
								usize::div_ceil(w, 32) * usize::div_ceil(h, 32)
							};
							let flags: Vec<_> = (0..n).map(|i| if (i + c) % 3 == 0 { 1 } else { -1 }).collect();
							mark(&flags, &mut bytes);
						}
						for len in 2..bytes.len() {
							assert!(read(&mut &bytes[..len], w, h, count).is_err());
						}
						bytes.push(73);
						let mut raw = bytes.as_slice();
						let (planes, mask) = read(&mut raw, w, h, count)?;
						assert_eq!(raw, &[73]);
						assert_eq!(mask, 1u64 << (count - 1));
						for (c, plane) in planes.iter().enumerate() {
							for y in [0, h / 2, h - 1] {
								for x in 0..w {
									let i = if pattern & (1 << c) != 0 {
										(y % 8) * 8 + x % 8
									} else {
										(y / 32) * w.div_ceil(32) + x / 32
									};
									assert_eq!(plane.offset(x, y), usize::from((i + c) % 3 == 0) * count);
								}
							}
						}
					}
				}
			}
			Ok(())
		}
		#[test]
		fn untouched_and_unused_bits() -> Result<()> {
			let mut bytes = Vec::new();
			put_small(&mut bytes, 1023);
			let mut src = bytes.as_slice();
			assert_eq!(read(&mut src, 89, 25, 20)?.1, 0);
			assert_eq!(src, bytes);
			for invalid in
				[[128, 8, 0, 0, 0, 0], [128, 8, 2, 0, 0, 0], [128, 8, 1, 2, 0, 0], [136, 8, 1, 0, 0, 0]]
			{
				assert!(read(&mut &invalid[..], 1, 1, 1).is_err());
			}
			Ok(())
		}
		#[test]
		fn reassignment_preserves_counts() -> Result<()> {
			for (width, height) in [(1usize, 7usize), (7, 1), (9, 11), (32, 32), (65, 67), (129, 257)] {
				for n in [1usize, 37, 64] {
					for repeated in [false, true] {
						let step = n * SYMBOLS;
						let units = if repeated { 64 } else { width.div_ceil(SIDE) * height.div_ceil(SIDE) };
						let mut bits = vec![0; units.div_ceil(8)];
						let mut totals = vec![0i64; units];
						let mut expected = vec![0u32; step];
						let mut hi = vec![0u32; step];
						let mut odds = vec![0i32; 2 * step];
						let mut codes = Vec::new();
						let index = |i: usize| {
							let (x, y) = (i % width, i / width);
							if repeated {
								(y % 8) * 8 + x % 8
							} else {
								y / SIDE * width.div_ceil(SIDE) + x / SIDE
							}
						};
						for i in 0..width * height {
							let id = index(i);
							let high = id % 2 == 0;
							let code = step - 1 - (id % 3);
							let v = [-100000, 0, 100000][id % 3];
							odds[code] = v;
							odds[step + code] = v;
							totals[id] += i64::from(v);
							if high {
								bits[id / 8] |= 1 << (id % 8);
								hi[code] += 1;
							}
							codes.push((code + usize::from(high) * step) as u16);
						}
						let original = codes.clone();
						assert!(refine(&mut codes, width, &odds, &mut hi, &mut bits, repeated)?);
						for (i, &code) in codes.iter().enumerate() {
							let id = index(i);
							let want = totals[id] > 0 || (totals[id] == 0 && id % 2 == 0);
							assert_eq!(bits[id / 8] >> (id % 8) & 1, u8::from(want));
							let base = original[i] as usize % step;
							assert_eq!(code as usize, base + usize::from(want) * step);
							expected[base] += u32::from(want);
						}
						assert_eq!(hi, expected);
						assert!(!refine(&mut codes, width, &odds, &mut hi, &mut bits, repeated)?);
					}
				}
			}
			Ok(())
		}

		#[test]
		fn smoothed_likelihood_is_symmetric() -> Result<()> {
			let mut counts = [[0; SYMBOLS]; 3];
			counts[0][..3].copy_from_slice(&[37, 37, 100]);
			counts[1] = counts[0];
			let mut high = [[0; SYMBOLS]; 3];
			high[0][..3].copy_from_slice(&[0, 37, 50]);
			let odds = likelihood(&counts, &high, 1)?;
			assert!(odds[0] < 0);
			assert_eq!(odds[0], -odds[1]);
			assert!(odds[2..3 * SYMBOLS].iter().all(|&v| v == 0));
			assert_eq!(&odds[..3 * SYMBOLS], &odds[3 * SYMBOLS..]);
			Ok(())
		}
	}
}

pub(crate) mod model_tables {
	use crate::{Error, Model, Result, SCALE, SYMBOLS, put_small, small};

	const SINGLE: usize = SYMBOLS;

	fn fields(model: &Model, count: usize, mut emit: impl FnMut(u32, u32)) {
		let dense = model.iter().take_while(|v| v.frequency != 0).count();
		emit((count - dense) as u32, 0);
		let mut values = [0u16; SYMBOLS];
		for (dst, entry) in values.iter_mut().zip(&model[..dense]) {
			*dst = entry.frequency;
		}
		if dense != count {
			let mut next = dense + 1;
			let mut rank = dense;
			for (i, v) in model.iter().enumerate().skip(next) {
				if v.frequency != 0 {
					emit((i - next) as u32, 0);
					values[rank] = v.frequency;
					next = i + 1;
					rank += 1;
					if rank == count {
						break;
					}
				}
			}
		}
		let mut previous = [1u32; 2];
		for &f in values[1..count].iter().rev() {
			let p = previous[0];
			let v = u32::from(f);
			let z = if v >= 2 * p { v - 1 } else { 2 * v.abs_diff(p) - u32::from(v < p) };
			emit(z, p.ilog2());
			previous = [previous[1], v];
		}
	}

	pub(crate) fn model_size(model: &Model, used: u32) -> usize {
		if used <= 1 {
			return 2;
		}
		let mut bits = 0;
		fields(model, used as usize, |v, k| bits += 2 * (v + (1 << k)).ilog2() + 1 - k);
		1 + usize::from(used >= 130) + bits.div_ceil(8) as usize
	}

	pub(crate) fn write_model(model: &Model, used: u32, out: &mut Vec<u8>) {
		if used <= 1 {
			let i = model.iter().position(|v| v.frequency != 0).unwrap_or(0);
			put_small(out, (SINGLE + i) as u16);
			return;
		}
		put_small(out, (used - 2) as u16);
		let mut word = 0u64;
		let mut bits = 0;
		fields(model, used as usize, |v, k| {
			let v = v + (1 << k);
			let width = v.ilog2();
			let prefix = width - k;
			let packed = ((v ^ (1 << width)) << 1) | 1;
			word |= u64::from(packed) << (bits + prefix);
			bits += prefix + 1 + width;
			if bits >= 32 {
				out.extend_from_slice(&(word as u32).to_le_bytes());
				word >>= 32;
				bits -= 32;
			}
		});
		out.extend_from_slice(&word.to_le_bytes()[..bits.div_ceil(8) as usize]);
	}

	struct Bits<'a> {
		data: &'a [u8],
		pos: usize,
	}

	impl Bits<'_> {
		#[inline]
		fn read(&mut self, k: u32) -> Result<u32> {
			let rest = &self.data[self.pos >> 3..];
			let raw = if let Some(bytes) = rest.first_chunk::<4>() {
				u32::from_le_bytes(*bytes)
			} else {
				let mut word = [0; 4];
				word[..rest.len()].copy_from_slice(rest);
				u32::from_le_bytes(word)
			};
			let v = raw >> (self.pos & 7);
			let zeros = v.trailing_zeros();
			let width = zeros + k;
			let end = self.pos + (zeros + 1 + width) as usize;
			if width > 12 || end.div_ceil(8) > self.data.len() {
				return Err(Error::Invalid);
			}
			self.pos = end;
			let high = 1 << width;
			Ok(((v >> (zeros + 1)) & (high - 1)) + high - (1 << k))
		}
	}

	pub(crate) fn read_model_entries(
		source: &mut &[u8],
		mut entry: impl FnMut(usize, usize, usize),
	) -> Result<()> {
		let tag = usize::from(small(source)?);
		if (SINGLE..2 * SINGLE).contains(&tag) {
			entry(tag - SINGLE, 0, SCALE as usize);
			return Ok(());
		}
		let count = tag + 2;
		if count > SYMBOLS {
			return Err(Error::Invalid);
		}
		let mut bits = Bits { data: source, pos: 0 };
		let dense = count.checked_sub(bits.read(0)? as usize).ok_or(Error::Invalid)?;
		let mut symbols = [0u16; SYMBOLS];
		let mut next = dense + 1;
		for symbol in &mut symbols[dense..count] {
			let i = next + bits.read(0)? as usize;
			if i >= SYMBOLS {
				return Err(Error::Invalid);
			}
			*symbol = i as u16;
			next = i + 1;
		}
		let mut frequencies = [0u16; SYMBOLS];
		let mut previous = [1u32; 2];
		let mut sum = 0;
		for item in frequencies[1..count].iter_mut().rev() {
			let p = previous[0];
			let z = bits.read(p.ilog2())?;
			let f = if z >= 2 * p - 1 {
				z + 1
			} else if z & 1 == 0 {
				p + z / 2
			} else {
				p - z.div_ceil(2)
			};
			sum += f;
			if sum >= SCALE {
				return Err(Error::Invalid);
			}
			*item = f as u16;
			previous = [previous[1], f];
		}
		if bits.pos & 7 != 0 && bits.data[bits.pos >> 3] >> (bits.pos & 7) != 0 {
			return Err(Error::Invalid);
		}
		*source = &bits.data[bits.pos.div_ceil(8)..];
		frequencies[0] = (SCALE - sum) as u16;
		let mut start = 0;
		for (i, &f) in frequencies[..count].iter().enumerate() {
			let symbol = if i < dense { i } else { symbols[i] as usize };
			entry(symbol, start, f as usize);
			start += f as usize;
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use crate::normalize_model;

		#[test]
		fn compact_tables_restore_exact_intervals() -> Result<()> {
			let mut rows = [[0; SYMBOLS]; 5];
			rows[1][511] = 100;
			rows[2][17] = 4;
			rows[2][56] = 6;
			for (i, count) in rows[3].iter_mut().enumerate().filter(|(i, _)| i % 3 == 0) {
				*count = (i + 1) as u32;
			}
			rows[4][470..].fill(1);
			rows[4][482] = 50_000;
			let mut tags = Vec::new();
			for counts in rows {
				let (model, used) = normalize_model(&counts);
				let mut packet = Vec::new();
				write_model(&model, used, &mut packet);
				assert_eq!(model_size(&model, used), packet.len());
				tags.push(usize::from(small(&mut packet.as_slice())?));
				let expected: Vec<_> = model
					.iter()
					.enumerate()
					.filter(|(_, i)| i.frequency != 0)
					.map(|(s, i)| (s, usize::from(i.start), usize::from(i.frequency)))
					.collect();
				let mut actual = Vec::new();
				let mut input = packet.as_slice();
				read_model_entries(&mut input, |s, a, f| actual.push((s, a, f)))?;
				assert!(input.is_empty());
				assert_eq!(actual, expected);
				for end in 0..packet.len() {
					assert!(read_model_entries(&mut &packet[..end], |_, _, _| {}).is_err());
				}
			}
			assert_eq!(&tags[..2], &[SINGLE, SINGLE + 511]);
			assert!(tags[2] < SINGLE);
			assert_eq!(tags[3..], [169, 40]);
			Ok(())
		}

		#[test]
		fn frequency_boundaries_and_alignment() -> Result<()> {
			let mut state = 1701u32;
			for pass in 0..4096 {
				let mut counts = [0; SYMBOLS];
				for i in 0..=pass % SYMBOLS {
					state = state.wrapping_mul(1664525).wrapping_add(1013904223);
					let symbol = if (pass / SYMBOLS).is_multiple_of(2) { i } else { (i * 179 + 257) % SYMBOLS };
					counts[symbol] = 1 + ((state >> 6) & ((1 << ((state >> 27) % 20)) - 1));
				}
				let (m, used) = normalize_model(&counts);
				let mut bytes = Vec::new();
				write_model(&m, used, &mut bytes);
				assert_eq!(bytes.len(), model_size(&m, used));
				assert!(bytes.len() <= 2 + 4 * used as usize);
				bytes.extend([255, 255, 255]);
				let mut data = bytes.as_slice();
				let mut recovered = [(0, 0); SYMBOLS];
				read_model_entries(&mut data, |s, from, len| recovered[s] = (from as u16, len as u16))?;
				assert_eq!(data, &[255; 3]);
				assert_eq!(recovered, m.map(|v| (v.start, v.frequency)));
			}
			Ok(())
		}

		#[test]
		fn dominant_fourth_rank() -> Result<()> {
			let mut counts = [0; SYMBOLS];
			counts[..4].copy_from_slice(&[1, 1, 1, 2045]);
			let (model, used) = normalize_model(&counts);
			let mut packet = Vec::new();
			write_model(&model, used, &mut packet);
			let mut input = packet.as_slice();
			let mut recovered = [0; SYMBOLS];
			read_model_entries(&mut input, |i, _, f| recovered[i] = f as u32)?;
			assert_eq!(counts, recovered);
			assert!(input.is_empty());
			Ok(())
		}

		#[test]
		fn reject_invalid_fields() {
			for tag in [511, 1024, 2175] {
				let mut packet = Vec::new();
				put_small(&mut packet, tag);
				packet.extend([255; 32]);
				assert!(read_model_entries(&mut &packet[..], |_, _, _| {}).is_err());
			}
			for row in [&[0, 0, 0, 0, 0][..], &[0, 255], &[0, 1], &[0, 7, 0], &[0, 0, 1, 0]] {
				assert!(read_model_entries(&mut &row[..], |_, _, _| {}).is_err());
			}
		}
	}
}

mod marginal_frequencies {
	use crate::{Histogram, Model, SCALE, SYMBOLS};

	const PRECISION: u64 = 1 << 32;
	const GAIN: [u64; SCALE as usize] = gains();

	const fn gains() -> [u64; SCALE as usize] {
		let mut result = [0; SCALE as usize];
		let mut frequency = 1;
		while frequency < result.len() {
			let ratio = PRECISION / (2 * frequency as u64 + 1);
			let squared = ratio * ratio / PRECISION;
			let mut term = ratio;
			let mut sum = term;
			let mut divisor = 3;
			while divisor <= 17 {
				term = term * squared / PRECISION;
				sum += term / divisor;
				divisor += 2;
			}
			result[frequency] = 2 * sum;
			frequency += 1;
		}
		result
	}

	#[cfg(test)]
	pub(crate) fn assign_scan(counts: &Histogram, total: u64, used: usize, model: &mut Model) {
		if used == 1 {
			let index = counts.iter().position(|&count| count != 0).unwrap();
			model[index].frequency = SCALE as u16;
			return;
		}
		let mut mass = total;
		let mut slots = u64::from(SCALE);
		loop {
			let mut fixed_mass = 0;
			let mut fixed_slots = 0;
			for &count in counts {
				let count = u64::from(count);
				if count != 0 && count * slots < mass {
					fixed_mass += count;
					fixed_slots += 1;
				}
			}
			if slots + fixed_slots == u64::from(SCALE) {
				break;
			}
			mass = total - fixed_mass;
			slots = u64::from(SCALE) - fixed_slots;
		}
		let mut candidates = [(0, 0); SYMBOLS];
		let mut remaining = SCALE as usize;
		let mut populated = 0;
		for (symbol, (&count, interval)) in counts.iter().zip(model.iter_mut()).enumerate() {
			if count != 0 {
				let frequency = (u64::from(count) * slots / mass).max(1) as usize;
				remaining -= frequency;
				interval.frequency = frequency as u16;
				candidates[populated] = (u64::from(count) * GAIN[frequency], symbol);
				populated += 1;
			}
		}
		if remaining != 0 {
			candidates[..populated].select_nth_unstable_by(remaining, |a, b| b.cmp(a));
			for &(_, symbol) in &candidates[..remaining] {
				model[symbol].frequency += 1;
			}
		}
	}

	pub(crate) fn assign(counts: &Histogram, total: u64, used: usize, model: &mut Model) {
		if used == 1 {
			let index = counts.iter().position(|&count| count != 0).unwrap();
			model[index].frequency = SCALE as u16;
			return;
		}
		let mut free = [(0u32, 0u16); SYMBOLS];
		for (dst, (symbol, &count)) in free.iter_mut().zip(counts.iter().enumerate().filter(|&(_, &n)| n != 0))
		{
			*dst = (count, symbol as u16);
		}
		let mut count_free = used;
		let mut mass = total;
		let mut slots = u64::from(SCALE);
		let mut candidates = [(0, 0); SYMBOLS];
		let mut populated = 0;
		loop {
			let mut kept = 0;
			let mut removed_mass = 0;
			for i in 0..count_free {
				let (count, symbol) = free[i];
				let count64 = u64::from(count);
				if count64 * slots < mass {
					let symbol = usize::from(symbol);
					model[symbol].frequency = 1;
					candidates[populated] = (count64 * GAIN[1], symbol);
					populated += 1;
					removed_mass += count64;
				} else {
					free[kept] = (count, symbol);
					kept += 1;
				}
			}
			if kept == count_free {
				break;
			}
			mass -= removed_mass;
			slots -= (count_free - kept) as u64;
			count_free = kept;
		}
		let mut remaining = slots as usize;
		for &(count, symbol) in &free[..count_free] {
			let count = u64::from(count);
			let symbol = usize::from(symbol);
			let frequency = (count * slots / mass) as usize;
			remaining -= frequency;
			model[symbol].frequency = frequency as u16;
			candidates[populated] = (count * GAIN[frequency], symbol);
			populated += 1;
		}
		if remaining != 0 {
			candidates[..populated].select_nth_unstable_by(remaining, |a, b| b.cmp(a));
			for &(_, symbol) in &candidates[..remaining] {
				model[symbol].frequency += 1;
			}
		}
	}

	#[cfg(test)]
	#[test]
	fn compact_active_set_preserves_every_assigned_frequency() {
		let mut state = 0x2749_86a1u32;
		for pass in 0..2048 {
			let counts: Histogram = std::array::from_fn(|i| {
				state ^= state << 13;
				state ^= state >> 17;
				state ^= state << 5;
				let value = state >> (pass % 30);
				if i <= pass % SYMBOLS { value } else { 0 }
			});
			let used = counts.iter().filter(|&&n| n != 0).count();
			if used == 0 {
				continue;
			}
			let total = counts.iter().map(|&n| u64::from(n)).sum();
			let mut before = [crate::Interval::default(); SYMBOLS];
			let mut after = before;
			assign_scan(&counts, total, used, &mut before);
			assign(&counts, total, used, &mut after);
			assert_eq!(before.map(|v| v.frequency), after.map(|v| v.frequency));
		}
	}
}

pub(crate) mod staged_raster_write {
	use super::{Interval, LOWER, SCALE, STATE_BYTES, UPPER, rans_quotient};

	const WORDS: usize = 1024;

	struct Refills {
		words: [[u8; 2]; WORDS],
		used: usize,
	}

	impl Refills {
		fn new() -> Self {
			Self { words: [[0; 2]; WORDS], used: 0 }
		}

		#[inline]
		fn record(&mut self, state: u64, interval: Interval) -> u64 {
			let frequency = u64::from(interval.frequency);
			let refill = state >= (UPPER / u64::from(SCALE)) * frequency;
			self.words[self.used] = (state as u16).to_be_bytes();
			self.used += usize::from(refill);
			let x = if refill { state >> 16 } else { state };
			x + rans_quotient(x, usize::from(interval.frequency)) * (u64::from(SCALE) - frequency)
				+ u64::from(interval.start)
		}

		fn flush(&mut self, bytes: &mut Vec<u8>) {
			bytes.extend_from_slice(self.words[..self.used].as_flattened());
			self.used = 0;
		}
	}

	pub(super) fn intervals(bytes: &mut Vec<u8>, count: usize, reversed: impl Iterator<Item = Interval>) {
		stream::<1, _>(bytes, count, reversed, Refills::record);
	}

	pub(super) fn ranked(bytes: &mut Vec<u8>, count: usize, reversed: impl Iterator<Item = [Interval; 2]>) {
		stream::<2, _>(bytes, count, reversed, |out, state, [tail, head]| {
			let state = if tail.frequency == SCALE as u16 { state } else { out.record(state, tail) };
			out.record(state, head)
		});
	}

	fn stream<const STEPS: usize, Symbol>(
		bytes: &mut Vec<u8>,
		count: usize,
		mut reversed: impl Iterator<Item = Symbol>,
		mut write: impl FnMut(&mut Refills, u64, Symbol) -> u64,
	) {
		let offset = bytes.len();
		bytes.extend_from_slice(&[0; 4 * STATE_BYTES]);
		let mut out = Refills::new();
		let [mut a, mut b, mut c, mut d] = [LOWER; 4];
		let groups = count / 4;
		let per_batch = WORDS / (4 * STEPS);
		for start in (0..groups).step_by(per_batch) {
			for _ in 0..(groups - start).min(per_batch) {
				a = write(&mut out, a, reversed.next().expect("first interval"));
				b = write(&mut out, b, reversed.next().expect("second interval"));
				c = write(&mut out, c, reversed.next().expect("third interval"));
				d = write(&mut out, d, reversed.next().expect("fourth interval"));
			}
			out.flush(bytes);
		}
		let mut states = [a, b, c, d];
		for (state, symbol) in states.iter_mut().zip(reversed) {
			*state = write(&mut out, *state, symbol);
		}
		out.flush(bytes);
		let header_end = offset + 4 * STATE_BYTES;
		bytes[header_end..].reverse();
		let phase = count.wrapping_sub(1) & 3;
		for (lane, dest) in bytes[offset..header_end].chunks_exact_mut(STATE_BYTES).enumerate() {
			let state = states[phase.wrapping_sub(lane) & 3];
			dest.copy_from_slice(&state.to_le_bytes()[..STATE_BYTES]);
		}
	}

	pub(super) fn generated(
		bytes: &mut Vec<u8>,
		rows: impl Iterator<Item = (usize, usize)>,
		row: &mut [u16],
		model: impl Fn(u16) -> Interval,
		mut generate: impl FnMut(usize, usize, &mut [u16]),
	) -> [u64; 4] {
		let mut out = Refills::new();
		let mut states = [LOWER; 4];
		for (y, channel) in rows {
			generate(y, channel, row);
			for section in row.rchunks(WORDS) {
				let [mut a, mut b, mut c, mut d] = states;
				let mut groups = section.rchunks_exact(4);
				for group in &mut groups {
					a = out.record(a, model(group[3]));
					b = out.record(b, model(group[2]));
					c = out.record(c, model(group[1]));
					d = out.record(d, model(group[0]));
				}
				states = [a, b, c, d];
				let tail = groups.remainder();
				for (state, &code) in states.iter_mut().zip(tail.iter().rev()) {
					*state = out.record(*state, model(code));
				}
				states.rotate_left(tail.len());
				out.flush(bytes);
			}
		}
		states
	}

	#[test]
	fn staged_refills_preserve_packets_at_batch_edges() {
		use super::{EventEncoder, write_rans_symbol};

		for count in [0, 1, 2, 3, 4, 511, 512, 513, 1023, 1024, 1025, 2049] {
			let event = |i: usize| {
				let frequency = (1 + (65_537 * i + 13_731) % SCALE as usize) as u16;
				let start = (i as u16 * 7) % (SCALE as u16 - frequency + 1);
				Interval { start, frequency }
			};
			let pair = |i| [event(i), event(i + 19)];
			let tokens = (0..count).rev().map(event);
			let pairs = (0..count).rev().map(pair);
			let mut reference = Vec::new();
			let mut staged = Vec::new();
			EventEncoder::write_striped_symbols(&mut reference, count, tokens.clone(), write_rans_symbol);
			intervals(&mut staged, count, tokens);
			assert_eq!(reference, staged);
			reference.clear();
			staged.clear();
			EventEncoder::write_striped_symbols(
				&mut reference,
				count,
				pairs.clone(),
				|bytes, x, [tail, head]| {
					let x = write_rans_symbol(bytes, x, tail);
					write_rans_symbol(bytes, x, head)
				},
			);
			ranked(&mut staged, count, pairs);
			assert_eq!(reference, staged);
		}
	}
}

pub(crate) mod ranked_residual {
	use crate::{
		CONTEXTS, COST, Error, EventEncoder, Interval, JOINT, Model, Result, SCALE,
		SYMBOLS, SymbolStream, fill_decode_model, filled, normalize_model, read_model_entries, reserved,
	};

	pub(crate) const TAG: u8 = 7;
	pub(crate) const VERSION: u8 = 67;
	pub(crate) const ESCAPE: usize = 256;
	const WIDTHS: usize = 7;
	const IDENTITY: Interval = Interval { start: 0, frequency: SCALE as u16 };
	type Table = [u32; SCALE as usize];

	pub(crate) fn rank(delta: i32, left: i32, right: i32) -> u16 {
		let common = left.min(right);
		let magnitude = delta.abs();
		if magnitude <= common {
			(2 * magnitude - i32::from(delta < 0)) as u16
		} else {
			(magnitude + common) as u16
		}
	}

	pub(crate) fn unrank(value: u8, left: u8) -> u8 {
		let right = 255 - left;
		let common = left.min(right);
		let (magnitude, negative) = if value > 2 * common {
			(value - common, left > right)
		} else {
			(value.div_ceil(2), value & 1 != 0)
		};
		if negative { magnitude.wrapping_neg() } else { magnitude }
	}

	fn tail_index(contexts: usize, context: usize, width: usize) -> usize {
		contexts + WIDTHS * (context / CONTEXTS) + width - 2
	}

	fn combine_models(parts: &[Model], contexts: usize) -> Result<Vec<Model>> {
		let mut primary = reserved(2 * contexts)?;
		let mut rare = reserved(contexts)?;
		for (context, heads) in parts[..contexts].iter().enumerate() {
			if heads[9..].iter().any(|entry| entry.frequency != 0) {
				return Err(Error::Invalid);
			}
			let mut counts = [0; SYMBOLS];
			for (width, head) in heads[..9].iter().enumerate() {
				let frequency = u32::from(head.frequency);
				if width < 2 {
					counts[width] = frequency * SCALE;
				} else if frequency != 0 {
					let start = 1 << (width - 1);
					let tails = &parts[tail_index(contexts, context, width)];
					if tails[start..].iter().any(|entry| entry.frequency != 0) {
						return Err(Error::Invalid);
					}
					for (count, tail) in counts[start..2 * start].iter_mut().zip(tails) {
						*count = frequency * u32::from(tail.frequency);
					}
				}
			}
			let mut rare_counts = [0; SYMBOLS];
			for (count, rare_count) in counts[..ESCAPE].iter_mut().zip(&mut rare_counts) {
				if *count < SCALE {
					*rare_count = std::mem::take(count);
				}
			}
			counts[ESCAPE] = rare_counts.iter().sum();
			primary.push(normalize_model(&counts).0);
			rare.push(normalize_model(&rare_counts).0);
		}
		primary.extend(rare);
		Ok(primary)
	}

	pub(crate) fn encode(
		events: &[u16],
		width: usize,
		channels: usize,
		prefix: &[u8],
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let prepared = prepare(events, channels, prefix)?;
		if prepared.encoder.lower_bound() >= limit {
			return Ok(None);
		}
		let packet = prepared.pack(events, width, channels)?;
		Ok((packet.len() < limit).then_some(packet))
	}

	pub(crate) struct Prepared {
		encoder: EventEncoder,
		models: Vec<Model>,
	}

	pub(crate) fn prepare(events: &[u16], channels: usize, prefix: &[u8]) -> Result<Prepared> {
		let contexts = channels * CONTEXTS;
		let mut counts = filled(contexts, [0u32; ESCAPE])?;
		for &event in events {
			counts[usize::from(event >> 9)][usize::from(event & 255)] += 1;
		}
		let mut parts = filled(contexts + channels * WIDTHS, [0; SYMBOLS])?;
		for (context, counts) in counts.iter().enumerate() {
			for (rank, &count) in counts.iter().enumerate().filter(|(_, count)| **count != 0) {
				let width = (usize::BITS - rank.leading_zeros()) as usize;
				parts[context][width] += count;
				if width >= 2 {
					parts[tail_index(contexts, context, width)][rank ^ (1 << (width - 1))] += count;
				}
			}
		}
		let mut header = reserved(prefix.len() + 2)?;
		header.extend_from_slice(&[TAG, VERSION]);
		header.extend_from_slice(prefix);
		header[2] |= JOINT;
		let mut encoder = EventEncoder::new(&header, &parts)?;
		let models = combine_models(&encoder.models, contexts)?;
		encoder.rate_error = 0;
		encoder.cost = counts
			.iter()
			.enumerate()
			.map(|(context, counts)| {
				counts
					.iter()
					.enumerate()
					.filter(|(_, count)| **count != 0)
					.map(|(rank, &count)| {
						let cost = intervals(&models, contexts, rank, context)
							.iter()
							.map(|i| {
								let frequency = usize::from(i.frequency);
								encoder.rate_error +=
									u64::from(count) * u64::from(super::RATE_ERROR_BY_FREQUENCY[frequency]);
								u64::from(COST[frequency])
							})
							.sum::<u64>();
						u64::from(count) * cost
					})
					.sum::<u64>()
			})
			.sum();
		Ok(Prepared { encoder, models })
	}

	#[inline]
	fn intervals(models: &[Model], contexts: usize, rank: usize, context: usize) -> [Interval; 2] {
		let direct = models[context][rank];
		if direct.frequency != 0 {
			[IDENTITY, direct]
		} else {
			[models[contexts + context][rank], models[context][ESCAPE]]
		}
	}

	impl Prepared {
		pub(crate) fn price(&self) -> (u64, usize) {
			(self.encoder.row_size_estimate(), self.encoder.row_size_lower_bound())
		}

		pub(crate) fn pack(self, events: &[u16], width: usize, channels: usize) -> Result<Vec<u8>> {
			let Self { encoder, models } = self;
			let contexts = channels * CONTEXTS;
			let model =
				|&event: &u16| intervals(&models, contexts, usize::from(event & 255), usize::from(event >> 9));
			encoder.pack_lanes::<4>(events.len() * 2, |encoder, lane| {
				let (count, reversed) = EventEncoder::reverse_lane(events, width, channels, lane);
				crate::staged_raster_write::ranked(&mut encoder.bytes, count, reversed.map(model));
			})
		}
	}

	pub(crate) fn read_tables(source: &mut &[u8], contexts: usize, channels: usize) -> Result<Vec<Table>> {
		let count = contexts + channels * WIDTHS;
		let mut parts = reserved(count)?;
		for _ in 0..count {
			let mut model = [Interval::default(); SYMBOLS];
			read_model_entries(source, |symbol, _, frequency| {
				model[symbol].frequency = frequency as u16;
			})?;
			parts.push(model);
		}
		let models = combine_models(&parts, contexts)?;
		let mut tables = reserved(models.len())?;
		for model in models {
			let mut table = [0; SCALE as usize];
			for (symbol, interval) in model.into_iter().enumerate().filter(|(_, i)| i.frequency != 0) {
				let start = usize::from(interval.start);
				let frequency = usize::from(interval.frequency);
				fill_decode_model(&mut table, symbol, start, frequency);
			}
			tables.push(table);
		}
		Ok(tables)
	}

	pub(crate) fn next(models: &[Table], stream: &mut SymbolStream<'_>, context: usize) -> Result<u16> {
		let state = &mut stream.state[stream.lane];
		let (head_state, head) = SymbolStream::step(&models[context], *state);
		*state = SymbolStream::refill(&mut stream.source, head_state)?;
		let rank = if usize::from(head) == ESCAPE {
			let (tail_state, tail) = SymbolStream::step(&models[models.len() / 2 + context], *state);
			*state = SymbolStream::refill(&mut stream.source, tail_state)?;
			tail
		} else {
			head
		};
		stream.lane = (stream.lane + 1) & 3;
		Ok(rank)
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		use crate::ROW_STREAMS;

		#[test]
		fn normalized_ranked_prices_bound_the_striped_packet() -> Result<()> {
			for width in [15, 16, 17, 31, 32, 33] {
				let mut events = Vec::new();
				for i in 0..width * 233 * 3 {
					let pixel = i / 3;
					let context = (i % 3) * CONTEXTS + (pixel / 31 % CONTEXTS);
					let symbol = match pixel % 173 {
						0 => 255 - (pixel / 173 % 127),
						1..=10 => 1 + pixel % 41,
						11..=75 => 1,
						_ => 0,
					};
					events.push(((context << 9) | symbol) as u16);
				}
				let draft = prepare(&events, 3, &[3])?;
				assert!(draft.models[..3 * CONTEXTS].iter().any(|model| model[ESCAPE].frequency != 0));
				let (_, lower) = draft.price();
				let mut expected = draft.encoder.bytes.clone();
				let models = &draft.models;
				for lane in 0..ROW_STREAMS {
					let rows = events.chunks_exact(width * 3).skip(lane).step_by(ROW_STREAMS);
					let count = rows.len() * width * 3;
					let start = expected.len();
					expected.extend_from_slice(&[0; 4]);
					let reversed = (0..3).rev().flat_map(|c| {
						rows.clone().rev().flat_map(move |row| row.iter().skip(c).step_by(3).rev())
					});
					EventEncoder::write_intervals::<4, 2>(
						&mut expected,
						count,
						reversed.flat_map(|&event| {
							intervals(models, 3 * CONTEXTS, usize::from(event & 255), usize::from(event >> 9))
						}),
					);
					let len = (expected.len() - start - 4) as u32;
					expected[start..start + 4].copy_from_slice(&len.to_le_bytes());
				}
				assert!(lower <= expected.len());
				assert_eq!(draft.pack(&events, width, 3)?, expected);
			}
			Ok(())
		}

		#[test]
		fn rank_restores_each_legal_residual() {
			for left in 0..=255u8 {
				for raw in 0..=255u8 {
					let delta = i32::from(raw) - i32::from(left);
					let code = u8::try_from(rank(delta, i32::from(left), i32::from(255 - left))).unwrap();
					assert_eq!(left.wrapping_add(unrank(code, left)), raw);
				}
			}
		}
	}
}

pub(crate) mod range {
	use crate::{Error, Result};

	struct Interval {
		low: u32,
		high: u32,
	}

	impl Interval {
		fn new() -> Self {
			Self { low: 0, high: u32::MAX }
		}

		#[inline]
		fn split(&self, p: u16) -> u32 {
			self.low + ((u64::from(self.high - self.low) * u64::from(p)) >> 12) as u32
		}

		#[inline]
		fn select(&mut self, m: u32, bit: bool) {
			if bit {
				self.low = m + 1;
			} else {
				self.high = m;
			}
		}

		#[inline]
		fn shift(&mut self) -> Option<u8> {
			if self.high ^ self.low >= 1 << 24 {
				return None;
			}
			let b = (self.low >> 24) as u8;
			self.low <<= 8;
			self.high = (self.high << 8) | 255;
			Some(b)
		}
	}

	pub(crate) struct Encoder {
		span: Interval,
		data: Vec<u8>,
	}

	impl Encoder {
		pub(crate) fn new() -> Self {
			Self { span: Interval::new(), data: Vec::new() }
		}

		#[inline]
		pub(crate) fn bit(&mut self, p: u16, bit: bool) -> Result<bool> {
			self.span.select(self.span.split(p), bit);
			while let Some(b) = self.span.shift() {
				if self.data.len() == self.data.capacity() {
					self.data.try_reserve(1).map_err(|_| Error::Allocation)?;
				}
				self.data.push(b);
			}
			Ok(bit)
		}

		pub(crate) fn finish(mut self) -> Result<Vec<u8>> {
			self.data.try_reserve(4).map_err(|_| Error::Allocation)?;
			self.data.extend_from_slice(&self.span.low.to_be_bytes());
			Ok(self.data)
		}
	}

	pub(crate) struct Decoder<'a> {
		span: Interval,
		data: &'a [u8],
		code: u32,
	}

	impl<'a> Decoder<'a> {
		pub(crate) fn new(source: &'a [u8]) -> Result<Self> {
			let (&word, data) = source.split_first_chunk().ok_or(Error::Invalid)?;
			Ok(Self { span: Interval::new(), data, code: u32::from_be_bytes(word) })
		}

		#[inline]
		pub(crate) fn bit(&mut self, p: u16) -> Result<bool> {
			let m = self.span.split(p);
			let bit = self.code > m;
			self.span.select(m, bit);
			while self.span.shift().is_some() {
				self.code = (self.code << 8) | u32::from(crate::byte(&mut self.data)?);
			}
			Ok(bit)
		}

		pub(crate) fn finish(&self) -> Result<()> {
			if self.data.is_empty() && self.code == self.span.low { Ok(()) } else { Err(Error::Invalid) }
		}
	}

	pub(crate) fn adapt(value: &mut u16, bit: bool, rate: u32) {
		if bit {
			*value -= *value >> rate;
		} else {
			*value += (4096 - *value) >> rate;
		}
	}

	pub(crate) struct Model<F> {
		counts: Vec<[u16; 2]>,
		io: F,
	}

	impl<F: FnMut(u16, bool) -> Result<bool>> Model<F> {
		pub(crate) fn new(n: usize, io: F) -> Result<Self> {
			Ok(Self { counts: crate::filled(n, [0; 2])?, io })
		}

		#[inline]
		pub(crate) fn bit(&mut self, k: usize, bit: bool) -> Result<bool> {
			let c = &mut self.counts[k];
			let total = c[0] + c[1];
			let p = ((u32::from(c[0]) * 4096 + 2048) / (u32::from(total) + 1)).clamp(1, 4095);
			let v = (self.io)(p as u16, bit)?;
			c[usize::from(v)] += 1;
			if total >= 4095 {
				c[0] >>= 1;
				c[1] >>= 1;
			}
			Ok(v)
		}

		pub(crate) fn integer<const BITS: usize>(&mut self, k: usize, code: usize) -> Result<usize> {
			let mut n = 0;
			while n < BITS && self.bit(k + n, code >= 2 << n)? {
				n += 1;
			}
			if n == 8 {
				return Ok(256);
			}
			let mut value = 1;
			for j in (0..n).rev() {
				let bit = self.bit(k + BITS + n * (n - 1) / 2 + j, code >> j & 1 != 0)?;
				value = (value << 1) | usize::from(bit);
			}
			Ok(value)
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		#[test]
		fn all_probability_splits_and_extreme_runs() -> Result<()> {
			let events = (1..4096).flat_map(|p| [(p, false), (p, true), (1, true), (4095, false)]);
			let mut out = Encoder::new();
			for (p, bit) in events.clone() {
				out.bit(p, bit)?;
			}
			let data = out.finish()?;
			let mut input = Decoder::new(&data)?;
			for (p, bit) in events {
				assert_eq!(input.bit(p)?, bit);
			}
			input.finish()
		}
	}
}
