#[cfg(target_arch = "x86_64")]
use crate::wavefront;
use crate::{
	COLOR_LAYOUT, CONTEXTS, Color, Error, EventEncoder, FIT_PIXELS, FITTED, Fits, Histogram, Links,
	PREDICTION_TAPS, ROW_STREAMS, Result, SYMBOLS, SymbolStream, Symbols, TAPS, bank, byte, causal_context,
	chroma, crossguide, direction, disagreement, encoder_scan, feedback, filled, fit_band, fitted_regimes,
	linear_taps, native_pool, ranked_residual, recent, regions, repeat, reserved, restore,
	reverse_planes, saturation, scan, scout_color, slope_dot, small, small_bytes, spans, spatial_tables,
	transform,
};

pub(crate) const MASKS: [u16; 4] = [255, 511, 511, 255];
pub(crate) const SOLID_ALPHA: u8 = 64;
pub(crate) const JOINT: u8 = 128;
const CHROMA_CONTEXT: usize = 32;
const ALPHA_CONTEXT: usize = CHROMA_CONTEXT + CONTEXTS * 2 * 3;
pub(crate) const REPEAT_CONTEXT: usize = ALPHA_CONTEXT + CONTEXTS;
pub(crate) const JOINT_CONTEXTS: usize = REPEAT_CONTEXT + CONTEXTS * 2;

fn repeat_context(activity: usize, neighbors: [[u16; 4]; 3]) -> usize {
	REPEAT_CONTEXT + activity * 2 + usize::from(neighbors[0] == neighbors[1])
}

pub(crate) fn joint_context(channel: usize, spatial: usize, green: u16, alpha: u16) -> usize {
	match channel {
		0 if alpha == 0 => ALPHA_CONTEXT + spatial,
		1 | 2 => {
			let magnitude = green.min(green.wrapping_neg() & 255);
			let level = usize::from(magnitude != 0) + usize::from(magnitude >= 8);
			CHROMA_CONTEXT + (spatial - CONTEXTS) * 3 + level
		},
		_ => spatial,
	}
}

pub(crate) fn channel_order(channels: usize, joint: bool) -> &'static [usize] {
	match (channels, joint) {
		(1, _) => &[0],
		(2, _) => &[0, 1],
		(3, _) => &[0, 1, 2],
		(_, true) => &[3, 0, 1, 2],
		_ => &[0, 1, 2, 3],
	}
}

pub(crate) fn joint_pixel(plain: &[u16], flags: u8) -> impl DoubleEndedIterator<Item = u16> {
	let reuse = flags & 3;
	let context = REPEAT_CONTEXT + usize::from((flags >> 2) & 15);
	let mut events = [0; 5];
	events[0] = (context as u16) << 9 | u16::from(reuse);
	let count = if reuse == 3 {
		let green = plain[0] & 511;
		let alpha = u16::from(flags & 64 == 0);
		for (i, &c) in channel_order(plain.len(), true).iter().enumerate() {
			let event = plain[c];
			let context = joint_context(c, usize::from(event >> 9), green, alpha);
			events[i + 1] = (context as u16) << 9 | (event & 511);
		}
		plain.len() + 1
	} else {
		1
	};
	events.into_iter().take(count)
}

pub(crate) struct BandPackets {
	pub(crate) packet: Vec<u8>,
	pub(crate) faster: Option<Vec<u8>>,
	pub(crate) saved: usize,
}

struct BandRates {
	raw: usize,
	spans: usize,
	pruned: usize,
}

pub(crate) fn encode_band(raw: &[u8], width: usize, fuse: bool) -> Result<BandPackets> {
	let base = encode_band_channels::<false>(raw, width, None, false, fuse)?;
	if let Some(packet) = grid::encode(raw, width, base.packet.len())? {
		Ok(BandPackets { packet, faster: None, saved: 0 })
	} else {
		Ok(base)
	}
}

