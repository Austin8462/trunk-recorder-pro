//! Development-only reproduction: no radio, files, sockets or application config.
//! The ignored matrix times the actual Sink → Inbox → channelizer → voice decoder.

use super::*;
use std::f64::consts::PI;
use trunk_core::dsp::{filters, Channelizer};
use trunk_core::mbe;
use trunk_core::p25::{diversity::BankConfig, phase2, synth};
use trunk_core::trunk::frames::VoiceFrame;
use trunk_core::trunk::voice::{self, TrackerOut, VoiceDecoder, VoiceKind, VoiceOut, VoiceParams, VoiceSpec};

const BASE_RATE: usize = 96_000;
const REAL_BLOCK: usize = 65_536;
const QUEUE: usize = 256;
const SEED: (u32, u32, u32) = (0x293, 0x123, 0xabcde);

#[derive(Clone, Copy, Debug)]
enum Modulation { C4fm, Cqpsk, Phase2 }

struct Signal {
    iq: Vec<Complex32>,
    expected: Vec<Vec<u8>>,
    kind: VoiceKind,
}

/// The pulse shape used by the CQPSK receiver's own synthetic tests, at an
/// integer number of samples/symbol. Signal generation is outside all timers.
fn dqpsk(dibits: &[u8], baud: usize) -> Vec<Complex32> {
    let sps = BASE_RATE / baud;
    let taps = filters::rrc_taps(0.35, sps as f64, 8 * sps + 1);
    let mut x = vec![Complex32::default(); dibits.len() * sps + taps.len()];
    let mut phase = 0.0f64;
    for (k, &d) in dibits.iter().enumerate() {
        phase += [PI / 4.0, 3.0 * PI / 4.0, -PI / 4.0, -3.0 * PI / 4.0][d as usize];
        let symbol = Complex32::from_polar(1.0, phase as f32);
        for (j, &tap) in taps.iter().enumerate() {
            x[k * sps + j] += symbol * tap;
        }
    }
    let peak = x.iter().map(|v| v.norm()).fold(0.0f32, f32::max);
    for v in &mut x { *v *= 0.18 / peak; }
    x
}

fn isch(slot: usize) -> [u8; 20] {
    // Tx2's packet helper intentionally accepts any I-ISCH. Streaming RF
    // must instead name the real slot, or its scrambling key is misaligned.
    let word = if slot % 4 >= 2 { 0x57_5D57_F7FF } else {
        let value = ((slot % 4) << 5 | (slot / 4) << 3) as i8;
        trunk_core::tables::ISCH_CODEWORDS.iter().find(|&&(_, v)| v == value).unwrap().0
    };
    std::array::from_fn(|i| (word >> (38 - 2 * i) & 3) as u8)
}

fn signal(modulation: Modulation) -> Signal {
    let (mut iq, expected, kind) = match modulation {
        Modulation::C4fm | Modulation::Cqpsk => {
            let voice: Vec<_> = (0..36).map(synth::imbe).collect();
            let tx = synth::Tx { nac: SEED.0 as u16, talkgroup: 1201, source: 77, cipher: None, voice: voice.clone() };
            let frames = tx.frames();
            let mut dibits = frames.last().unwrap().repeat(12);
            dibits.extend(synth::dibits(&frames));
            let iq = if matches!(modulation, Modulation::C4fm) {
                synth::modulate(&dibits, BASE_RATE as f64, 0.0, 0.18, &mut 0.0)
            } else { dqpsk(&dibits, 4800) };
            (iq, voice.into_iter().map(|v| v.to_vec()).collect(), VoiceKind::Fdma)
        }
        Modulation::Phase2 => {
            let voice: Vec<_> = (0..72).map(synth::ambe).collect();
            let tx = synth::Tx2 { nac: SEED.0, sys_id: SEED.1, wacn: SEED.2, cipher: None, voice: voice.clone() };
            let superframes = tx.superframes();
            let mut packets: Vec<_> = (0..12 * (superframes + 1)).map(|i| {
                let mut p = tx.mac_packet(i % 12, phase2::BURST_FACCH_U, &[0x60], None);
                p.dibits[..20].copy_from_slice(&isch(i % 12));
                p.dibits
            }).collect();
            for (mut p, at) in tx.packets() {
                let index = 12 + (at / 0.03).round() as usize;
                p.dibits[..20].copy_from_slice(&isch(index % 12));
                packets[index] = p.dibits;
            }
            let dibits: Vec<_> = packets.into_iter().flatten().collect();
            (dqpsk(&dibits, 6000), voice.into_iter().map(|v| v.to_vec()).collect(), VoiceKind::Tdma)
        }
    };
    // Let receiver filters and diversity groups drain without inventing frames.
    iq.resize(iq.len() + BASE_RATE / 2, Complex32::default());
    Signal { iq, expected, kind }
}

