//! `mondomix-mp3`: encodes a WAV file to MP3 with LAME.
//!
//! MondoMix ships this small program next to the app and starts it as a
//! separate process (see `tm_core::engine::mp3`). It links LAME statically and
//! is therefore under the LGPL like LAME; the app itself never links LAME.
//!
//! The command line is a subset of the `lame` program's, so the app talks to it
//! the same way it talked to `lame.exe`:
//!
//! ```text
//! mondomix-mp3 [-b 320 --cbr | -V 0] [-q 0] [--tt TITLE] [--tc COMMENT] IN.wav OUT.mp3
//! mondomix-mp3 --version
//! ```
//!
//! Progress goes to stderr as `  done/total  (NN%)|`, separated by `\r`.
//! The output starts with an ID3v2.3 tag (title, comment, encoder), followed by
//! the LAME info frame (encoder delay and padding for gapless playback, seek
//! table for VBR) and the audio.

use std::ffi::CStr;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::process::ExitCode;

use mp3lame_sys as lame;

#[derive(Debug, Clone, PartialEq)]
enum Rate {
    /// constant bitrate in kbit/s
    Cbr(i32),
    /// VBR quality 0 (best) .. 9
    Vbr(f32),
}

#[derive(Debug, Clone, PartialEq)]
struct Opts {
    rate: Rate,
    quality: i32,
    title: String,
    comment: String,
    input: String,
    output: String,
}

#[derive(Debug, PartialEq)]
enum Cmd {
    Version,
    Encode(Opts),
}

fn parse_args(args: &[String]) -> Result<Cmd, String> {
    let mut bitrate: Option<i32> = None;
    let mut vbr: Option<f32> = None;
    let mut quality = 2;
    let mut title = String::new();
    let mut comment = String::new();
    let mut files: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--version" => return Ok(Cmd::Version),
            "-b" => bitrate = Some(value("-b")?.parse().map_err(|_| "-b: not a number")?),
            "-V" => vbr = Some(value("-V")?.parse().map_err(|_| "-V: not a number")?),
            "-q" => quality = value("-q")?.parse().map_err(|_| "-q: not a number")?,
            "--tt" => title = value("--tt")?,
            "--tc" => comment = value("--tc")?,
            // accepted for compatibility with lame's command line; we always
            // write ID3v2 only, with UTF-16 text
            "--cbr" | "--id3v2-only" | "--id3v2-utf16" => {}
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option {s}")),
            _ => files.push(a.clone()),
        }
    }
    let [input, output]: [String; 2] = files.try_into().map_err(|_| "expected an input WAV and an output MP3 file")?;
    let rate = match (vbr, bitrate) {
        (Some(v), _) => Rate::Vbr(v.clamp(0.0, 9.999)),
        (None, b) => Rate::Cbr(b.unwrap_or(320).clamp(32, 320)),
    };
    Ok(Cmd::Encode(Opts {
        rate,
        quality: quality.clamp(0, 9),
        title,
        comment,
        input,
        output,
    }))
}

fn lame_version() -> String {
    // SAFETY: LAME returns a pointer to a static NUL-terminated string.
    unsafe { CStr::from_ptr(lame::get_lame_version()) }.to_string_lossy().into_owned()
}

/// ID3v2.3 text as UTF-16 with BOM (encoding byte 1).
fn utf16(s: &str) -> Vec<u8> {
    let mut v = vec![0xFF, 0xFE];
    for u in s.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

fn frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(10 + body.len());
    f.extend_from_slice(id);
    f.extend_from_slice(&(body.len() as u32).to_be_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(body);
    f
}

fn text_frame(id: &[u8; 4], text: &str) -> Vec<u8> {
    let mut body = vec![1u8];
    body.extend(utf16(text));
    frame(id, &body)
}

/// ID3v2.3 tag with title (TIT2), comment (COMM) and encoder (TSSE).
fn id3v2(title: &str, comment: &str, encoder: &str) -> Vec<u8> {
    let mut frames = Vec::new();
    if !title.is_empty() {
        frames.extend(text_frame(b"TIT2", title));
    }
    if !comment.is_empty() {
        // encoding, language, empty description (BOM + terminator), text
        let mut body = vec![1u8];
        body.extend_from_slice(b"eng");
        body.extend(utf16(""));
        body.extend_from_slice(&[0, 0]);
        body.extend(utf16(comment));
        frames.extend(frame(b"COMM", &body));
    }
    frames.extend(text_frame(b"TSSE", encoder));
    let n = frames.len() as u32;
    let mut tag = b"ID3\x03\x00\x00".to_vec();
    // syncsafe size: 7 bits per byte
    tag.extend_from_slice(&[(n >> 21 & 0x7F) as u8, (n >> 14 & 0x7F) as u8, (n >> 7 & 0x7F) as u8, (n & 0x7F) as u8]);
    tag.extend(frames);
    tag
}

/// LAME encoder; closed on drop.
struct Encoder(lame::lame_t);

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by lame_init, closed exactly once.
        unsafe { lame::lame_close(self.0) };
    }
}

