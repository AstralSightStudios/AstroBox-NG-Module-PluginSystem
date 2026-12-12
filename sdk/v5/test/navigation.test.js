import assert from "node:assert/strict";
import { test } from "node:test";
import { createRouter } from "@astrobox/plugin-v5/navigation";

function create() {
  return createRouter({
    initialRoute: "home",
    routes: {
      home: { title: "Home", tab: "Start" },
      settings: { title: "Settings", tab: "Settings" },
      detail: { title: "Detail" },
      result: {},
    },
  });
}

const routeNames = (router) => router.getSnapshot().stack.map(({ name }) => name);

test("push creates distinct entries, replace disposes the top, and back clamps to the root", () => {
  const router = create();
  const root = router.getSnapshot().current;
  assert.equal(router.navigateBack(), false);
  const params = { id: "one" };
  assert.equal(router.navigateTo("detail", params), true);
  const first = router.getSnapshot().current;
  params.id = "changed";
  router.navigateTo("detail", { id: "two" });
  assert.notEqual(router.getSnapshot().current, first);
  assert.deepEqual(first.params, { id: "one" });
  assert.deepEqual(routeNames(router), ["home", "detail", "detail"]);
  assert.equal(router.redirectTo("result"), true);
  assert.equal(router.getSnapshot().current.title, "result");
  assert.deepEqual(routeNames(router), ["home", "detail", "result"]);
  assert.equal(router.navigateBack(), true);
  assert.equal(router.getSnapshot().current, first);
  router.navigateTo("result");
  router.navigateBack(50);
  assert.deepEqual(routeNames(router), ["home"]);
  assert.equal(router.getSnapshot().current, root);
  assert.equal(router.getSnapshot().canGoBack, false);
});

test("tab switches clear detail pages and relaunch always creates a fresh root", () => {
  const router = create();
  const home = router.getSnapshot().current;
  assert.deepEqual(router.tabs, [{ name: "home", label: "Start" }, { name: "settings", label: "Settings" }]);
  assert.equal(router.switchTab("home"), false);
  router.navigateTo("detail");
  assert.equal(router.switchTab("home"), true);
  assert.equal(router.getSnapshot().current, home);
  router.navigateTo("detail");
  assert.equal(router.switchTab("settings"), true);
  assert.deepEqual(routeNames(router), ["settings"]);
  assert.equal(router.navigateBack(), false);
  assert.equal(router.switchTab("home"), true);
  assert.notEqual(router.getSnapshot().current, home);
  router.navigateTo("detail");
  assert.equal(router.reLaunch("home", { from: "reset" }), true);
  assert.deepEqual(routeNames(router), ["home"]);
  assert.deepEqual(router.getSnapshot().current.params, { from: "reset" });
  const relaunched = router.getSnapshot().current;
  router.reLaunch("home");
  assert.notEqual(router.getSnapshot().current, relaunched);
  router.redirectTo("detail");
  assert.deepEqual(routeNames(router), ["detail"]);
  assert.equal(router.navigateBack(), false);
  router.reLaunch("result");
  assert.deepEqual(routeNames(router), ["result"]);
});

test("invalid names, params and deltas leave the snapshot and subscribers untouched", () => {
  assert.throws(() => createRouter({ initialRoute: "missing", routes: { home: {} } }), /Unknown route/);
  assert.throws(() => createRouter({ initialRoute: "/home", routes: { "/home": {} } }), /Invalid route name/);
  const router = create();
  const before = router.getSnapshot();
  let changes = 0;
  router.subscribe(() => { changes++; });
  assert.throws(() => router.navigateTo("https://example.test"), /Unknown route/);
  assert.throws(() => router.navigateTo("constructor"), /Unknown route/);
  assert.throws(() => router.navigateTo("home"), /tab route/);
  assert.throws(() => router.redirectTo("settings"), /tab route/);
  assert.throws(() => router.switchTab("detail"), /not a tab/);
  assert.throws(() => router.switchTab("settings", { x: "y" }), /takes only a route name/);
  assert.throws(() => router.reLaunch("detail", { id: 1 }), /string values/);
  assert.throws(() => router.reLaunch("detail", null), /string values/);
  for (const delta of [0, -1, 0.5, Infinity, "2"]) {
    assert.throws(() => router.navigateBack(delta), /positive safe integer/);
  }
  assert.equal(router.getSnapshot(), before);
  assert.equal(changes, 0);
});

test("routers isolate snapshots and subscriptions, with one notification per change", () => {
  const first = create();
  const second = create();
  const secondInitial = second.getSnapshot();
  const seen = [];
  const off = first.subscribe(() => seen.push(first.getSnapshot()));
  second.subscribe(() => assert.fail("the second router changed"));
  first.switchTab("home");
  first.navigateTo("detail", { id: "one" });
  assert.deepEqual(seen, [first.getSnapshot()]);
  const [snapshot] = seen;
  for (const value of [snapshot, snapshot.stack, snapshot.current, snapshot.current.params, first.tabs, first.tabs[0]]) {
    assert.equal(Object.isFrozen(value), true);
  }
  off();
  first.navigateBack();
  assert.equal(seen.length, 1);
  assert.equal(second.getSnapshot(), secondInitial);
  assert.notEqual(first.getSnapshot().current, secondInitial.current);
});
