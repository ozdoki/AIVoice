pub mod types;
#[cfg(target_os = "windows")]
pub mod wasapi;

pub use types::{AudioChunk, AudioDeviceInfo, AudioInput, CapturedAudio};

/// 指定したデバイス ID（省略時はデフォルトデバイス）で録音入力を生成する。
/// level_tx を渡すと録音ループから RMS レベル（0.0–1.0）が送信される。
pub fn new_input(
    device_id: Option<&str>,
    level_tx: Option<tokio::sync::mpsc::UnboundedSender<f32>>,
    chunk_tx: Option<tokio::sync::mpsc::UnboundedSender<AudioChunk>>,
    wav_path: Option<std::path::PathBuf>,
) -> std::sync::Arc<dyn AudioInput> {
    new_input_guarded(device_id, level_tx, chunk_tx, wav_path, None)
}

pub(crate) fn new_input_guarded(
    device_id: Option<&str>,
    level_tx: Option<tokio::sync::mpsc::UnboundedSender<f32>>,
    chunk_tx: Option<tokio::sync::mpsc::UnboundedSender<AudioChunk>>,
    wav_path: Option<std::path::PathBuf>,
    ptt_held: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> std::sync::Arc<dyn AudioInput> {
    #[cfg(target_os = "windows")]
    return std::sync::Arc::new(wasapi::WasapiInput {
        device_id: device_id.map(|s| s.to_string()),
        level_tx,
        chunk_tx,
        wav_path,
        ptt_held,
    });
    #[cfg(not(target_os = "windows"))]
    {
        let _ = device_id;
        let _ = level_tx;
        let _ = chunk_tx;
        let _ = wav_path;
        let _ = ptt_held;
        return std::sync::Arc::new(types::UnsupportedAudioInput);
    }
}
