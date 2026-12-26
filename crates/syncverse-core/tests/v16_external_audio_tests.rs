//! Deterministic integration tests for `syncverse_core::external_audio`:
//! - Sibling external audio track auto-scanner (`scan_external_audio_tracks`)
//! - Synchronized `ExternalAudioSource` demux/decode, seeking, EOF recovery, live output-mode
//!   switching, sample-rate switching, and error handling.

use std::f32::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use syncverse_codecs::audio::AudioOutputMode;
use syncverse_core::external_audio::{
    scan_external_audio_tracks, ExternalAudioError, ExternalAudioSource, EXTERNAL_AUDIO_EXTENSIONS,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

/// RAII temporary directory cleaned up automatically on drop.
struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v16_ext_audio_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Synthesizes a standards-compliant RIFF/WAVE 16-bit PCM audio file with distinct stereo
/// sine tones (440 Hz left, 880 Hz right) and writes it to `path`.
fn write_synthetic_wav(path: &Path, sample_rate: u32, channels: u16, duration_secs: f64) {
    let total_frames = (sample_rate as f64 * duration_secs).round() as usize;
    let bits_per_sample: u16 = 16;
    let bytes_per_sample = (bits_per_sample / 8) as usize;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_size = (total_frames * usize::from(channels) * bytes_per_sample) as u32;
    let riff_chunk_size = 36 + data_size;

    let mut buf = Vec::with_capacity(44 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_chunk_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");

    // fmt subchunk
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());

    // data subchunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    for frame_idx in 0..total_frames {
        let t = frame_idx as f32 / sample_rate as f32;
        for ch in 0..channels {
            let freq = if ch == 0 { 440.0 } else { 880.0 };
            let sample = (TAU * freq * t).sin() * 0.5;
            let s16 = (sample * i16::MAX as f32).round() as i16;
            buf.extend_from_slice(&s16.to_le_bytes());
        }
    }

    fs::write(path, &buf).expect("write synthetic WAV file");
}

