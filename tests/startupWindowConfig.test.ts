import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

test("startup webviews wait until persisted settings can be published", () => {
  const config = JSON.parse(
    readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"),
  );

  assert.ok(config.app.windows.some((window: { label: string }) => window.label === "main"));
  assert.ok(config.app.windows.some((window: { label: string }) => window.label === "floating-bar"));
  for (const window of config.app.windows) {
    assert.equal(window.create, false, `${window.label} must wait for startup settings`);
  }
});
