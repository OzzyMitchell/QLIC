# QLIC

A lossless image codec written in Rust.

Parts of QLIC are formally verified using Verus and Kani for buffer safety, arithmetic bounds and exact reconstruction. [Proof packet](https://github.com/OzzyMitchell/QLIC/releases/download/v1.5.0/QLIC-1.5-proof.zip)

The bitstream and other machinery is subject to change at this time.

## Library

Use `encode` and `decode` for RGBA8 images.

QLIC also supports animation, floating-point HDR, PQ, HLG and gain maps.

Build with `cargo build --release --locked`. QLIC doesn't have external dependencies and it automatically selects either AVX2, SSE4.2 or scalar code on x86-64.

The [reference implementation](reference/README.md) has a simpler RGBA8 encoder and a decoder for all QLIC modes.

## Benchmarks

The 6000 image benchmark covers photographs, games, screenshots, graphics, transparent images and HDR. The tables include 5997 images instead of 6000 as the JXL run failed on one RGB image and 2 HDR images. One of those 3 images passed when I tried libjxl 0.13.0.

Both QLIC decoders passed all 6000 images. Gain maps used reconstructed HDR pixels in the benchmark.

### Compression + Speeds

QLIC and WebP ran single threaded on a Ryzen 9 9950X3D with one repetition per image. Encoding and decoding were done in memory. WebP used libwebp 1.6.0 at lossless preset 0.

JXL used version 0.12.0 at effort 10 with lossless compression and `keep-invisible` enabled.

Keep in mind, JXL e10 was done with up to 28 workers with times added up per image, which means it isn't comparable when it comes to accurate speeds, but in this case, I don't think a 100% accurate comparison is necessary at this particular scale. Since it still took about 9 hours to complete regardless.

#### RGB · 2,999 images · 18.395 gigapixels

| Codec | Size (MB) | Encode (s) | Encode (MP/s) | Decode (s) | Decode (MP/s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| QLIC | 12,509.57 | 2,454.05 | 7.496 | 196.91 | 93.419 |
| JPEG XL 10 | 13,605.06 | 353,262.98 | 0.052 | 3,681.22 | 4.997 |
| WebP 0 | 17,531.35 | 492.41 | 37.358 | 199.37 | 92.267 |

#### RGBA · 2,000 images · 1.161 gigapixels

| Codec | Size (MB) | Encode (s) | Encode (MP/s) | Decode (s) | Decode (MP/s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| QLIC | 309.26 | 217.75 | 5.333 | 10.75 | 108.056 |
| JPEG XL 10 | 367.92 | 15,199.59 | 0.076 | 177.30 | 6.550 |
| WebP 0 | 550.11 | 18.87 | 61.544 | 7.46 | 155.714 |

#### HDR · 998 images · 4.332 gigapixels

| Codec | Size (MB) | Encode (s) | Encode (MP/s) | Decode (s) | Decode (MP/s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| QLIC | 10,256.12 | 158.23 | 27.376 | 62.69 | 69.099 |
| JPEG XL 10 | 11,949.78 | 243,514.94 | 0.018 | 1,512.78 | 2.863 |

## License

The encoder is licensed under [AGPLv3](LICENSE-AGPL) and the decoder under [Apache 2.0](LICENSE-APACHE). [Shared code](LICENSE) is under Apache 2.0.
