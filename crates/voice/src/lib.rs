//! アプリだけで使える音声入力。マイクの録音と端末内の文字起こし。

pub mod model;
pub mod record;
mod transcribe;

pub use model::Size;
pub use transcribe::transcribe;
