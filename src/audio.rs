//! WAV files in and out, and changing the sample rate. Everything the server sends is 24 kHz, 16-bit, mono.

use anyhow::{Result, bail, ensure};

pub const RATE: u32 = 24_000;

/// A recording as one channel of 16-bit samples, at the rate it was made.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub rate: u32,
    pub samples: Vec<i16>,
}

impl Sound {
    pub fn seconds(&self) -> f64 {
        self.samples.len() as f64 / f64::from(self.rate)
    }

    pub fn to_wav(&self) -> Vec<u8> {
        let pcm: Vec<u8> = self.samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        wav_file(&pcm, self.rate)
    }
}

/// A WAV file around 16-bit mono samples.
pub fn wav_file(pcm: &[u8], rate: u32) -> Vec<u8> {
    let pcm = &pcm[..pcm.len() / 2 * 2];
    let size = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Read a WAV file: 16, 24 or 32-bit whole numbers or 32-bit float, any number of channels.
pub fn read_wav(data: &[u8]) -> Result<Sound> {
    ensure!(data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE", "the recording isn't a WAV file");
    let u16_at = |p: &[u8], i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
    let u32_at = |p: &[u8], i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);

    let mut format: Option<(u16, usize, u32, u16)> = None;
    let mut rest = &data[12..];
    while rest.len() >= 8 {
        let id = &rest[..4];
        // Programs that write to a pipe can't know the size, and put a huge one there.
        let size = (u32_at(rest, 4) as usize).min(rest.len() - 8);
        let chunk = &rest[8..8 + size];
        if id == b"fmt " {
            ensure!(size >= 16, "the WAV file is damaged");
            let mut kind = u16_at(chunk, 0);
            if kind == 0xfffe && size >= 26 {
                kind = u16_at(chunk, 24);
            }
            format = Some((kind, u16_at(chunk, 2).into(), u32_at(chunk, 4), u16_at(chunk, 14)));
        } else if id == b"data" {
            let Some((kind, channels, rate, bits)) = format else {
                bail!("the WAV file is damaged");
            };
            ensure!((1..=8).contains(&channels), "a recording can have 1 to 8 channels, not {channels}");
            ensure!((8_000..=192_000).contains(&rate), "a sample rate of {rate} Hz isn't supported");
            // Every format becomes a number in 16-bit range, so 16-bit mono comes out unchanged.
            let read: fn(&[u8]) -> f64 = match (kind, bits) {
                (1, 16) => |b| i16::from_le_bytes([b[0], b[1]]).into(),
                (1, 24) => |b| f64::from(i32::from_le_bytes([0, b[0], b[1], b[2]])) / 65_536.0,
                (1, 32) => |b| f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 65_536.0,
                (3, 32) => |b| f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])) * 32_768.0,
                _ => bail!("use a WAV file with 16, 24 or 32-bit PCM or 32-bit float samples"),
            };
            let width = usize::from(bits / 8);
            let samples = chunk
                .chunks_exact(width * channels)
                .map(|frame| {
                    let sum: f64 = frame.chunks_exact(width).map(read).sum();
                    (sum / channels as f64).round() as i16 // `as` keeps it in range
                })
                .collect();
            return Ok(Sound { rate, samples });
        }
        rest = &rest[(8 + size + size % 2).min(rest.len())..];
    }
    bail!("the WAV file has no sound in it")
}

/// Turns a stream of samples into 16-bit samples at a lower rate, in pieces of any size.
pub struct Resampler {
    /// The rates divided by what they have in common: `up` samples come out for `down` that go in.
    up: usize,
    down: usize,
    /// The filter for each of the `up` places an output sample can have between two input samples.
    filters: Vec<Vec<f32>>,
    /// Input that is still needed, starting `half` samples before the next output sample.
    input: Vec<f32>,
    phase: usize,
    half: usize,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Resampler {
        assert!(from > to && to > 0, "only made for lowering the rate");
        let (mut a, mut b) = (from, to);
        while b > 0 {
            (a, b) = (b, a % b);
        }
        let (up, down) = ((to / a) as usize, (from / a) as usize);
        // A windowed sinc that lets through 90% of what the new rate can carry, and 80 dB less of what
        // would come back as a false tone.
        let (highest, beta) = (f64::from(to) / f64::from(from) / 2.0, 7.857);
        let cutoff = highest * 0.95;
        let half = (72.0 / (2.285 * std::f64::consts::TAU * highest * 0.1) / 2.0).ceil() as usize;
        let bessel = |x: f64| {
            let (mut sum, mut term) = (1.0, 1.0);
            for k in 1..40 {
                term *= (x / 2.0 / f64::from(k)).powi(2);
                sum += term;
            }
            sum
        };
        let filters = (0..up)
            .map(|phase| {
                let weights: Vec<f64> = (0..=2 * half)
                    .map(|i| {
                        let t = i as f64 - half as f64 - phase as f64 / up as f64;
                        let x = std::f64::consts::TAU * cutoff * t;
                        let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                        let edge = (1.0 - (t / (half + 1) as f64).powi(2)).max(0.0);
                        sinc * bessel(beta * edge.sqrt())
                    })
                    .collect();
                let sum: f64 = weights.iter().sum();
                weights.iter().map(|w| (w / sum) as f32).collect()
            })
            .collect();
        Resampler { up, down, filters, input: vec![0.0; half], phase: 0, half }
    }

