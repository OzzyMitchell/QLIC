use qlic_reference::{self as reference, animation as anim};

#[test]
fn reference_to_official() {
	for (w, h) in [(1, 1), (37, 17), (511, 193), (65537, 1)] {
		let pixels: Vec<_> = (0..w * h).flat_map(|i| [i as u8, (i / w) as u8, 42, 0]).collect();
		let data = reference::encode(w, h, &pixels).unwrap();
		assert_eq!(data[12..16] == [0; 4], w == 1 || w > 65536);
		let image = qlic::decode(&data, pixels.len() / 4, 1).unwrap();
		assert_eq!((image.width, image.height), (w, h));
		assert_eq!(image.rgba, pixels);
		assert_eq!(reference::decode(&data, pixels.len() / 4).unwrap().rgba, pixels);
	}
}

#[test]
fn official_to_reference() {
	for (w, h) in [(1, 1), (31, 19), (257, 41)] {
		let pixels: Vec<_> = (0..w * h)
			.flat_map(|i| {
				if i % 3 == 0 {
					[7, 8, 9, 0]
				} else {
					[11, 22, 33, 255]
				}
			})
			.collect();
		let data = qlic::encode(w, h, &pixels, 1).unwrap();
		let image = reference::decode(&data, pixels.len() / 4).unwrap();
		assert_eq!((image.width, image.height), (w, h));
		assert_eq!(image.rgba, pixels);
	}
}

#[test]
fn animation() {
	let mut seed = 123u32;
	let first: Vec<_> = (0..49 * 33 * 4)
		.map(|_| {
			seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
			(seed >> 24) as u8
		})
		.collect();
	let mut last = first.clone();
	last[49 * 33 * 4 - 4..].copy_from_slice(&[42, 7, 9, 0]);
	let frames = [(&first, 13), (&first, 0), (&last, 11)];
	let official = frames.map(|(rgba, duration_ms)| qlic::AnimationFrame { rgba, duration_ms });
	let simple = frames.map(|(rgba, duration_ms)| anim::AnimationFrame { rgba, duration_ms });
	let data = qlic::encode_animation(49, 33, 5, &official, b"abc", 1).unwrap();
	let limits = anim::AnimationLimits {
		max_pixels: 49 * 33,
		max_frames: 3,
		max_metadata_bytes: 3,
	};
	let mut i = 0;
	let info = anim::decode_animation(&data, &limits, |frame| {
		assert_eq!(
			(frame.rgba, frame.duration_ms),
			(frames[i].0.as_slice(), frames[i].1)
		);
		i += 1;
		Ok(())
	})
	.unwrap();
	assert_eq!((i, info.loops, info.metadata), (3, 5, b"abc".as_slice()));
	let data = anim::encode_animation(49, 33, 5, &simple, b"abc").unwrap();
	let limits = qlic::AnimationLimits {
		max_pixels: 49 * 33,
		max_frames: 3,
		max_metadata_bytes: 3,
	};
	let mut i = 0;
	let info = qlic::decode_animation(&data, &limits, 1, |frame| {
		assert_eq!(
			(frame.rgba, frame.duration_ms),
			(frames[i].0.as_slice(), frames[i].1)
		);
		i += 1;
		Ok(())
	})
	.unwrap();
	assert_eq!((i, info.loops, info.metadata), (3, 5, b"abc".as_slice()));
}

#[test]
fn limits_and_checksum() {
	let mut data = reference::encode(15, 15, &[7; 900]).unwrap();
	assert_eq!(reference::decode(&data, 224), Err(reference::Error::Limit));
	assert!(reference::decode(&data[..data.len() - 1], 225).is_err());
	data[16] ^= 1;
	assert_eq!(reference::decode(&data, 225), Err(reference::Error::Invalid));
}

#[test]
fn joint_grid_anchor() {
	let mut anchor = vec![130];
	for context in 0..104 {
		let symbol = match context {
			0 => 10,
			34 => 4,
			89 => 3,
			_ => 0,
		};
		anchor.extend([128 + symbol, 4]);
	}
	anchor.extend(65536u32.to_le_bytes().repeat(4));
	let mut band = vec![25, 3, 0, 255];
	band.extend(17u32.to_le_bytes());
	band.extend((anchor.len() as u32).to_le_bytes());
	band.push(0);
	band.extend([0, 20, 0, 255].repeat(4));
	band.extend(anchor);
	let expected = [14, 10, 20, 255].repeat(4);
	let mut data = reference::encode(2, 2, &expected).unwrap();
	data.truncate(20);
	data[12..16].copy_from_slice(&2u32.to_le_bytes());
	data.extend((band.len() as u32).to_le_bytes());
	data.extend(band);
	assert_eq!(qlic::decode(&data, 4, 1).unwrap().rgba, expected);
	assert_eq!(reference::decode(&data, 4).unwrap().rgba, expected);
}

#[test]
fn fitted_raster() {
	let (width, height) = (257u32, 91u32);
	let pixels: Vec<_> = (0..width * height)
		.flat_map(|i| {
			let x = i % width;
			let y = i / width;
			let noise = (i.wrapping_mul(2654435761) >> 28) as u8;
			let green = ((x + y) / 2) as u8 + noise;
			[
				green.wrapping_add((x / 3) as u8),
				green,
				green.wrapping_sub((y / 2) as u8),
				255,
			]
		})
		.collect();
	let data = qlic::encode(width, height, &pixels, 1).unwrap();
	let image = reference::decode(&data, pixels.len() / 4).unwrap();
	assert!(image.rgba == pixels);
}
