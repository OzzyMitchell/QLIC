use super::{Error, MODULUS, ORIGIN, Result, context, crc32, pixel_count, predict};

const SCALE: u32 = 2048;
const START: u64 = 65536;

pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
	let n = pixel_count(width, height, usize::MAX)?;
	if rgba.len() != 4 * n {
		return Err(Error::Invalid);
	}
	let w = width as usize;
	// We fit as many full rows as we can into 65536 pixels. At 1920 pixels wide
	// that's 34 rows. If we can't fit one row we just store the image raw.
	let rows = (65536 / w).min(height as usize);
	let mut file = Vec::new();
	file.try_reserve_exact(20 + rgba.len())
		.map_err(|_| Error::Limit)?;
	file.extend_from_slice(b"QR1D");
	for value in [width, height, rows as u32, crc32(rgba)] {
		file.extend_from_slice(&value.to_le_bytes());
	}
	let mut compressed = rows > 0;
	if compressed {
		for band in rgba.chunks(rows * w * 4) {
			let body = compress(w, band);
			// At this point even if the rest of the image took up 0 bytes, we
			// still wouldn't save anything.
			if file.len() + 4 + body.len() >= 20 + rgba.len() {
				compressed = false;
				break;
			}
			file.extend_from_slice(&(body.len() as u32).to_le_bytes());
			file.extend_from_slice(&body);
		}
	}
	if !compressed {
		file.truncate(20);
		file[12..16].copy_from_slice(&0u32.to_le_bytes());
		file.extend_from_slice(rgba);
	}
	Ok(file)
}

fn compress(width: usize, rgba: &[u8]) -> Vec<u8> {
	let mut above = vec![ORIGIN; width];
	let mut events = Vec::with_capacity(rgba.len());
	let mut counts = vec![[0u32; 512]; 32];
	for row in rgba.chunks_exact(4 * width) {
		let mut west = ORIGIN;
		let mut corner = ORIGIN;
		for (pixel, top) in row.chunks_exact(4).zip(&mut above) {
			// A change in brightness can affect all 3 channels. If they all go
			// up by 10, only green changes here. R-G and B-G stay the same. We
			// add 255 to both so neither can be negative.
			let g = u16::from(pixel[1]);
			let color = [
				g,
				u16::from(pixel[0]) + 255 - g,
				u16::from(pixel[2]) + 255 - g,
				u16::from(pixel[3]),
			];
			for c in 0..4 {
				let k = context(c, west[c], top[c], corner[c]);
				let p = predict(west[c], top[c], corner[c]);
				// For green and alpha, -1 wraps to 255, for the two color
				// differences it wraps to 511.
				let symbol = ((color[c] + MODULUS[c] - p) % MODULUS[c]) as usize;
				events.push((k, symbol));
				counts[k][symbol] += 1;
			}
			// Save the old top pixel before overwriting it, it's the next
			// pixel's upper left neighbor.
			corner = *top;
			*top = color;
			west = color;
		}
	}
	// Mode 4 stores how far off our prediction was for each of the 4 channels,
	// including alpha. We would generally call that a residual.
	let mut packet = vec![4];
	let mut starts = vec![[0u32; 512]; 32];
	for (hist, offsets) in counts.iter_mut().zip(&mut starts) {
		normalize(hist);
		write_table(&mut packet, hist);
		let mut offset = 0;
		for i in 0..512 {
			offsets[i] = offset;
			offset += hist[i];
		}
	}
	let mut states = [START; 4];
	let mut words = Vec::new();
	// The last thing we put into rANS is the first thing we get back out of it. So if we want to
	// decode from the top left, we have to encode the symbols backwards.
	for (i, &(k, s)) in events.iter().enumerate().rev() {
		let state = &mut states[i % 4];
		let freq = u64::from(counts[k][s]);
		// If encoding this symbol would take more than 32 bits, we write out
		// the lower 16 bits first.
		if *state >= (1u64 << 32) / u64::from(SCALE) * freq {
			words.push(*state as u16);
			*state >>= 16;
		}
		*state = (*state / freq) * u64::from(SCALE) + u64::from(starts[k][s]) + *state % freq;
	}
	for state in states {
		packet.extend_from_slice(&(state as u32).to_le_bytes());
	}
	// We have to reverse the order of the words as well, since the decoder
	// needs the last one first.
	for word in words.iter().rev() {
		packet.extend_from_slice(&word.to_le_bytes());
	}
	packet
}

fn normalize(hist: &mut [u32; 512]) {
	let total: u32 = hist.iter().sum();
	if total == 0 {
		hist[0] = SCALE;
		return;
	}
	let common = hist.iter().enumerate().max_by_key(|(_, v)| **v).unwrap().0;
	// Even if a symbol only shows up once, we still need to be able to, you know, encode it. Give
	// every symbol we saw one slot, then split up the rest based on how often each one showed up.
	let budget = SCALE - hist.iter().filter(|&&v| v > 0).count() as u32;
	for v in hist.iter_mut().filter(|v| **v != 0) {
		*v = 1 + *v * budget / total;
	}
	hist[common] += SCALE - hist.iter().sum::<u32>();
}

fn small(out: &mut Vec<u8>, n: usize) {
	if n < 128 {
		out.push(n as u8)
	} else {
		out.push(128 | (n as u8 & 127));
		out.push((n >> 7) as u8);
	}
}

fn write_table(out: &mut Vec<u8>, hist: &[u32; 512]) {
	let symbols: Vec<_> = (0..512).filter(|&i| hist[i] != 0).collect();
	// When every residual is 0 we only have to write that 0 once for the whole
	// table. The same goes for any other symbol.
	if symbols.len() == 1 {
		small(out, 512 + symbols[0]);
		return;
	}
	small(out, symbols.len() - 2);
	let mut bit = 0;
	let mut put = |b: u32| {
		if bit == 0 {
			out.push(0)
		}
		let end = out.len() - 1;
		out[end] |= (b as u8 & 1) << bit;
		bit = (bit + 1) % 8;
	};
	let mut field = |n: u32, k: u32| {
		let v = n + (1 << k);
		let m = v.ilog2();
		for _ in k..m {
			put(0)
		}
		put(1);
		for i in 0..m {
			put(v >> i)
		}
	};
	// With 0, 1, 2, 3 and 8 there's only one gap. The decoder can work out the
	// first 4 symbols from the counts, so we only need to write the gap to 8.
	let dense = hist.iter().take_while(|&&v| v != 0).count();
	field((symbols.len() - dense) as u32, 0);
	let mut next = dense + 1;
	for &s in &symbols[dense..] {
		field((s - next) as u32, 0);
		next = s + 1;
	}
	// If the other frequencies add up to 2000, the first one has to be 48 so
	// we don't need to write it.
	for i in (1..symbols.len()).rev() {
		let prev = symbols.get(i + 2).map_or(1, |&s| hist[s]);
		let freq = hist[symbols[i]];
		let code = if freq >= 2 * prev {
			freq - 1
		} else if freq < prev {
			2 * (prev - freq) - 1
		} else {
			2 * (freq - prev)
		};
		field(code, prev.ilog2());
	}
}