fn encode_band_channels<const GRID: bool>(
	raw: &[u8],
	width: usize,
	planes: Option<usize>,
	phased: bool,
	fuse: bool,
) -> Result<BandPackets> {
	let pixels = raw.len() / 4;
	let optimize = pixels >= FIT_PIXELS;
	let constant = if optimize { raw[3] } else { 255 };
	let fixed_alpha = raw.chunks_exact(4).all(|p| p[3] == constant);
	let gray = optimize && fixed_alpha && raw.chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2]);
	let channels = if gray {
		1
	} else if fixed_alpha {
		3
	} else {
		4
	};
	let channels = if GRID { planes.unwrap_or(channels) } else { channels };
	let phased = GRID && phased;
	let alpha_byte = fixed_alpha && constant != 255;
	let region_bit = if phased { 0 } else { (regions::context_offset(channels) as u16) << 9 };
	let tag = channels as u8 | if alpha_byte { SOLID_ALPHA } else { 0 };
	let offer_spans = optimize
		&& (!GRID || channels != 2)
		&& spans::should_offer(raw, width)
		&& (!fuse || repeat::classify_repeats(raw, width).is_none());
	let (spans, protect_spans) = if offer_spans {
		let (packet, reused) = spans::encode(raw, width, channels, constant)?;
		let useful = packet.len() < raw.len();
		(useful.then_some((packet, reused)), useful && reused)
	} else {
		(None, false)
	};
	let mut rates = BandRates {
		raw: raw.len() + 1,
		spans: spans.as_ref().map_or(usize::MAX, |(packet, _)| packet.len()),
		pruned: usize::MAX,
	};
	let mut plain_counts = filled((channels + usize::from(phased)) * CONTEXTS, [0; SYMBOLS])?;
	let mut joint_counts = filled(JOINT_CONTEXTS, [0; SYMBOLS])?;
	let mut plain = reserved(pixels * channels)?;
	let mut flags = reserved(pixels)?;
	let mut best = None::<Vec<u8>>;
	let rows = pixels / width;
	let split_rows = !GRID && width >= 64 && rows >= 2 * ROW_STREAMS;
	let color = if optimize && width >= 32 && rows >= 16 && channels >= 3 && !protect_spans {
		scout_color(raw, width, rows)
	} else {
		Color::BASE
	};
	let fits = fit_band(raw, width, rows, channels, color, phased);
	if fuse
		&& channels == 3
		&& split_rows
		&& !offer_spans
		&& let Some(weights) = fits
	{
		let links = chroma::fit(raw, width, rows, color, &weights);
		if let Some(packet) =
			late_pool::direct_band(raw, width, tag, color, weights, links, rates.raw)?
		{
			return Ok(BandPackets { packet, faster: None, saved: 0 });
		}
	}
	let fitted_only = fits.is_some() && !offer_spans;
	let mut fitted_links = Links::default();
	for model in std::iter::once(None).chain(fits.iter().map(Some)).skip(usize::from(fitted_only)) {
		plain_counts.fill([0; SYMBOLS]);
		plain.clear();
		let fitted = model.is_some();
		let links = if split_rows && channels >= 3 {
			model.map_or_else(Links::default, |weights| chroma::fit(raw, width, rows, color, weights))
		} else {
			Links::default()
		};
		if fitted {
			fitted_links = links;
		}
		let mut ranks = (fitted && split_rows && !phased && channels >= 3)
			.then(|| reserved(pixels * channels))
			.transpose()?;
		if channels == 3
			&& let (Some(weights), Some(ranks)) = (model, ranks.as_mut())
		{
			encoder_scan::fitted_rgb(
				raw,
				width,
				encoder_scan::Settings { weights, color, links, local_links: None, strips: None },
				&mut plain,
				Some(ranks),
				None,
			)?;
			for &event in &plain {
				plain_counts[usize::from(event >> 9)][usize::from(event & 511)] += 1;
			}
		} else {
			scan(width, rows, channels, model, phased, |i, forecast| {
				let rgba = raw[i * 4..][..4].try_into().map_err(|_| Error::Invalid)?;
				let mut actual = if fitted { color.apply(rgba) } else { transform(rgba) };
				if alpha_byte {
					actual[3] = 255;
				}
				let mut error = [0i16; 4];
				let mut green_error = 0i8;
				let mut chroma_hint = 0;
				for c in 0..channels {
					let (low, mask) = if fitted { (color.lower(c, actual), 255) } else { (0, MASKS[c]) };
					let base = i32::from(forecast.pixels[c].clamp(low, low + mask));
					let guess = if links.enabled() {
						let correction = match c {
							0 => {
								green_error = chroma::byte_error(i32::from(actual[0]) - base);
								0
							},
							1 => {
								let opponent = chroma::byte_error(i32::from(actual[1]) - base);
								chroma_hint = links.second_sum(green_error, opponent, 0);
								links.first_sum(green_error, 0)
							},
							2 => chroma_hint,
							_ => 0,
						};
						let correction = (correction + i32::from(forecast.fractions[c])) >> 6;
						(base + correction).clamp(i32::from(low), i32::from(low + mask)) as u16
					} else {
						base as u16
					};
					error[c] = actual[c] as i16 - guess as i16;
					let delta = error[c] as u16;
					let symbol = if forecast.reverse[c] { delta.wrapping_neg() } else { delta } & mask;
					let context = forecast.contexts[c];
					if let Some(ranks) = &mut ranks {
						let left = i32::from(guess - low);
						let right = i32::from(mask) - left;
						let error = i32::from(error[c]);
						let rank = if forecast.reverse[c] {
							ranked_residual::rank(-error, right, left)
						} else {
							ranked_residual::rank(error, left, right)
						};
						ranks.push((context as u16) << 9 | rank);
					}
					plain_counts[context][usize::from(symbol)] += 1;
					plain.push((context as u16) << 9 | symbol);
				}
				if !fitted {
					let repeat =
						forecast.neighbors.iter().position(|&neighbor| neighbor == actual).unwrap_or(3);
					let context = repeat_context(forecast.contexts[0], forecast.neighbors) - REPEAT_CONTEXT;
					flags.push(((context * 4 + repeat) as u8) | (u8::from(actual[3] == 0) << 6));
				}
				Ok((actual, error))
			})?;
		}
		let mut header = [0u8; 6 + 4 * 3 * TAPS * 2];
		header[0] = tag | if fitted { FITTED } else { 0 };
		header[1] = constant;
		let prefix = 1 + usize::from(alpha_byte);
		let mut length = prefix;
		if let Some(weights) = model {
			let groups = if phased { 2 } else { 3 };
			for weight in weights[..channels].iter().flat_map(|w| &w[..groups]).flatten() {
				let code = ((weight << 1) ^ (weight >> 15)) as u16;
				let (encoded, count) = small_bytes(code);
				header[length..length + count].copy_from_slice(&encoded[..count]);
				length += count;
			}
			if phased {
				header[0] |= COLOR_LAYOUT;
			} else if color.id != 0 || links.enabled() {
				header[0] |= COLOR_LAYOUT;
				header[length] = color.id | (u8::from(links.enabled()) << 7);
				length += 1;
				if links.enabled() {
					header[length..length + 3].copy_from_slice(&links.0.map(|weight| weight as u8));
					length += 3;
				}
			}
		}
		if fitted && !protect_spans && !phased {
			if channels == 3
				&& split_rows
				&& fitted_only
				&& let Some(ranks) = &ranks
			{
				best = raster_drafts::choose(
					&mut plain,
					ranks,
					width,
					&header[..length],
					&plain_counts,
					region_bit,
					rates.raw,
				)?;
				continue;
			}
			let limit = best.as_ref().map_or(raw.len() + 1, Vec::len).min(rates.spans);
			if let Some(packet) =
				regions::encode(&mut plain, width, channels, &header[..length], limit, split_rows)?
			{
				best = Some(packet);
			}
		}
		if fitted {
			consider_band(&mut best, &mut rates, &header[..length], &plain_counts, |encoder| {
				if split_rows {
					encoder.pack_rows(&plain, width, channels, region_bit)
				} else {
					encoder.pack(plain.len(), reverse_planes(&plain, channels).map(|event| event & !region_bit))
				}
			})?;
			if let (Some(ranks), Some(incumbent)) = (ranks, &best)
				&& let Some(candidate) =
					ranked_residual::encode(&ranks, width, channels, &header[..length], incumbent.len())?
			{
				best = Some(candidate);
			}
			continue;
		}
		consider_band(
			&mut best,
			&mut rates,
			&header[..length],
			&plain_counts[..channels * CONTEXTS],
			|encoder| encoder.pack(plain.len(), plain.iter().rev().map(|&event| event & !region_bit)),
		)?;
		let mut joint_count = 0;
		let linked = plain.chunks_exact(channels).zip(flags.iter().copied());
		for (pixel, state) in linked.clone() {
			for event in joint_pixel(pixel, state) {
				joint_counts[usize::from(event >> 9)][usize::from(event & 511)] += 1;
				joint_count += 1;
			}
		}
		header[0] = tag | JOINT;
		consider_band(&mut best, &mut rates, &header[..prefix], &joint_counts, |encoder| {
			if split_rows && channels == 3 {
				return encoder.pack_joint_rows(&plain, &flags, width, joint_count);
			}
			encoder.pack(joint_count, linked.rev().flat_map(|(pixel, state)| joint_pixel(pixel, state).rev()))
		})?;
	}
	if fuse
		&& split_rows
		&& channels == 3
		&& offer_spans
		&& let Some(old) = &best
		&& (old[0] == ranked_residual::TAG || old[0] & (FITTED | JOINT) == FITTED | JOINT)
		&& old.len() < rates.spans
		&& let Some(weights) = fits
		&& let Some(packet) =
			late_pool::direct_band(raw, width, tag, color, weights, fitted_links, old.len())?
		&& packet.len() < old.len()
	{
		best = Some(packet);
	}
	let reference = best.as_ref().map_or(rates.raw, Vec::len).min(rates.pruned);
	let mut faster = None;
	if let Some((span, mostly_copies)) = spans {
		if span.len() <= reference {
			return Ok(BandPackets { saved: reference - span.len(), packet: span, faster: None });
		}
		if mostly_copies {
			faster = Some(span);
		}
	}
	let packet = match best {
		Some(packet) => packet,
		None => {
			let mut stored = reserved(rates.raw)?;
			stored.push(0);
			stored.extend_from_slice(raw);
			stored
		},
	};
	Ok(BandPackets { packet, faster, saved: 0 })
}

fn consider_band(
	best: &mut Option<Vec<u8>>,
	rates: &mut BandRates,
	prefix: &[u8],
	histograms: &[Histogram],
	pack: impl FnOnce(EventEncoder) -> Result<Vec<u8>>,
) -> Result<()> {
	let limit = best.as_ref().map_or(rates.raw, Vec::len);
	let encoder = EventEncoder::new(prefix, histograms)?;
	let bound = encoder.lower_bound();
	if bound < limit {
		if rates.spans <= bound {
			rates.pruned = rates.pruned.min(bound);
			return Ok(());
		}
		let packet = pack(encoder)?;
		if packet.len() < limit {
			*best = Some(packet);
		}
	}
	Ok(())
}

fn decode_planar(
	next: impl FnMut(usize, usize, u8) -> Result<u16>,
	dest: &mut [u8],
	raster: &FittedRaster<'_>,
) -> Result<()> {
	if raster.linked() {
		decode_planar_impl::<true>(next, dest, raster)
	} else {
		decode_planar_impl::<false>(next, dest, raster)
	}
}

