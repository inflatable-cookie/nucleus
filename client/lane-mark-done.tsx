import { useRef, useState } from "react";
import { Text, View, type ViewInstance } from "react-native";
import type { LaneView, Project, ProjectPlan } from "../shared/board-contracts";
import {
  laneCounts,
  LANE_COUNTS_MISSING_WORDS,
  type LaneCountsUnavailable,
} from "../shared/lane-counts";
import { lanePlaces } from "../shared/lane-finder";
import { horizonTitle } from "../shared/planning-read";
import { Button, Dialog, Field, HelpPopover, HelpTip, row, type Colors } from "./controls";
import { roles, type } from "./design";

/** The lane facts a mark-done confirmation needs: its plans and its live work, or why it is unknown. */
export type MarkDoneLane = Pick<
  LaneView,
  "key" | "title" | "repositories" | "liveByPhase" | "terminalCount"
> & { countsUnavailable?: LaneCountsUnavailable };

/**
 * The small confirmation before a lane is marked done (nucleus#1536): it names
 * every project plan that lists the lane and the number of live tasks if it has
 * any, with Mark done and Cancel. Closing the dialog cancels too.
 */
export function MarkDoneConfirm({
  c,
  lane,
  projects,
  plans,
  busy = false,
  disposition = "done",
  onConfirm,
  onCancel,
}: {
  c: Colors;
  lane: MarkDoneLane;
  projects: readonly Project[];
  plans: readonly ProjectPlan[];
  busy?: boolean;
  disposition?: "done" | "abandoned";
  onConfirm: (note: string) => void;
  onCancel: () => void;
}) {
  const [note, setNote] = useState("");
  const title = disposition === "done" ? `Mark ${lane.title} done` : `Abandon ${lane.title}`;
  const r = roles(c);
  const body = {
    color: r.foreground,
    fontSize: type.body.fontSize,
    lineHeight: type.body.lineHeight,
  } as const;
  const listed = lanePlaces(lane, projects, plans).filter((place) => place.horizon);
  const counts = laneCounts(lane);
  return (
    <Dialog
      c={c}
      title={`${title}?`}
      label={`${title} confirmation`}
      closeLabel="Close confirmation"
      onClose={onCancel}
      bodyLabel={`${title} confirmation`}
      footer={
        <View style={row}>
          <Button
            small
            danger
            c={c}
            text={disposition === "done" ? "Mark done" : "Abandon"}
            label={title}
            disabled={busy || !note.trim()}
            onPress={() => onConfirm(note.trim())}
          />
          <Button
            small
            c={c}
            text="Cancel"
            label={
              disposition === "done"
                ? `Cancel marking ${lane.title} done`
                : `Cancel abandoning ${lane.title}`
            }
            onPress={onCancel}
          />
        </View>
      }
    >
      <Text style={body}>
        It moves to Finished lanes on every plan that lists it. You can reopen it.
      </Text>
      <Text selectable style={body}>
        {listed.length
          ? `Plans: ${listed
              .map((place) => `${place.name} (${place.horizon ? horizonTitle(place.horizon) : ""})`)
              .join(", ")}.`
          : "No plan lists this lane yet."}
      </Text>
      <Field c={c} label="Closing note" value={note} onChange={setNote} />
      {counts.known ? (
        counts.live > 0 && (
          <Text style={body}>
            {counts.live} {counts.live === 1 ? "live task" : "live tasks"}.
          </Text>
        )
      ) : (
        <Text style={body}>{LANE_COUNTS_MISSING_WORDS[counts.unavailable]}</Text>
      )}
    </Dialog>
  );
}

/**
 * The (?) beside Reopen: the explanation lives in the popover, not inline
 * (the settings UI convention, Tom 2026-11-08).
 */
export function ReopenHelp({ c, laneTitle }: { c: Colors; laneTitle: string }) {
  const [open, setOpen] = useState(false);
  const anchor = useRef<ViewInstance | null>(null);
  const text = "Returns the lane to its saved plan position.";
  return (
    <View ref={anchor} style={{ ...row, flexWrap: "nowrap" }}>
      <HelpTip
        c={c}
        label={`Reopen lane ${laneTitle}`}
        text={text}
        open={open}
        onOpenChange={setOpen}
      />
      {open && <HelpPopover c={c} anchor={anchor} label={`Reopen lane ${laneTitle}`} text={text} />}
    </View>
  );
}
