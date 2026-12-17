use super::{Error, Reader, Result};

const SCALE: u32 = 2048;
const LOWER: u32 = 65536;

struct Bits<'a, 'b> {
	input: &'a mut Reader<'b>,
	pending: u8,
	left: u8,
}

impl Bits<'_, '_> {
	fn bit(&mut self) -> Result<u32> {
		if self.left == 0 {
			self.pending = self.input.byte()?;
			self.left = 8;
		}
		let bit = self.pending & 1;
		self.pending >>= 1;
		self.left -= 1;
		Ok(u32::from(bit))
	}

	fn number(&mut self, order: u32) -> Result<u32> {
		let mut width = order;
		while self.bit()? == 0 {
			width += 1;
			if width > 12 {
				return Err(Error::Invalid);
			}
		}
		let mut value = 1 << width;
		for i in 0..width {
			value |= self.bit()? << i;
		}
		Ok(value - (1 << order))
	}
}

struct Entry {
	symbol: u16,
	start: u32,
	frequency: u32,
}

pub(crate) struct Model(Vec<Entry>);

impl Model {
	fn read(input: &mut Reader<'_>) -> Result<Self> {
		let tag = input.small()?;
		if tag >= 1024 {
			return Err(Error::Invalid);
		}
		if tag >= 512 {
			return Ok(Self(vec![Entry {
				symbol: tag - 512,
				start: 0,
				frequency: SCALE,
			}]));
		}
		if tag == 511 {
			return Err(Error::Invalid);
		}

		let count = usize::from(tag) + 2;
		let mut bits = Bits {
			input,
			pending: 0,
			left: 0,
		};
		// If there are 5 symbols and only one is outside the consecutive run,
		// we already know the first 4 are 0, 1, 2 and 3.
		let prefix = count
			.checked_sub(bits.number(0)? as usize)
			.ok_or(Error::Invalid)?;
		let mut entries = Vec::with_capacity(count);
		let mut next = prefix + 1;
		for i in 0..count {
			let symbol = if i < prefix {
				i
			} else {
				let id = next + bits.number(0)? as usize;
				if id >= 512 {
					return Err(Error::Invalid);
				}
				next = id + 1;
				id
			};
			entries.push(Entry {
				symbol: symbol as u16,
				start: 0,
				frequency: 0,
			});
		}

		// We use the frequency at i+2 to predict the one at i. Reading backwards means we already
		// have it. If there's no i+2 we use 1.
		let mut remaining = SCALE;
		for i in (1..count).rev() {
			let p = entries.get(i + 2).map_or(1, |e| e.frequency);
			let code = bits.number(p.ilog2())?;
			let frequency = if code + 1 >= 2 * p {
				code + 1
			} else if code % 2 == 0 {
				p + code / 2
			} else {
				p - code.div_ceil(2)
			};
			if frequency >= remaining {
				return Err(Error::Invalid);
			}
			remaining -= frequency;
			entries[i].start = remaining;
			entries[i].frequency = frequency;
		}
		entries[0].frequency = remaining;
		if bits.pending != 0 {
			return Err(Error::Invalid);
		}
		Ok(Self(entries))
	}
}

pub(crate) fn models(input: &mut Reader<'_>, count: usize) -> Result<Vec<Model>> {
	(0..count).map(|_| Model::read(input)).collect()
}

pub(crate) struct Stream<'a> {
	input: Reader<'a>,
	states: Vec<u32>,
	lane: usize,
}

impl<'a> Stream<'a> {
	pub(crate) fn open(mut input: Reader<'a>, lanes: usize) -> Result<Self> {
		if !matches!(lanes, 1 | 4) {
			return Err(Error::Invalid);
		}
		let mut states = Vec::with_capacity(lanes);
		for _ in 0..lanes {
			let state = input.word()?;
			if state < LOWER {
				return Err(Error::Invalid);
			}
			states.push(state);
		}
		Ok(Self {
			input,
			states,
			lane: 0,
		})
	}

	pub(crate) fn next(&mut self, model: &Model) -> Result<u16> {
		let state = self.states[self.lane];
		// The low 11 bits give us a number from 0 to 2047. Whichever symbol's range that number
		// falls in is the one we decode.
		let slot = state % SCALE;
		let index = model.0.partition_point(|e| e.start <= slot) - 1;
		let entry = &model.0[index];
		let mut next = (state / SCALE) * entry.frequency + (slot - entry.start);
		// If the state gets too small we put back the 16 bits the encoder took out.
		if next < LOWER {
			let word = self.input.take(2)?;
			next = next * LOWER + u32::from(u16::from_le_bytes([word[0], word[1]]));
		}
		self.states[self.lane] = next;
		self.lane = (self.lane + 1) % self.states.len();
		Ok(entry.symbol)
	}