fn decode_planar_impl<const LINKED: bool>(
	mut next: impl FnMut(usize, usize, u8) -> Result<u16>,
	dest: &mut [u8],
	raster: &FittedRaster<'_>,
) -> Result<()> {
	let width = raster.width;
	let mut history = filled(width + 1, PlaneHistory::default())?;
	let pixels = dest.as_chunks_mut::<4>().0;
	let needs_prior = raster.pool.is_some_and(|pool| pool.needs_prior(1) || pool.needs_prior(2));
	let needs_prior =
		needs_prior || raster.context_trees.is_some_and(|map| map.needs_prior(1) || map.needs_prior(2));
	let mut prior = if needs_prior { filled(pixels.len(), 0u8)? } else { Vec::new() };
	let mut guide = crossguide::Reader::new(raster.guide.unwrap_or_default(), pixels.len())?;
	for (channel, groups) in raster.weights.iter().enumerate() {
		let origin = [0, 255, 255, 255][channel];
		history.fill(PlaneHistory { north: origin, previous: origin, error: 0 });
		let scan = PlaneScan {
			bank: raster.banks.get(channel).copied().unwrap_or_default(),
			width,
			groups: raster.color.prediction_taps(channel, *groups),
			strips: raster.strips,
			origin,
			color: raster.color,
			alpha: raster.alpha,
			links: raster.links,
			local_links: raster.local_links,
			region_map: raster.regions,
			region_step: regions::context_offset(raster.weights.len()),
			pooled: raster.pool.map(|pool| pool.0[channel]),
			save_error_class: raster.pool.is_some_and(|pool| pool.needs_prior(channel + 1)),
			tree: raster.context_trees.and_then(|map| map.trees[channel]),
			lookup: raster.context_trees.and_then(|map| map.lookups[channel]),
			save_tree_prior: raster.context_trees.is_some_and(|map| map.needs_prior(channel + 1)),
			spatial: raster.spatial,
			direct_symbols: raster.direct_symbols,
		};
		let terms = {
			guide.prepare(pixels, width, raster.color.order[0], channel);
			guide.plane_mut(channel)
		};
		match channel {
			0 => scan.run::<0, false, LINKED>(&mut next, pixels, &mut history, &mut prior, terms)?,
			1 => scan.run::<1, false, LINKED>(&mut next, pixels, &mut history, &mut prior, terms)?,
			2 => scan.run::<2, false, LINKED>(&mut next, pixels, &mut history, &mut prior, terms)?,
			_ => scan.run::<3, false, LINKED>(&mut next, pixels, &mut history, &mut prior, terms)?,
		}
	}
	if raster.weights.len() == 1 {
		for pixel in pixels {
			pixel[0] = pixel[1];
			pixel[2] = pixel[1];
		}
	}
	Ok(())
}

fn decode_checkerboard(
	mut symbols: Symbols<'_>,
	dest: &mut [u8],
	width: usize,
	weights: [[i16; TAPS]; 3],
	alpha: u8,
) -> Result<()> {
	let mut history = filled(width + 1, PlaneHistory::default())?;
	let pixels = dest.as_chunks_mut::<4>().0;
	let scan = PlaneScan {
		bank: bank::Plane::default(),
		width,
		groups: weights.map(linear_taps),
		origin: 0,
		color: Color::BASE,
		alpha,
		strips: None,
		links: Links::default(),
		region_map: None,
		region_step: 0,
		local_links: None,
		pooled: None,
		save_error_class: false,
		tree: None,
		lookup: None,
		save_tree_prior: false,
		spatial: None,
		direct_symbols: 0,
	};
	scan.run::<0, true, false>(
		&mut |_, context, _| symbols.next(context),
		pixels,
		&mut history,
		&mut [],
		(&[], &mut []),
	)?;
	for pixel in pixels {
		pixel[0] = pixel[1];
		pixel[2] = pixel[1];
	}
	symbols.finish()
}

#[derive(Clone, Copy, Default)]
struct PlaneHistory {
	north: u16,
	previous: u16,
	error: i16,
}

struct PlaneScan<'a> {
	bank: bank::Plane<'a>,
	width: usize,
	groups: [[i32; PREDICTION_TAPS]; 3],
	strips: Option<fitted_regimes::strips::Map<'a>>,
	origin: u16,
	color: Color,
	alpha: u8,
	links: Links,
	local_links: Option<feedback::LinkGrid<'a>>,
	region_map: Option<&'a regions::Regions<'a>>,
	region_step: usize,
	pooled: Option<native_pool::Plane>,
	save_error_class: bool,
	tree: Option<causal_context::context_tree::WireTree<'a>>,
	lookup: Option<causal_context::context_lookup::Lookup>,
	save_tree_prior: bool,
	spatial: Option<spatial_tables::Map<'a>>,
	direct_symbols: u8,
}

struct PlaneRow {
	y: usize,
	groups: [[i32; PREDICTION_TAPS]; 3],
	blend: Option<(fitted_regimes::Regime, [[i32; PREDICTION_TAPS]; 8])>,
	west: [u16; 6],
	error: i16,
	lag: i32,
}

struct Prediction {
	context: usize,
	extent: u8,
	center: u8,
	corrected: u8,
	lower: u16,
	base: i32,
	reverse: bool,
}

