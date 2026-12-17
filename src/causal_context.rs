use crate::native_pool::{Layout, Plane, Signal};
use crate::{CONTEXTS, EventEncoder, Histogram, Result, direction, filled, reserved};

const CHANNELS: usize = 3;
const LEVELS: usize = 4;
const FEATURES: usize = 7;
const RANK_FIT_PIXELS: usize = 4096;

fn map_cost(tables: usize) -> u64 {
	let bytes = if tables > CONTEXTS { 17 } else { bounded::MAP_BYTES };
	bytes as u64 * 8 * crate::COST_UNIT
}

fn fit_tile_plane(
	classes: &[Histogram; LEVELS * CONTEXTS],
	base: usize,
) -> Result<(Plane, u64, Vec<Histogram>)> {
	let counts = classes.each_ref();
	let mut fit = bounded::fit(counts, 16)?;
	let rate = bounded::refine_rank_map(counts, &mut fit.models, &mut fit.map) + map_cost(fit.models.len());
	let plane = Plane::new(Signal::Tile as u8, base, fit.models.len(), fit.map)?;
	Ok((plane, rate, fit.models))
}

fn class_tables(counts: &[Histogram], channel: usize, feature: usize) -> [&Histogram; LEVELS * CONTEXTS] {
	let stride = CHANNELS * CONTEXTS;
	std::array::from_fn(|slot| {
		let bucket = slot % CONTEXTS;
		let class = slot / CONTEXTS;
		&counts[(1 + feature * LEVELS + class) * stride + channel + bucket]
	})
}

fn fit_plane(counts: &[Histogram], channel: usize, base: usize) -> Result<Plane> {
	let mut best_rate = bounded::rate(&counts[channel..][..CONTEXTS]);
	let mut best = None;
	for (slot, signal) in Signal::FEATURES.into_iter().enumerate() {
		let tables = class_tables(counts, channel, slot);
		let fit = bounded::fit(tables, signal.table_limit())?;
		let rate = bounded::rate(&fit.models) + map_cost(fit.models.len());
		if rate < best_rate {
			best = Some((signal, tables, fit));
			best_rate = rate;
		}
	}
	let Some((signal, tables, mut fit)) = best else {
		return Ok(Plane { base, ..Plane::plain(0) });
	};
	bounded::refine_rank_map(tables, &mut fit.models, &mut fit.map);
	Plane::new(signal as u8, base, fit.models.len(), fit.map)
}

pub(crate) struct Observation {
	pub(crate) fractions: [usize; 2],
	pub(crate) model: usize,
	pub(crate) colors: [i32; 3],
	pub(crate) center: i32,
	pub(crate) brightness: i32,
	pub(crate) errors: [i32; 2],
	pub(crate) prior_channel_error: i32,
	#[cfg(test)]
	pub(crate) error: i16,
	#[cfg(test)]
	pub(crate) reversed: bool,
	pub(crate) endpoint: u16,
}

pub(crate) struct Trial {
	classes: Vec<u16>,
	#[cfg(test)]
	pub(crate) details: Vec<crate::crossguide::Sample>,
	pub(crate) has_endpoints: bool,
	pub(crate) tree_features: Vec<u64>,
}

impl Trial {
	pub(crate) fn new(pixels: usize) -> Result<Self> {
		Ok(Self {
			classes: reserved(pixels * CHANNELS)?,
			#[cfg(test)]
			details: reserved(pixels * CHANNELS)?,
			has_endpoints: false,
			tree_features: reserved(pixels * CHANNELS)?,
		})
	}

	#[inline(always)]
	pub(crate) fn observe(&mut self, sample: Observation) {
		self.tree_features.push(context_lookup::pack_observation(&sample));
		let Observation {
			fractions,
			colors: [west, north, corner],
			center,
			brightness,
			prior_channel_error,
			endpoint,
			..
		} = sample;
		let horizontal = north.abs_diff(corner);
		let vertical = west.abs_diff(corner);
		let two_sided = usize::from(corner < west.min(north) || corner > west.max(north));
		let near_edge = center.min(255 - center);
		let channel_error = Signal::error_class(prior_channel_error.unsigned_abs());
		let direction =
			if horizontal | vertical == 0 { 3 } else { direction(horizontal as u16, vertical as u16) };
		let signals = [
			usize::from(near_edge >= 2) + usize::from(near_edge >= 8) + usize::from(near_edge >= 32),
			brightness as usize / 64,
			usize::from(channel_error),
			direction,
			two_sided + 2 * usize::from(west > north),
			fractions[0],
			fractions[1],
		];
		self.has_endpoints |= endpoint != 0;
		let mut classes = endpoint << 14;
		for (feature, class) in signals.into_iter().enumerate() {
			classes |= (class as u16) << (feature * 2);
		}
		self.classes.push(classes);
		#[cfg(test)]
		self.details.push(crate::crossguide::Sample {
			center: center as u8,
			error: sample.error,
			reversed: sample.reversed,
		});
	}

	pub(crate) fn rank_layout(&self, events: &[u16], ranks: &[u16]) -> Result<Layout> {
		let pixels = events.len() / CHANNELS;
		let mut planes = std::array::from_fn(Plane::plain);
		if pixels >= RANK_FIT_PIXELS {
			let counts = self.rank_counts(events, ranks, pixels)?;
			let mut offset = 0;
			for (channel, plane) in planes.iter_mut().enumerate() {
				*plane = fit_plane(&counts, channel * CONTEXTS, offset)?;
				offset += plane.table_count;
			}
		}
		Ok(Layout(planes))
	}

	fn rank_counts(&self, events: &[u16], ranks: &[u16], pixels: usize) -> Result<Vec<Histogram>> {
		const SAMPLE_STEP: usize = 8;
		let stride = CHANNELS * CONTEXTS;
		let mut counts = filled((1 + FEATURES * LEVELS) * stride, [0; crate::SYMBOLS])?;
		for group in 0..pixels / SAMPLE_STEP {
			let phase = (group ^ (group >> 2) ^ (group >> 6)) & (SAMPLE_STEP - 1);
			let origin = (group * SAMPLE_STEP + phase) * CHANNELS;
			for channel in 0..CHANNELS {
				let i = origin + channel;
				let event = events[i];
				let endpoint = self.endpoint_symbol(i, event);
				let symbol = usize::from(if endpoint >= 256 { endpoint } else { ranks[i] & 255 });
				let model = usize::from(event >> 9);
				let classes = self.classes[i];
				counts[model][symbol] += SAMPLE_STEP as u32;
				for feature in 0..FEATURES {
					let class = usize::from((classes >> (2 * feature)) & 3);
					counts[(1 + feature * LEVELS + class) * stride + model][symbol] += SAMPLE_STEP as u32;
				}
			}
		}
		Ok(counts)
	}

	pub(crate) fn table_for(&self, i: usize, event: u16, layout: Layout) -> usize {
		let plane = layout.0[i % CHANNELS];
		let features = self.classes[i];
		let class = plane.signal.sample_slot().map_or(0, |slot| usize::from((features >> (2 * slot)) & 3));
		let bucket = usize::from(event >> 9) % CONTEXTS;
		plane.index(class, bucket)
	}

	pub(crate) fn endpoint_symbol(&self, i: usize, event: u16) -> u16 {
		match self.classes[i] >> 14 {
			1 => 256,
			2 => 257,
			_ => event & 255,
		}
	}

	pub(crate) fn price_with_layout(
		&self,
		header: &[u8],
		events: &[u16],
		width: usize,
		layout: Layout,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let mut counts = filled(layout.count(), [0; crate::SYMBOLS])?;
		let mut coded = reserved(events.len())?;
		let slots = layout.0.map(|plane| plane.signal.sample_slot());
		for (i, (&event, &features)) in events.iter().zip(&self.classes).enumerate() {
			let channel = i % CHANNELS;
			let bucket = usize::from(event >> 9) % CONTEXTS;
			let class = slots[channel].map_or(0, |slot| usize::from((features >> (2 * slot)) & 3));
			let context = layout.0[channel].index(class, bucket);
			let symbol = event & 255;
			counts[context][usize::from(symbol)] += 1;
			coded.push((context as u16) << 9 | symbol);
		}
		let mut prefix = reserved(header.len() + Layout::MAX_BYTES)?;
		layout.write(&mut prefix);
		let start = prefix.len();
		prefix.extend_from_slice(header);
		let encoder = EventEncoder::new(&prefix, &counts)?;
		if encoder.lower_bound() >= limit {
			return Ok(None);
		}
		let packet = encoder.pack_rows_at(&coded, width, CHANNELS, 0, start)?;
		Ok((packet.len() < limit).then_some(packet))
	}
}

mod bounded {
	use super::{CONTEXTS, Histogram, LEVELS, Result, reserved};

	const SLOTS: usize = CONTEXTS * LEVELS;
	const MAX_TABLES: usize = 16;
	pub(super) const MAP_BYTES: usize = 1 + (SLOTS * 3).div_ceil(8);

	pub(super) struct Fit {
		pub(super) models: Vec<Histogram>,
		pub(super) map: [u8; SLOTS],
	}

	fn priced_model(hist: &Histogram) -> (crate::Model, u64) {
		let (model, _) = crate::normalize_model(hist);
		let (rate, _) = crate::entropy::model_price(&model, hist);
		(model, rate)
	}

	pub(super) fn rate(counts: &[Histogram]) -> u64 {
		counts.iter().map(|hist| priced_model(hist).1).sum()
	}

	#[derive(Clone, Copy, Default)]
	struct Cluster {
		rows: u32,
		counts: [u32; 16],
		root: [f32; 16],
		mass: f32,
		support: usize,
	}

