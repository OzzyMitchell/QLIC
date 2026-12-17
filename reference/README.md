# QLIC reference

Start with [encode](encoder.rs) and [decode](decoder.rs). The encoder uses one predictor and stores the original RGBA8 pixels if they're smaller.

Use `decode` for RGBA8, `animation::decode_animation` for animations, `decode_wide` for higher bit depths and HDR and `decode_gain_map` for gain maps. The reference encoder writes RGBA8 images and animations.

Run `cargo test --locked` here to test both directions against QLIC.
