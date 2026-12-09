import { test } from "node:test";
import assert from "node:assert/strict";
import React from "react";
import { mount } from "./support/render";

const h = React.createElement;

// A store subscription is keyed by subscribe, not the changing snapshot reader.
void test("an external store subscribes once while its snapshot reader identity changes, and still follows the store", () => {
  let snapshot = { count: 0 };
  const listeners = new Set<() => void>();
  const counters = { subscribes: 0, unsubscribes: 0, renders: 0 };
  const subscribe = (onChange: () => void) => {
    counters.subscribes += 1;
    listeners.add(onChange);
    return () => {
      counters.unsubscribes += 1;
      listeners.delete(onChange);
    };
  };
  // The react-query shape: a new reader arrow every render over a cached value.
  function Store() {
    counters.renders += 1;
    const value = React.useSyncExternalStore(subscribe, () => snapshot);
    return h("span", { accessibilityLabel: "count" }, `count ${value.count}`);
  }
  const tree = mount(h(Store));
  assert.equal(tree.text(), "count 0");
  assert.deepEqual(
    [counters.subscribes, counters.unsubscribes],
    [1, 0],
    "the store is subscribed exactly once",
  );

  // Three re-renders with a changed reader identity and an unchanged value.
  for (let pass = 0; pass < 3; pass++) tree.update(h(Store));
  assert.equal(tree.text(), "count 0");
  assert.deepEqual(
    [counters.subscribes, counters.unsubscribes],
    [1, 0],
    "reader identity is not a subscription dependency",
  );

  // The store still drives the surface, and settles instead of churning.
  snapshot = { count: 1 };
  for (const listener of listeners) listener();
  assert.equal(tree.text(), "count 1", "a store change renders the new value");
  const settledAt = counters.renders;
  tree.update(h(Store));
  assert.equal(counters.renders, settledAt + 1, "one re-render per update, no continuing churn");
  assert.deepEqual([counters.subscribes, counters.unsubscribes], [1, 0], "no pass resubscribed");

  // Disposal releases the one subscription, so a finished surface stops listening.
  tree.update(h("div", null, "closed"));
  assert.deepEqual(
    [counters.subscribes, counters.unsubscribes],
    [1, 1],
    "the surface releases its subscription when it leaves",
  );
});

void test("a changed subscribe identity replaces the old subscription exactly once", () => {
  let snapshot = { count: 0 };
  const counters = { first: 0, second: 0, unsubscribes: 0 };
  const first = (_onChange: () => void) => {
    counters.first += 1;
    return () => {
      counters.unsubscribes += 1;
    };
  };
  const second = (_onChange: () => void) => {
    counters.second += 1;
    return () => {
      counters.unsubscribes += 1;
    };
  };
  function Store({ subscribe }: { subscribe: (onChange: () => void) => () => void }) {
    const value = React.useSyncExternalStore(subscribe, () => snapshot);
    return h("span", { accessibilityLabel: "count" }, `count ${value.count}`);
  }
  const tree = mount(h(Store, { subscribe: first }));
  tree.update(h(Store, { subscribe: first }));
  assert.deepEqual(
    [counters.first, counters.second, counters.unsubscribes],
    [1, 0, 0],
    "an unchanged store keeps one subscription",
  );
  tree.update(h(Store, { subscribe: second }));
  assert.deepEqual(
    [counters.first, counters.second, counters.unsubscribes],
    [1, 1, 1],
    "a new store releases the old and takes one",
  );
  snapshot = { count: 2 };
  tree.update(h(Store, { subscribe: second }));
  assert.equal(tree.text(), "count 2");
});

void test("a store whose snapshot is never the same value still trips the render-loop guard", () => {
  function Unstable() {
    const value = React.useSyncExternalStore(
      () => () => {},
      () => ({ at: Math.random() }),
    );
    return h("span", null, String(value.at));
  }
  assert.throws(
    () => mount(h(Unstable)),
    /render loop: 500\d+? passes/,
    "the guard is not raised, removed or skipped",
  );
});

void test("effects run children before parents in sibling and hook order", () => {
  const calls: string[] = [];
  function Child({ name, version }: { name: string; version: number }) {
    React.useEffect(() => {
      calls.push(`${name} first`);
    }, [name, version]);
    React.useEffect(() => {
      calls.push(`${name} second`);
    }, [name, version]);
    return h("span");
  }
  function Parent({ version }: { version: number }) {
    React.useEffect(() => {
      calls.push("parent");
    }, [version]);
    return h("div", null, h(Child, { name: "one", version }), h(Child, { name: "two", version }));
  }
  const ui = mount(h(Parent, { version: 1 }));
  assert.deepEqual(calls, ["one first", "one second", "two first", "two second", "parent"]);
  calls.length = 0;
  ui.update(h(Parent, { version: 2 }));
  assert.deepEqual(calls, ["one first", "one second", "two first", "two second", "parent"]);
});
