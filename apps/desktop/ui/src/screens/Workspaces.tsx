// Adding, configuring and removing workspaces.
import { useEffect, useState } from "react";

import { api, failure } from "../api";
import { errorTexts } from "../errors";
import type { AvailableWorkspace } from "../generated/AvailableWorkspace";
import type { ErrorCode } from "../generated/ErrorCode";
import type { Mode } from "../generated/Mode";
import type { PendingFile } from "../generated/PendingFile";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import type { TargetCheck } from "../generated/TargetCheck";
import type { WorkspaceInfo } from "../generated/WorkspaceInfo";
import { Icon } from "../icons";
import { useI18n } from "../i18n";
import { pickFolder, workspaceState } from "../shared";
import { Button, Choice, Dialog, Menu, SettingRow, useSnackbar } from "../ui";

function useErrorText() {
  const { t } = useI18n();
  return (code: ErrorCode) => t(errorTexts[code].text);
}

export function AddDialog({ onClose }: { onClose: () => void }) {
  const { t, bytes } = useI18n();
  const errorText = useErrorText();
  const snackbar = useSnackbar();
  const [list, setList] = useState<AvailableWorkspace[] | null>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [failed, setFailed] = useState<Record<string, ErrorCode>>({});

  useEffect(() => {
    api.listRemoteWorkspaces().then(setList, (e) => setError(errorText(failure(e).code)));
    // Loaded once when the dialog opens.
  }, []);

  const add = async () => {
    setBusy(true);
    setError(null);
    try {
      const failures = await api.addWorkspaces(selected);
      const added = selected.length - failures.length;
      if (added > 0) snackbar(t("add.done", { count: added }));
      if (failures.length === 0) return onClose();
      setFailed(Object.fromEntries(failures.map((f) => [f.id, f.code])));
      setSelected(failures.map((f) => f.id));
    } catch (e) {
      setError(errorText(failure(e).code));
    }
    setBusy(false);
  };

  const size = (w: AvailableWorkspace) =>
    [
      w.bytes === null ? null : bytes(w.bytes),
      w.files === null ? null : t("add.files", { count: w.files }),
      w.readonly ? t("add.readonly") : null,
      w.added ? t("add.added") : null,
    ]
      .filter(Boolean)
      .join(" · ");

  return (
    <Dialog
      title={t("workspaces.add")}
      busy={busy}
      onClose={onClose}
      actions={
        <>
          <Button disabled={busy} onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button kind="primary" disabled={busy || selected.length === 0} onClick={() => void add()}>
            {t("add.confirm")}
          </Button>
        </>
      }
    >
      {list === null && !error && <p role="status">{t("common.loading")}</p>}
      {list?.length === 0 && <p>{t("add.none")}</p>}
      {list?.map((w) => (
        <div key={w.id}>
          <Choice
            role="checkbox"
            selected={w.added || selected.includes(w.id)}
            disabled={w.added || busy}
            label={w.label}
            detail={size(w)}
            onSelect={() =>
              setSelected((s) => (s.includes(w.id) ? s.filter((x) => x !== w.id) : [...s, w.id]))
            }
          />
          {failed[w.id] && <p className="error-text">{errorText(failed[w.id])}</p>}
        </div>
      ))}
      {!!list?.length && <p className="caption muted">{t("add.note")}</p>}
      {error && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}
    </Dialog>
  );
}