	impl Cluster {
		fn refresh(&mut self) {
			self.mass = self.counts.iter().sum::<u32>() as f32;
			let inv = self.mass.recip();
			self.root = self.counts.map(|x| (x as f32 * inv).sqrt());
		}

		fn distance(&self, other: &Self) -> f32 {
			let mut partial = [0.0; 4];
			for i in 0..16 {
				let delta = self.root[i] - other.root[i];
				partial[i & 3] += delta * delta;
			}
			let size = self.mass * other.mass / (self.mass + other.mass);
			let bits = partial.into_iter().sum::<f32>() * size * (2.0 * std::f32::consts::LOG2_E);
			bits - 8.0 * (3 + self.support.min(other.support)) as f32
		}
	}

	pub(super) fn fit(counts: [&Histogram; SLOTS], limit: usize) -> Result<Fit> {
		let mut clusters = [Cluster::default(); SLOTS];
		let mut n = 0;
		for (slot, hist) in counts.iter().enumerate() {
			let mut c = Cluster::default();
			for (symbol, &size) in hist.iter().enumerate() {
				if size == 0 {
					continue;
				}
				let index = match symbol {
					0..=7 => symbol,
					8..=15 => 8 + (symbol & 1),
					16..=255 => 6 + symbol.ilog2() as usize,
					_ => 14 + (symbol & 1),
				};
				c.counts[index] += size;
				c.support += 1;
			}
			if c.support != 0 {
				c.rows = 1u32 << slot;
				c.refresh();
				clusters[n] = c;
				n += 1;
			}
		}
		let mut distances = [[f32::INFINITY; SLOTS]; SLOTS];
		for i in 1..n {
			for j in 0..i {
				distances[i][j] = clusters[i].distance(&clusters[j]);
			}
		}
		while n > 1 {
			let (mut a, mut b, mut cost) = (0, 0, f32::INFINITY);
			for (i, row) in distances[..n].iter().enumerate().skip(1) {
				for (j, &value) in row[..i].iter().enumerate() {
					if value < cost {
						(a, b, cost) = (j, i, value);
					}
				}
			}
			if n <= limit && cost >= 0.0 {
				break;
			}
			let rhs = clusters[b];
			clusters[a].rows |= rhs.rows;
			clusters[a].support = clusters[a].support.max(rhs.support);
			for (v, w) in clusters[a].counts.iter_mut().zip(rhs.counts) {
				*v += w;
			}
			clusters[a].refresh();
			n -= 1;
			if b != n {
				clusters[b] = clusters[n];
				for i in 0..n {
					if i != b {
						distances[i.max(b)][i.min(b)] = distances[n][i];
					}
				}
			}
			for i in 0..n {
				if i != a {
					distances[i.max(a)][i.min(a)] = clusters[a].distance(&clusters[i]);
				}
			}
		}
		let mut map = [0; SLOTS];
		let mut models = reserved(n.max(1))?;
		for c in &clusters[..n.max(1)] {
			let mut mask = c.rows;
			let mut model = [0; crate::SYMBOLS];
			while mask != 0 {
				let j = mask.trailing_zeros() as usize;
				map[j] = models.len() as u8;
				for (v, &w) in model.iter_mut().zip(counts[j]) {
					*v += w;
				}
				mask &= mask - 1;
			}
			models.push(model);
		}
		Ok(Fit { models, map })
	}

	pub(super) fn refine_rank_map(
		counts: [&Histogram; SLOTS],
		models: &mut [Histogram],
		map: &mut [u8; SLOTS],
	) -> u64 {
		let symbol_prices =
			|model: crate::Model| model.map(|interval| crate::COST[usize::from(interval.frequency.max(1))]);
		let mut prices = [[0u16; crate::SYMBOLS]; MAX_TABLES];
		let mut rates = [0; MAX_TABLES];
		let mut occupied = [0; MAX_TABLES];
		for (i, model) in models.iter().enumerate() {
			let (normalized, rate) = priced_model(model);
			prices[i] = symbol_prices(normalized);
			rates[i] = rate;
		}
		for (counts, &label) in counts.iter().zip(map.iter()) {
			if counts.iter().any(|&count| count != 0) {
				occupied[usize::from(label)] += 1;
			}
		}
		let mut symbols = [(0, 0); crate::SYMBOLS];
		for (hist, label) in counts.into_iter().zip(map) {
			let source = usize::from(*label);
			if occupied[source] <= 1 {
				continue;
			}
			let mut support = 0;
			for (symbol, &count) in hist.iter().enumerate() {
				if count != 0 {
					symbols[support] = (symbol, count);
					support += 1;
				}
			}
			if support == 0 {
				continue;
			}
			let Some(target) = (0..models.len()).filter(|&i| i != source).min_by_key(|&i| {
				symbols[..support]
					.iter()
					.map(|&(symbol, count)| u64::from(prices[i][symbol]) * u64::from(count))
					.sum::<u64>()
			}) else {
				continue;
			};
			let mut from = models[source];
			let mut to = models[target];
			for &(symbol, count) in &symbols[..support] {
				from[symbol] -= count;
				to[symbol] += count;
			}
			let (from_model, from_rate) = priced_model(&from);
			let (to_model, to_rate) = priced_model(&to);
			if from_rate + to_rate < rates[source] + rates[target] {
				models[source] = from;
				models[target] = to;
				rates[source] = from_rate;
				rates[target] = to_rate;
				prices[source] = symbol_prices(from_model);
				prices[target] = symbol_prices(to_model);
				occupied[source] -= 1;
				occupied[target] += 1;
				*label = target as u8;
			}
		}
		rates[..models.len()].iter().sum()
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn pooled_counts_are_exact_for_all_active_limits() -> Result<()> {
			let mut seed = 29u32;
			for density in [0, 1, 8, 32, 255] {
				let counts: [Histogram; SLOTS] = std::array::from_fn(|_| {
					std::array::from_fn(|_| {
						seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
						if seed >> 24 < density { seed & 255 } else { 0 }
					})
				});
				for limit in 1..=MAX_TABLES {
					let fit = fit(counts.each_ref(), limit)?;
					assert!(!fit.models.is_empty() && fit.models.len() <= limit);
					let mut data = vec![[0; crate::SYMBOLS]; fit.models.len()];
					for (i, h) in counts.iter().enumerate() {
						for (acc, value) in data[usize::from(fit.map[i])].iter_mut().zip(h) {
							*acc += value;
						}
					}
					assert_eq!(data, fit.models);
					assert_eq!(rate(&data), crate::EventEncoder::new(&[], &data)?.row_size_estimate());
				}
			}
			Ok(())
		}

		#[test]
		fn pools_identical_observations_and_retains_distinct_symbols() -> Result<()> {
			let mut counts = [[0; crate::SYMBOLS]; SLOTS];
			counts[0][0] = 1000;
			counts[1][0] = 800;
			counts[2][20] = 1200;
			let model = fit(counts.each_ref(), CONTEXTS)?;
			assert_eq!(model.models.len(), 2);
			assert_eq!(model.map[0], model.map[1]);
			assert_ne!(model.map[0], model.map[2]);
			assert_eq!(model.models[usize::from(model.map[0])][0], 1800);
			assert_eq!(model.models[usize::from(model.map[2])][20], 1200);
			assert_eq!(rate(&model.models), crate::EventEncoder::new(&[], &model.models)?.row_size_estimate());
			Ok(())
		}
	}
}

pub(crate) mod context_lookup {
	use super::{
		CHANNELS, Trial, bounded,
		context_tree::{self, Cues},
	};
	use crate::{
		CONTEXTS, COST_UNIT, Error, EventEncoder, Result, SYMBOLS, byte, filled,
		native_pool::Layout,
		reserved, saturation::PreparedRaster, take,
	};

	pub(super) fn pack_observation(sample: &super::Observation) -> u64 {
		let [west, north, corner] = sample.colors;
		let [left, up] = sample.errors;
		west as u64
			| (north as u64) << 9
			| (corner as u64) << 18
			| ((left + 256) as u64) << 27
			| ((up + 256) as u64) << 36
			| (sample.center as u64) << 45
			| (sample.brightness as u64) << 53
			| ((sample.model % CONTEXTS) as u64) << 61
	}

	fn unpack_cues(packed: u64) -> Cues {
		let nine = |offset| ((packed >> offset) & 511u64) as i32;
		let eight = |offset| ((packed >> offset) & 255u64) as i32;
		Cues {
			colors: [nine(0), nine(9), nine(18)],
			errors: [nine(27) - 256, nine(36) - 256],
			center: eight(45),
			brightness: eight(53),
			bucket: (packed >> 61) as u8,
			prior: 0,
		}
	}

	#[inline]
	fn raw_value(cues: &Cues, id: u8) -> i32 {
		let [west, north, corner] = cues.colors;
		let [left, up] = cues.errors;
		match id {
			1 => (north - corner).abs(),
			2 => (west - corner).abs(),
			3 => west - north,
			4 => west + north - 2 * corner,
			5 => cues.center.min(255 - cues.center),
			6 => cues.center,
			7 => cues.brightness,
			9 => left.abs(),
			10 => up.abs(),
			11 => left + up,
			12 => left - up,
			13 => west + north,
			_ => 0,
		}
	}

