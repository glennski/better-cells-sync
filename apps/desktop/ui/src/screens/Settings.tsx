// All shared settings. Changes form one draft over the three tabs.
import { useEffect, useState, type MutableRefObject, type ReactNode } from "react";

import { api, failure, useUpdate } from "../api";
import { errorTexts } from "../errors";
import type { Settings as Values } from "../generated/Settings";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import { Icon } from "../icons";
import { useI18n } from "../i18n";
import { pickFolder } from "../shared";
import { Button, Choice, Dialog, SettingRow, TextField, useSnackbar } from "../ui";

export type Tab = "storage" | "bandwidth" | "general";
const MB = 1024 * 1024;

/** A dialog with a few choices; nothing changes until "Apply". */
function Choices<T>({
  title,
  value,
  options,
  onApply,
  onClose,
}: {
  title: string;
  value: T;
  options: [T, string][];
  onApply: (value: T) => void;
  onClose: () => void;
}) {
  const { t } = useI18n();
  const [chosen, setChosen] = useState(value);
  return (
    <Dialog
      title={title}
      onClose={onClose}
      actions={
        <>
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button kind="primary" onClick={() => onApply(chosen)}>
            {t("common.apply")}
          </Button>
        </>
      }
    >
      {options.map(([option, label]) => (
        <Choice
          key={String(option)}
          selected={option === chosen}
          label={label}
          onSelect={() => setChosen(option)}
        />
      ))}
    </Dialog>
  );
}

function LimitDialog({
  title,
  value,
  onApply,
  onClose,
}: {
  title: string;
  value: number;
  onApply: (bytesPerSecond: number) => void;
  onClose: () => void;
}) {
  const { t, lang } = useI18n();
  const [limited, setLimited] = useState(value > 0);
  const [text, setText] = useState(
    value > 0 ? new Intl.NumberFormat(lang, { useGrouping: false }).format(value / MB) : "10",
  );
  // The decimal separator of the chosen language.
  const amount = Number(lang === "de" ? text.replace(",", ".") : text);
  const valid = !limited || (amount >= 0.1 && amount <= 10000);
  return (
    <Dialog
      title={title}
      onClose={onClose}
      actions={
        <>
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button
            kind="primary"
            disabled={!valid}
            onClick={() => onApply(limited ? Math.round(amount * MB) : 0)}
          >
            {t("common.apply")}
          </Button>
        </>
      }
    >
      <Choice selected={!limited} label={t("bandwidth.unlimited")} onSelect={() => setLimited(false)} />
      <Choice selected={limited} label={t("bandwidth.limited")} onSelect={() => setLimited(true)} />
      {limited && (
        <TextField
          label={t("bandwidth.field")}
          value={text}
          onChange={setText}
          inputMode="decimal"
          error={valid ? null : t("bandwidth.range")}
        />
      )}
    </Dialog>
  );
}

function MoveDialog({ onClose }: { onClose: () => void }) {
  const { t } = useI18n();
  const snackbar = useSnackbar();
  const [folder, setFolder] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const move = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.moveStreamRoot(folder!);
      snackbar(t("move.done"));
      onClose();
    } catch (e) {
      setError(t(errorTexts[failure(e).code].text));
      setBusy(false);
    }
  };
  return (
    <Dialog
      title={t("move.title")}
      busy={busy}
      onClose={onClose}
      actions={
        <>
          <Button data-autofocus disabled={busy} onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button kind="primary" disabled={busy || !folder} onClick={() => void move()}>
            {t("move.confirm")}
          </Button>
        </>
      }
    >
      <p>{t("move.text")}</p>
      <SettingRow
        label={t("move.target")}
        value={folder ?? t("config.none")}
        action={
          <Button
            kind="secondary"
            disabled={busy}
            onClick={() => void pickFolder(t("move.title")).then((f) => f && setFolder(f))}
          >
            {t("config.choose")}
          </Button>
        }
      />
      {error && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}
    </Dialog>
  );
}

function About() {
  const { t } = useI18n();
  const update = useUpdate();
  const [version, setVersion] = useState("");
  const [licenses, setLicenses] = useState(false);
  useEffect(() => {
    void api.appVersion().then(setVersion);
  }, []);
  const state =
    update && update.type !== "idle"
      ? t(`update.${update.type}`, { version: "version" in update ? update.version : "" })
      : undefined;
  return (
    <>
      <SettingRow
        label={t("about.version")}
        value={version}
        hint={state}
        action={
          <Button kind="secondary" onClick={() => void api.checkForUpdates()}>
            {t("about.check")}
          </Button>
        }
      />
      <div className="row">
        <Button onClick={() => void api.openLogFolder()}>{t("about.logs")}</Button>
        <Button onClick={() => setLicenses(true)}>{t("about.licenses")}</Button>
      </div>
      {licenses && (
        <Dialog
          title={t("about.licenses")}
          onClose={() => setLicenses(false)}
          actions={<Button onClick={() => setLicenses(false)}>{t("common.close")}</Button>}
        >
          <p>{t("about.license_app")}</p>
          <p>{t("about.license_icons")}</p>
        </Dialog>
      )}
    </>
  );
}

