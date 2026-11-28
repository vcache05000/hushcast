// Pure unit tests for Hushcast's network display-state machine (evaluateNetState).
// Run with: node tests/net_state_test.js

const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const appJs = fs.readFileSync(path.join(__dirname, "..", "web", "app.js"), "utf8");

// Extract the pure constants and evaluateNetState function without running DOM code.
const match = appJs.match(
  /const UNSTABLE_ENTER_COUNT[\s\S]*?function evaluateNetState\(prev, raw, nowMs\) \{[\s\S]*?\n  \}/
);
if (!match) {
  throw new Error("Could not locate evaluateNetState in web/app.js");
}

const sandbox = {};
vm.runInNewContext(
  match[0] +
    "\nthis.exports = { UNSTABLE_ENTER_COUNT, UNSTABLE_ENTER_WINDOW_MS, STABLE_RETURN_MS, MIN_DWELL_MS, RECONNECT_DEBOUNCE_MS, FLAP_GUARD_CHANGES, FLAP_GUARD_WINDOW_MS, FLAP_GUARD_CLEAN_MS, createNetMachineState, evaluateNetState };",
  sandbox
);

const {
  createNetMachineState,
  evaluateNetState,
} = sandbox.exports;

function step(s, nowMs, overrides = {}) {
  return evaluateNetState(
    s,
    { running: true, socketOpen: true, stalled: false, newEvents: [], ...overrides },
    nowMs
  );
}

// 1. Single isolated drop must NOT change header from stable
{
  let s = createNetMachineState(0);
  s = step(s, 1000, { newEvents: [1000] });
  assert.strictEqual(s.displayed, "stable", "single drop must stay stable");
  s = step(s, 6000);
  assert.strictEqual(s.displayed, "stable");
}

// 2. Burst of drops (3 in 5 s) -> unstable once, stays unstable during 30 s of drops, returns after 10 s clean
{
  let s = createNetMachineState(0);
  s = step(s, 1000, { newEvents: [1000] });
  assert.strictEqual(s.displayed, "stable");
  s = step(s, 1500, { newEvents: [1500] });
  assert.strictEqual(s.displayed, "stable");
  s = step(s, 2000, { newEvents: [2000] });
  assert.strictEqual(s.displayed, "unstable", "3rd drop in 5s enters unstable");

  // Drops every 500 ms for 30 s -> never flips back to stable
  for (let t = 2500; t <= 32000; t += 500) {
    s = step(s, t, { newEvents: [t] });
    assert.strictEqual(s.displayed, "unstable", `must stay unstable at t=${t}`);
  }

  // Clean for 9.5 s -> still unstable
  s = step(s, 41500);
  assert.strictEqual(s.displayed, "unstable");

  // Clean for 10 s -> returns to stable
  s = step(s, 42000);
  assert.strictEqual(s.displayed, "stable", "returns to stable after 10s clean");
}

// 3. Socket close shorter than 1 s does NOT enter reconnecting; >= 1 s DOES, and recovers to unstable first
{
  let s = createNetMachineState(0);
  s = step(s, 1000, { socketOpen: false });
  assert.strictEqual(s.displayed, "stable");
  s = step(s, 1800, { socketOpen: false });
  assert.strictEqual(s.displayed, "stable", "close < 1s must not show reconnecting");
  s = step(s, 1900, { socketOpen: true });
  assert.strictEqual(s.displayed, "stable");

  // Close >= 1 s
  s = step(s, 5000, { socketOpen: false });
  assert.strictEqual(s.displayed, "stable");
  s = step(s, 5999, { socketOpen: false });
  assert.strictEqual(s.displayed, "stable");
  s = step(s, 6000, { socketOpen: false });
  assert.strictEqual(s.displayed, "reconnecting", "close >= 1s enters reconnecting");

  // Reopen -> recovers to unstable first (not stable), then returns after 10s clean
  s = step(s, 8000, { socketOpen: true });
  assert.strictEqual(s.displayed, "unstable", "RECONNECT_RECOVER shows unstable first");
  s = step(s, 17999, { socketOpen: true });
  assert.strictEqual(s.displayed, "unstable");
  s = step(s, 18000, { socketOpen: true });
  assert.strictEqual(s.displayed, "stable", "returns to stable 10s after reconnect recovery");
}

// 4. Flapping (> 3 changes in 30 s) holds at unstable until 15 s of clean data
{
  let s = createNetMachineState(0);
  // Change 1: stable -> unstable at t=1000
  s = step(s, 1000, { newEvents: [800, 900, 1000] });
  assert.strictEqual(s.displayed, "unstable");
  // Change 2: unstable -> stable at t=11000
  s = step(s, 11000);
  assert.strictEqual(s.displayed, "stable");
  // Change 3: stable -> unstable at t=12000
  s = step(s, 12000, { newEvents: [11800, 11900, 12000] });
  assert.strictEqual(s.displayed, "unstable");
  // Change 4: unstable -> stable at t=22000 (>3 changes in 30s triggers flapHold!)
  s = step(s, 22000);
  assert.strictEqual(s.displayed, "stable");
  // Change 5: stable -> unstable at t=23000
  s = step(s, 23000, { newEvents: [22800, 22900, 23000] });
  assert.strictEqual(s.displayed, "unstable");
  assert.strictEqual(s.flapHold, true);

  // At 10s clean (t=33000), flapHold keeps it at unstable!
  s = step(s, 33000);
  assert.strictEqual(s.displayed, "unstable", "flap guard holds past 10s");

  // At 15s clean (t=38000), flap guard releases to stable
  s = step(s, 38000);
  assert.strictEqual(s.displayed, "stable", "flap guard releases after 15s clean");
}

console.log("All net_state_test.js assertions passed!");