impl PlaneScan<'_> {
	fn run<const C: usize, const PHASED: bool, const LINKED: bool>(
		&self,
		next: &mut impl FnMut(usize, usize, u8) -> Result<u16>,
		pixels: &mut [[u8; 4]],
		history: &mut [PlaneHistory],
		prior: &mut [u8],
		(corrections, guide_errors): (&[i16], &mut [i16]),
	) -> Result<()> {
		let order = self.color.order;
		let column = order[C];
		let slope = self.color.slope.get(C).copied().unwrap_or_default();
		let envelope = self.color.envelope.get(C).copied().unwrap_or_default();
		let blend_regime = self.color.regimes.get(C).copied().filter(|r| !PHASED && r.blend());
		let mut segment_end = if self.region_map.is_some() { 0 } else { usize::MAX };
		let mut segment_offset = 0;
		let width = self.width;
		let height = pixels.len() / width;
		let paired = !PHASED
			&& width >= 3
			&& self.direct_symbols == saturation::DIRECT_RANK_TAG
			&& self.tree.is_none()
			&& self.lookup.is_none()
			&& self.spatial.is_none()
			&& self.region_map.is_none()
			&& !self.save_tree_prior;
		let row = |y| {
			let groups = self.strips.map_or(self.groups, |map| map.weights(C, map.label(y, C), self.groups));
			let blend = blend_regime.map(|r| (r, fitted_regimes::blend_taps(groups)));
			PlaneRow { y, groups, blend, west: [self.origin; 6], error: 0, lag: 0 }
		};
		macro_rules! predict {
			($row:ident, $x:expr) => {{
				let row = &mut $row;
				let x = $x;
				let y = row.y;
				let groups = &row.groups;
				let blend = &row.blend;
				let [left, nw, ww, nww, west3, above_left] = row.west;
				let west_error = row.error;
				let mut lag_sum = row.lag;
				let sample = history[x];
				let ne = history[x + 1].north;
				let north = sample.north;
				let h = north.abs_diff(nw);
				let v = left.abs_diff(nw);
				let top_error = sample.error;
				let dx = h + left.abs_diff(ww);
				let dy = v + north.abs_diff(sample.previous);
				let texture = h.max(v) + ne.abs_diff(north) + dx.min(dy);
				let neighbors = west_error.unsigned_abs() + top_error.unsigned_abs();
				let history = recent(&mut lag_sum, i32::from(neighbors)) as u16;
				let spread = texture + neighbors;
				row.lag = lag_sum;
				let pos = y * self.width + x;
				let pixel = &pixels[pos];
				if pos == segment_end
					&& let Some(regions) = self.region_map
				{
					let (end, label) = regions.segment(pos);
					segment_end = end;
					segment_offset = label * self.region_step;
				}
				let phase = if PHASED { (x ^ y) & 1 } else { 0 };
				let taps = [left, north, nw, ne, sample.previous, ww, nww, west3, above_left];
				let ordinary = || {
					let group = if PHASED {
						phase
					} else {
						self.color
							.regimes
							.get(C)
							.map_or_else(|| direction(h, v), |regime| regime.index(left, north, nw, h, v))
					};
					(&groups[group], 8)
				};
				let (weights, shift) = blend
					.as_ref()
					.map_or_else(ordinary, |(regime, weights)| (&weights[regime.blend_index(taps, h, v)], 10));
				let dot =
					taps.into_iter().zip(weights).map(|(value, weight)| i32::from(value) * weight).sum::<i32>();
				let dot = if slope == [0; 2] { dot } else { dot + slope_dot(taps.map(i32::from), slope, shift) };
				let lower = if C == 1 {
					255 - self.color.first_anchor(u16::from(pixel[order[0]]))
				} else if C == 2 {
					let a = u16::from(pixel[order[0]]);
					let d = i16::from(pixel[order[1]]) - a as i16;
					255 - self.color.anchor(a, d)
				} else {
					0
				};
				let predicted = (dot + (1 << (shift - 1))) >> shift;
				let predicted = envelope.center(predicted, i32::from(left), i32::from(north), i32::from(ne));
				let [w, n, k] = [left, north, nw].map(i32::from);
				let edge = (w + n - k).clamp(w.min(n), w.max(n));
				let green_hint = pixel[3] as i8;
				let previous = pixel[order[2]] as i8;
				let cue = self.color.cue_weights(C);
				let strength = chroma::activity(cue, green_hint, previous);
				let spread = spread + disagreement(predicted, edge) + strength as u16;
				let spread = (spread + history.min(2 * spread + 1)) >> 1;
				let bucket = (u16::BITS - spread.leading_zeros()).min(7) as usize;
				let mut context = segment_offset + (C + phase) * CONTEXTS + bucket;
				let base = (predicted - i32::from(lower)).clamp(0, 255);
				let tile_link = if LINKED && (C == 1 || C == 2) {
					self.local_links.map_or([0; 2], |grid| grid.weights(x, y))
				} else {
					[0; 2]
				};
				let phase = ((dot >> (shift - 6)) + 32) & 63;
				let carried = if LINKED && C == 1 {
					Some(phase + self.links.first_sum(green_hint, tile_link[0]))
				} else if LINKED && C == 2 {
					Some(phase + self.links.second_sum(green_hint, previous, tile_link[1]))
				} else {
					None
				};
				let correction = carried.unwrap_or(0) >> 6;
				let center = (base + correction).clamp(0, 255) as u8;
				if let Some(pool) = self.pooled {
					use native_pool::Signal;
					let class = match pool.signal {
						Signal::Activity => 0,
						Signal::Fraction | Signal::FractionEdge => {
							let step = if pool.signal == Signal::FractionEdge { (edge - predicted).signum() } else { 0 };
							let fraction = (carried.unwrap_or(phase) >> 4) & 3;
							let class = (fraction + step).clamp(0, 3) as usize;
							if west_error + top_error < 0 { class ^ 3 } else { class }
						},
						Signal::Edge => {
							let near = center.min(255 - center);
							usize::from(near >= 2) + usize::from(near >= 8) + usize::from(near >= 32)
						},
						Signal::Brightness => usize::from(if C == 0 { center } else { pixel[order[0]] }) / 64,
						Signal::PriorError if C == 0 => 0,
						Signal::PriorError => usize::from(prior[pos] & 3),
						Signal::Direction => {
							if h | v == 0 {
								3
							} else {
								direction(h, v)
							}
						},
						Signal::Corner => {
							usize::from(nw < left.min(north) || nw > left.max(north))
								+ 2 * usize::from(left > north)
						},
						Signal::Tile => self.spatial.ok_or(Error::Invalid)?.label(x, y, C),
					};
					context = pool.index(class, bucket);
				}
				let cues = || causal_context::context_tree::Cues {
					bucket: bucket as u8,
					colors: [left, north, nw].map(i32::from),
					errors: [west_error, top_error].map(i32::from),
					center: i32::from(center),
					brightness: i32::from(if C == 0 { center } else { pixel[order[0]] }),
					prior: prior.get(pos).copied().unwrap_or(0) >> 4,
				};
				if let Some(tree) = self.tree {
					context = tree.table(cues());
				}
				if let Some(lookup) = self.lookup {
					context = lookup.table(cues());
				}
				if let Some(spatial) = self.spatial.filter(|map| map.expanded()) {
					context = context * spatial_tables::LEVELS + spatial.label(x, y, C);
				}
				let reverse = west_error + top_error < 0;
				let corrected = if corrections.is_empty() {
					center
				} else {
					(i32::from(center) + i32::from(corrections[pos])).clamp(0, 255) as u8
				};
				let extent = if reverse { 255 - corrected } else { corrected };
				let context = context + self.bank.offset(x, y);
				Prediction { context, extent, center, corrected, lower, base, reverse }
			}};
		}
		macro_rules! store {
			($row:ident, $x:expr, $p:ident, $code:ident) => {{
				let row = &mut $row;
				let x = $x;
				let code = $code;
				let Prediction { extent, center, corrected, lower, base, reverse, .. } = $p;
				let pos = row.y * width + x;
				let pixel = &mut pixels[pos];
				let raw = match code {
					0..=255 => {
						let residual = code as u8;
						let residual = if self.direct_symbols == saturation::DIRECT_RANK_TAG {
							ranked_residual::unrank(residual, extent)
						} else {
							residual
						};
						corrected.wrapping_add(if reverse { residual.wrapping_neg() } else { residual })
					},
					256 | 257 if self.direct_symbols != 0 => (code as u8).wrapping_neg(),
					_ => return Err(Error::Invalid),
				};
				if C == 0 {
					pixel[3] =
						if LINKED { chroma::byte_error(i32::from(raw) - base) as u8 } else { self.alpha };
				} else if LINKED {
					if C == 1 {
						pixel[order[2]] = chroma::byte_error(i32::from(raw) - base) as u8;
					} else if C == 2 {
						pixel[3] = self.alpha;
					}
				}
				pixel[column] = raw;
				let west_error = i16::from(raw) - i16::from(center);
				if !guide_errors.is_empty() {
					guide_errors[pos] = west_error;
				}
				if self.save_error_class {
					prior[pos] = native_pool::Signal::error_class(u32::from(west_error.unsigned_abs()));
				}
				if self.save_tree_prior {
					prior[pos] = (prior[pos] & 3)
						| (causal_context::context_tree::magnitude(u32::from(west_error.unsigned_abs())) << 4);
				}
				let sample = &mut history[x];
				let north = sample.north;
				let left = lower + u16::from(raw);
				let [west, nw, ww, ..] = row.west;
				row.west = [left, north, west, nw, ww, sample.previous];
				row.error = west_error;
				*sample = PlaneHistory { north: left, previous: north, error: west_error };
			}};
		}
		macro_rules! single {
			($row:ident, $range:expr) => {
				for x in $range {
					let p = predict!($row, x);
					let code = next($row.y, p.context, p.extent)?;
					store!($row, x, p, code);
				}
			};
		}
		let mut y = 0;
		while y < height {
			let mut top = row(y);
			if paired && y + 1 < height {
				let mut bottom = row(y + 1);
				single!(top, 0..2);
				// stay two pixels ahead so the next row has its upper right pixel
				for x in 2..width {
					let a = predict!(top, x);
					let b = predict!(bottom, x - 2);
					let first = next(y, a.context, a.extent)?;
					let second = next(y + 1, b.context, b.extent)?;
					store!(top, x, a, first);
					store!(bottom, x - 2, b, second);
				}
				history[width].north = top.west[0];
				single!(bottom, width - 2..width);
				history[width].north = bottom.west[0];
				y += 2;
			} else {
				single!(top, 0..width);
				history[width].north = top.west[0];
				y += 1;
			}
		}
		Ok(())
	}
}

