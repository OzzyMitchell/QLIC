use super::{
	Error, ORIGIN, Reader, Result,
	contexts::{Contexts, Guide},
	entropy::{Stream, models, ranked_models},
	fit::Fit,
};

fn unrank(code: u8, left: u8) -> u8 {
	// With a prediction of 1 we can be off by -1 or +1, but -2 would give us a
	// pixel value of -1. From there on the difference can only be positive.
	let common = left.min(255 - left);
	let (n, negative) = if code > 2 * common {
		(code - common, left > 127)
	} else {
		(code.div_ceil(2), code & 1 != 0)
	};
	if negative { n.wrapping_neg() } else { n }
}

fn bitmap<'a>(r: &mut Reader<'a>, count: usize) -> Result<&'a [u8]> {
	let bits = r.take(count.div_ceil(8))?;
	if !count.is_multiple_of(8) && bits[bits.len() - 1] >> (count % 8) != 0 {
		return Err(Error::Invalid);
	}
	Ok(bits)
}

fn bit(bits: &[u8], i: usize) -> bool {
	bits[i / 8] & (1 << (i % 8)) != 0
}

pub(crate) fn decode(
	mut input: Reader<'_>,
	pixels: &mut [[u8; 4]],
	width: usize,
	mut tag: u8,
	grid: bool,
) -> Result<()> {
	let rows = pixels.len() / width;
	let cols = width.div_ceil(32);
	let tiles = cols * rows.div_ceil(32);
	let local = if tag == 17 {
		let book = input.take(8)?;
		if book[0] != 0 || book[4] != 0 || book.iter().any(|&b| (b as i8).unsigned_abs() > 48) {
			return Err(Error::Invalid);
		}
		let labels = bitmap(&mut input, tiles * 4)?;
		tag = input.byte()?;
		if !matches!(tag, 6 | 8 | 10 | 14 | 18) {
			return Err(Error::Invalid);
		}
		Some((book, labels))
	} else {
		None
	};
	let guide = if tag == 5 {
		let g = Guide::read(&mut input)?;
		tag = input.byte()?;
		if matches!(tag, 7 | 8 | 14 | 18) {
			return Err(Error::Invalid);
		}
		Some(g)
	} else {
		None
	};
	let ranked = tag == 7;
	if ranked {
		if input.byte()? != 67 {
			return Err(Error::Invalid);
		}
		tag = input.byte()?;
	}
	let direct = matches!(tag, 8 | 10 | 14 | 18);
	let ranks = ranked || matches!(tag, 10 | 14 | 18);
	if matches!(tag, 8 | 10) {
		tag = input.byte()?;
		if matches!(tag, 14 | 18) {
			return Err(Error::Invalid);
		}
	}
	let contexts = if matches!(tag, 6 | 14 | 18) {
		let ctx = Contexts::read(&mut input, tag, width, pixels.len())?;
		tag = input.byte()?;
		Some(ctx)
	} else {
		None
	};
	let channels = (tag & 7) as usize;
	let split = tag & 128 != 0;
	let solid = tag & 64 != 0;
	if tag & 32 == 0
		|| !(matches!(channels, 1 | 3 | 4) || grid && channels == 2)
		|| solid && channels == 4
		|| grid && split
		|| !grid && channels == 1 && tag & 8 != 0
		|| (guide.is_some() || direct || contexts.is_some()) && (!split || channels != 3 || tag & 16 != 0)
		|| ranked
			&& (!split || channels < 3 || tag & 16 != 0 || direct || contexts.is_some() || guide.is_some())
	{
		return Err(Error::Invalid);
	}
	let alpha = if solid { input.byte()? } else { 255 };
	let fit = Fit::read(&mut input, tag, width, rows)?;
	let count = contexts
		.as_ref()
		.map_or(channels * 8 + fit.extra_contexts, |ctx| ctx.count());
	let mut banks = [None; 4];
	let mut alternate = (0..count).collect::<Vec<_>>();
	let mut extra = 0;
	if split && channels == 3 && !ranked {
		let mut peek = input;
		let flags = peek.small()?;
		if flags >= 1024 {
			if flags >= 1032 || !(1..=64).contains(&count) {
				return Err(Error::Invalid);
			}
			input = peek;
			let selected = bitmap(&mut input, count)?;
			for (i, k) in alternate.iter_mut().enumerate() {
				if bit(selected, i) {
					*k = count + extra;
					extra += 1;
				}
			}
			if extra == 0 {
				return Err(Error::Invalid);
			}
			for (c, bank) in banks[..3].iter_mut().enumerate() {
				let repeated = flags & (1 << c) != 0;
				*bank = Some((repeated, bitmap(&mut input, if repeated { 64 } else { tiles })?));
			}
		}
	}
	let tables = if ranked {
		ranked_models(&mut input, channels)?
	} else {
		models(&mut input, count + extra)?
	};
	let mut streams = Vec::new();
	if split {
		for _ in 0..8 {
			let n = input.word()? as usize;
			streams.push(Stream::open(Reader::new(input.take(n)?), 4)?);
		}
		input.finish()?;
	} else {
		streams.push(Stream::open(input, 4)?)
	}
	let mut errors = vec![0i16; pixels.len()];
	let mut first_errors = Vec::new();
	let order = fit.order;
	let links = fit.links.map(i32::from);
	let linked = local.is_some() || links != [0; 3] || fit.cue(1) != [0; 2] || fit.cue(2) != [0; 2];
	for c in 0..channels {
		let corrections = guide
			.as_ref()
			.map(|g| g.corrections(c, pixels, width, order[0], &errors, &first_errors))
			.unwrap_or_default();
		let origin = ORIGIN[c];
		let mut above = vec![origin; width + 1];
		let mut older = vec![origin; width];
		let mut north_errors = vec![0i32; width];
		let [a, b] = fit.cue(c);
		for y in 0..rows {
			// With 8 streams, rows 0, 8, 16 and so on all use stream 0. Rows 1, 9,
			// 17 and so on use stream 1.
			let lane = y % streams.len();
			let stream = &mut streams[lane];
			let mut west = [origin; 6];
			let mut error = 0i32;
			let mut lag = 0u32;
			for x in 0..width {
				let pos = y * width + x;
				let pixel = &mut pixels[pos];
				let [l, d, ll, dl, lll, dd] = west;
				let n = above[x];
				let ne = above[x + 1];
				let nn = older[x];
				let h = n.abs_diff(d);
				let v = l.abs_diff(d);
				let (pred, phase, lower) = fit.predict(c, x, y, [l, n, d, ne, nn, ll, dl, lll, dd], *pixel);
				let [w, t, k] = [l, n, d].map(i32::from);
				let edge = (w + t - k).clamp(w.min(t), w.max(t));
				let green = i32::from(pixel[3] as i8);
				let previous = i32::from(pixel[order[2]] as i8);
				let activity = (a * green.abs() + b * previous.abs() + 2) >> 2;
				let north = north_errors[x];
				let neighbors = error.unsigned_abs() + north.unsigned_abs();
				let texture = h.max(v) + ne.abs_diff(n) + (h + l.abs_diff(ll)).min(v + n.abs_diff(nn));
				let spread = u32::from(texture) + neighbors + pred.abs_diff(edge).min(128) + activity as u32;
				let history = (lag >> 2).max(1);
				lag = lag + neighbors - (lag >> 3);
				let spread = (spread + history.min(2 * spread + 1)) >> 1;
				let bucket = (32 - spread.leading_zeros()).min(7) as usize;
				let tile = y / 32 * cols + x / 32;
				let adjustment = if let Some((book, labels)) = local
					&& matches!(c, 1 | 2)
				{
					let label = labels[tile / 2] >> (4 * (tile % 2) + 2 * (c - 1));
					i32::from(book[4 * (c - 1) + (label & 3) as usize] as i8)
				} else {
					0
				};
				// We keep the fractional part here because adding in the errors
				// from the other channels can change which way we round.
				let carried = phase
					+ match c {
						1 => (links[0] + adjustment) * green,
						2 => (links[1] + adjustment) * green + links[2] * previous,
						_ => 0,
					};
				let base = (pred - i32::from(lower)).clamp(0, 255);
				let center = (base + (carried >> 6)).clamp(0, 255) as u8;
				let mut index = if let Some(ctx) = &contexts {
					let brightness = if c == 0 { center } else { pixel[order[0]] };
					ctx.table(
						c,
						x,
						y,
						bucket,
						[w, t, k],
						[error, north],
						center,
						brightness,
						i32::from(errors[pos]),
						carried,
						pred,
						h,
						v,
					)
				} else {
					let group = if fit.phased { (x ^ y) & 1 } else { c };
					fit.offset(pos) + 8 * group + bucket
				};
				if index >= count {
					return Err(Error::Invalid);
				}
				if let Some((repeated, bits)) = banks[c] {
					// One bit can either apply to a whole 32x32 tile or to the same pixel
					// position in every 8x8 block.
					let slot = if repeated { (y % 8) * 8 + x % 8 } else { tile };
					if bit(bits, slot) {
						index = alternate[index]
					}
				}
				let corrected = (i32::from(center) + i32::from(corrections.get(pos).copied().unwrap_or(0)))
					.clamp(0, 255) as u8;
				let reverse = error + north < 0;
				let code = if ranked {
					stream.rank(&tables, index)?
				} else {
					stream.next(&tables[index])?
				};
				let raw = match code {
					0..=255 => {
						let mut delta = code as u8;
						if ranks {
							delta = unrank(delta, if reverse { 255 - corrected } else { corrected })
						}
						if reverse {
							corrected.wrapping_sub(delta)
						} else {
							corrected.wrapping_add(delta)
						}
					}
					256 | 257 if direct => (code as u8).wrapping_neg(),
					_ => return Err(Error::Invalid),
				};
				// We haven't decoded these channels yet, so we can use the space they'll
				// take up to store the prediction errors we need in the meantime. Yay.
				if linked && c < 2 {
					pixel[if c == 0 { 3 } else { order[2] }] = (i32::from(raw) - base).clamp(-128, 127) as u8;
				} else if c == 0 || c == 2 {
					pixel[3] = alpha
				}
				pixel[order[c]] = raw;
				error = i32::from(raw) - i32::from(center);
				errors[pos] = error as i16;
				north_errors[x] = error;
				let value = lower + u16::from(raw);
				west = [value, n, l, d, ll, nn];
				older[x] = n;
				above[x] = value;
			}
			above[width] = west[0];
		}
		if c == 0 && guide.is_some() {
			first_errors = errors.clone()
		}
	}
	for stream in streams {
		stream.finish()?
	}
	if channels == 1 {
		for p in pixels {
			p[0] = p[1];
			p[2] = p[1];
		}
	}
	Ok(())
}
