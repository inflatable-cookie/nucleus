/** Exhaustion stays distinct from daemon transport so it cannot enter an unlimited retry loop. */
const SSH_AUTH_EXHAUSTED = "SSH authentication retry budget exhausted";
export const isSshAuthExhausted = (value: unknown) =>
  String(value instanceof Error ? value.message : value).includes(SSH_AUTH_EXHAUSTED);