fn decode_plain_rgb(dest: &mut [u8], width: usize, alpha: u8, mut symbols: Symbols<'_>) -> Result<()> {
	let origin = [0u16, 255, 255];
	let mut above = filled(width, origin)?;
	for row in dest.chunks_exact_mut(width * 4) {
		let mut left = origin;
		let mut corner = origin;
		for (pixel, top) in row.as_chunks_mut::<4>().0.iter_mut().zip(&mut above) {
			let north = *top;
			let contexts = std::array::from_fn(|c| {
				let activity = north[c].abs_diff(corner[c]).max(left[c].abs_diff(corner[c]));
				c * CONTEXTS + (u16::BITS - activity.leading_zeros()).min(7) as usize
			});
			let residual = symbols.next_rgb(contexts)?;
			if residual[0] > MASKS[0] {
				return Err(Error::Invalid);
			}
			let value = std::array::from_fn(|c| {
				let l = left[c];
				let n = north[c];
				let predict = l + n - corner[c].clamp(l.min(n), l.max(n));
				(predict + residual[c]) & MASKS[c]
			});
			*pixel = restore([value[0], value[1], value[2], u16::from(alpha)])?;
			*top = value;
			left = value;
			corner = north;
		}
	}
	symbols.finish()
}

fn decode_joint_rgb(
	dest: &mut [u8],
	width: usize,
	alpha: u8,
	mut next: impl FnMut(usize, usize) -> Result<u16>,
) -> Result<()> {
	let origin = [0u16, 255, 255, 255];
	let mut above = filled(width, origin)?;
	for (y, row) in dest.chunks_exact_mut(width * 4).enumerate() {
		let mut left = origin;
		let mut corner = origin;
		for (pixel, top) in row.as_chunks_mut::<4>().0.iter_mut().zip(&mut above) {
			let north = *top;
			let spatial = |c: usize| {
				let range = north[c].abs_diff(corner[c]).max(left[c].abs_diff(corner[c]));
				c * CONTEXTS + (u16::BITS - range.leading_zeros()).min(7) as usize
			};
			let activity = spatial(0);
			let neighbors = [left, north, corner];
			let command = next(y, repeat_context(activity, neighbors))?;
			let value = if command == 3 {
				let mut color = origin;
				let mut green = 0;
				for c in 0..3 {
					let l = left[c];
					let n = north[c];
					let predict = l + n - corner[c].clamp(l.min(n), l.max(n));
					let context = joint_context(c, if c == 0 { activity } else { spatial(c) }, green, 255);
					let symbol = next(y, context)?;
					if symbol > MASKS[c] {
						return Err(Error::Invalid);
					}
					color[c] = (predict + symbol) & MASKS[c];
					if c == 0 {
						green = symbol;
					}
				}
				color
			} else {
				*neighbors.get(usize::from(command)).ok_or(Error::Invalid)?
			};
			*pixel = restore(value)?;
			pixel[3] = alpha;
			left = value;
			corner = north;
			*top = value;
		}
	}
	Ok(())
}

#[derive(Default)]
struct BandOptions<'a> {
	ranked: bool,
	pool: Option<native_pool::Layout>,
	guide: Option<crossguide::Layout>,
	direct_symbols: u8,
	spatial: Option<spatial_tables::Map<'a>>,
	local_links: Option<feedback::LinkGrid<'a>>,
	context_trees: Option<causal_context::context_tree::ContextMap<'a>>,
}

pub(crate) fn decode_band(mut source: &[u8], dest: &mut [u8], width: usize) -> Result<()> {
	use causal_context::context_tree;
	let mut options = BandOptions::default();
	let mut layout = byte(&mut source)?;
	if layout == feedback::TILE_LINK_TAG {
		options.local_links = Some(feedback::LinkGrid::read(&mut source, width, dest.len() / 4)?);
		layout = byte(&mut source)?;
		if !matches!(
			layout,
			native_pool::TAG
				| saturation::TAG
				| saturation::DIRECT_RANK_TAG
				| spatial_tables::TAG
				| context_tree::TAG
		) {
			return Err(Error::Invalid);
		}
	}
	match layout {
		grid::TAG => return grid::decode(source, dest, width),
		context_tree::TAG => {
			let (trees, pool) = context_tree::ContextMap::read(&mut source)?;
			options.context_trees = Some(trees);
			options.pool = pool;
			options.direct_symbols = saturation::DIRECT_RANK_TAG;
			layout = byte(&mut source)?;
		},
		spatial_tables::TAG => {
			options.spatial = Some(spatial_tables::Map::read(&mut source, width, dest.len() / 4)?);
			if byte(&mut source)? != saturation::DIRECT_RANK_TAG || byte(&mut source)? != native_pool::TAG {
				return Err(Error::Invalid);
			}
			options.direct_symbols = saturation::DIRECT_RANK_TAG;
			options.pool = Some(native_pool::Layout::read(&mut source)?);
			layout = byte(&mut source)?;
		},
		ranked_residual::TAG => {
			if byte(&mut source)? != ranked_residual::VERSION {
				return Err(Error::Invalid);
			}
			options.ranked = true;
			layout = byte(&mut source)?;
		},
		_ => {
			if layout == crossguide::TAG {
				options.guide = Some(crossguide::Layout::read(&mut source)?);
				layout = byte(&mut source)?;
				if layout == saturation::TAG {
					return Err(Error::Invalid);
				}
			}
			if matches!(layout, saturation::TAG | saturation::DIRECT_RANK_TAG) {
				options.direct_symbols = layout;
				layout = byte(&mut source)?;
			}
			if layout == native_pool::TAG {
				options.pool = Some(native_pool::Layout::read(&mut source)?);
				layout = byte(&mut source)?;
			}
		},
	}
	if (options.guide.is_some() || options.direct_symbols != 0 || options.pool.is_some())
		&& (layout & (FITTED | JOINT | regions::FLAG | 7)) != (FITTED | JOINT | 3)
	{
		return Err(Error::Invalid);
	}
	decode_band_layout::<false>(source, dest, width, layout, options)
}

fn decode_grid_band(mut source: &[u8], dest: &mut [u8], width: usize) -> Result<()> {
	let layout = byte(&mut source)?;
	decode_band_layout::<true>(source, dest, width, layout, BandOptions::default())
}

