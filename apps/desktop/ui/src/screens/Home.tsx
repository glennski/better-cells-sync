import { api } from "../api";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import { useI18n } from "../i18n";
import { headline, remaining, speed, transferCount, workspaceState } from "../shared";
import { Button } from "../ui";
import { NoticeCard, type NoticeActions } from "./Notices";

export function Home({
  status,
  actions,
  goActivity,
  goWorkspaces,
}: {
  status: StatusSnapshot;
  actions: NoticeActions;
  goActivity: () => void;
  goWorkspaces: () => void;
}) {
  const i18n = useI18n();
  const { t, bytes, number, time } = i18n;
  const count = transferCount(status);
  const busy = count > 0 && !status.paused && status.connection === "online";
  const all = [...status.active, ...status.queued];
  const uploads = all.filter((x) => x.direction === "up").length;
  const total = status.active.reduce((sum, x) => sum + x.bytesTotal, 0);
  const done = status.active.reduce((sum, x) => sum + x.bytesDone, 0);

  const sum = (of: (w: StatusSnapshot["workspaces"][number]) => number) =>
    status.workspaces.reduce((all, w) => all + of(w), 0);
  const onDevice = sum((w) =>
    w.mode === "mirror" ? w.sizeBytes : w.usage.pinned + w.usage.cached,
  );
  const [first, ...rest] = status.notices;

  return (
    <>
      <h1>{t("home.title")}</h1>
      <p className="muted">
        {t("home.subtitle", { count: status.workspaces.length, time: time(Date.now()) })}
      </p>
      <div className="home-cards">
        <section className="card">
          <h2 className="card-title">{headline(i18n, status)}</h2>
          {busy ? (
            <>
              <p className="muted">
                {t("home.directions", { uploads, downloads: all.length - uploads })} ·{" "}
                {speed(i18n, status.rate)}
              </p>
              <progress max={total || 1} value={done} aria-label={headline(i18n, status)} />
              <div className="row between">
                <span className="caption muted">{remaining(i18n, status.remainingSeconds)}</span>
                <Button onClick={goActivity}>{t("nav.activity")}</Button>
              </div>
            </>
          ) : (
            <p className="muted">{t(status.paused ? "status.paused_hint" : "home.idle_hint")}</p>
          )}
        </section>
        <section className={first ? "card notice" : "card notice good"}>
          <h2 className="card-title">{t("home.notices")}</h2>
          {first ? (
            <>
              <NoticeCard notice={first} status={status} actions={actions} />
              {rest.length > 0 && (
                <Button onClick={goActivity}>{t("home.more_notices", { count: rest.length })}</Button>
              )}
            </>
          ) : (
            <p className="muted">{t("home.no_notices")}</p>
          )}
        </section>
      </div>
      <div className="stats">
        {[
          [number(sum((w) => w.fileCount)), t("home.files")],
          [bytes(onDevice), t("home.on_device")],
          [bytes(sum((w) => (w.mode === "stream" ? w.usage.cached : 0))), t("home.in_cache")],
        ].map(([value, label]) => (
          <div className="card" key={label}>
            <div className="stat">{value}</div>
            <div className="caption muted">{label}</div>
          </div>
        ))}
      </div>
      <div className="row between">
        <h2 className="card-title">{t("nav.workspaces")}</h2>
        <Button onClick={goWorkspaces}>
          {t("home.manage", { count: status.workspaces.length })}
        </Button>
      </div>
      <ul className="plain-list">
        {status.workspaces.slice(0, 2).map((w) => (
          <li key={w.id}>
            <span className="grow">{w.label}</span>
            <span className="caption muted">{t(`mode.${w.mode}`)}</span>
            <Button onClick={() => void api.openInFileManager(w.id, null)}>
              {workspaceState(i18n, w)}
            </Button>
          </li>
        ))}
      </ul>
    </>
  );
}
