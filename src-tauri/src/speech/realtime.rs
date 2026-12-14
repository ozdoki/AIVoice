use std::collections::HashMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

use crate::{audio::AudioChunk, settings::LanguageMode};

pub const REALTIME_TRANSCRIPTION_MODEL: &str = "gpt-realtime-whisper";
const REALTIME_SAMPLE_RATE: u32 = 24_000;

// Count transmitted 24 kHz frames, not elapsed network time. Keep a short pause
// with the preceding speech; bound uninterrupted turns even on a noisy mic.
const FRAMES_PER_MS: usize = REALTIME_SAMPLE_RATE as usize / 1000;
const MIN_TURN: usize = 1_000 * FRAMES_PER_MS;
const PAUSE: usize = 450 * FRAMES_PER_MS;
const MAX_TURN: usize = 15_000 * FRAMES_PER_MS;
const MIN_COMMIT: usize = 100 * FRAMES_PER_MS;

#[derive(Default)]
struct TurnBoundary {
    frames: usize,
    quiet: usize,
    heard_speech: bool,
}

impl TurnBoundary {
    fn append(&mut self, pcm: &[u8]) -> bool {
        let frames = pcm.len() / 2;
        self.frames += frames;
        let energy: u64 = pcm
            .chunks_exact(2)
            .map(|bytes| {
                let sample = i16::from_le_bytes([bytes[0], bytes[1]]) as i64;
                (sample * sample) as u64
            })
            .sum();
        // RMS threshold of approximately -42 dBFS for a capture packet.
        if energy > frames as u64 * 256 * 256 {
            self.heard_speech = true;
            self.quiet = 0;
        } else {
            self.quiet += frames;
        }
        self.frames >= MAX_TURN
            || (self.frames >= MIN_TURN && self.heard_speech && self.quiet >= PAUSE)
    }
}

#[derive(Default)]
struct Segment {
    preview: String,
    transcript: Option<String>,
}

#[derive(Default)]
struct LiveTranscript {
    segments: HashMap<String, Segment>,
    // The empty predecessor is the head of this transcription session.
    next: HashMap<String, String>,
    last_ack: String,
}

fn append_segment(text: &mut String, segment: &str) {
    let part = segment.trim();
    if part.is_empty() {
        return;
    }
    if !text.is_empty()
        && (segment.starts_with(char::is_whitespace)
            || (text.ends_with(|c: char| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | ',' | '!' | '?')
            }) && part.starts_with(|c: char| c.is_ascii_alphanumeric())))
    {
        text.push(' ');
    }
    text.push_str(part);
}

impl LiveTranscript {
    fn receive(&mut self, event: &serde_json::Value) -> Result<(), String> {
        let id = event["item_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Realtime transcription missing item_id")?;
        let segment = self.segments.entry(id.to_owned()).or_default();
        match event["type"].as_str() {
            Some("input_audio_buffer.committed") => {
                if self.next.values().any(|known| known == id) {
                    return Ok(());
                }
                let previous = match event.get("previous_item_id") {
                    Some(serde_json::Value::Null) => "",
                    Some(value) => value.as_str().ok_or("Invalid realtime predecessor")?,
                    None => &self.last_ack, // Compatible servers may omit the link.
                };
                if previous == id || self.next.contains_key(previous) {
                    return Err("Conflicting realtime commit order".into());
                }
                self.next.insert(previous.to_owned(), id.to_owned());
                self.last_ack = id.to_owned();
            }
            Some("conversation.item.input_audio_transcription.delta")
                if segment.transcript.is_none() =>
            {
                if let Some(delta) = event["delta"].as_str() {
                    segment.preview.push_str(delta);
                }
            }
            Some("conversation.item.input_audio_transcription.completed")
                if segment.transcript.is_none() =>
            {
                segment.transcript = Some(
                    event["transcript"]
                        .as_str()
                        .ok_or("Missing realtime final transcript")?
                        .to_owned(),
                );
                segment.preview.clear();
            }
            _ => {}
        }
        Ok(())
    }

