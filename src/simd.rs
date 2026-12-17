pub(crate) mod crc_fold {
	use crate::{CRC_POLYNOMIAL, crc_update, wavefront};
	use std::{arch::x86_64::*, mem::transmute, sync::OnceLock};

	const CRC_NORMAL: u32 = CRC_POLYNOMIAL.reverse_bits();

	const fn power(exponent: usize) -> u32 {
		let mut value = 1u32;
		let mut i = 0;
		while i < exponent {
			value = (value << 1) ^ (CRC_NORMAL & 0u32.wrapping_sub(value >> 31));
			i += 1;
		}
		value
	}

	pub(crate) fn checksum(bytes: &[u8]) -> Option<u32> {
		static ELIGIBLE: OnceLock<bool> = OnceLock::new();
		let eligible = *ELIGIBLE.get_or_init(|| {
			!matches!(wavefront::tier(), wavefront::Tier::Scalar)
				&& is_x86_feature_detected!("ssse3")
				&& is_x86_feature_detected!("pclmulqdq")
		});
		if eligible {
			let (first, remaining) = bytes.split_first_chunk::<64>()?;
			let (groups, tail) = remaining.as_chunks::<64>();
			Some(unsafe { checksum_x86(first, groups, tail) })
		} else {
			None
		}
	}

	#[inline]
	#[target_feature(enable = "ssse3")]
	fn reverse(value: __m128i) -> __m128i {
		let table: __m128i = unsafe { transmute([0u8, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15]) };
		let order: __m128i = unsafe { transmute([15u8, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0]) };
		let mask = _mm_set1_epi8(15);
		let low = _mm_and_si128(value, mask);
		let high = _mm_and_si128(_mm_srli_epi16::<4>(value), mask);
		let a = _mm_slli_epi16::<4>(_mm_shuffle_epi8(table, low));
		let b = _mm_shuffle_epi8(table, high);
		_mm_shuffle_epi8(_mm_or_si128(a, b), order)
	}

	#[inline]
	#[target_feature(enable = "pclmulqdq")]
	fn fold(state: __m128i, coefficients: __m128i) -> __m128i {
		let lower = _mm_clmulepi64_si128::<0x00>(state, coefficients);
		let upper = _mm_clmulepi64_si128::<0x11>(state, coefficients);
		_mm_xor_si128(lower, upper)
	}

	#[target_feature(enable = "pclmulqdq,ssse3")]
	unsafe fn checksum_x86(first: &[u8; 64], groups: &[[u8; 64]], tail: &[u8]) -> u32 {
		let mut states = [unsafe { transmute::<[u8; 16], __m128i>([0; 16]) }; 4];
		for (state, block) in states.iter_mut().zip(first.as_chunks::<16>().0) {
			*state = reverse(unsafe { transmute::<[u8; 16], __m128i>(*block) });
		}
		let initial = _mm_set_epi64x((u64::from(u32::MAX) << 32) as i64, 0);
		states[0] = _mm_xor_si128(states[0], initial);
		let across_group = _mm_set_epi64x(i64::from(power(576)), i64::from(power(512)));
		for group in groups {
			for (state, block) in states.iter_mut().zip(group.as_chunks::<16>().0) {
				let incoming = reverse(unsafe { transmute::<[u8; 16], __m128i>(*block) });
				*state = _mm_xor_si128(fold(*state, across_group), incoming);
			}
		}
		let adjacent = _mm_set_epi64x(i64::from(power(192)), i64::from(power(128)));
		let [mut state, b, c, d] = states;
		for next in [b, c, d] {
			state = _mm_xor_si128(fold(state, adjacent), next);
		}
		let word: [u8; 16] = unsafe { transmute(reverse(state)) };
		!crc_update(crc_update(0, &word), tail)
	}
}

pub(crate) mod photo {
	use std::{arch::x86_64::*, mem::transmute};

	use crate::photo::{LATTICE, render_scalar, sample};
	use crate::wavefront::{Tier, tier};

