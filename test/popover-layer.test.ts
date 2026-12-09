import { test } from "node:test";
import assert from "node:assert/strict";
import React, { useRef, useState } from "react";
import { resolve } from "node:path";
import { build } from "esbuild";
import { JSDOM } from "jsdom";
import { isHTMLElement } from "../client/dom-element";
import { mount, required, useNativeStubs, type HostNode } from "./support/render";
import { waitFor } from "./support/budgets";

function rect(x: number, y: number, width: number, height: number): DOMRect {
  return {
    x,
    y,
    left: x,
    top: y,
    right: x + width,
    bottom: y + height,
    width,
    height,
    toJSON: () => ({}),
  };
}

useNativeStubs();
const h = React.createElement;
const c = {
  accent: "#1f6feb",
  accentForeground: "#ffffff",
  surface0: "#0d1117",
  surface1: "#161b22",
  surface2: "#30363d",
  border: "#30363d",
  foreground: "#f0f6fc",
  foregroundMuted: "#8b949e",
  statusWarning: "#f0883e",
  statusDanger: "#f85149",
  statusSuccess: "#3fb950",
} as never;
const noop = () => undefined;
const textOf = (node: HostNode | string): string =>
  typeof node === "string" ? node : node.children.map(textOf).join("");

const contains = (node: HostNode, label: string): boolean =>
  node.children.some(
    (child) =>
      typeof child !== "string" &&
      (child.props.accessibilityLabel === label || contains(child, label)),
  );

