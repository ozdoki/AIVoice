import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

// USD/minute, same adopted ASR rates as local_data.rs.
const rates = new Map([
  ["gpt-4o-mini-transcribe", 0.003],
  ["gpt-4o-transcribe", 0.006],
  ["whisper-1", 0.006],
  ["gpt-transcribe", 0.0045],
  ["gpt-realtime-whisper", 0.017],
]);

function characters(text) {
  return [...text.normalize("NFKC").replace(/\s/gu, "")];
}

function distance(reference, hypothesis) {
  const row = Array.from({ length: hypothesis.length + 1 }, (_, i) => i);
  for (const a of reference) {
    let diagonal = row[0]++;
    for (let j = 1; j < row.length; j++) {
      const above = row[j];
      row[j] = Math.min(above + 1, row[j - 1] + 1, diagonal + Number(a !== hypothesis[j - 1]));
      diagonal = above;
    }
  }
  return row[hypothesis.length];
}

export function compare(cases) {
  if (!Array.isArray(cases) || !cases.length) throw Error("No cases");
  const models = Object.keys(cases[0].results);
  if (models.length < 2 || models.some((model) => !rates.has(model))) throw Error("Invalid models");
  const groups = new Map();
  for (const { category, reference, results } of cases) {
    const expected = characters(reference);
    if (!["ja", "numbers", "names", "mixed"].includes(category) || !expected.length ||
        Object.keys(results).length !== models.length) throw Error("Invalid case");
    for (const model of models) {
      const { text, ms } = results[model];
      if (!Number.isFinite(ms) || ms < 0) throw Error("Invalid timing");
      const errors = distance(expected, characters(text));
      for (const group of [category, "all"]) {
        const key = group + "/" + model;
        if (!groups.has(key)) groups.set(key, { group, model, errors: 0, chars: 0, times: [] });
        const row = groups.get(key);
        row.errors += errors;
        row.chars += expected.length;
        row.times.push(ms);
      }
    }
  }
  const rows = [...groups.values()].map(({ group, model, errors, chars, times }) => {
    times.sort((a, b) => a - b);
    const n = times.length;
    return {
      group, model, n, errors, chars,
      cerPercent: Number((100 * errors / chars).toFixed(3)),
      medianMs: (times[Math.floor((n - 1) / 2)] + times[Math.floor(n / 2)]) / 2,
      p95Ms: times[Math.ceil(n * 0.95) - 1],
      usdPerMin: rates.get(model),
    };
  });
  return rows.sort((a, b) => Number(a.group === "all") - Number(b.group === "all"));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const cases = JSON.parse(readFileSync(process.argv[2], "utf8").replace(/^\uFEFF/, ""));
    console.table(compare(cases));
  } catch {
    // A JSON parser exception can include fragments of a transcript.
    console.error("比較ファイルを読み込めません。形式と全ケースのモデル・所要時間を確認してください。");
    process.exitCode = 1;
  }
}
