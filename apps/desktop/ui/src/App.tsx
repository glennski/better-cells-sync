// The main window: header, sidebar, the current view, and what has to be told to the user.
import {
  isPermissionGranted,
  requestPermission,
  sendNotification,
} from "@tauri-apps/plugin-notification";
import { listen } from "@tauri-apps/api/event";
import { useEffect, useRef, useState } from "react";

import { api, failure, useStatus } from "./api";
import { errorTexts, NOTIFY } from "./errors";
import type { ErrorCode } from "./generated/ErrorCode";
import type { Settings as SettingsValues } from "./generated/Settings";
import type { StatusSnapshot } from "./generated/StatusSnapshot";
import { BrandMark, Icon, type IconName } from "./icons";
import { useI18n, type Key } from "./i18n";
import { pickFolder } from "./shared";
import { Button, Choice, Dialog, IconButton, Menu } from "./ui";
import { Activity } from "./screens/Activity";
import { CertificateDialog, Connect, useSignIn } from "./screens/Connect";
import { Home } from "./screens/Home";
import { Banners, ConflictDialog, type NoticeActions } from "./screens/Notices";
import { Search } from "./screens/Search";
import { Settings, type Tab } from "./screens/Settings";
import { AddDialog, WorkspaceConfig, Workspaces } from "./screens/Workspaces";

type View =
  | { page: "home" | "activity" | "workspaces" | "search" }
  | { page: "workspace"; id: number }
  | { page: "settings"; tab: Tab };

const NAV: [View["page"], IconName, Key][] = [
  ["home", "home", "nav.home"],
  ["activity", "sync", "nav.activity"],
  ["workspaces", "folder", "nav.workspaces"],
  ["settings", "settings", "nav.settings"],
];

/** One system notification per new problem, while the window is not looked at. */
function useNotifications(status: StatusSnapshot, enabled: boolean) {
  const { t } = useI18n();
  const known = useRef(new Set<string>());
  useEffect(() => {
    const current = new Map<string, ErrorCode>();
    status.conflicts.forEach((c) => current.set(`conflict:${c.id}`, "conflict"));
    status.notices
      .filter((n) => n.code !== "conflict" && NOTIFY.includes(n.code))
      .forEach((n) => current.set(`${n.code}:${n.workspaceId}`, n.code));
    const fresh = [...current].filter(([key]) => !known.current.has(key));
    known.current = new Set(current.keys());
    if (!enabled || fresh.length === 0 || document.hasFocus()) return;
    void (async () => {
      const granted = (await isPermissionGranted()) || (await requestPermission()) === "granted";
      if (!granted) return;
      for (const code of new Set(fresh.map(([, code]) => code))) {
        sendNotification({ title: t(errorTexts[code].title), body: t(errorTexts[code].text) });
      }
    })();
  }, [status.conflicts, status.notices, enabled, t]);
}

