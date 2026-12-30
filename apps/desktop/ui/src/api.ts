// The only place that talks to Rust. Types are generated from the Rust side.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useEffect, useState } from "react";

import type { AddFailure } from "./generated/AddFailure";
import type { AvailableWorkspace } from "./generated/AvailableWorkspace";
import type { Choice } from "./generated/Choice";
import type { ErrorCode } from "./generated/ErrorCode";
import type { Mode } from "./generated/Mode";
import type { PendingFile } from "./generated/PendingFile";
import type { SearchHit } from "./generated/SearchHit";
import type { Settings } from "./generated/Settings";
import type { StatusSnapshot } from "./generated/StatusSnapshot";
import type { TargetCheck } from "./generated/TargetCheck";
import type { TrayLabels } from "./generated/TrayLabels";
import type { UiError } from "./generated/UiError";
import type { UpdateState } from "./generated/UpdateState";

export const api = {
  connectServer: (url: string, trustedFingerprint: string | null, doneText: string) =>
    invoke<void>("connect_server", { url, trustedFingerprint, doneText }),
  reauthenticate: (doneText: string) => invoke<void>("reauthenticate", { doneText }),
  cancelSignIn: () => invoke<void>("cancel_sign_in"),
  reopenSignIn: () => invoke<void>("reopen_sign_in"),
  signOut: (saveCopiesTo: string | null) => invoke<void>("sign_out", { saveCopiesTo }),
  listRemoteWorkspaces: () => invoke<AvailableWorkspace[]>("list_remote_workspaces"),
  addWorkspaces: (ids: string[]) => invoke<AddFailure[]>("add_workspaces", { ids }),
  checkMirrorTarget: (id: number, path: string) =>
    invoke<TargetCheck>("check_mirror_target", { id, path }),
  availableSpace: (path: string) => invoke<number>("available_space", { path }),
  setWorkspaceMode: (id: number, mode: Mode, path: string | null) =>
    invoke<void>("set_workspace_mode", { id, mode, path }),
  pause: (workspace: number | null) => invoke<void>("pause", { workspace }),
  resume: (workspace: number | null) => invoke<void>("resume", { workspace }),
  pendingChanges: (id: number) => invoke<PendingFile[]>("pending_changes", { id }),
  stopWorkspace: (id: number, saveCopiesTo: string | null) =>
    invoke<void>("stop_workspace", { id, saveCopiesTo }),
  openInFileManager: (workspace: number | null, path: string | null) =>
    invoke<void>("open_in_file_manager", { workspace, path }),
  openFile: (workspace: number, path: string) => invoke<void>("open_file", { workspace, path }),
  openWeb: () => invoke<void>("open_web"),
  search: (text: string, workspace: number | null) =>
    invoke<SearchHit[]>("search", { text, workspace }),
  searchLocal: (text: string, workspace: number | null) =>
    invoke<SearchHit[]>("search_local", { text, workspace }),
  retryOperation: (opId: number) => invoke<void>("retry_operation", { opId }),
  resolveConflict: (id: number, choice: Choice, seen: number) =>
    invoke<void>("resolve_conflict", { id, choice, seen }),
  conflictCopyName: (name: string) => invoke<string>("conflict_copy_name", { name }),
  getSettings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke<void>("save_settings", { settings }),
  moveStreamRoot: (path: string) => invoke<void>("move_stream_root", { path }),
  getStatus: () => invoke<StatusSnapshot>("get_status"),
  setTrayLabels: (labels: TrayLabels) => invoke<void>("set_tray_labels", { labels }),
  showMainWindow: (view: string) => invoke<void>("show_main_window", { view }),
  openLogFolder: () => invoke<void>("open_log_folder"),
  appVersion: () => invoke<string>("app_version"),
  getUpdateState: () => invoke<UpdateState>("get_update_state"),
  checkForUpdates: () => invoke<void>("check_for_updates"),
};

export interface Failure {
  code: ErrorCode;
  params: Record<string, string>;
}

/** Whatever a command threw, as a code the UI has a text for. */
export function failure(error: unknown): Failure {
  if (typeof error === "object" && error !== null && "code" in error) {
    const { code, params } = error as UiError;
    return { code, params: params ?? {} };
  }
  console.error(error);
  return { code: "internal", params: {} };
}

/** A value that Rust answers once and then announces with an event. */
function useLive<T>(event: string, load: () => Promise<T>): T | null {
  const [value, set] = useState<T | null>(null);
  useEffect(() => {
    let live = true;
    let announced = false;
    const stop = listen<T>(event, (e) => {
      announced = true;
      set(e.payload);
    });
    // Only after listening, so that nothing falls between the two.
    void stop.then(load).then((loaded) => {
      if (live && !announced) set(loaded);
    });
    return () => {
      live = false;
      void stop.then((unlisten) => unlisten());
    };
  }, [event, load]);
  return value;
}

/** The only source of server and transfer data in the UI. */
export const useStatus = () => useLive<StatusSnapshot>("status", api.getStatus);
export const useSettings = () => useLive<Settings>("settings", api.getSettings);
export const useUpdate = () => useLive<UpdateState>("update", api.getUpdateState);
