import { ext } from "./api";

export type BadgeState = "ok" | "off" | "unreachable";

/** Small status hint on the toolbar icon: "!" when Haul is unreachable, "off" when paused. */
export async function setBadge(state: BadgeState, detail?: string): Promise<void> {
  const text = state === "ok" ? "" : state === "off" ? "off" : "!";
  const title = state === "unreachable"
    ? "Haul is not running — downloads stay in the browser"
    : state === "off" ? "Haul — capture off" : "Haul";
  await Promise.all([
    ext.action.setBadgeText({ text }),
    ext.action.setBadgeBackgroundColor({ color: state === "unreachable" ? "#F5A33D" : "#3DD6F5" }),
    ext.action.setTitle({ title: detail ?? title }),
  ]).catch(() => undefined);
}
