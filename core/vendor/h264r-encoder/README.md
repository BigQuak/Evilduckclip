<div align="center">

# h264r

<h3>H.264/AVC decoder and encoder in safe Rust.</h3>

<p>
Progressive 4:2:0 8-bit decode and encode for Constrained Baseline, Main, and High profiles. No C dependencies, deterministic output.
</p>

<p>
  <a href="#status"><strong>Status</strong></a>
  ·
  <a href="#features"><strong>Features</strong></a>
  ·
  <a href="#usage"><strong>Usage</strong></a>
  ·
  <a href="#workspace-crates"><strong>Crates</strong></a>
  ·
  <a href="CONTRIBUTING.md"><strong>Contributing</strong></a>
  ·
  <a href="#license-and-patents"><strong>License</strong></a>
</p>

<p>
  <a href="https://discord.gg/jBhFk9kHPg">
    <img src="https://img.shields.io/discord/1453357769720594543?label=Discord&logo=discord&logoColor=white&color=5865F2" alt="Join the Discord">
  </a>
</p>

<p>
  <a href="https://github.com/ml-rust/h264r/actions/workflows/ci.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/ml-rust/h264r/ci.yml?branch=main&label=ci" alt="CI status">
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/github/license/ml-rust/h264r" alt="License">
  </a>
  <a href="https://github.com/ml-rust/h264r/stargazers">
    <img src="https://img.shields.io/github/stars/ml-rust/h264r?style=social" alt="GitHub stars">
  </a>
</p>

</div>

h264r is an H.264/AVC (ITU-T H.264) decoder and encoder library for Rust. Every crate forbids unsafe code and has no C dependencies. Identical inputs and config produce identical bytes on every machine and at every thread count.

h264r holds the CPU H.264 codec layer of the ml-rust media stack. [vidr](https://github.com/ml-rust/vidr) calls it as a library, and [containr](https://github.com/ml-rust/containr) handles MP4, MOV, Matroska, and WebM containers. h264r never parses or writes containers and ships no CLI.

```text
Annex B / avcC packets → h264r::Decoder → NV12 or I420 frames → h264r::Encoder → H.264 packets
```

## Status

In development. Version 0.1.0 is ready for initial release.

Minimum Rust version: 1.95.

| Path | Supported |
| ---- | --------- |
| Decoder | Progressive 4:2:0 8-bit, Constrained Baseline, Main, and High profiles, I/P/B slices, CAVLC and CABAC, Annex B and `avcC`, NV12/I420 output with color facts |
| Encoder | Progressive 4:2:0 8-bit, High (default) and Constrained Baseline profiles, I/P/B frames with lookahead, CQP/CRF/ABR rate control, zero-copy borrowed frames, `avcC` generation |
| Parity | Encoder output matches `ffmpeg` byte for byte across Constrained Baseline, Main, and High profiles (I/P and B frames, QP 0–51) |

### Refused by design

Every unsupported format returns a typed error naming the field and value:

- Interlaced video and MBAFF.
- 4:2:2, 4:4:4, and >8-bit streams.
- FMO / slice groups, data partitioning, SP/SI slices, and multi-slice pictures.
- Container muxing/demuxing (use [containr](https://github.com/ml-rust/containr)) and GPU paths (use [vidr](https://github.com/ml-rust/vidr)).

## Features

Default features are empty so callers link only what they use. Pick `decoder`, `encoder`, or both:

```bash
cargo add h264r --features decoder
cargo add h264r --features encoder
cargo add h264r --features decoder,encoder
```

| Feature | What it adds | Default |
| ------- | ------------ | ------- |
| `decoder` | `h264r::Decoder` (Annex B and `avcC` input, NV12/I420 output) | No |
| `encoder` | `h264r::Encoder` (High and Constrained Baseline, I/P/B, CQP/CRF/ABR) | No |
| `simd` | Optional safe SIMD kernels, bit-exact with scalar output | No |
| `threading` | Deterministic multi-threaded parallelism through `rayon` | No |

## Usage

Decode an Annex B H.264 stream (requires `decoder`):

```rust,no_run
use h264r::Decoder;

fn main() -> Result<(), h264r::Error> {
    let bitstream = std::fs::read("input.h264").expect("read input.h264");
    let mut decoder = Decoder::new();
    decoder.send(&bitstream)?;
    decoder.flush();
    while let Some(frame) = decoder.receive() {
        println!("frame {}x{} pts={}", frame.width, frame.height, frame.pts);
    }
    Ok(())
}
```

Encode I420 frames into Annex B packets (requires `encoder`):

```rust,no_run
use h264r::{Config, Encoder, FrameView, Profile, RateControl};

fn main() -> Result<(), h264r::Error> {
    let mut cfg = Config::new(320, 180);
    cfg.profile = Profile::High;
    cfg.rate_control = RateControl::Cqp(26);

    let mut encoder = Encoder::new(cfg)?;
    let y = vec![128u8; 320 * 180];
    let u = vec![128u8; 160 * 90];
    let v = vec![128u8; 160 * 90];
    let frame = FrameView::I420 {
        width: 320,
        height: 180,
        y: &y,
        y_stride: 320,
        u: &u,
        u_stride: 160,
        v: &v,
        v_stride: 160,
    };

    encoder.send(frame, 0)?;
    encoder.flush()?;
    while let Some(packet) = encoder.receive() {
        println!("packet {} bytes keyframe={}", packet.data.len(), packet.is_keyframe);
    }
    Ok(())
}
```

## Workspace crates

| Crate | What it holds |
| ----- | ------------- |
| `h264r` | Public facade (`Encoder`, `Decoder`, `Config`, `FrameView`, `Packet`, `ColorFacts`, `Error`) |
| `h264r-common` | Bit I/O, RBSP, NAL/Annex B/`avcC`, SPS/PPS/VUI/SEI, tables, 4x4/8x8 transforms, prediction, deblocking |
| `h264r-decoder` | Progressive 4:2:0 8-bit decoder (Constrained Baseline, Main, High) |
| `h264r-encoder` | Deterministic encoder (High default, Constrained Baseline option) |

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for conventions and checks.

Questions and design discussion happen on [Discord](https://discord.gg/jBhFk9kHPg).

## License and patents

`h264r` is licensed under Apache-2.0. See [LICENSE](LICENSE).

H.264/AVC is covered by patents owned by third-party patent holders and patent pools (including Via LA's AVC/H.264 Patent Pool, formerly MPEG LA). `h264r` is a source-code library only. Neither `h264r` nor `ml-rust` owns H.264 patents or grants an H.264 patent license. Anyone distributing compiled binaries incorporating `h264r` is responsible for obtaining any required patent licenses. See [PATENTS.md](PATENTS.md).
