//! The stream reader gives the audio of a compressed file as decoding it whole does, from its start
//! and from wherever a seek enters it.
//!
//! The files in `data/` are noise made for these tests (no encoder here): FFmpeg 4.4.2 with LAME, as
//! `ffmpeg -f lavfi -i "anoisesrc=d=1:c=pink:seed=7:a=0.5:r=22050" -ac 1 -b:a 32k noise-22050.mp3`
//! (and `-write_xing 0` for the one without a header).

use rawdawg_sampler::decode::decode_file;
use rawdawg_sampler::stream::{StreamReader, probe};
use std::path::{Path, PathBuf};

/// MP3 of each packet length, with the delay its header gives and with no header; one whose packets
/// are so short that they take their data from dozens before them; and a FLAC.
const FILES: [&str; 6] = ["noise-44100.mp3", "noise-22050.mp3", "noise-11025.mp3", "noise-24000-no-header.mp3", "noise-24000-8k.mp3", "noise-11025.flac"];

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)
}

/// A copy of the file `name` with `edit` made to its bytes, in a folder of its own for `test`.
fn edited(test: &str, name: &str, edit: impl FnOnce(&mut Vec<u8>)) -> PathBuf {
    let mut bytes = std::fs::read(data(name)).unwrap();
    edit(&mut bytes);
    let dir = std::env::temp_dir().join(format!("rawdawg-{test}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The next `n` frames, or as many as there are, asked for 511 at a time.
fn read(r: &mut StreamReader, n: usize) -> [Vec<f32>; 2] {
    let (mut left, mut right) = (vec![0.0; n], vec![0.0; n]);
    let mut done = 0;
    while done < n {
        let end = (done + 511).min(n);
        let got = r.read_into(&mut left[done..end], &mut right[done..end]).unwrap();
        if got == 0 {
            break;
        }
        done += got;
    }
    left.truncate(done);
    right.truncate(done);
    [left, right]
}

/// Issue #171: an MP3 at 24 kHz or lower was silent, as its first packet is only encoder delay,
/// and a packet with nothing to play was taken for the end of the file.
#[test]
fn a_compressed_file_streams_from_its_start_as_it_decodes_whole() {
    for name in FILES {
        let whole = decode_file(&data(name)).unwrap();
        let (left, right) = (&whole.channels[0], whole.channels.last().unwrap());
        assert!(left.iter().any(|x| x.abs() > 0.05), "{name}: sound");
        let info = probe(&data(name)).unwrap();
        assert_eq!((info.sample_rate, info.frames), (whole.sample_rate, left.len() as u64), "{name}");
        let mut r = StreamReader::open(&data(name)).unwrap();
        let streamed = read(&mut r, left.len() + 1000);
        assert_eq!(streamed[0].len(), left.len(), "{name}: frames");
        assert!(streamed[0] == *left && streamed[1] == *right, "{name}: the same audio");
        assert_eq!(r.cursor(), left.len() as u64, "{name}");
        // as the engine starts a clip
        r.seek(0).unwrap();
        assert!(read(&mut r, left.len())[0] == *left, "{name}: from a seek to the start");
    }
}

/// Every 97th frame, which falls everywhere in a packet, forwards and back in turns in one reader,
/// and the file's first and last frames: each seek gives what the file has from there.
fn check_seeks(path: &Path) {
    let name = path.file_name().unwrap().to_string_lossy();
    let whole = decode_file(path).unwrap();
    let (left, right) = (&whole.channels[0], whole.channels.last().unwrap());
    let frames = left.len();
    let mut r = StreamReader::open(path).unwrap();
    let steps: Vec<usize> = (0..frames).step_by(97).collect();
    let turns = steps.iter().zip(steps.iter().rev()).flat_map(|(a, b)| [*a, *b]);
    for at in turns.chain(0..20).chain(frames - 20..frames) {
        r.seek(at as u64).unwrap();
        assert_eq!(r.cursor(), at as u64, "{name}");
        let got = read(&mut r, 3000);
        let end = (at + 3000).min(frames);
        assert_eq!(got[0].len(), end - at, "{name}: frames from {at}");
        assert!(got[0] == left[at..end] && got[1] == right[at..end], "{name}: the file's audio from {at}");
        assert_eq!(r.cursor(), end as u64, "{name}");
    }
}

/// Issue #172: after a seek into an MP3 the first packet was decoded without the ones before it,
/// which it needs, and up to 18 ms of wrong audio were played. A FLAC that had been read stopped
/// soon after a seek into its first packet.
#[test]
fn a_seek_into_a_compressed_file_gives_the_files_audio_at_once() {
    for name in FILES {
        check_seeks(&data(name));
    }
}

/// An encoder that writes to a pipe cannot go back to store the length (review 6586330228).
#[test]
fn a_flac_that_does_not_say_its_length_seeks_like_one_that_does() {
    // the 36 bits of the length, after the rate, channels and bits of a sample
    let path = edited("no-length", "noise-11025.flac", |bytes| {
        bytes[21] &= 0xf0;
        bytes[22..26].fill(0);
    });
    assert_eq!(StreamReader::open(&path).unwrap().info.frames, 0, "no length");
    let whole = decode_file(&data("noise-11025.flac")).unwrap();
    assert_eq!(probe(&path).unwrap().frames, whole.channels[0].len() as u64, "counted");
    check_seeks(&path);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// What lies before frame 0 is not played, but the first packets that are need it. An encoder's own
/// delay is silence; here the header says it is longer, which hides some of the sound.
#[test]
fn a_seek_near_the_start_decodes_what_the_header_hides() {
    // 12 bits of delay and 12 of padding, 21 bytes into the encoder's tag
    let path = edited("hidden-start", "noise-22050.mp3", |bytes| {
        let trim = bytes.windows(4).position(|w| w == b"Lavf").unwrap() + 21;
        bytes[trim] = 0xff;
        bytes[trim + 1] |= 0xf0;
    });
    let whole = decode_file(&path).unwrap();
    let left = &whole.channels[0];
    let shown = decode_file(&data("noise-22050.mp3")).unwrap();
    assert_eq!(left[..1000], shown.channels[0][0xfff - 0x240..][..1000], "the start is hidden");
    let mut r = StreamReader::open(&path).unwrap();
    for at in 0..1200 {
        r.seek(at as u64).unwrap();
        assert!(read(&mut r, 2000)[0] == left[at..at + 2000], "the file's audio from {at}");
    }
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