test("a popover places below its anchor, flips at edges, clamps inside the layer, hides when scrolled out and can match anchor width", async (t) => {
  const rootDir = resolve(import.meta.dirname, "..");
  const result = await build({
    stdin: {
      contents: `
        import React, { useRef } from "react";
        import { createRoot } from "react-dom/client";
        import { Text, View } from "react-native";
        import { Popover, PopoverHost } from "./client/popover";

        function App({ align, matchAnchorWidth }) {
          const anchor = useRef(null);
          return (
            <PopoverHost>
              <View ref={anchor} accessibilityLabel="Popover anchor">
                <Text>Anchor</Text>
              </View>
              <Popover anchor={anchor} align={align} matchAnchorWidth={matchAnchorWidth}>
                <View testID="popover-overlay-content">
                  <Text>Menu</Text>
                </View>
              </Popover>
            </PopoverHost>
          );
        }

        const root = createRoot(document.getElementById("root"));
        const render = (props) => root.render(<App {...props} />);
        window.addEventListener("popover-render", (e) => render(e.detail));
        window.addEventListener("popover-test-unmount", () => root.unmount(), { once: true });
        render({ align: "start", matchAnchorWidth: false });
      `,
      resolveDir: rootDir,
      loader: "tsx",
    },
    bundle: true,
    platform: "browser",
    format: "iife",
    write: false,
    jsx: "automatic",
    logLevel: "silent",
    alias: { "react-native": "react-native-web" },
  });
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => {
    dom.window.dispatchEvent(new dom.window.Event("popover-test-unmount"));
    dom.window.close();
  });

  let anchorRect = rect(200, 100, 40, 30);
  let layerRect = rect(100, 50, 700, 800);
  let size = { width: 240, height: 120 };
  let viewport = { width: 1440, height: 900 };

  const syncViewport = () => {
    Object.assign(dom.window, { innerWidth: viewport.width, innerHeight: viewport.height });
    Object.defineProperties(dom.window.document.documentElement, {
      clientWidth: { value: viewport.width, configurable: true },
      clientHeight: { value: viewport.height, configurable: true },
    });
    dom.window.dispatchEvent(new dom.window.Event("resize"));
  };
  syncViewport();
  Object.defineProperties(dom.window.HTMLElement.prototype, {
    offsetWidth: {
      get(this: HTMLElement) {
        return this.querySelector('[data-testid="popover-overlay-content"]') ? size.width : 0;
      },
      configurable: true,
    },
    offsetHeight: {
      get(this: HTMLElement) {
        return this.querySelector('[data-testid="popover-overlay-content"]') ? size.height : 0;
      },
      configurable: true,
    },
  });
  const originalGetBoundingClientRect = dom.window.HTMLElement.prototype.getBoundingClientRect;
  dom.window.HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
    const label = this.getAttribute("aria-label");
    const testId = this.getAttribute("data-testid");
    if (label === "Popover anchor") return anchorRect;
    if (testId === "nucleus-popover-layer") return layerRect;
    if (this.querySelector('[data-testid="popover-overlay-content"]'))
      return rect(0, 0, size.width, size.height);
    return originalGetBoundingClientRect.call(this);
  };
  const observed = new Set<{
    target: Element;
    callback: ResizeObserverCallback;
    observer: ResizeObserver;
  }>();
  const notifyResize = (item: {
    target: Element;
    callback: ResizeObserverCallback;
    observer: ResizeObserver;
  }) => {
    item.callback(
      [
        {
          target: item.target,
          contentRect: rect(0, 0, size.width, size.height),
          borderBoxSize: [],
          contentBoxSize: [],
          devicePixelContentBoxSize: [],
        },
      ],
      item.observer,
    );
  };
  class MockResizeObserver {
    constructor(private callback: ResizeObserverCallback) {}
    observe(target: Element) {
      if (target.querySelector('[data-testid="popover-overlay-content"]')) {
        const item = { target, callback: this.callback, observer: this };
        observed.add(item);
        queueMicrotask(() => notifyResize(item));
      }
    }
    unobserve() {}
    disconnect() {
      observed.clear();
    }
  }
  Object.assign(dom.window, { ResizeObserver: MockResizeObserver });

  dom.window.eval(required(result.outputFiles[0], "the mounted placement bundle").text);
  const doc = dom.window.document;
  const overlayBox = () => {
    const node = doc.querySelector<HTMLElement>(
      '[data-testid="nucleus-popover-layer"]',
    )?.firstElementChild;
    return isHTMLElement(node) ? node : null;
  };
  const remeasure = () => {
    for (const item of observed) notifyResize(item);
    dom.window.dispatchEvent(new dom.window.Event("scroll"));
  };

  await waitFor(
    () => overlayBox()?.style.left === "100px" && overlayBox()?.style.top === "84px",
    undefined,
    "below start placement",
  );
  assert.equal(overlayBox()?.style.opacity, "1");

  // Near the right edge and bottom, it aligns to the anchor's right edge and flips above.
  layerRect = rect(0, 0, 780, 600);
  anchorRect = rect(740, 540, 32, 24);
  size = { width: 240, height: 200 };
  remeasure();
  await waitFor(
    () => overlayBox()?.style.right === "8px" && overlayBox()?.style.bottom === "64px",
    undefined,
    "right-edge and above placement",
  );
  assert.equal(overlayBox()?.style.left, "");

  // Shorter viewport flips a tall layer's popover above too.
  layerRect = rect(0, 0, 780, 2000);
  anchorRect = rect(40, 380, 32, 24);
  viewport = { width: 1440, height: 520 };
  syncViewport();
  remeasure();
  await waitFor(
    () => overlayBox()?.style.bottom === String(2000 - 376) + "px",
    undefined,
    "viewport-clipped flip above",
  );

  // Too wide for either edge stays inside the column.
  layerRect = rect(0, 0, 360, 600);
  anchorRect = rect(150, 100, 40, 24);
  size = { width: 340, height: 100 };
  viewport = { width: 360, height: 900 };
  syncViewport();
  remeasure();
  await waitFor(
    () => overlayBox()?.style.left === "12px",
    undefined,
    "clamped inside narrow layer",
  );

  // Scrolled out of the layer hides the popover.
  anchorRect = rect(150, -80, 40, 24);
  remeasure();
  await waitFor(() => overlayBox()?.style.opacity === "0", undefined, "hidden when scrolled away");

  // matchAnchorWidth uses the anchor's width.
  anchorRect = rect(20, 100, 300, 24);
  size = { width: 120, height: 100 };
  dom.window.dispatchEvent(
    new dom.window.CustomEvent("popover-render", {
      detail: { align: "start", matchAnchorWidth: true },
    }),
  );
  remeasure();
  await waitFor(() => overlayBox()?.style.width === "300px", undefined, "matched anchor width");
});

