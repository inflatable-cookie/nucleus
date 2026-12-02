import React from "react";
import { createRoot } from "react-dom/client";
import { WebApp } from "./app";
import { requestRustBoard } from "./rust-board";

const fragment = new URLSearchParams(window.location.hash.slice(1));
const token = fragment.get("token");
window.history.replaceState(null, "", window.location.pathname);

const target = document.getElementById("root");
if (!target) throw new Error("Missing Nucleus board root.");
const root = createRoot(target);

async function start() {
  if (token) {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const response = await Promise.race([
        requestRustBoard("/pair", {
          method: "POST",
          headers: { authorization: `Bearer ${token}` },
          signal: controller.signal,
        }),
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            controller.abort();
            reject(new Error("timeout"));
          }, 10_000);
        }),
      ]);
      if (!response.ok) {
        root.render(
          <p role="alert">
            This board link was refused or has expired. Run{" "}
            <code>nucleus ui</code> to open a fresh link.
          </p>,
        );
        return;
      }
    } catch {
      root.render(
        <p role="alert">
          Could not connect to pair this board. Check that Nucleus is running,
          then run <code>nucleus ui</code> to open a fresh link.
        </p>,
      );
      return;
    } finally {
      clearTimeout(timer);
    }
  }
  root.render(<WebApp />);
}

root.render(<p role="status">Connecting to the Nucleus engine…</p>);
void start();