struct Carrier { re: f64, im: f64, dr: f64, di: f64 }

impl Carrier {
    fn new(hz: f64, fs: f64) -> Self {
        let (di, dr) = (2.0 * PI * hz / fs).sin_cos();
        Carrier { re: 1.0, im: 0.0, dr, di }
    }
    fn mix(&mut self, x: Complex32) -> Complex32 {
        let out = Complex32::new((x.re as f64 * self.re - x.im as f64 * self.im) as f32,
                                (x.re as f64 * self.im + x.im as f64 * self.re) as f32);
        (self.re, self.im) = (self.re * self.dr - self.im * self.di, self.re * self.di + self.im * self.dr);
        out
    }
}

/// Interpolate the same 96 kS/s reference onto each wideband clock, then
/// shift it to RF. The real IF is -2 Re{u exp(-jπn/2)}, the converter's
/// documented inverse, quantized to the ADC's 12 bits shifted up four.
fn input(signal: &Signal, rate: f64, offsets: &[f64], real: bool, tone: Option<f64>) -> (Vec<i16>, Vec<Complex32>) {
    let fs = if real { 2.0 * rate } else { rate };
    let n = ((signal.iq.len() - 1) as f64 * fs / BASE_RATE as f64).floor() as usize;
    let mut carriers: Vec<_> = offsets.iter().map(|&hz| Carrier::new(hz, fs)).collect();
    let mut blocker = tone.map(|hz| Carrier::new(offsets[0] + hz, fs));
    let (mut adc, mut iq) = (Vec::new(), Vec::new());
    if real { adc.reserve(n); } else { iq.reserve(n); }
    for k in 0..n {
        let t = k as f64 * BASE_RATE as f64 / fs;
        let i = t as usize;
        let f = (t - i as f64) as f32;
        let base = signal.iq[i] * (1.0 - f) + signal.iq[i + 1] * f;
        let mut u: Complex32 = carriers.iter_mut().map(|c| c.mix(base)).sum::<Complex32>() / offsets.len() as f32;
        if let Some(c) = &mut blocker {
            // A weak desired signal and a stronger in-band neighbour; the
            // real ADC still never clips (2 * (0.0054 + 0.36) < 1).
            u = u * 0.03 + c.mix(Complex32::new(0.36, 0.0));
        }
        if real {
            let v = -2.0 * match k % 4 { 0 => u.re, 1 => u.im, 2 => -u.re, _ => -u.im };
            adc.push(((v * 2048.0).round().clamp(-2048.0, 2047.0) as i16) << 4);
        } else { iq.push(u); }
    }
    (adc, iq)
}

struct Channel {
    head: trunk_core::dsp::HeadId,
    decoder: Box<dyn VoiceDecoder>,
    frames: Vec<VoiceFrame>,
    audio: usize,
}

#[derive(Default)]
struct Levels { peak_db: f64, clip_pct: f64 }

impl trunk_core::metrics::Sink for Levels {
    fn counter(&mut self, _: &str, _: u64) {}
    fn gauge(&mut self, name: &str, value: f64) {
        match name { "peak" => self.peak_db = value, "clipPct" => self.clip_pct = value, _ => {} }
    }
}

#[derive(Default)]
struct Times { copy: Vec<f64>, inbox: Vec<f64> }

fn take(channel: &mut Channel, out: &mut Vec<VoiceOut>) {
    for o in out.drain(..) {
        if o.slot == 0 {
            if let TrackerOut::Audio(audio, frame) = o.out {
                channel.audio += audio.len();
                channel.frames.push(frame);
            }
        }
    }
}

