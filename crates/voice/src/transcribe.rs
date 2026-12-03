//! 端末内での文字起こし。モデルは取得済みのものを一度だけ読み込んで使い回す。

use candle_core::{Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::whisper::{self as m, audio, Config};
use std::path::Path;
use std::sync::Mutex;
use tokenizers::Tokenizer;

use crate::model::Size;

const LANGUAGES: [&str; 99] = [
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it", "id", "hi",
    "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur", "hr", "bg", "lt", "la",
    "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy",
    "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc", "ka", "be",
    "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl",
    "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw", "su",
];
const MAX_NEW_TOKENS: usize = 224;
/// 区間の長さ（秒）あたりに出す文字の数の上限。同じ語の繰り返しで長引かせない。
const TOKENS_PER_SECOND: usize = 12;
const MAX_PROMPT_TOKENS: usize = 100;
/// これより小さい音は無音として文字にしない。
const SILENCE_RMS: f32 = 0.003;

struct Engine {
    model: m::model::Whisper,
    tokenizer: Tokenizer,
    filters: Vec<f32>,
    device: Device,
    sot: u32,
    eot: u32,
    transcribe: u32,
    no_timestamps: u32,
    start_of_prev: Option<u32>,
    suppress: Tensor,
}

static ENGINE: Mutex<Option<(Size, Engine)>> = Mutex::new(None);

/// 16kHz のモノラル音声を文字にする。`language` が空なら言語を判定する。
pub fn transcribe(home: &Path, size: Size, pcm: &[f32], language: &str, vocabulary: &str) -> Result<String, String> {
    if rms(pcm) < SILENCE_RMS {
        return Ok(String::new());
    }
    let mut guard = ENGINE.lock().unwrap_or_else(|error| error.into_inner());
    if guard.as_ref().is_none_or(|(loaded, _)| *loaded != size) {
        *guard = Some((size, Engine::load(&size.dir(home)).map_err(|error| format!("モデルを読み込めませんでした（{error}）"))?));
    }
    let (_, engine) = guard.as_mut().ok_or("モデルがありません")?;
    engine.run(pcm, language, vocabulary).map_err(|error| format!("文字にできませんでした（{error}）"))
}

fn rms(pcm: &[f32]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    (pcm.iter().map(|sample| sample * sample).sum::<f32>() / pcm.len() as f32).sqrt()
}

type Res<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

impl Engine {
    fn load(dir: &Path) -> Res<Self> {
        let device = Device::Cpu;
        let config: Config = serde_json::from_slice(&std::fs::read(dir.join("config.json"))?)?;
        let tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))?;
        let vb = unsafe { VarBuilder::from_mmaped_safetensors(&[dir.join("model.safetensors")], m::DTYPE, &device)? };
        let token = |name: &str| tokenizer.token_to_id(name).ok_or_else(|| format!("トークン {name} がありません"));
        let sot = token(m::SOT_TOKEN)?;
        let suppress: Vec<f32> = (0..config.vocab_size as u32)
            .map(|id| if config.suppress_tokens.contains(&id) || id >= sot { f32::NEG_INFINITY } else { 0.0 })
            .collect();
        let suppress = Tensor::new(suppress.as_slice(), &device)?;
        let filters = mel_filters(config.num_mel_bins);
        Ok(Self {
            model: m::model::Whisper::load(&vb, config)?,
            sot,
            eot: token(m::EOT_TOKEN)?,
            transcribe: token(m::TRANSCRIBE_TOKEN)?,
            no_timestamps: token(m::NO_TIMESTAMPS_TOKEN)?,
            start_of_prev: tokenizer.token_to_id("<|startofprev|>"),
            tokenizer,
            filters,
            device,
            suppress,
        })
    }

    fn run(&mut self, pcm: &[f32], language: &str, vocabulary: &str) -> Res<String> {
        let n_mel = self.model.config.num_mel_bins;
        let mel = audio::pcm_to_mel(&self.model.config, pcm, &self.filters);
        let frames = mel.len() / n_mel;
        let mel = Tensor::from_vec(mel, (1, n_mel, frames), &self.device)?;
        let mut text = String::new();
        let mut seek = 0;
        while seek < frames {
            let size = (frames - seek).min(m::N_FRAMES);
            // 30 秒ごとの区間に音が無ければ飛ばす。
            let window = &pcm[(seek * m::HOP_LENGTH).min(pcm.len())..((seek + size) * m::HOP_LENGTH).min(pcm.len())];
            if rms(window) >= SILENCE_RMS {
                let segment = mel.narrow(2, seek, size)?;
                text.push_str(self.decode(&segment, language, vocabulary)?.trim());
            }
            seek += size;
        }
        Ok(text)
    }

    fn decode(&mut self, mel: &Tensor, language: &str, vocabulary: &str) -> Res<String> {
        let features = self.model.encoder.forward(mel, true)?;
        let language = match self.tokenizer.token_to_id(&format!("<|{language}|>")) {
            Some(id) if !language.is_empty() => id,
            _ => self.detect_language(&features)?,
        };
        let mut tokens = Vec::new();
        if let Some(prev) = self.start_of_prev.filter(|_| !vocabulary.trim().is_empty()) {
            let encoded = self.tokenizer.encode(format!(" {}", vocabulary.trim()), false)?;
            tokens.push(prev);
            tokens.extend(encoded.get_ids().iter().take(MAX_PROMPT_TOKENS));
        }
        tokens.extend([self.sot, language, self.transcribe, self.no_timestamps]);
        let prefix = tokens.len();
        let seconds = mel.dim(2)? / (m::SAMPLE_RATE / m::HOP_LENGTH);
        let limit = MAX_NEW_TOKENS.min(16 + seconds * TOKENS_PER_SECOND);
        for step in 0..limit {
            let input = Tensor::new(tokens.as_slice(), &self.device)?.unsqueeze(0)?;
            let hidden = self.model.decoder.forward(&input, &features, step == 0)?;
            let (_, length, _) = hidden.dims3()?;
            let logits = self.model.decoder.final_linear(&hidden.i((..1, length - 1..))?)?.i(0)?.i(0)?;
            let next = argmax(&logits.broadcast_add(&self.suppress)?.to_vec1::<f32>()?);
            if next == self.eot || tokens.len() >= self.model.config.max_target_positions {
                break;
            }
            tokens.push(next);
            if let Some(keep) = repeated_tail(&tokens[prefix..]) {
                tokens.truncate(prefix + keep);
                break;
            }
        }
        Ok(self.tokenizer.decode(&tokens[prefix..], true)?)
    }

    fn detect_language(&mut self, features: &Tensor) -> Res<u32> {
        let input = Tensor::new(&[self.sot], &self.device)?.unsqueeze(0)?;
        let hidden = self.model.decoder.forward(&input, features, true)?;
        let logits = self.model.decoder.final_linear(&hidden.i(..1)?)?.i(0)?.i(0)?.to_vec1::<f32>()?;
        LANGUAGES
            .iter()
            .filter_map(|code| self.tokenizer.token_to_id(&format!("<|{code}|>")))
            .max_by(|a, b| logits[*a as usize].total_cmp(&logits[*b as usize]))
            .ok_or_else(|| "言語を判定できません".into())
    }
}