#[test]
fn test_scan_external_audio_tracks_matches_siblings_and_filters_unrelated() {
    let dir = TempTestDir::new("scanner");
    let media_path = dir.path().join("Movie.mkv");
    fs::write(&media_path, b"dummy video").unwrap();

    // Matching sibling external audio files
    let en_mka = dir.path().join("Movie.en.mka");
    let commentary_flac = dir.path().join("Movie.commentary.flac");
    let jpn_opus = dir.path().join("Movie_jpn.opus");
    let en_commentary_ac3 = dir.path().join("Movie.en.directors_cut.ac3");
    let exact_wav = dir.path().join("Movie.wav");
    let upper_ext = dir.path().join("Movie - Bonus.FLAC");

    for path in [
        &en_mka,
        &commentary_flac,
        &jpn_opus,
        &en_commentary_ac3,
        &exact_wav,
        &upper_ext,
    ] {
        fs::write(path, b"dummy audio").unwrap();
    }

    // Unrelated or non-audio files that MUST be ignored
    fs::write(dir.path().join("Movie2.flac"), b"false prefix").unwrap();
    fs::write(dir.path().join("OtherMovie.en.mka"), b"unrelated").unwrap();
    fs::write(dir.path().join("Movie.en.srt"), b"subtitle").unwrap();
    fs::write(dir.path().join("Movie.txt"), b"notes").unwrap();
    fs::create_dir(dir.path().join("Movie.fr.ogg")).unwrap();

    let tracks = scan_external_audio_tracks(&media_path);
    assert_eq!(tracks.len(), 6, "unexpected scanned tracks: {tracks:#?}");

    // Verify deterministic filename sorting (case-insensitive alphabetical)
    let filenames: Vec<String> = tracks
        .iter()
        .map(|t| {
            t.path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut expected_sorted = vec![
        "Movie - Bonus.FLAC".to_string(),
        "Movie.commentary.flac".to_string(),
        "Movie.en.directors_cut.ac3".to_string(),
        "Movie.en.mka".to_string(),
        "Movie.wav".to_string(),
        "Movie_jpn.opus".to_string(),
    ];
    expected_sorted.sort_by_key(|s| s.to_ascii_lowercase());
    assert_eq!(filenames, expected_sorted);

    // Check extracted metadata per track
    let by_name = |name: &str| {
        tracks
            .iter()
            .find(|t| t.path.file_name().and_then(|n| n.to_str()) == Some(name))
            .unwrap_or_else(|| panic!("missing track {name} in {tracks:#?}"))
    };

    let t_en = by_name("Movie.en.mka");
    assert_eq!(t_en.language.as_deref(), Some("en"));
    assert_eq!(t_en.codec_hint, "MKA");
    assert!(
        t_en.label.contains("English"),
        "expected English label, got: {}",
        t_en.label
    );

    let t_comm = by_name("Movie.commentary.flac");
    assert_eq!(t_comm.language, None);
    assert_eq!(t_comm.codec_hint, "FLAC");
    assert!(
        t_comm.label.to_ascii_lowercase().contains("commentary"),
        "expected commentary label, got: {}",
        t_comm.label
    );

    let t_jpn = by_name("Movie_jpn.opus");
    assert_eq!(t_jpn.language.as_deref(), Some("ja"));
    assert_eq!(t_jpn.codec_hint, "OPUS");
    assert!(
        t_jpn.label.contains("Japanese"),
        "expected Japanese label, got: {}",
        t_jpn.label
    );

    let t_dir_cut = by_name("Movie.en.directors_cut.ac3");
    assert_eq!(t_dir_cut.language.as_deref(), Some("en"));
    assert_eq!(t_dir_cut.codec_hint, "AC3");
    assert!(
        t_dir_cut.label.contains("English")
            && t_dir_cut.label.to_ascii_lowercase().contains("directors"),
        "unexpected label: {}",
        t_dir_cut.label
    );

    let t_exact = by_name("Movie.wav");
    assert_eq!(t_exact.language, None);
    assert_eq!(t_exact.codec_hint, "WAV");
    assert!(t_exact.label.contains("WAV"));

    let t_bonus = by_name("Movie - Bonus.FLAC");
    assert_eq!(t_bonus.language, None);
    assert_eq!(t_bonus.codec_hint, "FLAC");
    assert!(t_bonus.label.contains("Bonus"));

    // Sanity check extension constant includes all expected formats
    for ext in [
        "mka", "flac", "aac", "m4a", "mp3", "opus", "ogg", "wav", "ac3", "dts", "eac3",
    ] {
        assert!(
            EXTERNAL_AUDIO_EXTENSIONS.contains(&ext),
            "missing extension {ext}"
        );
    }
}

#[test]
fn test_scan_external_audio_tracks_skips_self_and_handles_missing_dir() {
    let dir = TempTestDir::new("self_skip");
    let media_audio = dir.path().join("Song.flac");
    let sibling_audio = dir.path().join("Song.instrumental.opus");
    fs::write(&media_audio, b"primary audio").unwrap();
    fs::write(&sibling_audio, b"sibling audio").unwrap();

    let tracks = scan_external_audio_tracks(&media_audio);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].path, sibling_audio);
    assert_eq!(tracks[0].codec_hint, "OPUS");

    // Non-existent parent directory must fail gracefully with empty Vec
    let missing = dir.path().join("does_not_exist").join("Movie.mkv");
    assert!(scan_external_audio_tracks(&missing).is_empty());

    // Bare relative path with no parent directory must also return empty Vec gracefully
    assert!(scan_external_audio_tracks(Path::new("")).is_empty());
}