fn elapsed_us(t: Instant) -> f64 { t.elapsed().as_secs_f64() * 1e6 }

fn percentile(x: &[f64], p: f64) -> f64 {
    let mut sorted = x.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[((sorted.len() - 1) as f64 * p).ceil() as usize]
}

struct Pipeline {
    chz: Channelizer,
    channels: Vec<Channel>,
    out: Vec<VoiceOut>,
    channelizer_us: f64,
    decoder_us: f64,
}

impl Pipeline {
    fn new(signal: &Signal, rate: f64, offsets: &[f64]) -> Self {
        let mut chz = Channelizer::new(rate, 24_000.0, 0.0);
        let channels: Vec<_> = offsets.iter().map(|&hz| {
            let (head, _, _) = chz.add_head(hz, 7000.0, 0.0);
            let mut decoder = voice::build(&VoiceSpec {
                kind: signal.kind, rate: chz.output_rate(), t0: 0.0, seed: 1,
                vocoder: mbe::Profile::Enhanced, bank: BankConfig::default(),
                squelch: 0.0, subaudible: false, analog: Default::default(), ignore_hz: vec![], keys: None,
            });
            decoder.set_params(&VoiceParams { nac: Some(SEED.0 as u16), tdma_key: Some(SEED), ..Default::default() });
            decoder.listen([Some(1201), None]);
            Channel { head, decoder, frames: Vec::new(), audio: 0 }
        }).collect();
        Pipeline { chz, channels, out: Vec::new(), channelizer_us: 0.0, decoder_us: 0.0 }
    }

    fn push(&mut self, iq: &[Complex32]) {
        let mut rest = iq;
        while !rest.is_empty() {
            let t = Instant::now();
            let (used, ran) = self.chz.feed(rest);
            self.channelizer_us += elapsed_us(t);
            rest = &rest[used..];
            if ran {
                let t = Instant::now();
                for c in &mut self.channels {
                    c.decoder.push(self.chz.output(c.head).unwrap(), &mut self.out);
                    take(c, &mut self.out);
                }
                self.decoder_us += elapsed_us(t);
            }
        }
    }

    fn finish(&mut self) {
        for c in &mut self.channels { c.decoder.flush(&mut self.out); take(c, &mut self.out); }
    }
}

fn run(signal: &Signal, modulation: Modulation, rate: f64, offsets: &[f64], real: bool) -> Vec<Vec<VoiceFrame>> {
    run_with_tone(signal, modulation, rate, offsets, real, None)
}

fn run_with_tone(signal: &Signal, modulation: Modulation, rate: f64, offsets: &[f64], real: bool, tone: Option<f64>) -> Vec<Vec<VoiceFrame>> {
    let (adc, iq) = input(signal, rate, offsets, real, tone);
    let mut pipeline = Pipeline::new(signal, rate, offsets);
    let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
    let mut sink = Sink::new(0, tx, rate, true);
    let mut inbox = Inbox::new(rx);
    let mut times = Times::default();
    let total = if real { adc.len() / 2 } else { iq.len() };
    let mut meter = trunk_app::stats::SampleMeter::default();
    // Drain after each block: this isolates arithmetic throughput. The
    // separate stalled-consumer test exercises queue saturation, without
    // confusing waveform-generation time with a radio callback deadline.
    for begin in (0..total).step_by(REAL_BLOCK / 2) {
        let end = (begin + REAL_BLOCK / 2).min(total);
        let t = Instant::now();
        if real { assert!(sink.real16(&adc[2 * begin..2 * end], 0, t)); }
        else { assert!(sink.iq(&iq[begin..end], 0, t)); }
        times.copy.push(elapsed_us(t));
        let t = Instant::now();
        let SourceMsg::Samples { block: Block::Iq(block), dropped, .. } = inbox.try_recv().unwrap() else { panic!("IQ") };
        times.inbox.push(elapsed_us(t));
        assert_eq!(dropped, 0);
        meter.iq(&block);
        pipeline.push(&block);
    }
    pipeline.finish();
    let mut levels = Levels::default();
    meter.report(&mut levels);
    let seconds = total as f64 / rate;
    let copy_us: f64 = times.copy.iter().sum();
    let inbox_us: f64 = times.inbox.iter().sum();
    let work_us = copy_us + inbox_us + pipeline.channelizer_us + pipeline.decoder_us;
    for (i, c) in pipeline.channels.iter().enumerate() {
        let recovered = c.frames.iter().filter(|f| signal.expected.contains(&f.bits)).count();
        println!("airspy_rate rate={} mode={} modulation={modulation:?} offset={} heads={} frames={} bad={} exact={} audio_s={:.3} peak_db={:.2} clip_pct={:.2} copy_ms={:.2} inbox_ms={:.2} channelizer_ms={:.2} decoder_ms={:.2} work_pct={:.2} inbox_p99_us={:.1} inbox_max_us={:.1}",
            rate, if real { "real" } else { "iq" }, offsets[i], offsets.len(), c.frames.len(),
            c.frames.iter().filter(|f| f.bad()).count(), recovered, c.audio as f64 / 8000.0,
            levels.peak_db, levels.clip_pct, copy_us / 1000.0, inbox_us / 1000.0,
            pipeline.channelizer_us / 1000.0, pipeline.decoder_us / 1000.0, work_us / (seconds * 1e4),
            percentile(&times.inbox, 0.99), percentile(&times.inbox, 1.0));
    }
    pipeline.channels.into_iter().map(|c| c.frames).collect()
}

