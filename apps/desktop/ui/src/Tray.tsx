// The popover next to the icon in the notification area.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useEffect } from "react";

import { api, useStatus } from "./api";
import type { Settings } from "./generated/Settings";
import type { Transfer } from "./generated/Transfer";
import { BrandMark } from "./icons";
import { fileName, shorten, useI18n } from "./i18n";
import { headline, remaining, speed, transferCount, workspaceLabel } from "./shared";
import { Button, IconButton, Ring } from "./ui";

const SHOWN = 3;

export function Tray({ settings, dark }: { settings: Settings; dark: boolean }) {
  const i18n = useI18n();
  const { t, bytes } = i18n;
  const status = useStatus();

  useEffect(() => {
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") void getCurrentWindow().hide();
    };
    window.addEventListener("keydown", escape);
    return () => window.removeEventListener("keydown", escape);
  }, []);

  if (!status) return null;
  const count = transferCount(status);
  const all = [...status.active, ...status.queued];
  const show = (view: string) => void api.showMainWindow(view);
  const openFiles = () => {
    const streaming = status.workspaces.some((w) => w.mode === "stream");
    const mirror = status.workspaces.find((w) => w.mode === "mirror");
    void api.openInFileManager(streaming ? null : (mirror?.id ?? null), null);
  };

  const row = (x: Transfer) => {
    const queued = status.queued.some((q) => q.opId === x.opId);
    const state = queued ? "queued" : status.paused ? "paused" : "running";
    const detail = queued
      ? `${t(`direction.${x.direction}`)} · ${t("activity.waiting")}`
      : `${t(status.paused ? "state.paused" : `direction.${x.direction}`)} · ${t("activity.progress", {
          done: bytes(x.bytesDone),
          total: bytes(x.bytesTotal),
        })}`;
    return (
      <li key={x.opId}>
        <Ring state={state} share={x.bytesTotal > 0 ? x.bytesDone / x.bytesTotal : null} />
        <span className="grow">
          <span title={x.path}>{shorten(fileName(x.path), 32)}</span>
          <span className="caption muted">{workspaceLabel(status, x.workspaceId)}</span>
          <span className="caption action-text">{detail}</span>
        </span>
      </li>
    );
  };

  return (
    <div className="tray">
      <div className="row between">
        <div className="brand">
          <BrandMark />
          <span>{t("app.name")}</span>
        </div>
        <div className="row">
          <IconButton
            icon={dark ? "light_mode" : "dark_mode"}
            label={t(dark ? "header.light" : "header.dark")}
            onClick={() => void api.saveSettings({ ...settings, theme: dark ? "light" : "dark" })}
          />
          <IconButton icon="settings" label={t("nav.settings")} onClick={() => show("settings")} />
        </div>
      </div>
      <div>
        <h1>{status.account ? headline(i18n, status) : t("tray.signed_out")}</h1>
        <p className="caption muted" role="status">
          {status.paused
            ? t("status.paused_hint")
            : count > 0 && status.connection === "online"
              ? `${speed(i18n, status.rate)} · ${remaining(i18n, status.remainingSeconds)}`
              : status.notices.length > 0
                ? t("tray.problems", { count: status.notices.length })
                : t("home.idle_hint")}
        </p>
      </div>
      {status.account && (
        <div className="row">
          <Button kind="primary" onClick={openFiles}>
            {t("nav.open_files")}
          </Button>
          <Button
            kind="secondary"
            icon={status.paused ? "play_arrow" : "pause"}
            onClick={() => void (status.paused ? api.resume(null) : api.pause(null))}
          >
            {t(status.paused ? "header.resume" : "header.pause")}
          </Button>
        </div>
      )}
      <ul className="tray-list">
        {all.slice(0, SHOWN).map(row)}
        {count > SHOWN && <li className="caption muted">{t("tray.more", { count: count - SHOWN })}</li>}
      </ul>
      <div className="row tray-footer">
        <Button kind="secondary" icon="open_in_new" onClick={() => show("home")}>
          {t("tray.open")}
        </Button>
        <Button onClick={() => show("activity")}>{t("nav.activity")}</Button>
      </div>
    </div>
  );
}