    // Only a contiguous committed prefix is final. Deltas can precede their
    // acknowledgement, and completed events can arrive in any order.
    fn render(&self) -> (String, usize) {
        let mut text = String::new();
        let mut previous = "";
        let mut completed = 0;
        while let Some(id) = self.next.get(previous) {
            let segment = &self.segments[id];
            if let Some(final_text) = &segment.transcript {
                append_segment(&mut text, final_text);
                completed += 1;
                previous = id;
            } else {
                append_segment(&mut text, &segment.preview);
                return (text, completed);
            }
        }
        if completed == self.next.len() && self.segments.len() == completed + 1 {
            if let Some(segment) = self
                .segments
                .values()
                .find(|item| item.transcript.is_none())
            {
                append_segment(&mut text, &segment.preview);
            }
        }
        (text, completed)
    }

    fn is_final(&self, commits: usize, completed: usize) -> bool {
        commits == completed && self.next.len() == commits && self.segments.len() == commits
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Debug)]
pub struct RealtimeStatus {
    pub state: String,
    pub detail: Option<String>,
}

fn live_debug(message: impl AsRef<str>) {
    let path = std::env::temp_dir().join("aivoice-live-transcript-debug.log");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| {
            use std::io::Write;
            writeln!(file, "{now} {}", message.as_ref())
        });
}

fn send_status(
    status_tx: &Option<mpsc::UnboundedSender<RealtimeStatus>>,
    state: impl Into<String>,
    detail: Option<String>,
) {
    if let Some(tx) = status_tx {
        let _ = tx.send(RealtimeStatus {
            state: state.into(),
            detail,
        });
    }
}

pub fn supports_realtime_model(model: &str) -> bool {
    model.trim() == REALTIME_TRANSCRIPTION_MODEL
}

pub fn supports_realtime_language(base_url: &str, model: &str) -> bool {
    supports_realtime_model(model)
        && reqwest::Url::parse(base_url.trim())
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.eq_ignore_ascii_case("api.openai.com"))
            })
            .unwrap_or(false)
}

pub fn supports_realtime_prompt(base_url: &str, model: &str) -> bool {
    supports_realtime_language(base_url, model)
}

pub fn realtime_vocabulary_prompt(
    base_url: &str,
    model: &str,
    dictionary_words: &[String],
) -> Option<String> {
    if !supports_realtime_prompt(base_url, model) {
        return None;
    }
    const PREFIX: &str = "Important vocabulary: ";
    let mut prompt = PREFIX.to_string();
    let mut added = false;
    for word in dictionary_words {
        let word = word.trim();
        if word.is_empty() {
            continue;
        }
        let separator = if added { ", " } else { "" };
        if prompt
            .chars()
            .count()
            .saturating_add(separator.chars().count())
            .saturating_add(word.chars().count())
            > crate::corrections::MAX_EFFECTIVE_VOCABULARY_CHARS
        {
            break;
        }
        prompt.push_str(separator);
        prompt.push_str(word);
        added = true;
    }
    added.then_some(prompt)
}

fn build_session_update(
    base_url: &str,
    model: &str,
    live_enabled: bool,
    language_mode: LanguageMode,
    prompt: Option<&str>,
) -> serde_json::Value {
    let mut transcription = serde_json::json!({ "model": model });
    if live_enabled {
        transcription["delay"] = serde_json::json!("minimal");
    }
    if supports_realtime_language(base_url, model) {
        if let Some(language) = language_mode.api_language() {
            transcription["language"] = serde_json::json!(language);
        }
        if let Some(prompt) = prompt.filter(|prompt| !prompt.trim().is_empty()) {
            transcription["prompt"] = serde_json::json!(prompt);
        }
    }
    serde_json::json!({
        "type": "session.update",
        "session": {
            "type": "transcription",
            "audio": { "input": {
                "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                "transcription": transcription,
                "turn_detection": null
            }}
        }
    })
}

fn realtime_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let path = "/realtime?intent=transcription";
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}{path}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}{path}")
    } else {
        format!("{base}{path}")
    }
}

