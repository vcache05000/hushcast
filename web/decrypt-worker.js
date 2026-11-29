// Web Worker: AES-256-GCM decrypt/encrypt, replay protection, rekey, gap tracking, and fixed-codec WebCodecs Opus.
let cryptoKey = null;
let serverPrefix = null;
let clientStatsPrefix = null;
let streamId = 0;
let lastCounter = 0n;
let statsCounter = 1n;

let opusDecoder = null;
let timestampUs = 0;
let prevAudioArrivalMs = 0;

function buildNonce(prefix, counterBigInt) {
  const nonce = new Uint8Array(12);
  nonce.set(prefix, 0);
  new DataView(nonce.buffer).setBigUint64(4, counterBigInt, false);
  return nonce;
}

function ensureOpusDecoder() {
  if (opusDecoder && opusDecoder.state === "configured") return;
  if (opusDecoder) {
    try { opusDecoder.close(); } catch (_) {}
    opusDecoder = null;
  }
  if (typeof AudioDecoder === "undefined") return;

  opusDecoder = new AudioDecoder({
    output: (audioData) => {
      try {
        const frames = audioData.numberOfFrames;
        const interleaved = new Float32Array(frames * 2);
        if (audioData.format === "f32-planar") {
          const left = new Float32Array(frames);
          const right = new Float32Array(frames);
          audioData.copyTo(left, { planeIndex: 0 });
          audioData.copyTo(right, { planeIndex: audioData.numberOfChannels > 1 ? 1 : 0 });
          for (let i = 0; i < frames; i++) {
            interleaved[i * 2] = left[i];
            interleaved[i * 2 + 1] = right[i];
          }
        } else {
          audioData.copyTo(interleaved, { planeIndex: 0, format: "f32" });
        }
        self.postMessage({ type: "audio_f32", buffer: interleaved.buffer }, [interleaved.buffer]);
      } finally {
        audioData.close();
      }
    },
    error: () => {
      self.postMessage({ type: "opus_error" });
    },
  });
  opusDecoder.configure({
    codec: "opus",
    sampleRate: 48000,
    numberOfChannels: 2,
  });
}

async function encryptClientControl(msgType, payloadObj, replyType) {
  if (!cryptoKey || !clientStatsPrefix) return;
  const jsonBytes = new TextEncoder().encode(JSON.stringify(payloadObj));
  const ctr = statsCounter;
  statsCounter += 1n;

  const header = new Uint8Array(14);
  const hv = new DataView(header.buffer);
  hv.setUint8(0, msgType);
  hv.setUint32(1, streamId, false);
  hv.setBigUint64(5, ctr, false);
  hv.setUint8(13, 0x00);

  const nonce = buildNonce(clientStatsPrefix, ctr);
  try {
    const ct = await crypto.subtle.encrypt(
      { name: "AES-GCM", iv: nonce, additionalData: header },
      cryptoKey,
      jsonBytes
    );
    const out = new Uint8Array(14 + ct.byteLength);
    out.set(header, 0);
    out.set(new Uint8Array(ct), 14);
    self.postMessage({ type: replyType, buffer: out.buffer }, [out.buffer]);
  } catch (_) {}
}

let msgQueue = Promise.resolve();
self.onmessage = (ev) => {
  msgQueue = msgQueue.then(() => handleWorkerMessage(ev)).catch(() => {});
};

async function handleWorkerMessage(ev) {
  const msg = ev.data;
  if (!msg) return;

  if (msg.type === "init") {
    cryptoKey = msg.key;
    serverPrefix = new Uint8Array(msg.noncePrefix);
    clientStatsPrefix = new Uint8Array([
      serverPrefix[0] ^ 0xff,
      serverPrefix[1] ^ 0xff,
      serverPrefix[2] ^ 0xff,
      serverPrefix[3] ^ 0xff,
    ]);
    streamId = msg.streamId || 0;
    lastCounter = 0n;
    timestampUs = 0;
    prevAudioArrivalMs = 0;
    return;
  }

  if (msg.type === "encrypt_stats") {
    await encryptClientControl(0x04, msg.stats, "encrypted_stats");
    return;
  }

  if (msg.type === "encrypt_mode") {
    await encryptClientControl(0x05, { mode: msg.mode }, "encrypted_mode");
    return;
  }

  if (msg.type === "frame") {
    if (!cryptoKey || !serverPrefix) return;
    const buf = msg.buffer;
    if (buf.byteLength < 14 + 16) return;

    const view = new DataView(buf);
    const msgType = view.getUint8(0);
    const pktStreamId = view.getUint32(1, false);
    const counter = view.getBigUint64(5, false);
    const codecId = view.getUint8(13);

    if (counter <= lastCounter) return;

    const header = new Uint8Array(buf, 0, 14);
    const ciphertext = new Uint8Array(buf, 14);
    const nonce = buildNonce(serverPrefix, counter);

    try {
      const plaintext = await crypto.subtle.decrypt(
        { name: "AES-GCM", iv: nonce, additionalData: header },
        cryptoKey,
        ciphertext
      );

      lastCounter = counter;
      streamId = pktStreamId;

      if (msgType === 0x01) {
        const nowMs = performance.now();
        let gapMs = 20;
        if (prevAudioArrivalMs > 0) {
          gapMs = nowMs - prevAudioArrivalMs;
        }
        prevAudioArrivalMs = nowMs;
        self.postMessage({ type: "audio_gap", gapMs });

        // Skip 8-byte capture timestamp prefix
        if (plaintext.byteLength <= 8) return;
        const audioPayload = plaintext.slice(8);

        if (codecId === 0x01) {
          self.postMessage({ type: "audio_pcm16", buffer: audioPayload }, [audioPayload]);
        } else if (codecId === 0x02) {
          ensureOpusDecoder();
          if (opusDecoder && opusDecoder.state === "configured") {
            const chunk = new EncodedAudioChunk({
              type: "key",
              timestamp: timestampUs,
              data: audioPayload,
            });
            timestampUs += 20000;
            opusDecoder.decode(chunk);
          } else {
            self.postMessage({ type: "opus_error" });
          }
        }
      } else if (msgType === 0x02) {
        if (plaintext.byteLength === 40) {
          const newKeyBytes = new Uint8Array(plaintext, 0, 32);
          const newPrefix = new Uint8Array(plaintext, 32, 4);
          const newSid = new DataView(plaintext).getUint32(36, false);
          cryptoKey = await crypto.subtle.importKey(
            "raw",
            newKeyBytes,
            { name: "AES-GCM" },
            false,
            ["encrypt", "decrypt"]
          );
          serverPrefix = new Uint8Array(newPrefix);
          clientStatsPrefix = new Uint8Array([
            serverPrefix[0] ^ 0xff,
            serverPrefix[1] ^ 0xff,
            serverPrefix[2] ^ 0xff,
            serverPrefix[3] ^ 0xff,
          ]);
          streamId = newSid;
          lastCounter = 0n;
          self.postMessage({ type: "rekeyed", key: cryptoKey });
        }
      } else if (msgType === 0x03) {
        const dv = new DataView(plaintext);
        const kind = dv.getUint8(0);
        const rttMs = plaintext.byteLength >= 3 ? dv.getUint16(1, false) : null;
        self.postMessage({ type: kind === 1 ? "resync" : "heartbeat", rttMs });
      }
    } catch (_) {
      self.postMessage({ type: "decrypt_error" });
    }
  }
}
