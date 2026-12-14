import assert from "node:assert/strict";
import test from "node:test";
import { compare } from "../scripts/compare-asr.mjs";

const cases = [
  ["ja", "今日は晴れ。", "今日は晴れ。"],
  ["numbers", "１２３", "13"],
  ["names", "KoeType", "KoeTypo"],
  ["mixed", "音声 API", "音声API!"],
].map(([category, reference, text], i) => ({
  category, reference,
  results: {
    "gpt-transcribe": { text, ms: (i + 1) * 10 },
    "gpt-realtime-whisper": { text: reference, ms: 5 },
  },
}));

test("ASR comparison aggregates edits by reference length and reports paired latency and rates", () => {
  const rows = compare(cases);
  assert.equal(rows.length, 10);
  assert.deepEqual(rows.slice(-2), [
    { group: "all", model: "gpt-transcribe", n: 4, errors: 3, chars: 21, cerPercent: 14.286,
      medianMs: 25, p95Ms: 40, usdPerMin: 0.0045 },
    { group: "all", model: "gpt-realtime-whisper", n: 4, errors: 0, chars: 21, cerPercent: 0,
      medianMs: 5, p95Ms: 5, usdPerMin: 0.017 },
  ]);
  assert.ok(!JSON.stringify(rows).includes("KoeType"));
});

test("ASR comparison rejects unpaired or invalid measurements", () => {
  assert.throws(() => compare([...cases, { ...cases[0], results: {} }]));
  const invalid = structuredClone(cases);
  invalid[0].results["gpt-transcribe"].ms = -1;
  assert.throws(() => compare(invalid));
});