	fn sample_values(word: u64) -> u64 {
		let cues = unpack_cues(word);
		PROPERTIES
			.iter()
			.fold(u64::from(cues.bucket), |packed, &id| packed | (u64::from(cues.value(id)) << (4 * id)))
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	pub(super) fn tree_test_values(word: u64, prior_error: i16) -> u64 {
		let mut cues = unpack_cues(word);
		cues.prior = context_tree::magnitude(u32::from(prior_error.unsigned_abs()));
		(0..16).fold(0, |packed, id| packed | (u64::from(cues.value(id)) << (4 * id)))
	}

	const ATOMS: usize = 32;
	const BINS: usize = 16;
	const COARSE: usize = 15;
	const TRAIN: usize = 4096;
	const PROPERTIES: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13];
	const INACTIVE: u8 = 255;
	pub(crate) const FLAG: u8 = 128;

	use cue_bins::CueBins;

	#[derive(Clone, Copy, Debug)]
	pub(crate) struct Rule {
		pub(crate) id: u8,
		pub(crate) bound: i32,
		code: u8,
	}

	impl Rule {
		fn from_code(code: u8) -> Result<Self> {
			let id = code >> 4;
			let threshold = code & 15;
			if code == INACTIVE {
				return Ok(Self { id, bound: i32::MAX, code });
			}
			if !PROPERTIES.contains(&id) || threshold == 15 {
				return Err(Error::Invalid);
			}
			Ok(Self { id, bound: context_tree::comparison_bound(id, threshold), code })
		}
	}

	#[derive(Clone, Copy)]
	pub(crate) struct Lookup {
		pub(crate) rules: [Rule; 3],
		pub(crate) rows: [u32; 8],
		pub(crate) base: usize,
		pub(crate) tables: usize,
		pub(crate) bins: Option<CueBins>,
	}

	impl Lookup {
		pub(crate) fn read(source: &mut &[u8], base: usize) -> Result<Self> {
			let tables = byte(source)?;
			if tables & cue_bins::FLAG != 0 {
				return CueBins::read_lookup(source, base, usize::from(tables & !cue_bins::FLAG));
			}
			let tables = usize::from(tables);
			if !(1..=16).contains(&tables) {
				return Err(Error::Invalid);
			}
			let a = byte(source)?;
			let b = byte(source)?;
			let c = byte(source)?;
			let rules = [Rule::from_code(a)?, Rule::from_code(b)?, Rule::from_code(c)?];
			if rules[..2].iter().any(|rule| rule.code == INACTIVE) {
				return Err(Error::Invalid);
			}
			let active_rows = if rules[2].code == INACTIVE { 4 } else { 8 };
			let rows = Self::read_rows(source, tables, active_rows)?;
			Ok(Self { rules, rows, base, tables, bins: None })
		}

		fn read_rows(source: &mut &[u8], tables: usize, active_rows: usize) -> Result<[u32; 8]> {
			let mut rows = [0; 8];
			for (row, bytes) in
				rows[..active_rows].iter_mut().zip(take(source, active_rows * 4)?.as_chunks::<4>().0)
			{
				*row = u32::from_le_bytes(*bytes);
				if (0..CONTEXTS).any(|bucket| (*row >> (4 * bucket) & 15) as usize >= tables) {
					return Err(Error::Invalid);
				}
			}
			if active_rows == 4 {
				let (a, b) = rows.split_at_mut(4);
				b.copy_from_slice(a);
			}
			Ok(rows)
		}

		fn write(self, out: &mut Vec<u8>) {
			if let Some(bins) = self.bins {
				bins.write(self, out);
				return;
			}
			let tables = self.tables as u8;
			out.push(tables);
			out.extend(self.rules.map(|rule| rule.code));
			let active_rows = if self.rules[2].code == INACTIVE { 4 } else { 8 };
			for &row in &self.rows[..active_rows] {
				out.extend_from_slice(&row.to_le_bytes());
			}
		}

		#[inline]
		pub(crate) fn index(&self, label: usize, bucket: usize) -> usize {
			self.base + ((self.rows[label] >> (4 * bucket)) & 15) as usize
		}

		#[inline]
		pub(crate) fn table(&self, cues: Cues) -> usize {
			let bucket = usize::from(cues.bucket);
			if let Some(bins) = self.bins {
				return self.index(bins.label(&cues), bucket);
			}
			let label = (0..3).fold(0, |label, i| {
				let rule = self.rules[i];
				label | (usize::from(rule.code != INACTIVE && cues.value(rule.id) > (rule.code & 15)) << i)
			});
			self.index(label, bucket)
		}

		fn packed_table(&self, packed: u64) -> usize {
			{
				let cues = unpack_cues(packed);
				let bucket = usize::from(cues.bucket);
				if let Some(bins) = self.bins {
					return self.index(bins.label(&cues), bucket);
				}
				let label = (0..3).fold(0, |label, i| {
					let rule = self.rules[i];
					label | (usize::from(raw_value(&cues, rule.id) > rule.bound) << i)
				});
				self.index(label, bucket)
			}
		}
	}

	#[derive(Clone, Copy)]
	struct Sample {
		values: u64,
		raw: u64,
		rank: usize,
		bucket: usize,
		label: usize,
	}

	fn quantized(packed: u64, id: u8) -> u8 {
		((packed >> (4 * id)) & 15) as u8
	}

	fn coarse(rank: usize) -> usize {
		if rank < 8 {
			rank
		} else if rank >= 256 {
			13 + (rank - 256)
		} else {
			5 + rank.ilog2() as usize
		}
	}

	fn choose_rule(
		samples: &[Sample],
		bucket_shift: usize,
		logarithms: &[f64],
		hist: &mut [[[u16; COARSE]; ATOMS]],
	) -> Option<u8> {
		let index = |sample: &Sample| (sample.label << (3 - bucket_shift)) | (sample.bucket >> bucket_shift);
		let mut total = [[0u16; COARSE]; ATOMS];
		let mut codes = [0u16; TRAIN];
		let codes = &mut codes[..samples.len()];
		for (code, sample) in codes.iter_mut().zip(samples) {
			let slot = index(sample);
			let symbol = coarse(sample.rank);
			*code = ((slot << 4) | symbol) as u16;
			total[slot][symbol] += 1;
		}
		let totals = total.map(|counts| counts.into_iter().map(usize::from).sum::<usize>());
		let original = total
			.iter()
			.zip(totals)
			.map(|(counts, n)| logarithms[n] - counts.iter().map(|&k| logarithms[usize::from(k)]).sum::<f64>())
			.sum::<f64>();
		let mut best = original;
		let mut selected = None;
		for id in PROPERTIES {
			hist.fill([[0; COARSE]; ATOMS]);
			let mut present = [[0u16; ATOMS]; BINS];
			for (&code, sample) in codes.iter().zip(samples) {
				let bin = usize::from(quantized(sample.values, id));
				let slot = usize::from(code >> 4);
				let symbol = usize::from(code & 15);
				hist[bin][slot][symbol] += 1;
				present[bin][slot] |= 1u16 << symbol;
			}
			let mut left = [[0u16; COARSE]; ATOMS];
			let mut right = total;
			let mut left_sizes = [0usize; ATOMS];
			let mut cost = original;
			for (threshold, bin) in hist[..BINS - 1].iter().enumerate() {
				for (slot, counts) in bin.iter().enumerate() {
					let mut symbols = present[threshold][slot];
					if symbols == 0 {
						continue;
					}
					let old = left_sizes[slot];
					let mut new = old;
					let mut transfer = |symbol, moved| {
						let a = usize::from(left[slot][symbol]);
						let b = usize::from(right[slot][symbol]);
						let n = usize::from(moved);
						cost += logarithms[a] + logarithms[b] - logarithms[a + n] - logarithms[b - n];
						left[slot][symbol] += moved;
						right[slot][symbol] -= moved;
						new += n;
					};
					while symbols != 0 {
						let symbol = symbols.trailing_zeros() as usize;
						transfer(symbol, counts[symbol]);
						symbols &= symbols - 1;
					}
					cost += logarithms[new] + logarithms[totals[slot] - new]
						- logarithms[old] - logarithms[totals[slot] - old];
					left_sizes[slot] = new;
				}
				if cost + 0.000_001 < best {
					best = cost;
					selected = Some((id << 4) | threshold as u8);
				}
			}
		}
		selected
	}

	fn fit_rows(samples: &[Sample], shift: usize, pixels: usize) -> Result<([u32; 8], usize, u64)> {
		let mut counts = filled(ATOMS, [0; SYMBOLS])?;
		let weight = (pixels / samples.len()).max(1) as u32;
		for sample in samples {
			let atom = (sample.label << (3 - shift)) | (sample.bucket >> shift);
			counts[atom][sample.rank] += weight;
		}
		let atoms: &[crate::Histogram; ATOMS] = counts.as_slice().try_into().map_err(|_| Error::Invalid)?;
		let fit = bounded::fit(std::array::from_fn(|i| &atoms[i]), 16)?;
		let rows = std::array::from_fn(|label| {
			(0..CONTEXTS).fold(0, |row, bucket| {
				let label = if shift == 0 { label & 3 } else { label };
				let slot = (label << (3 - shift)) | (bucket >> shift);
				row | (u32::from(fit.map[slot]) << (4 * bucket))
			})
		});
		Ok((rows, fit.models.len(), bounded::rate(&fit.models)))
	}

	fn make_lookup(samples: &[Sample], codes: [u8; 3], pixels: usize) -> Result<(Lookup, u64)> {
		let shift = usize::from(codes[2] != INACTIVE);
		let (rows, tables, rate) = fit_rows(samples, shift, pixels)?;
		let [a, b, c] = codes;
		let rules = [Rule::from_code(a)?, Rule::from_code(b)?, Rule::from_code(c)?];
		let header = (4 + (16 << shift)) * 8 * COST_UNIT;
		Ok((Lookup { rules, rows, base: 0, tables, bins: None }, rate + header))
	}

