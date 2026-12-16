import assert from "node:assert/strict";
import { test } from "node:test";
import { createRouter } from "@astrobox/plugin-v5/navigation";
import { connectAstroboxWeb } from "@astrobox/plugin-v5/web";

const session = "random-session-token";
const wire = (message) => ({ astroboxWeb: 5, session, ...message });

function setup(t, options) {
  const sentToWindow = [];
  const sent = [];
  const parent = { postMessage: (data, origin) => sentToWindow.push({ data, origin }) };
  const port = Object.assign(new EventTarget(), {
    closed: false,
    started: false,
    postMessage: (data) => sent.push(data),
    start() { this.started = true; },
    close() { this.closed = true; },
  });
  const frame = Object.assign(new EventTarget(), {
    parent, __ASTROBOX_WEB_SESSION__: session, crypto: globalThis.crypto,
  });
  Object.defineProperty(globalThis, "window", { value: frame, configurable: true });
  t.after(() => { delete globalThis.window; });
  const client = connectAstroboxWeb(options);
  t.after(() => client.close());
  const toWindow = (data, { source = parent, ports = [] } = {}) => {
    frame.dispatchEvent(Object.assign(new Event("message"), { source, data, ports }));
  };
  const receive = (message) => {
    port.dispatchEvent(Object.assign(new Event("message"), { data: wire(message) }));
  };
  const connect = () => toWindow({ astroboxWeb: 5, type: "connect" }, { ports: [port] });
  const ready = () => {
    connect();
    receive({ type: "ready" });
  };
  return { client, connect, ready, receive, toWindow, port, sent, sentToWindow };
}

test("handshake verifies parent then uses only the transferred port, with version and session checks", async (t) => {
  const { client, connect, receive, toWindow, port, sent, sentToWindow } = setup(t);
  assert.deepEqual(sentToWindow, [{ data: wire({ type: "ready" }), origin: "*" }]);
  const first = client.request("demo.echo", { value: 3 });
  const second = client.request("demo.echo");
  toWindow({ astroboxWeb: 5, type: "connect" }, { ports: [port], source: {} });
  toWindow({ astroboxWeb: 4, type: "connect" }, { ports: [port] });
  toWindow({ astroboxWeb: 5, type: "connect" });
  await Promise.resolve();
  assert.deepEqual(sent, []);
  connect();
  assert.equal(port.started, true);
  assert.deepEqual(sent, [wire({ type: "connected" })]);
  toWindow(wire({ type: "ready" }));
  receive({ type: "ready", session: "other" });
  receive({ type: "ready", astroboxWeb: 4 });
  await Promise.resolve();
  assert.equal(sent.length, 1);
  receive({ type: "ready" });
  await client.ready;
  const a = sent[1];
  const b = sent[2];
  assert.equal(typeof a.id, "string");
  assert.notEqual(a.id, b.id);
  assert.deepEqual(a, wire({ type: "request", id: a.id, method: "demo.echo", payload: '{"value":3}' }));
  assert.equal(b.payload, "null");
  receive({ type: "response", id: b.id, ok: true, payload: "false" });
  toWindow(wire({ type: "response", id: a.id, ok: true, payload: '{"spoof":true}' }));
  receive({ type: "response", id: a.id, ok: true, payload: '{"value":3}' });
  assert.equal(await second, false);
  assert.deepEqual(await first, { value: 3 });
  assert.equal(sentToWindow.length, 1);
});

test("hosted navigation sends titles and only accepts back from the session port", async (t) => {
  const { client, ready, receive, toWindow, sent } = setup(t);
  window.__ASTROBOX_WEB_NAVIGATION__ = true;
  const router = createRouter({ initialRoute: "home", routes: { home: { title: "Home" }, detail: { title: "Detail" } } });
  const unbind = client.bindNavigation(router);
  assert.equal(sent.length, 0);
  ready();
  await client.ready;
  assert.deepEqual(sent.at(-1), wire({ type: "navigation-state", title: "Home", canGoBack: false }));
  router.navigateTo("detail");
  assert.deepEqual(sent.at(-1), wire({ type: "navigation-state", title: "Detail", canGoBack: true }));
  toWindow(wire({ type: "navigate-back" }));
  receive({ type: "navigate-back", session: "other" });
  assert.equal(router.getSnapshot().current.name, "detail");
  receive({ type: "navigate-back" });
  assert.deepEqual(sent.at(-1), wire({ type: "navigation-state", title: "Home", canGoBack: false }));
  unbind();
  assert.deepEqual(sent.at(-1), wire({ type: "navigation-state", title: "", canGoBack: false }));
  router.navigateTo("detail");
  receive({ type: "navigate-back" });
  assert.equal(router.getSnapshot().current.name, "detail");
});

test("exposes host errors and rejects invalid success JSON", async (t) => {
  const { client, ready, receive, sent } = setup(t);
  ready();
  const err = client.request("demo.error");
  const malformed = client.request("demo.bad_json");
  await client.ready;
  receive({ type: "response", id: sent[1].id, ok: false, payload: "Host denied access" });
  receive({ type: "response", id: sent[2].id, ok: true, payload: "Not JSON" });
  await assert.rejects(err, { message: "Host denied access" });
  await assert.rejects(malformed, /Invalid AstroBox response JSON/);
});

test("events are JSON-decoded, filtered and unsubscribable", (t) => {
  const { client, ready, receive, toWindow } = setup(t);
  const seen = [];
  const off = client.on("echo.received", (payload) => seen.push(payload));
  assert.throws(() => client.on("invalid topic", () => {}), /topic must be/);
  const event = { type: "event", topic: "echo.received", payload: '["界",2]' };
  ready();
  toWindow(wire(event));
  receive({ ...event, payload: "invalid JSON" });
  receive({ ...event, session: "other" });
  receive(event);
  off();
  receive(event);
  assert.deepEqual(seen, [["界", 2]]);
});

