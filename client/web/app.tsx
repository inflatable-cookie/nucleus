import { RUST_PROFILE_USAGE_KEY } from "../rust-contracts";
import { BoardLiveContext } from "../board-live";
import { useCallback, useEffect, useMemo, useState } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MainSurface, registerSettingsOpener } from "../queue";
import { StandaloneSettingsScreen } from "../settings-screen";
import { hintSettingsSection } from "../settings-hint";
import { WebContext } from "./shell";
import { useWebTheme } from "./theme";
import {
  createPushInvalidator,
  createRustInvalidator,
  rustTaskListKey,
  listenForRustChanges,
  isRustHttpError,
  createSessionConfirmer,
} from "./rust-board";
import { listenForPlanningIssues, listenForPlanningProgress } from "./rust-planning";
import { createRustAdapter } from "./rust-adapter";
import { DevicePairPrompt } from "./device-pairing";
import { boardThemeFromT3 } from "../../hosts/t3code/board-theme";
import type * as api from "../../shared/board-contracts";

// Each pairing gets its own adapter and query cache, so no session, scope or
// cached read outlives the pairing that produced it.
function createPairing(epoch: number) {
  return {
    epoch,
    adapter: createRustAdapter(),
    query: new QueryClient({
      defaultOptions: {
        queries: {
          staleTime: Infinity,
          refetchOnWindowFocus: false,
          refetchOnReconnect: false,
          retry: (attempt, error) =>
            !isRustHttpError(error, 401) && !isRustHttpError(error, 403) && attempt < 2,
        },
      },
    }),
  };
}