	pub(crate) fn offer(
		trial: &Trial,
		header: &[u8],
		prepared: &PreparedRaster,
		width: usize,
		layout: Layout,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let pixels = prepared.codes.len() / CHANNELS;
		if pixels < 12 * TRAIN {
			return Ok(None);
		}
		let mut logarithms = reserved(TRAIN + 1)?;
		logarithms.push(0.0);
		logarithms.extend((1..=TRAIN).map(|n| n as f64 * (n as f64).log2()));
		let mut samples = reserved(TRAIN)?;
		let mut hist = filled(BINS, [[0; COARSE]; ATOMS])?;
		let mut plans = [None; CHANNELS];
		let weight = (pixels / TRAIN) as u32;
		for (c, plan) in plans.iter_mut().enumerate() {
			samples.clear();
			let plane = layout.0[c];
			let mut baseline = filled(plane.table_count, [0; SYMBOLS])?;
			for i in 0..TRAIN {
				let at = crate::prediction::sample_position(i, TRAIN, pixels) * CHANNELS + c;
				let word = trial.tree_features[at];
				let values = sample_values(word);
				let code = prepared.codes[at];
				let rank = usize::from(code & 511);
				let table = usize::from(code >> 9) - plane.base;
				baseline[table][rank] += weight;
				samples.push(Sample {
					values,
					rank,
					bucket: usize::from(quantized(values, 0)),
					label: 0,
					raw: word,
				});
			}
			let mut rate = bounded::rate(&baseline);
			let mut codes = [INACTIVE; 3];
			for level in 0..3 {
				let shift = usize::from(level == 2);
				let Some(code) = choose_rule(&samples, shift, &logarithms, &mut hist) else {
					break;
				};
				codes[level] = code;
				for sample in &mut samples {
					sample.label |= usize::from(quantized(sample.values, code >> 4) > (code & 15)) << level;
				}
				if level >= 1 {
					let (candidate, cost) = make_lookup(&samples, codes, pixels)?;
					if cost < rate {
						rate = cost;
						*plan = Some(candidate);
					}
				}
			}
			if let Some(candidate) = cue_bins::offer(&mut samples, pixels, &logarithms, &mut hist, rate)? {
				*plan = Some(candidate);
			}
		}
		pack(trial, header, prepared, width, layout, plans, limit)
	}

