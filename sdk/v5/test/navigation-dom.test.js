import assert from "node:assert/strict";
import { test } from "node:test";
import { createRouter } from "@astrobox/plugin-v5/navigation";
import { mountNavigation } from "@astrobox/plugin-v5/navigation/dom";

class TestElement extends EventTarget {
  children = [];
  attributes = new Map();
  hidden = false;
  inert = false;
  textContent = "";

  constructor(ownerDocument) {
    super();
    this.ownerDocument = ownerDocument;
  }

  append(...children) {
    for (const child of children) {
      child.parent = this;
      this.children.push(child);
    }
  }

  remove() {
    if (!this.parent) return;
    const siblings = this.parent.children;
    siblings.splice(siblings.indexOf(this), 1);
    this.parent = undefined;
  }

  getAttribute(name) { return this.attributes.get(name) ?? null; }
  setAttribute(name, value) { this.attributes.set(name, value); }
  removeAttribute(name) { this.attributes.delete(name); }
  focus() { this.ownerDocument.activeElement = this; }

  querySelector(selector) {
    for (const child of this.children) {
      if (selector === `#${child.id}` || selector === `.${child.className}`) return child;
      const match = child.querySelector(selector);
      if (match) return match;
    }
    return null;
  }

  click() {
    if (this.disabled) return;
    const event = new Event("click");
    this.dispatchEvent(event);
    this.onclick?.(event);
  }
}

function fixture() {
  const document = { createElement: () => new TestElement(document) };
  const root = document.createElement("div");
  const part = (name) => root.querySelector(`.ab-v5-nav__${name}`);
  return { document, root, part };
}

function enableAnimations(document) {
  const preference = Object.assign(new EventTarget(), { matches: false });
  const animations = [];
  const create = document.createElement;
  document.defaultView = { matchMedia: () => preference };
  document.createElement = (tag) => {
    const element = create(tag);
    element.animate = (frames, timing) => {
      const animation = Object.assign(new EventTarget(), {
        element, frames, timing, canceled: false,
        pause() { this.paused = true; },
        play() { this.paused = false; },
        cancel() { this.canceled = true; this.dispatchEvent(new Event("cancel")); },
      });
      animations.push(animation);
      return animation;
    };
    return element;
  };
  return { animations, preference };
}

test("DOM navigation retains covered views, updates chrome, and disposes removed pages", () => {
  const { document, root, part } = fixture();
  const router = createRouter({
    initialRoute: "home",
    routes: { home: { title: "Home", tab: "Home" }, detail: {}, settings: { tab: "Settings" } },
  });
  const disposed = [];
  const customAction = document.createElement("button");
  const unmount = mountNavigation(root, router, {
    backLabel: "返回",
    headerActions: customAction,
    pages: {
      home: () => () => disposed.push("home"),
      detail: ({ route, container }) => {
        container.textContent = route.params.item;
        return () => disposed.push("detail");
      },
      settings: () => () => disposed.push("settings"),
    },
  });
  const first = part("page");
  const back = part("back");
  const tabs = part("tabs");
  assert.equal(back.attributes.get("aria-label"), "返回");
  assert.equal(part("actions").children[0], customAction);
  assert.equal(back.hidden, true);
  assert.equal(tabs.hidden, false);
  assert.equal(tabs.children[0].attributes.get("aria-current"), "page");
  router.navigateTo("detail", { item: "one" });
  const detail = part("outlet").children[1];
  assert.equal(detail.textContent, "one");
  assert.equal(first.hidden, true);
  assert.equal(document.activeElement, detail);
  assert.equal(tabs.hidden, true);
  assert.equal(back.hidden, false);
  back.click();
  assert.equal(part("page"), first);
  assert.equal(first.hidden, false);
  assert.equal(back.hidden, true);
  assert.deepEqual(disposed, ["detail"]);
  tabs.children[1].click();
  assert.equal(part("title").textContent, "settings");
  assert.equal(tabs.children[1].attributes.get("aria-current"), "page");
  assert.equal(tabs.children[0].attributes.has("aria-current"), false);
  unmount();
  unmount();
  tabs.children[0].click();
  assert.equal(router.getSnapshot().current.name, "settings");
  assert.equal(root.children.length, 0);
  assert.deepEqual(disposed, ["detail", "home", "settings"]);
});