#[inline]
fn decode_band_layout<const GRID: bool>(
	mut source: &[u8],
	dest: &mut [u8],
	width: usize,
	layout: u8,
	options: BandOptions<'_>,
) -> Result<()> {
	let BandOptions { ranked, pool, guide, direct_symbols, spatial, local_links, context_trees } = options;
	if ranked && (layout & (FITTED | JOINT | regions::FLAG) != FITTED | JOINT || !matches!(layout & 7, 3 | 4)) {
		return Err(Error::Invalid);
	}
	if matches!(layout, spans::TAG | spans::SPLIT_TAG) {
		return spans::decode(source, dest, width, layout == spans::SPLIT_TAG);
	}
	if layout == 0 {
		if source.len() != dest.len() {
			return Err(Error::Invalid);
		}
		dest.copy_from_slice(source);
		return Ok(());
	}
	let channels = usize::from(layout & !(JOINT | FITTED | SOLID_ALPHA | regions::FLAG | COLOR_LAYOUT));
	let fitted = layout & FITTED != 0;
	let split_rows = layout & JOINT != 0 && fitted;
	let joint = layout & JOINT != 0 && !fitted;
	let split_joint = joint && layout & regions::FLAG != 0;
	let solid = layout & SOLID_ALPHA != 0;
	if !(matches!(channels, 1 | 3 | 4) || (GRID && channels == 2))
		|| (split_rows && GRID)
		|| (split_joint && (GRID || channels != 3))
		|| (solid && channels == 4)
	{
		return Err(Error::Invalid);
	}
	let alpha = if solid { byte(&mut source)? } else { 255 };
	let write = |dest: &mut [u8], actual| {
		let mut pixel = restore(actual)?;
		if solid {
			pixel[3] = alpha;
		}
		dest.copy_from_slice(&pixel);
		Ok(())
	};
	let phased = GRID && fitted && channels == 1 && layout & COLOR_LAYOUT != 0;
	if phased && layout & regions::FLAG != 0 {
		return Err(Error::Invalid);
	}
	let (weights, color, links) = read_raster_model(&mut source, layout, fitted, phased, split_rows, channels)?;
	let rows = dest.len() / (4 * width);
	let strips = color.strips.then(|| fitted_regimes::strips::Map::read(&mut source, rows)).transpose()?;
	let regions = if layout & regions::FLAG != 0 && !split_joint {
		if !fitted {
			return Err(Error::Invalid);
		}
		Some(regions::Regions::open(&mut source, width, rows)?)
	} else {
		None
	};
	let count = if let Some(pool) = pool {
		pool.count()
	} else if joint {
		JOINT_CONTEXTS
	} else {
		(channels + usize::from(phased)) * CONTEXTS
			+ if regions.is_some() { regions::context_offset(channels) } else { 0 }
	};
	if pool.is_some_and(|layout| layout.0.iter().any(|p| p.signal.uses_tile()))
		!= spatial.is_some_and(|map| !map.expanded())
	{
		return Err(Error::Invalid);
	}
	let count =
		if spatial.is_some_and(spatial_tables::Map::expanded) { count * spatial_tables::LEVELS } else { count };
	let count = context_trees.map_or(count, |trees| trees.count);
	let (banks, selected) = if split_rows && channels == 3 && !ranked {
		bank::read(&mut source, width, rows, count)?
	} else {
		Default::default()
	};
	let raster = FittedRaster {
		banks,
		width,
		weights: &weights[..channels],
		color,
		alpha,
		links,
		local_links,
		context_trees,
		regions: regions.as_ref(),
		pool,
		guide,
		direct_symbols,
		spatial,
		strips,
	};
	if split_joint {
		let models = Symbols::read_models::<{ SYMBOLS - 1 }>(&mut source, count)?;
		let mut streams = SymbolStream::rows::<1>(source)?;
		#[cfg(target_arch = "x86_64")]
		let accelerated =
			if let Some(result) = wavefront::decode_joint(dest, width, alpha, source, &models, &mut streams) {
				result?;
				true
			} else {
				false
			};
		#[cfg(not(target_arch = "x86_64"))]
		let accelerated = false;
		if !accelerated {
			decode_joint_rgb(dest, width, alpha, |row, context| {
				streams[row % ROW_STREAMS].next_single(&models[context])
			})?;
		}
		return streams.into_iter().try_for_each(SymbolStream::finish);
	}
	if split_rows {
		let mut models = if ranked {
			ranked_residual::read_tables(&mut source, count, channels)?
		} else if spatial.is_some() {
			Symbols::read_models::<257>(&mut source, count)?
		} else {
			Symbols::read_models::<{ SYMBOLS - 1 }>(&mut source, count)?
		};
		let limit = if direct_symbols != 0 { 257 } else { 255 };
		bank::expand(&mut source, selected, &mut models, limit)?;
		let mut streams = SymbolStream::rows::<4>(source)?;
		#[cfg(target_arch = "x86_64")]
		if let Some(result) = wavefront::decode(&raster, &models, &mut streams, dest, source, ranked) {
			result?;
			return streams.into_iter().try_for_each(SymbolStream::finish);
		}
		if ranked {
			decode_planar(
				|row, context, extent| {
					let code = ranked_residual::next(&models, &mut streams[row % ROW_STREAMS], context)?;
					let code = u8::try_from(code).map_err(|_| Error::Invalid)?;
					Ok(u16::from(ranked_residual::unrank(code, extent)))
				},
				dest,
				&raster,
			)?;
		} else {
			decode_planar(|row, context, _| streams[row % ROW_STREAMS].next_dense(&models[context]), dest, &raster)?;
		}
		return streams.into_iter().try_for_each(SymbolStream::finish);
	}
	let mut symbols = Symbols::open(source, count)?;
	if fitted {
		if phased {
			return decode_checkerboard(symbols, dest, width, weights[0], alpha);
		}
		decode_planar(|_, context, _| symbols.next(context), dest, &raster)?;
		return symbols.finish();
	}
	if joint && channels == 3 {
		decode_joint_rgb(dest, width, alpha, |_, context| symbols.next(context))?;
		return symbols.finish();
	}
	if channels == 3 {
		return decode_plain_rgb(dest, width, alpha, symbols);
	}
	scan(width, rows, channels, None, false, |i, forecast| {
		let mut actual = [0, 255, 255, 255];
		if joint {
			let reuse = symbols.next(repeat_context(forecast.contexts[0], forecast.neighbors))?;
			if reuse != 3 {
				actual = *forecast.neighbors.get(usize::from(reuse)).ok_or(Error::Invalid)?;
				write(&mut dest[i * 4..][..4], actual)?;
				return Ok((actual, [0; 4]));
			}
		}
		let mut green = 0;
		for &c in channel_order(channels, joint) {
			let context = if joint {
				joint_context(c, forecast.contexts[c], green, actual[3])
			} else {
				forecast.contexts[c]
			};
			let symbol = symbols.next(context)?;
			let mask = MASKS[c];
			if symbol > mask {
				return Err(Error::Invalid);
			}
			actual[c] = forecast.pixels[c].min(mask).wrapping_add(symbol) & mask;
			if c == 0 {
				green = symbol;
			}
		}
		write(&mut dest[i * 4..][..4], actual)?;
		Ok((actual, [0; 4]))
	})?;
	symbols.finish()
}

fn read_raster_model(
	source: &mut &[u8],
	layout: u8,
	fitted: bool,
	phased: bool,
	split_rows: bool,
	channels: usize,
) -> Result<(Fits, Color, Links)> {
	let mut weights = [[[0; TAPS]; 3]; 4];
	if fitted {
		let groups = if phased { 2 } else { 3 };
		for weight in weights[..channels].iter_mut().flat_map(|w| &mut w[..groups]).flatten() {
			let code = small(source)?;
			*weight = ((code >> 1) as i16) ^ -((code & 1) as i16);
			if !(-640..=640).contains(weight) {
				return Err(Error::Invalid);
			}
		}
	}
	let mut links = Links::default();
	let color = if layout & COLOR_LAYOUT != 0 && !phased {
		if !fitted || channels == 1 {
			return Err(Error::Invalid);
		}
		let code = byte(source)?;
		if code & 128 != 0 {
			if !split_rows || channels < 3 {
				return Err(Error::Invalid);
			}
			for weight in &mut links.0 {
				*weight = byte(source)? as i8;
				if !(-96..=96).contains(weight) {
					return Err(Error::Invalid);
				}
			}
			if !links.enabled() {
				return Err(Error::Invalid);
			}
		}
		if code & 64 != 0 {
			if !split_rows || channels != 3 {
				return Err(Error::Invalid);
			}
			let mut color = Color::from_id(code & 63)?;
			fitted_regimes::read(source, &mut color)?;
			return Ok((weights, color, links));
		}
		Color::from_id(code & 127)?
	} else {
		Color::BASE
	};
	Ok((weights, color, links))
}