#[test]
fn test_external_audio_source_decode_seek_eof_and_output_mode_switch() {
    let dir = TempTestDir::new("engine");
    let wav_path = dir.path().join("Movie.en.wav");
    write_synthetic_wav(&wav_path, 48_000, 2, 2.0);

    let mut source =
        ExternalAudioSource::open(&wav_path, AudioOutputMode::Stereo, Some(48_000))
            .expect("open synthetic WAV");

    assert_eq!(source.path(), wav_path.as_path());
    assert!(
        (1950..=2050).contains(&source.duration_ms()),
        "expected ~2000ms duration, got {}ms",
        source.duration_ms()
    );
    assert_eq!(source.source_sample_rate(), 48_000);
    assert_eq!(source.source_channels(), 2);
    assert!(!source.is_eof());

    // Pull all stereo frames to EOF and verify monotonic PTS, valid bounds, and non-silent signal.
    let mut frame_count = 0usize;
    let mut total_sample_frames = 0usize;
    let mut prev_pts_ms = 0u64;
    let mut max_pts_ms = 0u64;
    let mut energy_sum = 0.0f64;

    while let Some(frame) = source.next_frame().expect("decode stereo frame") {
        assert_eq!(frame.sample_rate, 48_000);
        assert_eq!(frame.channels, 2);
        assert!(!frame.samples.is_empty());
        assert_eq!(frame.samples.len() % 2, 0);
        assert!(
            frame.pts_ms >= prev_pts_ms,
            "non-monotonic PTS: {} < {}",
            frame.pts_ms,
            prev_pts_ms
        );
        for &s in &frame.samples {
            assert!(s.is_finite() && (-1.0..=1.0).contains(&s));
            energy_sum += f64::from(s) * f64::from(s);
        }
        prev_pts_ms = frame.pts_ms;
        max_pts_ms = max_pts_ms.max(frame.pts_ms);
        total_sample_frames += frame.samples.len() / 2;
        frame_count += 1;
    }

    assert!(frame_count > 0, "expected decoded frames");
    assert!(source.is_eof(), "source must report EOF after draining");
    // Repeated calls at EOF remain clean Ok(None).
    assert!(source.next_frame().expect("post-EOF poll").is_none());
    assert!(
        (90_000..=100_000).contains(&total_sample_frames),
        "expected ~96,000 stereo sample frames, got {total_sample_frames}"
    );
    assert!(
        max_pts_ms >= 1800,
        "expected PTS to advance across 2s file, max_pts_ms={max_pts_ms}"
    );
    let rms = (energy_sum / (total_sample_frames * 2) as f64).sqrt();
    assert!(rms > 0.2, "expected audible sine wave energy, rms={rms}");

    // Seek from EOF back to 1000ms: must reset EOF and jump accurately.
    source.seek_ms(1000).expect("seek to 1000ms");
    assert!(!source.is_eof(), "seek must reset EOF flag");

    let post_seek_frame = source
        .next_frame()
        .expect("decode post-seek frame")
        .expect("frame expected after seeking to 1000ms");
    assert_eq!(post_seek_frame.channels, 2);
    assert_eq!(post_seek_frame.sample_rate, 48_000);
    assert!(
        (850..=1150).contains(&post_seek_frame.pts_ms),
        "expected post-seek PTS near 1000ms, got {}ms",
        post_seek_frame.pts_ms
    );

    // Live switch to Mono downmix mode.
    source.set_output_mode(AudioOutputMode::Mono);
    let mono_frame = source
        .next_frame()
        .expect("decode mono frame")
        .expect("frame expected in mono mode");
    assert_eq!(mono_frame.channels, 1);
    assert_eq!(mono_frame.sample_rate, 48_000);
    assert!(!mono_frame.samples.is_empty());
    assert!(
        mono_frame.samples.iter().any(|&s| s.abs() > 0.01),
        "expected non-silent mono downmix samples"
    );

    // Live switch target sample rate to 44.1 kHz, then back to native (None -> 48 kHz).
    source.set_target_sample_rate(Some(44_100));
    let resampled_frame = source
        .next_frame()
        .expect("decode 44.1kHz frame")
        .expect("frame expected at 44.1kHz");
    assert_eq!(resampled_frame.channels, 1);
    assert_eq!(resampled_frame.sample_rate, 44_100);
    assert!(!resampled_frame.samples.is_empty());

    source.set_target_sample_rate(None);
    let native_frame = source
        .next_frame()
        .expect("decode native rate frame")
        .expect("frame expected at native 48kHz");
    assert_eq!(native_frame.channels, 1);
    assert_eq!(native_frame.sample_rate, 48_000);

    // Seek back to 0ms and verify start of stream.
    source.seek_ms(0).expect("seek to 0ms");
    let start_frame = source
        .next_frame()
        .expect("decode frame at 0ms")
        .expect("frame expected at 0ms");
    assert!(
        start_frame.pts_ms <= 100,
        "expected PTS near 0ms, got {}ms",
        start_frame.pts_ms
    );
}

#[test]
fn test_external_audio_source_errors_on_missing_and_non_audio_files() {
    let dir = TempTestDir::new("errors");

    // 1. Missing file -> Demux error
    let missing_path = dir.path().join("missing.flac");
    let err = ExternalAudioSource::open(&missing_path, AudioOutputMode::Stereo, Some(48_000))
        .expect_err("missing file must error");
    assert!(
        matches!(err, ExternalAudioError::Demux(_)),
        "expected ExternalAudioError::Demux, got {err:?}"
    );

    // 2. Non-audio plain text file -> Demux error
    let bogus_path = dir.path().join("not_audio.flac");
    fs::write(&bogus_path, b"this is definitely not an audio container").unwrap();
    let err = ExternalAudioSource::open(&bogus_path, AudioOutputMode::Stereo, Some(48_000))
        .expect_err("corrupt non-audio file must error");
    assert!(
        matches!(err, ExternalAudioError::Demux(_)),
        "expected ExternalAudioError::Demux, got {err:?}"
    );

    // 3. Valid container with no audio stream (SRT/WebVTT subtitle parsed by FFmpeg) -> NoAudioStream
    let srt_path = dir.path().join("subtitles_only.srt");
    fs::write(
        &srt_path,
        "1\n00:00:01,000 --> 00:00:03,000\nHello external audio test!\n",
    )
    .unwrap();
    let err = ExternalAudioSource::open(&srt_path, AudioOutputMode::Stereo, Some(48_000))
        .expect_err("subtitle-only container must fail with NoAudioStream");
    assert!(
        matches!(err, ExternalAudioError::NoAudioStream(_)),
        "expected ExternalAudioError::NoAudioStream, got {err:?}"
    );
}