	pub(crate) fn renderer<const FACTORED: bool>() -> impl Fn(&[i32; 64], &[i32; 64]) -> [[u8; 8]; 8] {
		let selected = tier();
		move |coefficients, steps| match selected {
			Tier::Scalar => render_scalar(coefficients, steps),
			Tier::Sse => unsafe { render_sse(coefficients, steps) },
			Tier::Avx => unsafe { render_avx::<FACTORED>(coefficients, steps) },
		}
	}

	macro_rules! inverse_axis {
		($name:ident, $feature:literal, $vector:ty; $set:ident, $mul:ident, $add:ident, $sub:ident, $shift:ident) => {
			#[inline]
			#[target_feature(enable = $feature)]
			fn $name<const SHIFT: i32>(line: [$vector; 8]) -> [$vector; 8] {
				let round = $set(1 << (SHIFT - 1));
				let mut result = [round; 8];
				for (i, kernels) in LATTICE.iter().enumerate() {
					let terms = std::array::from_fn::<_, 8, _>(|k| $mul(line[k], $set(kernels[k])));
					let even = $add($add(terms[0], terms[2]), $add(terms[4], terms[6]));
					let odd = $add($add(terms[1], terms[3]), $add(terms[5], terms[7]));
					// the first pass fits in i32
					// the second can wrap since we only use bits 18 through 27
					let even = $add(round, even);
					result[i] = $shift::<SHIFT>($add(even, odd));
					result[7 - i] = $shift::<SHIFT>($sub(even, odd));
				}
				result
			}
		};
	}

	inverse_axis!(axis_sse, "sse4.2", __m128i; _mm_set1_epi32, _mm_mullo_epi32,
    _mm_add_epi32, _mm_sub_epi32, _mm_srai_epi32);
	inverse_axis!(axis_avx, "avx2", __m256i; _mm256_set1_epi32, _mm256_mullo_epi32,
    _mm256_add_epi32, _mm256_sub_epi32, _mm256_srai_epi32);

	#[inline]
	#[target_feature(enable = "avx2")]
	fn paired_axis<const SHIFT: i32>([a, b, c, d, e, f, g, h]: [__m256i; 8]) -> [__m256i; 8] {
		let pair = |left, right| {
			_mm256_or_si256(_mm256_and_si256(left, _mm256_set1_epi32(65535)), _mm256_slli_epi32::<16>(right))
		};
		let weights = |lo: i32, hi: i32| _mm256_set1_epi32((lo & 65535) | (hi << 16));
		let same = _mm256_slli_epi32::<13>(_mm256_add_epi32(a, e));
		let opposite = _mm256_slli_epi32::<13>(_mm256_sub_epi32(a, e));
		let even = pair(c, g);
		let p = _mm256_madd_epi16(even, weights(10703, 4433));
		let q = _mm256_madd_epi16(even, weights(4433, -10704));
		let even = [
			_mm256_add_epi32(same, p),
			_mm256_add_epi32(opposite, q),
			_mm256_sub_epi32(opposite, q),
			_mm256_sub_epi32(same, p),
		];
		let ab = pair(b, d);
		let cd = pair(f, h);
		let round = _mm256_set1_epi32(1 << (SHIFT - 1));
		let mut output = [round; 8];
		for (i, k) in LATTICE.iter().enumerate() {
			let odd = _mm256_add_epi32(
				_mm256_madd_epi16(ab, weights(k[1], k[3])),
				_mm256_madd_epi16(cd, weights(k[5], k[7])),
			);
			let base = _mm256_add_epi32(even[i], round);
			output[i] = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(base, odd));
			output[7 - i] = _mm256_srai_epi32::<SHIFT>(_mm256_sub_epi32(base, odd));
		}
		output
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn signed_words(input: &[__m256i; 8]) -> bool {
		let mut excess = _mm256_setzero_si256();
		for &value in input {
			let sign_extend = _mm256_srai_epi32::<16>(_mm256_slli_epi32::<16>(value));
			excess = _mm256_or_si256(excess, _mm256_xor_si256(value, sign_extend));
		}
		_mm256_testz_si256(excess, excess) != 0
	}

