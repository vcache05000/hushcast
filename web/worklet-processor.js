// Conservative jitter buffer with one-jump stall growth, +-0.2% drift resampling, and click-free underrun/overflow handling.
class HushcastRingProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.sampleRate = 48000;
    this.capacityFrames = 48000 * 3; // 3 s stereo ring buffer
    this.left = new Float32Array(this.capacityFrames);
    this.right = new Float32Array(this.capacityFrames);
    this.readPos = 0.0; // fractional read index for +-0.2% linear-interp drift compensation
    this.writeIdx = 0;
    this.available = 0;

    this.mode = "auto"; // "auto" | "stable" | "low_150" | "very_low_80" | "min_40"
    this.targetMs = 400;
    this.primed = false;
    this.underruns = 0;
    this.overflowDrops = 0;
    this.lastL = 0;
    this.lastR = 0;
    this.fadeInLeft = 0;

    // Adaptation state
    this.lastTroubleMs = null;
    this.lastShrinkMs = 0;
    this.stalls2m = []; // [{ ts, gapMs }]
    this.maxRecentGapMs = 0;
    this.elapsedMs = 0;
    this.lastTickCheckMs = 0;
    this.processCount = 0;

    this.port.onmessage = (ev) => {
      const msg = ev.data;
      if (!msg) return;
      if (msg.type === "mode") {
        const m = msg.mode === "low_latency" ? "low_150" : (msg.mode || "auto");
        this.mode = m;
        if (this.mode === "min_40") {
          this.targetMs = 40;
        } else if (this.mode === "very_low_80") {
          this.targetMs = 80;
        } else if (this.mode === "low_150") {
          this.targetMs = 150;
        } else if (this.mode === "stable") {
          this.targetMs = Math.max(400, this.targetMs);
        } else {
          this.targetMs = Math.max(60, Math.min(1500, this.targetMs));
        }
        this.trimToMaxAllowed(0);
      } else if (msg.type === "gap") {
        const gapMs = msg.gapMs || 0;
        if (gapMs > this.maxRecentGapMs) this.maxRecentGapMs = gapMs;
        if (gapMs > this.targetMs) {
          this.onStallOrUnderrun(gapMs);
        }
      } else if (msg.type === "flush") {
        this.readPos = 0.0;
        this.writeIdx = 0;
        this.available = 0;
        this.primed = false;
      } else if (msg.type === "reset_stats") {
        this.underruns = 0;
      } else if (msg.type === "pcm16") {
        this.pushPcm16(msg.buffer);
      } else if (msg.type === "f32") {
        this.pushF32(msg.buffer);
      }
    };
  }

  isFixedLowMode() {
    return this.mode === "low_150" || this.mode === "very_low_80" || this.mode === "min_40";
  }

  primeThresholdFrames() {
    // At least 2 frames = 40 ms, matching the mode's target with no extra hidden pre-roll.
    return Math.floor((Math.max(40, this.targetMs) / 1000) * this.sampleRate);
  }

  onStallOrUnderrun(gapMs) {
    const now = this.elapsedMs;
    this.stalls2m = this.stalls2m.filter((s) => now - s.ts <= 120000);
    this.stalls2m.push({ ts: now, gapMs });
    this.lastTroubleMs = now;
    this.lastShrinkMs = now;

    if (this.isFixedLowMode()) return;
    let maxStall = gapMs;
    for (const s of this.stalls2m) {
      if (s.gapMs > maxStall) maxStall = s.gapMs;
    }
    const desired = Math.round(maxStall * 1.5 + 50);
    const floor = this.mode === "stable" ? 400 : 60;
    const next = Math.max(floor, Math.min(1500, desired));
    if (next > this.targetMs) {
      this.targetMs = next;
    }
  }

  tickAdaptation() {
    const now = this.elapsedMs;
    if (now - this.lastTickCheckMs < 5000) return;
    this.lastTickCheckMs = now;

    if (this.maxRecentGapMs > Math.max(45, this.targetMs * 0.6)) {
      this.lastTroubleMs = now;
      this.maxRecentGapMs = 0;
      return;
    }
    this.maxRecentGapMs = 0;

    if (this.mode !== "auto") return;
    const quietSince = this.lastTroubleMs !== null ? this.lastTroubleMs : 0;
    const requiredQuietMs = this.lastTroubleMs !== null ? 30000 : 10000;
    if (now - quietSince >= requiredQuietMs && now - this.lastShrinkMs >= 5000 && this.targetMs > 60) {
      const step = Math.max(20, Math.round((this.targetMs - 60) * 0.25));
      this.targetMs = Math.max(60, this.targetMs - step);
      this.lastShrinkMs = now;
    }
  }

  maxExcessMs() {
    if (this.mode === "min_40" || this.mode === "very_low_80") return 40;
    if (this.mode === "low_150") return 60;
    return 200;
  }

  trimToMaxAllowed(incomingFrames) {
    const maxFrames = Math.floor(((this.targetMs + this.maxExcessMs()) / 1000) * this.sampleRate);
    if (this.available + incomingFrames > maxFrames) {
      const targetFrames = Math.floor((this.targetMs / 1000) * this.sampleRate);
      const toDrop = Math.min(this.available, Math.max(0, this.available + incomingFrames - targetFrames));
      if (toDrop <= 0) return;
      this.readPos = (this.readPos + toDrop) % this.capacityFrames;
      this.available -= toDrop;
      this.overflowDrops += 1;
      const base = Math.floor(this.readPos);
      const fadeLen = Math.min(64, this.available);
      for (let i = 0; i < fadeLen; i++) {
        const idx = (base + i) % this.capacityFrames;
        const g = i / fadeLen;
        this.left[idx] = this.lastL * (1 - g) + this.left[idx] * g;
        this.right[idx] = this.lastR * (1 - g) + this.right[idx] * g;
      }
      this.port.postMessage({ type: "overflow_drop", droppedMs: (toDrop / this.sampleRate) * 1000 });
    }
  }

  handleOverflow(incomingFrames) {
    this.trimToMaxAllowed(incomingFrames);
  }

  pushPcm16(arrayBuffer) {
    const view = new Int16Array(arrayBuffer);
    const frames = Math.floor(view.length / 2);
    this.handleOverflow(frames);

    for (let i = 0; i < frames; i++) {
      this.left[this.writeIdx] = view[i * 2] / 32768.0;
      this.right[this.writeIdx] = view[i * 2 + 1] / 32768.0;
      this.writeIdx = (this.writeIdx + 1) % this.capacityFrames;
    }
    this.available = Math.min(this.capacityFrames, this.available + frames);
    const targetFrames = this.primeThresholdFrames();
    if (!this.primed && this.available >= targetFrames) {
      this.primed = true;
      this.fadeInLeft = 64;
    }
  }

  pushF32(arrayBuffer) {
    const view = new Float32Array(arrayBuffer);
    const frames = Math.floor(view.length / 2);
    this.handleOverflow(frames);

    for (let i = 0; i < frames; i++) {
      this.left[this.writeIdx] = view[i * 2];
      this.right[this.writeIdx] = view[i * 2 + 1];
      this.writeIdx = (this.writeIdx + 1) % this.capacityFrames;
    }
    this.available = Math.min(this.capacityFrames, this.available + frames);
    const targetFrames = this.primeThresholdFrames();
    if (!this.primed && this.available >= targetFrames) {
      this.primed = true;
      this.fadeInLeft = 64;
    }
  }

  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length < 2) return true;
    const outL = output[0];
    const outR = output[1];
    const n = outL.length;
    this.elapsedMs += (n / this.sampleRate) * 1000;
    this.tickAdaptation();

    // Gentle playback rate adjustment for PC/phone clock drift and draining excess buffer
    const availMs = (this.available / this.sampleRate) * 1000;
    const errMs = availMs - this.targetMs;
    const rate = errMs >= 0
      ? 1.0 + Math.min(0.005, errMs / 4000)
      : 1.0 + Math.max(-0.002, errMs / 25000);
    const needed = Math.ceil(n * rate) + 2;

    if (!this.primed || this.available < needed) {
      if (this.primed) {
        this.underruns += 1;
        this.onStallOrUnderrun(this.targetMs + 50);
        this.primed = false;
      }
      for (let i = 0; i < n; i++) {
        this.lastL *= 0.85;
        this.lastR *= 0.85;
        outL[i] = this.lastL;
        outR[i] = this.lastR;
      }
    } else {
      let consumed = 0;
      const startPos = this.readPos;
      for (let i = 0; i < n; i++) {
        const pos = (startPos + i * rate) % this.capacityFrames;
        const idx0 = Math.floor(pos);
        const idx1 = (idx0 + 1) % this.capacityFrames;
        const frac = pos - idx0;
        let l = this.left[idx0] * (1 - frac) + this.left[idx1] * frac;
        let r = this.right[idx0] * (1 - frac) + this.right[idx1] * frac;
        if (this.fadeInLeft > 0) {
          const g = 1.0 - this.fadeInLeft / 64;
          l *= g;
          r *= g;
          this.fadeInLeft -= 1;
        }
        outL[i] = l;
        outR[i] = r;
        this.lastL = l;
        this.lastR = r;
      }
      const adv = n * rate;
      const prevFloor = Math.floor(this.readPos);
      this.readPos = (this.readPos + adv) % this.capacityFrames;
      const nextFloor = Math.floor(this.readPos);
      consumed = nextFloor >= prevFloor ? nextFloor - prevFloor : this.capacityFrames - prevFloor + nextFloor;
      this.available = Math.max(0, this.available - consumed);
    }

    this.processCount++;
    if (this.processCount % 187 === 0) { // ~0.5 s
      this.port.postMessage({
        type: "stats",
        bufferMs: (this.available / this.sampleRate) * 1000,
        targetMs: this.targetMs,
        underruns: this.underruns,
        overflowDrops: this.overflowDrops,
      });
    }
    return true;
  }
}

registerProcessor("hushcast-ring-processor", HushcastRingProcessor);