export function Settings({
  saved,
  status,
  tab,
  setTab,
  dirty,
}: {
  saved: Values;
  status: StatusSnapshot;
  tab: Tab;
  setTab: (tab: Tab) => void;
  /** Tells the frame whether leaving would lose changes. */
  dirty: MutableRefObject<boolean>;
}) {
  const { t, bytes } = useI18n();
  const snackbar = useSnackbar();
  const [draft, setDraft] = useState(saved);
  const [dialog, setDialog] = useState<keyof Values | "move" | null>(null);
  const [error, setError] = useState(false);
  // The theme button in the header and a move save at once; take over what is not edited here.
  useEffect(() => setDraft(saved), [saved]);

  const changed = JSON.stringify(draft) !== JSON.stringify(saved);
  dirty.current = changed;
  useEffect(() => () => void (dirty.current = false), [dirty]);

  const change = (part: Partial<Values>) => {
    setDraft({ ...draft, ...part });
    setDialog(null);
  };
  const save = async () => {
    setError(false);
    try {
      await api.saveSettings(draft);
      snackbar(t("snack.saved"));
    } catch {
      setError(true);
    }
  };

  const changeButton = (label: string, open: keyof Values | "move"): ReactNode => (
    <Button kind="secondary" aria-label={label} onClick={() => setDialog(open)}>
      {t("common.change")}
    </Button>
  );
  const onOff = (value: boolean) => t(value ? "common.on" : "common.off");
  const limit = (value: number) =>
    value === 0 ? t("bandwidth.unlimited") : t("size.per_second", { size: bytes(value) });
  const language = {
    system: t("language.system"),
    de: "Deutsch",
    en: "English",
  };
  const usage = (of: "cached" | "pinned") =>
    bytes(status.workspaces.reduce((sum, w) => sum + (w.mode === "stream" ? w.usage[of] : 0), 0));

  return (
    <>
      <h1>{t("nav.settings")}</h1>
      <div className="tabs" role="tablist">
        {(["storage", "bandwidth", "general"] as const).map((value) => (
          <button
            key={value}
            type="button"
            role="tab"
            aria-selected={tab === value}
            onClick={() => setTab(value)}
          >
            {t(`settings.${value}`)}
          </button>
        ))}
      </div>

      {tab === "storage" && (
        <>
          <SettingRow
            label={t("storage.location")}
            value={saved.streamRoot}
            action={changeButton(t("move.title"), "move")}
          />
          <SettingRow label={t("storage.cache")} value={t("storage.managed")} />
          <SettingRow
            label={t("storage.used")}
            value={t("storage.usage", { cached: usage("cached"), pinned: usage("pinned") })}
            hint={t("storage.usage_hint")}
          />
          <p className="caption muted">{t("storage.mirror_hint")}</p>
        </>
      )}
      {tab === "bandwidth" && (
        <>
          <SettingRow
            label={t("bandwidth.download")}
            value={limit(draft.downloadLimit)}
            action={changeButton(t("bandwidth.change_download"), "downloadLimit")}
          />
          <SettingRow
            label={t("bandwidth.upload")}
            value={limit(draft.uploadLimit)}
            action={changeButton(t("bandwidth.change_upload"), "uploadLimit")}
          />
          <div className="card">{t("bandwidth.unit")}</div>
        </>
      )}
      {tab === "general" && (
        <>
          <SettingRow
            label={t("general.autostart")}
            value={onOff(draft.autostart)}
            action={changeButton(t("general.autostart"), "autostart")}
          />
          <SettingRow
            label={t("general.notify")}
            value={onOff(draft.notify)}
            action={changeButton(t("general.notify"), "notify")}
          />
          <SettingRow
            label={t("general.language")}
            value={language[draft.language as keyof typeof language]}
            action={changeButton(t("general.language"), "language")}
          />
          <h2 className="card-title">{t("general.appearance")}</h2>
          <div className="row" role="radiogroup" aria-label={t("general.appearance")}>
            {(["system", "light", "dark"] as const).map((theme) => (
              <button
                key={theme}
                type="button"
                role="radio"
                aria-checked={draft.theme === theme}
                className="button secondary"
                onClick={() => change({ theme })}
              >
                {draft.theme === theme && <Icon name="check" />}
                {t(`theme.${theme}`)}
              </button>
            ))}
          </div>
          <About />
        </>
      )}

      {error && (
        <div className="row">
          <p className="error-text" role="alert">
            {t("settings.failed")}
          </p>
          <Button onClick={() => void save()}>{t("common.retry")}</Button>
        </div>
      )}
      <div className="footer">
        <Button disabled={!changed} onClick={() => setDraft(saved)}>
          {t("common.cancel")}
        </Button>
        <Button kind="primary" disabled={!changed} onClick={() => void save()}>
          {t("common.save")}
        </Button>
      </div>

      {(dialog === "autostart" || dialog === "notify") && (
        <Choices
          title={t(`general.${dialog}`)}
          value={draft[dialog]}
          options={[
            [true, t("common.on")],
            [false, t("common.off")],
          ]}
          onApply={(value) => change({ [dialog]: value })}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog === "language" && (
        <Choices
          title={t("general.language")}
          value={draft.language}
          options={Object.entries(language)}
          onApply={(value) => change({ language: value })}
          onClose={() => setDialog(null)}
        />
      )}
      {(dialog === "downloadLimit" || dialog === "uploadLimit") && (
        <LimitDialog
          title={t(dialog === "downloadLimit" ? "bandwidth.download" : "bandwidth.upload")}
          value={draft[dialog]}
          onApply={(value) => change({ [dialog]: value })}
          onClose={() => setDialog(null)}
        />
      )}
      {dialog === "move" && <MoveDialog onClose={() => setDialog(null)} />}
    </>
  );
}