/// 同じ並びが続けて繰り返されたら、最初の一回分までの長さを返す。
fn repeated_tail(tokens: &[u32]) -> Option<usize> {
    (1..=16).find_map(|size| {
        let times = if size == 1 { 6 } else { 4 };
        let tail = tokens.len().checked_sub(size * times)?;
        let block = &tokens[tokens.len() - size..];
        tokens[tail..].chunks(size).all(|chunk| chunk == block).then_some(tail + size)
    })
}

fn argmax(values: &[f32]) -> u32 {
    values.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map_or(0, |(index, _)| index as u32)
}

/// Whisper が使うメルフィルタ（Slaney 方式、n_fft 400、16kHz）。
fn mel_filters(n_mels: usize) -> Vec<f32> {
    let (n_fft, rate) = (m::N_FFT, m::SAMPLE_RATE as f64);
    let bins = n_fft / 2 + 1;
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let log_step = (6.4f64).ln() / 27.0;
    let to_mel = |hz: f64| if hz >= min_log_hz { min_log_mel + (hz / min_log_hz).ln() / log_step } else { hz / f_sp };
    let to_hz = |mel: f64| if mel >= min_log_mel { min_log_hz * (log_step * (mel - min_log_mel)).exp() } else { f_sp * mel };
    let (low, high) = (to_mel(0.0), to_mel(rate / 2.0));
    let points: Vec<f64> = (0..n_mels + 2).map(|i| to_hz(low + (high - low) * i as f64 / (n_mels + 1) as f64)).collect();
    let mut filters = vec![0f32; n_mels * bins];
    for mel in 0..n_mels {
        let norm = 2.0 / (points[mel + 2] - points[mel]);
        for bin in 0..bins {
            let freq = bin as f64 * rate / n_fft as f64;
            let rising = (freq - points[mel]) / (points[mel + 1] - points[mel]);
            let falling = (points[mel + 2] - freq) / (points[mel + 2] - points[mel + 1]);
            filters[mel * bins + bin] = (rising.min(falling).max(0.0) * norm) as f32;
        }
    }
    filters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mel_filters_cover_the_spectrum_without_overlap_gaps() {
        let filters = mel_filters(80);
        assert_eq!(filters.len(), 80 * 201);
        assert!(filters.iter().all(|weight| *weight >= 0.0));
        // どのフィルタにも重みがある。
        for mel in 0..80 {
            assert!(filters[mel * 201..(mel + 1) * 201].iter().any(|weight| *weight > 0.0), "{mel}");
        }
    }

    #[test]
    fn repeated_tails_are_cut_to_one_copy() {
        assert_eq!(repeated_tail(&[1, 2, 3, 4, 5, 4, 5, 4, 5, 4, 5]), Some(5));
        assert_eq!(repeated_tail(&[9, 9, 9, 9, 9, 9]), Some(1));
        assert_eq!(repeated_tail(&[1, 2, 3, 4, 5, 6]), None);
    }

    #[test]
    fn silence_is_not_transcribed() {
        let home = std::env::temp_dir();
        assert_eq!(transcribe(&home, Size::Tiny, &vec![0.0; 16_000], "ja", "").unwrap(), "");
    }
}