pub(crate) struct FittedRaster<'a> {
	pub(crate) banks: [bank::Plane<'a>; 3],
	pub(crate) width: usize,
	pub(crate) weights: &'a [[[i16; TAPS]; 3]],
	pub(crate) strips: Option<fitted_regimes::strips::Map<'a>>,
	pub(crate) color: Color,
	pub(crate) alpha: u8,
	pub(crate) links: Links,
	pub(crate) local_links: Option<feedback::LinkGrid<'a>>,
	pub(crate) context_trees: Option<causal_context::context_tree::ContextMap<'a>>,
	pub(crate) regions: Option<&'a regions::Regions<'a>>,
	pub(crate) pool: Option<native_pool::Layout>,
	pub(crate) spatial: Option<spatial_tables::Map<'a>>,
	pub(crate) guide: Option<crossguide::Layout>,
	pub(crate) direct_symbols: u8,
}

impl FittedRaster<'_> {
	pub(crate) fn linked(&self) -> bool {
		self.links.enabled() || self.color.cue != 0 || self.local_links.is_some()
	}
}

mod raster_drafts {
	use crate::{EventEncoder, Histogram, Result, ranked_residual, regions};

	enum Draft {
		Regional(EventEncoder),
		Flat(EventEncoder),
		Ranked(ranked_residual::Prepared),
	}

	impl Draft {
		fn price(&self) -> (u64, usize) {
			match self {
				Self::Regional(encoder) | Self::Flat(encoder) => {
					(encoder.row_size_estimate(), encoder.row_size_lower_bound())
				},
				Self::Ranked(prepared) => prepared.price(),
			}
		}
	}

	pub(super) fn choose(
		plain: &mut [u16],
		ranks: &[u16],
		width: usize,
		header: &[u8],
		counts: &[Histogram],
		region_bit: u16,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let candidates = [
			regions::prepare(plain, width, 3, header)?.map(Draft::Regional),
			Some(Draft::Flat(EventEncoder::new(header, counts)?)),
			Some(Draft::Ranked(ranked_residual::prepare(ranks, 3, header)?)),
		];
		let mut order = [0, 1, 2];
		let prices = candidates
			.each_ref()
			.map(|draft| draft.as_ref().map_or((u64::MAX, usize::MAX), Draft::price));
		order.sort_unstable_by_key(|&i| (prices[i].0, i));
		let mut candidates = candidates;
		let mut best = None;
		let mut winner = (limit, 0);
		for i in order {
			if (prices[i].1, i) >= winner {
				continue;
			}
			let Some(candidate) = candidates[i].take() else { continue };
			let packet = match candidate {
				Draft::Regional(encoder) => encoder.pack_rows(plain, width, 3, 0)?,
				Draft::Flat(encoder) => encoder.pack_rows(plain, width, 3, region_bit)?,
				Draft::Ranked(prepared) => prepared.pack(ranks, width, 3)?,
			};
			if (packet.len(), i) < winner {
				winner = (packet.len(), i);
				best = Some(packet);
			}
		}
		Ok(best)
	}
}

mod grid {
	use super::{decode_grid_band, encode_band_channels};
	use crate::{Error, Result, byte, filled, reserved, take, word};

	pub(crate) const TAG: u8 = 25;
	const ORDER: [usize; 3] = [1, 0, 2];

	fn channels(mask: u8) -> impl Iterator<Item = (usize, usize)> {
		ORDER.into_iter().filter(move |&c| mask & (1 << c) != 0).enumerate()
	}

	fn anchor(at: usize, phase: usize) -> usize {
		at.saturating_sub(phase) / 2
	}

	fn atlas_phases(pixels: &[[u8; 4]], width: usize, height: usize) -> (u8, u8) {
		let mut mask = 0;
		let mut packed = 0;
		let mut scores = [[0; 4]; 3];
		for y in 0..16 {
			let row = 2 * (y * (height / 2 - 2) / 15);
			for x in 0..16 {
				let col = 2 * (x * (width / 2 - 2) / 15);
				for phase in 0..4 {
					let i = (row + (phase >> 1)) * width + col + (phase & 1);
					for (c, plane) in scores.iter_mut().enumerate() {
						let a = pixels[i][c];
						plane[phase] +=
							[1, width, width + 1].into_iter().filter(|&d| pixels[i + d][c] == a).count();
					}
				}
			}
		}
		for (channel, &values) in scores.iter().enumerate() {
			let mut order = [0, 1, 2, 3];
			order.sort_unstable_by_key(|&phase| std::cmp::Reverse(values[phase]));
			let best = values[order[0]];
			if best * 100 >= 95 * 768 && best >= values[order[1]] + 24 {
				mask |= 1 << channel;
				packed |= (order[0] as u8) << (2 * channel);
			}
		}
		(mask, packed)
	}

	fn add_patch(out: &mut Vec<u8>, mut gap: usize, delta: u8) -> Result<()> {
		out.try_reserve(5).map_err(|_| Error::Allocation)?;
		while gap >= 128 {
			out.push((gap as u8) | 128);
			gap >>= 7;
		}
		out.extend_from_slice(&[gap as u8, delta]);
		Ok(())
	}

	fn patch_gap(source: &mut &[u8]) -> Result<usize> {
		let mut gap = 0;
		for shift in [0, 7, 14] {
			let v = byte(source)?;
			gap |= usize::from(v & 127) << shift;
			if v < 128 {
				return Ok(gap);
			}
		}
		Err(Error::Invalid)
	}

	pub(crate) fn encode(raw: &[u8], width: usize, limit: usize) -> Result<Option<Vec<u8>>> {
		let pixels = raw.as_chunks::<4>().0;
		let height = pixels.len() / width;
		if pixels.len() < crate::FIT_PIXELS || width < 32 || height < 32 {
			return Ok(None);
		}
		let (mask, phases) = atlas_phases(pixels, width, height);
		let alpha = pixels[0][3];
		if mask == 0 || pixels.iter().any(|p| p[3] != alpha) {
			return Ok(None);
		}
		let kept = mask ^ 7;
		let aw = width.div_ceil(2);
		let ah = height.div_ceil(2);
		let mut anchors = filled(aw * ah, [0, 0, 0, 255u8])?;
		for (slot, channel) in channels(mask) {
			let phase = usize::from((phases >> (2 * channel)) & 3);
			for (y, row) in anchors.chunks_mut(aw).enumerate() {
				let sy = (2 * y + (phase >> 1)).min(height - 1);
				for (x, pixel) in row.iter_mut().enumerate() {
					let sx = (2 * x + (phase & 1)).min(width - 1);
					pixel[ORDER[slot]] = pixels[sy * width + sx][channel];
				}
			}
		}
		let anchors_packet = encode_band_channels::<true>(
			anchors.as_flattened(),
			aw,
			Some(mask.count_ones() as usize),
			false,
			false,
		)?
		.packet;
		let base = if kept == 0 {
			Vec::new()
		} else {
			let mut planes = filled(pixels.len(), [0, 0, 0, 255u8])?;
			for (from, to) in pixels.iter().zip(&mut planes) {
				for (slot, channel) in channels(kept) {
					to[ORDER[slot]] = from[channel];
				}
			}
			encode_band_channels::<true>(
				planes.as_flattened(),
				width,
				Some(kept.count_ones() as usize),
				kept == 2,
				false,
			)?
			.packet
		};
		let prefix_len = 12 + base.len() + anchors_packet.len();
		if prefix_len >= limit {
			return Ok(None);
		}
		let mut combined = reserved(prefix_len)?;
		combined.extend_from_slice(&[TAG, mask, phases, alpha]);
		combined.extend_from_slice(&(base.len() as u32).to_le_bytes());
		combined.extend_from_slice(&(anchors_packet.len() as u32).to_le_bytes());
		combined.extend_from_slice(&base);
		combined.extend_from_slice(&anchors_packet);
		let mut next = 0;
		// go pixel by pixel in rgb order so the offsets only go forward
		let slots: [Option<usize>; 3] =
			std::array::from_fn(|c| channels(mask).find_map(|(s, p)| (c == p).then_some(s)));
		for (y, row) in pixels.chunks_exact(width).enumerate() {
			for (x, pixel) in row.iter().enumerate() {
				for (channel, &slot) in slots.iter().enumerate() {
					if let Some(slot) = slot {
						let phase = usize::from((phases >> (2 * channel)) & 3);
						let i = anchor(y, phase >> 1) * aw + anchor(x, phase & 1);
						let delta = pixel[channel].wrapping_sub(anchors[i][ORDER[slot]]);
						if delta != 0 {
							let pos = 3 * (y * width + x) + channel;
							add_patch(&mut combined, pos - next, delta)?;
							next = pos + 1;
						}
					}
				}
			}
			if combined.len() >= limit {
				return Ok(None);
			}
		}
		Ok(Some(combined))
	}