	#[inline]
	#[target_feature(enable = "sse4.2")]
	fn transpose4([a, b, c, d]: [__m128i; 4]) -> [__m128i; 4] {
		let ab0 = _mm_unpacklo_epi32(a, b);
		let ab1 = _mm_unpackhi_epi32(a, b);
		let cd0 = _mm_unpacklo_epi32(c, d);
		let cd1 = _mm_unpackhi_epi32(c, d);
		[
			_mm_unpacklo_epi64(ab0, cd0),
			_mm_unpackhi_epi64(ab0, cd0),
			_mm_unpacklo_epi64(ab1, cd1),
			_mm_unpackhi_epi64(ab1, cd1),
		]
	}

	#[inline]
	#[target_feature(enable = "sse4.2")]
	fn transpose_sse([left, right]: [[__m128i; 8]; 2]) -> [[__m128i; 8]; 2] {
		let transpose = |line: [__m128i; 8]| -> [[__m128i; 4]; 2] {
			let [a, b, c, d, e, f, g, h] = line;
			[transpose4([a, b, c, d]), transpose4([e, f, g, h])]
		};
		let [a, c] = transpose(left);
		let [b, d] = transpose(right);
		[
			std::array::from_fn(|i| if i < 4 { a[i] } else { b[i - 4] }),
			std::array::from_fn(|i| if i < 4 { c[i] } else { d[i - 4] }),
		]
	}

	#[target_feature(enable = "sse4.2")]
	unsafe fn render_sse(coefficients: &[i32; 64], steps: &[i32; 64]) -> [[u8; 8]; 8] {
		let coeff = coefficients.as_chunks::<4>().0;
		let scale = steps.as_chunks::<4>().0;
		let input: [[__m128i; 8]; 2] = std::array::from_fn(|half| {
			std::array::from_fn(|i| {
				let at = 2 * i + half;
				let value: __m128i = unsafe { transmute(coeff[at]) };
				let step: __m128i = unsafe { transmute(scale[at]) };
				_mm_mullo_epi32(value, step)
			})
		});
		let vertical = [axis_sse::<11>(input[0]), axis_sse::<11>(input[1])];
		let [upper, lower] = transpose_sse(vertical);
		let [left, right] = transpose_sse([axis_sse::<18>(upper), axis_sse::<18>(lower)]);
		let clamp = |values| {
			let wrapped = _mm_and_si128(_mm_add_epi32(values, _mm_set1_epi32(512)), _mm_set1_epi32(1023));
			_mm_sub_epi32(wrapped, _mm_set1_epi32(384))
		};
		std::array::from_fn(|y| {
			let words = _mm_packus_epi32(clamp(left[y]), clamp(right[y]));
			let bytes = _mm_packus_epi16(words, _mm_setzero_si128());
			_mm_cvtsi128_si64(bytes).to_le_bytes()
		})
	}

	#[inline]
	#[target_feature(enable = "avx2")]
	fn transpose_avx(rows: [__m256i; 8]) -> [__m256i; 8] {
		let pairs: [__m256i; 8] = std::array::from_fn(|i| {
			let start = i & !1;
			if i & 1 == 0 {
				_mm256_unpacklo_epi32(rows[start], rows[start + 1])
			} else {
				_mm256_unpackhi_epi32(rows[start], rows[start + 1])
			}
		});
		let quads: [__m256i; 8] = std::array::from_fn(|i| {
			let start = (i & !3) + ((i >> 1) & 1);
			if i & 1 == 0 {
				_mm256_unpacklo_epi64(pairs[start], pairs[start + 2])
			} else {
				_mm256_unpackhi_epi64(pairs[start], pairs[start + 2])
			}
		});
		std::array::from_fn(|i| {
			if i < 4 {
				_mm256_permute2x128_si256::<0x20>(quads[i], quads[i + 4])
			} else {
				_mm256_permute2x128_si256::<0x31>(quads[i - 4], quads[i])
			}
		})
	}