test("a popover whose anchor sits above later siblings renders in the overlay layer, not inside its card", async () => {
  const { PopoverHost } = await import("../client/popover");
  const { Section, DropdownSelect, Button } = await import("../client/controls");
  function Screen() {
    const [value, setValue] = useState("");
    return h(
      PopoverHost,
      null,
      h(
        "View",
        { accessibilityLabel: "Card" },
        h(Section, {
          c,
          title: "Frontier grants",
          description: "While a grant stands, this planner needs no per-task question.",
          children: h("Text", null, "grant"),
        }),
        h(DropdownSelect, {
          c,
          label: "Add project limit override",
          value,
          placeholder: "+",
          compact: true,
          minWidth: 52,
          options: [
            { value: "a", label: "Alpha" },
            { value: "b", label: "A much longer project name" },
          ],
          onChange: setValue,
        }),
        h(Button, {
          c,
          iconOnly: true,
          icon: "Trash2",
          text: "Remove override",
          label: "Project-A: Remove override",
          onPress: noop,
        }),
      ),
      h("View", { accessibilityLabel: "Recorded changes" }, h("Text", null, "later sibling")),
    );
  }
  const ui = mount(h(Screen));
  const layer = () =>
    ui.ofType("View").find((node) => node.props.testID === "nucleus-popover-layer")!;
  const card = () => ui.get("Card");
  assert.ok(layer(), "the host mounts one layer");
  assert.equal(
    layer().props.pointerEvents,
    "box-none",
    "the layer passes presses through to the page",
  );
  assert.equal(layer().props.style.zIndex, 1000);
  assert.equal(layer().children.length, 0, "nothing open, nothing in the layer");

  ui.press("Frontier grants help");
  assert.ok(contains(layer(), "Frontier grants help text"), "the help panel is in the layer");
  assert.ok(!contains(card(), "Frontier grants help text"), "and not inside the card");
  ui.press("Frontier grants help");
  assert.equal(
    ui.query("Frontier grants help text"),
    undefined,
    "closing removes it from the layer",
  );

  ui.press("Add project limit override, +");
  assert.ok(
    contains(layer(), "Add project limit override: Alpha"),
    "the dropdown menu is in the layer",
  );
  assert.ok(!contains(card(), "Add project limit override: Alpha"));
  const box = layer().children[0] as HostNode;
  assert.equal(box.props.style.minWidth, 160, "the menu is never as narrow as its tiny trigger");
  assert.equal(box.props.style.maxWidth, 360, "it grows with its longest option up to a cap");
  assert.equal(box.props.style.opacity, 0, "unplaced until its anchor is measured");
  ui.press("Add project limit override: A much longer project name");
  assert.equal(layer().children.length, 0, "choosing closes the menu and clears the layer");

  ui.get("Project-A: Remove override").props.onHoverIn();
  assert.equal(textOf(layer()), "Remove override", "the icon button tooltip is in the layer");
  assert.ok(!textOf(card()).includes("Remove override"), "and not inside the card");
  ui.update(h("View"));
});

test("outside a host a popover renders in place, as before", async () => {
  const { Popover } = await import("../client/popover");
  function Owner() {
    const anchor = useRef(null);
    return h(
      "View",
      { ref: anchor, accessibilityLabel: "Owner" },
      h(Popover, {
        anchor,
        inlineStyle: { top: "100%", left: 0 },
        children: h("Text", { accessibilityLabel: "Inline content" }, "x"),
      }),
    );
  }
  const ui = mount(h(Owner));
  assert.ok(contains(ui.get("Owner"), "Inline content"));
  ui.update(h("View"));
});

