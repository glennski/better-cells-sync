// Problems and decisions: banners, conflicts and the expired session.
import { useEffect, useState } from "react";

import { api, failure } from "../api";
import { BLOCKING, errorTexts } from "../errors";
import type { ConflictInfo } from "../generated/ConflictInfo";
import type { Choice as Resolution } from "../generated/Choice";
import type { Notice } from "../generated/Notice";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import { Icon } from "../icons";
import { fileName, useI18n } from "../i18n";
import { workspaceLabel } from "../shared";
import { Button, Dialog } from "../ui";

export interface NoticeActions {
  signIn: () => void;
  resolve: (conflict: number) => void;
  goWorkspaces: () => void;
  goStorage: () => void;
}

export function NoticeCard({
  notice,
  status,
  actions,
}: {
  notice: Notice;
  status: StatusSnapshot;
  actions: NoticeActions;
}) {
  const i18n = useI18n();
  const { t } = i18n;
  const text = errorTexts[notice.code];
  const where = notice.workspaceId === null ? "" : workspaceLabel(status, notice.workspaceId);
  const conflict = status.conflicts.find(
    (c) => notice.workspaceId === null || c.workspaceId === notice.workspaceId,
  );
  const action = {
    sign_in: { label: t("notice.sign_in"), run: actions.signIn },
    retry:
      notice.opId === null
        ? null
        : { label: t("common.retry"), run: () => void api.retryOperation(notice.opId!) },
    conflict: conflict
      ? { label: t("notice.decide"), run: () => actions.resolve(conflict.id) }
      : null,
    workspaces: { label: t("nav.workspaces"), run: actions.goWorkspaces },
    storage: { label: t("notice.storage"), run: actions.goStorage },
  };
  const button = text.action ? action[text.action] : null;
  return (
    <div className="banner" role="status">
      <Icon name={notice.code === "auth_required" ? "lock" : "warning"} />
      <div className="grow">
        <strong>{t(text.title)}</strong>
        <p className="caption">
          {where && `${where} · `}
          {t(text.text)}
        </p>
        {notice.names.length > 0 && (
          <p className="caption muted">
            {t("notice.names", {
              names: notice.names.map(fileName).join(", "),
              more: Math.max(0, notice.count - notice.names.length),
            })}
          </p>
        )}
      </div>
      {button && (
        <Button kind="secondary" onClick={button.run}>
          {button.label}
        </Button>
      )}
    </div>
  );
}

/** What blocks something is shown on every view. */
export function Banners({ status, actions }: { status: StatusSnapshot; actions: NoticeActions }) {
  return status.notices
    .filter((n) => BLOCKING.includes(n.code))
    .map((n) => (
      <NoticeCard key={`${n.code}:${n.workspaceId}`} notice={n} status={status} actions={actions} />
    ));
}

export function ConflictDialog({
  conflict,
  status,
  onClose,
}: {
  conflict: ConflictInfo;
  status: StatusSnapshot;
  onClose: () => void;
}) {
  const { t, bytes, time } = useI18n();
  const name = fileName(conflict.path);
  const [copy, setCopy] = useState("");
  const [confirm, setConfirm] = useState<Resolution | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    void api.conflictCopyName(name).then(setCopy);
  }, [name]);

  const resolve = async (choice: Resolution) => {
    setBusy(true);
    setError(null);
    try {
      await api.resolveConflict(conflict.id, choice, conflict.detectedAt);
      onClose();
    } catch (failed) {
      setError(t(errorTexts[failure(failed).code].text));
      setConfirm(null);
      setBusy(false);
    }
  };

  // A file against a folder can only be kept twice.
  const files = conflict.localSize !== null && conflict.remoteSize !== null;
  const version = (label: string, mtime: number, size: number | null) => (
    <div className="card">
      <div className="caption muted">{label}</div>
      <div>
        {time(mtime)}
        {size !== null && ` · ${bytes(size)}`}
      </div>
    </div>
  );

  if (confirm) {
    return (
      <Dialog
        key="confirm"
        title={t("conflict.replace_title")}
        subtitle={t(confirm === "use_local" ? "conflict.replace_server" : "conflict.replace_local")}
        busy={busy}
        onClose={() => setConfirm(null)}
        actions={
          <>
            <Button data-autofocus disabled={busy} onClick={() => setConfirm(null)}>
              {t("common.cancel")}
            </Button>
            <Button kind="primary" disabled={busy} onClick={() => void resolve(confirm)}>
              {t("conflict.use_chosen")}
            </Button>
          </>
        }
      >
        <p>{t("conflict.replace_text")}</p>
      </Dialog>
    );
  }
  return (
    <Dialog
      key="choose"
      title={t("conflict.title", { name })}
      subtitle={`${workspaceLabel(status, conflict.workspaceId)} · ${t("conflict.both_changed")}`}
      busy={busy}
      onClose={onClose}
      actions={
        <>
          <Button disabled={busy} onClick={onClose}>
            {t("common.later")}
          </Button>
          <Button
            kind="primary"
            data-autofocus
            disabled={busy}
            onClick={() => void resolve("keep_both")}
          >
            {t("conflict.keep_both")}
          </Button>
        </>
      }
    >
      {version(t("conflict.local"), conflict.localMtime, conflict.localSize)}
      {version(t("conflict.remote"), conflict.remoteMtime, conflict.remoteSize)}
      <h3>{t("conflict.proposal")}</h3>
      <p className="muted">{t("conflict.proposal_text", { name: copy })}</p>
      {files && (
        <div className="row">
          <Button disabled={busy} onClick={() => setConfirm("use_local")}>
            {t("conflict.use_local")}
          </Button>
          <Button disabled={busy} onClick={() => setConfirm("use_remote")}>
            {t("conflict.use_remote")}
          </Button>
        </div>
      )}
      {error && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}
    </Dialog>
  );
}
