export const SLOT_LABELS = {
  capability: "capability",
  observer: "observer",
  history: "history policy",
  failures: "failure policy",
  store: "store",
  provider: "provider",
  trace: "trace hooks",
  on_stop: "on stop",
} as const;

export type Slot = keyof typeof SLOT_LABELS;

export const SLOTS = Object.keys(SLOT_LABELS) as [Slot, ...Slot[]];
