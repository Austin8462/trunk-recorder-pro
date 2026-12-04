//! Isolate the rate-dependent adjacent-signal failure from callback queues.
//! Runs synthetic weak-signal controls and compares two FIR/FFT geometries.

#[path = "../../../research/airspy-rate/signal.rs"]
mod fixture;

use fixture::{input, signal, Modulation, Signal, Tone, SEED};
use std::time::Instant;
use trunk_core::dsp::{real_iq::RealToIq, Channelizer};
use trunk_core::mbe;
use trunk_core::p25::diversity::BankConfig;
use trunk_core::trunk::frames::VoiceFrame;
use trunk_core::trunk::voice::{self, TrackerOut, VoiceKind, VoiceParams, VoiceSpec};

fn decode(signal: &Signal, rate: f64, real: bool, tone: Tone, n: usize, p: usize) -> (Vec<VoiceFrame>, f64, f64) {
    // This carrier is exactly on a bin of every geometry, isolating filter
    // selectivity from rounded-bin residual tuning.
    let (adc, mut iq) = input(signal, rate, &[100_097.65625], real, Some(tone));
    if real {
        let mut converter = RealToIq::new();
        for chunk in adc.chunks(65_536) { converter.push(chunk, &mut iq); }
    }
    let setup = Instant::now();
    let mut chz = Channelizer::with_size(rate, 24_000.0, 0.0, n, p);
    let (head, _, _) = chz.add_head(100_097.65625, 7000.0, 0.0);
    let setup_ms = setup.elapsed().as_secs_f64() * 1000.0;
    let mut decoder = voice::build(&VoiceSpec {
        kind: signal.kind, rate: chz.output_rate(), t0: 0.0, seed: 1,
        vocoder: mbe::Profile::Enhanced, bank: BankConfig::default(), squelch: 0.0,
        subaudible: false, analog: Default::default(), ignore_hz: vec![], keys: None,
    });
    decoder.set_params(&VoiceParams { nac: Some(SEED.0 as u16), tdma_key: Some(SEED), ..Default::default() });
    decoder.listen([Some(1201), None]);
    let mut frames = Vec::new();
    let mut out = Vec::new();
    let t = Instant::now();
    let mut rest = &iq[..];
    while !rest.is_empty() {
        let (used, ran) = chz.feed(rest);
        rest = &rest[used..];
        if ran {
            // Hold receiver batching constant while changing the FIR/FFT;
            // otherwise its carrier-estimator update cadence changes too.
            for chunk in chz.output(head).unwrap().chunks(48) {
                decoder.push(chunk, &mut out);
                for o in out.drain(..) {
                    if o.slot == 0 { if let TrackerOut::Audio(_, f) = o.out { frames.push(f); } }
                }
            }
        }
    }
    decoder.flush(&mut out);
    for o in out {
        if o.slot == 0 { if let TrackerOut::Audio(_, f) = o.out { frames.push(f); } }
    }
    (frames, t.elapsed().as_secs_f64() / (iq.len() as f64 / rate) * 100.0, setup_ms)
}

fn main() {
    let mut failures = Vec::new();
    let mut old_failures = 0;
    for modulation in [Modulation::C4fm, Modulation::Cqpsk, Modulation::Phase2] {
        let signal = signal(modulation);
        let expected = if signal.kind == VoiceKind::Tdma { 72 } else { 36 };
        for (name, separation, amplitude) in [("weak_control", 10_000.0, 0.0), ("tone_10k", 10_000.0, 0.36), ("tone_12k5", 12_500.0, 0.36)] {
            for rate in [2.5e6, 10e6] {
                for real in [false, true] {
                    let geometries: &[(usize, usize)] = if rate == 10e6 { &[(16_384, 4097), (65_536, 16_385)] } else { &[(16_384, 4097)] };
                    for &(n, p) in geometries {
                        let tone = Tone { separation_hz: separation, desired_gain: 0.03, amplitude };
                        let (frames, work, setup) = decode(&signal, rate, real, tone, n, p);
                        let exact = frames.iter().filter(|f| signal.expected.contains(&f.bits)).count();
                        let corrected: u32 = frames.iter().map(|f| f.errs).sum();
                        let bits: Vec<_> = frames.iter().map(|f| f.bits.clone()).collect();
                        let clean = frames.len() == expected && corrected == 0 && frames.iter().all(|f| !f.erased) && bits == signal.expected;
                        println!("filter_probe case={name} modulation={modulation:?} rate={rate} real={real} fft={n} taps={p} frames={} exact={exact} corrected={corrected} complete={clean} work_pct={work:.2} setup_ms={setup:.2}", frames.len());
                        if !clean {
                            if rate == 10e6 && n == 16_384 && amplitude > 0.0 { old_failures += 1; }
                            else { failures.push(format!("{name} {modulation:?} rate={rate} real={real} fft={n}")); }
                        }
                    }
                }
            }
        }
    }
    assert!(old_failures > 0, "the unchanged geometry must reproduce the failure");
    assert!(failures.is_empty(), "weak controls or filter treatment failed: {failures:?}");
    println!("filter_probe old_geometry_failures={old_failures} controls_and_treatment=complete");
}
