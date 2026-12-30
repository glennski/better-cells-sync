// What several screens say about the status, and the appearance of the application.
import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useState } from "react";

import { errorTexts } from "./errors";
import type { Settings } from "./generated/Settings";
import type { StatusSnapshot } from "./generated/StatusSnapshot";
import type { WorkspaceInfo } from "./generated/WorkspaceInfo";
import type { Translator } from "./i18n";

export function workspaceState({ t }: Translator, workspace: WorkspaceInfo): string {
  const state = workspace.state;
  switch (state.type) {
    case "syncing":
      if (state.uploads === 0) return t("state.downloads", { count: state.downloads });
      if (state.downloads === 0) return t("state.uploads", { count: state.uploads });
      return t("state.files", { count: state.uploads + state.downloads });
    case "halted":
      return t(errorTexts[state.code].title);
    default:
      return t(`state.${state.type}`);
  }
}

export const transferCount = (status: StatusSnapshot) =>
  status.active.length + status.queuedCount;

/** The one sentence about what the application is doing. */
export function headline({ t }: Translator, status: StatusSnapshot): string {
  if (status.paused) return t("status.paused");
  if (status.connection === "offline") return t("error.offline.title");
  if (status.connection === "auth_required") return t("error.auth_required.title");
  const count = transferCount(status);
  if (count > 0) return t("status.syncing", { count });
  return t("status.up_to_date");
}

export function remaining({ t }: Translator, seconds: number | null): string {
  if (seconds === null) return t("time.remaining_unknown");
  if (seconds < 60) return t("time.remaining_seconds");
  if (seconds < 3600) return t("time.remaining_minutes", { count: Math.round(seconds / 60) });
  return t("time.remaining_hours", { count: Math.round(seconds / 3600) });
}

export const speed = ({ t, bytes }: Translator, rate: number) =>
  t("size.per_second", { size: bytes(rate) });

export const workspaceLabel = (status: StatusSnapshot, id: number) =>
  status.workspaces.find((w) => w.id === id)?.label ?? "";

export async function pickFolder(title: string): Promise<string | null> {
  const picked = await open({ directory: true, title });
  return typeof picked === "string" ? picked : null;
}

/** Applies the appearance of the settings and answers whether it is dark now. */
export function useAppearance(settings: Settings | null): boolean {
  const query = "(prefers-color-scheme: dark)";
  const [systemDark, setSystemDark] = useState(() => window.matchMedia(query).matches);
  useEffect(() => {
    const media = window.matchMedia(query);
    const changed = () => setSystemDark(media.matches);
    media.addEventListener("change", changed);
    return () => media.removeEventListener("change", changed);
  }, []);
  const theme = settings?.theme ?? "system";
  const dark = theme === "system" ? systemDark : theme === "dark";
  useEffect(() => {
    document.documentElement.dataset.theme = dark ? "dark" : "light";
  }, [dark]);
  return dark;
}
