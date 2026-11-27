(() => {
  const startBtn = document.getElementById("start-btn");
  const statusDot = document.getElementById("status-dot");
  const statusText = document.getElementById("status-text");
  const volumeSlider = document.getElementById("volume");
  const volumeVal = document.getElementById("volume-val");
  const modeSelect = document.getElementById("mode-select");
  const bgToggle = document.getElementById("bg-toggle");
  const wakeToggle = document.getElementById("wake-toggle");
  const statLatency = document.getElementById("stat-latency");
  const statBuffer = document.getElementById("stat-buffer");
  const statDrops = document.getElementById("stat-drops");
  const errorBanner = document.getElementById("error-banner");
  const recoverBanner = document.getElementById("recover-banner");
  const resumeOverlay = document.getElementById("resume-overlay");
  const bgAudioEl = document.getElementById("bg-audio");

  function showError(msg) {
    errorBanner.textContent = msg;
    errorBanner.classList.add("show");
  }
  function clearError() {
    errorBanner.textContent = "";
    errorBanner.classList.remove("show");
  }
  function setStatus(kind, label) {
    statusDot.className = `dot ${kind}`;
    statusText.textContent = label;
  }

  if (!window.isSecureContext || !window.crypto || !window.crypto.subtle) {
    startBtn.disabled = true;
    setStatus("err", "Blocked");
    showError(
      "Insecure context (window.isSecureContext === false). Open Hushcast over HTTPS after trusting the local CA."
    );
    return;
  }

  const rawSavedMode = localStorage.getItem("hc_mode") || "auto";
  const savedMode = rawSavedMode === "low_latency" ? "low_150" : rawSavedMode;
  const savedBg = localStorage.getItem("hc_bg") !== "false";
  const savedWake = localStorage.getItem("hc_wake") !== "false";
  const savedVol = localStorage.getItem("hc_vol") || "100";
  modeSelect.value = savedMode;
  if (!modeSelect.value) modeSelect.value = "auto";
  bgToggle.checked = savedBg;
  wakeToggle.checked = savedWake;
  volumeSlider.value = savedVol;
  volumeVal.textContent = `${savedVol}%`;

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
  let pairingToken = null;
  let clientId = null;
  let resumeSecret = null;

  async function loadOrImportCredentials() {
    const hash = location.hash ? location.hash.slice(1) : "";
    if (hash) {
      const params = new URLSearchParams(hash);
      const k = params.get("k");
      const t = params.get("t");
      history.replaceState(null, "", "/");
      if (k && t) {
        const rawKey = base64UrlToBytes(k);
        sessionCryptoKey = await crypto.subtle.importKey(
          "raw",
          rawKey,
          { name: "AES-GCM" },
          false,
          ["encrypt", "decrypt"]
        );
        pairingToken = t;
        clientId = null;
        resumeSecret = null;
        const ok = await idbPut("cryptoKey", sessionCryptoKey);
        await idbPut("pairingToken", pairingToken);
        await idbPut("clientId", null);
        await idbPut("resumeSecret", null);
        if (!ok) {
          sessionStorage.setItem("hc_k", k);
          sessionStorage.setItem("hc_t", t);
        }
        return true;
      }
    }

    sessionCryptoKey = await idbGet("cryptoKey");
    pairingToken = await idbGet("pairingToken");
    clientId = await idbGet("clientId");
    resumeSecret = await idbGet("resumeSecret");

    if (!sessionCryptoKey) {
      const k = sessionStorage.getItem("hc_k");
      if (k) {
        sessionCryptoKey = await crypto.subtle.importKey(
          "raw",
          base64UrlToBytes(k),
          { name: "AES-GCM" },
          false,
          ["encrypt", "decrypt"]
        );
        pairingToken = sessionStorage.getItem("hc_t");
        clientId = sessionStorage.getItem("hc_cid");
        resumeSecret = sessionStorage.getItem("hc_res");
      }
    }
    return Boolean(sessionCryptoKey && (resumeSecret || pairingToken));
  }

  // --- Audio & Media Session (background playback preserved untouched) ---
  let audioCtx = null;
  let workletNode = null;
  let gainNode = null;
  let mediaDest = null;
  let decryptWorker = null;
  let ws = null;
  let running = false;
  let wakeLock = null;

  let reconnectTimer = null;
  let reconnectAttempt = 0;
  let disconnectStartedAt = 0;
  let lastPacketAt = 0;
  let lastAudioAt = 0;

  let currentBufferMs = 0;
  let currentTargetMs = 400;
  let currentUnderruns = 0;
  let lastUnderrunAt = 0;
  let gaps10s = [];

  function resetSessionUnderruns() {
    currentUnderruns = 0;
    lastUnderrunAt = 0;
    statDrops.textContent = "0";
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
      gainNode.gain.value = Number(volumeSlider.value) / 100;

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
      workletNode.port.postMessage({ type: "mode", mode: modeSelect.value });
      workletNode.port.onmessage = (ev) => {
        const msg = ev.data;
        if (!msg) return;
        if (msg.type === "stats") {
          currentBufferMs = msg.bufferMs;
          currentTargetMs = msg.targetMs;
          if (msg.underruns > currentUnderruns) {
            lastUnderrunAt = performance.now();
          }
          currentUnderruns = msg.underruns;
        } else if (msg.type === "overflow_drop") {
          console.warn(`[Hushcast] Overflow drop: ${msg.droppedMs.toFixed(0)} ms`);
        }
      };

      workletNode.connect(gainNode);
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
        await handleRevoked("Re-pair needed, scan the QR again (key invalid or rotated).");
      }
    };
  }

  async function handleRevoked(message) {
    running = false;
    clearTimeout(reconnectTimer);
    if (ws) try { ws.close(); } catch (_) {}
    await clearStoredSession();
    sessionCryptoKey = null;
    pairingToken = null;
    clientId = null;
    resumeSecret = null;
    startBtn.textContent = "Tap to start";
    startBtn.classList.remove("active");
    setStatus("err", "Re-pair needed");
    showError(message);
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
    clearTimeout(reconnectTimer);
    if (immediate) {
      connectWs();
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
        : pairingToken
          ? `token.${pairingToken}`
          : null;

    if (!cred) {
      setStatus("err", "Re-pair needed");
      showError("Re-pair needed, scan the QR again.");
      return;
    }

    const opusOk = await checkOpusSupport();
    const codecSub = opusOk ? "codecs.opus-pcm" : "codecs.pcm";
    const modeSub = `mode.${modeSelect.value || "auto"}`;

    reconnectAttempt += 1;
    const elapsedS = disconnectStartedAt ? Math.floor((performance.now() - disconnectStartedAt) / 1000) : 0;
    setStatus("warn", disconnectStartedAt ? `Reconnecting (#${reconnectAttempt}, ${elapsedS}s)` : "Connecting...");

    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`, ["hushcast-v1", codecSub, modeSub, cred]);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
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
      setStatus("ok", "Connected");
    };

    ws.onmessage = async (ev) => {
      lastPacketAt = performance.now();
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data);
          if (msg.type === "hello") {
            if (typeof msg.captureBufferMs === "number") captureBufferMs = msg.captureBufferMs;
            codecLatencyMs = msg.codecId === 1 ? 20 : 26;
            if (msg.clientId && msg.resumeSecret) {
              clientId = msg.clientId;
              resumeSecret = msg.resumeSecret;
              pairingToken = null;
              await idbPut("clientId", clientId);
              await idbPut("resumeSecret", resumeSecret);
              await idbPut("pairingToken", null);
              try {
                sessionStorage.setItem("hc_cid", clientId);
                sessionStorage.setItem("hc_res", resumeSecret);
                sessionStorage.removeItem("hc_t");
              } catch (_) {}
            }
            if (decryptWorker && sessionCryptoKey && msg.noncePrefix) {
              decryptWorker.postMessage({
                type: "init",
                key: sessionCryptoKey,
                noncePrefix: base64ToBytes(msg.noncePrefix),
                streamId: msg.streamId || 0,
              });
            }
          } else if (msg.type === "kicked") {
            await handleRevoked("Re-pair needed, scan the QR again (disconnected by host).");
          }
        } catch (_) {}
        return;
      }

      if (decryptWorker) {
        decryptWorker.postMessage({ type: "frame", buffer: ev.data }, [ev.data]);
      }
    };

    ws.onclose = (ev) => {
      if (!running) return;
      if (ev.reason && ev.reason.includes("AUTH_RESUME_REVOKED")) {
        handleRevoked("Re-pair needed, scan the QR again (session expired).");
        return;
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

  // Update UI at most twice a second (500 ms), changing textContent only.
  setInterval(() => {
    if (!running) return;
    const now = performance.now();

    if (ws && ws.readyState === WebSocket.OPEN && lastPacketAt > 0 && now - lastPacketAt > 5000) {
      try { ws.close(); } catch (_) {}
      scheduleReconnect(true);
      return;
    }

    statBuffer.textContent = `${Math.round(currentBufferMs)} ms`;
    const estMs = estimateLatencyMs({
      rttMs: smoothedRttMs || 0,
      targetBufferMs: currentTargetMs,
      codecLatencyMs,
      audioOutputLatencyMs,
      captureBufferMs,
    });
    statLatency.textContent = `${estMs} ms`;

    if (currentUnderruns === 0) {
      statDrops.textContent = "0";
    } else {
      const agoS = lastUnderrunAt > 0 ? Math.floor((now - lastUnderrunAt) / 1000) : 0;
      statDrops.textContent = `${currentUnderruns} (${agoS}s)`;
    }

    if (ws && ws.readyState === WebSocket.OPEN) {
      if (lastAudioAt > 0 && now - lastAudioAt > 3000) {
        setStatus("ok", "Waiting for audio");
      } else {
        setStatus("ok", "Connected");
      }
    }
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
    localStorage.setItem("hc_vol", String(pct));
    if (gainNode && audioCtx) gainNode.gain.setTargetAtTime(pct / 100, audioCtx.currentTime, 0.015);
  });

  modeSelect.addEventListener("change", () => {
    const mode = modeSelect.value;
    localStorage.setItem("hc_mode", mode);
    if (workletNode) workletNode.port.postMessage({ type: "mode", mode });
    if (decryptWorker && ws && ws.readyState === WebSocket.OPEN) {
      decryptWorker.postMessage({ type: "encrypt_mode", mode });
    }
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

  loadOrImportCredentials().then((ok) => {
    if (!ok) {
      setStatus("err", "Re-pair needed");
      showError("Re-pair needed, scan the QR again.");
    }
  });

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
      startBtn.textContent = "Tap to start";
      startBtn.classList.remove("active");
      setStatus("", "Stopped");
      return;
    }

    if (!sessionCryptoKey) {
      const ok = await loadOrImportCredentials();
      if (!ok) {
        setStatus("err", "Re-pair needed");
        showError("Re-pair needed, scan the QR again.");
        return;
      }
    }

    try {
      await initAudio();
      resetSessionUnderruns();
      running = true;
      startBtn.textContent = "Tap to stop";
      startBtn.classList.add("active");
      setupMediaSession();
      requestWakeLock();
      connectWs();
    } catch (err) {
      showError(`Audio initialization failed: ${err.message || err}`);
    }
  });
})();