export function WebApp() {
  const [planningIssues, setPlanningIssues] = useState<Record<string, string>>({});
  const [failedPlans, setFailedPlans] = useState<Record<string, string>>({});
  const [pairing, setPairing] = useState(() => createPairing(0));
  const { adapter, query, epoch: sessionEpoch } = pairing;
  useEffect(
    () =>
      listenForPlanningIssues(adapter.rust, (collection, issues, failedProjects) => {
        if (collection === "Plans") setFailedPlans(failedProjects);
        const message = issues.join("\n");
        setPlanningIssues((previous) =>
          (previous[collection] ?? "") === message
            ? previous
            : { ...previous, [collection]: message },
        );
      }),
    [adapter],
  );
  const [themeRevision, setThemeRevision] = useState(0);
  const readRustTheme = useCallback(
    async (signal: AbortSignal) => {
      const inputs = await adapter.rust.theme(signal);
      return inputs.theme ? boardThemeFromT3(inputs.theme) : null;
    },
    [adapter],
  );
  const { appearance, theme } = useWebTheme(readRustTheme, themeRevision);
  const [live, setLive] = useState(false);
  const [ready, setReady] = useState(false);
  // A pairing the engine expired (401) or refused (403) needs a fresh pairing;
  // retrying the same cookie cannot recover it.
  const [repair, setRepair] = useState<"expired" | "refused" | null>(null);
  // The live channel's last failure. A stream that drops reconnects below, and
  // the reader says why in the meantime instead of failing silently.
  const [liveError, setLiveError] = useState<string | null>(null);
  const [settings, setSettings] = useState(window.location.pathname === "/settings");
  // Each project's plan reaches the board as its own read settles, so a slow project
  // never holds the others back. The final list from the read replaces these results.
  useEffect(
    () =>
      listenForPlanningProgress(adapter.rust, (event) => {
        if (event.kind === "begin") {
          const reading = event.projects;
          query.setQueryData<api.PlanningPlanSnapshot[]>(["nucleus", "plans"], (plans) =>
            plans?.filter((plan) => reading.includes(plan.project)),
          );
          return;
        }
        query.setQueryData<api.PlanningPlanSnapshot[]>(["nucleus", "plans"], (plans) => [
          ...(plans ?? []).filter((plan) => plan.project !== event.project),
          ...(event.plan ? [event.plan] : []),
        ]);
        setFailedPlans((previous) => {
          const next = { ...previous };
          if (event.failure) next[event.project] = event.failure;
          else delete next[event.project];
          return next;
        });
      }),
    [adapter, query],
  );
  const invalidateRust = useMemo(() => createRustInvalidator(query), [query]);
  const context = useMemo(() => ({ transport: adapter, settings }), [adapter, settings]);
  const openSettings = useCallback((open: boolean) => {
    window.history.pushState(null, "", open ? "/settings" : "/");
    setSettings(open);
  }, []);
  useEffect(() => {
    const readLocation = () => setSettings(window.location.pathname === "/settings");
    window.addEventListener("popstate", readLocation);
    return () => window.removeEventListener("popstate", readLocation);
  }, []);
  useEffect(() => {
    registerSettingsOpener((section) => {
      if (section) hintSettingsSection(section);
      openSettings(true);
    });
  }, [openSettings]);
  // A new pairing replaces the adapter, query client and notices together. The
  // board stays hidden until the engine confirms that pairing's session.
  const startSession = useCallback(() => {
    setPlanningIssues({});
    setFailedPlans({});
    setReady(false);
    setPairing((previous) => createPairing(previous.epoch + 1));
  }, []);
  // The Rust engine pushes task and settings invalidations; every board read
  // goes through the adapter again, never by polling.
  useEffect(() => {
    const controller = new AbortController();
    const invalidateBoard = createPushInvalidator(query);
    const refreshBoard = () => {
      if (!controller.signal.aborted) invalidateBoard({ queryKey: ["nucleus"] });
    };
    // A session the adapter has not read yet is confirmed here. A different session
    // from this adapter's last read starts a new pairing instead.
    const confirmSession = createSessionConfirmer(
      () => adapter.refreshSession(),
      controller.signal,
      {
        confirmed: () => {
          setReady(true);
          refreshBoard();
        },
        changed: startSession,
        refused: () => refuse(),
      },
    );
    // A refused pairing is permanent: stop this pairing's stream and session reads
    // so nothing retries silently, and ask the reader to pair again.
    const refuse = () => {
      controller.abort();
      setLive(false);
      setRepair("refused");
      setLiveError("The engine refused this board pairing. Run nucleus ui to pair again");
    };
    void listenForRustChanges(invalidateRust, controller.signal, {
      // Every opened stream and every later refresh marker re-reads the session
      // before the board renders or refreshes.
      resync: () => {
        invalidateRust();
        confirmSession();
      },
      // The stream does not identify a Settings domain, so any settings event may
      // be a registry change and must invalidate project-scoped collections.
      settingsChanged: () => {
        invalidateBoard({
          queryKey: ["nucleus"],
          predicate: ({ queryKey: [, area, detail] }) =>
            [
              "state",
              "planning-projects",
              "plans",
              "leads",
              "decisions",
              "profiles",
              "project-settings",
              "capacity-state",
              "hosts",
              "mcp-tokens",
            ].some((key) => key === area) ||
            (area === "github-accounts" && detail === "settings"),
        });
      },
      storageChanged: () => invalidateBoard({ queryKey: ["nucleus", "work-storage"] }),
      planningChanged: () => {
        // A source item can change its task’s lane without changing the task row.
        invalidateBoard({ queryKey: rustTaskListKey, exact: true });
        invalidateBoard({
          queryKey: ["nucleus"],
          predicate: ({ queryKey: [, area] }) =>
            ["plans", "leads", "lane-document", "item"].some((key) => key === area),
        });
      },
      profileUsageChanged: () => invalidateBoard({ queryKey: RUST_PROFILE_USAGE_KEY }),
      decisionsChanged: () =>
        invalidateBoard({
          queryKey: ["nucleus"],
          predicate: ({ queryKey: [, area] }) => area === "decisions" || area === "decision",
        }),
      themeChanged: () => setThemeRevision((value) => value + 1),
      catalogChanged: () => {
        invalidateBoard({ queryKey: ["nucleus", "state"] });
        invalidateBoard({ queryKey: ["nucleus", "profile-vocabulary"] });
        invalidateBoard({ queryKey: ["nucleus", "profiles", "compatibility"] });
      },
      connection: (state) => {
        if (state === "refused") {
          refuse();
          return;
        }
        setLive(state === "live");
        setRepair(state === "expired" ? "expired" : null);
        setLiveError(
          state === "expired"
            ? "The board link expired. Run nucleus ui to open a fresh one"
            : state === "retrying"
              ? "Reconnecting to the engine"
              : null,
        );
      },
    });
    return () => controller.abort();
  }, [adapter, query, invalidateRust, startSession]);
  useEffect(() => {
    document.documentElement.style.colorScheme = appearance;
    document.body.style.background = theme.colors.surface0;
  }, [appearance, theme]);
  return (
    <QueryClientProvider key={sessionEpoch} client={query}>
      <>
        <WebContext.Provider value={context}>
          <BoardLiveContext.Provider value={live}>
            <div
              data-live-channel={live ? "connected" : "disconnected"}
              style={{
                display: "flex",
                flexDirection: "column",
                height: "100vh",
                width: "100%",
                overflowX: "auto",
                colorScheme: appearance,
                background: theme.colors.surface0,
                color: theme.colors.foreground,
              }}
            >
              {liveError && (
                <p
                  role="alert"
                  data-live-error
                  style={{
                    margin: 0,
                    padding: "6px 12px",
                    background: theme.colors.surface2,
                    color: theme.colors.statusWarning,
                  }}
                >
                  {liveError}.
                </p>
              )}
              <div style={{ display: "flex", flex: 1, minHeight: 0 }}>
                {repair ? (
                  <DevicePairPrompt
                    c={theme.colors}
                    onPaired={() => {
                      setRepair(null);
                      setLiveError(null);
                      startSession();
                    }}
                  />
                ) : !ready ? (
                  <p role="status">Connecting to the Nucleus engine…</p>
                ) : settings ? (
                  <StandaloneSettingsScreen
                    theme={theme}
                    layout={{ compact: false }}
                    onBack={() => openSettings(false)}
                  />
                ) : (
                  <MainSurface
                    theme={theme}
                    layout={{ compact: false }}
                    rustBoard={invalidateRust}
                    failedPlans={failedPlans}
                    planningIssues={Object.values(planningIssues).filter(Boolean).join("\n")}
                  />
                )}
              </div>
            </div>
          </BoardLiveContext.Provider>
        </WebContext.Provider>
      </>
    </QueryClientProvider>
  );
}
