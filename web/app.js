(() => {
  const appEl = document.getElementById("app");
  const pairView = document.getElementById("pair-view");
  const playerView = document.getElementById("player-view");
  const pairForm = document.getElementById("pair-form");
  const pinInput = document.getElementById("pin-input");
  const pairBtn = document.getElementById("pair-btn");
  const pairError = document.getElementById("pair-error");
  const startBtn = document.getElementById("start-btn");
  const statusText = document.getElementById("status-text");
  const meterBars = Array.from(document.getElementById("meter").children);
  const hintEl = document.getElementById("hint");
  const whyEl = document.getElementById("why");
  const tlEl = document.getElementById("tl");
  const volumeSlider = document.getElementById("volume");
  const volumeVal = document.getElementById("volume-val");
  const modeSelect = document.getElementById("mode-select");
  const modeButtons = Array.from(modeSelect.querySelectorAll("button[data-mode]"));
  const bgToggle = document.getElementById("bg-toggle");
  const wakeToggle = document.getElementById("wake-toggle");
  const statLatency = document.getElementById("stat-latency");
  const statBuffer = document.getElementById("stat-buffer");
  const statDrops = document.getElementById("stat-drops");
  const errorBanner = document.getElementById("error-banner");
  const recoverBanner = document.getElementById("recover-banner");
  const resumeOverlay = document.getElementById("resume-overlay");
  const bgAudioEl = document.getElementById("bg-audio");

  const PLAY_SVG = '<svg class="play" viewBox="0 0 24 24"><path d="M7 4.5v15a1 1 0 0 0 1.5.9l12-7.5a1 1 0 0 0 0-1.8l-12-7.5A1 1 0 0 0 7 4.5z"/></svg>';
  const EQ_HTML = '<div class="eq"><i></i><i></i><i></i><i></i><i></i><i></i><i></i></div>';
  const GRACE_PERIOD_S = 600;

  // Network display-state thresholds (display-only; never affect playback)
  const UNSTABLE_ENTER_COUNT = 3;        // drops/late events inside rolling window to enter unstable
  const UNSTABLE_ENTER_WINDOW_MS = 5000; // 5 s rolling window
  const STABLE_RETURN_MS = 10000;        // 10 s with zero drops/late events before returning to stable
  const MIN_DWELL_MS = 3000;             // 3 s min dwell before changing to a BETTER state
  const RECONNECT_DEBOUNCE_MS = 1000;    // 1 s continuous close/stall before showing reconnecting
  const FLAP_GUARD_CHANGES = 3;          // > 3 state changes in 30 s holds at unstable
  const FLAP_GUARD_WINDOW_MS = 30000;    // 30 s flap detection window
  const FLAP_GUARD_CLEAN_MS = 15000;     // 15 s clean data to release flap guard

  const NET_LABELS = {
    stable: "Stable",
    unstable: "Unstable network",
    reconnecting: "Reconnecting",
  };
  const NET_WHYS = {
    stable: "No drops in the last minute",
    unstable: "Wi-Fi is delivering audio late",
    reconnecting: "Connection lost, retrying",
  };
  const NET_BARS = { stable: 4, unstable: 2, reconnecting: 0 };
  const NET_RANK = { stable: 0, unstable: 1, reconnecting: 2 };

  function createNetMachineState(nowMs = 0) {
    return {
      displayed: "stable",
      enteredAt: nowMs,
      changeTimestamps: [],
      flapHold: false,
      eventTimestamps: [],
      lastTroubleAt: null,
      downSince: null,
    };
  }

  // Pure display-state function (no DOM access). Returns next immutable state object.
  function evaluateNetState(prev, raw, nowMs) {
    if (!raw.running) {
      return createNetMachineState(nowMs);
    }

    const eventCutoff = nowMs - UNSTABLE_ENTER_WINDOW_MS;
    const events = prev.eventTimestamps.filter((ts) => ts >= eventCutoff);
    let lastTroubleAt = prev.lastTroubleAt;
    if (raw.newEvents && raw.newEvents.length > 0) {
      for (let i = 0; i < raw.newEvents.length; i++) {
        const ts = raw.newEvents[i];
        if (ts >= eventCutoff) events.push(ts);
        if (lastTroubleAt === null || ts > lastTroubleAt) lastTroubleAt = ts;
      }
    }

    const isDown = !raw.socketOpen || Boolean(raw.stalled);
    const downSince = isDown ? (prev.downSince !== null ? prev.downSince : nowMs) : null;
    const reconnectTriggered = isDown && (nowMs - downSince >= RECONNECT_DEBOUNCE_MS);

    const flapCutoff = nowMs - FLAP_GUARD_WINDOW_MS;
    const changeTimestamps = prev.changeTimestamps.filter((ts) => ts >= flapCutoff);
    let flapHold = prev.flapHold || changeTimestamps.length > FLAP_GUARD_CHANGES;

    let candidate;
    if (reconnectTriggered) {
      candidate = "reconnecting";
    } else if (prev.displayed === "reconnecting") {
      // RECONNECT_RECOVER: show unstable first, then follow normal return rule.
      candidate = "unstable";
      lastTroubleAt = nowMs;
    } else if (events.length >= UNSTABLE_ENTER_COUNT) {
      candidate = "unstable";
    } else if (prev.displayed === "unstable") {
      const requiredClean = flapHold ? FLAP_GUARD_CLEAN_MS : STABLE_RETURN_MS;
      const cleanFor = lastTroubleAt === null ? requiredClean : (nowMs - lastTroubleAt);
      candidate = cleanFor >= requiredClean ? "stable" : "unstable";
    } else {
      candidate = "stable";
    }

    if (flapHold && candidate === "stable") {
      const cleanFor = lastTroubleAt === null ? FLAP_GUARD_CLEAN_MS : (nowMs - lastTroubleAt);
      if (cleanFor >= FLAP_GUARD_CLEAN_MS) {
        flapHold = false;
      } else {
        candidate = "unstable";
      }
    }

    let nextDisplayed = candidate;
    if (NET_RANK[candidate] < NET_RANK[prev.displayed]) {
      if (nowMs - prev.enteredAt < MIN_DWELL_MS) {
        nextDisplayed = prev.displayed;
      }
    }

    let enteredAt = prev.enteredAt;
    if (nextDisplayed !== prev.displayed) {
      enteredAt = nowMs;
      changeTimestamps.push(nowMs);
      if (changeTimestamps.length > FLAP_GUARD_CHANGES) {
        flapHold = true;
      }
      if (prev.displayed === "reconnecting" && nextDisplayed === "unstable") {
        lastTroubleAt = nowMs;
      }
    }

    return {
      displayed: nextDisplayed,
      enteredAt,
      changeTimestamps,
      flapHold,
      eventTimestamps: events,
      lastTroubleAt,
      downSince,
    };
  }

  const tlSegments = [];
  const tlStates = [];
  for (let i = 0; i < 30; i++) {
    const seg = document.createElement("i");
    seg.dataset.s = "ok";
    tlEl.appendChild(seg);
    tlSegments.push(seg);
    tlStates.push("ok");
  }

  let prevNet = "";
  let prevWhy = "";
  let prevPlaying = false;
  let prevHeroClass = "stopped";
  let prevHint = "Tap to listen";
  let prevLatencyText = "-- ms";
  let prevBufferText = "-- ms";
  let prevDropsText = "0";

  function showError(msg) {
    errorBanner.textContent = msg;
    errorBanner.classList.add("show");
  }
  function clearError() {
    errorBanner.textContent = "";
    errorBanner.classList.remove("show");
  }
  function setStatus(kind, label) {
    if (kind === "err") {
      whyEl.textContent = label;
    }
  }

  if (!window.isSecureContext || !window.crypto || !window.crypto.subtle) {
    startBtn.disabled = true;
    document.body.dataset.net = "reconnecting";
    statusText.textContent = "Blocked";
    meterBars.forEach((b) => b.classList.remove("on"));
    showError(
      "Insecure context (window.isSecureContext === false). Open Hushcast over HTTPS after trusting the local CA."
    );
    return;
  }

  const rawSavedMode = localStorage.getItem("hc_mode") || "auto";
  let savedMode =
    rawSavedMode === "low_latency" ? "low_150" :
    rawSavedMode === "very_low_80" ? "min_40" :
    rawSavedMode;
  const validModes = new Set(modeButtons.map((b) => b.dataset.mode));
  let selectedMode = validModes.has(savedMode) ? savedMode : "auto";
  const savedBg = localStorage.getItem("hc_bg") !== "false";
  const savedWake = localStorage.getItem("hc_wake") !== "false";
  const savedVol = localStorage.getItem("hc_vol") || "100";

  function syncModeChips() {
    modeButtons.forEach((btn) => {
      btn.setAttribute("aria-pressed", String(btn.dataset.mode === selectedMode));
    });
  }
  function syncVolumeFill(pct) {
    const pctFill = Math.max(0, Math.min(100, (pct / 150) * 100));
    volumeSlider.style.setProperty("--p", `${pctFill.toFixed(1)}%`);
  }

  function applyRemoteVolume(pct, muted) {
    if (typeof pct === "number" && Number.isFinite(pct)) {
      const clamped = Math.max(0, Math.min(150, Math.round(pct)));
      volumeSlider.value = String(clamped);
      volumeVal.textContent = `${clamped}%`;
      syncVolumeFill(clamped);
      localStorage.setItem("hc_vol", String(clamped));
    }
    pcMuted = Boolean(muted);
    const pctNow = Number(volumeSlider.value);
    if (gainNode && audioCtx) {
      gainNode.gain.setTargetAtTime(pcMuted ? 0 : pctNow / 100, audioCtx.currentTime, 0.015);
    }
  }

  function setModeLock(locked) {
    modeLocked = Boolean(locked);
    modeButtons.forEach((btn) => { btn.disabled = modeLocked; });
    modeSelect.classList.toggle("locked", modeLocked);
  }

  syncModeChips();
  bgToggle.checked = savedBg;
  wakeToggle.checked = savedWake;
  volumeSlider.value = savedVol;
  volumeVal.textContent = `${savedVol}%`;
  syncVolumeFill(Number(savedVol));

  const DB_NAME = "hushcast_store";
  const STORE_NAME = "session";

  function openDb() {
    return new Promise((resolve, reject) => {
      if (!window.indexedDB) { reject(new Error("IndexedDB unavailable")); return; }
      const req = indexedDB.open(DB_NAME, 1);
      req.onupgradeneeded = () => {
        if (!req.result.objectStoreNames.contains(STORE_NAME)) {
          req.result.createObjectStore(STORE_NAME);
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });
  }

  async function idbPut(key, val) {
    try {
      const db = await openDb();
      await new Promise((resolve, reject) => {
        const tx = db.transaction(STORE_NAME, "readwrite");
        tx.objectStore(STORE_NAME).put(val, key);
        tx.oncomplete = resolve;
        tx.onerror = () => reject(tx.error);
      });
      db.close();
      return true;
    } catch (_) { return false; }
  }

  async function idbGet(key) {
    try {
      const db = await openDb();
      const res = await new Promise((resolve, reject) => {
        const tx = db.transaction(STORE_NAME, "readonly");
        const req = tx.objectStore(STORE_NAME).get(key);
        req.onsuccess = () => resolve(req.result ?? null);
        req.onerror = () => reject(req.error);
      });
      db.close();
      return res;
    } catch (_) { return null; }
  }

  async function clearStoredSession() {
    try {
      const db = await openDb();
      await new Promise((resolve) => {
        const tx = db.transaction(STORE_NAME, "readwrite");
        tx.objectStore(STORE_NAME).clear();
        tx.oncomplete = resolve;
        tx.onerror = resolve;
      });
      db.close();
    } catch (_) {}
    try {
      sessionStorage.removeItem("hc_k");
      sessionStorage.removeItem("hc_t");
      sessionStorage.removeItem("hc_cid");
      sessionStorage.removeItem("hc_res");
    } catch (_) {}
  }

  function base64UrlToBytes(b64u) {
    const pad = "=".repeat((4 - (b64u.length % 4)) % 4);
    const b64 = (b64u + pad).replace(/-/g, "+").replace(/_/g, "/");
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function base64ToBytes(b64) {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  let sessionCryptoKey = null;
  let clientId = null;
  let resumeSecret = null;

  function showPairView(msg = "") {
    pairView.hidden = false;
    playerView.hidden = true;
    pairError.textContent = msg;
  }

  function showPlayerView() {
    pairView.hidden = true;
    playerView.hidden = false;
    pairError.textContent = "";
    clearError();
  }

  function detectDeviceName() {
    const ua = navigator.userAgent || "";
    if (/iPhone/i.test(ua)) return "iPhone";
    if (/iPad/i.test(ua)) return "iPad";
    if (/Mac/i.test(ua)) return "Mac";
    if (/Android/i.test(ua)) return "Android";
    return "Browser";
  }

  async function importSessionKeyB64(b64) {
    const rawKey = base64ToBytes(b64);
    return crypto.subtle.importKey(
      "raw",
      rawKey,
      { name: "AES-GCM" },
      false,
      ["encrypt", "decrypt"]
    );
  }

  async function loadStoredCredentials() {
    sessionCryptoKey = await idbGet("cryptoKey");
    clientId = await idbGet("clientId");
    resumeSecret = await idbGet("resumeSecret");

    if (!clientId || !resumeSecret) {
      clientId = sessionStorage.getItem("hc_cid");
      resumeSecret = sessionStorage.getItem("hc_res");
    }
    if (!clientId || !resumeSecret) {
      return false;
    }
    try {
      const resp = await fetch("/auth/verify", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ clientId, deviceToken: resumeSecret }),
      });
      if (resp.status === 401) {
        await clearStoredSession();
        sessionCryptoKey = null;
        clientId = null;
        resumeSecret = null;
        return false;
      }
    } catch (_) {
      // Network offline: keep stored credentials so reconnect can proceed when back online.
    }
    return true;
  }

  // --- Audio & Media Session (background playback preserved untouched) ---
  let audioCtx = null;
  let workletNode = null;
  let analyserNode = null;
  let analyserBuf = null;
  let analyserOk = false;
  let gainNode = null;
  let mediaDest = null;
  let decryptWorker = null;
  let ws = null;
  let running = false;
  let audible = true;
  let lastAudibleAt = 0;
  let lastRawDropAt = 0;
  let pendingRawEvents = [];
  let rawDropsInWindow = false;
  let rawDownInWindow = false;
  let netMachineState = createNetMachineState(0);
  let pendingNetRaf = 0;
  let pendingNetTarget = null;
  let wakeLock = null;

  let reconnectTimer = null;
  let reconnectAttempt = 0;
  let disconnectStartedAt = 0;
  let lastPacketAt = 0;
  let lastAudioAt = 0;
  let pcMuted = false;
  let modeLocked = false;
  let forcedHoldUntil = 0;

  let currentBufferMs = 0;
  let currentTargetMs = 400;
  let currentUnderruns = 0;
  let gaps10s = [];

  function resetSessionUnderruns() {
    currentUnderruns = 0;
    lastRawDropAt = 0;
    pendingRawEvents = [];
    rawDropsInWindow = false;
    rawDownInWindow = false;
    if (prevDropsText !== "0") {
      prevDropsText = "0";
      statDrops.textContent = "0";
    }
    if (workletNode) workletNode.port.postMessage({ type: "reset_stats" });
  }
  let smoothedRttMs = null;
  let captureBufferMs = 30;
  let codecLatencyMs = 26;
  let audioOutputLatencyMs = 0;

  // Pure latency estimate function (ms):
  // one-way network delay + current buffer target + Opus decode/frame time + AudioContext output latency + server capture buffer.
  function estimateLatencyMs({
    rttMs = 0,
    targetBufferMs = 0,
    codecLatencyMs: codecMs = 26,
    audioOutputLatencyMs: outMs = 0,
    captureBufferMs: capMs = 30,
  }) {
    const oneWayNet = Math.max(0, Number(rttMs) || 0) * 0.5;
    return Math.round(
      oneWayNet +
      Math.max(0, Number(targetBufferMs) || 0) +
      Math.max(0, Number(codecMs) || 0) +
      Math.max(0, Number(outMs) || 0) +
      Math.max(0, Number(capMs) || 0)
    );
  }

  async function requestWakeLock() {
    if (!wakeToggle.checked || !running) return;
    if ("wakeLock" in navigator) {
      try { wakeLock = await navigator.wakeLock.request("screen"); } catch (_) {}
    }
  }

  function setupMediaSession() {
    if ("mediaSession" in navigator) {
      navigator.mediaSession.metadata = new MediaMetadata({
        title: "PC System Audio",
        artist: "Hushcast",
        album: "Encrypted Local Stream",
        artwork: [{ src: "/artwork.svg", sizes: "256x256", type: "image/svg+xml" }],
      });
      navigator.mediaSession.playbackState = "playing";
      try {
        navigator.mediaSession.setActionHandler("play", () => attemptResume(true));
        navigator.mediaSession.setActionHandler("pause", () => {
          if (running) startBtn.click();
        });
      } catch (_) {}
    }
  }

  function wireOutputRouting() {
    if (!audioCtx || !gainNode) return;
    try { gainNode.disconnect(); } catch (_) {}
    if (bgToggle.checked && typeof audioCtx.createMediaStreamDestination === "function") {
      if (!mediaDest) mediaDest = audioCtx.createMediaStreamDestination();
      gainNode.connect(mediaDest);
      bgAudioEl.srcObject = mediaDest.stream;
      bgAudioEl.play().catch(() => {});
    } else {
      bgAudioEl.srcObject = null;
      gainNode.connect(audioCtx.destination);
    }
  }

  async function attemptResume(userTriggered = false) {
    if (!running) return;
    if (!audioCtx || audioCtx.state === "closed") {
      await initAudio();
      return;
    }
    if (audioCtx.state === "suspended" || audioCtx.state === "interrupted") {
      for (let i = 0; i < 3; i++) {
        try {
          await audioCtx.resume();
          if (bgToggle.checked && bgAudioEl.paused) {
            await bgAudioEl.play().catch(() => {});
          }
          if (audioCtx.state === "running") {
            resumeOverlay.classList.remove("show");
            return;
          }
        } catch (_) {}
        await new Promise((r) => setTimeout(r, 150));
      }
      if (!userTriggered) {
        setStatus("warn", "Tap to resume");
        resumeOverlay.classList.add("show");
      }
    } else if (bgToggle.checked && bgAudioEl.paused) {
      bgAudioEl.play().catch(() => {
        if (!userTriggered) resumeOverlay.classList.add("show");
      });
    }
  }

  resumeOverlay.addEventListener("click", () => attemptResume(true));
  resumeOverlay.addEventListener("touchend", (e) => { e.preventDefault(); attemptResume(true); });

  bgAudioEl.addEventListener("pause", () => {
    if (running && document.visibilityState === "visible") {
      setTimeout(() => attemptResume(false), 200);
    }
  });

  async function initAudio() {
    if (!audioCtx || audioCtx.state === "closed") {
      const AudioContextCtor = window.AudioContext || window.webkitAudioContext;
      audioCtx = new AudioContextCtor({ sampleRate: 48000, latencyHint: "interactive" });
      audioCtx.onstatechange = () => {
        if (!running) return;
        if (audioCtx.state === "suspended" || audioCtx.state === "interrupted") {
          setTimeout(() => attemptResume(false), 250);
        } else if (audioCtx.state === "closed") {
          initAudio().catch(() => {});
        } else if (audioCtx.state === "running") {
          resumeOverlay.classList.remove("show");
        }
      };

      gainNode = audioCtx.createGain();
      gainNode.gain.value = pcMuted ? 0 : Number(volumeSlider.value) / 100;

      const baseLatMs = typeof audioCtx.baseLatency === "number" ? audioCtx.baseLatency * 1000 : null;
      const outLatMs = typeof audioCtx.outputLatency === "number" && audioCtx.outputLatency > 0
        ? audioCtx.outputLatency * 1000
        : null;
      audioOutputLatencyMs = outLatMs !== null ? outLatMs : (baseLatMs !== null ? baseLatMs : 0);
      console.log(
        `[Hushcast] AudioContext latencyHint=interactive baseLatency=${baseLatMs !== null ? baseLatMs.toFixed(1) : "n/a"}ms outputLatency=${outLatMs !== null ? outLatMs.toFixed(1) : "n/a"}ms`
      );

      await audioCtx.audioWorklet.addModule("/worklet-processor.js");
      workletNode = new AudioWorkletNode(audioCtx, "hushcast-ring-processor", {
        numberOfInputs: 0,
        numberOfOutputs: 1,
        outputChannelCount: [2],
      });
      workletNode.port.postMessage({ type: "mode", mode: selectedMode });
      workletNode.port.onmessage = (ev) => {
        const msg = ev.data;
        if (!msg) return;
        if (msg.type === "stats") {
          currentBufferMs = msg.bufferMs;
          currentTargetMs = msg.targetMs;
          if (msg.underruns > currentUnderruns) {
            const now = performance.now();
            lastRawDropAt = now;
            pendingRawEvents.push(now);
            rawDropsInWindow = true;
          }
          currentUnderruns = msg.underruns;
        } else if (msg.type === "overflow_drop") {
          console.warn(`[Hushcast] Overflow drop: ${msg.droppedMs.toFixed(0)} ms`);
        }
      };

      workletNode.connect(gainNode);
      try {
        analyserNode = audioCtx.createAnalyser();
        analyserNode.fftSize = 256;
        analyserBuf = new Uint8Array(analyserNode.fftSize);
        workletNode.connect(analyserNode);
        analyserOk = true;
      } catch (_) {
        analyserNode = null;
        analyserBuf = null;
        analyserOk = false;
      }
      wireOutputRouting();
    }

    if (audioCtx.state !== "running") {
      await audioCtx.resume();
    }

    if (!decryptWorker) {
      createDecryptWorker();
    }
  }

  function createDecryptWorker() {
    decryptWorker = new Worker("/decrypt-worker.js");
    decryptWorker.onerror = () => {
      if (running) createDecryptWorker();
    };
    decryptWorker.onmessage = async (ev) => {
      const msg = ev.data;
      if (!msg) return;
      if (msg.type === "audio_pcm16" && workletNode) {
        lastAudioAt = performance.now();
        workletNode.port.postMessage({ type: "pcm16", buffer: msg.buffer }, [msg.buffer]);
      } else if (msg.type === "audio_f32" && workletNode) {
        lastAudioAt = performance.now();
        workletNode.port.postMessage({ type: "f32", buffer: msg.buffer }, [msg.buffer]);
      } else if (msg.type === "audio_gap") {
        lastPacketAt = performance.now();
        gaps10s.push(msg.gapMs);
        if (msg.gapMs > Math.max(60, currentTargetMs * 0.8)) {
          pendingRawEvents.push(lastPacketAt);
          rawDropsInWindow = true;
        }
        if (workletNode) workletNode.port.postMessage({ type: "gap", gapMs: msg.gapMs });
      } else if (msg.type === "heartbeat") {
        lastPacketAt = performance.now();
        if (typeof msg.rttMs === "number") {
          smoothedRttMs = smoothedRttMs === null ? msg.rttMs : smoothedRttMs * 0.7 + msg.rttMs * 0.3;
        }
      } else if (msg.type === "resync") {
        lastPacketAt = performance.now();
        if (workletNode) workletNode.port.postMessage({ type: "flush" });
      } else if (msg.type === "encrypted_stats" || msg.type === "encrypted_mode") {
        if (ws && ws.readyState === WebSocket.OPEN) ws.send(msg.buffer);
      } else if (msg.type === "rekeyed" && msg.key) {
        sessionCryptoKey = msg.key;
        await idbPut("cryptoKey", sessionCryptoKey);
      } else if (msg.type === "decrypt_error") {
        // Never wipe persistent device pairing on a transient decrypt/key-sync error; reconnect for a fresh hello.
        console.warn("[Hushcast] Decrypt error; reconnecting for fresh session key");
        if (ws) try { ws.close(); } catch (_) {}
        scheduleReconnect(true);
      }
    };
  }

  async function handleRevoked(message) {
    running = false;
    clearTimeout(reconnectTimer);
    if (ws) try { ws.close(); } catch (_) {}
    if (bgAudioEl) bgAudioEl.pause();
    if (audioCtx && audioCtx.state === "running") {
      try { await audioCtx.suspend(); } catch (_) {}
    }
    await clearStoredSession();
    sessionCryptoKey = null;
    clientId = null;
    resumeSecret = null;
    renderUi();
    showPairView(message);
  }

  async function checkOpusSupport() {
    if (typeof AudioDecoder === "undefined") return false;
    try {
      const res = await AudioDecoder.isConfigSupported({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });
      return Boolean(res && res.supported);
    } catch (_) { return false; }
  }

  function scheduleReconnect(immediate = false) {
    if (!running) return;
    if (!disconnectStartedAt) disconnectStartedAt = performance.now();
    renderUi();
    clearTimeout(reconnectTimer);
    if (immediate) {
      connectWs();
      return;
    }
    const holdLeft = forcedHoldUntil - performance.now();
    if (holdLeft > 0) {
      reconnectTimer = setTimeout(connectWs, holdLeft + 50);
      return;
    }
    const base = Math.min(5000, 250 * Math.pow(1.6, Math.min(reconnectAttempt, 10)));
    const jitter = Math.random() * 250;
    reconnectTimer = setTimeout(connectWs, base + jitter);
  }

  async function connectWs() {
    if (!running) return;
    const cred =
      clientId && resumeSecret
        ? `resume.${clientId}.${resumeSecret}`
        : null;

    if (!cred) {
      await handleRevoked("Device not paired. Enter the 6-digit PIN from your PC.");
      return;
    }

    const opusOk = await checkOpusSupport();
    const codecSub = opusOk ? "codecs.opus-pcm" : "codecs.pcm";
    const modeSub = `mode.${selectedMode || "auto"}`;

    reconnectAttempt += 1;
    const elapsedS = disconnectStartedAt ? Math.floor((performance.now() - disconnectStartedAt) / 1000) : 0;
    setStatus("warn", disconnectStartedAt ? `Reconnecting (#${reconnectAttempt}, ${elapsedS}s)` : "Connecting...");

    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    let wsOpened = false;
    let helloReady = false;
    const pendingFrames = [];
    ws = new WebSocket(`${proto}//${location.host}/ws`, ["hushcast-v1", codecSub, modeSub, cred]);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      wsOpened = true;
      helloReady = false;
      pendingFrames.length = 0;
      clearError();
      if (disconnectStartedAt) {
        const recS = ((performance.now() - disconnectStartedAt) / 1000).toFixed(1);
        recoverBanner.textContent = `Recovered after ${recS} s`;
        recoverBanner.classList.add("show");
        setTimeout(() => recoverBanner.classList.remove("show"), 5000);
      }
      disconnectStartedAt = 0;
      reconnectAttempt = 0;
      lastPacketAt = performance.now();
      if (workletNode) workletNode.port.postMessage({ type: "flush" });
      renderUi();
    };

    ws.onmessage = async (ev) => {
      lastPacketAt = performance.now();
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data);
          if (msg.type === "hello") {
            if (typeof msg.captureBufferMs === "number") captureBufferMs = msg.captureBufferMs;
            codecLatencyMs = msg.codecId === 1 ? 20 : 26;
            if (typeof msg.bufferMode === "string" && validModes.has(msg.bufferMode)) {
              selectedMode = msg.bufferMode;
              localStorage.setItem("hc_mode", selectedMode);
              syncModeChips();
              if (workletNode) workletNode.port.postMessage({ type: "mode", mode: selectedMode });
            }
            if (typeof msg.lockBufferMode === "boolean") setModeLock(msg.lockBufferMode);
            applyRemoteVolume(msg.volumePct, msg.muted);
            if (msg.sessionKey) {
              sessionCryptoKey = await importSessionKeyB64(msg.sessionKey);
              idbPut("cryptoKey", sessionCryptoKey).catch(() => {});
            }
            if (decryptWorker && sessionCryptoKey && msg.noncePrefix) {
              decryptWorker.postMessage({
                type: "init",
                key: sessionCryptoKey,
                noncePrefix: base64ToBytes(msg.noncePrefix),
                streamId: msg.streamId || 0,
              });
              helloReady = true;
              while (pendingFrames.length > 0) {
                const buf = pendingFrames.shift();
                decryptWorker.postMessage({ type: "frame", buffer: buf }, [buf]);
              }
            }
          } else if (msg.type === "kicked") {
            await handleRevoked("Device was revoked by PC. Enter a new PIN to pair again.");
          } else if (msg.type === "volume") {
            applyRemoteVolume(msg.pct, msg.muted);
          } else if (msg.type === "mode") {
            if (typeof msg.lock === "boolean") setModeLock(msg.lock);
            if (typeof msg.mode === "string" && validModes.has(msg.mode)) {
              selectedMode = msg.mode;
              localStorage.setItem("hc_mode", selectedMode);
              syncModeChips();
              if (workletNode) workletNode.port.postMessage({ type: "mode", mode: selectedMode });
            }
          } else if (msg.type === "disconnect") {
            const holdS = Math.max(0, Number(msg.holdSecs) || 0);
            forcedHoldUntil = performance.now() + holdS * 1000;
            setStatus("warn", `Disconnected from PC (${holdS}s)`);
          }
        } catch (_) {}
        return;
      }

      if (decryptWorker) {
        if (!helloReady) {
          pendingFrames.push(ev.data);
        } else {
          decryptWorker.postMessage({ type: "frame", buffer: ev.data }, [ev.data]);
        }
      }
    };

    ws.onclose = async (ev) => {
      if (!running) return;
      if (ev.reason && ev.reason.includes("AUTH_RESUME_REVOKED")) {
        handleRevoked("Device was revoked by PC. Enter a new PIN to pair again.");
        return;
      }
      if (!wsOpened && clientId && resumeSecret) {
        try {
          const resp = await fetch("/auth/verify", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ clientId, deviceToken: resumeSecret }),
          });
          if (resp.status === 401) {
            handleRevoked("Device not paired or was revoked. Enter a new PIN.");
            return;
          }
        } catch (_) {}
      }
      scheduleReconnect(false);
    };

    ws.onerror = () => {
      if (ws) try { ws.close(); } catch (_) {}
    };
  }

  function percentile(sorted, p) {
    if (!sorted.length) return 0;
    const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
    return sorted[idx];
  }

  function syncHeroState(displayedNet = prevNet) {
    if (running !== prevPlaying) {
      prevPlaying = running;
      startBtn.innerHTML = running ? EQ_HTML : PLAY_SVG;
    }
    const heroClass = !running
      ? "stopped"
      : (displayedNet === "reconnecting" ? "reconnecting" : (audible ? "live" : "idle"));
    if (heroClass !== prevHeroClass) {
      prevHeroClass = heroClass;
      appEl.classList.toggle("live", heroClass === "live");
      appEl.classList.toggle("idle", heroClass === "idle");
    }
  }

  function syncHint(now = performance.now(), displayedNet = prevNet) {
    let hintText = "Tap to listen";
    if (displayedNet === "reconnecting") {
      const elapsedS = disconnectStartedAt > 0 ? Math.floor((now - disconnectStartedAt) / 1000) : 0;
      const graceLeft = Math.max(0, GRACE_PERIOD_S - elapsedS);
      hintText = `Waiting for your PC… ${graceLeft} s left`;
    } else if (running) {
      hintText = audible ? "Tap to stop" : "No sound · tap to stop";
    }
    if (hintText !== prevHint) {
      prevHint = hintText;
      hintEl.textContent = hintText;
    }
  }

  function computeWhyText(now, displayedNet) {
    if (displayedNet === "reconnecting") return NET_WHYS.reconnecting;
    if (displayedNet === "unstable") return NET_WHYS.unstable;
    if (lastRawDropAt > 0 && now - lastRawDropAt < 60000) {
      return "Drop in the last minute";
    }
    return NET_WHYS.stable;
  }

  function syncWhy(now = performance.now(), displayedNet = prevNet) {
    const whyText = computeWhyText(now, displayedNet);
    if (whyText !== prevWhy) {
      prevWhy = whyText;
      whyEl.textContent = whyText;
    }
  }

  function scheduleNetRender(nextNet) {
    pendingNetTarget = nextNet;
    if (pendingNetRaf) return;
    pendingNetRaf = requestAnimationFrame(() => {
      pendingNetRaf = 0;
      const net = pendingNetTarget;
      const now = performance.now();
      if (net !== prevNet) {
        const wasReconnecting = prevNet === "reconnecting";
        prevNet = net;
        document.body.dataset.net = net;
        statusText.textContent = NET_LABELS[net];
        const lit = NET_BARS[net];
        meterBars.forEach((b, i) => b.classList.toggle("on", i < lit));
        if (wasReconnecting || net === "reconnecting") {
          syncHeroState(net);
        }
        syncHint(now, net);
      }
      syncWhy(now, net);
    });
  }

  function evaluateAndScheduleNet(now = performance.now()) {
    const socketOpen = Boolean(ws && ws.readyState === WebSocket.OPEN);
    const stalled = Boolean(running && socketOpen && lastPacketAt > 0 && now - lastPacketAt > 5000);
    if (running && (!socketOpen || stalled)) {
      rawDownInWindow = true;
    }
    const events = pendingRawEvents;
    pendingRawEvents = [];
    netMachineState = evaluateNetState(netMachineState, {
      running,
      socketOpen,
      stalled,
      newEvents: events,
    }, now);
    if (netMachineState.displayed !== prevNet) {
      scheduleNetRender(netMachineState.displayed);
    }
    return netMachineState.displayed;
  }

  function renderUi(now = performance.now()) {
    const net = evaluateAndScheduleNet(now);
    syncHeroState(net);
    syncHint(now, net);
    syncWhy(now, net);
  }

  // Client-side sound detection (~10 Hz) with 300 ms silence hysteresis.
  setInterval(() => {
    if (!running || !ws || ws.readyState !== WebSocket.OPEN) return;
    const now = performance.now();
    if (!analyserOk || !analyserNode || !analyserBuf) {
      if (!audible) {
        audible = true;
        syncHeroState();
        syncHint(now);
      }
      return;
    }
    try {
      analyserNode.getByteTimeDomainData(analyserBuf);
      let peak = 0;
      for (let i = 0; i < analyserBuf.length; i++) {
        const d = Math.abs(analyserBuf[i] - 128) / 128;
        if (d > peak) peak = d;
      }
      if (peak > 0.004) {
        lastAudibleAt = now;
        if (!audible) {
          audible = true;
          syncHeroState();
          syncHint(now);
        }
      } else if (audible && now - lastAudibleAt >= 300) {
        audible = false;
        syncHeroState();
        syncHint(now);
      }
    } catch (_) {
      analyserOk = false;
      if (!audible) {
        audible = true;
        syncHeroState();
        syncHint(now);
      }
    }
  }, 100);

  // Health timeline: 30 segments, 1 appended every 2 seconds showing RAW truth.
  setInterval(() => {
    if (!running) return;
    const socketOpen = Boolean(ws && ws.readyState === WebSocket.OPEN);
    let segState = "ok";
    if (!socketOpen || rawDownInWindow) {
      segState = "bad";
    } else if (rawDropsInWindow) {
      segState = "warn";
    }
    rawDropsInWindow = false;
    rawDownInWindow = false;

    tlStates.shift();
    tlStates.push(segState);
    for (let i = 0; i < 30; i++) {
      if (tlSegments[i].dataset.s !== tlStates[i]) {
        tlSegments[i].dataset.s = tlStates[i];
      }
    }
  }, 2000);

  // Update UI at most twice a second (500 ms), changing textContent only when changed.
  setInterval(() => {
    if (!running) return;
    const now = performance.now();

    if (ws && ws.readyState === WebSocket.OPEN && lastPacketAt > 0 && now - lastPacketAt > 5000) {
      try { ws.close(); } catch (_) {}
      scheduleReconnect(true);
      renderUi(now);
      return;
    }

    const bufText = `${Math.round(currentBufferMs)} ms`;
    if (bufText !== prevBufferText) {
      prevBufferText = bufText;
      statBuffer.textContent = bufText;
    }
    const estMs = estimateLatencyMs({
      rttMs: smoothedRttMs || 0,
      targetBufferMs: currentTargetMs,
      codecLatencyMs,
      audioOutputLatencyMs,
      captureBufferMs,
    });
    const latText = `${estMs} ms`;
    if (latText !== prevLatencyText) {
      prevLatencyText = latText;
      statLatency.textContent = latText;
    }
    const dropText = String(currentUnderruns);
    if (dropText !== prevDropsText) {
      prevDropsText = dropText;
      statDrops.textContent = dropText;
    }

    renderUi(now);
  }, 500);

  // 10s aggregated stats report
  setInterval(() => {
    if (!running) return;

    const s10 = [...gaps10s].sort((a, b) => a - b);
    gaps10s = [];
    const p95_10 = percentile(s10, 95);
    const max_10 = s10.length ? s10[s10.length - 1] : 0;

    if (decryptWorker && ws && ws.readyState === WebSocket.OPEN) {
      decryptWorker.postMessage({
        type: "encrypt_stats",
        stats: {
          underruns: currentUnderruns,
          p95_gap_ms: Number(p95_10.toFixed(1)),
          max_gap_ms: Number(max_10.toFixed(1)),
          buffer_ms: Math.round(currentBufferMs),
        },
      });
    }
  }, 10000);

  function onWakeEvent() {
    if (!running) return;
    requestWakeLock();
    attemptResume(false);
    if (!ws || ws.readyState !== WebSocket.OPEN) scheduleReconnect(true);
  }
  document.addEventListener("visibilitychange", () => { if (document.visibilityState === "visible") onWakeEvent(); });
  window.addEventListener("pageshow", onWakeEvent);
  window.addEventListener("focus", onWakeEvent);
  window.addEventListener("online", onWakeEvent);
  document.addEventListener("resume", onWakeEvent);
  window.addEventListener("pagehide", () => { if (ws) try { ws.close(); } catch (_) {} });

  volumeSlider.addEventListener("input", () => {
    const pct = Number(volumeSlider.value);
    volumeVal.textContent = `${pct}%`;
    syncVolumeFill(pct);
    localStorage.setItem("hc_vol", String(pct));
    if (gainNode && audioCtx) gainNode.gain.setTargetAtTime(pcMuted ? 0 : pct / 100, audioCtx.currentTime, 0.015);
  });

  modeButtons.forEach((btn) => {
    btn.addEventListener("click", () => {
      const mode = btn.dataset.mode;
      if (!mode || mode === selectedMode || modeLocked) return;
      selectedMode = mode;
      syncModeChips();
      localStorage.setItem("hc_mode", mode);
      if (workletNode) workletNode.port.postMessage({ type: "mode", mode });
      if (decryptWorker && ws && ws.readyState === WebSocket.OPEN) {
        decryptWorker.postMessage({ type: "encrypt_mode", mode });
      }
    });
  });

  bgToggle.addEventListener("change", () => {
    localStorage.setItem("hc_bg", String(bgToggle.checked));
    wireOutputRouting();
  });

  wakeToggle.addEventListener("change", () => {
    localStorage.setItem("hc_wake", String(wakeToggle.checked));
    if (wakeToggle.checked) requestWakeLock();
    else if (wakeLock) { wakeLock.release().catch(() => {}); wakeLock = null; }
  });

  pinInput.addEventListener("input", () => {
    pinInput.value = pinInput.value.replace(/\D/g, "").slice(0, 6);
  });

  pairForm.addEventListener("submit", async (e) => {
    e.preventDefault();
    const pin = pinInput.value.replace(/\D/g, "");
    if (pin.length !== 6) {
      pairError.textContent = "Enter the 6-digit PIN shown on your PC.";
      return;
    }
    pairBtn.disabled = true;
    pairError.textContent = "";
    try {
      const resp = await fetch("/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ pin, deviceName: detectDeviceName() }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        pairError.textContent = data.message || "Pairing failed.";
        if (data.code === "PAIR_PIN_LOCKED" || data.code === "PAIR_CLOSED") {
          pinInput.value = "";
        }
        return;
      }
      clientId = data.clientId;
      resumeSecret = data.deviceToken;
      sessionCryptoKey = await importSessionKeyB64(data.sessionKey);
      const ok = await idbPut("cryptoKey", sessionCryptoKey);
      await idbPut("clientId", clientId);
      await idbPut("resumeSecret", resumeSecret);
      if (!ok) {
        try {
          sessionStorage.setItem("hc_cid", clientId);
          sessionStorage.setItem("hc_res", resumeSecret);
        } catch (_) {}
      }
      pinInput.value = "";
      showPlayerView();
    } catch (_) {
      pairError.textContent = "Network error while pairing. Check Wi-Fi and try again.";
    } finally {
      pairBtn.disabled = false;
    }
  });

  loadStoredCredentials().then((ok) => {
    if (ok) {
      showPlayerView();
    } else {
      showPairView();
    }
  });

  renderUi();

  startBtn.addEventListener("click", async () => {
    if (running) {
      running = false;
      clearTimeout(reconnectTimer);
      disconnectStartedAt = 0;
      if (ws) try { ws.close(); } catch (_) {}
      if (wakeLock) { try { await wakeLock.release(); } catch (_) {} wakeLock = null; }
      if (bgAudioEl) bgAudioEl.pause();
      if (audioCtx && audioCtx.state === "running") await audioCtx.suspend();
      if ("mediaSession" in navigator) navigator.mediaSession.playbackState = "paused";
      resetSessionUnderruns();
      renderUi();
      return;
    }

    if (!clientId || !resumeSecret) {
      const ok = await loadStoredCredentials();
      if (!ok) {
        showPairView("Enter the 6-digit PIN from your PC.");
        return;
      }
    }

    try {
      await initAudio();
      resetSessionUnderruns();
      running = true;
      audible = true;
      lastAudibleAt = performance.now();
      renderUi();
      setupMediaSession();
      requestWakeLock();
      connectWs();
    } catch (err) {
      showError(`Audio initialization failed: ${err.message || err}`);
    }
  });
})();