    /// The new samples that these make possible, little-endian.
    pub fn push(&mut self, samples: &[f32]) -> Vec<u8> {
        self.input.extend_from_slice(samples);
        let (mut out, mut at) = (Vec::new(), 0);
        while let Some(input) = self.input.get(at..at + 2 * self.half + 1) {
            let sum: f32 = input.iter().zip(&self.filters[self.phase]).map(|(a, b)| a * b).sum();
            out.extend_from_slice(&((sum * 32_768.0).round() as i16).to_le_bytes()); // `as` keeps it in range
            self.phase += self.down;
            at += self.phase / self.up;
            self.phase %= self.up;
        }
        self.input.drain(..at.min(self.input.len()));
        out
    }

    /// What is left at the end.
    pub fn finish(&mut self) -> Vec<u8> {
        self.push(&vec![0.0; self.half])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hertz: f32, piece: usize) -> Vec<f32> {
        let wave = |i: i32| (f64::from(i) * f64::from(hertz) / 44_100.0 * std::f64::consts::TAU).sin() * 0.5;
        let samples: Vec<f32> = (0..44_100).map(|i| wave(i) as f32).collect();
        let mut resampler = Resampler::new(44_100, RATE);
        let mut out: Vec<u8> = samples.chunks(piece).flat_map(|c| resampler.push(c)).collect();
        out.extend(resampler.finish());
        out.as_chunks().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0).collect()
    }

    #[test]
    fn a_lower_rate_sounds_the_same() {
        let whole = tone(1_000.0, 44_100);
        assert_eq!(whole.len(), 24_000);
        assert_eq!(whole, tone(1_000.0, 7), "the size of the pieces makes no difference");
        let peak = |s: &[f32]| s[1_000..23_000].iter().fold(0f32, |a, b| a.max(b.abs()));
        for (i, s) in whole.iter().enumerate().skip(1_000).take(22_000) {
            let expected = (i as f32 / 24.0 * std::f32::consts::TAU).sin() * 0.5;
            assert!((s - expected).abs() < 0.002, "sample {i} is {s}, not {expected}");
        }
        assert!((peak(&tone(10_000.0, 512)) - 0.5).abs() < 0.01);
        // 13 kHz doesn't fit in 24 kHz, and would come back as 11.
        assert!(peak(&tone(13_000.0, 512)) < 0.0002);
    }

    fn wav(kind: u16, channels: u16, bits: u16, body: &[u8]) -> Vec<u8> {
        let mut out = wav_file(body, 16_000);
        out[20..22].copy_from_slice(&kind.to_le_bytes());
        out[22..24].copy_from_slice(&channels.to_le_bytes());
        out[34..36].copy_from_slice(&bits.to_le_bytes());
        out
    }

    #[test]
    fn sixteen_bit_mono_is_unchanged() {
        let sound = Sound { rate: 44_100, samples: vec![0, 1, -1, i16::MAX, i16::MIN, 1234] };
        assert_eq!(read_wav(&sound.to_wav()).unwrap(), sound);
    }

    #[test]
    fn other_formats() {
        let floats: Vec<u8> = [0.5f32, -0.5, 9.0, 9.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        assert_eq!(read_wav(&wav(3, 2, 32, &floats)).unwrap().samples, [0, i16::MAX]);
        let s24 = [0u8, 0, 0x40, 0, 0, 0xc0];
        assert_eq!(read_wav(&wav(1, 1, 24, &s24)).unwrap().samples, [0x4000, -0x4000]);
    }

    #[test]
    fn unknown_length_and_damage() {
        let mut streamed = wav_file(&[1, 0, 2, 0], 24_000);
        streamed[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(read_wav(&streamed).unwrap().samples, [1, 2]);
        for cut in 0..44 {
            assert!(read_wav(&streamed[..cut]).is_err(), "cut at {cut}");
        }
        assert!(read_wav(b"ID3 this is an mp3 file").is_err());
        assert!(read_wav(&wav(1, 0, 16, &[0, 0])).is_err());
        assert!(read_wav(&wav(6, 1, 8, &[0, 0])).is_err());
    }
}
