import type { ShortcutActivation } from "@/bindings";

/** How a take is started and ended: hold to talk, or tap to start and stop. */
export type Way = "hold" | "tap";

/**
 * The ways onboarding teaches, in order, for the configured activation.
 * Shengxie defaults to push-to-talk, where only holding works, so a tap
 * lesson would teach something the hotkey cannot do.
 */
export const waysFor = (
  activation: ShortcutActivation | null | undefined,
): Way[] => {
  switch (activation) {
    case "toggle":
      return ["tap"];
    case "hold_or_toggle":
      return ["hold", "tap"];
    default:
      return ["hold"];
  }
};
