use anyhow::bail;
use std::{
    path::PathBuf,
    ptr::null_mut,
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::watch;
use windows::{
    core::GUID,
    Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        Media::Audio::{
            eCapture, eConsole, IAudioCaptureClient, IAudioClient3, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            WAVEFORMATEXTENSIBLE,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
                COINIT_MULTITHREADED,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
};

use super::types::{AudioChunk, AudioDeviceInfo, AudioInput, CapturedAudio};
use crate::recovery::WavRecorder;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// {00000001-0000-0010-8000-00AA00389B71}
const SUBTYPE_PCM: GUID = GUID::from_values(
    0x0000_0001,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

// {00000003-0000-0010-8000-00AA00389B71}
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_values(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

pub struct WasapiInput {
    pub device_id: Option<String>,
    pub level_tx: Option<tokio::sync::mpsc::UnboundedSender<f32>>,
    pub chunk_tx: Option<tokio::sync::mpsc::UnboundedSender<AudioChunk>>,
    pub wav_path: Option<PathBuf>,
    pub(crate) ptt_held: Option<Arc<AtomicBool>>,
}

impl AudioInput for WasapiInput {
    fn capture_blocking(&self, stop_rx: watch::Receiver<bool>) -> anyhow::Result<CapturedAudio> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let result = capture_inner(
            stop_rx,
            self.device_id.as_deref(),
            self.level_tx.clone(),
            self.chunk_tx.clone(),
            self.wav_path.clone(),
            self.ptt_held.as_deref(),
        );
        unsafe {
            CoUninitialize();
        }
        result
    }
}

/// 起動処理の最後に、初回のCOMオブジェクト生成だけをバックグラウンドで済ませる。
/// デバイスは取得せず、録音時は従来どおりその時点の設定で開く。
pub fn warm_up_device_enumerator() {
    let started = std::time::Instant::now();
    let ready = unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        let enumerator: windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL);
        let ready = enumerator.is_ok();
        drop(enumerator);
        CoUninitialize();
        ready
    };
    tracing::info!(
        target: "koetype_perf",
        enumerator_warmup_ms = started.elapsed().as_millis() as u64,
        ready,
        "audio device enumerator warmup"
    );
}

/// キャプチャデバイスの一覧を返す。
pub fn list_capture_devices() -> anyhow::Result<Vec<AudioDeviceInfo>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let result = list_devices_inner();
        CoUninitialize();
        result
    }
}

unsafe fn list_devices_inner() -> anyhow::Result<Vec<AudioDeviceInfo>> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::System::Com::{CoTaskMemFree, STGM_READ};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let collection = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
    let count = collection.GetCount()?;

    let mut devices = Vec::new();
    for i in 0..count {
        let device = collection.Item(i)?;

        // デバイス ID を取得（CoTaskMemFree で解放必要）
        let id_pwstr = device.GetId()?;
        let id = id_pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id_pwstr.as_ptr().cast()));

        // フレンドリ名を取得
        let name = (|| -> anyhow::Result<String> {
            let store: IPropertyStore = device.OpenPropertyStore(STGM_READ)?;
            let mut prop = store.GetValue(&PKEY_Device_FriendlyName)?;
            let name_pwstr = PropVariantToStringAlloc(&prop)?;
            let name = name_pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(name_pwstr.as_ptr().cast()));
            PropVariantClear(&mut prop)?;
            Ok(name)
        })()
        .unwrap_or_else(|_| format!("Device {}", i + 1));

        devices.push(AudioDeviceInfo { id, name });
    }
    Ok(devices)
}

struct CaptureFormat {
    sample_rate: u32,
    channels: u16,
    is_float: bool,
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

fn can_start_capture(stop_rx: &watch::Receiver<bool>, ptt_held: Option<&AtomicBool>) -> bool {
    !*stop_rx.borrow() && ptt_held.is_none_or(|held| held.load(Ordering::Acquire))
}

#[test]
fn release_during_device_setup_prevents_microphone_start() {
    let (stop, rx) = watch::channel(false);
    let held = AtomicBool::new(true);
    assert!(can_start_capture(&rx, Some(&held)));
    held.store(false, Ordering::Release);
    assert!(!can_start_capture(&rx, Some(&held)));
    assert!(can_start_capture(&rx, None));
    stop.send(true).unwrap();
    assert!(!can_start_capture(&rx, None));
}

fn capture_inner(
    stop_rx: watch::Receiver<bool>,
    device_id: Option<&str>,
    level_tx: Option<tokio::sync::mpsc::UnboundedSender<f32>>,
    chunk_tx: Option<tokio::sync::mpsc::UnboundedSender<AudioChunk>>,
    wav_path: Option<PathBuf>,
    ptt_held: Option<&AtomicBool>,
) -> anyhow::Result<CapturedAudio> {
    let init_started = std::time::Instant::now();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = if let Some(id) = device_id {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            enumerator
                .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
                .or_else(|_| {
                    tracing::warn!("saved device_id not found, falling back to default device");
                    enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)
                })?
        } else {
            enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?
        };
        let client: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;

        let format_started = std::time::Instant::now();
        let mix = client.GetMixFormat()?;
        let fmt = read_format(&*mix)?;