test("hosted navigation leaves one header, places actions in the page, and switches tab icons", () => {
  const { document, root, part } = fixture();
  document.defaultView = { __ASTROBOX_WEB_NAVIGATION__: true };
  const router = createRouter({
    initialRoute: "home",
    routes: { home: { tab: "Home" }, settings: { tab: "Settings" } },
  });
  const action = document.createElement("button");
  let detached = false;
  const unmount = mountNavigation(root, router, {
    web: { bindNavigation(value) { assert.equal(value, router); return () => { detached = true; }; } },
    tabIcons: { home: { src: "home.png", selectedSrc: "home-selected.png" } },
    tabBarAppearance: { iconBackground: false, hoverBackground: false },
    headerActions: action,
    pages: { home: () => {}, settings: () => {} },
  });
  assert.equal(part("header"), null);
  assert.equal(part("toolbar").children[0], action);
  assert.equal(part("tabs").getAttribute("data-icon-background"), "none");
  assert.equal(part("tabs").getAttribute("data-hover-background"), "none");
  const icon = part("tab-icon");
  assert.equal(icon.getAttribute("src"), "home-selected.png");
  assert.equal(icon.alt, "");
  part("tabs").children[1].click();
  assert.equal(icon.getAttribute("src"), "home.png");
  assert.equal(part("tabs").children[1].children[0].textContent, "Settings");
  unmount();
  assert.equal(detached, true);
});

test("DOM navigation can omit built-in controls and follow a route change from a page mount", () => {
  const { root, part } = fixture();
  const router = createRouter({
    initialRoute: "home",
    routes: { home: { tab: "Home" }, settings: { tab: "Settings" } },
  });
  const disposed = [];
  const unmount = mountNavigation(root, router, {
    showHeader: false,
    showTabBar: false,
    pages: {
      home: () => {
        router.switchTab("settings");
        return () => disposed.push("home");
      },
      settings: () => {},
    },
  });
  assert.equal(part("tabs"), null);
  assert.equal(part("header"), null);
  assert.equal(router.getSnapshot().current.name, "settings");
  assert.equal(part("outlet").children.length, 1);
  unmount();
  assert.deepEqual(disposed, ["home"]);
});

test("page lifecycle hides cached pages and unloads removed pages", () => {
  const { root } = fixture();
  const events = [];
  const page = (name) => () => ({
    onShow: () => events.push(`${name}:show`),
    onHide: () => events.push(`${name}:hide`),
    onUnload: () => events.push(`${name}:unload`),
  });
  const router = createRouter({ initialRoute: "home", routes: { home: {}, detail: {} } });
  const unmount = mountNavigation(root, router, { pages: { home: page("home"), detail: page("detail") } });
  router.navigateTo("detail");
  router.navigateBack();
  unmount();
  unmount();
  assert.deepEqual(events, ["home:show", "home:hide", "detail:show", "detail:hide", "detail:unload", "home:show", "home:hide", "home:unload"]);
});

