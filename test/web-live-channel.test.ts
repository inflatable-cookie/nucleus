import assert from "node:assert/strict";
import { test } from "node:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { readLiveFrames } from "../client/web/live-channel";
import {
  createRustBoardTransport,
  createRustInvalidator,
  listenForRustChanges,
} from "../client/web/rust-board";
import { waitFor } from "./support/fixtures";

void test("the reader splits native frames and keeps a partial one for the next read", () => {
  const split = readLiveFrames(
    'retry: 3000\n\n: keepalive\n\nevent: refresh\ndata: {}\n\nevent: invalidate\ndata: {"taskId":"fixture","vers',
  );
  assert.deepEqual(split.frames, [
    { event: null, data: null },
    { event: null, data: null },
    { event: "refresh", data: "{}" },
  ]);
  assert.equal(split.rest, 'event: invalidate\ndata: {"taskId":"fixture","vers');

  const completed = readLiveFrames(split.rest + 'ion":7}\n\n');
  assert.deepEqual(completed, {
    frames: [{ event: "invalidate", data: '{"taskId":"fixture","version":7}' }],
    rest: "",
  });
});

void test("carriage returns are normalised before a frame is split", () => {
  const read = readLiveFrames("event: settings\r\ndata: {}\r\n\r");
  assert.deepEqual(read.frames, []);
  assert.deepEqual(readLiveFrames(read.rest + "\n"), {
    frames: [{ event: "settings", data: "{}" }],
    rest: "",
  });
});

void test("only valid native task notifications invalidate the projection", async () => {
  const received: Array<[string | undefined, boolean | undefined]> = [];
  const controller = new AbortController();
  const payload =
    [
      ": keepalive",
      "retry: 3000",
      "event: future-event\ndata: {}",
      "event: invalidate\ndata: not json",
      'event: invalidate\ndata: {"taskId":"fixture","version":"wrong"}',
      'event: invalidate\ndata: {"taskId":"fixture","version":7,"detailOnly":true}',
      "event: refresh\ndata: {}",
    ].join("\n\n") + "\n\n";
  await listenForRustChanges(
    (id, detailOnly) => {
      received.push([id, detailOnly]);
      if (received.length >= 2) controller.abort();
    },
    controller.signal,
    undefined,
    createRustBoardTransport(
      async () =>
        new Response(
          new ReadableStream({
            start(stream) {
              stream.enqueue(new TextEncoder().encode(payload));
              stream.close();
            },
          }),
          { status: 200 },
        ),
    ),
  );

  assert.deepEqual(received, [
    ["fixture", true],
    [undefined, undefined],
  ]);
});

for (const precedingRead of ["fulfills", "rejects"] as const) {
  void test(`a native push queues one trailing read when its preceding read ${precedingRead}`, async () => {
    const client = new QueryClient();
    const queryKey = ["rust-board", "list"];
    const reads: AbortSignal[] = [];
    let settleFirst: () => void = () => {};
    const observer = new QueryObserver(client, {
      queryKey,
      retry: false,
      queryFn: ({ signal }) => {
        reads.push(signal);
        if (reads.length > 1) return Promise.resolve("fresh result");
        return new Promise<string>((resolve, reject) => {
          settleFirst = () => {
            if (precedingRead === "fulfills") resolve("superseded result");
            else reject(new Error("initial read failed"));
          };
        });
      },
    });
    const unsubscribe = observer.subscribe(() => {});
    try {
      const invalidate = createRustInvalidator(client);
      const sseController = new AbortController();
      let delivered = 0;
      const listening = listenForRustChanges(
        (id, detailOnly) => {
          delivered++;
          invalidate(id, detailOnly);
          if (delivered >= 3) sseController.abort();
        },
        sseController.signal,
        undefined,
        createRustBoardTransport(
          async () =>
            new Response(
              new ReadableStream({
                start(stream) {
                  stream.enqueue(
                    new TextEncoder().encode(
                      'event: invalidate\ndata: {"taskId":"fixture","version":7}\n\n'.repeat(3),
                    ),
                  );
                  stream.close();
                },
              }),
              { status: 200 },
            ),
        ),
      );
      await waitFor(() => delivered === 3, undefined, "three invalidates are delivered");
      await listening;

      assert.equal(reads.length, 1, "the first read stays in flight");
      assert.equal(reads[0]?.aborted, false);
      settleFirst();
      await waitFor(
        () => observer.getCurrentResult().data === "fresh result",
        undefined,
        "the trailing read updates the observed board",
      );
      assert.equal(reads.length, 2, "the three pushes were coalesced");
      assert.equal(reads[0]?.aborted, false);
    } finally {
      unsubscribe();
      client.clear();
    }
  });
}