	pub(crate) fn finish(self) -> Result<()> {
		if self.states.iter().any(|&state| state != LOWER) {
			return Err(Error::Invalid);
		}
		self.input.finish()
	}
}
// This approximates ln((n + 1) / n). Even a small difference in rounding can change which symbol
// gets the extra slot, so we need the same math on both ends.
fn marginal(n: u64) -> u64 {
	let t = (1u64 << 32) / (2 * n + 1);
	let square = (t * t) >> 32;
	let mut power = t;
	let mut sum = t;
	for divisor in (3..=17).step_by(2) {
		power = (power * square) >> 32;
		sum += power / divisor;
	}
	2 * sum
}

fn normalized(weights: &[u64]) -> Model {
	let mut mass = weights.iter().sum::<u64>();
	if mass == 0 {
		return Model(vec![Entry {
			symbol: 0,
			start: 0,
			frequency: SCALE,
		}]);
	}
	let mut slots = u64::from(SCALE);
	let mut sorted = weights.iter().copied().filter(|&w| w > 0).collect::<Vec<_>>();
	sorted.sort_unstable();
	for w in sorted {
		if w * slots >= mass {
			break;
		}
		slots -= 1;
		mass -= w;
	}
	let mut entries = Vec::new();
	let mut choices = Vec::new();
	let mut remaining = SCALE;
	for (i, &w) in weights.iter().enumerate() {
		if w == 0 {
			continue;
		}
		let n = (w * slots / mass).max(1);
		choices.push((w * marginal(n), entries.len()));
		entries.push(Entry {
			symbol: i as u16,
			start: 0,
			frequency: n as u32,
		});
		remaining -= n as u32;
	}
	// If we have slots left over, give them to the symbols where one more slot would save the most
	// bits. If it's a tie the higher symbol ID wins.
	choices.sort_unstable();
	for (_, i) in choices.into_iter().rev().take(remaining as usize) {
		entries[i].frequency += 1
	}
	let mut start = 0;
	for e in &mut entries {
		e.start = start;
		start += e.frequency;
	}
	Model(entries)
}

pub(crate) fn ranked_models(input: &mut Reader<'_>, channels: usize) -> Result<Vec<Model>> {
	let count = channels * 8;
	let parts = models(input, count + 7 * channels)?;
	let mut heads = Vec::new();
	let mut tails = Vec::new();
	for (i, head) in parts[..count].iter().enumerate() {
		let mut weights = [0u64; 257];
		let mut rare = [0u64; 256];
		for entry in &head.0 {
			let bits = usize::from(entry.symbol);
			let freq = u64::from(entry.frequency);
			if bits < 2 {
				weights[bits] = freq * u64::from(SCALE);
				continue;
			}
			if bits > 8 {
				return Err(Error::Invalid);
			}
			let base = 1 << (bits - 1);
			for tail in &parts[count + 7 * (i / 8) + bits - 2].0 {
				let symbol = usize::from(tail.symbol);
				if symbol >= base {
					return Err(Error::Invalid);
				}
				weights[base + symbol] = freq * u64::from(tail.frequency);
			}
		}
		// Some ranks are so unlikely they'd get less than one slot each. We group those under one
		// symbol and use a second table to tell us which rank it was.
		for i in 0..256 {
			if weights[i] < u64::from(SCALE) {
				rare[i] = std::mem::take(&mut weights[i]);
				weights[256] += rare[i];
			}
		}
		heads.push(normalized(&weights));
		tails.push(normalized(&rare));
	}
	heads.extend(tails);
	Ok(heads)
}

impl Stream<'_> {
	pub(crate) fn rank(&mut self, tables: &[Model], index: usize) -> Result<u16> {
		let lane = self.lane;
		let head = self.next(&tables[index])?;
		if head != 256 {
			return Ok(head);
		}
		// We still haven't finished decoding this rank, so we need to go
		// back to the same rANS lane.
		self.lane = lane;
		self.next(&tables[index + tables.len() / 2])
	}
}