        let mut default_period = 0u32;
        let mut fundamental = 0u32;
        let mut min_period = 0u32;
        let mut max_period = 0u32;
        client.GetSharedModeEnginePeriod(
            mix,
            &mut default_period,
            &mut fundamental,
            &mut min_period,
            &mut max_period,
        )?;
        let stream_started = std::time::Instant::now();
        client.InitializeSharedAudioStream(
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            default_period,
            mix,
            None,
        )?;
        CoTaskMemFree(Some(mix.cast()));

        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        // デバイス初期化中にも離鍵・停止され得る。録音開始前に再確認する。
        if !can_start_capture(&stop_rx, ptt_held) {
            CloseHandle(event).ok();
            bail!("マイク開始前に録音が停止されました。");
        }
        let start_requested = std::time::Instant::now();
        client.Start()?;
        let started = std::time::Instant::now();
        tracing::info!(
            target: "koetype_perf",
            wasapi_init_ms = (started - init_started).as_millis() as u64,
            device_activate_ms = (format_started - init_started).as_millis() as u64,
            format_ms = (stream_started - format_started).as_millis() as u64,
            stream_setup_ms = (start_requested - stream_started).as_millis() as u64,
            client_start_ms = (started - start_requested).as_millis() as u64,
            "microphone started"
        );

        let mut samples: Vec<f32> = Vec::new();
        let mut writer = match wav_path.as_ref() {
            Some(path) => Some(WavRecorder::create(path, fmt.sample_rate, fmt.channels)?),
            None => None,
        };

        loop {
            if *stop_rx.borrow() {
                break;
            }
            let wait_result = WaitForSingleObject(event, 50);
            if wait_result != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let packet_frames = capture.GetNextPacketSize()?;
                if packet_frames == 0 {
                    break;
                }
                let mut data: *mut u8 = null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let sample_count = frames as usize * fmt.channels as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    if let Some(tx) = &level_tx {
                        let _ = tx.send(0.0);
                    }
                    if let Some(tx) = &chunk_tx {
                        let _ = tx.send(AudioChunk {
                            samples: vec![0.0; sample_count],
                            sample_rate: fmt.sample_rate,
                            channels: fmt.channels,
                        });
                    }
                    if let Some(writer) = &mut writer {
                        writer.write_silence(sample_count)?;
                    } else {
                        samples.resize(samples.len() + sample_count, 0.0f32);
                    }
                } else if fmt.is_float {
                    let src = slice::from_raw_parts(data as *const f32, sample_count);
                    if let Some(tx) = &level_tx {
                        let _ = tx.send(rms(src));
                    }
                    if let Some(tx) = &chunk_tx {
                        let _ = tx.send(AudioChunk {
                            samples: src.to_vec(),
                            sample_rate: fmt.sample_rate,
                            channels: fmt.channels,
                        });
                    }
                    if let Some(writer) = &mut writer {
                        writer.write_f32_samples(src)?;
                    } else {
                        samples.extend_from_slice(src);
                    }
                } else {
                    let src = slice::from_raw_parts(data as *const i16, sample_count);
                    let normalized: Vec<f32> = src.iter().map(|&v| v as f32 / 32768.0).collect();
                    if let Some(tx) = &level_tx {
                        let _ = tx.send(rms(&normalized));
                    }
                    if let Some(tx) = &chunk_tx {
                        let _ = tx.send(AudioChunk {
                            samples: normalized.clone(),
                            sample_rate: fmt.sample_rate,
                            channels: fmt.channels,
                        });
                    }
                    if let Some(writer) = &mut writer {
                        writer.write_i16_samples(src)?;
                    } else {
                        samples.extend(normalized);
                    }
                }
                capture.ReleaseBuffer(frames)?;
            }
        }

        client.Stop().ok();
        CloseHandle(event).ok();
        let wav_info = match writer {
            Some(writer) => Some(writer.finalize()?),
            None => None,
        };

        Ok(CapturedAudio {
            samples,
            sample_rate: wav_info.map_or(fmt.sample_rate, |info| info.sample_rate),
            channels: wav_info.map_or(fmt.channels, |info| info.channels),
            wav_path,
            frame_count: wav_info.map_or(0, |info| info.frame_count),
        })
    }
}

unsafe fn read_format(
    wf: &windows::Win32::Media::Audio::WAVEFORMATEX,
) -> anyhow::Result<CaptureFormat> {
    let is_float = match wf.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_PCM => false,
        WAVE_FORMAT_EXTENSIBLE => {
            let ext_ptr = wf as *const _ as *const WAVEFORMATEXTENSIBLE;
            // WAVEFORMATEXTENSIBLE は packed struct なので read_unaligned を使う
            let sub_format = std::ptr::read_unaligned(std::ptr::addr_of!((*ext_ptr).SubFormat));
            if sub_format == SUBTYPE_IEEE_FLOAT {
                true
            } else if sub_format == SUBTYPE_PCM {
                false
            } else {
                bail!("unsupported WASAPI sub format: {:?}", sub_format);
            }
        }
        other => bail!("unsupported WASAPI format tag: {other}"),
    };
    Ok(CaptureFormat {
        sample_rate: wf.nSamplesPerSec,
        channels: wf.nChannels,
        is_float,
    })
}
