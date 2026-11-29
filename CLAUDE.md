# CLAUDE.md — working conventions for `oggle`

`oggle` is a real-time voice streaming pipeline in Rust: Ogg/Opus encode/decode,
resampling, jitter buffer, VAD, and an STT chunker. Read
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before making structural changes and
record any non-obvious design choice in [docs/DECISIONS.md](docs/DECISIONS.md).
[AGENTS.md](AGENTS.md) carries the same rules for other agents; keep the two files in sync.

## Build & test

```bash
cargo build --workspace                       # debug build
cargo test  --workspace                       # unit + integration + golden tests
cargo test  -p oggle-core --test golden       # golden Ogg files only
UPDATE_GOLDEN=1 cargo test -p oggle-core --test golden   # regenerate goldens (review the diff!)
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo bench -p oggle-core                     # criterion benchmarks (results in target/criterion)
cargo +nightly fuzz run demux                 # libFuzzer, from the repo root (needs cargo-fuzz)
cargo run -p oggle-cli -- encode in.wav out.opus     # CLI (binary name: `oggle`)
```

libopus is linked via `opusic-sys`, which builds bundled libopus with **CMake ≥ 3.16**
and a C compiler. If `cmake` is not on `PATH`, point `CMAKE=/path/to/cmake` at a binary
(a portable copy can live in the git-ignored `.tools/` directory).

## Code style

- Rust 2024 edition, stable toolchain. `rustfmt` defaults; clippy clean with `-D warnings`.
- `oggle-core` is **pure and deterministic**: no threads, no wall clock, no global RNG,
  no I/O except through `std::io::Read`/`Write` passed in by the caller. Time comes from
  a `Clock` (virtual in tests); randomness from a seeded `SimRng`.
- Errors: one `thiserror` enum per module boundary (`OggError`, `CodecError`, ...),
  no `unwrap()`/`expect()` in library code except on proven invariants (comment why).
  The CLI may use `anyhow`.
- `unsafe` only in `codec/opus.rs` (FFI) and `ring.rs` (lock-free SPSC ring). Every
  `unsafe` block gets a `// SAFETY:` comment.
- Public items get doc comments. Units go in names: `_samples`, `_ms`, `_us`, `_hz`, `_48k`.
- Sample format on internal paths is interleaved `i16` or `f32`; granule positions are
  always 48 kHz samples (RFC 7845).
- Untrusted input (Ogg bytes, packets, network) must never panic: return an error or skip.
  Every parser has a fuzz target and a seeded "mutation smoke" test that runs on stable.

## Real-time rule: no blocking or allocation in the audio path

The **audio path** is everything that runs once per frame/packet: `encode`, `decode`,
`resample.process`, `Muxer::write_packet`, `Demuxer::next_packet`, jitter-buffer
`push`/`pop`, VAD `process`, chunker `push`.

On the audio path you must NOT:

- allocate or free (`Vec::push` past capacity, `Box::new`, `String`, `format!`, `collect`, `clone` of heap types, `to_vec`);
- take a lock (`Mutex`, `RwLock`), block on a channel, sleep, or do syscalls/I/O;
- log with formatting (use counters in `Metrics` instead);
- panic on bad input.

Instead: allocate every buffer at construction (`with_capacity`, fixed arrays), use
lock-free SPSC ring buffers between threads, write into caller-provided `&mut [T]`
slices, and return `Result`. Construction, configuration, and file/CLI glue may allocate.

This rule is enforced by `crates/oggle-core/tests/no_alloc.rs`, which installs a counting
global allocator and fails if steady-state audio-path calls allocate. Add your new
hot-path API to that test.

## Testing expectations

- Every bug fix gets a regression test. New parsers get a fuzz target + mutation smoke test.
- Network/jitter/loss scenarios run on the virtual clock and are reproducible from a `u64` seed;
  print the seed on failure.
- Golden files live in `crates/oggle-core/tests/golden/`. Don't regenerate them to make a
  failing test pass without understanding why the bytes changed.

## Docs

Update `docs/ARCHITECTURE.md` when module boundaries change, `docs/ROADMAP.md` when a
milestone item lands, and append to `docs/DECISIONS.md` (ADR style) for any decision
someone might later question.
