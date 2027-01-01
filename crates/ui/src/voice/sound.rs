//! What the microphone hears as the WAV file that the daemon takes, made while it is recorded:
//! ten minutes as the browser has them would be six times as large.

use protocol::{MAX_VOICE_SECONDS, VOICE_RATE};

const HEADER: usize = 44;
const MINUTE: usize = 60 * VOICE_RATE as usize * 2;
const MOST: usize = HEADER + MAX_VOICE_SECONDS as usize * VOICE_RATE as usize * 2;
/// So many samples give one level for the meter: a tenth of a second.
const LEVEL_SAMPLES: u32 = VOICE_RATE / 10;

pub struct Sound {
    resampler: Resampler,
    file: Vec<u8>,
    power: f32,
    counted: u32,
}

impl Sound {
    /// `rate` is that of the samples to come.
    pub fn new(rate: f32) -> Self {
        Self {
            resampler: Resampler::new(f64::from(rate), f64::from(VOICE_RATE)),
            file: vec![0; HEADER],
            power: 0.0,
            counted: 0,
        }
    }

    /// Calls `level` with how loud each tenth of a second was, from 0 to 1.
    pub fn push(&mut self, samples: &[f32], mut level: impl FnMut(f32)) {
        let Self {
            resampler,
            file,
            power,
            counted,
        } = self;
        resampler.push(samples, |sample| {
            if file.len() >= MOST {
                return;
            }
            // A vector that doubles would take twice the memory for a moment.
            if file.capacity() < file.len() + 2 {
                file.reserve_exact(MINUTE);
            }
            let sample = sample.clamp(-1.0, 1.0);
            let value = (sample * f32::from(i16::MAX)).round() as i16;
            file.extend_from_slice(&value.to_le_bytes());
            *power += sample * sample;
            *counted += 1;
            if *counted == LEVEL_SAMPLES {
                level(loudness((*power / LEVEL_SAMPLES as f32).sqrt()));
                (*power, *counted) = (0.0, 0);
            }
        });
    }

    pub fn is_full(&self) -> bool {
        self.file.len() >= MOST
    }

    pub fn millis(&self) -> u32 {
        let samples = (self.file.len() - HEADER) / 2;
        (samples as u64 * 1000 / u64::from(VOICE_RATE)) as u32
    }

    /// The whole file.
    pub fn finish(mut self) -> Vec<u8> {
        let rest = vec![0.0; self.resampler.reach.ceil() as usize + 1];
        self.push(&rest, |_| {});
        let header = header(self.file.len() - HEADER);
        self.file[..HEADER].copy_from_slice(&header);
        self.file
    }
}

/// From what is as good as silence to loud speech near the microphone, as the ear has it.
fn loudness(amplitude: f32) -> f32 {
    const QUIET_DB: f32 = -56.0;
    const LOUD_DB: f32 = -14.0;
    let db = 20.0 * amplitude.max(1e-6).log10();
    ((db - QUIET_DB) / (LOUD_DB - QUIET_DB)).clamp(0.0, 1.0)
}

/// Of a WAV file with one channel of 16 bits and `length` bytes of sound.
fn header(length: usize) -> [u8; HEADER] {
    let length = length as u32;
    let mut header = [0; HEADER];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        header[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
    };
    put(b"RIFF");
    put(&(length + HEADER as u32 - 8).to_le_bytes());
    put(b"WAVEfmt ");
    put(&16_u32.to_le_bytes());
    put(&1_u16.to_le_bytes());
    put(&1_u16.to_le_bytes());
    put(&VOICE_RATE.to_le_bytes());
    put(&(VOICE_RATE * 2).to_le_bytes());
    put(&2_u16.to_le_bytes());
    put(&16_u16.to_le_bytes());
    put(b"data");
    put(&length.to_le_bytes());
    header
}

/// Changes the rate of a stream with a windowed sinc. Leaving samples out would fold what lies
/// above the new rate into the speech.
struct Resampler {
    /// Input samples for one of the output.
    step: f64,
    /// How far the filter looks to each side, in input samples.
    reach: f64,
    /// One side of the filter, `DETAIL` values for each input sample.
    filter: Vec<f32>,
    /// Input that is still needed.
    input: Vec<f32>,
    /// Where the next output sample lies in `input`.
    at: f64,
}

impl Resampler {
    const DETAIL: f64 = 64.0;
    const CROSSINGS: f64 = 16.0;

    fn new(from: f64, to: f64) -> Self {
        let step = from / to;
        // Of the input's rate, a little below the limit, as no filter is a wall.
        let cutoff = 0.94 * (to / from).min(1.0);
        let reach = Self::CROSSINGS / cutoff;
        let filter = (0..=(reach * Self::DETAIL) as usize + 1).map(|i| {
            let distance = i as f64 / Self::DETAIL;
            let x = std::f64::consts::PI * distance;
            let sinc = match i {
                0 => cutoff,
                _ => (x * cutoff).sin() / x,
            };
            let window = match distance < reach {
                true => 0.5 + 0.5 * (x / reach).cos(),
                false => 0.0,
            };
            (sinc * window) as f32
        });
        Self {
            step,
            reach,
            filter: filter.collect(),
            input: vec![0.0; reach.ceil() as usize],
            at: reach.ceil(),
        }
    }

