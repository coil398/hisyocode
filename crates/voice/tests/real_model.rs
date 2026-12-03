//! 実際のモデルで文字起こしする。ネットワークと WAV が要るので既定では走らせない。
//! `HISYOCODE_VOICE_WAV=/path/to/mono16.wav cargo test -p hisyocode-voice -- --ignored --nocapture`

use hisyocode_voice::{model, record::resample, transcribe, Size};
use std::sync::Arc;

#[test]
#[ignore]
fn transcribes_a_spoken_wav_with_the_downloaded_model() {
    let wav = std::env::var("HISYOCODE_VOICE_WAV").expect("HISYOCODE_VOICE_WAV");
    let bytes = std::fs::read(wav).unwrap();
    let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let pcm: Vec<f32> = bytes[44..].chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0).collect();
    let pcm = resample(&pcm, rate);
    let home = std::env::temp_dir().join(format!("hisyocode-voice-real-{}", std::process::id()));
    let progress = Arc::new(model::Progress::default());
    model::download(&home, Size::Tiny, &progress).unwrap();
    assert!(Size::Tiny.installed(&home));
    let language = std::env::var("HISYOCODE_VOICE_LANG").unwrap_or_else(|_| "en".into());
    let started = std::time::Instant::now();
    let text = transcribe(&home, Size::Tiny, &pcm, &language, "").unwrap();
    println!("text={text:?} elapsed={:?}", started.elapsed());
    assert!(!text.trim().is_empty());
    let _ = std::fs::remove_dir_all(&home);
}
