import React from "react";
import { Dialog, type Colors } from "../controls";

/** A record's detail: a modal, or in place in the inbox detail pane when `inline`. */
export function RecordModal({
  label,
  title,
  eyebrow,
  compact,
  c,
  onClose,
  inline = false,
  children,
}: {
  label: string;
  title: string;
  eyebrow?: React.ReactNode;
  compact: boolean;
  c: Colors;
  onClose: () => void;
  inline?: boolean;
  children: React.ReactNode;
}) {
  return (
    <Dialog
      c={c}
      title={title}
      wrapTitle
      label={label}
      closeLabel="Close detail"
      bodyLabel={`${label} content`}
      onClose={onClose}
      eyebrow={eyebrow}
      backdropLabel={`Close ${label.charAt(0).toLowerCase()}${label.slice(1)}`}
      wide
      inline={inline}
    >
      {children}
    </Dialog>
  );
}
