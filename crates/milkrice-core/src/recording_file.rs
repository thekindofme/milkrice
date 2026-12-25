//! Reading and writing the compressed files kept recordings are stored in. macOS uses AAC in
//! .m4a through the system's converter. Linux uses Opus in Ogg, which every desktop can play
//! without extra codecs (AAC needs a separately installed one).
use anyhow::{Context, Result};
use std::path::Path;

pub use imp::{decode_to_wav, encode, sample_rate, EXTENSION};

/// Bitrate for a 48 kHz stereo file (64 kbps per side).
pub const BITRATE: i32 = 128_000;

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::process::Command;

    pub const EXTENSION: &str = "m4a";

    fn convert(args: &[&str], src: &Path, dst: &Path) -> Result<()> {
        let status = Command::new("/usr/bin/afconvert").args(args).arg(src).arg(dst).status().context("running afconvert")?;
        anyhow::ensure!(status.success(), "could not convert {}", src.display());
        Ok(())
    }

    pub fn encode(wav: &Path, dst: &Path, bitrate: i32) -> Result<()> {
        convert(&["-f", "m4af", "-d", "aac", "-b", &bitrate.to_string()], wav, dst)
    }

    /// Decode any recording to 16-bit WAV, resampled when `rate` is given.
    pub fn decode_to_wav(src: &Path, dst: &Path, rate: Option<u32>) -> Result<()> {
        let fmt = match rate {
            Some(r) => format!("LEI16@{r}"),
            None => "LEI16".into(),
        };
        convert(&["-f", "WAVE", "-d", &fmt], src, dst)
    }

    pub fn sample_rate(path: &Path) -> Option<u32> {
        let out = Command::new("/usr/bin/afinfo").arg(path).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.trim_start().starts_with("Data format:"))?;
        line.split(',').find_map(|part| part.trim().strip_suffix(" Hz")?.trim().parse().ok())
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};
    use opus::{Application, Bitrate, Channels, Decoder, Encoder};
    use std::fs::File;
    use std::io::{BufReader, BufWriter, Write};

    pub const EXTENSION: &str = "opus";

    /// Positions in an Ogg Opus file always count at 48 kHz (RFC 7845).
    const OPUS_RATE: u32 = 48_000;
    /// Packets per second at 20 ms each. A page ends every second so seeking lands close.
    const PACKETS_PER_SEC: u64 = 50;
    /// The longest Opus packet is 120 ms.
    const MAX_FRAME: usize = OPUS_RATE as usize * 120 / 1000;
    const MAX_PACKET: usize = 4000;

    fn channels(n: usize) -> Result<Channels> {
        match n {
            1 => Ok(Channels::Mono),
            2 => Ok(Channels::Stereo),
            n => anyhow::bail!("{n}-channel recordings aren't supported"),
        }
    }

    pub fn encode(wav: &Path, dst: &Path, bitrate: i32) -> Result<()> {
        let mut reader = hound::WavReader::open(wav)?;
        let spec = reader.spec();
        let ch = spec.channels as usize;
        let scale = (OPUS_RATE / spec.sample_rate) as u64;
        let mut enc = Encoder::new(spec.sample_rate, channels(ch)?, Application::Audio)?;
        enc.set_bitrate(Bitrate::Bits(bitrate))?;
        // The codec's own delay, which players skip.
        let pre_skip = enc.get_lookahead()? as u64 * scale;

        // One stream per file, so any serial number does.
        let serial = 1;
        let mut out = PacketWriter::new(BufWriter::new(File::create(dst)?));
        let mut head = b"OpusHead\x01".to_vec();
        head.push(ch as u8);
        head.extend((pre_skip as u16).to_le_bytes());
        head.extend(spec.sample_rate.to_le_bytes());
        head.extend([0, 0, 0]); // no gain, plain mono/stereo mapping
        out.write_packet(head, serial, PacketWriteEndInfo::EndPage, 0)?;
        let vendor = b"Milkrice";
        let mut tags = b"OpusTags".to_vec();
        tags.extend((vendor.len() as u32).to_le_bytes());
        tags.extend(vendor);
        tags.extend(0u32.to_le_bytes());
        out.write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)?;

        let frame = (spec.sample_rate as u64 / PACKETS_PER_SEC) as usize;
        let end = pre_skip + reader.duration() as u64 * scale;
        let packets = end.div_ceil(frame as u64 * scale).max(1);
        let mut samples = reader.samples::<i16>();
        let mut pcm = vec![0i16; frame * ch];
        for n in 1..=packets {
            for s in pcm.iter_mut() {
                // Silence past the end pushes the last samples out of the codec.
                *s = samples.next().transpose()?.unwrap_or(0);
            }
            let packet = enc.encode_vec(&pcm, MAX_PACKET)?;
            // The last position is the true end, so players drop the padding.
            let position = (n * frame as u64 * scale).min(end);
            let info = if n == packets {
                PacketWriteEndInfo::EndStream
            } else if n % PACKETS_PER_SEC == 0 {
                PacketWriteEndInfo::EndPage
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            out.write_packet(packet, serial, info, position)?;
        }
        out.into_inner().flush()?;
        Ok(())
    }

    /// Decode any recording to 16-bit WAV. `rate` is honoured for Opus files; a WAV keeps its own.
    pub fn decode_to_wav(src: &Path, dst: &Path, rate: Option<u32>) -> Result<()> {
        match src.extension().and_then(|e| e.to_str()) {
            Some("wav") => {
                std::fs::copy(src, dst)?;
                Ok(())
            }
            Some(EXTENSION) => decode_opus(src, dst, rate.unwrap_or(OPUS_RATE)),
            _ => anyhow::bail!("{} is in a format this computer can't decode", src.display()),
        }
    }

    fn decode_opus(src: &Path, dst: &Path, rate: u32) -> Result<()> {
        let mut packets = PacketReader::new(BufReader::new(File::open(src)?));
        let head = packets.read_packet_expected().context("reading the Opus header")?.data;
        anyhow::ensure!(head.starts_with(b"OpusHead") && head.len() >= 19, "not an Opus recording");
        let ch = head[9] as usize;
        let scale = (OPUS_RATE / rate) as u64;
        let mut skip = u16::from_le_bytes([head[10], head[11]]) as u64 / scale;
        let pre_skip = skip;
        packets.read_packet_expected().context("reading the Opus tags")?;

        let mut dec = Decoder::new(rate, channels(ch)?)?;
        let spec = hound::WavSpec { channels: ch as u16, sample_rate: rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut out = hound::WavWriter::create(dst, spec)?;
        let mut pcm = vec![0i16; MAX_FRAME * ch];
        let mut written = 0u64;
        while let Some(p) = packets.read_packet()? {
            let got = dec.decode(&p.data, &mut pcm, false)? as u64;
            let from = skip.min(got);
            skip -= from;
            let mut keep = got - from;
            if p.last_in_stream() {
                keep = keep.min((p.absgp_page() / scale).saturating_sub(pre_skip + written));
            }
            for s in &pcm[from as usize * ch..(from + keep) as usize * ch] {
                out.write_sample(*s)?;
            }
            written += keep;
        }
        out.finalize()?;
        Ok(())
    }

    pub fn sample_rate(path: &Path) -> Option<u32> {
        match path.extension()?.to_str()? {
            "wav" => Some(hound::WavReader::open(path).ok()?.spec().sample_rate),
            EXTENSION => Some(OPUS_RATE),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was recorded comes back at the same length, place and loudness.
    #[test]
    fn a_recording_survives_the_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (wav, file, back) = (dir.path().join("a.wav"), dir.path().join(format!("a.{EXTENSION}")), dir.path().join("b.wav"));
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        let frames = 48_000 * 2 + 1234;
        for i in 0..frames {
            let v = ((i as f32 * 0.06).sin() * 12_000.0) as i16;
            // A tone on the left only in the second second.
            w.write_sample(if (48_000..96_000).contains(&i) { v } else { 0 }).unwrap();
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
        encode(&wav, &file, BITRATE).unwrap();
        assert!(std::fs::metadata(&file).unwrap().len() < std::fs::metadata(&wav).unwrap().len() / 4);
        assert_eq!(sample_rate(&file), Some(48_000));
        decode_to_wav(&file, &back, None).unwrap();
        let mut r = hound::WavReader::open(&back).unwrap();
        assert!((r.duration() as i64 - frames as i64).abs() <= 2_400, "{} frames", r.duration());
        let s: Vec<f64> = r.samples::<i16>().map(|s| s.unwrap() as f64).collect();
        let rms = |from: usize, side: usize| {
            ((0..24_000).map(|i| s[(from + i) * 2 + side].powi(2)).sum::<f64>() / 24_000.0).sqrt()
        };
        assert!(rms(12_000, 0) < 200.0 && rms(60_000, 0) > 7_500.0 && rms(60_000, 1) < 1_000.0);
    }
}
