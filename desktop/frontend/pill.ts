import { listen } from "@tauri-apps/api/event";
import { featherIcon, h } from "./dom";

type PillState = { text: string; kind: "working" | "done" | "error" };

/** The small status pill shown while an automatic reply is written. It never takes focus. */
export async function startPill(root: HTMLElement): Promise<void> {
  document.body.classList.add("pill-body");
  const label = h("span", { class: "pill-label" });
  const pill = h("div", { class: "pill", role: "status", "aria-live": "polite" }, featherIcon(), label);
  root.replaceChildren(pill);
  await listen<PillState>("pill", ({ payload }) => {
    label.textContent = payload.text;
    pill.dataset.kind = payload.kind;
  });
}
