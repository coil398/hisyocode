//! マイクの録音。16kHz のモノラルに揃えて返す。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

pub const SAMPLE_RATE: u32 = 16_000;

/// 録音中のハンドル。`finish` で止めて音声を受け取る。
pub struct Recorder {
    stop: Sender<()>,
    done: Receiver<Vec<f32>>,
}

impl Recorder {
    pub fn start() -> Result<Self, String> {
        let (stop, stopped) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        // cpal の入力ストリームはスレッドをまたげないので、専用のスレッドで持つ。
        std::thread::spawn(move || {
            let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
            match open(&samples) {
                Ok((stream, rate)) => {
                    let _ = ready_tx.send(Ok(()));
                    let _ = stopped.recv();
                    drop(stream);
                    let raw = std::mem::take(&mut *samples.lock().unwrap_or_else(|error| error.into_inner()));
                    let _ = done_tx.send(resample(&raw, rate));
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
        });
        ready.recv().map_err(|_| "録音を始められませんでした".to_owned())??;
        Ok(Self { stop, done })
    }

    pub fn finish(self) -> Result<Vec<f32>, String> {
        let _ = self.stop.send(());
        self.done.recv().map_err(|_| "録音を取り出せませんでした".into())
    }
}

fn open(samples: &Arc<Mutex<Vec<f32>>>) -> Result<(cpal::Stream, u32), String> {
    let device = cpal::default_host().default_input_device().ok_or("マイクが見つかりませんでした")?;
    let supported = device.default_input_config().map_err(|error| format!("マイクを開けませんでした（{error}）"))?;
    let rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.clone().into();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, samples, channels),
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, samples, channels),
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, samples, channels),
        _ => return Err("このマイクの形式には対応できませんでした".into()),
    }?;
    stream.play().map_err(|error| format!("マイクを開けませんでした（{error}）"))?;
    Ok((stream, rate))
}

fn build<T>(
    device: &cpal::Device, config: &cpal::StreamConfig, samples: &Arc<Mutex<Vec<f32>>>, channels: usize,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let samples = Arc::clone(samples);
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                let mut buffer = samples.lock().unwrap_or_else(|error| error.into_inner());
                buffer.extend(data.chunks(channels).map(|frame| {
                    frame.iter().map(|sample| f32::from_sample(*sample)).sum::<f32>() / channels as f32
                }));
            },
            |_| {},
            None,
        )
        .map_err(|error| format!("マイクを開けませんでした（{error}）"))
}

/// 線形補間で 16kHz にする。
pub fn resample(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == SAMPLE_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let step = rate as f64 / SAMPLE_RATE as f64;
    let len = (samples.len() as f64 / step) as usize;
    (0..len)
        .map(|index| {
            let at = index as f64 * step;
            let low = at as usize;
            let high = (low + 1).min(samples.len() - 1);
            let fraction = (at - low as f64) as f32;
            samples[low] * (1.0 - fraction) + samples[high] * fraction
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_to_sixteen_kilohertz() {
        let one_second: Vec<f32> = (0..48_000).map(|index| (index as f32 / 48_000.0).sin()).collect();
        let out = resample(&one_second, 48_000);
        assert_eq!(out.len(), 16_000);
        assert_eq!(resample(&out, 16_000), out);
    }
}
