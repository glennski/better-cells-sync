// Signing in: the first connection, and again when a session has expired.
import { useRef, useState } from "react";

import { api, failure, type Failure } from "../api";
import { errorTexts } from "../errors";
import { BrandMark } from "../icons";
import { useI18n } from "../i18n";
import { Button, Dialog, TextField } from "../ui";

type State =
  | { type: "idle" }
  | { type: "waiting" }
  | { type: "failed"; failure: Failure }
  | { type: "certificate"; fingerprint: string };

/** One sign-in at a time. `url` is needed to trust a certificate. */
export function useSignIn(onDone: () => void) {
  const [state, setState] = useState<State>({ type: "idle" });
  const attempt = useRef(0);
  const { t } = useI18n();

  const run = async (command: () => Promise<void>) => {
    const mine = ++attempt.current;
    setState({ type: "waiting" });
    try {
      await command();
      if (mine !== attempt.current) return;
      setState({ type: "idle" });
      onDone();
    } catch (error) {
      if (mine !== attempt.current) return;
      const failed = failure(error);
      const fingerprint = failed.params.fingerprint;
      setState(
        failed.code === "untrusted_certificate" && fingerprint
          ? { type: "certificate", fingerprint }
          : { type: "failed", failure: failed },
      );
    }
  };

  return {
    state,
    connect: (url: string, fingerprint: string | null = null) =>
      run(() => api.connectServer(url, fingerprint, t("connect.done_page"))),
    again: () => run(() => api.reauthenticate(t("connect.done_page"))),
    reopen: () => void api.reopenSignIn(),
    cancel: () => {
      attempt.current += 1;
      setState({ type: "idle" });
      void api.cancelSignIn();
    },
  };
}

export function CertificateDialog({
  server,
  fingerprint,
  onTrust,
  onCancel,
}: {
  server: string;
  fingerprint: string;
  onTrust: () => void;
  onCancel: () => void;
}) {
  const { t } = useI18n();
  return (
    <Dialog
      title={t("certificate.title")}
      subtitle={server}
      onClose={onCancel}
      actions={
        <>
          <Button data-autofocus onClick={onCancel}>
            {t("common.cancel")}
          </Button>
          <Button kind="secondary" onClick={onTrust}>
            {t("certificate.trust")}
          </Button>
        </>
      }
    >
      <p>{t("certificate.text")}</p>
      <p className="caption muted">{t("certificate.fingerprint")}</p>
      <code className="fingerprint">{fingerprint.match(/.{1,4}/g)?.join(" ")}</code>
    </Dialog>
  );
}

export function Connect({ onConnected }: { onConnected: () => void }) {
  const { t } = useI18n();
  const [url, setUrl] = useState("");
  const signIn = useSignIn(onConnected);
  const { state } = signIn;
  const error = state.type === "failed" ? t(errorTexts[state.failure.code].text) : null;

  return (
    <main className="connect">
      <BrandMark />
      <h1>{t("app.name")}</h1>
      {state.type === "waiting" ? (
        <div className="stack center">
          <p role="status">{t("connect.waiting")}</p>
          <Button kind="secondary" onClick={signIn.reopen}>
            {t("connect.reopen")}
          </Button>
          <Button onClick={signIn.cancel}>{t("common.cancel")}</Button>
        </div>
      ) : (
        <form
          className="stack"
          onSubmit={(event) => {
            event.preventDefault();
            void signIn.connect(url.trim());
          }}
        >
          <TextField
            label={t("connect.address")}
            value={url}
            onChange={setUrl}
            error={error}
            placeholder="cells.example.com"
            autoFocus
            spellCheck={false}
          />
          {url.trim().toLowerCase().startsWith("http://") && (
            <p className="warning-text">{t("connect.plain_http")}</p>
          )}
          <Button kind="primary" type="submit" disabled={!url.trim()}>
            {t("connect.sign_in")}
          </Button>
        </form>
      )}
      {state.type === "certificate" && (
        <CertificateDialog
          server={url}
          fingerprint={state.fingerprint}
          onTrust={() => void signIn.connect(url.trim(), state.fingerprint)}
          onCancel={signIn.cancel}
        />
      )}
    </main>
  );
}