    fn push(&mut self, samples: &[f32], mut out: impl FnMut(f32)) {
        if self.step == 1.0 {
            return samples.iter().copied().for_each(out);
        }
        self.input.extend_from_slice(samples);
        while self.at + self.reach < self.input.len() as f64 {
            let first = (self.at - self.reach).ceil().max(0.0) as usize;
            let last = (self.at + self.reach).floor() as usize;
            let around = self.input[first..=last].iter().enumerate();
            out(around
                .map(|(i, sample)| {
                    let distance = ((first + i) as f64 - self.at).abs();
                    sample * self.filter[(distance * Self::DETAIL).round() as usize]
                })
                .sum());
            self.at += self.step;
        }
        let done = ((self.at - self.reach).floor().max(0.0) as usize).min(self.input.len());
        self.input.drain(..done);
        self.at -= done as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frequency: f64, rate: f64, seconds: f64) -> Vec<f32> {
        let sample = |i| (std::f64::consts::TAU * frequency * f64::from(i) / rate).sin() as f32;
        (0..(rate * seconds) as i32)
            .map(|i| 0.5 * sample(i))
            .collect()
    }

    fn recorded(samples: &[f32], rate: f32) -> Vec<i16> {
        let mut sound = Sound::new(rate);
        // Browsers hand over blocks of any size.
        samples
            .chunks(777)
            .for_each(|chunk| sound.push(chunk, |_| {}));
        let file = sound.finish();
        let (sound, rest) = file[HEADER..].as_chunks::<2>();
        assert!(rest.is_empty());
        sound.iter().map(|b| i16::from_le_bytes(*b)).collect()
    }

    fn strength(samples: &[i16]) -> f64 {
        let middle = &samples[1_000..samples.len() - 1_000];
        let power: f64 = middle.iter().map(|s| f64::from(*s).powi(2)).sum();
        (power / middle.len() as f64).sqrt() / f64::from(i16::MAX)
    }

    #[test]
    fn a_file_names_its_format_and_length() {
        let mut sound = Sound::new(16_000.0);
        sound.push(&[0.0, 0.5, -1.0, 7.0], |_| {});
        let file = sound.finish();
        let word = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
        assert_eq!(&file[..4], b"RIFF");
        assert_eq!(word(4) as usize, file.len() - 8);
        assert_eq!(&file[8..16], b"WAVEfmt ");
        assert_eq!((word(16), word(20)), (16, 0x0001_0001));
        assert_eq!(
            (word(24), word(28), word(32)),
            (16_000, 32_000, 0x0010_0002)
        );
        assert_eq!(&file[36..40], b"data");
        assert_eq!(word(40) as usize, file.len() - HEADER);
        let samples = file[HEADER..].as_chunks::<2>().0;
        let samples: Vec<_> = samples.iter().map(|b| i16::from_le_bytes(*b)).collect();
        // Too loud is as loud as can be.
        assert_eq!(samples[..4], [0, 16_384, -32_767, 32_767]);
    }

    #[test]
    fn every_rate_keeps_speech_and_its_length() {
        for rate in [16_000.0, 24_000.0, 44_100.0, 48_000.0, 96_000.0] {
            let samples = recorded(&tone(1_000.0, rate, 1.0), rate as f32);
            assert!(
                samples.len().abs_diff(16_000) < 80,
                "{rate}: {}",
                samples.len()
            );
            let strength = strength(&samples);
            assert!((strength - 0.3535).abs() < 0.005, "{rate}: {strength}");
            let rising = samples.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
            assert!(rising.abs_diff(1_000) < 3, "{rate}: {rising}");
        }
    }

    #[test]
    fn what_16_khz_cannot_hold_is_not_folded_into_the_speech() {
        for frequency in [9_500.0, 12_000.0, 15_000.0, 20_000.0] {
            let samples = recorded(&tone(frequency, 48_000.0, 1.0), 48_000.0);
            assert!(strength(&samples) < 0.002, "{frequency}");
        }
    }

    #[test]
    fn it_ends_at_the_longest_recording() {
        let mut sound = Sound::new(16_000.0);
        let minute = vec![0.1; 60 * 16_000];
        for _ in 0..MAX_VOICE_SECONDS / 60 {
            assert!(!sound.is_full());
            sound.push(&minute, |_| {});
        }
        assert!(sound.is_full());
        sound.push(&minute, |_| {});
        assert_eq!(sound.millis(), MAX_VOICE_SECONDS * 1000);
        assert!(sound.finish().len() <= protocol::MAX_VOICE_BYTES);
    }

    #[test]
    fn the_meter_shows_silence_speech_and_noise() {
        let mut levels = Vec::new();
        let mut sound = Sound::new(16_000.0);
        for amplitude in [0.0, 0.03, 1.0] {
            let block = vec![amplitude; LEVEL_SAMPLES as usize];
            sound.push(&block, |level| levels.push(level));
        }
        assert_eq!(levels.len(), 3);
        assert_eq!((levels[0], levels[2]), (0.0, 1.0));
        assert!((0.4..0.8).contains(&levels[1]), "{levels:?}");
    }
}