test("page motion reverses for back, settles on interruption, and respects reduced motion", () => {
  const { document, root, part } = fixture();
  const { animations, preference } = enableAnimations(document);
  const router = createRouter({
    initialRoute: "home", routes: { home: { tab: "Home" }, detail: {}, other: { tab: "Other" } },
  });
  const disposed = [];
  const unmount = mountNavigation(root, router, {
    pages: { home: () => () => disposed.push("home"), detail: () => () => disposed.push("detail"), other: () => {} },
  });
  const home = part("page");
  assert.equal(animations.length, 0);
  router.navigateTo("detail");
  const detail = part("outlet").children[1];
  assert.equal(home.hidden, true);
  assert.equal(home.inert, true);
  assert.equal(home.getAttribute("aria-hidden"), "true");
  assert.equal(animations.at(-1).frames[0].transform, "translateX(24px)");

  router.navigateBack();
  assert(animations.slice(0, 2).every(animation => animation.canceled));
  assert.equal(home.hidden, false);
  assert.equal(home.inert, false);
  assert.equal(home.getAttribute("aria-hidden"), null);
  assert.deepEqual(disposed, ["detail"]);
  assert.equal(animations.at(-1).frames[0].transform, "translateX(-24px)");
  animations.at(-1).dispatchEvent(new Event("finish"));
  assert.equal(detail.parent, undefined);
  assert.equal(home.getAttribute("data-ab-v5-entering"), null);

  router.switchTab("other");
  assert.equal(animations.at(-1).frames[0].transform, "translateX(0px)");
  preference.matches = true;
  preference.dispatchEvent(new Event("change"));
  assert.equal(home.parent, undefined);
  assert.equal(animations.at(-1).canceled, true);
  const total = animations.length;
  router.navigateTo("detail");
  assert.equal(animations.length, total);
  unmount();
});

test("page motion can be disabled", () => {
  const { document, root } = fixture();
  const { animations } = enableAnimations(document);
  const router = createRouter({ initialRoute: "home", routes: { home: {}, detail: {} } });
  const unmount = mountNavigation(root, router, {
    animatePages: false,
    pages: { home: () => {}, detail: () => {} },
  });
  router.navigateTo("detail");
  assert.deepEqual(animations, []);
  unmount();
});

test("navigation during page cleanup skips the superseded route", () => {
  const { document, root, part } = fixture();
  enableAnimations(document);
  const router = createRouter({
    initialRoute: "home",
    routes: { home: {}, intermediate: {}, final: {} },
  });
  let intermediateMounts = 0;
  const unmount = mountNavigation(root, router, {
    pages: {
      home: () => () => router.reLaunch("final"),
      intermediate: () => { intermediateMounts++; },
      final: () => {},
    },
  });
  router.reLaunch("intermediate");
  assert.equal(intermediateMounts, 0);
  assert.equal(part("title").textContent, "final");
  unmount();
});

test("host back preview preserves the stack on cancel and continues from the last gesture frame", () => {
  const { document, root } = fixture();
  const { animations } = enableAnimations(document);
  document.defaultView.__ASTROBOX_WEB_NAVIGATION__ = true;
  const router = createRouter({ initialRoute: "home", routes: { home: {}, detail: {} } });
  let progress;
  const lifecycle = [];
  const unmount = mountNavigation(root, router, {
    web: { bindNavigation(_, update) { progress = update; return () => {}; } },
    pages: {
      home: () => ({ onShow: () => lifecycle.push("home") }),
      detail: () => ({ onUnload: () => lifecycle.push("unload") }),
    },
  });
  progress(.2);
  assert.equal(animations.length, 0);
  router.navigateTo("detail");
  progress(.5);
  assert.equal(animations.at(-1).currentTime, 110);
  assert.equal(animations.at(-2).paused, true);
  progress(0);
  assert.equal(animations.at(-2).playbackRate, -1);
  animations.at(-2).dispatchEvent(new Event("finish"));
  assert.equal(animations.at(-2).canceled, true);
  assert.equal(router.getSnapshot().current.name, "detail");
  assert.deepEqual(lifecycle, ["home"]);
  progress(.75);
  router.navigateBack();
  assert.equal(animations.at(-2).frames[0].transform, "translate3d(75%,0,0)");
  assert.deepEqual(lifecycle, ["home", "unload", "home"]);
  unmount();
  assert.equal(animations.at(-1).canceled, true);
});