fn check(code: i32, what: &str) -> Result<i32, String> {
    if code < 0 {
        Err(format!("LAME {what} failed ({code})"))
    } else {
        Ok(code)
    }
}

const CHUNK: usize = 8192;

fn encode(o: &Opts, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    let mut reader = hound::WavReader::open(&o.input).map_err(|e| format!("{}: {e}", o.input))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels != 1 && channels != 2 {
        return Err(format!("{channels} channels: only mono and stereo are supported"));
    }
    let total = reader.duration() as u64;

    // SAFETY: plain LAME API calls on an encoder we own; buffers are sized as
    // LAME documents (1.25 × samples + 7200 bytes).
    let enc = Encoder(unsafe { lame::lame_init() });
    if enc.0.is_null() {
        return Err("LAME could not start".into());
    }
    unsafe {
        lame::lame_set_num_channels(enc.0, channels as i32);
        lame::lame_set_in_samplerate(enc.0, spec.sample_rate as i32);
        if channels == 1 {
            lame::lame_set_mode(enc.0, lame::MPEG_mode::MONO);
        }
        lame::lame_set_quality(enc.0, o.quality);
        lame::lame_set_write_id3tag_automatic(enc.0, 0);
        lame::lame_set_bWriteVbrTag(enc.0, 1);
        match o.rate {
            Rate::Cbr(kbps) => {
                lame::lame_set_VBR(enc.0, lame::vbr_mode::vbr_off);
                lame::lame_set_brate(enc.0, kbps);
            }
            Rate::Vbr(q) => {
                lame::lame_set_VBR(enc.0, lame::vbr_mode::vbr_default);
                lame::lame_set_VBR_quality(enc.0, q);
            }
        }
        check(lame::lame_init_params(enc.0), "setup")?;
    }

    let file = File::create(&o.output).map_err(|e| format!("{}: {e}", o.output))?;
    let mut out = BufWriter::new(file);
    let tag = id3v2(&o.title, &o.comment, &format!("MondoMix (LAME {})", lame_version()));
    out.write_all(&tag).map_err(|e| e.to_string())?;

    let scale = match spec.sample_format {
        hound::SampleFormat::Float => 1.0,
        hound::SampleFormat::Int => 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32,
    };
    let mut samples: Box<dyn Iterator<Item = Result<f32, hound::Error>>> = match spec.sample_format {
        hound::SampleFormat::Float => Box::new(reader.samples::<f32>()),
        hound::SampleFormat::Int => Box::new(reader.samples::<i32>().map(move |s| s.map(|v| v as f32 * scale))),
    };

    let mut left = Vec::with_capacity(CHUNK);
    let mut right = Vec::with_capacity(CHUNK);
    let mut mp3 = vec![0u8; CHUNK * 5 / 4 + 7200];
    let mut done = 0u64;
    loop {
        left.clear();
        right.clear();
        while left.len() < CHUNK {
            let Some(l) = samples.next() else { break };
            left.push(l.map_err(|e| e.to_string())?);
            if channels == 2 {
                let r = samples.next().ok_or("WAV ends in the middle of a frame")?;
                right.push(r.map_err(|e| e.to_string())?);
            }
        }
        if left.is_empty() {
            break;
        }
        let r = if channels == 2 { right.as_ptr() } else { left.as_ptr() };
        // SAFETY: left/right hold `left.len()` samples; mp3 is large enough.
        let n = check(
            unsafe {
                lame::lame_encode_buffer_ieee_float(enc.0, left.as_ptr(), r, left.len() as i32, mp3.as_mut_ptr(), mp3.len() as i32)
            },
            "encoding",
        )?;
        out.write_all(&mp3[..n as usize]).map_err(|e| e.to_string())?;
        done += left.len() as u64;
        progress(done, total);
    }
    // SAFETY: mp3 has room for the final frames (≥ 7200 bytes).
    let n = check(unsafe { lame::lame_encode_flush(enc.0, mp3.as_mut_ptr(), mp3.len() as i32) }, "flush")?;
    out.write_all(&mp3[..n as usize]).map_err(|e| e.to_string())?;

    // The first audio frame was a placeholder: replace it with the LAME info
    // frame (delay/padding for gapless playback, VBR seek table).
    let mut info = vec![0u8; 8192];
    // SAFETY: buffer of the given size.
    let n = unsafe { lame::lame_get_lametag_frame(enc.0, info.as_mut_ptr(), info.len()) };
    if n > 0 && n <= info.len() {
        out.seek(SeekFrom::Start(tag.len() as u64)).map_err(|e| e.to_string())?;
        out.write_all(&info[..n]).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(Cmd::Version) => {
            println!("MondoMix MP3 encoder {} (LAME {})", env!("CARGO_PKG_VERSION"), lame_version());
            ExitCode::SUCCESS
        }
        Ok(Cmd::Encode(o)) => {
            let mut last = u32::MAX;
            let mut err = std::io::stderr();
            let mut progress = |done: u64, total: u64| {
                let pct = if total > 0 { (done * 100 / total).min(100) as u32 } else { 0 };
                if pct != last {
                    last = pct;
                    let _ = write!(err, "\r  {done}/{total}  ({pct}%)|");
                }
            };
            match encode(&o, &mut progress) {
                Ok(()) => {
                    eprintln!();
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&o.output);
                    eprintln!("\nError: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("Error: {e}\nUsage: mondomix-mp3 [-b 320 --cbr | -V 0] [-q 0] [--tt TITLE] [--tc COMMENT] IN.wav OUT.mp3");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_lame_style_arguments() {
        let c = parse_args(&args(&["-b", "320", "--cbr", "-q", "0", "--id3v2-only", "--tt", "Mix", "--tc", "MondoMix", "a.wav", "b.mp3"]));
        assert_eq!(
            c,
            Ok(Cmd::Encode(Opts {
                rate: Rate::Cbr(320),
                quality: 0,
                title: "Mix".into(),
                comment: "MondoMix".into(),
                input: "a.wav".into(),
                output: "b.mp3".into(),
            }))
        );
        let Ok(Cmd::Encode(o)) = parse_args(&args(&["-V", "0", "a.wav", "b.mp3"])) else { panic!() };
        assert_eq!(o.rate, Rate::Vbr(0.0));
        assert_eq!(parse_args(&args(&["--version"])), Ok(Cmd::Version));
        assert!(parse_args(&args(&["a.wav"])).is_err());
        assert!(parse_args(&args(&["--bogus", "a.wav", "b.mp3"])).is_err());
        assert!(parse_args(&args(&["-b"])).is_err());
    }

    #[test]
    fn id3_tag_layout() {
        let t = id3v2("Mix ü", "", "enc");
        assert_eq!(&t[..6], b"ID3\x03\x00\x00");
        let size = (t[6] as usize) << 21 | (t[7] as usize) << 14 | (t[8] as usize) << 7 | t[9] as usize;
        assert_eq!(size, t.len() - 10);
        assert_eq!(&t[10..14], b"TIT2");
        let tit2 = u32::from_be_bytes(t[14..18].try_into().unwrap()) as usize;
        // encoding + BOM + 5 UTF-16 units
        assert_eq!(tit2, 1 + 2 + 10);
        assert_eq!(&t[20..23], &[1, 0xFF, 0xFE]);
        assert_eq!(&t[20 + tit2..24 + tit2], b"TSSE");
    }

    #[test]
    fn encodes_wav_with_info_frame() {
        let dir = std::env::temp_dir().join(format!("mondomix-mp3-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("in.wav");
        let mp3 = dir.join("out.mp3");
        let spec = hound::WavSpec { channels: 2, sample_rate: 44100, bits_per_sample: 24, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..44100 * 2 {
            let v = ((i as f32 * 440.0 * std::f32::consts::TAU / 44100.0).sin() * 4_000_000.0) as i32;
            w.write_sample(v).unwrap();
            w.write_sample(-v).unwrap();
        }
        w.finalize().unwrap();

        for rate in [Rate::Cbr(320), Rate::Vbr(0.0)] {
            let o = Opts {
                rate: rate.clone(),
                quality: 0,
                title: "Test".into(),
                comment: String::new(),
                input: wav.to_string_lossy().into(),
                output: mp3.to_string_lossy().into(),
            };
            let mut seen = Vec::new();
            encode(&o, &mut |d, t| seen.push((d, t))).unwrap();
            assert_eq!(seen.last(), Some(&(88200, 88200)));
            let bytes = std::fs::read(&mp3).unwrap();
            let tag_len = 10 + ((bytes[6] as usize) << 21 | (bytes[7] as usize) << 14 | (bytes[8] as usize) << 7 | bytes[9] as usize);
            // first audio frame right after the tag: sync word + Info/Xing header
            assert_eq!(bytes[tag_len], 0xFF, "{rate:?}");
            let first = &bytes[tag_len..tag_len + 400];
            let has = |m: &[u8]| first.windows(m.len()).any(|w| w == m);
            assert!(has(b"Info") || has(b"Xing"), "{rate:?}: no info frame");
            assert!(has(b"LAME"), "{rate:?}: no LAME extension (gapless)");
            // 2 s: CBR 320 ≈ 80 kB
            assert!(bytes.len() > 20_000 && bytes.len() < 120_000, "{rate:?}: {} bytes", bytes.len());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