	pub(crate) fn decode(mut source: &[u8], dest: &mut [u8], width: usize) -> Result<()> {
		let mask = byte(&mut source)?;
		let phases = byte(&mut source)?;
		let alpha = byte(&mut source)?;
		let kept = mask ^ 7;
		let height = dest.len() / 4 / width;
		if !(1..=7).contains(&mask) || width < 2 || height < 2 || phases >= 64 {
			return Err(Error::Invalid);
		}
		let base_len = word(&mut source)? as usize;
		let anchors_len = word(&mut source)? as usize;
		let base = take(&mut source, base_len)?;
		let anchors = take(&mut source, anchors_len)?;
		if base.first() == Some(&TAG) || anchors.first() == Some(&TAG) || base.is_empty() != (kept == 0) {
			return Err(Error::Invalid);
		}
		if kept != 0 {
			decode_grid_band(base, dest, width)?;
		}
		let aw = width.div_ceil(2);
		let mut grid = filled(4 * aw * height.div_ceil(2), 0u8)?;
		decode_grid_band(anchors, &mut grid, aw)?;
		let grid = grid.as_chunks::<4>().0;
		let pixels = dest.as_chunks_mut::<4>().0;
		for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
			for (x, pixel) in row.iter_mut().enumerate() {
				let old = *pixel;
				for (slot, channel) in channels(kept) {
					pixel[channel] = old[ORDER[slot]];
				}
				for (slot, channel) in channels(mask) {
					let phase = usize::from((phases >> (2 * channel)) & 3);
					let i = anchor(y, phase >> 1) * aw + anchor(x, phase & 1);
					pixel[channel] = grid[i][ORDER[slot]];
				}
				pixel[3] = alpha;
			}
		}
		let mut next = 0;
		while !source.is_empty() {
			let pos = next + patch_gap(&mut source)?;
			let channel = pos % 3;
			let delta = byte(&mut source)?;
			if mask & (1 << channel) == 0 || delta == 0 {
				return Err(Error::Invalid);
			}
			let pixel = pixels.get_mut(pos / 3).ok_or(Error::Invalid)?;
			pixel[channel] = pixel[channel].wrapping_add(delta);
			next = pos + 1;
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn shifted_planes_preserve_odd_edges_and_sparse_corrections() {
			let width = 257;
			let height = 263;
			let mut original = Vec::new();
			for y in 0..height {
				for x in 0..width {
					original.push([
						(37 * anchor(x, 1) + 91 * anchor(y, 0)) as u8,
						(53 * x + 47 * y) as u8,
						(109 * anchor(x, 0) + 43 * anchor(y, 1)) as u8,
						117,
					]);
				}
			}
			for (at, channel) in [(0, 0), (19302, 2), (width * height - 1, 0)] {
				original[at][channel] ^= 3;
			}
			let raw = original.as_flattened();
			let packet = encode(raw, width, raw.len()).unwrap().unwrap();
			let mut restored = vec![0u8; raw.len()];
			crate::decode_band(&packet, &mut restored, width).unwrap();
			assert_eq!(raw, restored);
		}
	}
}

mod late_pool {
	use crate::{
		COLOR_LAYOUT, Error, FITTED, JOINT, Result, SOLID_ALPHA, causal_context, encoder_scan, reserved,
	};

	pub(crate) fn direct_band(
		raw: &[u8],
		width: usize,
		tag: u8,
		color: crate::Color,
		weights: crate::Fits,
		links: crate::Links,
		limit: usize,
	) -> Result<Option<Vec<u8>>> {
		let mut header = reserved(2 + 3 * 3 * crate::TAPS * 2 + 4)?;
		header.push(tag | FITTED | JOINT);
		if tag & SOLID_ALPHA != 0 {
			header.push(raw[3]);
		}
		for &weight in weights[..3].iter().flatten().flatten() {
			crate::put_small(&mut header, ((weight << 1) ^ (weight >> 15)) as u16);
		}
		if color.id != 0 || links.enabled() {
			header[0] |= COLOR_LAYOUT;
			header.push(color.id | (u8::from(links.enabled()) << 7));
			if links.enabled() {
				header.extend(links.0.map(|weight| weight as u8));
			}
		}
		let (header, color, weights, links) = {
			let offered = crate::fitted_regimes::curves::choose(raw, width, color)?;
			if offered.curves == color.curves {
				(header, color, weights, links)
			} else {
				let rows = raw.len() / 4 / width;
				let weights = crate::fit_band(raw, width, rows, 3, offered, false).ok_or(Error::Invalid)?;
				let links = crate::chroma::fit(raw, width, rows, offered, &weights);
				let header = crate::fitted_regimes::header(&header, offered, links, &weights)?;
				(header, offered, weights, links)
			}
		};
		let mut links = links;
		let mut strip_fit = None;
		let mut selected_links = None;
		let (color, weights, header) = match crate::fitted_regimes::choose(
			raw,
			width,
			color,
			&weights,
			&mut strip_fit,
			&mut links,
			&mut selected_links,
		)? {
			Some((selected, weights)) => {
				let header = crate::fitted_regimes::header(&header, selected, links, &weights)?;
				(selected, weights, header)
			},
			None => (color, weights, header),
		};
		let header = {
			let mut header = header;
			if let Some(ref fit) = strip_fit {
				fit.map().write(&mut header)?;
			}
			header
		};
		let grid =
			selected_links.as_ref().map(crate::feedback::LocalLinks::grid).filter(|v| v.header_bytes() < limit);
		let limit = limit - grid.map_or(0, crate::feedback::LinkGrid::header_bytes);
		let mut events = reserved(raw.len() / 4 * 3)?;
		let mut trial = causal_context::Trial::new(raw.len() / 4)?;
		let mut ranks = reserved(raw.len() / 4 * 3)?;
		encoder_scan::fitted_rgb(
			raw,
			width,
			encoder_scan::Settings {
				weights: &weights,
				color,
				links,
				local_links: grid,
				strips: strip_fit.as_ref().map(crate::fitted_regimes::strips::Fit::map),
			},
			&mut events,
			Some(&mut ranks),
			Some(&mut trial),
		)?;
		let pool = trial.rank_layout(&events, &ranks)?;
		let (mut packet, prepared) =
			crate::saturation::offer_with_plain(&trial, &header, &events, &ranks, width, limit, pool)?;
		if grid.is_none() {
			packet = crate::crossguide::Guide::new(raw, width, color, &trial)
				.offer(&header, &events, packet.as_ref().map_or(limit, Vec::len), pool)?
				.or(packet);
		}
		packet = crate::spatial_tables::offer(
			&header,
			&events,
			&ranks,
			width,
			pool,
			packet.as_ref().map_or(limit, Vec::len),
			&prepared,
		)?
		.or(packet);
		if let Some(incumbent) = &packet {
			packet = causal_context::context_lookup::offer(
				&trial,
				&header,
				&prepared,
				width,
				pool,
				incumbent.len(),
			)?
			.or(packet);
		}
		drop(prepared);
		let packet = match (grid, packet) {
			(Some(grid), Some(packet)) => Some(grid.wrap(packet)?),
			(_, packet) => packet,
		};
		Ok(packet)
	}
}
