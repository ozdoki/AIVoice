use std::collections::HashSet;

use tauri::AppHandle;

use crate::settings::HotkeyBinding;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySet {
    pub push_to_talk: HotkeyBinding,
    pub hands_free_raw: HotkeyBinding,
    pub hands_free_polish: HotkeyBinding,
    pub learn_selected: HotkeyBinding,
    pub voice_edit_selected: HotkeyBinding,
}

impl HotkeySet {
    pub fn new(
        push_to_talk: HotkeyBinding,
        hands_free_raw: HotkeyBinding,
        hands_free_polish: HotkeyBinding,
        learn_selected: HotkeyBinding,
        voice_edit_selected: HotkeyBinding,
    ) -> Self {
        Self {
            push_to_talk,
            hands_free_raw,
            hands_free_polish,
            learn_selected,
            voice_edit_selected,
        }
    }

    pub fn validate_and_normalize(mut self) -> Result<Self, String> {
        self.push_to_talk = normalize_binding(&self.push_to_talk)?;
        self.hands_free_raw = normalize_binding(&self.hands_free_raw)?;
        self.hands_free_polish = normalize_binding(&self.hands_free_polish)?;
        self.learn_selected = normalize_binding(&self.learn_selected)?;
        self.voice_edit_selected = normalize_binding(&self.voice_edit_selected)?;

        let bindings = [
            &self.push_to_talk,
            &self.hands_free_raw,
            &self.hands_free_polish,
            &self.learn_selected,
            &self.voice_edit_selected,
        ];
        let mut seen = HashSet::new();
        for binding in bindings {
            let signature = binding_signature(binding);
            if !seen.insert(signature) {
                return Err("ショートカットキーが重複しています。".to_string());
            }
        }
        Ok(self)
    }
}

fn normalize_binding(binding: &HotkeyBinding) -> Result<HotkeyBinding, String> {
    let key = normalize_key_name(&binding.key)
        .ok_or_else(|| format!("未対応のショートカットキーです: {}", binding.key))?;
    Ok(HotkeyBinding {
        ctrl: binding.ctrl,
        alt: binding.alt,
        shift: binding.shift,
        key,
    })
}

fn binding_signature(binding: &HotkeyBinding) -> String {
    format!(
        "{}:{}:{}:{}",
        binding.ctrl,
        binding.alt,
        binding.shift,
        binding.key.to_ascii_uppercase()
    )
}

fn normalize_key_name(input: &str) -> Option<String> {
    let key = input.trim().to_ascii_uppercase();
    if key.len() == 1 {
        let c = key.chars().next()?;
        if c.is_ascii_alphanumeric() {
            return Some(key);
        }
    }
    if let Some(number) = key.strip_prefix('F').and_then(|s| s.parse::<u8>().ok()) {
        if (1..=24).contains(&number) {
            return Some(format!("F{number}"));
        }
    }
    let canonical = match key.as_str() {
        "SPACE" | "SPACEBAR" => "Space",
        "ENTER" | "RETURN" => "Enter",
        "TAB" => "Tab",
        "ESC" | "ESCAPE" => "Esc",
        "ARROWUP" | "UP" => "ArrowUp",
        "ARROWDOWN" | "DOWN" => "ArrowDown",
        "ARROWLEFT" | "LEFT" => "ArrowLeft",
        "ARROWRIGHT" | "RIGHT" => "ArrowRight",
        "BACKSPACE" => "Backspace",
        "DELETE" | "DEL" => "Delete",
        "INSERT" | "INS" => "Insert",
        "HOME" => "Home",
        "END" => "End",
        "PAGEUP" | "PGUP" => "PageUp",
        "PAGEDOWN" | "PGDN" => "PageDown",
        _ => return None,
    };
    Some(canonical.to_string())
}

pub fn register_hotkeys(app: &AppHandle, bindings: HotkeySet) -> anyhow::Result<()> {
    let bindings = bindings
        .validate_and_normalize()
        .map_err(anyhow::Error::msg)?;
    #[cfg(target_os = "windows")]
    {
        windows_impl::install(app, bindings)?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        let _ = bindings;
        tracing::warn!("global hotkeys not supported on this platform");
    }
    Ok(())
}

pub fn reconfigure_hotkeys(bindings: HotkeySet) -> Result<HotkeySet, String> {
    let normalized = bindings.validate_and_normalize()?;
    #[cfg(target_os = "windows")]
    {
        windows_impl::reconfigure(normalized.clone())?;
    }
    Ok(normalized)
}

