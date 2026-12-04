//! Synthetic RF fixtures shared by the native queue reproduction and the
//! core filter-isolation example. No device, file or clock input.

use std::f64::consts::PI;
use trunk_core::Complex32;
use trunk_core::dsp::filters;
use trunk_core::p25::{phase2, synth};
use trunk_core::trunk::voice::VoiceKind;

pub const BASE_RATE: usize = 96_000;
pub const SEED: (u32, u32, u32) = (0x293, 0x123, 0xabcde);

#[derive(Clone, Copy, Debug)]
pub enum Modulation { C4fm, Cqpsk, Phase2 }

pub struct Signal {
    pub iq: Vec<Complex32>,
    pub expected: Vec<Vec<u8>>,
    pub kind: VoiceKind,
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

pub fn signal(modulation: Modulation) -> Signal {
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

#[derive(Clone, Copy)]
pub struct Tone { pub separation_hz: f64, pub desired_gain: f32, pub amplitude: f32 }

/// Interpolate the same 96 kS/s reference onto each wideband clock, then
/// shift it to RF. The real IF is -2 Re{u exp(-jπn/2)}, the converter's
/// documented inverse, quantized to the ADC's 12 bits shifted up four.
pub fn input(signal: &Signal, rate: f64, offsets: &[f64], real: bool, tone: Option<Tone>) -> (Vec<i16>, Vec<Complex32>) {
    let fs = if real { 2.0 * rate } else { rate };
    let n = ((signal.iq.len() - 1) as f64 * fs / BASE_RATE as f64).floor() as usize;
    let mut carriers: Vec<_> = offsets.iter().map(|&hz| Carrier::new(hz, fs)).collect();
    let mut blocker = tone.map(|t| Carrier::new(offsets[0] + t.separation_hz, fs));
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
            let t = tone.unwrap();
            u = u * t.desired_gain + c.mix(Complex32::new(t.amplitude, 0.0));
        }
        if real {
            let v = -2.0 * match k % 4 { 0 => u.re, 1 => u.im, 2 => -u.re, _ => -u.im };
            adc.push(((v * 2048.0).round().clamp(-2048.0, 2047.0) as i16) << 4);
        } else { iq.push(u); }
    }
    (adc, iq)
}