	fn pack(
		trial: &Trial,
		header: &[u8],
		prepared: &PreparedRaster,
		width: usize,
		layout: Layout,
		mut plans: [Option<Lookup>; CHANNELS],
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let PreparedRaster { codes, anchored_counts } = prepared;
		let mask = plans.iter().enumerate().fold(0, |mask, (c, p)| {
			let coded = p.is_some();
			mask | (u8::from(coded) << c)
		});
		if mask == 0 {
			return Ok(None);
		}
		let mut prefix = reserved(header.len() + 2 + Layout::MAX_BYTES + 3 * 37)?;
		prefix.extend_from_slice(&[context_tree::TAG, FLAG | mask]);
		if mask != 7 {
			layout.write(&mut prefix);
		}
		let mut starts = [0; CHANNELS];
		let mut table_count = 0;
		for (c, plan) in plans.iter_mut().enumerate() {
			starts[c] = table_count;
			if let Some(lookup) = plan {
				lookup.base = table_count;
				table_count += lookup.tables;
				lookup.write(&mut prefix);
			} else {
				table_count += layout.0[c].table_count;
			}
		}
		let offset = prefix.len();
		prefix.extend_from_slice(header);
		let mut counts = filled(table_count, [0; SYMBOLS])?;
		let mapped = {
			let mut mapped = std::array::from_fn::<_, CHANNELS, _>(|_| Vec::new());
			for (c, tables) in mapped.iter_mut().enumerate() {
				if let Some(lookup) = plans[c] {
					*tables = reserved(codes.len() / CHANNELS)?;
					for i in (c..codes.len()).step_by(CHANNELS) {
						let index = lookup.packed_table(trial.tree_features[i]);
						counts[index][usize::from(codes[i] & 511)] += 1;
						tables.push(index as u8);
					}
				} else {
					let plane = layout.0[c];
					counts[starts[c]..][..plane.table_count]
						.copy_from_slice(&anchored_counts[plane.base..][..plane.table_count]);
				}
			}
			mapped
		};
		let encoder = EventEncoder::new(&prefix, &counts)?;
		if encoder.row_size_lower_bound() >= limit {
			return Ok(None);
		}
		let bytes = crate::bank::pack(
			encoder,
			prefix.len(),
			&counts,
			codes.len(),
			width,
			offset,
			&mut |y, c, output| {
				let start = y * width;
				let pixels = &codes.as_chunks::<CHANNELS>().0[start..][..width];
				if mapped[c].is_empty() {
					let old = layout.0[c].base as u16;
					let new = starts[c] as u16;
					for (slot, pixel) in output.iter_mut().zip(pixels) {
						let code = pixel[c];
						*slot = (((code >> 9) - old + new) << 9) | (code & 511);
					}
				} else {
					let map = &mapped[c][start..][..width];
					for ((slot, pixel), &table) in output.iter_mut().zip(pixels).zip(map) {
						*slot = (u16::from(table) << 9) | (pixel[c] & 511);
					}
				}
			},
		)?;
		Ok((bytes.len() < limit).then_some(bytes))
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	pub(crate) fn test_raster(
		trial: &Trial,
		events: &[u16],
		ranks: &[u16],
		layout: Layout,
	) -> Result<PreparedRaster> {
		let mut codes = reserved(events.len())?;
		codes.extend(events.iter().enumerate().map(|(i, &event)| {
			let table = trial.table_for(i, event, layout);
			(table as u16) << 9 | context_tree::token(trial, events, ranks, i)
		}));
		let mut anchored_counts = filled(layout.count(), [0; SYMBOLS])?;
		for &code in &codes {
			anchored_counts[usize::from(code >> 9)][usize::from(code & 511)] += 1;
		}
		Ok(PreparedRaster { codes, anchored_counts })
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	pub(crate) fn test_packet(
		trial: &Trial,
		header: &[u8],
		prepared: &PreparedRaster,
		width: usize,
		layout: Layout,
		property: u8,
		mixed: bool,
	) -> Result<Vec<u8>> {
		let second = 8 + (7 << 4);
		let codes = [property << 4 | 5, second, if mixed { INACTIVE } else { 3 + (9 << 4) }];
		let [a, b, c] = codes;
		let rules = [Rule::from_code(a)?, Rule::from_code(b)?, Rule::from_code(c)?];
		let rows = std::array::from_fn(|label| {
			(0..CONTEXTS).fold(0, |row, bucket| row | (((label * 5 + bucket * 3) % 12) as u32) << (4 * bucket))
		});
		let bins = Some(CueBins {
			id: property,
			shift: if mixed { 2 } else { 6 },
			origin: if mixed { -7 } else { 15 },
			second: Rule::from_code(if mixed { (9 << 4) | 4 } else { INACTIVE })?,
		});
		let lookup = Lookup { rules, rows, base: 0, tables: 12, bins };
		pack(
			trial,
			header,
			prepared,
			width,
			layout,
			[Some(lookup), (!mixed).then_some(lookup), Some(lookup)],
			usize::MAX,
		)?
		.ok_or(Error::Limit)
	}

	mod cue_bins {
		use super::{
			ATOMS, BINS, COARSE, INACTIVE, Lookup, PROPERTIES, Rule, Sample, choose_rule, coarse, fit_rows,
			raw_value, unpack_cues,
		};
		use crate::{COST_UNIT, Error, Result, byte, take};

		pub(super) const FLAG: u8 = 64;
		const STRIDE: usize = 4;
		const MAX_VALUE: usize = 1020;

		#[derive(Clone, Copy)]
		pub(crate) struct CueBins {
			pub(crate) id: u8,
			pub(crate) shift: u8,
			pub(crate) origin: i16,
			pub(crate) second: Rule,
		}

		impl CueBins {
			pub(crate) fn maximum(self) -> i32 {
				if self.second.code == INACTIVE { 7 } else { 3 }
			}

			#[inline]
			fn index(self, value: i32, maximum: i32) -> usize {
				(((value - i32::from(self.origin)).max(0) >> self.shift).min(maximum)) as usize
			}

			#[inline]
			pub(super) fn label(self, cues: &super::Cues) -> usize {
				let label = self.index(raw_value(cues, self.id), self.maximum());
				label | (usize::from(raw_value(cues, self.second.id) > self.second.bound) << 2)
			}

			pub(super) fn read_lookup(source: &mut &[u8], base: usize, tables: usize) -> Result<Lookup> {
				if !(1..=16).contains(&tables) {
					return Err(Error::Invalid);
				}
				let code = byte(source)?;
				let (id, shift) = (code >> 4, code & 15);
				if !PROPERTIES.contains(&id) || shift > 9 {
					return Err(Error::Invalid);
				}
				let origin = i16::from_le_bytes(take(source, 2)?.try_into().map_err(|_| Error::Invalid)?);
				let second = Rule::from_code(byte(source)?)?;
				let bins = Self { id, shift, origin, second };
				let rows = Lookup::read_rows(source, tables, 8)?;
				bins.lookup(rows, tables, base)
			}

			pub(super) fn write(self, lookup: Lookup, out: &mut Vec<u8>) {
				out.extend_from_slice(&[lookup.tables as u8 | FLAG, (self.id << 4) | self.shift]);
				out.extend_from_slice(&self.origin.to_le_bytes());
				out.push(self.second.code);
				for row in lookup.rows {
					out.extend_from_slice(&row.to_le_bytes());
				}
			}

			fn lookup(self, rows: [u32; 8], tables: usize, base: usize) -> Result<Lookup> {
				Ok(Lookup { rules: [Rule::from_code(INACTIVE)?; 3], rows, base, tables, bins: Some(self) })
			}
		}

		fn measure(bins: CueBins, maximum: i32, points: &[(i32, usize, usize)], logarithms: &[f64]) -> f64 {
			let mut counts = [[0usize; COARSE]; ATOMS];
			for &(value, bucket, symbol) in points {
				let slot = (bins.index(value, maximum) << 2) | bucket;
				counts[slot][symbol] += 1;
			}
			counts
				.iter()
				.map(|context| {
					logarithms[context.iter().sum::<usize>()]
						- context.iter().map(|&count| logarithms[count]).sum::<f64>()
				})
				.sum()
		}

		fn grid(samples: &[Sample], logarithms: &[f64]) -> Result<[Option<CueBins>; 2]> {
			let mut points = crate::reserved(samples.len().div_ceil(STRIDE))?;
			let mut best = [f64::INFINITY; 2];
			let mut chosen = [None; 2];
			let second = Rule::from_code(INACTIVE)?;
			for id in PROPERTIES {
				let mut histogram = [0usize; 2 * MAX_VALUE + 1];
				points.clear();
				for sample in samples.iter().step_by(STRIDE) {
					let v = raw_value(&unpack_cues(sample.raw), id);
					histogram[(v + MAX_VALUE as i32) as usize] += 1;
					points.push((v, sample.bucket >> 1, coarse(sample.rank)));
				}
				let cut = |rank| {
					let mut count = 0;
					let bin = histogram
						.iter()
						.position(|&n| {
							count += n;
							count > rank
						})
						.expect("quantile within sample");
					bin as i32 - MAX_VALUE as i32
				};
				let lower = cut(points.len() / 8);
				let upper = cut(points.len() * 7 / 8);
				let span = (upper - lower) as u32;
				if span == 0 {
					continue;
				}
				for (grid, maximum) in [7, 3].into_iter().enumerate() {
					let shift = span.div_ceil(maximum as u32).next_power_of_two().trailing_zeros().min(9) as u8;
					for shift in shift.saturating_sub(1)..=shift {
						let origin = (lower - ((1i32 << shift) >> 1)) as i16;
						let bins = CueBins { id, shift, origin, second };
						let rate = measure(bins, maximum, &points, logarithms);
						if rate < best[grid] {
							best[grid] = rate;
							chosen[grid] = Some(bins);
						}
					}
				}
			}
			Ok(chosen)
		}

		pub(super) fn offer(
			samples: &mut [Sample],
			pixels: usize,
			logarithms: &[f64],
			hist: &mut [[[u16; COARSE]; ATOMS]],
			mut rate: u64,
		) -> Result<Option<Lookup>> {
			let mut best = None;
			for (shape, bins) in grid(samples, logarithms)?.into_iter().enumerate() {
				let Some(mut bins) = bins else { continue };
				let maximum = if shape == 0 { 7 } else { 3 };
				for sample in samples.iter_mut() {
					sample.label = bins.index(raw_value(&unpack_cues(sample.raw), bins.id), maximum);
				}
				if shape != 0 {
					let Some(code) = choose_rule(samples, 1, logarithms, hist) else { continue };
					bins.second = Rule::from_code(code)?;
					for sample in samples.iter_mut() {
						let value = super::quantized(sample.values, bins.second.id);
						sample.label |= usize::from(value > (code & (BINS as u8 - 1))) << 2;
					}
				}
				let (rows, tables, cost) = fit_rows(samples, 1, pixels)?;
				let cost = cost + 37 * 8 * COST_UNIT;
				if cost < rate {
					rate = cost;
					best = Some(bins.lookup(rows, tables, 0)?);
				}
			}
			Ok(best)
		}
	}
}

pub(crate) mod context_tree {
	use super::CHANNELS;
	#[cfg(all(test, target_arch = "x86_64"))]
	use super::Trial;
	#[cfg(all(test, target_arch = "x86_64"))]
	use crate::CONTEXTS;
	#[cfg(all(test, target_arch = "x86_64"))]
	use crate::{EventEncoder, SYMBOLS, filled, native_pool::Plane, reserved};
	use crate::{Result, native_pool::Layout};

	pub(crate) const TAG: u8 = 18;
	const DEPTH: usize = 7;
	const LEAVES: usize = 32;

	pub(crate) fn magnitude(value: u32) -> u8 {
		let value = value + 1;
		let power = value.ilog2();
		(2 * power + ((value << 1 >> power) & 1)).min(15) as u8
	}

	pub(super) fn signed(value: i32) -> u8 {
		let amount = magnitude(value.unsigned_abs()) / 2;
		if value < 0 { 7 - amount } else { 8 + amount }
	}

	pub(crate) struct Cues {
		pub(crate) bucket: u8,
		pub(crate) colors: [i32; 3],
		pub(crate) errors: [i32; 2],
		pub(crate) center: i32,
		pub(crate) brightness: i32,
		pub(crate) prior: u8,
	}

	impl Cues {
		#[inline]
		pub(super) fn value(&self, id: u8) -> u8 {
			let [west, north, corner] = self.colors;
			let [left, up] = self.errors;
			match id {
				0 => self.bucket,
				1 => magnitude(north.abs_diff(corner)),
				2 => magnitude(west.abs_diff(corner)),
				3 => signed(west - north),
				4 => signed(west + north - 2 * corner),
				5 => magnitude(self.center.min(255 - self.center) as u32),
				6 => (self.center / 16) as u8,
				7 => (self.brightness / 16) as u8,
				8 => self.prior,
				9 => magnitude(left.unsigned_abs()),
				10 => magnitude(up.unsigned_abs()),
				11 => signed(left + up),
				12 => signed(left - up),
				13 => ((west + north) / 64).min(15) as u8,
				14 => (8 + i32::from(magnitude(north.abs_diff(corner)))
					- i32::from(magnitude(west.abs_diff(corner))))
				.clamp(0, 15) as u8,
				_ => {
					u8::from(left * up < 0)
						+ 2 * u8::from(west > north)
						+ 4 * u8::from(corner < west.min(north) || corner > west.max(north))
				},
			}
		}
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	fn property(cues: u64, id: usize) -> usize {
		((cues >> (4 * id)) & 15) as usize
	}

	#[derive(Clone, Copy)]
	pub(crate) struct WireTree<'a> {
		nodes: &'a [[u8; 2]],
		base: usize,
		leaves: usize,
		properties: u16,
	}

	pub(super) fn comparison_bound(id: u8, threshold: u8) -> i32 {
		let quantized = |raw: i32| match id {
			1 | 2 | 5 | 9 | 10 => magnitude(raw.max(0) as u32),
			3 | 4 | 11 | 12 => signed(raw),
			6 | 7 => (raw.max(0) / 16).min(15) as u8,
			13 => (raw.max(0) / 64).min(15) as u8,
			_ => raw.clamp(0, 15) as u8,
		};
		let (mut low, mut high): (i32, i32) = (-1023, 1023);
		while low < high {
			let mid = (low + high + 1).div_euclid(2);
			if quantized(mid) <= threshold {
				low = mid;
			} else {
				high = mid - 1;
			}
		}
		low
	}

	impl<'a> WireTree<'a> {
		fn read(source: &mut &'a [u8], base: usize) -> Result<Self> {
			use crate::{Error, byte, take};
			let len = usize::from(byte(source)?);
			if !(3..2 * LEAVES).contains(&len) || len % 2 == 0 {
				return Err(Error::Invalid);
			}
			let leaves = len.div_ceil(2);
			let nodes = take(source, 2 * len)?.as_chunks::<2>().0;
			let mut parents = [false; 2 * LEAVES - 1];
			let mut depths = [0; 2 * LEAVES - 1];
			let mut tables = 0u64;
			let mut properties = 0u16;
			for (i, &[kind, value]) in nodes.iter().enumerate() {
				if kind == 255 {
					if usize::from(value) >= leaves {
						return Err(Error::Invalid);
					}
					let bit = 1u64 << value;
					if tables & bit != 0 {
						return Err(Error::Invalid);
					}
					tables |= bit;
				} else {
					let child = usize::from(value);
					if kind & 15 == 15 || child <= i || child + 1 >= len || depths[i] >= DEPTH {
						return Err(Error::Invalid);
					}
					properties |= 1 << (kind >> 4);
					for node in child..=child + 1 {
						if parents[node] {
							return Err(Error::Invalid);
						}
						parents[node] = true;
						depths[node] = depths[i] + 1;
					}
				}
			}
			if parents[1..len].contains(&false) || tables.count_ones() as usize != leaves {
				return Err(Error::Invalid);
			}
			Ok(Self { nodes, base, leaves, properties })
		}

		#[inline]
		pub(crate) fn table(self, cues: Cues) -> usize {
			let mut i = 0;
			loop {
				let [kind, value] = self.nodes[i];
				if kind == 255 {
					return self.base + usize::from(value);
				}
				i = usize::from(value) + usize::from(cues.value(kind >> 4) > (kind & 15));
			}
		}
	}

	#[derive(Clone, Copy)]
	pub(crate) struct ContextMap<'a> {
		pub(crate) trees: [Option<WireTree<'a>>; CHANNELS],
		pub(crate) lookups: [Option<super::context_lookup::Lookup>; CHANNELS],
		pub(crate) count: usize,
	}

	impl<'a> ContextMap<'a> {
		pub(crate) fn read(source: &mut &'a [u8]) -> Result<(Self, Option<Layout>)> {
			use crate::{Error, byte};
			let mask = byte(source)?;
			let lookup = mask & super::context_lookup::FLAG != 0;
			let mask = mask & !super::context_lookup::FLAG;
			if !(1..=7).contains(&mask) {
				return Err(Error::Invalid);
			}
			let mut pool = (mask != 7)
				.then(|| {
					if byte(source)? != crate::native_pool::TAG {
						return Err(Error::Invalid);
					}
					let layout = Layout::read(source)?;
					if layout.0.iter().any(|plane| plane.signal.uses_tile()) {
						return Err(Error::Invalid);
					}
					Ok(layout)
				})
				.transpose()?;
			let mut trees = [None; CHANNELS];
			let mut lookups = [None; CHANNELS];
			let mut count = 0;
			for (channel, tree) in trees.iter_mut().enumerate() {
				if mask & (1 << channel) != 0 {
					if lookup {
						let chosen = super::context_lookup::Lookup::read(source, count)?;
						count += chosen.tables;
						lookups[channel] = Some(chosen);
						continue;
					}
					let chosen = WireTree::read(source, count)?;
					count += chosen.leaves;
					*tree = Some(chosen);
				} else {
					let plane = &mut pool.as_mut().ok_or(Error::Invalid)?.0[channel];
					plane.base = count;
					count += plane.table_count;
				}
			}
			Ok((Self { trees, count, lookups }, pool))
		}

		pub(crate) fn needs_prior(self, channel: usize) -> bool {
			self.trees.get(channel).copied().flatten().is_some_and(|tree| tree.properties & (1 << 8) != 0)
		}
	}

	#[cfg(test)]
	#[test]
	fn wire_tree_requires_forward_children_and_distinct_leaves() {
		let valid = [3, 0, 1, 255, 0, 255, 1];
		assert!(WireTree::read(&mut valid.as_slice(), 0).is_ok());
		for invalid in [[3, 0, 0, 255, 0, 255, 1], [3, 0, 1, 255, 0, 255, 0], [3, 15, 1, 255, 0, 255, 1]] {
			assert!(WireTree::read(&mut invalid.as_slice(), 0).is_err());
		}
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	#[derive(Clone, Copy)]
	struct Split {
		property: u8,
		threshold: u8,
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	impl Split {
		fn right(self, cues: u64) -> bool {
			property(cues, usize::from(self.property)) > usize::from(self.threshold)
		}
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	#[derive(Clone, Copy)]
	enum Node {
		Leaf(u8),
		Branch { split: Split, first: u8 },
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	#[derive(Clone)]
	struct Tree {
		nodes: Vec<Node>,
		leaves: usize,
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	impl Tree {
		fn table(&self, cues: u64) -> usize {
			let mut index = 0;
			loop {
				match self.nodes[index] {
					Node::Leaf(table) => return usize::from(table),
					Node::Branch { split, first } => {
						index = usize::from(first) + usize::from(split.right(cues));
					},
				}
			}
		}

		fn write(&self, out: &mut Vec<u8>) {
			out.push(self.nodes.len() as u8);
			for &node in &self.nodes {
				match node {
					Node::Leaf(table) => out.extend_from_slice(&[255, table]),
					Node::Branch { split, first } => {
						out.extend_from_slice(&[(split.property << 4) | split.threshold, first]);
					},
				}
			}
		}
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	pub(super) fn token(trial: &Trial, events: &[u16], ranks: &[u16], at: usize) -> u16 {
		let endpoint = trial.endpoint_symbol(at, events[at]);
		if endpoint >= 256 { endpoint } else { ranks[at] & 255 }
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	fn pack(
		trial: &Trial,
		header: &[u8],
		events: &[u16],
		ranks: &[u16],
		width: usize,
		layout: Layout,
		plans: [Option<&Tree>; CHANNELS],
	) -> Result<Vec<u8>> {
		let mut prefix = reserved(header.len() + 48 + 3 * (4 * LEAVES + 1))?;
		let mask = plans.iter().enumerate().fold(0, |mask, (i, tree)| mask | (u8::from(tree.is_some()) << i));
		if mask == 0 {
			prefix.push(crate::saturation::DIRECT_RANK_TAG);
		} else {
			prefix.extend_from_slice(&[TAG, mask]);
		}
		if mask != 7 {
			layout.write(&mut prefix);
		}
		for tree in plans.into_iter().flatten() {
			tree.write(&mut prefix);
		}
		let offset = prefix.len();
		prefix.extend_from_slice(header);
		let sizes =
			std::array::from_fn::<_, CHANNELS, _>(|c| plans[c].map_or(layout.0[c].table_count, |t| t.leaves));
		let [a, b, c] = sizes;
		let starts = [0, a, a + b];
		let mut counts = filled(a + b + c, [0; SYMBOLS])?;
		let mut codes = reserved(events.len())?;
		for (i, &event) in events.iter().enumerate() {
			let channel = i % CHANNELS;
			let table = starts[channel]
				+ plans[channel].map_or_else(
					|| trial.table_for(i, event, layout) - layout.0[channel].base,
					|tree| tree.table(trial.tree_features[i]),
				);
			let value = token(trial, events, ranks, i);
			counts[table][usize::from(value)] += 1;
			codes.push(((table as u16) << 9) | value);
		}
		EventEncoder::new(&prefix, &counts)?.pack_rows_at(&codes, width, CHANNELS, 0, offset)
	}

	#[cfg(all(test, target_arch = "x86_64"))]
	pub(crate) fn test_packet(
		raw: &[u8],
		width: usize,
		property: u8,
		mixed: bool,
		lookup: bool,
	) -> Result<Vec<u8>> {
		use crate::{Color, FITTED, JOINT, Links, SOLID_ALPHA, encoder_scan, fitted_regimes};
		let color = Color::from_id(12)?;
		let weights = [[[204, -178, 2, 29, -118, 61]; 3]; 4];
		let links = if mixed { Links([96, -96, 84]) } else { Links::default() };
		let header = fitted_regimes::header(&[FITTED | JOINT | SOLID_ALPHA | 3, 177], color, links, &weights)?;
		let mut trial = Trial::new(raw.len() / 4)?;
		let (mut events, mut ranks) = (Vec::new(), Vec::new());
		encoder_scan::fitted_rgb(
			raw,
			width,
			encoder_scan::Settings { weights: &weights, color, links, local_links: None, strips: None },
			&mut events,
			Some(&mut ranks),
			Some(&mut trial),
		)?;
		let mut layout = Layout(std::array::from_fn(Plane::plain));
		if mixed {
			layout.0[1] = Plane::new(7, CONTEXTS, 4, std::array::from_fn(|i| (i / 8) as u8))?;
			layout.0[2].base = CONTEXTS + 4;
		}
		if lookup {
			let prepared = super::context_lookup::test_raster(&trial, &events, &ranks, layout)?;
			return super::context_lookup::test_packet(
				&trial, &header, &prepared, width, layout, property, mixed,
			);
		}
		for (i, features) in trial.tree_features.iter_mut().enumerate() {
			let prior_error = if i % CHANNELS == 0 { 0 } else { trial.details[i - 1].error };
			*features = super::context_lookup::tree_test_values(*features, prior_error);
		}
		let tree = Tree {
			nodes: vec![
				Node::Branch { split: Split { property, threshold: 5 }, first: 1 },
				Node::Leaf(0),
				Node::Leaf(1),
			],
			leaves: 2,
		};
		pack(
			&trial,
			&header,
			&events,
			&ranks,
			width,
			layout,
			[Some(&tree), (!mixed).then_some(&tree), Some(&tree)],
		)
	}
}

pub(crate) mod native_pool {
	use crate::{CONTEXTS, Error, Result, byte, take};

	pub(crate) const TAG: u8 = 6;
	const PLANES: usize = 3;
	const ROWS: usize = 4;
	const MAP_BYTES: usize = 3 * ROWS;

	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
	pub(crate) enum Signal {
		#[default]
		Activity = 0,
		Edge = 3,
		Brightness = 4,
		PriorError = 7,
		Direction = 9,
		Corner = 10,
		Tile = 11,
		Fraction = 13,
		FractionEdge = 14,
	}

	impl Signal {
		pub(super) const FEATURES: [Self; super::FEATURES] = [
			Self::Edge, Self::Brightness, Self::PriorError, Self::Direction,
			Self::Corner, Self::Fraction, Self::FractionEdge,
		];

		pub(super) fn table_limit(self) -> usize {
			if self.wide() { 16 } else { CONTEXTS }
		}

		fn from_id(id: u8) -> Result<Self> {
			match id {
				0 => Ok(Self::Activity),
				3 => Ok(Self::Edge),
				4 => Ok(Self::Brightness),
				7 => Ok(Self::PriorError),
				9 => Ok(Self::Direction),
				10 => Ok(Self::Corner),
				11 => Ok(Self::Tile),
				13 => Ok(Self::Fraction),
				14 => Ok(Self::FractionEdge),
				_ => Err(Error::Invalid),
			}
		}

		pub(crate) fn sample_slot(self) -> Option<usize> {
			match self {
				Self::Activity | Self::Tile => None,
				Self::Edge => Some(0),
				Self::Brightness => Some(1),
				Self::PriorError => Some(2),
				Self::Direction => Some(3),
				Self::Corner => Some(4),
				Self::Fraction => Some(5),
				Self::FractionEdge => Some(6),
			}
		}

		pub(crate) fn uses_tile(self) -> bool {
			self == Self::Tile
		}

		pub(crate) fn error_class(magnitude: u32) -> u8 {
			u8::from(magnitude > 0) + u8::from(magnitude > 2) + u8::from(magnitude > 8)
		}

		fn wide(self) -> bool {
			self.uses_tile() || matches!(self, Self::Fraction | Self::FractionEdge)
		}
	}

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub(crate) struct Plane {
		pub(crate) signal: Signal,
		pub(crate) base: usize,
		pub(crate) table_count: usize,
		pub(crate) compact: [u32; ROWS],
	}

	impl Plane {
		pub(crate) fn plain(channel: usize) -> Self {
			Self {
				signal: Signal::Activity,
				base: channel * CONTEXTS,
				table_count: CONTEXTS,
				compact: [0x7654_3210; ROWS],
			}
		}

		pub(crate) fn new(id: u8, base: usize, table_count: usize, map: [u8; ROWS * CONTEXTS]) -> Result<Self> {
			let signal = Signal::from_id(id)?;
			if signal == Signal::Activity {
				let mut plain = Self::plain(0);
				plain.base = base;
				return Ok(plain);
			}
			let limit = signal.table_limit();
			if !(1..=limit).contains(&table_count) || map.iter().any(|&label| usize::from(label) >= table_count)
			{
				return Err(Error::Invalid);
			}
			let compact = std::array::from_fn(|class| {
				let row = &map[class * CONTEXTS..][..CONTEXTS];
				row.iter().enumerate().fold(0, |bits, (i, &index)| bits | (u32::from(index) << (4 * i)))
			});
			Ok(Self { signal, base, table_count, compact })
		}

		pub(crate) fn index(self, class: usize, bucket: usize) -> usize {
			self.base + ((self.compact[class] >> (4 * bucket)) & 15) as usize
		}

		fn write(self, bytes: &mut Vec<u8>) {
			bytes.push(self.signal as u8);
			if self.signal == Signal::Activity {
				return;
			}
			bytes.push(self.table_count as u8);
			for row in self.compact {
				if self.table_count > CONTEXTS {
					bytes.extend_from_slice(&row.to_le_bytes());
					continue;
				}
				let mut packed = 0u32;
				for bucket in 0..CONTEXTS {
					packed |= ((row >> (4 * bucket)) & 7) << (3 * bucket);
				}
				bytes.extend_from_slice(&packed.to_le_bytes()[..3]);
			}
		}

		fn read(source: &mut &[u8], base: usize) -> Result<Self> {
			let signal = byte(source)?;
			if signal == 0 {
				return Self::new(signal, base, CONTEXTS, [0; ROWS * CONTEXTS]);
			}
			let table_count = usize::from(byte(source)?);
			if table_count > CONTEXTS {
				if !Signal::from_id(signal)?.wide() || table_count > 16 {
					return Err(Error::Invalid);
				}
				let packed = take(source, 4 * ROWS)?;
				let map = std::array::from_fn(|i| (packed[i / 2] >> (4 * (i % 2))) & 15);
				return Self::new(signal, base, table_count, map);
			}
			let packed = take(source, MAP_BYTES)?;
			let mut map = [0; ROWS * CONTEXTS];
			for (values, bytes) in map.chunks_exact_mut(CONTEXTS).zip(packed.as_chunks::<3>().0) {
				let packed = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
				for (i, value) in values.iter_mut().enumerate() {
					*value = ((packed >> (3 * i)) & 7) as u8;
				}
			}
			Self::new(signal, base, table_count, map)
		}
	}

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub(crate) struct Layout(pub(crate) [Plane; PLANES]);

	impl Layout {
		pub(crate) const MAX_BYTES: usize = 1 + PLANES * (2 + 4 * ROWS);

		pub(crate) fn write(self, bytes: &mut Vec<u8>) {
			bytes.push(TAG);
			for plane in self.0 {
				plane.write(bytes);
			}
		}

		pub(crate) fn read(source: &mut &[u8]) -> Result<Self> {
			let mut layout = Self(std::array::from_fn(Plane::plain));
			let mut base = 0;
			for plane in &mut layout.0 {
				*plane = Plane::read(source, base)?;
				base += plane.table_count;
			}
			Ok(layout)
		}

		pub(crate) fn count(self) -> usize {
			self.0.iter().map(|plane| plane.table_count).sum()
		}

		pub(crate) fn needs_prior(self, channel: usize) -> bool {
			channel > 0 && self.0.get(channel).is_some_and(|plane| plane.signal == Signal::PriorError)
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn compact_context_map_round_trips_every_label() -> Result<()> {
			let input = std::array::from_fn(|i| ((i * 13) % 7) as u8);
			let planes =
				[Plane::plain(0), Plane::new(7, CONTEXTS, 7, input)?, Plane::new(4, CONTEXTS + 7, 7, input)?];
			let mut bytes = Vec::new();
			Layout(planes).write(&mut bytes);
			assert_eq!(bytes[0], TAG);
			let mut payload = &bytes[1..];
			let decoded = Layout::read(&mut payload)?;
			assert!(payload.is_empty());
			assert_eq!(decoded, Layout(planes));
			for (i, &label) in input.iter().enumerate() {
				assert_eq!(decoded.0[1].index(i / CONTEXTS, i % CONTEXTS), CONTEXTS + usize::from(label));
			}
			assert!(Plane::new(7, 0, 2, input).is_err());
			Ok(())
		}

		#[test]
		fn wide_tile_map_round_trips_four_bit_labels() -> Result<()> {
			let labels = std::array::from_fn(|slot| ((slot * 7) & 15) as u8);
			let tile = Plane::new(Signal::Tile as u8, 0, 16, labels)?;
			let mut encoded = Vec::new();
			tile.write(&mut encoded);
			let mut source = encoded.as_slice();
			let restored = Plane::read(&mut source, 0)?;
			assert!(source.is_empty());
			for (slot, label) in labels.into_iter().enumerate() {
				assert_eq!(restored.index(slot / CONTEXTS, slot % CONTEXTS), usize::from(label));
			}
			assert!(Plane::new(Signal::Edge as u8, 0, 16, labels).is_err());
			Ok(())
		}
	}
}

pub(crate) mod spatial_tables {
	use crate::{EventEncoder, Result, SYMBOLS, filled, native_pool::Layout, reserved, saturation::PreparedRaster};

	pub(crate) const TAG: u8 = 14;
	pub(crate) const LEVELS: usize = 4;

	const TILE_SHIFT: usize = 5;
	const SIDE: usize = 1 << TILE_SHIFT;

	#[derive(Clone, Copy)]
	pub(crate) struct Map<'a> {
		cells: &'a [u8],
		columns: usize,
		shift: usize,
		pooled: bool,
	}

	impl<'a> Map<'a> {
		pub(crate) fn read(source: &mut &'a [u8], width: usize, pixels: usize) -> Result<Self> {
			if width == 0 || pixels == 0 || !pixels.is_multiple_of(width) {
				return Err(crate::Error::Invalid);
			}
			let shift = TILE_SHIFT;
			let side = 1 << shift;
			let columns = width.div_ceil(side);
			let rows = (pixels / width).div_ceil(side);
			let cells = crate::take(source, columns.checked_mul(rows).ok_or(crate::Error::Limit)?)?;
			let flags = 63 | 128;
			if cells[0] & !flags != 0 || cells[1..].iter().any(|&cell| cell >= 64) {
				return Err(crate::Error::Invalid);
			}
			Ok(Self { cells, columns, shift, pooled: cells[0] & 128 != 0 })
		}

		pub(crate) fn expanded(self) -> bool {
			!self.pooled
		}

		pub(crate) fn label(self, x: usize, y: usize, channel: usize) -> usize {
			let cell = self.cells[(y >> self.shift) * self.columns + (x >> self.shift)];
			usize::from((cell >> (channel * 2)) & 3)
		}

		#[cfg(target_arch = "x86_64")]
		pub(crate) fn row(self, y: usize) -> (&'a [u8], usize) {
			(&self.cells[(y >> self.shift) * self.columns..][..self.columns], self.shift)
		}
	}

	fn labels(scores: &[[u32; 3]]) -> Result<Vec<[u8; 3]>> {
		let mut ranked = reserved(scores.len())?;
		let mut labels = filled(scores.len(), [0; 3])?;
		for channel in 0..3 {
			ranked.clear();
			ranked.extend(scores.iter().map(|tile| tile[channel]));
			ranked.sort_unstable();
			let mut centers = [0; LEVELS];
			for (cluster, center) in centers.iter_mut().enumerate() {
				*center = ranked[(2 * cluster + 1) * ranked.len() / (2 * LEVELS)];
			}
			for _ in 0..6 {
				let mut sums = [0u64; LEVELS];
				let mut counts = [0u64; LEVELS];
				for (tile, label) in scores.iter().zip(&mut labels) {
					let score = tile[channel];
					let best = (0..LEVELS).min_by_key(|&i| centers[i].abs_diff(score)).unwrap();
					label[channel] = best as u8;
					sums[best] += u64::from(score);
					counts[best] += 1;
				}
				let mut changed = false;
				for i in 0..LEVELS {
					if let Some(mean) = sums[i].checked_div(counts[i]) {
						let center = mean as u32;
						changed |= center != centers[i];
						centers[i] = center;
					}
				}
				if !changed {
					break;
				}
			}
		}
		Ok(labels)
	}

	fn distribution_symbol(token: u16) -> usize {
		match token {
			256 => 13,
			257 => 14,
			0..=7 => usize::from(token),
			_ => 5 + token.ilog2() as usize,
		}
	}

	fn refine_labels(histograms: &[[[u16; 30]; 3]], labels: &mut [[u8; 3]]) {
		const SYMBOL_GROUPS: usize = 15;
		const GROUPS: usize = 2 * SYMBOL_GROUPS;
		for channel in 0..3 {
			for _ in 0..4 {
				let mut counts = [[1u32; GROUPS]; LEVELS];
				for (tile, label) in histograms.iter().zip(labels.iter()) {
					let counts = &mut counts[usize::from(label[channel])];
					for (total, &n) in counts.iter_mut().zip(&tile[channel]) {
						*total += 2 * u32::from(n);
					}
				}
				let mut prices = [[0u16; GROUPS]; LEVELS];
				for (price, counts) in prices.iter_mut().zip(counts) {
					for (price, counts) in
						price.chunks_exact_mut(SYMBOL_GROUPS).zip(counts.chunks_exact(SYMBOL_GROUPS))
					{
						let total = u64::from(counts.iter().sum::<u32>());
						for (cost, &count) in price.iter_mut().zip(counts) {
							let frequency =
								(u64::from(count) * u64::from(crate::SCALE) / total).max(1) as usize;
							*cost = crate::COST[frequency];
						}
					}
				}
				let mut changed = false;
				for (tile, label) in histograms.iter().zip(labels.iter_mut()) {
					let current = usize::from(label[channel]);
					let best = prices
						.iter()
						.enumerate()
						.min_by_key(|&(class, price)| {
							let cost = tile[channel]
								.iter()
								.zip(price)
								.map(|(&n, &price)| u32::from(n) * u32::from(price))
								.sum::<u32>();
							(cost, class != current)
						})
						.unwrap()
						.0;
					changed |= best != current;
					label[channel] = best as u8;
				}
				if !changed {
					break;
				}
			}
		}
	}

	const BASE_SHIFT: usize = 9;

	struct TileStatistics {
		scores: Vec<[u32; 3]>,
		histograms: Vec<[[u16; 30]; 3]>,
	}

	impl TileStatistics {
		fn new(count: usize) -> Result<Self> {
			Ok(Self { scores: filled(count, [0; 3])?, histograms: filled(count, [[0; 30]; 3])? })
		}

		fn prepare(events: &[u16], ranks: &[u16], width: usize, prepared: &[u16]) -> Result<Self> {
			let columns = width.div_ceil(SIDE);
			let height = events.len() / 3 / width;
			let mut stats = Self::new(columns * height.div_ceil(SIDE))?;
			for (y, (row, ranks)) in
				events.chunks_exact(3 * width).zip(ranks.chunks_exact(3 * width)).enumerate()
			{
				let first = y / SIDE * columns;
				let phase = (y ^ (y >> 2) ^ (y >> 5)) & 3;
				for (x, (tile, ranks)) in row.chunks(3 * SIDE).zip(ranks.chunks(3 * SIDE)).enumerate() {
					let at = first + x;
					let orig = 3 * (y * width + x * SIDE);
					let score = &mut stats.scores[at];
					let histogram = &mut stats.histograms[at];
					for (pixel, (events, ranks)) in
						tile.as_chunks::<3>().0.iter().zip(ranks.as_chunks::<3>().0).enumerate()
					{
						let sample = pixel & 3 == phase;
						for c in 0..3 {
							let i = orig + 3 * pixel + c;
							let event = events[c];
							let rank = ranks[c] & 255;
							score[c] += u16::BITS - rank.leading_zeros();
							let token = prepared[i] & 511;
							if sample {
								let symbol = distribution_symbol(token);
								let activity = (event >> 9) & 4 != 0;
								histogram[c][15 * usize::from(activity) + symbol] += 1;
							}
						}
					}
				}
			}
			Ok(stats)
		}

		fn normalize(&mut self, width: usize, height: usize) {
			let columns = width.div_ceil(SIDE);
			for (i, score) in self.scores.iter_mut().enumerate() {
				let area =
					((width - i % columns * SIDE).min(SIDE) * (height - i / columns * SIDE).min(SIDE)) as u32;
				for value in score {
					*value = *value * 1024 / area;
				}
			}
		}
	}

	fn pooled_packet(
		header: &[u8],
		prepared: &PreparedRaster,
		events: &[u16],
		labels: &[[u8; 3]],
		width: usize,
		causal: Layout,
		incumbent: usize,
	) -> Result<Option<Vec<u8>>> {
		use crate::{CONTEXTS, COST_UNIT, causal_context, native_pool::Signal};
		let PreparedRaster { codes: base, anchored_counts } = prepared;
		let columns = width.div_ceil(SIDE);
		let row_tiles = |y: usize| &labels[(y >> TILE_SHIFT) * columns..][..columns];
		let mut tile_counts = filled(3, [[0; SYMBOLS]; LEVELS * CONTEXTS])?;
		let row_pairs = base.chunks_exact(3 * width).zip(events.chunks_exact(3 * width));
		for (y, (base_row, event_row)) in row_pairs.enumerate() {
			for ((base_tile, event_tile), label) in
				base_row.chunks(3 * SIDE).zip(event_row.chunks(3 * SIDE)).zip(row_tiles(y))
			{
				for (packed, source) in base_tile.as_chunks::<3>().0.iter().zip(event_tile.as_chunks::<3>().0) {
					for c in 0..3 {
						let bucket = usize::from(source[c] >> 9) % CONTEXTS;
						let token = usize::from(packed[c] & 511);
						tile_counts[c][usize::from(label[c]) * CONTEXTS + bucket][token] += 1;
					}
				}
			}
		}
		let mut planes = causal.0;
		let limit = 16;
		let mut counts = reserved(3 * limit)?;
		let mut gain = 0;
		for (c, plane) in planes.iter_mut().enumerate() {
			let (tile, tile_cost, tile_models) =
				causal_context::fit_tile_plane(&tile_counts[c], counts.len())?;
			let causal_plane = &anchored_counts[plane.base..][..plane.table_count];
			let mut causal_cost = super::bounded::rate(causal_plane);
			if plane.signal != Signal::Activity {
				causal_cost += super::bounded::MAP_BYTES as u64 * 8 * COST_UNIT;
			}
			if tile_cost < causal_cost {
				*plane = tile;
				gain += causal_cost - tile_cost;
				counts.extend(tile_models);
			} else {
				plane.base = counts.len();
				counts.extend_from_slice(causal_plane);
			}
		}
		if gain <= (labels.len() as u64 + 1) * 8 * COST_UNIT {
			return Ok(None);
		}
		let mut prefix = reserved(2 + Layout::MAX_BYTES + header.len() + labels.len())?;
		prefix.push(TAG);
		prefix.extend(labels.iter().map(|&[a, b, c]| a | b << 2 | c << 4));
		prefix[1] |= 128;
		prefix.push(crate::saturation::DIRECT_RANK_TAG);
		Layout(planes).write(&mut prefix);
		let offset = prefix.len();
		prefix.extend_from_slice(header);
		let encoder = EventEncoder::new(&prefix, &counts)?;
		if encoder.row_size_lower_bound() >= incumbent {
			return Ok(None);
		}
		let base = base.as_chunks::<3>().0;
		let events = events.as_chunks::<3>().0;
		let packet = crate::bank::pack(
			encoder,
			prefix.len(),
			&counts,
			base.len() * 3,
			width,
			offset,
			&mut |y, c, output| {
				let start = y * width;
				let plane = planes[c];
				let base_row = &base[start..][..width];
				if plane.signal.uses_tile() {
					let event_row = &events[start..][..width];
					for (((output, codes), events), labels) in output
						.chunks_mut(SIDE)
						.zip(base_row.chunks(SIDE))
						.zip(event_row.chunks(SIDE))
						.zip(row_tiles(y))
					{
						let class = usize::from(labels[c]);
						for ((slot, code), source) in output.iter_mut().zip(codes).zip(events) {
							let token = code[c];
							let bucket = usize::from(source[c] >> 9) % CONTEXTS;
							let table = plane.index(class, bucket) as u16;
							*slot = (table << 9) | (token & 511);
						}
					}
				} else {
					let old = causal.0[c].base as u16;
					let new = plane.base as u16;
					for (slot, code) in output.iter_mut().zip(base_row) {
						let code = code[c];
						*slot = (((code >> BASE_SHIFT) - old + new) << 9) | (code & 511);
					}
				}
			},
		)?;
		Ok((packet.len() < incumbent).then_some(packet))
	}

	pub(crate) fn offer(
		header: &[u8],
		events: &[u16],
		ranks: &[u16],
		width: usize,
		layout: Layout,
		incumbent: usize,
		prepared: &PreparedRaster,
	) -> Result<Option<Vec<u8>>> {
		let pixels = events.len() / 3;
		if width == 0 || pixels < 16_384 {
			return Ok(None);
		}
		let height = pixels / width;
		if width.div_ceil(SIDE) * height.div_ceil(SIDE) < 4 {
			return Ok(None);
		}
		let mut statistics = TileStatistics::prepare(events, ranks, width, &prepared.codes)?;
		statistics.normalize(width, height);
		let mut labels = labels(&statistics.scores)?;
		refine_labels(&statistics.histograms, &mut labels);
		pooled_packet(header, prepared, events, &labels, width, layout, incumbent)
	}

	#[cfg(test)]
	mod tests {

		#[test]
		fn tile_model_preserves_the_endpoint_alphabet() {
			let mut encoded = Vec::new();
			crate::put_small(&mut encoded, 512 + 257);
			let model = crate::entropy::read_model_with_limit::<257>(&mut encoded.as_slice()).unwrap();
			assert_eq!(model[0] & 511, 257);
			encoded.clear();
			crate::put_small(&mut encoded, 512 + 258);
			assert!(crate::entropy::read_model_with_limit::<257>(&mut encoded.as_slice()).is_err());
		}
	}
}
