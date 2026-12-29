// One recording clock that every clip follows. The clock, not any video, owns
// time: a clip only plays while the clock is inside it, and is nudged back
// whenever it drifts. The clock holds while an active clip is still loading.

export interface SyncedClip {
  readonly video: HTMLVideoElement;
  /** Visible start in Unix seconds, excluding any decoder preroll. */
  readonly startTime: number;
  /** Duration of the visible interval. */
  readonly durationSeconds: number;
  /** Extra media before the visible start, used to decode from a keyframe. */
  readonly prerollSeconds?: number;
  /** Failed clips do not hold the recording clock. */
  readonly failed: boolean;
  /** Called with true when the clock is outside the visible interval. */
  setIdle(idle: boolean): void;
}

// Beyond this drift a playing clip seeks; below it, small rate changes would
// be invisible anyway.
const PLAYING_DRIFT_TOLERANCE_SECONDS = 0.2;
const PAUSED_DRIFT_TOLERANCE_SECONDS = 0.02;
const HAVE_FUTURE_DATA = 3;
// Above this rate browsers cannot decode every frame of every clip, so clips
// stop playing and skim instead: each jumps to the clock whenever its last
// jump has finished, and the clock never waits for them.
export const MAXIMUM_CONTINUOUS_PLAYBACK_RATE = 4;

function clipIsLoading(clip: SyncedClip): boolean {
  return (
    !clip.failed &&
    (clip.video.seeking || clip.video.readyState < HAVE_FUTURE_DATA)
  );
}

export type ClockListener = (
  currentTime: number,
  playing: boolean,
  buffering: boolean,
) => void;

type PlaybackMode = "paused" | "buffering" | "playing" | "skimming";

export class RecordingClock {
  currentTime: number;
  playing = false;
  playbackRate = 1;
  private lastFrameAt: number | null = null;
  private frame: number | null;
  private readonly listeners = new Set<ClockListener>();

  constructor(
    readonly startTime: number,
    readonly endTime: number,
    private clips: readonly SyncedClip[],
  ) {
    this.currentTime = startTime;
    this.frame = requestAnimationFrame((now) => this.advance(now));
  }

  /** Replace the buffered clips without resetting the clock or playback rate. */
  setClips(clips: readonly SyncedClip[]): void {
    if (this.frame === null) return;
    for (const removed of this.clips) {
      if (!clips.includes(removed) && !removed.video.paused)
        removed.video.pause();
    }
    this.clips = clips;
  }

  onChange(listener: ClockListener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  destroy(): void {
    if (this.frame === null) return;
    cancelAnimationFrame(this.frame);
    this.frame = null;
    this.playing = false;
    for (const clip of this.clips) if (!clip.video.paused) clip.video.pause();
    this.listeners.clear();
  }

  play(): void {
    if (this.frame === null) return;
    if (this.currentTime >= this.endTime) this.currentTime = this.startTime;
    if (!this.playing) this.lastFrameAt = null;
    this.playing = true;
  }

  pause(): void {
    this.playing = false;
  }

  togglePlaying(): void {
    if (this.playing) this.pause();
    else this.play();
  }

  seek(time: number): void {
    if (this.frame === null) return;
    this.lastFrameAt = null;
    this.currentTime = Math.min(this.endTime, Math.max(this.startTime, time));
    this.syncClips(this.playbackMode());
    this.notify();
  }

  private advance(now: number): void {
    if (this.frame === null) return;
    const elapsedSeconds =
      this.lastFrameAt === null ? 0 : (now - this.lastFrameAt) / 1000;
    this.lastFrameAt = now;
    const mode = this.playbackMode();
    if (mode === "playing" || mode === "skimming") {
      const targetTime = Math.min(
        this.endTime,
        this.currentTime + elapsedSeconds * this.playbackRate,
      );
      this.currentTime =
        mode === "playing" ? this.stopAtLoadingClip(targetTime) : targetTime;
      if (this.currentTime >= this.endTime) this.playing = false;
    }
    this.syncClips(this.playbackMode());
    this.notify();
    if (this.frame !== null)
      this.frame = requestAnimationFrame((next) => this.advance(next));
  }

  get buffering(): boolean {
    return this.playbackMode() === "buffering";
  }

  private playbackMode(): PlaybackMode {
    if (!this.playing) return "paused";
    if (this.playbackRate > MAXIMUM_CONTINUOUS_PLAYBACK_RATE) return "skimming";
    return this.activeClipIsLoading() ? "buffering" : "playing";
  }

  private activeClipIsLoading(): boolean {
    return this.clips.some(
      (clip) => this.clipOffset(clip) !== null && clipIsLoading(clip),
    );
  }

  private stopAtLoadingClip(targetTime: number): number {
    // An animation frame can cross an entire clip without sampling its time range.
    let nextTime = targetTime;
    for (const clip of this.clips) {
      if (
        clip.startTime > this.currentTime &&
        clip.startTime < nextTime &&
        clip.durationSeconds > 0 &&
        clipIsLoading(clip)
      )
        nextTime = clip.startTime;
    }
    return nextTime;
  }

  // Seconds into the clip, or null while the clock is outside it.
  private clipOffset(clip: SyncedClip): number | null {
    const offset = this.currentTime - clip.startTime;
    return offset >= 0 && offset < clip.durationSeconds ? offset : null;
  }

  private syncClips(mode: PlaybackMode): void {
    for (const clip of this.clips) {
      const clipOffset = this.clipOffset(clip);
      const offset =
        clipOffset === null ? null : clipOffset + (clip.prerollSeconds ?? 0);
      const { video } = clip;
      clip.setIdle(offset === null);
      if (this.frame === null) return;
      if (clip.failed || offset === null) {
        if (!video.paused) video.pause();
        continue;
      }
      // Faster playback drifts further between frames before it shows.
      const tolerance =
        mode === "playing"
          ? PLAYING_DRIFT_TOLERANCE_SECONDS * Math.max(1, this.playbackRate)
          : PAUSED_DRIFT_TOLERANCE_SECONDS;
      // A short keyframe prefix can fit inside the normal drift tolerance.
      // It still belongs to the previous window and must never be replayed.
      if (
        !video.seeking &&
        (video.currentTime < (clip.prerollSeconds ?? 0) ||
          Math.abs(video.currentTime - offset) > tolerance)
      )
        video.currentTime = offset;
      if (mode === "skimming") {
        if (!video.paused) video.pause();
        continue;
      }
      if (video.playbackRate !== this.playbackRate)
        video.playbackRate = this.playbackRate;
      // A play request can start a deferred load. Ready clips still hold
      // their positions until the clock can resume.
      const shouldPlay =
        mode === "playing" ||
        (mode === "buffering" && video.readyState < HAVE_FUTURE_DATA);
      if (shouldPlay && video.paused) void video.play().catch(() => undefined);
      else if (!shouldPlay && !video.paused) video.pause();
    }
  }

  private notify(): void {
    for (const listener of this.listeners)
      listener(this.currentTime, this.playing, this.buffering);
  }
}