/// 録音中だけEscapeをグローバルに捕捉する。一時登録であり、検出時は即座に解除される。
pub fn set_cancel_hotkey_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::set_cancel_enabled(enabled)?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::{
        collections::{HashMap, HashSet},
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc::{self, Receiver, Sender, SyncSender, TryRecvError},
            Arc, Mutex, OnceLock,
        },
        time::{Duration, Instant},
    };

    use tauri::{AppHandle, Emitter, Manager};
    use windows::Win32::{
        Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64},
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT,
                MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
                VK_SHIFT,
            },
            WindowsAndMessaging::{
                CallNextHookEx, PeekMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK,
                KBDLLHOOKSTRUCT, MSG, PM_REMOVE, WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
                WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    };

    use super::{HotkeyBinding, HotkeySet};
    use crate::{
        commands::{handle_recording_key, RecordingKey},
        state::{AppState, Mode},
    };

    const HOTKEY_PUSH_TO_TALK: i32 = 1;
    const HOTKEY_HANDS_FREE_RAW: i32 = 2;
    const HOTKEY_HANDS_FREE_POLISH: i32 = 3;
    const HOTKEY_LEARN_SELECTED: i32 = 4;
    const HOTKEY_VOICE_EDIT_SELECTED: i32 = 5;
    const HOTKEY_CANCEL_RECORDING: i32 = 6;

    static MANAGER: OnceLock<HotkeyManager> = OnceLock::new();
    static FALLBACK_STATE: OnceLock<Mutex<FallbackState>> = OnceLock::new();
    static FALLBACK_EVENT_TX: OnceLock<Sender<HookInput>> = OnceLock::new();

    #[derive(Debug, Clone)]
    struct FallbackBinding {
        id: i32,
        binding: HotkeyBinding,
        vk: u32,
    }

    #[derive(Debug)]
    struct RegistrationOutcome {
        registered: Vec<i32>,
        fallbacks: Vec<FallbackBinding>,
    }

    #[derive(Default)]
    struct FallbackState {
        bindings: Vec<FallbackBinding>,
        held: HashMap<u32, i32>,
        suppressed_until_up: HashSet<u32>,
        ptt_held: Option<Arc<AtomicBool>>,
    }

    #[derive(Clone, Copy)]
    enum FallbackEvent {
        Down(i32),
        Up(i32),
    }

    struct HookInput {
        event: FallbackEvent,
        time: u32,
        held: Option<Arc<AtomicBool>>,
    }

    impl FallbackState {
        // フックから戻る前に離鍵を伝える。ワーカーが入力を取り出すまで待たない。
        fn capture(&mut self, event: FallbackEvent, time: u32) -> HookInput {
            let held = match event {
                FallbackEvent::Down(HOTKEY_PUSH_TO_TALK) => {
                    let held = Arc::new(AtomicBool::new(true));
                    self.ptt_held = Some(held.clone());
                    Some(held)
                }
                FallbackEvent::Up(HOTKEY_PUSH_TO_TALK) => {
                    if let Some(held) = self.ptt_held.take() {
                        held.store(false, Ordering::Release);
                    }
                    None
                }
                _ => None,
            };
            HookInput { event, time, held }
        }
    }

    enum WorkerCommand {
        Reconfigure {
            bindings: HotkeySet,
            reply: SyncSender<Result<(), String>>,
        },
        SetCancelEnabled {
            enabled: bool,
            reply: SyncSender<Result<(), String>>,
        },
    }

    struct HotkeyManager {
        command_tx: SyncSender<WorkerCommand>,
    }

    pub fn install(app: &AppHandle, bindings: HotkeySet) -> anyhow::Result<()> {
        let (command_tx, command_rx) = mpsc::sync_channel::<WorkerCommand>(8);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let (fallback_event_tx, fallback_event_rx) = mpsc::channel::<HookInput>();
        FALLBACK_STATE
            .set(Mutex::new(FallbackState::default()))
            .map_err(|_| anyhow::anyhow!("hotkey fallback state already initialized"))?;
        FALLBACK_EVENT_TX
            .set(fallback_event_tx)
            .map_err(|_| anyhow::anyhow!("hotkey fallback channel already initialized"))?;
        MANAGER
            .set(HotkeyManager { command_tx })
            .map_err(|_| anyhow::anyhow!("hotkey manager already initialized"))?;
        let app_handle = app.clone();

        std::thread::spawn(move || {
            worker_loop(app_handle, command_rx, fallback_event_rx, bindings, init_tx)
        });
        let initial_result = init_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("hotkey worker initialization failed"))?;
        tracing::info!(
            target: "koetype_perf",
            hotkey_registration_ok = initial_result.is_ok(),
            "initial hotkey registration result"
        );
        if let Err(error) = initial_result {
            tracing::warn!(
                "initial hotkey registration failed; settings can be changed in the app: {error}"
            );
        }
        Ok(())
    }

    pub fn reconfigure(bindings: HotkeySet) -> Result<(), String> {
        let manager = MANAGER
            .get()
            .ok_or_else(|| "ホットキー管理が初期化されていません。".to_string())?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        manager
            .command_tx
            .send(WorkerCommand::Reconfigure {
                bindings,
                reply: reply_tx,
            })
            .map_err(|_| "ホットキー管理スレッドへ接続できません。".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "ホットキー再登録結果を取得できません。".to_string())?
    }

    pub fn set_cancel_enabled(enabled: bool) -> Result<(), String> {
        let manager = MANAGER
            .get()
            .ok_or_else(|| "ホットキー管理が初期化されていません。".to_string())?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        manager
            .command_tx
            .send(WorkerCommand::SetCancelEnabled {
                enabled,
                reply: reply_tx,
            })
            .map_err(|_| "ホットキー管理スレッドへ接続できません。".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Escape監視の切替結果を取得できません。".to_string())?
    }

    fn worker_loop(
        app: AppHandle,
        command_rx: Receiver<WorkerCommand>,
        fallback_event_rx: Receiver<HookInput>,
        initial: HotkeySet,
        init_tx: SyncSender<Result<(), String>>,
    ) {
        let fallback_hook = match install_fallback_hook() {
            Ok(hook) => Some(hook),
            Err(error) => {
                tracing::warn!("reserved hotkey fallback is unavailable: {error}");
                None
            }
        };
        let mut current = initial;
        let mut cancel_registered = false;
        let initial_result = register_set(&current, fallback_hook.is_some());
        let mut current_registered = initial_result.is_ok();
        let _ = init_tx.send(initial_result.clone());
        if let Err(error) = initial_result {
            tracing::error!("initial hotkey registration failed: {error}");
        }

        if current_registered {
            tracing::info!(
                "Global hotkeys registered: {}, {}, {}, {}, {}",
                current.push_to_talk.display(),
                current.hands_free_raw.display(),
                current.hands_free_polish.display(),
                current.learn_selected.display(),
                current.voice_edit_selected.display()
            );
        }

        // 録音側はEscape登録の応答をこのスレッドから受け取るため、ここでは待たない。
        let mut keys = RecordingKeys::new(&app);
        let mut msg = MSG::default();
        loop {
            loop {
                match command_rx.try_recv() {
                    Ok(WorkerCommand::Reconfigure { bindings, reply }) => {
                        let result = if current_registered {
                            replace_set(&current, &bindings, fallback_hook.is_some())
                        } else {
                            register_set(&bindings, fallback_hook.is_some())
                        };
                        if result.is_ok() {
                            current = bindings;
                            current_registered = true;
                        }
                        let _ = reply.send(result);
                    }
                    Ok(WorkerCommand::SetCancelEnabled { enabled, reply }) => {
                        let result = set_cancel_registration(enabled, &mut cancel_registered);
                        let _ = reply.send(result);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        unregister_all();
                        return;
                    }
                }
            }

            loop {
                // PeekMessageW中にもキーボードフックが呼ばれる。
                let has_message =
                    unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
                while let Ok(input) = fallback_event_rx.try_recv() {
                    dispatch_key(&app, &mut keys, input, None);
                }
                if !has_message {
                    break;
                }
                if msg.message != WM_HOTKEY {
                    continue;
                }
                let id = msg.wParam.0 as i32;
                if id == HOTKEY_CANCEL_RECORDING {
                    if cancel_registered {
                        let _ = unsafe { UnregisterHotKey(None, HOTKEY_CANCEL_RECORDING) };
                        cancel_registered = false;
                        let state = app.state::<AppState>();
                        // 停止が先にキューに入っていても、処理確定前ならEscapeを優先する。
                        if state.request_cancellation() {
                            keys.send(state.shortcut_epoch(), RecordingKey::Cancel);
                        }
                    }
                } else {
                    let poll = (id == HOTKEY_PUSH_TO_TALK)
                        .then(|| virtual_key(&current.push_to_talk).unwrap_or_default() as i32);
                    let held = poll
                        .map(|vk| Arc::new(AtomicBool::new(unsafe { GetAsyncKeyState(vk) < 0 })));
                    dispatch_key(
                        &app,
                        &mut keys,
                        HookInput {
                            event: FallbackEvent::Down(id),
                            time: msg.time,
                            held,
                        },
                        poll,
                    );
                }
            }
            keys.poll_release(|vk| unsafe { GetAsyncKeyState(vk) < 0 });
            std::thread::sleep(Duration::from_millis(5));
        }

        #[allow(unreachable_code)]
        if let Some(hook) = fallback_hook {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }

    struct Press {
        held: Arc<AtomicBool>,
        epoch: u64,
        poll: Option<(i32, Instant)>,
    }

    struct RecordingKeys {
        tx: tokio::sync::mpsc::UnboundedSender<(u64, RecordingKey, Instant)>,
        press: Option<Press>,
    }

    impl RecordingKeys {
        fn new(app: &AppHandle) -> Self {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                while let Some((epoch, key, received_at)) = rx.recv().await {
                    if let Err(error) =
                        handle_recording_key(&app, &state, epoch, key, received_at).await
                    {
                        let _ = app.emit("hotkey://recording-error", error);
                    }
                }
            });
            Self { tx, press: None }
        }

        fn send(&self, epoch: u64, key: RecordingKey) {
            // 直列化待ちとPTTの末尾待ちを含める。OSでの物理押下時刻は含まない。
            if self.tx.send((epoch, key, Instant::now())).is_err() {
                tracing::error!("recording hotkey handler stopped");
            }
        }

        fn down(&mut self, epoch: u64, poll: Option<i32>, held: Arc<AtomicBool>) {
            if self.press.is_some() {
                return;
            }
            self.press = Some(Press {
                held: held.clone(),
                epoch,
                poll: poll.map(|vk| (vk, Instant::now() + Duration::from_secs(30))),
            });
            self.send(epoch, RecordingKey::PushDown(Some(held)));
        }

        fn up(&mut self) {
            if let Some(press) = self.press.take() {
                press.held.store(false, Ordering::Release);
                // 既存の通常登録だけ、録音末尾の30msを残す。開始可否には即座に反映済み。
                let tail = press
                    .poll
                    .map(|_| Instant::now() + Duration::from_millis(30));
                self.send(press.epoch, RecordingKey::PushUp(tail));
            }
        }

        fn poll_release(&mut self, is_down: impl FnOnce(i32) -> bool) {
            if let Some((vk, deadline)) = self.press.as_ref().and_then(|p| p.poll) {
                if !is_down(vk) || Instant::now() >= deadline {
                    self.up();
                }
            }
        }
    }

    // MSG.time と KBDLLHOOKSTRUCT.time は32bit。現在時刻との差から折り返しを解決する。
    fn after_last_session(time: u32, now: u64, epoch: u64) -> bool {
        let age = (now as u32).wrapping_sub(time);
        epoch == 0 || now.saturating_sub(u64::from(age)) > epoch
    }

    fn dispatch_key(
        app: &AppHandle,
        keys: &mut RecordingKeys,
        input: HookInput,
        poll: Option<i32>,
    ) {
        let epoch = app.state::<AppState>().shortcut_epoch();
        if matches!(
            input.event,
            FallbackEvent::Down(
                HOTKEY_PUSH_TO_TALK | HOTKEY_HANDS_FREE_RAW | HOTKEY_HANDS_FREE_POLISH
            )
        ) && !after_last_session(input.time, unsafe { GetTickCount64() }, epoch)
        {
            return;
        }
        match input.event {
            FallbackEvent::Down(HOTKEY_PUSH_TO_TALK) => {
                if let Some(held) = input.held {
                    keys.down(epoch, poll, held);
                }
            }
            FallbackEvent::Up(HOTKEY_PUSH_TO_TALK) => keys.up(),
            FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW) => {
                keys.send(epoch, RecordingKey::Toggle(Mode::Raw))
            }
            FallbackEvent::Down(HOTKEY_HANDS_FREE_POLISH) => {
                keys.send(epoch, RecordingKey::Toggle(Mode::Polish))
            }
            FallbackEvent::Down(HOTKEY_LEARN_SELECTED) => {
                let _ = app.emit("hotkey://learn-selected", ());
            }
            FallbackEvent::Down(HOTKEY_VOICE_EDIT_SELECTED) => {
                let _ = app.emit("hotkey://voice-edit-selected", ());
            }
            _ => {}
        }
    }

    fn set_cancel_registration(enabled: bool, registered: &mut bool) -> Result<(), String> {
        if enabled == *registered {
            return Ok(());
        }
        if enabled {
            unsafe {
                RegisterHotKey(
                    None,
                    HOTKEY_CANCEL_RECORDING,
                    MOD_NOREPEAT,
                    windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0 as u32,
                )
            }
            .map_err(|error| {
                format!(
                    "録音キャンセル用のEscapeを登録できません。ほかのアプリで使用されている可能性があります: {error}"
                )
            })?;
            *registered = true;
        } else {
            unsafe { UnregisterHotKey(None, HOTKEY_CANCEL_RECORDING) }
                .map_err(|error| format!("録音キャンセル用のEscapeを解除できません: {error}"))?;
            *registered = false;
        }
        Ok(())
    }

    fn replace_set(
        current: &HotkeySet,
        next: &HotkeySet,
        fallback_available: bool,
    ) -> Result<(), String> {
        unregister_regular();
        match register_set(next, fallback_available) {
            Ok(()) => Ok(()),
            Err(error) => {
                unregister_regular();
                if let Err(restore_error) = register_set(current, fallback_available) {
                    tracing::error!("failed to restore previous hotkeys: {restore_error}");
                    return Err(format!(
                        "{error} 以前のショートカットの復元にも失敗しました: {restore_error}"
                    ));
                }
                Err(error)
            }
        }
    }

    fn register_set(bindings: &HotkeySet, fallback_available: bool) -> Result<(), String> {
        let entries = [
            (HOTKEY_PUSH_TO_TALK, &bindings.push_to_talk),
            (HOTKEY_HANDS_FREE_RAW, &bindings.hands_free_raw),
            (HOTKEY_HANDS_FREE_POLISH, &bindings.hands_free_polish),
            (HOTKEY_LEARN_SELECTED, &bindings.learn_selected),
            (HOTKEY_VOICE_EDIT_SELECTED, &bindings.voice_edit_selected),
        ];
        let outcome = register_entries(
            &entries,
            fallback_available,
            |id, modifiers, vk| {
                unsafe { RegisterHotKey(None, id, modifiers, vk) }
                    .map_err(|error| error.to_string())
            },
            |id| {
                let _ = unsafe { UnregisterHotKey(None, id) };
            },
        )?;
        if let Err(error) = set_fallback_bindings(outcome.fallbacks) {
            unregister_ids(&outcome.registered);
            return Err(error);
        }
        Ok(())
    }

    fn register_entries<R, U>(
        entries: &[(i32, &HotkeyBinding)],
        fallback_available: bool,
        mut register: R,
        mut unregister: U,
    ) -> Result<RegistrationOutcome, String>
    where
        R: FnMut(i32, HOT_KEY_MODIFIERS, u32) -> Result<(), String>,
        U: FnMut(i32),
    {
        let mut registered = Vec::new();
        let mut fallbacks = Vec::new();
        for &(id, binding) in entries {
            let modifiers = modifiers(binding);
            let vk = virtual_key(binding)
                .ok_or_else(|| format!("未対応のショートカットキーです: {}", binding.key))?;
            if let Err(error) = register(id, modifiers, vk) {
                if fallback_available {
                    tracing::warn!(
                        "{} could not be registered with RegisterHotKey; using keyboard hook fallback: {error}",
                        binding.display()
                    );
                    fallbacks.push(FallbackBinding {
                        id,
                        binding: binding.clone(),
                        vk,
                    });
                    continue;
                }
                for registered_id in registered {
                    unregister(registered_id);
                }
                return Err(format!(
                    "{} を登録できません。ほかのアプリで使用されている可能性があります: {error}",
                    binding.display()
                ));
            }
            registered.push(id);
        }
        Ok(RegistrationOutcome {
            registered,
            fallbacks,
        })
    }

    fn unregister_ids(ids: &[i32]) {
        for id in ids {
            let _ = unsafe { UnregisterHotKey(None, *id) };
        }
    }

    fn set_fallback_bindings(bindings: Vec<FallbackBinding>) -> Result<(), String> {
        let state = FALLBACK_STATE
            .get()
            .ok_or_else(|| "予約済みショートカットの監視が初期化されていません。".to_string())?;
        let mut state = state
            .lock()
            .map_err(|_| "予約済みショートカットの監視状態を更新できません。".to_string())?;
        let release_push_to_talk = replace_fallback_state(&mut state, bindings);
        suppress_physically_held_bindings(&mut state, |vk| unsafe {
            GetAsyncKeyState(vk as i32) < 0
        });
        if release_push_to_talk {
            if let Some(sender) = FALLBACK_EVENT_TX.get() {
                let _ = sender.send(state.capture(FallbackEvent::Up(HOTKEY_PUSH_TO_TALK), 0));
            }
        }
        Ok(())
    }

    fn replace_fallback_state(state: &mut FallbackState, bindings: Vec<FallbackBinding>) -> bool {
        let release_push_to_talk = state.held.values().any(|id| *id == HOTKEY_PUSH_TO_TALK);
        state.suppressed_until_up.extend(state.held.keys().copied());
        state.held.clear();
        state.bindings = bindings;
        release_push_to_talk
    }

    fn suppress_physically_held_bindings<F>(state: &mut FallbackState, mut is_down: F)
    where
        F: FnMut(u32) -> bool,
    {
        state.suppressed_until_up.extend(
            state
                .bindings
                .iter()
                .filter(|candidate| is_down(candidate.vk))
                .map(|candidate| candidate.vk),
        );
    }

    fn unregister_all() {
        unregister_regular();
        let _ = unsafe { UnregisterHotKey(None, HOTKEY_CANCEL_RECORDING) };
    }

    fn unregister_regular() {
        for id in [
            HOTKEY_PUSH_TO_TALK,
            HOTKEY_HANDS_FREE_RAW,
            HOTKEY_HANDS_FREE_POLISH,
            HOTKEY_LEARN_SELECTED,
            HOTKEY_VOICE_EDIT_SELECTED,
        ] {
            let _ = unsafe { UnregisterHotKey(None, id) };
        }
        let _ = set_fallback_bindings(Vec::new());
    }

    fn install_fallback_hook() -> Result<HHOOK, String> {
        let module = unsafe { GetModuleHandleW(None) }
            .map_err(|error| format!("実行モジュールを取得できません: {error}"))?;
        unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(fallback_keyboard_proc),
                HINSTANCE(module.0),
                0,
            )
        }
        .map_err(|error| format!("低レベルキーボードフックを開始できません: {error}"))
    }

    unsafe extern "system" fn fallback_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let message = wparam.0 as u32;
            let is_down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
            let is_up = message == WM_KEYUP || message == WM_SYSKEYUP;
            if is_down || is_up {
                let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                if let Some(state) = FALLBACK_STATE.get() {
                    if let Ok(mut state) = state.lock() {
                        if let Some(event) = transition_fallback_key(
                            &mut state,
                            key.vkCode,
                            is_down,
                            modifiers_match,
                        ) {
                            if let (Some(sender), Some(event)) = (FALLBACK_EVENT_TX.get(), event) {
                                let _ = sender.send(state.capture(event, key.time));
                            }
                            return LRESULT(1);
                        }
                    }
                }
            }
        }
        CallNextHookEx(HHOOK(std::ptr::null_mut()), code, wparam, lparam)
    }

    fn transition_fallback_key<M>(
        state: &mut FallbackState,
        vk: u32,
        is_down: bool,
        mut matches_modifiers: M,
    ) -> Option<Option<FallbackEvent>>
    where
        M: FnMut(&HotkeyBinding) -> bool,
    {
        if is_down && state.suppressed_until_up.contains(&vk) {
            return Some(None);
        }
        if !is_down && state.suppressed_until_up.remove(&vk) {
            return Some(None);
        }
        if is_down && state.held.contains_key(&vk) {
            return Some(None);
        }
        if !is_down {
            let matched_id = state.held.remove(&vk)?;
            return Some(
                (matched_id == HOTKEY_PUSH_TO_TALK).then_some(FallbackEvent::Up(matched_id)),
            );
        }
        let matched_id = state
            .bindings
            .iter()
            .find(|candidate| candidate.vk == vk && matches_modifiers(&candidate.binding))
            .map(|candidate| candidate.id)?;
        state.held.insert(vk, matched_id);
        Some(Some(FallbackEvent::Down(matched_id)))
    }

    fn modifiers_match(binding: &HotkeyBinding) -> bool {
        let pressed = |key| unsafe { GetAsyncKeyState(key) < 0 };
        binding.ctrl == pressed(VK_CONTROL.0 as i32)
            && binding.alt == pressed(VK_MENU.0 as i32)
            && binding.shift == pressed(VK_SHIFT.0 as i32)
            && !pressed(VK_LWIN.0 as i32)
            && !pressed(VK_RWIN.0 as i32)
    }

    fn modifiers(binding: &HotkeyBinding) -> HOT_KEY_MODIFIERS {
        let mut value = MOD_NOREPEAT;
        if binding.ctrl {
            value |= MOD_CONTROL;
        }
        if binding.alt {
            value |= MOD_ALT;
        }
        if binding.shift {
            value |= MOD_SHIFT;
        }
        value
    }

    fn virtual_key(binding: &HotkeyBinding) -> Option<u32> {
        let key = binding.key.as_str();
        if key.len() == 1 {
            let c = key.chars().next()?;
            if c.is_ascii_alphanumeric() {
                return Some(c.to_ascii_uppercase() as u32);
            }
        }
        if let Some(number) = key.strip_prefix('F').and_then(|s| s.parse::<u32>().ok()) {
            if (1..=24).contains(&number) {
                return Some(0x70 + number - 1);
            }
        }
        match key {
            "Space" => Some(0x20),
            "Enter" => Some(0x0D),
            "Tab" => Some(0x09),
            "Esc" => Some(0x1B),
            "ArrowUp" => Some(0x26),
            "ArrowDown" => Some(0x28),
            "ArrowLeft" => Some(0x25),
            "ArrowRight" => Some(0x27),
            "Backspace" => Some(0x08),
            "Delete" => Some(0x2E),
            "Insert" => Some(0x2D),
            "Home" => Some(0x24),
            "End" => Some(0x23),
            "PageUp" => Some(0x21),
            "PageDown" => Some(0x22),
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn hook_release_invalidates_press_before_worker_drains_input() {
            let mut state = FallbackState::default();
            let down = state.capture(FallbackEvent::Down(HOTKEY_PUSH_TO_TALK), 101);
            let held = down.held.unwrap();
            assert!(held.load(Ordering::Acquire));
            let _up = state.capture(FallbackEvent::Up(HOTKEY_PUSH_TO_TALK), 102);
            assert!(!held.load(Ordering::Acquire));
            let _next = state.capture(FallbackEvent::Down(HOTKEY_PUSH_TO_TALK), 103);
            assert!(!held.load(Ordering::Acquire));
        }

        #[test]
        fn buffered_key_cannot_start_after_session_finishes_even_across_tick_wrap() {
            let mut state = FallbackState::default();
            let input = state.capture(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW), 99);
            assert!(!after_last_session(input.time, 105, 100));
            assert!(!after_last_session(100, 105, 100));
            assert!(after_last_session(101, 105, 100));
            let wrap = 1u64 << 32;
            assert!(!after_last_session(u32::MAX, wrap + 2, wrap));
            assert!(after_last_session(1, wrap + 2, wrap));
        }

        #[test]
        fn release_invalidates_queued_press_and_keeps_fifo_order() {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut keys = RecordingKeys { tx, press: None };
            let before = Instant::now();
            keys.down(3, Some(115), Arc::new(AtomicBool::new(true)));
            keys.down(3, Some(115), Arc::new(AtomicBool::new(true)));
            keys.poll_release(|vk| vk == 115);
            keys.poll_release(|_| false);
            keys.up();
            keys.down(4, None, Arc::new(AtomicBool::new(true)));
            keys.poll_release(|_| panic!("hook key has its own up event"));
            let (3, RecordingKey::PushDown(Some(first)), down_at) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(!first.load(Ordering::Acquire));
            let (3, RecordingKey::PushUp(Some(deadline)), up_at) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(before <= down_at && down_at <= up_at);
            assert!(deadline >= down_at + Duration::from_millis(30));
            let (4, RecordingKey::PushDown(Some(second)), next_at) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(next_at >= up_at);
            assert!(second.load(Ordering::Acquire));
            assert!(rx.try_recv().is_err());
            keys.up();
            assert!(!second.load(Ordering::Acquire));
            assert!(matches!(
                rx.try_recv(),
                Ok((4, RecordingKey::PushUp(None), _))
            ));
        }

        fn binding(ctrl: bool, alt: bool, key: &str) -> HotkeyBinding {
            HotkeyBinding {
                ctrl,
                alt,
                shift: false,
                key: key.to_string(),
            }
        }

        #[test]
        fn reserved_or_conflicting_shortcuts_use_hook_fallback() {
            let ctrl_f1 = binding(true, false, "F1");
            let alt_space = binding(false, true, "Space");
            let regular = binding(true, false, "F8");
            let entries = [(1, &ctrl_f1), (2, &alt_space), (3, &regular)];
            let mut attempted = Vec::new();
            let outcome = register_entries(
                &entries,
                true,
                |id, _, _| {
                    attempted.push(id);
                    if id <= 2 {
                        Err("already registered".to_string())
                    } else {
                        Ok(())
                    }
                },
                |_| panic!("successful registrations must not be rolled back"),
            )
            .unwrap();

            assert_eq!(attempted, vec![1, 2, 3]);
            assert_eq!(outcome.registered, vec![3]);
            assert_eq!(
                outcome
                    .fallbacks
                    .iter()
                    .map(|candidate| (candidate.id, candidate.binding.display()))
                    .collect::<Vec<_>>(),
                vec![(1, "Ctrl + F1".to_string()), (2, "Alt + Space".to_string())]
            );
        }

        #[test]
        fn registration_failure_still_rolls_back_without_hook_fallback() {
            let first = binding(true, false, "F1");
            let second = binding(false, true, "Space");
            let entries = [(1, &first), (2, &second)];
            let mut unregistered = Vec::new();
            let error = register_entries(
                &entries,
                false,
                |id, _, _| {
                    if id == 1 {
                        Ok(())
                    } else {
                        Err("already registered".to_string())
                    }
                },
                |id| unregistered.push(id),
            )
            .unwrap_err();

            assert_eq!(unregistered, vec![1]);
            assert!(error.contains("Alt + Space"));
        }

        #[test]
        fn fallback_event_channel_preserves_ptt_release_after_a_burst() {
            let (sender, receiver) = mpsc::channel();
            for _ in 0..100 {
                sender
                    .send(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW))
                    .unwrap();
            }
            sender
                .send(FallbackEvent::Down(HOTKEY_PUSH_TO_TALK))
                .unwrap();
            sender.send(FallbackEvent::Up(HOTKEY_PUSH_TO_TALK)).unwrap();

            let events = receiver.try_iter().collect::<Vec<_>>();
            assert_eq!(events.len(), 102);
            assert!(matches!(
                events.last(),
                Some(FallbackEvent::Up(HOTKEY_PUSH_TO_TALK))
            ));
        }

        #[test]
        fn reconfiguration_releases_held_fallback_ptt_and_clears_held_keys() {
            let mut state = FallbackState::default();
            state.bindings = vec![FallbackBinding {
                id: HOTKEY_PUSH_TO_TALK,
                binding: binding(false, true, "Space"),
                vk: 0x20,
            }];
            state.held.insert(0x20, HOTKEY_PUSH_TO_TALK);

            assert!(replace_fallback_state(&mut state, Vec::new()));
            assert!(state.held.is_empty());
            assert!(state.bindings.is_empty());
            assert_eq!(state.suppressed_until_up, HashSet::from([0x20]));
            assert!(!replace_fallback_state(&mut state, Vec::new()));
        }

        #[test]
        fn reconfiguration_suppresses_repeat_until_the_physical_key_is_released() {
            let fallback = FallbackBinding {
                id: HOTKEY_HANDS_FREE_RAW,
                binding: binding(false, true, "Space"),
                vk: 0x20,
            };
            let mut state = FallbackState {
                bindings: vec![fallback.clone()],
                ..Default::default()
            };

            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |_| true),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW)))
            ));
            assert!(!replace_fallback_state(&mut state, vec![fallback.clone()]));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |_| true),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, false, |_| true),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |_| true),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW)))
            ));
        }

        #[test]
        fn held_key_repeat_stays_consumed_after_its_modifier_is_released() {
            let mut state = FallbackState {
                bindings: vec![FallbackBinding {
                    id: HOTKEY_HANDS_FREE_RAW,
                    binding: binding(false, true, "Space"),
                    vk: 0x20,
                }],
                ..Default::default()
            };

            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |binding| binding.alt),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW)))
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |_| false),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, false, |_| false),
                Some(None)
            ));
            assert!(state.held.is_empty());
        }

        #[test]
        fn held_key_cannot_retrigger_a_different_binding_for_the_same_vk() {
            let mut state = FallbackState {
                bindings: vec![
                    FallbackBinding {
                        id: HOTKEY_HANDS_FREE_RAW,
                        binding: binding(false, true, "Space"),
                        vk: 0x20,
                    },
                    FallbackBinding {
                        id: HOTKEY_HANDS_FREE_POLISH,
                        binding: binding(true, false, "Space"),
                        vk: 0x20,
                    },
                ],
                ..Default::default()
            };

            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |binding| binding.alt),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW)))
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |binding| binding.ctrl),
                Some(None)
            ));
            assert_eq!(state.held, HashMap::from([(0x20, HOTKEY_HANDS_FREE_RAW)]));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, false, |_| false),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x20, true, |binding| binding.ctrl),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_POLISH)))
            ));
        }

        #[test]
        fn newly_fallback_key_held_during_reconfiguration_waits_for_key_up() {
            let mut state = FallbackState::default();
            let fallback = FallbackBinding {
                id: HOTKEY_HANDS_FREE_RAW,
                binding: binding(true, false, "F1"),
                vk: 0x70,
            };

            assert!(!replace_fallback_state(&mut state, vec![fallback]));
            suppress_physically_held_bindings(&mut state, |vk| vk == 0x70);
            assert!(matches!(
                transition_fallback_key(&mut state, 0x70, true, |_| true),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x70, false, |_| true),
                Some(None)
            ));
            assert!(matches!(
                transition_fallback_key(&mut state, 0x70, true, |_| true),
                Some(Some(FallbackEvent::Down(HOTKEY_HANDS_FREE_RAW)))
            ));
        }

        #[test]
        fn fallback_hook_installs_with_the_executable_module_handle() {
            let hook = install_fallback_hook().unwrap();
            unsafe { UnhookWindowsHookEx(hook) }.unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(key: &str) -> HotkeyBinding {
        HotkeyBinding {
            key: key.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn normalizes_supported_key_names() {
        assert_eq!(normalize_binding(&binding("escape")).unwrap().key, "Esc");
        assert_eq!(normalize_binding(&binding("f24")).unwrap().key, "F24");
        assert_eq!(normalize_binding(&binding("a")).unwrap().key, "A");
        assert_eq!(normalize_binding(&binding("pgdn")).unwrap().key, "PageDown");
    }

    #[test]
    fn rejects_unsupported_keys() {
        assert!(normalize_binding(&binding(";")).is_err());
        assert!(normalize_binding(&binding("F25")).is_err());
        assert!(normalize_binding(&binding("Control")).is_err());
    }

    #[test]
    fn rejects_duplicate_bindings() {
        let duplicate = HotkeyBinding::push_to_talk_default();
        let set = HotkeySet::new(
            duplicate.clone(),
            HotkeyBinding::hands_free_raw_default(),
            HotkeyBinding::hands_free_polish_default(),
            HotkeyBinding::learn_selected_default(),
            duplicate,
        );
        assert!(set.validate_and_normalize().is_err());
    }

    #[test]
    fn rejects_duplicates_across_every_regular_binding_pair() {
        for (left, right) in [
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (1, 2),
            (1, 3),
            (1, 4),
            (2, 3),
            (2, 4),
            (3, 4),
        ] {
            let mut bindings = [
                binding("F4"),
                binding("F6"),
                binding("F7"),
                binding("F8"),
                binding("F9"),
            ];
            bindings[right] = bindings[left].clone();
            let [push_to_talk, hands_free_raw, hands_free_polish, learn_selected, voice_edit_selected] =
                bindings;
            assert!(HotkeySet::new(
                push_to_talk,
                hands_free_raw,
                hands_free_polish,
                learn_selected,
                voice_edit_selected,
            )
            .validate_and_normalize()
            .is_err());
        }
    }

    #[test]
    fn accepts_single_key_binding() {
        let set = HotkeySet::new(
            binding("F4"),
            binding("F6"),
            binding("F7"),
            binding("F8"),
            binding("M"),
        );
        assert!(set.validate_and_normalize().is_ok());
    }
}
