import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { mock, test } from "node:test";
import { runInNewContext } from "node:vm";

const source = await readFile(new URL("../content/marty/browser-audio.js", import.meta.url), "utf8");
const release = await readFile(new URL("../content/marty/release-v1.html", import.meta.url), "utf8");
const mixer = release.match(/class Audio \{[\s\S]*?(?=Audio\.ctx = new AudioContext\(\);)/)[0];

function player(navigator = {}) {
  const window = new EventTarget();
  const document = new EventTarget();
  document.hidden = false;
  const emulator = { isPaused: false };
  const schedule = mock.fn();
  const context = {
    state: "suspended", currentTime: 1, sampleRate: 48000,
    resume: mock.fn(async () => { context.state = "running"; }),
    createBuffer: () => ({ getChannelData: () => new Float32Array(1) }),
    createBufferSource: () => ({ connect() {}, start: schedule }),
  };
  runInNewContext(`${mixer}\nAudio.ctx = context;\n${source}\nemulator.audio = new BrowserAudio(wasm, 0);`, {
    context, window, document, navigator, emulator,
    wasm: { _get_audio_buffer_ptr: () => 0, _get_audio_buffer_capacity: () => 2 },
    makeWasmBuffer: () => Uint8Array.of(24, 36), vm: { volume: 0.5 }, AUDIO_LATENCY_SEC: 0.1, AUDIO_FRAMES: 1,
  });
  return { window, document, context, emulator, audio: emulator.audio, schedule };
}

function gesture(window, type) {
  window.dispatchEvent(Object.defineProperty(new Event(type), "isTrusted", { value: true }));
}

test("a genuine touch can retry a denied or still-pending audio unlock", () => {
  const navigator = { audioSession: { type: "auto" } };
  const { window, context, audio, schedule } = player(navigator);
  context.resume.mock.mockImplementationOnce(() => Promise.reject(new Error("NotAllowedError")));
  context.resume.mock.mockImplementationOnce(() => new Promise(() => {}), 1);
  window.dispatchEvent(new Event("keydown"));
  assert.equal(context.resume.mock.callCount(), 0);
  gesture(window, "touchend");
  assert.equal(navigator.audioSession.type, "playback");
  gesture(window, "pointerup");
  audio.pushBuffer();
  assert.equal(context.state, "suspended");
  assert.equal(schedule.mock.callCount(), 0);
  gesture(window, "touchend");
  audio.pushBuffer();
  assert.equal(context.resume.mock.callCount(), 3);
  assert.equal(schedule.mock.callCount(), 1);
});

test("audio scheduling and foreground recovery respect an interruption and game pause", () => {
  const { window, document, context, emulator, audio, schedule } = player();
  document.dispatchEvent(new Event("visibilitychange"));
  assert.equal(context.resume.mock.callCount(), 0);
  gesture(window, "pointerup");
  audio.pushBuffer();
  context.state = "interrupted";
  document.hidden = true;
  audio.pushBuffer();
  assert.equal(audio.startSec, 0);
  assert.equal(schedule.mock.callCount(), 1);
  document.dispatchEvent(new Event("visibilitychange"));
  gesture(window, "pointerup");
  document.hidden = false;
  emulator.isPaused = true;
  window.dispatchEvent(new Event("pageshow"));
  gesture(window, "pointerup");
  assert.equal(context.resume.mock.callCount(), 1);
  emulator.isPaused = false;
  document.dispatchEvent(new Event("visibilitychange"));
  audio.pushBuffer();
  assert.equal(context.resume.mock.callCount(), 2);
  assert.equal(schedule.mock.callCount(), 2);
});

test("unavailable or restricted Audio Session still permits Web Audio playback", () => {
  for (const navigator of [{}, { audioSession: { set type(value) { throw new Error(value); } } }]) {
    const { window, context, audio, schedule } = player(navigator);
    gesture(window, "pointerup");
    audio.pushBuffer();
    assert.equal(context.resume.mock.callCount(), 1);
    assert.equal(schedule.mock.callCount(), 1);
  }
});