function StopDialog({ workspace, onClose }: { workspace: WorkspaceInfo; onClose: () => void }) {
  const { t, bytes } = useI18n();
  const errorText = useErrorText();
  const snackbar = useSnackbar();
  const [save, setSave] = useState(workspace.mode === "stream");
  const [pending, setPending] = useState<PendingFile[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const stop = async (copies: boolean) => {
    const folder = copies ? await pickFolder(t("stop.pick")) : null;
    if (copies && !folder) return;
    setBusy(true);
    setError(null);
    try {
      await api.stopWorkspace(workspace.id, folder);
      snackbar(t("stop.done", { name: workspace.label }));
      onClose();
    } catch (e) {
      const code = failure(e).code;
      if (code === "pending_changes") {
        setPending(await api.pendingChanges(workspace.id).catch(() => []));
      } else {
        setError(errorText(code));
      }
      setBusy(false);
    }
  };

  if (pending) {
    return (
      <Dialog
        key="pending"
        title={t("pending.title", { count: pending.length })}
        subtitle={t("pending.subtitle")}
        busy={busy}
        onClose={onClose}
        actions={
          <>
            <Button data-autofocus disabled={busy} onClick={() => setPending(null)}>
              {t("common.back")}
            </Button>
            <Button kind="primary" disabled={busy} onClick={() => void stop(true)}>
              {t("pending.save")}
            </Button>
          </>
        }
      >
        <ul className="plain-list">
          {pending.slice(0, 20).map((f) => (
            <li key={f.path}>
              {f.path} · {bytes(f.size)}
            </li>
          ))}
        </ul>
        <p className="muted">{t("pending.text")}</p>
        {error && <p className="error-text">{error}</p>}
      </Dialog>
    );
  }
  return (
    <Dialog
      key="stop"
      title={t("stop.title")}
      subtitle={workspace.label}
      busy={busy}
      onClose={onClose}
      actions={
        <>
          <Button data-autofocus disabled={busy} onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button kind="primary" disabled={busy} onClick={() => void stop(save)}>
            {t("stop.confirm")}
          </Button>
        </>
      }
    >
      <p>{t("stop.text")}</p>
      <p>{t(workspace.mode === "mirror" ? "stop.mirror" : "stop.stream")}</p>
      {workspace.mode === "stream" && (
        <Choice
          role="checkbox"
          selected={save}
          disabled={busy}
          label={t("stop.save")}
          detail={t("stop.save_detail")}
          onSelect={() => setSave(!save)}
        />
      )}
      {error && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}
    </Dialog>
  );
}

export function Workspaces({
  status,
  configure,
  add,
}: {
  status: StatusSnapshot;
  configure: (id: number) => void;
  add: () => void;
}) {
  const i18n = useI18n();
  const { t } = i18n;
  const snackbar = useSnackbar();
  const [stopping, setStopping] = useState<WorkspaceInfo | null>(null);

  return (
    <>
      <h1>{t("nav.workspaces")}</h1>
      <p className="muted">{t("workspaces.count", { count: status.workspaces.length })}</p>
      <div className="row end">
        <Button kind="primary" onClick={add}>
          {t("workspaces.add")}
        </Button>
      </div>
      {status.workspaces.length === 0 && (
        <div className="card empty">
          <h2 className="card-title">{t("workspaces.empty_title")}</h2>
          <p className="muted">{t("workspaces.empty_text")}</p>
        </div>
      )}
      <ul className="rows">
        {status.workspaces.map((w) => (
          <li key={w.id} className="card">
            <span className="grow">
              <span>{w.label}</span>
              <span className="caption muted" title={w.localPath}>
                {w.localPath}
              </span>
              {w.readonly && <span className="caption muted">{t("add.readonly")}</span>}
            </span>
            <span className="caption muted">{t(`mode.${w.mode}`)}</span>
            <span className="caption">{workspaceState(i18n, w)}</span>
            <Button onClick={() => configure(w.id)}>{t("workspaces.configure")}</Button>
            <Menu
              label={t("workspaces.menu", { name: w.label })}
              trigger={<Icon name="more_vert" />}
            >
              {(close) => (
                <>
                  <Button
                    onClick={() => {
                      close();
                      void api.openInFileManager(w.id, null);
                    }}
                  >
                    {t("workspaces.open")}
                  </Button>
                  <Button
                    onClick={() => {
                      close();
                      void (w.paused ? api.resume(w.id) : api.pause(w.id)).then(() =>
                        snackbar(t(w.paused ? "snack.resumed" : "snack.paused")),
                      );
                    }}
                  >
                    {t(w.paused ? "workspaces.resume" : "workspaces.pause")}
                  </Button>
                  <Button
                    onClick={() => {
                      close();
                      setStopping(w);
                    }}
                  >
                    {t("workspaces.stop")}
                  </Button>
                </>
              )}
            </Menu>
          </li>
        ))}
      </ul>
      {stopping && <StopDialog workspace={stopping} onClose={() => setStopping(null)} />}
    </>
  );
}

export function WorkspaceConfig({
  workspace,
  onClose,
  goStorage,
}: {
  workspace: WorkspaceInfo;
  onClose: () => void;
  goStorage: () => void;
}) {
  const { t, bytes } = useI18n();
  const errorText = useErrorText();
  const snackbar = useSnackbar();
  const [mode, setMode] = useState<Mode>(workspace.mode);
  const [folder, setFolder] = useState<string | null>(null);
  const [check, setCheck] = useState<TargetCheck | null>(null);
  const [space, setSpace] = useState<number | null>(null);
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const changed = mode !== workspace.mode;
  const ready = changed && (mode === "stream" || (folder !== null && check !== "invalid"));

  const choose = async () => {
    const picked = await pickFolder(t("config.pick"));
    if (!picked) return;
    setFolder(picked);
    setError(null);
    try {
      setCheck(await api.checkMirrorTarget(workspace.id, picked));
      setSpace(await api.availableSpace(picked));
    } catch (e) {
      setCheck("invalid");
      setError(errorText(failure(e).code));
    }
  };

  const apply = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.setWorkspaceMode(workspace.id, mode, mode === "mirror" ? folder : null);
      snackbar(t("config.done", { name: workspace.label }));
      onClose();
    } catch (e) {
      setError(errorText(failure(e).code));
      setBusy(false);
    }
  };

  const card = (value: Mode) => (
    <button
      type="button"
      role="radio"
      aria-checked={mode === value}
      className={mode === value ? "card mode selected" : "card mode"}
      onClick={() => setMode(value)}
    >
      <strong>
        {mode === value && <Icon name="check" />}
        {t(`config.${value}_title`)}
      </strong>
      <span className="caption muted">{t(`config.${value}_text`)}</span>
    </button>
  );

  return (
    <>
      <h1>{workspace.label}</h1>
      <div className="modes" role="radiogroup" aria-label={t("config.mode")}>
        {card("stream")}
        {card("mirror")}
      </div>

      {mode === "stream" ? (
        <>
          {workspace.mode === "stream" && (
            <SettingRow label={t("config.access")} value={workspace.localPath} />
          )}
          <h2 className="card-title">{t("config.availability")}</h2>
          <p className="muted">{t("config.availability_text")}</p>
          {workspace.mode === "mirror" && <p className="muted">{t("config.mirror_stays")}</p>}
          <Button onClick={goStorage}>{t("config.storage")}</Button>
        </>
      ) : (
        <>
          <SettingRow
            label={t("config.folder")}
            value={workspace.mode === "mirror" ? workspace.localPath : (folder ?? t("config.none"))}
            action={
              workspace.mode === "mirror" ? undefined : (
                <Button kind="secondary" aria-label={t("config.pick")} onClick={() => void choose()}>
                  {t("config.choose")}
                </Button>
              )
            }
          />
          <h2 className="card-title">{t("config.copy_title")}</h2>
          <p className="muted">{t("config.copy_text")}</p>
          {space !== null && (
            <p className={space > workspace.sizeBytes ? "success-text" : "error-text"}>
              {t("config.space", { needed: bytes(workspace.sizeBytes), free: bytes(space) })}
            </p>
          )}
          {check === "not_empty" && <p className="warning-text">{t("config.not_empty")}</p>}
          {check === "invalid" && <p className="error-text">{t("error.invalid_target.text")}</p>}
        </>
      )}
      {error && !confirm && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}

      <div className="footer">
        <Button onClick={onClose}>{t("common.cancel")}</Button>
        <Button kind="primary" disabled={!ready} onClick={() => setConfirm(true)}>
          {t("config.review")}
        </Button>
      </div>

      {confirm && (
        <Dialog
          title={t(mode === "mirror" ? "config.confirm_mirror" : "config.confirm_stream", {
            name: workspace.label,
          })}
          subtitle={
            mode === "mirror"
              ? t("config.confirm_mirror_text", {
                  size: bytes(workspace.sizeBytes),
                  path: folder ?? "",
                })
              : t("config.mirror_stays")
          }
          busy={busy}
          onClose={() => setConfirm(false)}
          actions={
            <>
              <Button data-autofocus disabled={busy} onClick={() => setConfirm(false)}>
                {t("common.back")}
              </Button>
              <Button kind="primary" disabled={busy} onClick={() => void apply()}>
                {t(mode === "mirror" ? "config.start_mirror" : "config.start_stream")}
              </Button>
            </>
          }
        >
          <p>{t("config.confirm_text")}</p>
          {error && (
            <p className="error-text" role="alert">
              {error}
            </p>
          )}
        </Dialog>
      )}
    </>
  );
}
