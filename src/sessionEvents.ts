import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Mode, PolishPreset, PolishState, RecordingState, SessionPhase } from "./types";

export interface SessionUiEvent {
  state: RecordingState;
  mode: Mode;
  polish_preset: PolishPreset | null;
  phase: SessionPhase;
  elapsed_ms?: number;
  raw_text?: string | null;
  final_text?: string | null;
  history_id?: string | null;
  polish_state?: PolishState | null;
  error?: string | null;
}

// 画面の準備より先に始まった録音を復元する。終了通知や新しい録音を古い応答で上書きしない。
export async function listenToSession(
  onState: (event: SessionUiEvent) => void,
  onPhase: (phase: SessionPhase) => void,
  onError: (error: unknown) => void
) {
  let disposed = false;
  let receivedState = false;
  let phaseVersion = 0;
  const offPhase = await listen<{ phase: SessionPhase }>("session://phase-changed", ({ payload }) => {
    if (disposed) return;
    phaseVersion++;
    if (receivedState) onPhase(payload.phase);
  });
  const offState = await listen<SessionUiEvent>("session://state-changed", ({ payload }) => {
    if (disposed) return;
    receivedState = true;
    onState(payload);
  }).catch((error) => {
    offPhase();
    throw error;
  });

  const restore = async () => {
    while (!disposed && !receivedState) {
      const version = phaseVersion;
      const snapshot = await invoke<SessionUiEvent | null>("get_active_recording");
      if (disposed || receivedState) return;
      if (version !== phaseVersion) continue;
      receivedState = true;
      if (snapshot) onState(snapshot);
      return;
    }
  };
  void restore().catch(onError);
  return () => {
    disposed = true;
    offState();
    offPhase();
  };
}
