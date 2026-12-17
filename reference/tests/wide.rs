use qlic::{
	GainMapLayer, SampleFormat,
	SampleKind::{FloatBits, Unsigned},
};
use qlic_reference::wide::{decode_gain_map, decode_wide};

fn check(format: SampleFormat, w: u32, h: u32, samples: &[u8], metadata: &[u8]) {
	let packet = qlic::encode_wide(w, h, format, samples, metadata).unwrap();
	let image = decode_wide(&packet, samples.len(), metadata.len()).unwrap();
	assert_eq!((image.width, image.height), (w, h));
	assert_eq!(
		(image.format.channels, image.format.bits, image.format.kind as u8),
		(format.channels, format.bits, format.kind as u8)
	);
	assert_eq!(image.metadata, metadata);
	assert!(image.little_endian_samples == samples);
	assert!(decode_wide(&packet, samples.len() - 1, metadata.len()).is_err());
	assert!(decode_wide(&packet[..packet.len() - 1], samples.len(), metadata.len()).is_err());
}

#[test]
fn sample_words() {
	for (kind, bits) in [
		(Unsigned, 1),
		(Unsigned, 8),
		(Unsigned, 10),
		(Unsigned, 12),
		(Unsigned, 16),
		(Unsigned, 24),
		(Unsigned, 64),
		(FloatBits, 16),
		(FloatBits, 32),
		(FloatBits, 64),
	] {
		for channels in 1..=4 {
			let format = SampleFormat { channels, bits, kind };
			let size = usize::from(bits).div_ceil(8).next_power_of_two();
			let mask = u64::MAX >> (64 - bits);
			let data: Vec<_> = (0..37 * 19 * u64::from(channels))
				.flat_map(|i| {
					let value = match i % 11 {
						0 => mask,
						1 => mask >> 1,
						2 => 1 << (bits - 1),
						_ => (i * 257) & mask,
					};
					value.to_le_bytes().into_iter().take(size)
				})
				.collect();
			check(format, 37, 19, &data, b"HLG");
		}
	}
}

#[test]
fn constant_alpha_and_half_expansion() {
	for channels in 1..=4 {
		let zeros = vec![0; 5 * 7 * 4 * usize::from(channels)];
		check(
			SampleFormat {
				channels,
				bits: 32,
				kind: FloatBits,
			},
			5,
			7,
			&zeros,
			b"",
		);
	}
	let values: Vec<_> = (0..127 * 65)
		.flat_map(|i| [i as f32 / 1024.0, -0.0, -1.5, 1.0])
		.flat_map(f32::to_le_bytes)
		.collect();
	check(
		SampleFormat {
			channels: 4,
			bits: 32,
			kind: FloatBits,
		},
		127,
		65,
		&values,
		b"PQ",
	);
}

#[test]
fn gain_maps() {
	let half = [0x8000u16, 0x7e09].map(u16::to_le_bytes);
	for channels in [3, 4] {
		let pixels = [1, 2, 3, 0, 5, 6, 7, 0];
		let base = GainMapLayer {
			width: 2,
			height: 1,
			format: SampleFormat {
				channels,
				bits: 8,
				kind: Unsigned,
			},
			little_endian_samples: &pixels[..2 * usize::from(channels)],
			metadata: b"base",
		};
		let map = GainMapLayer {
			width: 1,
			height: 2,
			format: SampleFormat {
				channels: 1,
				bits: 16,
				kind: FloatBits,
			},
			little_endian_samples: half.as_flattened(),
			metadata: b"gain",
		};
		let data = qlic::encode_gain_map(base, map, b"hdr", 1).unwrap();
		let n = base.little_endian_samples.len() + 4;
		let result = decode_gain_map(&data, n, 11).unwrap();
		assert_eq!(result.metadata, b"hdr");
		for (a, b) in [(base, result.base), (map, result.map)] {
			assert_eq!((a.width, a.height, a.metadata), (b.width, b.height, b.metadata));
			assert_eq!(a.little_endian_samples, b.little_endian_samples);
			assert_eq!(
				(a.format.channels, a.format.bits, a.format.kind as u8),
				(b.format.channels, b.format.bits, b.format.kind as u8)
			);
		}
		assert!(decode_gain_map(&data, n - 1, 11).is_err());
		assert!(decode_gain_map(&data, n, 10).is_err());
	}
}