void test("stalled streams reconnect after complete frames stop, and teardown cancels the attempt", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { createRustBoardTransport, listenForRustChanges } =
    await import("../client/web/rust-board");
  const controllers: ReadableStreamDefaultController<Uint8Array>[] = [];
  const signals: AbortSignal[] = [];
  const states: string[] = [];
  let refreshes = 0;
  const fetcher: typeof fetch = async (_url, init) => {
    if (init?.signal) signals.push(init.signal);
    return new Response(
      new ReadableStream({ start: (controller) => controllers.push(controller) }),
      {
        headers: { "content-type": "text/event-stream" },
      },
    );
  };
  const abort = new AbortController();
  const listening = listenForRustChanges(
    () => {},
    abort.signal,
    {
      resync: () => {
        refreshes++;
      },
      settingsChanged: () => {},
      storageChanged: () => {},
      planningChanged: () => {},
      profileUsageChanged: () => {},
      connection: (state) => states.push(state),
    },
    createRustBoardTransport(fetcher),
  );
  const flush = async () => {
    for (let i = 0; i < 12; i++) await Promise.resolve();
  };
  const send = (value: string) => controllers.at(-1)!.enqueue(new TextEncoder().encode(value));
  try {
    await flush();
    t.mock.timers.tick(44_999);
    await flush();
    assert.deepEqual(states, ["live"]);
    t.mock.timers.tick(1);
    await flush();
    assert.deepEqual(states, ["live", "retrying"]);
    assert.equal(signals[0]?.aborted, true);
    t.mock.timers.tick(3000);
    await flush();
    assert.equal(controllers.length, 2);
    send("event: refresh\ndata: {}\n\n: keep");
    await flush();
    assert.equal(refreshes, 1);
    t.mock.timers.tick(44_000);
    send("alive\n\n");
    await flush();
    t.mock.timers.tick(44_999);
    await flush();
    assert.equal(states.at(-1), "live", "a complete split heartbeat resets the deadline");
    send("unknown: ignored\n\nevent: invalidate\ndata: partial");
    await flush();
    t.mock.timers.tick(1);
    await flush();
    assert.equal(
      states.at(-1),
      "retrying",
      "an incomplete frame cannot keep a stalled stream alive",
    );
    t.mock.timers.tick(3000);
    await flush();
    assert.equal(controllers.length, 3);
  } finally {
    abort.abort();
    await listening;
  }
  assert.equal(signals.at(-1)?.aborted, true);
  t.mock.timers.tick(100_000);
  await flush();
  assert.equal(controllers.length, 3, "teardown prevents another reconnect");
});

void test("a stalled request times out, while an authentication failure does not reconnect", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { createRustBoardTransport, listenForRustChanges } =
    await import("../client/web/rust-board");
  const states: string[] = [];
  let calls = 0;
  let firstSignal: AbortSignal | null | undefined;
  const fetcher: typeof fetch = (_url, init) => {
    calls++;
    if (calls === 1) {
      firstSignal = init?.signal;
      return new Promise(() => {});
    }
    return Promise.resolve(new Response(null, { status: 401 }));
  };
  const abort = new AbortController();
  const listening = listenForRustChanges(
    () => {},
    abort.signal,
    {
      resync: () => {},
      settingsChanged: () => {},
      storageChanged: () => {},
      planningChanged: () => {},
      profileUsageChanged: () => {},
      connection: (state) => states.push(state),
    },
    createRustBoardTransport(fetcher),
  );
  const flush = async () => {
    for (let i = 0; i < 12; i++) await Promise.resolve();
  };
  t.mock.timers.tick(45_000);
  await flush();
  assert.equal(firstSignal?.aborted, true);
  assert.deepEqual(states, ["retrying"]);
  t.mock.timers.tick(3000);
  await listening;
  assert.deepEqual(states, ["retrying", "expired"]);
  t.mock.timers.tick(100_000);
  assert.equal(calls, 2);
});