void test("a hidden popover overlay is inert and unreachable by focus while its anchor is offscreen", async (t) => {
  const rootDir = resolve(import.meta.dirname, "..");
  const result = await build({
    stdin: {
      contents: `
        import React, { useRef } from "react";
        import { createRoot } from "react-dom/client";
        import { Pressable, Text, View } from "react-native";
        import { Popover, PopoverHost } from "./client/popover";

        function App() {
          const anchor = useRef(null);
          return (
            <PopoverHost>
              <View ref={anchor} accessibilityLabel="Popover anchor">
                <Text>Anchor</Text>
              </View>
              <Popover anchor={anchor}>
                <View testID="popover-overlay-content">
                  <Pressable accessibilityRole="button" accessibilityLabel="Popover action">
                    <Text>Popover action</Text>
                  </Pressable>
                </View>
              </Popover>
            </PopoverHost>
          );
        }

        const root = createRoot(document.getElementById("root"));
        root.render(<App />);
        window.addEventListener("popover-test-unmount", () => root.unmount(), { once: true });
      `,
      resolveDir: rootDir,
      loader: "tsx",
    },
    bundle: true,
    platform: "browser",
    format: "iife",
    write: false,
    jsx: "automatic",
    logLevel: "silent",
    alias: { "react-native": "react-native-web" },
  });
  const dom = new JSDOM('<!doctype html><div id="root"></div>', {
    url: "http://127.0.0.1/",
    runScripts: "dangerously",
    pretendToBeVisual: true,
  });
  t.after(() => {
    dom.window.dispatchEvent(new dom.window.Event("popover-test-unmount"));
    dom.window.close();
  });

  let anchorY = 120;
  let measureReady = false;

  Object.assign(dom.window, { innerWidth: 1024, innerHeight: 768 });
  Object.defineProperties(dom.window.document.documentElement, {
    clientWidth: { value: 1024, configurable: true },
    clientHeight: { value: 768, configurable: true },
  });
  Object.defineProperties(dom.window.HTMLElement.prototype, {
    offsetWidth: {
      get(this: HTMLElement) {
        return this.querySelector('[data-testid="popover-overlay-content"]') ? 180 : 0;
      },
      configurable: true,
    },
    offsetHeight: {
      get(this: HTMLElement) {
        return this.querySelector('[data-testid="popover-overlay-content"]') ? 60 : 0;
      },
      configurable: true,
    },
  });
  const originalGetBoundingClientRect = dom.window.HTMLElement.prototype.getBoundingClientRect;
  dom.window.HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
    const label = this.getAttribute("aria-label");
    const testId = this.getAttribute("data-testid");
    if (label === "Popover anchor") {
      return measureReady ? rect(40, anchorY, 120, 32) : rect(0, 0, 0, 0);
    }
    if (testId === "nucleus-popover-layer") {
      return rect(0, 0, 800, 600);
    }
    if (this.querySelector('[data-testid="popover-overlay-content"]')) {
      return rect(0, 0, 180, 60);
    }
    return originalGetBoundingClientRect.call(this);
  };
  class MockResizeObserver {
    private callback: ResizeObserverCallback;
    constructor(callback: ResizeObserverCallback) {
      this.callback = callback;
    }
    observe(target: Element) {
      if (target.querySelector('[data-testid="popover-overlay-content"]')) {
        const entry: ResizeObserverEntry = {
          target,
          contentRect: rect(0, 0, 180, 60),
          borderBoxSize: [],
          contentBoxSize: [],
          devicePixelContentBoxSize: [],
        };
        queueMicrotask(() => {
          this.callback([entry], this);
        });
      }
    }
    unobserve() {}
    disconnect() {}
  }
  Object.assign(dom.window, { ResizeObserver: MockResizeObserver });

  dom.window.eval(required(result.outputFiles[0], "the mounted popover bundle").text);
  const doc = dom.window.document;
  const layer = () => doc.querySelector<HTMLElement>('[data-testid="nucleus-popover-layer"]');
  const overlayBox = () => {
    const node = layer()?.firstElementChild;
    return isHTMLElement(node) ? node : null;
  };
  const actionButton = () => doc.querySelector<HTMLElement>('[aria-label="Popover action"]');

  // Before the anchor enters view, the measured offscreen overlay is mounted for layout but inert.
  await waitFor(
    () => Boolean(overlayBox() && actionButton() && overlayBox()?.style.left === "8px"),
    4000,
    "initial mounted overlay",
  );
  assert.equal(overlayBox()?.hasAttribute("inert"), true, "unplaced overlay is inert");
  assert.equal(overlayBox()?.getAttribute("aria-hidden"), "true", "unplaced overlay is hidden");
  assert.equal(overlayBox()?.style.opacity, "0");
  actionButton()?.focus();
  assert.notEqual(doc.activeElement, actionButton(), "hidden overlay cannot hold focus");

  // Once the anchor measures inside the layer, the overlay becomes active and focusable.
  measureReady = true;
  dom.window.dispatchEvent(new dom.window.Event("scroll"));
  await waitFor(() => overlayBox()?.style.opacity === "1", 4000, "onscreen anchor reveals overlay");
  assert.equal(overlayBox()?.hasAttribute("inert"), false, "visible overlay is not inert");
  assert.equal(overlayBox()?.hasAttribute("aria-hidden"), false);
  actionButton()?.focus();
  assert.equal(doc.activeElement, actionButton(), "visible overlay control accepts focus");

  // Scrolling the anchor offscreen hides the overlay, makes it inert, and evicts focus.
  anchorY = -80;
  dom.window.dispatchEvent(new dom.window.Event("scroll"));
  await waitFor(() => overlayBox()?.style.opacity === "0", 4000, "offscreen anchor hides overlay");
  assert.equal(overlayBox()?.hasAttribute("inert"), true, "offscreen overlay is inert");
  assert.equal(
    overlayBox()?.getAttribute("aria-hidden"),
    "true",
    "offscreen overlay is hidden from accessibility tools",
  );
  assert.notEqual(
    doc.activeElement,
    actionButton(),
    "scrolling the anchor offscreen evicts focus from the hidden subtree",
  );
  actionButton()?.focus();
  assert.notEqual(
    doc.activeElement,
    actionButton(),
    "hidden overlay descendants reject focus while offscreen",
  );

  // Scrolling the anchor back onscreen restores interactivity and focus.
  anchorY = 120;
  dom.window.dispatchEvent(new dom.window.Event("scroll"));
  await waitFor(
    () => overlayBox()?.style.opacity === "1",
    4000,
    "returning anchor restores overlay",
  );
  assert.equal(overlayBox()?.hasAttribute("inert"), false);
  assert.equal(overlayBox()?.hasAttribute("aria-hidden"), false);
  actionButton()?.focus();
  assert.equal(doc.activeElement, actionButton(), "restored overlay accepts focus again");
});
