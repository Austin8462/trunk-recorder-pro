//! Offline CQPSK P25 Phase 1 probe: separate filter geometry from receiver batching.
//! Arguments: path cu8|cs16|cf32 rate offset begin_seconds duration_seconds nac_hex offset_correction_hz.
//! Reads only the named file; prints counts/hashes, never audio or decoded traffic.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use num_complex::Complex32;
use trunk_core::dsp::Channelizer;
use trunk_core::mbe;
use trunk_core::p25::diversity::BankConfig;
use trunk_core::trunk::voice::{self, TrackerOut, VoiceKind, VoiceParams, VoiceSpec};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    assert_eq!(a.len(), 9, "path cu8|cs16|cf32 rate offset begin_seconds duration_seconds nac_hex offset_correction_hz");
    let rate: f64 = a[3].parse().unwrap();
    let offset: f64 = a[4].parse().unwrap();
    let begin: f64 = a[5].parse().unwrap();
    let seconds: f64 = a[6].parse().unwrap();
    let nac = u16::from_str_radix(a[7].trim_start_matches("0x"), 16).unwrap();
    let correction: f64 = a[8].parse().unwrap();
    assert!(offset.is_finite() && correction.is_finite());
    assert!(rate.is_finite() && rate > 0.0 && begin.is_finite() && begin >= 0.0 && seconds.is_finite() && seconds > 0.0);
    let width = match a[2].as_str() { "cu8" => 2, "cs16" => 4, "cf32" => 8, _ => panic!("cu8|cs16|cf32") };
    let mut file = File::open(&a[1]).unwrap();
    file.seek(SeekFrom::Start((begin * rate) as u64 * width as u64)).unwrap();
    let mut raw = vec![0u8; (seconds * rate) as usize * width];
    file.read_exact(&mut raw).unwrap();
    let iq: Vec<Complex32> = raw.chunks_exact(width).map(|b| match width {
        2 => Complex32::new((b[0] as f32 - 127.5) * (1.0 / 127.5), (b[1] as f32 - 127.5) * (1.0 / 127.5)),
        4 => Complex32::new(i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0, i16::from_le_bytes([b[2], b[3]]) as f32 / 32768.0),
        _ => Complex32::new(f32::from_le_bytes(b[..4].try_into().unwrap()), f32::from_le_bytes(b[4..].try_into().unwrap())),
    }).collect();
    drop(raw);
    let old_rate = trunk_core::dsp::channelizer::output_rate(rate, 24_000.0, 16_384);
    let decim = (rate / old_rate).round() as usize;
    let legacy_chunk = 12_288 / decim;
    let mut n = 16_384;
    while rate / n as f64 > 2_500_000.0 / 16_384.0 { n *= 2; }
    for (name, fft, taps, default) in [("legacy", 16_384, 4097, false), ("fft_only", n, 4097, false), ("scaled", n, n / 4 + 1, false), ("default", 16_384, 4097, true)] {
        let mut chz = if default { Channelizer::new(rate, old_rate, 0.0) }
            else { Channelizer::with_size(rate, old_rate, 0.0, fft, taps) };
        let (head, _, _) = chz.add_head(offset + correction, 7000.0, 0.0);
        let native_chunk = (fft - taps + 1) / decim;
        let mut channel = Vec::new();
        let mut rest = &iq[..];
        while !rest.is_empty() {
            let (used, ran) = chz.feed(rest);
            rest = &rest[used..];
            if ran { channel.extend_from_slice(chz.output(head).unwrap()); }
        }
        // Rebatch the SAME channel samples, carrying across FFT boundaries.
        // This changes carrier-estimator cadence without changing filtering.
        for chunk in [48, legacy_chunk, native_chunk] {
            let mut decoder = voice::build(&VoiceSpec {
                kind: VoiceKind::Fdma, rate: old_rate, t0: begin, seed: 1,
                vocoder: mbe::Profile::Enhanced,
                bank: BankConfig { c4fm: false, ..Default::default() },
                squelch: 0.0, subaudible: false, analog: Default::default(),
                ignore_hz: vec![], keys: None,
            });
            decoder.set_params(&VoiceParams { nac: Some(nac), ..Default::default() });
            let mut out = Vec::new();
            for c in channel.chunks(chunk) { decoder.push(c, &mut out); }
            decoder.flush(&mut out);
            let frames: Vec<_> = out.into_iter().filter_map(|o| match o.out { TrackerOut::Audio(_, f) => Some(f), _ => None }).collect();
            let good = frames.iter().filter(|f| !f.bad()).count();
            let errors: u64 = frames.iter().map(|f| f.errs as u64).sum();
            // Compare within this run; this is not a versioned corpus hash.
            let mut hash = DefaultHasher::new();
            for f in &frames { f.bits.hash(&mut hash); }
            println!("recorded_probe geometry={name} rate={rate} offset={} fft={fft} taps={taps} chunk={chunk} channel_samples={} frames={} good={good} errors={errors} payload_hash={:016x}", offset + correction, channel.len(), frames.len(), hash.finish());
        }
    }
}
