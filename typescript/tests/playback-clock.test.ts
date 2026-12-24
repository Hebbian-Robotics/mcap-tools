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
  };
}

test("resuming after a long frame gap does not count paused time", () => {
  const frames = animationFrames();
  const clock = new RecordingClock(0, 10, []);
  clock.play();
  frames.tick(0);
  frames.tick(1000);
  clock.pause();
  frames.tick(2000);
  clock.play();
  frames.tick(32000);
  expect(clock.currentTime).toBe(1);
  expect(clock.playing).toBe(true);
  clock.play();
  frames.tick(33000);
  expect(clock.currentTime).toBe(2);
  clock.destroy();
});

test("a seek during playback discards elapsed time before the seek", () => {
  const frames = animationFrames();
  const clock = new RecordingClock(0, 10, []);
  clock.play();
  frames.tick(0);
  clock.seek(4);
  frames.tick(5000);
  expect(clock.currentTime).toBe(4);
  frames.tick(5500);
  expect(clock.currentTime).toBe(4.5);
  clock.destroy();
});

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

test("continuous playback stops at the earliest crossed loading clip", () => {
  const frames = animationFrames();
  const firstIdle = vi.fn();
  const laterIdle = vi.fn();
  const first = {
    ...cameraClip(0),
    startTime: 1,
    durationSeconds: 0.2,
    setIdle: firstIdle,
  };
  const later = {
    ...cameraClip(0),
    startTime: 1.5,
    durationSeconds: 0.2,
    setIdle: laterIdle,
  };
  const failed = {
    ...cameraClip(0),
    startTime: 0.93,
    durationSeconds: 0.2,
    failed: true,
  };
  const empty = { ...cameraClip(0), startTime: 0.95, durationSeconds: 0 };
  const ready = { ...cameraClip(4), startTime: 0.97, durationSeconds: 0.2 };
  const clock = new RecordingClock(0.9, 3, [
    later,
    ready,
    failed,
    empty,
    first,
  ]);

  clock.play();
  frames.tick(0);
  frames.tick(1000);
  expect(clock.currentTime).toBe(1);
  expect(clock.buffering).toBe(true);
  expect(firstIdle).toHaveBeenLastCalledWith(false);
  expect(first.video.paused).toBe(false);
  expect(laterIdle).toHaveBeenLastCalledWith(true);

  frames.tick(1100);
  expect(clock.currentTime).toBe(1);
  Object.defineProperty(first.video, "readyState", { value: 4 });
  frames.tick(1150);
  expect(clock.buffering).toBe(false);
  expect(clock.currentTime).toBeCloseTo(1.05);
});

test("skimming advances past crossed loading clips without buffering", () => {
  const frames = animationFrames();
  const loading = { ...cameraClip(0), startTime: 1, durationSeconds: 0.2 };
  const clock = new RecordingClock(0.9, 3, [loading]);
  clock.playbackRate = 8;

  clock.play();
  frames.tick(0);
  frames.tick(100);
  expect(clock.currentTime).toBeCloseTo(1.7);
  expect(clock.buffering).toBe(false);
  expect(loading.video.paused).toBe(true);
});

test("skimming seeks a paused clip to the clock after its last seek finishes", () => {
  const frames = animationFrames();
  const clip = cameraClip(4);
  const clock = new RecordingClock(0, 10, [clip]);
  clock.playbackRate = 8;
  clock.play();
  frames.tick(0);
  frames.tick(250);
  expect(clip.video.currentTime).toBe(2);
  expect(clip.video.paused).toBe(true);

  Object.defineProperty(clip.video, "seeking", { value: true, writable: true });
  frames.tick(500);
  expect(clock.currentTime).toBe(4);
  expect(clip.video.currentTime).toBe(2);
  Object.defineProperty(clip.video, "seeking", { value: false });
  frames.tick(625);
  expect(clip.video.currentTime).toBe(5);
});

test("continuous playback applies the clock rate to its clips", () => {
  const frames = animationFrames();
  const clip = cameraClip(4);
  const clock = new RecordingClock(0, 10, [clip]);
  clock.playbackRate = 2;
  clock.play();
  frames.tick(0);
  expect(clip.video.playbackRate).toBe(2);
  expect(clip.video.paused).toBe(false);
});

test("an unsubscribed listener no longer receives clock updates", () => {
  const frames = animationFrames();
  const clock = new RecordingClock(0, 10, []);
  const listener = vi.fn();
  const unsubscribe = clock.onChange(listener);
  frames.tick(0);
  expect(listener).toHaveBeenCalledTimes(1);
  unsubscribe();
  frames.tick(16);
  expect(listener).toHaveBeenCalledTimes(1);
  clock.destroy();
});

test("togglePlaying follows the current playback state", () => {
  animationFrames();
  const clock = new RecordingClock(0, 10, []);
  clock.togglePlaying();
  expect(clock.playing).toBe(true);
  clock.togglePlaying();
  expect(clock.playing).toBe(false);
  clock.destroy();
});

test("seeks stay within the recording", () => {
  animationFrames();
  const clock = new RecordingClock(5, 10, []);
  clock.seek(12);
  expect(clock.currentTime).toBe(10);
  clock.seek(1);
  expect(clock.currentTime).toBe(5);
});

test("playback stops at the end and restarts from the beginning", () => {
  const frames = animationFrames();
  const clock = new RecordingClock(5, 6, []);
  clock.play();
  frames.tick(0);
  frames.tick(3000);
  expect(clock.currentTime).toBe(6);
  expect(clock.playing).toBe(false);

  clock.play();
  expect(clock.currentTime).toBe(5);
  expect(clock.playing).toBe(true);
});
