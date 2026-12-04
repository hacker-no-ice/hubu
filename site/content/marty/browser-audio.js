/* global emulator */
// Included in the cartridge player's classic script, where Audio is its PCM mixer.
class BrowserAudio extends Audio {
  startPlayback(event) {
    if (!event.isTrusted || emulator?.audio !== this || emulator.isPaused || document.hidden) return;
    if (!this.started) {
      try {
        // On iOS the default Web Audio route can be muted by the ringer switch.
        if (navigator.audioSession) navigator.audioSession.type = "playback";
      } catch {
        // Webviews can expose the API without allowing a category change.
      }
      this.started = true;
    }
    // The release registers this handler for touchend, click and keydown. Keep
    // those listeners active so another gesture can recover an interrupted context.
    this.resume();
  }

  resume() {
    const context = Audio.ctx;
    if (!this.started || document.hidden || context.state === "running" || context.state === "closed") return;
    this.startSec = 0;
    // Call from the gesture itself. A denied or pending request must not consume the next tap.
    context.resume().catch(() => {});
  }

  pushBuffer() {
    if (Audio.ctx.state !== "running") {
      // The audio clock is stopped. Queuing samples now would replay stale effects later.
      this.startSec = 0;
      return;
    }
    super.pushBuffer();
  }

  static resumeVisibleGame() {
    if (emulator && !emulator.isPaused && !document.hidden) emulator.audio.resume();
  }
}

document.addEventListener("visibilitychange", BrowserAudio.resumeVisibleGame);
window.addEventListener("pageshow", BrowserAudio.resumeVisibleGame);
window.addEventListener("pointerup", event => emulator?.audio.startPlayback(event), true);
