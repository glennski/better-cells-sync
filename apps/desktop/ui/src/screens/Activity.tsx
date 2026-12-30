import { useState } from "react";

import { api } from "../api";
import { BLOCKING, errorTexts } from "../errors";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import type { Transfer } from "../generated/Transfer";
import { fileName, shorten, useI18n } from "../i18n";
import { speed, transferCount, workspaceLabel } from "../shared";
import { Button } from "../ui";
import { NoticeCard, type NoticeActions } from "./Notices";

type Kind = "all" | "up" | "down" | "problems";
const PAGE = 200;
const UPWARDS = ["upload", "create_remote_folder", "rename_remote", "delete_remote"];

export function Activity({
  status,
  actions,
}: {
  status: StatusSnapshot;
  actions: NoticeActions;
}) {
  const i18n = useI18n();
  const { t, bytes, time } = i18n;
  const [workspace, setWorkspace] = useState<number | null>(null);
  const [kind, setKind] = useState<Kind>("all");
  const [shown, setShown] = useState(PAGE);

  const here = (id: number) => workspace === null || id === workspace;
  const wanted = (id: number, up: boolean) =>
    here(id) && (kind === "all" || kind === (up ? "up" : "down"));
  const running = status.active.filter((x) => wanted(x.workspaceId, x.direction === "up"));
  const waiting = status.queued.filter((x) => wanted(x.workspaceId, x.direction === "up"));
  const finished = status.recent.filter((f) =>
    kind === "problems"
      ? here(f.workspaceId) && f.error !== null
      : wanted(f.workspaceId, UPWARDS.includes(f.kind)),
  );
  // Blocking notices are already shown as banners above every view.
  const problems = status.notices.filter(
    (n) => !BLOCKING.includes(n.code) && (n.workspaceId === null || here(n.workspaceId)),
  );

  const row = (x: Transfer, queued: boolean) => (
    <li key={x.opId} className="card">
      <span className="grow">
        <span title={x.path}>{shorten(fileName(x.path))}</span>
        <span className="caption muted">{workspaceLabel(status, x.workspaceId)}</span>
      </span>
      <span className="caption muted">{t(`direction.${x.direction}`)}</span>
      <span className="caption muted">
        {queued
          ? t("activity.queued_size", { size: bytes(x.bytesTotal) })
          : t("activity.progress", { done: bytes(x.bytesDone), total: bytes(x.bytesTotal) })}
      </span>
      <span className="right">
        {queued || status.paused
          ? t(status.paused ? "state.paused" : "activity.waiting")
          : x.bytesTotal > 0
            ? t("activity.percent", { percent: Math.floor((x.bytesDone / x.bytesTotal) * 100) })
            : t("activity.unknown")}
      </span>
    </li>
  );

  return (
    <>
      <h1>{t("nav.activity")}</h1>
      <p className="muted">
        {t("activity.subtitle", { count: transferCount(status) })}
        {status.rate > 0 && ` · ${speed(i18n, status.rate)}`}
      </p>
      <div className="row">
        <select
          className="pill"
          aria-label={t("activity.filter_workspace")}
          value={workspace ?? ""}
          onChange={(e) => setWorkspace(e.target.value ? Number(e.target.value) : null)}
        >
          <option value="">{t("activity.all_workspaces")}</option>
          {status.workspaces.map((w) => (
            <option key={w.id} value={w.id}>
              {w.label}
            </option>
          ))}
        </select>
        <select
          className="pill"
          aria-label={t("activity.filter_kind")}
          value={kind}
          onChange={(e) => setKind(e.target.value as Kind)}
        >
          {(["all", "up", "down", "problems"] as const).map((k) => (
            <option key={k} value={k}>
              {t(`activity.kind_${k}`)}
            </option>
          ))}
        </select>
      </div>

      {(kind === "problems" || problems.length > 0) &&
        problems.map((n) => (
          <NoticeCard
            key={`${n.code}:${n.workspaceId}`}
            notice={n}
            status={status}
            actions={actions}
          />
        ))}

      {kind !== "problems" && (
        <ul className="rows">
          {running.map((x) => row(x, false))}
          {waiting.slice(0, shown).map((x) => row(x, true))}
        </ul>
      )}
      {kind !== "problems" && waiting.length > shown && (
        <Button onClick={() => setShown(shown + PAGE)}>{t("common.show_more")}</Button>
      )}

      {finished.length > 0 && (
        <>
          <h2 className="card-title">{t("activity.finished")}</h2>
          <ul className="rows">
            {finished.slice(0, shown).map((f) => (
              <li key={f.opId} className="card">
                <span className="grow">
                  <span title={f.path}>{shorten(fileName(f.path))}</span>
                  <span className="caption muted">
                    {workspaceLabel(status, f.workspaceId)} · {time(f.finishedAt)}
                  </span>
                  {f.error && (
                    <span className="caption error-text">{t(errorTexts[f.error].text)}</span>
                  )}
                </span>
                <span className="caption muted">
                  {t("activity.operation", { kind: f.kind })}
                </span>
                <span className="caption muted">{f.bytes === null ? "" : bytes(f.bytes)}</span>
                {f.error ? (
                  <Button kind="secondary" onClick={() => void api.retryOperation(f.opId)}>
                    {t("common.retry")}
                  </Button>
                ) : (
                  <span className="right">{t("activity.done")}</span>
                )}
              </li>
            ))}
          </ul>
        </>
      )}

      {running.length + waiting.length + finished.length === 0 &&
        (kind !== "problems" || problems.length === 0) && (
          <p className="muted">{t("activity.empty")}</p>
        )}
    </>
  );
}