	#[target_feature(enable = "avx2")]
	unsafe fn render_avx<const FACTORED: bool>(coefficients: &[i32; 64], steps: &[i32; 64]) -> [[u8; 8]; 8] {
		if FACTORED && coefficients[1..].iter().all(|&value| value == 0) {
			let value = (coefficients[0] * steps[0] + 4) >> 3;
			return [[sample(value); 8]; 8];
		}
		let coeff = coefficients.as_chunks::<8>().0;
		let scale = steps.as_chunks::<8>().0;
		let input = std::array::from_fn(|row| {
			let value: __m256i = unsafe { transmute(coeff[row]) };
			let step: __m256i = unsafe { transmute(scale[row]) };
			_mm256_mullo_epi32(value, step)
		});
		let first = if FACTORED { paired_axis::<11>(input) } else { axis_avx::<11>(input) };
		let columns = transpose_avx(first);
		let second = if FACTORED && signed_words(&columns) {
			paired_axis::<18>(columns)
		} else {
			axis_avx::<18>(columns)
		};
		transpose_avx(second).map(|values| {
			let wrapped =
				_mm256_and_si256(_mm256_add_epi32(values, _mm256_set1_epi32(512)), _mm256_set1_epi32(1023));
			let samples = _mm256_sub_epi32(wrapped, _mm256_set1_epi32(384));
			let words =
				_mm_packus_epi32(_mm256_castsi256_si128(samples), _mm256_extracti128_si256::<1>(samples));
			let bytes = _mm_packus_epi16(words, _mm_setzero_si128());
			_mm_cvtsi128_si64(bytes).to_le_bytes()
		})
	}

	pub(crate) fn restore_row(
		pixels: &mut [u8],
		luma: &[u8],
		cb: &[u8],
		cr: &[u8],
		alpha: Option<u8>,
	) -> usize {
		if matches!(tier(), Tier::Avx) { unsafe { restore_row_avx(pixels, luma, cb, cr, alpha) } } else { 0 }
	}

	#[target_feature(enable = "avx2")]
	unsafe fn restore_row_avx(
		pixels: &mut [u8],
		luma: &[u8],
		cb: &[u8],
		cr: &[u8],
		alpha: Option<u8>,
	) -> usize {
		let y = luma.as_chunks::<8>().0;
		let cb = cb.as_chunks::<8>().0;
		let cr = cr.as_chunks::<8>().0;
		let dst = pixels.as_chunks_mut::<32>().0;
		let length = y.len().min(cb.len()).min(cr.len()).min(dst.len());

		let wide = |bytes: [u8; 8]| _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(i64::from_le_bytes(bytes)));
		let zero = _mm256_setzero_si256();
		let max = _mm256_set1_epi32(255);
		let round = _mm256_set1_epi32(32768);
		let center = _mm256_set1_epi32(128);
		let bias = _mm256_set1_epi32(0x0080_8080);
		let alpha = alpha.map(|a| _mm256_set1_epi32(i32::from(a) << 24));
		for (((pixel, &yy), &u), &v) in dst.iter_mut().zip(y).zip(cb).zip(cr) {
			let yy = wide(yy);
			let u = _mm256_sub_epi32(wide(u), center);
			let v = _mm256_sub_epi32(wide(v), center);
			let estimate = |delta| {
				let delta = _mm256_srai_epi32::<16>(_mm256_add_epi32(delta, round));
				_mm256_min_epi32(max, _mm256_max_epi32(zero, _mm256_add_epi32(yy, delta)))
			};
			let r = estimate(_mm256_mullo_epi32(v, _mm256_set1_epi32(91881)));
			let g = estimate(_mm256_add_epi32(
				_mm256_mullo_epi32(u, _mm256_set1_epi32(-22554)),
				_mm256_mullo_epi32(v, _mm256_set1_epi32(-46802)),
			));
			let b = estimate(_mm256_mullo_epi32(u, _mm256_set1_epi32(116130)));
			let rgb = _mm256_or_si256(r, _mm256_slli_epi32::<8>(g));
			let rgb = _mm256_or_si256(rgb, _mm256_slli_epi32::<16>(b));
			let correction: __m256i = unsafe { transmute(*pixel) };
			let restored = _mm256_add_epi8(correction, _mm256_xor_si256(rgb, bias));
			let restored = if let Some(alpha) = alpha {
				_mm256_or_si256(_mm256_and_si256(restored, _mm256_set1_epi32(0x00ff_ffff)), alpha)
			} else {
				restored
			};
			*pixel = unsafe { transmute::<__m256i, [u8; 32]>(restored) };
		}
		length * 8
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn extremes_that_wrap_match_the_scalar_passes() {
			let unit = [1; 64];
			let asymmetric = std::array::from_fn(|i| ((17 * i + 11) % 95) as i32 + 1);
			let coefficients = std::array::from_fn(|i| {
				let value = ((347 * i + 199) % 4097) as i32 - 2048;
				value / asymmetric[i]
			});
			for (values, steps) in [([2048; 64], unit), ([-2048; 64], unit), (coefficients, asymmetric)] {
				let expected = render_scalar(&values, &steps);
				if is_x86_feature_detected!("sse4.2") {
					assert_eq!(unsafe { render_sse(&values, &steps) }, expected);
				}
				if is_x86_feature_detected!("avx2") {
					assert_eq!(unsafe { render_avx::<false>(&values, &steps) }, expected);
					assert_eq!(unsafe { render_avx::<true>(&values, &steps) }, expected);
				}
			}
		}