/// No wall-clock sleeps: freeze the actual consumer while precisely
/// two seconds of callback-sized blocks arrive. Then resume and count every
/// discarded IQ sample through the Sink's own carried loss report.
#[test]
fn same_stall_overflows_only_the_high_rate_queue() {
    // Exercise both the existing perf fixture's block size and twice it;
    // a production callback size must be established from its own library.
    for real_block in [REAL_BLOCK, 2 * REAL_BLOCK] {
        for rate in [2_500_000usize, 10_000_000] {
            let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
            let mut sink = Sink::new(0, tx, rate as f64, true);
            let block = vec![0i16; real_block];
            let arrived = 2 * rate / (real_block / 2);
            for _ in 0..arrived { assert!(sink.real16(&block, 0, Instant::now())); }
            let mut queued = 0;
            while rx.try_recv().is_ok() { queued += 1; }
            assert!(sink.real16(&block, 7, Instant::now()));
            let SourceMsg::Samples { dropped, .. } = rx.try_recv().unwrap() else { panic!("samples") };
            let lost = arrived.saturating_sub(QUEUE) * (real_block / 2);
            assert_eq!(queued, arrived.min(QUEUE));
            assert_eq!(dropped, lost as u64 + 7, "queue losses preserve callback losses, in IQ units");
            assert_eq!(lost == 0, rate == 2_500_000);
            println!("airspy_stall rate={rate} real_block={real_block} queue_capacity_s={:.4} arrived={arrived} queued={queued} queue_lost={lost}", QUEUE as f64 * (real_block / 2) as f64 / rate as f64);
        }
    }
}

#[test]
#[ignore = "two-rate RF matrix; run in release through the guarded development runner"]
fn waveform_matrix() {
    for modulation in [Modulation::C4fm, Modulation::Cqpsk, Modulation::Phase2] {
        let signal = signal(modulation);
        for offset in [-887_500.0, 100_000.0, 887_500.0] {
            let mut reference: Option<Vec<Vec<u8>>> = None;
            for rate in [2.5e6, 10e6] {
                for real in [false, true] {
                    let channels = run(&signal, modulation, rate, &[offset], real);
                    let frames = &channels[0];
                    assert!(frames.len() >= 18, "{modulation:?}: decoder must recover voice, not just agree on empty output");
                    let bits: Vec<_> = frames.iter().map(|f| f.bits.clone()).collect();
                    assert!(frames.iter().all(|f| !f.erased && f.errs == 0), "clean synthetic input must need no FEC correction");
                    assert!(bits.iter().all(|b| signal.expected.contains(b)), "decoded payload must match known transmitted bits");
                    if let Some(want) = &reference { assert_eq!(&bits, want, "{modulation:?} at {offset}: rate/conversion changed voice"); }
                    else { reference = Some(bits); }
                }
            }
        }
    }
}

