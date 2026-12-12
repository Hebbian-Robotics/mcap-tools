import { afterEach, expect, test, vi } from "vitest";
import { RecordingClock, type SyncedClip } from "../src/playback-clock.js";

afterEach(() => vi.unstubAllGlobals());

function animationFrames() {
  const pending = new Map<number, FrameRequestCallback>();
  let frameId = 0;
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    pending.set(++frameId, callback);
    return frameId;
  });
  vi.stubGlobal("cancelAnimationFrame", (id: number) => pending.delete(id));
  return {
    pending,
    tick(now: number) {
      expect(pending.size).toBeGreaterThan(0);
      for (const id of [...pending.keys()]) {
        const callback = pending.get(id);
        pending.delete(id);
        callback?.(now);
      }
    },
  };
}

function cameraClip(readyState: number): SyncedClip & { failed: boolean } {
  const video = {
    seeking: false,
    readyState,
    paused: true,
    currentTime: 0,
    playbackRate: 1,
    play() {
      this.paused = false;
      return Promise.resolve();
    },
    pause() {
      this.paused = true;
    },
  };
  return {
    video: video as HTMLVideoElement,
    startTime: 0,
    durationSeconds: 10,
    failed: false,
    setIdle: () => {},
    cacheLocally: async () => {},
  };
}

test("a failed active clip does not hold other cameras or the recording clock", () => {
  const frames = animationFrames();
  const failedClip = cameraClip(0);
  const workingClip = cameraClip(4);
  const clock = new RecordingClock(0, 10, [failedClip, workingClip]);
  clock.play();
  frames.tick(0);
  expect(clock.buffering).toBe(true);
  expect(workingClip.video.paused).toBe(true);
  failedClip.failed = true;
  frames.tick(1000);
  expect(clock.buffering).toBe(false);
  expect(clock.currentTime).toBe(1);
  expect(workingClip.video.currentTime).toBe(1);
  expect(workingClip.video.paused).toBe(false);
});

test("destroying the clock during notification stops the animation loop", () => {
  const frames = animationFrames();
  const clock = new RecordingClock(0, 10, []);
  const destroyOnChange = vi.fn(() => clock.destroy());
  clock.onChange(destroyOnChange);
  frames.tick(0);
  expect(destroyOnChange).toHaveBeenCalled();
  expect(frames.pending.size).toBe(0);
});

test("destroy during setIdle stops the current frame and its successors", () => {
  const frames = animationFrames();
  const firstClip = cameraClip(4);
  const secondClip = cameraClip(4);
  const play = vi.spyOn(firstClip.video, "play");
  const laterListener = vi.fn();
  const clock = new RecordingClock(0, 1, [firstClip, secondClip]);
  firstClip.setIdle = vi.fn(() => clock.destroy());
  secondClip.setIdle = vi.fn();
  clock.onChange(laterListener);
  clock.play();
  frames.tick(0);
  expect(firstClip.setIdle).toHaveBeenCalled();
  expect(firstClip.video.paused).toBe(true);
  expect(play).not.toHaveBeenCalled();
  expect(secondClip.setIdle).not.toHaveBeenCalled();
  expect(laterListener).not.toHaveBeenCalled();
  expect(frames.pending.size).toBe(0);
  clock.destroy();
  expect(frames.pending.size).toBe(0);
});