test("enforces wire method names and the UTF-8 request body limit", async (t) => {
  const { client, ready, receive, sent } = setup(t);
  ready();
  await assert.rejects(client.request("bad method"), /method must be/);
  await assert.rejects(client.request("a".repeat(97)), /method must be/);
  await assert.rejects(client.request("echo", "界".repeat(100_000)), /256 KiB/);
  await assert.rejects(client.request("echo", () => {}), /JSON value/);
  const atLimit = client.request("a".repeat(96), "a".repeat(256 * 1024 - 2));
  await client.ready;
  assert.equal(sent[1].payload.length, 256 * 1024);
  receive({ type: "response", id: sent[1].id, ok: true, payload: "null" });
  assert.equal(await atLimit, null);
});

test("close rejects queued and in-flight requests, closes the port and removes the listener", async (t) => {
  const { client, ready, port, receive, sent } = setup(t);
  const seen = [];
  client.on("event", (payload) => seen.push(payload));
  ready();
  const inflight = client.request("echo");
  await client.ready;
  const queued = client.request("echo");
  client.close();
  receive({ type: "event", topic: "event", payload: "null" });
  assert.deepEqual(seen, []);
  assert.equal(port.closed, true);
  await assert.rejects(inflight, /bridge closed/);
  await assert.rejects(queued, /bridge closed/);
  assert.equal(sent.length, 2);
});

test("times out if the parent never acknowledges readiness and closes any transferred port", async (t) => {
  const { client, connect, port } = setup(t, { timeoutMs: 10 });
  connect();
  await assert.rejects(client.request("echo"), /handshake timed out/);
  await assert.rejects(client.ready, /handshake timed out/);
  assert.equal(port.closed, true);
});

test("times out requests when a ready parent does not answer", async (t) => {
  const { client, ready } = setup(t, { timeoutMs: 10 });
  ready();
  await assert.rejects(client.request("echo"), /request timed out: echo/);
});

test("exposes initial and updated safe-area insets and syncs CSS variables", (t) => {
  const cssVars = new Map();
  const frame = Object.assign(new EventTarget(), {
    parent: { postMessage() {} },
    __ASTROBOX_WEB_SESSION__: session,
    __ASTROBOX_WEB_SAFE_AREA__: { top: 64, right: 0, bottom: 34, left: 0 },
    crypto: globalThis.crypto,
    document: {
      documentElement: {
        style: {
          setProperty(name, value) { cssVars.set(name, value); },
        },
      },
    },
  });
  Object.defineProperty(globalThis, "window", { value: frame, configurable: true });
  t.after(() => { delete globalThis.window; });
  const port = Object.assign(new EventTarget(), {
    postMessage() {},
    start() {},
    close() {},
  });
  const client = connectAstroboxWeb();
  t.after(() => client.close());

  assert.deepEqual(client.getSafeArea(), { top: 64, right: 0, bottom: 34, left: 0 });
  assert.equal(cssVars.get("--astrobox-safe-area-top"), "64px");
  assert.equal(cssVars.get("--astrobox-safe-area-bottom"), "34px");

  const changes = [];
  const off = client.onSafeAreaChange((insets) => changes.push(insets));
  frame.dispatchEvent(Object.assign(new Event("message"), {
    source: frame.parent,
    data: { astroboxWeb: 5, type: "connect" },
    ports: [port],
  }));
  const receive = (message) => port.dispatchEvent(Object.assign(new Event("message"), {
    data: wire(message),
  }));

  receive({ type: "safe-area", insets: { top: 64, right: 0, bottom: 34, left: 0 } });
  receive({ type: "safe-area", insets: { top: -1, right: 0, bottom: 0, left: 0 } });
  receive({ type: "safe-area", session: "other", insets: { top: 10, right: 10, bottom: 10, left: 10 } });
  assert.equal(changes.length, 0);

  receive({ type: "safe-area", insets: { top: 56, right: 16, bottom: 20, left: 16 } });
  assert.deepEqual(client.getSafeArea(), { top: 56, right: 16, bottom: 20, left: 16 });
  assert.equal(cssVars.get("--astrobox-safe-area-top"), "56px");
  assert.equal(cssVars.get("--astrobox-safe-area-right"), "16px");
  assert.equal(cssVars.get("--astrobox-safe-area-bottom"), "20px");
  assert.equal(cssVars.get("--astrobox-safe-area-left"), "16px");

  off();
  receive({ type: "safe-area", insets: { top: 48, right: 0, bottom: 0, left: 0 } });
  assert.deepEqual(changes, [{ top: 56, right: 16, bottom: 20, left: 16 }]);
});

test("back progress reaches only a bound nested route over the connected port", async t => {
  const { client, ready, receive, toWindow } = setup(t);
  window.__ASTROBOX_WEB_NAVIGATION__ = true;
  const router = createRouter({ initialRoute: "home", routes: { home: {}, child: {} } });
  const seen = [];
  const unbind = client.bindNavigation(router, progress => seen.push(progress));
  ready();
  await client.ready;
  receive({ type: "back-progress", progress: .3 });
  router.navigateTo("child");
  toWindow(wire({ type: "back-progress", progress: .5 }));
  for (const progress of [-1, 2, "1", NaN, .6, 0]) receive({ type: "back-progress", progress });
  assert.deepEqual(seen, [.6, 0]);
  assert.equal(router.getSnapshot().current.name, "child");
  receive({ type: "navigate-back" });
  assert.equal(router.getSnapshot().current.name, "home");
  unbind();
});
