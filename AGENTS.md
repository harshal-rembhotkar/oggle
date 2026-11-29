# AGENTS.md — conventions for coding agents working on `oggle`

This file mirrors [CLAUDE.md](CLAUDE.md). If you change one, change the other.

## Project

Real-time voice streaming pipeline in Rust: Ogg/Opus codec, 8/16/48 kHz resampling,
adaptive jitter buffer with PLC, trait-based VAD, STT chunker, pluggable transports,
CLI, latency metrics. Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Plan:
[docs/ROADMAP.md](docs/ROADMAP.md). Rationale: [docs/DECISIONS.md](docs/DECISIONS.md).

## Commands

| Task | Command |
|---|---|
| Build | `cargo build --workspace` |
| All tests | `cargo test --workspace` |
| Golden tests | `cargo test -p oggle-core --test golden` |
| Regenerate goldens | `UPDATE_GOLDEN=1 cargo test -p oggle-core --test golden` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Format | `cargo fmt --all` |
| Benchmarks | `cargo bench -p oggle-core` |
| Fuzz | `cargo +nightly fuzz run demux` (repo root, needs `cargo-fuzz`) |
| CLI | `cargo run -p oggle-cli -- --help` |

Building needs CMake ≥ 3.16 and a C compiler (bundled libopus via `opusic-sys`). Set
`CMAKE=/path/to/cmake` if it is not on `PATH`.

## Rules

1. **No blocking or allocation in the audio path.** Per-frame/per-packet code (codec
   encode/decode, resampler, Ogg mux/demux packet calls, jitter buffer, VAD, chunker)
   must not allocate, lock, sleep, do I/O, or format strings. Preallocate at construction,
   use SPSC ring buffers across threads, write into caller-provided slices. Enforced by
   `crates/oggle-core/tests/no_alloc.rs` — register new hot-path APIs there.
2. **Core is pure and deterministic.** `oggle-core` has no threads, wall clock, or
   unseeded randomness. Time = `Clock` trait (virtual in tests). Randomness = `SimRng`
   seeded with a `u64`. Any jitter/loss scenario must replay from its seed.
3. **Untrusted input never panics.** Parsers return errors or resync. Each parser has a
   fuzz target under `fuzz/` and a stable mutation smoke test.
4. **`unsafe` is confined** to the FFI wrapper (`codec/opus.rs`) and the lock-free SPSC
   ring (`ring.rs`), always with `// SAFETY:` comments.
5. **Style:** Rust 2024, rustfmt, clippy `-D warnings`, `thiserror` errors in libraries,
   `anyhow` only in the CLI, units in identifiers (`_ms`, `_hz`, `_samples`, `_48k`).
6. **Tests with every change;** regression test for every bug fix; golden files are only
   regenerated deliberately and the diff is explained in the commit message.
7. **Docs move with the code:** architecture changes → ARCHITECTURE.md; finished milestone
   items → ROADMAP.md; non-obvious choices → new ADR in DECISIONS.md.