fn downmix_resample_to_pcm16(chunk: &AudioChunk) -> Vec<u8> {
    if chunk.samples.is_empty() || chunk.sample_rate == 0 || chunk.channels == 0 {
        return Vec::new();
    }

    let channels = chunk.channels as usize;
    let frames = chunk.samples.len() / channels;
    if frames == 0 {
        return Vec::new();
    }

    let mut mono = Vec::with_capacity(frames);
    for frame in chunk.samples.chunks_exact(channels) {
        mono.push(frame.iter().copied().sum::<f32>() / channels as f32);
    }

    let output_frames =
        ((frames as u64 * REALTIME_SAMPLE_RATE as u64) / chunk.sample_rate.max(1) as u64) as usize;
    if output_frames == 0 {
        return Vec::new();
    }

    let mut pcm = Vec::with_capacity(output_frames * 2);
    let ratio = chunk.sample_rate as f64 / REALTIME_SAMPLE_RATE as f64;
    for i in 0..output_frames {
        let src_pos = i as f64 * ratio;
        let left = src_pos.floor() as usize;
        let right = (left + 1).min(mono.len() - 1);
        let frac = (src_pos - left as f64) as f32;
        let sample = mono[left] * (1.0 - frac) + mono[right] * frac;
        let value = (sample * 32767.0).clamp(-32768.0, 32767.0) as i16;
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    pcm
}

pub async fn transcribe_realtime(
    base_url: String,
    api_key: String,
    model: String,
    language_mode: LanguageMode,
    prompt: Option<String>,
    mut audio_rx: mpsc::UnboundedReceiver<AudioChunk>,
    partial_tx: Option<mpsc::UnboundedSender<String>>,
    status_tx: Option<mpsc::UnboundedSender<RealtimeStatus>>,
) -> Result<String, String> {
    if std::env::var("AIVOICE_FORCE_REALTIME_FAIL").as_deref() == Ok("1") {
        send_status(
            &status_tx,
            "error",
            Some("Realtime ASR forced failure for fallback QA".to_string()),
        );
        return Err("Realtime ASR forced failure for fallback QA".to_string());
    }

    send_status(&status_tx, "connecting", None);
    live_debug(format!(
        "connecting realtime model={model} live={}",
        partial_tx.is_some()
    ));
    let url = realtime_url(&base_url);
    let mut request = url
        .into_client_request()
        .map_err(|error| format!("Realtime request could not be built: {error}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", api_key.trim())
            .parse()
            .map_err(|error| format!("Realtime auth header is invalid: {error}"))?,
    );
    let (ws, _) = match connect_async(request).await {
        Ok(result) => result,
        Err(error) => {
            let message = format!("Realtime connection failed: {error}");
            live_debug(&message);
            send_status(&status_tx, "error", Some(message.clone()));
            return Err(message);
        }
    };
    let (mut write, mut read) = ws.split();
    send_status(&status_tx, "connected", None);
    live_debug("connected realtime websocket");

    let live_enabled = partial_tx.is_some();
    tracing::info!(
        model = %model,
        live_enabled,
        "starting realtime transcription"
    );
    let session_update = build_session_update(
        &base_url,
        &model,
        live_enabled,
        language_mode,
        prompt.as_deref(),
    );
    if let Err(error) = write
        .send(Message::Text(session_update.to_string().into()))
        .await
    {
        let message = format!("Realtime session update failed: {error}");
        live_debug(&message);
        send_status(&status_tx, "error", Some(message.clone()));
        return Err(message);
    }
    send_status(&status_tx, "session_ready", None);
    live_debug("sent realtime session.update");

    let sender_status_tx = status_tx.clone();
    let mut sender = AbortOnDrop(tokio::spawn(async move {
        let mut boundary = TurnBoundary::default();
        let mut commits = 0_usize;
        while let Some(chunk) = audio_rx.recv().await {
            let pcm = downmix_resample_to_pcm16(&chunk);
            if pcm.is_empty() {
                continue;
            }
            let should_commit = boundary.append(&pcm);
            let append = serde_json::json!({
                "type": "input_audio_buffer.append",
                "audio": STANDARD.encode(pcm)
            });
            if let Err(error) = write.send(Message::Text(append.to_string().into())).await {
                let message = format!("Realtime audio send failed: {error}");
                live_debug(&message);
                send_status(&sender_status_tx, "error", Some(message.clone()));
                return Err(message);
            }
            if live_enabled && should_commit {
                let commit = serde_json::json!({ "type": "input_audio_buffer.commit" });
                write
                    .send(Message::Text(commit.to_string().into()))
                    .await
                    .map_err(|error| {
                        let message = format!("Realtime live audio commit failed: {error}");
                        live_debug(&message);
                        send_status(&sender_status_tx, "error", Some(message.clone()));
                        message
                    })?;
                commits += 1;
                if commits <= 3 || commits % 10 == 0 {
                    live_debug(format!("sent realtime audio commit count={commits}"));
                }
                boundary = TurnBoundary::default();
            }
        }

        if boundary.frames > 0 {
            // A stop immediately after a pause must not discard a short tail.
            if boundary.frames < MIN_COMMIT {
                let padding = vec![0_u8; (MIN_COMMIT - boundary.frames) * 2];
                let append = serde_json::json!({
                    "type": "input_audio_buffer.append", "audio": STANDARD.encode(padding)
                });
                write
                    .send(Message::Text(append.to_string().into()))
                    .await
                    .map_err(|error| format!("Realtime audio padding failed: {error}"))?;
            }
            let commit = serde_json::json!({ "type": "input_audio_buffer.commit" });
            write
                .send(Message::Text(commit.to_string().into()))
                .await
                .map_err(|error| {
                    let message = format!("Realtime audio commit failed: {error}");
                    live_debug(&message);
                    send_status(&sender_status_tx, "error", Some(message.clone()));
                    message
                })?;
            commits += 1;
            live_debug(format!("sent final realtime audio commit count={commits}"));
        }
        Ok::<usize, String>(commits)
    }));

    let mut sent = None;
    let mut transcript = LiveTranscript::default();
    let mut single_final = None;
    let mut completed = 0;
    let mut preview = String::new();
    let report_error = |message: String| {
        send_status(&status_tx, "error", Some(message.clone()));
        message
    };
    loop {
        if let Some(commits) = sent {
            if commits == 0 {
                return Ok(String::new());
            }
            if live_enabled && transcript.is_final(commits, completed) {
                return Ok(preview);
            }
            if let Some(text) = single_final {
                return Ok(text);
            }
        }
        let message = tokio::select! {
            biased;
            result = &mut sender.0, if sent.is_none() => {
                sent = Some(result.map_err(|error| format!("Realtime sender task failed: {error}"))??);
                continue;
            }
            message = read.next() => message,
        };
        let message = match message {
            None | Some(Ok(Message::Close(_))) => {
                return Err(report_error(
                    "Realtime closed before all turns completed".into(),
                ));
            }
            Some(Err(error)) => {
                return Err(report_error(format!("Realtime receive failed: {error}")));
            }
            Some(Ok(message)) => message,
        };
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let event_type = event["type"].as_str();
        match event_type {
            Some("input_audio_buffer.committed") if live_enabled => {}
            Some("conversation.item.input_audio_transcription.delta") if live_enabled => {
                send_status(&status_tx, "delta", None);
            }
            Some("conversation.item.input_audio_transcription.completed") => {
                send_status(&status_tx, "completed", None);
                if !live_enabled {
                    single_final = Some(
                        event["transcript"]
                            .as_str()
                            .ok_or("Missing realtime final transcript")?
                            .trim()
                            .to_owned(),
                    );
                    continue;
                }
            }
            Some("error" | "conversation.item.input_audio_transcription.failed") => {
                let message = event["error"]["message"]
                    .as_str()
                    .unwrap_or("Realtime API error")
                    .to_owned();
                return Err(report_error(message));
            }
            _ => continue,
        }
        transcript.receive(&event).map_err(report_error)?;
        let (next, count) = transcript.render();
        completed = count;
        if next != preview {
            preview = next;
            if let Some(tx) = &partial_tx {
                let _ = tx.send(preview.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn pause_is_measured_in_audio_frames_and_continuous_speech_is_bounded() {
        let voice = [0x00, 0x40].repeat(10 * FRAMES_PER_MS);
        let quiet = vec![0; voice.len()];
        let mut turn = TurnBoundary::default();
        for _ in 0..80 {
            assert!(!turn.append(&voice));
        }
        for _ in 0..44 {
            assert!(!turn.append(&quiet));
        }
        assert!(turn.append(&quiet));
        let mut turn = TurnBoundary::default();
        for _ in 0..1499 {
            assert!(!turn.append(&voice));
        }
        assert!(turn.append(&voice));
        let mut turn = TurnBoundary::default();
        for _ in 0..100 {
            assert!(!turn.append(&quiet));
        }
    }

    fn ack(id: &str, previous: Option<&str>) -> serde_json::Value {
        json!({"type":"input_audio_buffer.committed","item_id":id,"previous_item_id":previous})
    }

    fn done(id: &str, text: &str) -> serde_json::Value {
        json!({"type":"conversation.item.input_audio_transcription.completed","item_id":id,"transcript":text})
    }

    #[test]
    fn all_completion_orders_preserve_commits_and_ignore_duplicates_and_late_deltas() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut live = LiveTranscript::default();
            let items = [
                done("a", "今日は"),
                done("b", "KoeType"),
                done("c", "を使う。"),
            ];
            live.receive(&ack("c", Some("b"))).unwrap();
            live.receive(&ack("a", None)).unwrap();
            live.receive(&ack("b", Some("a"))).unwrap();
            for (index, i) in order.into_iter().enumerate() {
                live.receive(&items[i]).unwrap();
                live.receive(&items[i]).unwrap();
                live.receive(
                    &json!({"type":"conversation.item.input_audio_transcription.delta",
                    "item_id":items[i]["item_id"],"delta":"stale"}),
                )
                .unwrap();
                let (text, count) = live.render();
                assert!("今日はKoeTypeを使う。".starts_with(&text));
                assert_eq!(live.is_final(3, count), index == 2);
            }
            assert_eq!(live.render(), ("今日はKoeTypeを使う。".to_owned(), 3));
        }
    }

    #[test]
    fn completion_before_ack_and_empty_turn_do_not_advance_across_a_gap() {
        let mut live = LiveTranscript::default();
        live.receive(&done("b", "world")).unwrap();
        live.receive(&ack("b", Some("a"))).unwrap();
        assert_eq!(live.render(), (String::new(), 0));
        live.receive(&ack("a", None)).unwrap();
        live.receive(&done("a", "Hello")).unwrap();
        live.receive(&ack("c", Some("b"))).unwrap();
        live.receive(&done("c", "")).unwrap();
        assert_eq!(live.render(), ("Hello world".to_owned(), 3));
        assert!(live.receive(&ack("d", Some("a"))).is_err());
    }

    #[tokio::test]
    async fn disconnect_before_first_delta_reports_live_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Drop the TCP connection after session.update, without a Close frame.
            assert!(ws.next().await.unwrap().unwrap().is_text());
        });
        let (_audio, rx) = mpsc::unbounded_channel();
        let (partial, _previews) = mpsc::unbounded_channel();
        let (status, mut events) = mpsc::unbounded_channel();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            transcribe_realtime(
                url,
                "test".into(),
                REALTIME_TRANSCRIPTION_MODEL.into(),
                LanguageMode::Auto,
                None,
                rx,
                Some(partial),
                Some(status),
            ),
        )
        .await
        .unwrap();
        server.await.unwrap();
        let error = result.unwrap_err();
        assert!(error.starts_with("Realtime receive failed"));
        let mut errors = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.state == "error" {
                errors.push(event.detail);
            }
        }
        assert_eq!(errors, vec![Some(error)]);
    }

    #[tokio::test]
    async fn loopback_live_waits_for_all_commits_and_rejects_disconnects() {
        for disconnect in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut frames = 0;
                for expected in [MIN_TURN, MIN_COMMIT] {
                    loop {
                        let frame = ws.next().await.unwrap().unwrap();
                        let event: serde_json::Value =
                            serde_json::from_str(frame.to_text().unwrap()).unwrap();
                        match event["type"].as_str().unwrap() {
                            "session.update" => assert!(event["session"]["audio"]["input"]
                                ["turn_detection"]
                                .is_null()),
                            "input_audio_buffer.append" => {
                                frames += STANDARD
                                    .decode(event["audio"].as_str().unwrap())
                                    .unwrap()
                                    .len()
                                    / 2
                            }
                            "input_audio_buffer.commit" => break,
                            _ => panic!("unexpected frame"),
                        }
                    }
                    assert_eq!(frames, expected);
                    frames = 0;
                }
                let mut events = vec![
                    json!({"type":"conversation.item.input_audio_transcription.delta","item_id":"a","delta":"仮"}),
                    ack("a", None),
                    ack("b", Some("a")),
                    done("b", "です。"),
                    done("b", "です。"),
                ];
                if !disconnect {
                    events.push(done("a", "12月14日"));
                }
                for event in events {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
                ws.close(None).await.unwrap();
            });
            let (tx, rx) = mpsc::unbounded_channel();
            for (ms, level) in [(550, 0.5), (450, 0.0), (20, 0.5)] {
                tx.send(AudioChunk {
                    samples: vec![level; ms * FRAMES_PER_MS],
                    sample_rate: REALTIME_SAMPLE_RATE,
                    channels: 1,
                })
                .unwrap();
            }
            drop(tx);
            let (partial, mut previews) = mpsc::unbounded_channel();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                transcribe_realtime(
                    url,
                    "test".into(),
                    REALTIME_TRANSCRIPTION_MODEL.into(),
                    LanguageMode::Auto,
                    None,
                    rx,
                    Some(partial),
                    None,
                ),
            )
            .await
            .unwrap();
            server.await.unwrap();
            assert_eq!(previews.recv().await.as_deref(), Some("仮"));
            if disconnect {
                assert!(result.is_err());
                assert!(previews.recv().await.is_none());
            } else {
                assert_eq!(result.unwrap(), "12月14日です。");
                assert_eq!(previews.recv().await.as_deref(), Some("12月14日です。"));
            }
        }
    }

    #[test]
    fn realtime_url_maps_openai_rest_base_to_transcription_ws() {
        assert_eq!(
            realtime_url("https://api.openai.com/v1"),
            "wss://api.openai.com/v1/realtime?intent=transcription"
        );
    }

    #[test]
    fn realtime_audio_is_mono_pcm16_24khz() {
        let chunk = AudioChunk {
            samples: vec![0.5, -0.5, 0.25, -0.25],
            sample_rate: 48_000,
            channels: 2,
        };
        let pcm = downmix_resample_to_pcm16(&chunk);
        assert_eq!(pcm.len(), 2);
    }

    #[test]
    fn detects_realtime_model() {
        assert!(supports_realtime_model("gpt-realtime-whisper"));
        assert!(!supports_realtime_model("gpt-4o-mini-transcribe"));
    }

    #[test]
    fn realtime_language_is_optional_and_model_gated() {
        let auto = build_session_update(
            "https://api.openai.com/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            false,
            LanguageMode::Auto,
            None,
        );
        assert!(auto["session"]["audio"]["input"]["transcription"]
            .get("language")
            .is_none());
        let en = build_session_update(
            "https://api.openai.com/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            false,
            LanguageMode::En,
            None,
        );
        assert_eq!(
            en["session"]["audio"]["input"]["transcription"]["language"],
            "en"
        );
        let unsupported = build_session_update(
            "https://compatible.example/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            false,
            LanguageMode::Ja,
            None,
        );
        assert!(unsupported["session"]["audio"]["input"]["transcription"]
            .get("language")
            .is_none());
    }

    #[test]
    fn realtime_prompt_is_official_only_and_optional() {
        let words = vec!["KoeType".to_string(), "音声入力".to_string()];
        let prompt = realtime_vocabulary_prompt(
            "https://api.openai.com/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            &words,
        );
        let official = build_session_update(
            "https://api.openai.com/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            false,
            LanguageMode::Auto,
            prompt.as_deref(),
        );
        assert!(
            official["session"]["audio"]["input"]["transcription"]["prompt"]
                .as_str()
                .unwrap()
                .contains("KoeType")
        );
        assert!(realtime_vocabulary_prompt(
            "https://compatible.example/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            &words
        )
        .is_none());
        assert!(realtime_vocabulary_prompt(
            "https://api.openai.com/v1",
            REALTIME_TRANSCRIPTION_MODEL,
            &[]
        )
        .is_none());
    }

    #[tokio::test]
    async fn dropping_parent_guard_aborts_sender_task() {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let guard = AbortOnDrop(tokio::spawn(async move {
            let _signal = DropSignal(Some(tx));
            std::future::pending::<()>().await;
        }));
        tokio::task::yield_now().await;
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("sender task was not aborted")
            .expect("drop signal was lost");
    }
}