		#[test]
		fn photo_row_corrections_match_scalar() {
			if !is_x86_feature_detected!("avx2") {
				return;
			}
			for width in [1usize, 7, 8, 9, 15, 16, 17, 257] {
				let y: Vec<u8> = (0..width).map(|i| (19 * i + 61) as u8).collect();
				let cb: Vec<u8> = (0..width).map(|i| (71 * i + 193) as u8).collect();
				let cr: Vec<u8> = (0..width).map(|i| (97 * i + 31) as u8).collect();
				for alpha in [None, Some(0), Some(250)] {
					let mut actual: Vec<u8> = (0..width * 4).map(|i| (37 * i + 23) as u8).collect();
					let mut expected = actual.clone();
					let end = width / 8 * 8;
					for i in 0..end {
						let u = i32::from(cb[i]) - 128;
						let v = i32::from(cr[i]) - 128;
						let estimates = [91881 * v, -22554 * u - 46802 * v, 116130 * u];
						let pixel = &mut expected[4 * i..][..4];
						for (c, delta) in estimates.into_iter().enumerate() {
							let value = (i32::from(y[i]) + ((delta + 32768) >> 16)).clamp(0, 255) as u8;
							pixel[c] = pixel[c].wrapping_add(value).wrapping_sub(128);
						}
						if let Some(alpha) = alpha {
							pixel[3] = alpha;
						}
					}
					assert_eq!(unsafe { restore_row_avx(&mut actual, &y, &cb, &cr, alpha) }, end);
					assert_eq!(actual, expected, "width={width}, alpha={alpha:?}");
				}
			}
		}
	}
}

pub(crate) mod crossguide {
	use crate::crossguide::{Correction, Kind};
	use std::{arch::x86_64::*, mem::transmute};

	pub(crate) fn fill(correction: &Correction<'_>, out: &mut [i16]) -> bool {
		if correction.width < 10 || !matches!(crate::wavefront::tier(), crate::wavefront::Tier::Avx) {
			return false;
		}
		unsafe { fill_avx(correction, out) };
		true
	}

