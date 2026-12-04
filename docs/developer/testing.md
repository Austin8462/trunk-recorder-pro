# Testing

How to run the tests, and which ones a change needs. Building comes first: see
[Building](README.md#building).

| What | Command | Checks |
|---|---|---|
| [Rust tests](#rust-tests) | `cargo test --release --workspace` | Every crate's unit and integration tests |
| [Interface tests](#interface-tests) | `npm test`, `npm run typecheck` (in `web/`) | The interface's code, and the dashboard pages as rendered |
| [Protocol checks](#the-interface-protocol) | `npm run schema -- --check`, `cargo test -p trunk-pro protocol_tests` | `protocol.ts`, its schema and the Rust enums agree |
| [Signing in, in a browser](#signing-in-in-a-browser) | `npm run test:browser` (in `web/`) | Passkeys and the sign-in pages in headless Chrome |
| [Reference captures](#reference-captures-capturesregresssh) | `captures/regress.sh <out>` | A change to the engine changes nothing it shouldn't, on our own captures |
| [The corpus](#the-corpus) | `trunk-pro tool corpus run --out <dir>` | The same, on the public regression captures |
| [Weak signals](#weak-signal-curves) | `trunk-pro tool snr …` | How a receiver change does near the noise |
| [CPU cost](#cpu-cost) | `perf/gate.py` | Instructions per stage, against `perf/baseline.json` |

## House rules

- **Never run `cargo fmt`.** The code is hand-formatted; rustfmt rewraps every file, your
  uncommitted work included.
- **Docs are part of the change.** A change to what the recorder does, a setting, a message or a
  command updates the page that documents it in the same pull request (see [docs/](../README.md)).
- **A UI feature users rely on gets an assertion** in the dashboard render tests (below).
- A change that moves decoding results says so: a new reference for `regress.sh`, or
  `--bless next` for the corpus.

## Rust tests

```bash
cargo test --release --workspace --locked      # as CI runs it
cargo test --release -p trunk-core             # one crate
cargo test --release -p trunk-core multisite   # tests whose path contains "multisite"
```

`trunk-pro` embeds the interface, so `web/dist` must exist before it compiles: build the
interface first ([Building](README.md#building)). For a build that only replays captures, CI
makes an empty one instead (`mkdir -p web/dist && touch web/dist/index.html`).

`crates/trunk-pro/tests/auth_e2e.rs` tests signing in against the real binary over real
sockets, with a config of its own. `crates/rtlsdr-nusb/tests/hardware.rs` needs an RTL-SDR
plugged in, so it is `#[ignore]`d and never runs in CI:

```bash
RTLSDR_SERIAL=<serial> cargo test -p rtlsdr-nusb --test hardware -- --ignored --nocapture --test-threads=1
```

### The call store on PostgreSQL

The call store's tests run on SQLite always, and on PostgreSQL too when `TRP_PG_URL` names a
database (each test uses a schema of its own). CI sets it, against a PostgreSQL 17 service:

```bash
TRP_PG_URL=postgres://trp:trp-test@localhost:5432/trp cargo test --release -p trunk-pro db
```

## Interface tests

In `web/`:

```bash
npm test             # every src/**/*.test.ts(x), through esbuild as vite builds them
npm run typecheck    # tsc (npm run build runs it too)
node --import ./scripts/test-loader.mjs --test src/dash/dash.test.tsx    # one file
```

`npm test` runs Node's own test runner (`node --test`) with `scripts/test-loader.mjs`, which loads
`.ts` and `.tsx` through esbuild, so a test can import the interface's modules and render a page
with `react-dom/server`. The interface runs the recorder's config rules as WebAssembly, so run
`npm run wasm` first, and again after changing a rule in `trunk-app` or `trunk-web`: the tests use
what it last built.

`src/dash/dash.test.tsx` renders the dashboard's pages from what the recorder sends and checks
what a user relies on seeing there. A new dashboard feature that users depend on adds an
assertion here.

## The interface protocol

`web/src/protocol.ts` is the source of truth; `docs/api/protocol.schema.json` is generated from it.

```bash
(cd web && npm run schema)               # regenerate the schema after changing protocol.ts
(cd web && npm run schema -- --check)    # fails when the schema is stale: CI runs this
cargo test --release -p trunk-pro protocol_tests
```

`crates/trunk-pro/src/protocol_tests.rs` checks the schema against what the recorder really sends
and handles: the messages of a recording session, a survey and the server's replies, each against
its type's shape, and protocol.ts's message types against the Rust enums `ToClient` and `Command`,
both ways. A message or command added on one side and not the other fails here.

## Signing in, in a browser

```bash
(cd web && npm run build) && cargo build -p trunk-pro && (cd web && npm run test:browser)
```

`web/scripts/auth-browser.mjs` starts the real `trunk-pro` on a config of its own and drives
headless Chrome over the DevTools Protocol, with a virtual authenticator, so passkeys are made and
used unattended. It proves what the Rust tests can't: the pages' own WebAuthn code with a
browser's, and the cookie as a browser keeps it. `TRUNK_PRO` names the binary (default
`target/debug/trunk-pro`), `CHROME` the browser; with no Chrome it is skipped, saying so. `KEEP=1`
keeps its temporary folder.

## Reference captures (`captures/regress.sh`)

Seven scenarios (P25, P25 Phase 2 and SmartNet trunked on two radios, Capacity Plus, Capacity Max,
conventional DMR, conventional P25 + FM) replayed from our own captures, which aren't in git. See
[captures/README.md](../../captures/README.md) for what each holds and the current reference.

`regress.sh` runs `target/release/trunk-pro` (or `BIN=`), and `cargo test` doesn't rebuild that
binary, so build it fresh first:

```bash
(cd web && npm run build)
cargo build --release -p trunk-pro
captures/regress.sh /tmp/after
captures/compare.sh captures/reference/bugfix-output /tmp/after    # IDENTICAL, or what differs
```

It keeps every call's WAV, JSON and vocoder frames, every control message and the log, counts each
scenario's instructions (`<out>.instructions`, with `perf/gate.py`), and last plays every call's
`.sdr` through MimoSDR's own player (`crates/trunk-core/tests/mimosdr.rs`), printing
`mimosdr: ok` or `FAILED`.

## The corpus

The public regression captures, listed at [trunkrecorder.pro/corpus](https://trunkrecorder.pro/corpus)
and described in [corpus/README.md](../../corpus/README.md):

```bash
cargo build --release -p trunk-pro
target/release/trunk-pro tool corpus run --out /tmp/after               # fails on a regression
target/release/trunk-pro tool corpus run --out /tmp/after --bless next  # a change that moves results
```

`tool corpus` downloads what it doesn't have into `captures/.corpus`. The `corpus` workflow runs it
on pull requests that touch `crates/trunk-core`, `crates/trunk-app` or `corpus/` (the voice and
control tiers), and every night on all of it. Every option is in
[`tool corpus`](tools.md#tool-corpus).

## Weak-signal curves

[`tool snr`](tools.md#tool-snr) takes one strong channel from a capture and decodes it again with
noise added at each SNR, counting how much of the clean run still comes through. It's how receiver
changes are compared:

```bash
trunk-pro tool snr <capture.cu8> --center Hz --rate Hz --freq Hz --kind dmr|p25|smartnet|p2
```

## CPU cost

`perf/gate.py` counts the instructions each stage takes, and CI's `perf` job fails when one is more
than 2 % above `perf/baseline.json`. How to compare two builds locally and when to update the
baseline: [CPU cost](README.md#cpu-cost).

## Airspy rate reproduction (no hardware)

The v0.5.0 development fixture in `trunk-pro/src/sdr/airspy_rate.rs` compares
2.5 and 10 MS/s through the real `Sink`, `Inbox`, `RealToIq`, channelizer and
voice decoders, using synthetic inputs only. Run the larger measurements in a
release build, sequentially so they do not time each other:

```bash
cargo test --release -p trunk-pro --locked callback_losses_use_iq_units -- --nocapture
cargo test --release -p trunk-pro --locked same_stall_overflows -- --nocapture
cargo test --release -p trunk-pro --locked sdr::airspy_rate::waveform_matrix -- --ignored --nocapture --test-threads=1
cargo test --release -p trunk-pro --locked sdr::airspy_rate::five_channel_load -- --ignored --nocapture --test-threads=1
cargo test --release -p trunk-pro --locked sdr::airspy_rate::paced_five_channel_latency -- --ignored --nocapture --test-threads=1
cargo test --release -p trunk-pro --locked sdr::airspy_rate::paced_five_channel_with_history -- --ignored --nocapture --test-threads=1
cargo test --release -p trunk-pro --locked sdr::airspy_rate::adjacent_tone_measurement -- --ignored --nocapture --test-threads=1
```

The matrix uses known Phase 1 C4FM/CQPSK and Phase 2 voice bits, with the same
96 kS/s waveform interpolated onto each wideband clock. Direct IQ is compared
with a 12-bit real IF at twice the IQ rate, at three offsets including
−887.5 kHz. It requires nonempty voice, correct transmitted payloads, no FEC
corrections and the same recovered sequence across both rates and input paths.
The five-channel case measures simultaneous CQPSK voice channels. Synthetic
voice bits are an integrity oracle, not intelligible recorded speech.

Each `airspy_rate` line reports source/component peak, recovered and bad frames,
audio duration, source-copy time, Inbox/conversion time (p99 and maximum),
channelizer time and decoder time. Generation and setup are outside the timers;
work percentages describe this fixture on the current host, not production CPU
use or a live callback deadline. The arithmetic runs drain after every block;
they cannot establish live queue latency, USB reliability or a hardware defect.

The separate queue test deterministically pauses consumption while two seconds
of 65,536- or 131,072-real-sample blocks arrive. It checks the actual Sink's
loss carry-forward and demonstrates how a fixed 256-block queue holds less air
at the higher rate. Neither block size is claimed to be a measured production
callback size. The callback test checks real/complex loss units without loading
libairspy. These tests exercise different failure mechanisms; queue saturation
in this fixture does not establish the cause of a reported RF failure.

The paced tests pre-generate four synthetic transmissions per channel, then
use separate producer/consumer threads at the nominal callback cadence. They
report callback scheduling lateness and source-queue wait (p99 and maximum),
measured before conversion, and require zero source-queue losses and all 144
known voice frames on each of five channels. The `with_history` variant retains
one second of spectra; keep its timings separate from the minimal-history run.
Neither emulates USB or the library's internal queue, application locks,
grant/pre-roll work, clock fitting,
gap filling, encoders or the production scheduler.

The adjacent-tone regression prints the same frame/timing counts with a tone
10 or 12.5 kHz away, 36.5 dB above the weak desired signal's peak amplitude.
Both signals remain within the synthetic ADC's rails. It requires the complete
ordered transmitted payloads, without erasures or FEC corrections, through the
default channelizer. The synthetic interference is not evidence that such a
signal was present on a real receiver.

For a counterfactual that excludes callback/source queues, run:

```bash
cargo run --release -p trunk-core --example airspy_filter --locked
cargo test --release -p trunk-core --lib --locked dsp::channelizer::tests::filter_setup_measurement -- --ignored --nocapture --test-threads=1
```

This shares the same synthetic voice fixture, adds a weak-signal-only control,
and compares the legacy coarse stage with the default filtering, which adds a
fine FIR at head rate when the wideband transition is too wide. It covers direct IQ and real conversion, uses a
carrier exactly on a bin of every geometry, and holds decoder batching fixed.
The unchanged high-rate geometry must reproduce interference loss; controls
and the proposed geometry must recover the complete ordered known payloads
without erasures or FEC corrections. The explicit coarse-only geometry remains a failing counterfactual. The default
keeps source FFT hops and decoder clocks unchanged; its added filter runs after
the NCO. Neither experiment proves an original production RF condition. The ordinary core tests
assert close-carrier rejection, passband gain, unchanged FFT hops/decoder clocks,
and fine-filter history across both pre-roll and newly opened live heads.

When a recorded corpus comparison flags a missing/new call on different
frequencies, inspect the saved canonical transmission IDs and sites before
calling it lost voice: multi-site selection may have kept a different copy.
Compare actual frame counts and payloads as well. Keep the original corpus
verdict and inspect any control-message or good-frame losses separately.

For an approved recorded CQPSK P25 Phase 1 input, `airspy_recorded` separates FIR/FFT
geometry from decoder batching. Supply a raw IQ path, `cu8|cs16|cf32`, source
rate, channel offset, start and duration in seconds, hexadecimal NAC and an
explicit offset correction in Hz. It compares legacy, larger-FFT/original-taps
and scaled geometries plus the current default, then replays each identical
channel vector in fixed and native chunks. It prints frame counts and payload hashes, not speech. This is a
focused diagnostic; it does not replace the full engine corpus or establish a
production cause. Inputs and any approval required for them stay outside Git.

The core example's `setup_ms` covers channelizer allocation/planning and the
first head's filter construction, separately from its processing timer. Compare
`work_pct` only on complete, equal-payload controls: a failed decoder may appear
cheaper because it recovers less voice. These are wall-work measurements, not
retired-instruction counts or a production scheduling guarantee.

The setup measurement compares coarse FFT response construction with the original
direct transform, including generic DSP clocks above the R2's supported rates. It reports
first-head and cached-head setup separately, and checks the full selected response
against the direct calculation within floating-point error. It does not assert a
host-specific wall-clock deadline. Ordinary tests check this response at both
unchanged and enlarged geometries and verify that creating a different filter
while a live block is partly filled preserves that channel's output exactly.
