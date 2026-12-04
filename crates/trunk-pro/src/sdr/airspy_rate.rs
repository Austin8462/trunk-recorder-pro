//! Development-only reproduction: no radio, files, sockets or application config.
//! The ignored matrix times the actual Sink → Inbox → channelizer → voice decoder.

use super::*;
use trunk_core::dsp::Channelizer;
use trunk_core::mbe;
use trunk_core::p25::diversity::BankConfig;
use trunk_core::trunk::frames::VoiceFrame;
use trunk_core::trunk::voice::{self, TrackerOut, VoiceDecoder, VoiceOut, VoiceParams, VoiceSpec};

#[path = "../../../../research/airspy-rate/signal.rs"]
mod fixture;
use fixture::{input, signal, Modulation, Signal, SEED, Tone};

const REAL_BLOCK: usize = 65_536;
const QUEUE: usize = 256;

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
        Self::with_history(signal, rate, offsets, 0.0)
    }

    fn with_history(signal: &Signal, rate: f64, offsets: &[f64], history_s: f64) -> Self {
        let mut chz = Channelizer::new(rate, 24_000.0, history_s);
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

fn run_with_tone(signal: &Signal, modulation: Modulation, rate: f64, offsets: &[f64], real: bool, tone: Option<Tone>) -> Vec<Vec<VoiceFrame>> {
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
                    assert_eq!(frames.len(), signal.expected.len(), "{modulation:?}: recover the complete transmission");
                    let bits: Vec<_> = frames.iter().map(|f| f.bits.clone()).collect();
                    assert!(frames.iter().all(|f| !f.erased && f.errs == 0), "clean synthetic input must need no FEC correction");
                    assert_eq!(bits, signal.expected, "decoded payloads must match the entire ordered transmission");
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
            assert!(frames.iter().all(|f| !f.erased && f.errs == 0));
            assert_eq!(frames.iter().map(|f| f.bits.clone()).collect::<Vec<_>>(), signal.expected);
        }
    }
}

/// A paced producer on its own thread, with all RF samples ready first.
/// These waits are measured before conversion, using the callback timestamp.
/// This still does not emulate libairspy's USB/consumer queue or the Feeder's
/// sample-clock fit and gap filling.
#[test]
#[ignore = "paced synthetic source and five voice channels; guarded release measurement"]
fn paced_five_channel_latency() { paced(0.0); }

#[test]
#[ignore = "paced source with a one-second spectrum history; guarded release measurement"]
fn paced_five_channel_with_history() { paced(1.0); }

fn paced(history_s: f64) {
    let mut signal = signal(Modulation::Cqpsk);
    signal.iq = signal.iq.repeat(4);
    let offsets = [-800_000.0, -400_000.0, 100_000.0, 400_000.0, 800_000.0];
    for rate in [2.5e6, 10e6] {
        let (adc, _) = input(&signal, rate, &offsets, true, None);
        let mut pipeline = Pipeline::with_history(&signal, rate, &offsets, history_s);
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
        println!("airspy_paced rate={rate} heads=5 history_s={history_s} dropped={} wait_p99_us={:.1} wait_max_us={:.1} conversion_p99_us={:.1} callback_late_p99_us={:.1} callback_late_max_us={:.1}",
            dropped + tail_lost, percentile(&waited, 0.99), percentile(&waited, 1.0), percentile(&converted, 0.99), percentile(&late, 0.99), percentile(&late, 1.0));
        assert_eq!(dropped + tail_lost, 0, "delivery fell behind on this host; inspect timing before changing a decoder");
        let expected: Vec<_> = (0..4).flat_map(|_| signal.expected.iter().cloned()).collect();
        for c in pipeline.channels {
            assert_eq!(c.frames.len(), 4 * 36);
            assert!(c.frames.iter().all(|f| f.errs == 0 && !f.erased));
            assert_eq!(c.frames.iter().map(|f| f.bits.clone()).collect::<Vec<_>>(), expected);
        }
    }
}

/// Regress the reproduced adjacent-tone fault through the default pipeline.
/// This synthetic condition is not proof of a production RF condition.
#[test]
#[ignore = "strong adjacent tone isolation; guarded release measurement"]
fn adjacent_tone_measurement() {
    for modulation in [Modulation::C4fm, Modulation::Cqpsk, Modulation::Phase2] {
        let signal = signal(modulation);
        for separation in [10_000.0, 12_500.0] {
            for rate in [2.5e6, 10e6] {
                println!("airspy_adjacent modulation={modulation:?} rate={rate} separation_hz={separation} desired_gain=0.03 tone_amplitude=0.36");
                let channels = run_with_tone(&signal, modulation, rate, &[100_000.0], true, Some(Tone { separation_hz: separation, desired_gain: 0.03, amplitude: 0.36 }));
                let frames = &channels[0];
                assert!(frames.iter().all(|f| !f.erased && f.errs == 0));
                assert_eq!(frames.iter().map(|f| f.bits.clone()).collect::<Vec<_>>(), signal.expected);
            }
        }
    }
}