	#[target_feature(enable = "avx2")]
	unsafe fn fill_avx(correction: &Correction<'_>, out: &mut [i16]) {
		let Correction { rgb, errors, width, base, channel, fit } = *correction;
		let weights = std::array::from_fn::<_, 3, _>(|i| {
			let low = i32::from(fit.weights[2 * i] as u16);
			let high = i32::from(fit.weights[2 * i + 1]);
			_mm256_set1_epi32(low | (high << 16))
		});
		let shift = _mm_cvtsi32_si128((8 * base) as i32);
		let word_mask = _mm256_set1_epi32(65535);
		let byte_mask = _mm256_set1_epi32(255);
		let height = rgb.len() / width;
		for (y, row) in out.chunks_exact_mut(width).enumerate() {
			let current = y * width;
			let north = y.saturating_sub(1) * width;
			let south = (y + 1).min(height - 1) * width;
			let (edge, inner) = row.split_at_mut(1);
			let (blocks, tail) = inner[..width - 2].as_chunks_mut::<8>();
			for (block, values) in blocks.iter_mut().enumerate() {
				let x = 1 + block * 8;
				let i = current + x;
				let n = north + x;
				let s = south + x;
				let green = |start| {
					let values: [[u8; 4]; 8] = rgb[start..][..8].try_into().expect("complete guide group");
					let packed: __m256i = unsafe { transmute(values) };
					_mm256_and_si256(_mm256_srl_epi32(packed, shift), byte_mask)
				};
				let error = |plane: usize, start: usize| {
					let values: [i16; 8] =
						errors[plane][start..][..8].try_into().expect("complete residual group");
					_mm256_cvtepi16_epi32(unsafe { transmute::<[i16; 8], __m128i>(values) })
				};
				let previous = |start| error(channel - 1, start);
				let features = match fit.kind {
					Kind::Spatial => {
						let base = green(i);
						[i - 1, n, i + 1, s, n + 1, s - 1].map(|pos| _mm256_sub_epi32(green(pos), base))
					},
					Kind::PriorErrors => [i, i - 1, n, i + 1, s, n + 1].map(previous),
					Kind::Mixed => {
						let west = green(i - 1);
						let east = green(i + 1);
						let double = _mm256_slli_epi32::<1>(green(i));
						let center = previous(i);
						[
							error(0, i),
							_mm256_sub_epi32(center, previous(i - 1)),
							_mm256_sub_epi32(center, previous(n)),
							_mm256_sub_epi32(_mm256_add_epi32(west, east), double),
							_mm256_sub_epi32(_mm256_add_epi32(green(n), green(s)), double),
							_mm256_sub_epi32(east, west),
						]
					},
				};
				let mut sum = _mm256_set1_epi32(128);
				for (pair, weight) in features.as_chunks::<2>().0.iter().zip(weights) {
					let packed =
						_mm256_or_si256(_mm256_and_si256(pair[0], word_mask), _mm256_slli_epi32::<16>(pair[1]));
					sum = _mm256_add_epi32(sum, _mm256_madd_epi16(packed, weight));
				}
				let deltas: [i32; 8] = unsafe { transmute(_mm256_srai_epi32::<8>(sum)) };
				*values = deltas.map(|delta| delta as i16);
			}
			let tail_start = width - 1 - tail.len();
			correction.fill_scalar(current, edge);
			correction.fill_scalar(current + tail_start, &mut inner[tail_start - 1..]);
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn vector_corrections_match_scalar_on_all_signals_and_edges() {
			let width = 37;
			let n = width * 11;
			let rgb: Vec<_> = (0..n).map(|i| [i as u8, (73 * i + 11) as u8, (i / 5) as u8, 255]).collect();
			let errors = [0, 1].map(|c| (0..n).map(|i| ((181 * i + 57 * c) % 511) as i16 - 255).collect());
			for kind in [Kind::Spatial, Kind::PriorErrors, Kind::Mixed] {
				let fit = crate::crossguide::Fit { kind, weights: [-640, 501, 127, -32, 540, 41] };
				for channel in 1..3 {
					let mut chosen = vec![0; n];
					let mut reference = vec![0; n];
					let correction = Correction { rgb: &rgb, errors: &errors, width, base: 1, channel, fit };
					if fill(&correction, &mut chosen) {
						correction.fill_scalar(0, &mut reference);
						assert_eq!(chosen, reference);
					}
				}
			}
		}
	}
}