#[test]
#[ignore = "five simultaneous synthetic voice channels; guarded release measurement"]
fn five_channel_load() {
    let signal = signal(Modulation::Cqpsk);
    for rate in [2.5e6, 10e6] {
        let channels = run(&signal, Modulation::Cqpsk, rate, &[-800_000.0, -400_000.0, 100_000.0, 400_000.0, 800_000.0], true);
        for frames in channels {
            assert!(frames.len() >= 18);
            assert!(frames.iter().all(|f| !f.erased && f.errs == 0 && signal.expected.contains(&f.bits)));
        }
    }
}

/// A paced producer on its own thread, with all RF samples ready first.
/// These waits are measured before conversion, using the callback timestamp.
/// This still does not emulate libairspy's USB/consumer queue or the Feeder's
/// sample-clock fit and gap filling.
#[test]
#[ignore = "paced synthetic source and five voice channels; guarded release measurement"]
fn paced_five_channel_latency() {
    let mut signal = signal(Modulation::Cqpsk);
    signal.iq = signal.iq.repeat(4);
    let offsets = [-800_000.0, -400_000.0, 100_000.0, 400_000.0, 800_000.0];
    for rate in [2.5e6, 10e6] {
        let (adc, _) = input(&signal, rate, &offsets, true, None);
        let mut pipeline = Pipeline::new(&signal, rate, &offsets);
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
        let producer = std::thread::spawn(move || {
            let mut sink = Sink::new(0, tx, rate, true);
            let epoch = Instant::now() + Duration::from_millis(50);
            let mut late = Vec::new();
            for (i, block) in adc.chunks(REAL_BLOCK).enumerate() {
                let due = epoch + Duration::from_secs_f64((i * REAL_BLOCK + block.len()) as f64 / (2.0 * rate));
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let at = Instant::now();
                late.push(at.saturating_duration_since(due).as_secs_f64() * 1e6);
                if !sink.real16(block, 0, at) { break; }
            }
            (late, sink.lost)
        });
        let mut inbox = Inbox::new(rx);
        let mut waited = Vec::new();
        let mut converted = Vec::new();
        let mut dropped = 0u64;
        while let Ok(raw) = inbox.rx.recv() {
            let SourceMsg::Samples { at, .. } = &raw else { panic!("samples") };
            waited.push(at.elapsed().as_secs_f64() * 1e6);
            let t = Instant::now();
            let SourceMsg::Samples { block: Block::Iq(block), dropped: lost, .. } = inbox.iq_of(raw) else { panic!("IQ") };
            converted.push(elapsed_us(t));
            dropped += lost;
            pipeline.push(&block);
        }
        let (late, tail_lost) = producer.join().unwrap();
        pipeline.finish();
        println!("airspy_paced rate={rate} heads=5 dropped={} wait_p99_us={:.1} wait_max_us={:.1} conversion_p99_us={:.1} callback_late_p99_us={:.1} callback_late_max_us={:.1}",
            dropped + tail_lost, percentile(&waited, 0.99), percentile(&waited, 1.0), percentile(&converted, 0.99), percentile(&late, 0.99), percentile(&late, 1.0));
        assert_eq!(dropped + tail_lost, 0, "delivery fell behind on this host; inspect timing before changing a decoder");
        for c in pipeline.channels {
            assert_eq!(c.frames.len(), 4 * 36);
            assert!(c.frames.iter().all(|f| f.errs == 0 && !f.erased && signal.expected.contains(&f.bits)));
        }
    }
}

/// Exploratory interference measurement. Its counts are evidence, not a
/// clean-input regression assertion or proof of a production RF condition.
#[test]
#[ignore = "strong adjacent tone isolation; guarded release measurement"]
fn adjacent_tone_measurement() {
    for modulation in [Modulation::C4fm, Modulation::Cqpsk, Modulation::Phase2] {
        let signal = signal(modulation);
        for separation in [10_000.0, 12_500.0] {
            for rate in [2.5e6, 10e6] {
                println!("airspy_adjacent modulation={modulation:?} rate={rate} separation_hz={separation} desired_gain=0.03 tone_amplitude=0.36");
                run_with_tone(&signal, modulation, rate, &[100_000.0], true, Some(separation));
            }
        }
    }
}