function SignOutDialog({ status, onClose }: { status: StatusSnapshot; onClose: () => void }) {
  const { t } = useI18n();
  const streaming = status.workspaces.some((w) => w.mode === "stream");
  const [save, setSave] = useState(streaming);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const signOut = async () => {
    const folder = save ? await pickFolder(t("stop.pick")) : null;
    if (save && !folder) return;
    setBusy(true);
    setError(null);
    try {
      await api.signOut(folder);
      onClose();
    } catch (e) {
      setError(t(errorTexts[failure(e).code].text));
      setBusy(false);
    }
  };
  return (
    <Dialog
      title={t("signout.title")}
      busy={busy}
      onClose={onClose}
      actions={
        <>
          <Button data-autofocus disabled={busy} onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button kind="primary" disabled={busy} onClick={() => void signOut()}>
            {t("signout.confirm")}
          </Button>
        </>
      }
    >
      <p>{t("signout.text")}</p>
      {streaming && (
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

export function App({ settings, dark }: { settings: SettingsValues; dark: boolean }) {
  const { t } = useI18n();
  const status = useStatus();
  // After the first sign-in the workspace selection opens directly.
  const [first, setFirst] = useState(false);

  useEffect(() => {
    void api.setTrayLabels({
      open: t("tray.open"),
      pause: t("tray.pause"),
      resume: t("tray.resume"),
      quit: t("tray.quit"),
    });
  }, [t]);

  if (!status) return null;
  if (!status.account) return <Connect onConnected={() => setFirst(true)} />;
  return (
    <Frame
      status={status}
      settings={settings}
      dark={dark}
      addFirst={first}
      onAdded={() => setFirst(false)}
    />
  );
}

function Frame({
  status,
  settings,
  dark,
  addFirst,
  onAdded,
}: {
  status: StatusSnapshot;
  settings: SettingsValues;
  dark: boolean;
  addFirst: boolean;
  onAdded: () => void;
}) {
  const { t } = useI18n();
  const [view, setView] = useState<View>({ page: addFirst ? "workspaces" : "home" });
  const [query, setQuery] = useState("");
  const [submitted, setSubmitted] = useState(0);
  const [adding, setAdding] = useState(addFirst);
  const [signingOut, setSigningOut] = useState(false);
  const [conflict, setConflict] = useState<number | null>(null);
  const [leaving, setLeaving] = useState<View | null>(null);
  const [later, setLater] = useState(false);
  const dirty = useRef(false);
  const searchField = useRef<HTMLInputElement>(null);
  const signIn = useSignIn(() => setLater(false));
  useNotifications(status, settings.notify);

  const go = (next: View) => {
    if (dirty.current && next.page !== "settings") setLeaving(next);
    else setView(next);
  };

  // The sign-in may come from the connect screen while this window is already there.
  useEffect(() => {
    if (addFirst) {
      setAdding(true);
      setView({ page: "workspaces" });
    }
  }, [addFirst]);

  useEffect(() => {
    const keys = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && ["f", "k"].includes(event.key.toLowerCase())) {
        event.preventDefault();
        searchField.current?.focus();
      }
    };
    window.addEventListener("keydown", keys);
    return () => window.removeEventListener("keydown", keys);
  }, []);

  // The tray popover asks for a view.
  useEffect(() => {
    const stop = listen<string>("navigate", ({ payload }) => {
      if (payload === "activity") setView({ page: "activity" });
      if (payload === "settings") setView({ page: "settings", tab: "general" });
    });
    return () => void stop.then((unlisten) => unlisten());
  }, []);

  const actions: NoticeActions = {
    signIn: () => {
      setLater(false);
      void signIn.again();
    },
    resolve: setConflict,
    goWorkspaces: () => go({ page: "workspaces" }),
    goStorage: () => go({ page: "settings", tab: "storage" }),
  };

  const openFiles = () => {
    const streaming = status.workspaces.some((w) => w.mode === "stream");
    const mirror = status.workspaces.find((w) => w.mode === "mirror");
    void api.openInFileManager(streaming ? null : (mirror?.id ?? null), null);
  };

  const account = status.account!;
  const open = status.conflicts.find((c) => c.id === conflict);
  const configured =
    view.page === "workspace" ? status.workspaces.find((w) => w.id === view.id) : undefined;
  const expired =
    status.connection === "auth_required" || status.connection === "untrusted_certificate";

  return (
    <div className="app">
      <header>
        <div className="brand">
          <BrandMark />
          <span>{t("app.name")}</span>
        </div>
        <label className="search-bar">
          <Icon name="search" />
          <input
            ref={searchField}
            value={query}
            aria-label={t("search.placeholder")}
            placeholder={t("search.placeholder")}
            spellCheck={false}
            onChange={(e) => {
              setQuery(e.target.value);
              if (e.target.value) go({ page: "search" });
            }}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                setQuery("");
                e.currentTarget.blur();
              }
              if (e.key === "Enter" && query) {
                setSubmitted((n) => n + 1);
                go({ page: "search" });
              }
            }}
          />
        </label>
        <Button
          kind="secondary"
          icon={status.paused ? "play_arrow" : "pause"}
          onClick={() => void (status.paused ? api.resume(null) : api.pause(null))}
        >
          {t(status.paused ? "header.resume" : "header.pause")}
        </Button>
        <IconButton
          icon={dark ? "light_mode" : "dark_mode"}
          label={t(dark ? "header.light" : "header.dark")}
          onClick={() => void api.saveSettings({ ...settings, theme: dark ? "light" : "dark" })}
        />
        <Menu
          label={t("header.account")}
          trigger={<span className="avatar">{account.username.slice(0, 2).toUpperCase()}</span>}
        >
          {(close) => (
            <>
              <div className="menu-title">
                <strong>{account.username}</strong>
                <span className="caption muted">{account.serverUrl}</span>
              </div>
              <Button
                onClick={() => {
                  close();
                  setSigningOut(true);
                }}
              >
                {t("signout.confirm")}
              </Button>
            </>
          )}
        </Menu>
      </header>

      <nav aria-label={t("nav.label")}>
        <Button kind="primary" onClick={openFiles}>
          {t("nav.open_files")}
        </Button>
        {NAV.map(([page, icon, label]) => {
          const current = view.page === page || (page === "workspaces" && view.page === "workspace");
          return (
            <button
              key={page}
              type="button"
              className="nav-item"
              aria-current={current ? "page" : undefined}
              onClick={() =>
                go(page === "settings" ? { page, tab: "storage" } : ({ page } as View))
              }
            >
              <Icon name={icon} />
              {t(label)}
            </button>
          );
        })}
        <div className="grow" />
        <Button onClick={() => void api.openWeb()}>{t("nav.web")}</Button>
        <div className="account">
          <strong>{account.username}</strong>
          <span className="caption muted">{new URL(account.serverUrl).host}</span>
          <span
            className={status.connection === "online" ? "caption success-text" : "caption muted"}
          >
            {t(`connection.${status.connection}`)}
          </span>
          {account.plainHttp && <span className="caption warning-text">{t("connect.plain_http")}</span>}
        </div>
      </nav>

      <main>
        <Banners status={status} actions={actions} />
        {view.page === "home" && (
          <Home
            status={status}
            actions={actions}
            goActivity={() => go({ page: "activity" })}
            goWorkspaces={() => go({ page: "workspaces" })}
          />
        )}
        {view.page === "activity" && <Activity status={status} actions={actions} />}
        {view.page === "search" && (
          <Search text={query} submitted={submitted} status={status} />
        )}
        {view.page === "workspaces" && (
          <Workspaces
            status={status}
            configure={(id) => go({ page: "workspace", id })}
            add={() => setAdding(true)}
          />
        )}
        {configured && (
          <WorkspaceConfig
            key={configured.id}
            workspace={configured}
            onClose={() => go({ page: "workspaces" })}
            goStorage={() => go({ page: "settings", tab: "storage" })}
          />
        )}
        {view.page === "settings" && (
          <Settings
            saved={settings}
            status={status}
            tab={view.tab}
            setTab={(tab) => setView({ page: "settings", tab })}
            dirty={dirty}
          />
        )}
      </main>

      {adding && (
        <AddDialog
          onClose={() => {
            setAdding(false);
            onAdded();
          }}
        />
      )}
      {signingOut && <SignOutDialog status={status} onClose={() => setSigningOut(false)} />}
      {open && <ConflictDialog conflict={open} status={status} onClose={() => setConflict(null)} />}
      {leaving && (
        <Dialog
          title={t("settings.leave_title")}
          onClose={() => setLeaving(null)}
          actions={
            <>
              <Button data-autofocus onClick={() => setLeaving(null)}>
                {t("settings.stay")}
              </Button>
              <Button
                kind="primary"
                onClick={() => {
                  dirty.current = false;
                  setView(leaving);
                  setLeaving(null);
                }}
              >
                {t("settings.discard")}
              </Button>
            </>
          }
        >
          <p>{t("settings.leave_text")}</p>
        </Dialog>
      )}
      {expired && !later && signIn.state.type !== "certificate" && (
        <Dialog
          title={t("error.auth_required.title")}
          subtitle={account.serverUrl}
          onClose={() => {
            signIn.cancel();
            setLater(true);
          }}
          actions={
            <>
              <Button
                onClick={() => {
                  signIn.cancel();
                  setLater(true);
                }}
              >
                {t("common.later")}
              </Button>
              <Button
                kind="primary"
                data-autofocus
                onClick={() =>
                  void (signIn.state.type === "waiting" ? signIn.reopen() : signIn.again())
                }
              >
                {t(signIn.state.type === "waiting" ? "connect.reopen" : "notice.sign_in")}
              </Button>
            </>
          }
        >
          <p>{t("error.auth_required.text")}</p>
          {signIn.state.type === "waiting" && <p role="status">{t("connect.waiting")}</p>}
          {signIn.state.type === "failed" && (
            <p className="error-text" role="alert">
              {t(errorTexts[signIn.state.failure.code].text)}
            </p>
          )}
        </Dialog>
      )}
      {signIn.state.type === "certificate" && (
        <CertificateDialog
          server={account.serverUrl}
          fingerprint={signIn.state.fingerprint}
          onTrust={() => {
            const { fingerprint } = signIn.state as { fingerprint: string };
            void signIn.connect(account.serverUrl, fingerprint);
          }}
          onCancel={() => {
            signIn.cancel();
            setLater(true);
          }}
        />
      )}
    </div>
  );
}
