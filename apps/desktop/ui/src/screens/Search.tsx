import { useEffect, useRef, useState } from "react";

import { api, failure } from "../api";
import { errorTexts } from "../errors";
import type { SearchHit } from "../generated/SearchHit";
import type { StatusSnapshot } from "../generated/StatusSnapshot";
import { fileName, shorten, useI18n } from "../i18n";
import { workspaceLabel } from "../shared";
import { Button } from "../ui";

type Kind = "all" | "file" | "folder";

const key = (hit: SearchHit) => `${hit.workspaceId}/${hit.path}`;

/** Local hits first, the server's added when they arrive; late answers are dropped. */
function useSearch(text: string, submitted: number, workspace: number | null) {
  const [hits, setHits] = useState<SearchHit[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const request = useRef(0);
  const lastSubmitted = useRef(submitted);
  const { t } = useI18n();
  useEffect(() => {
    const mine = ++request.current;
    const current = () => mine === request.current;
    setError(null);
    if (text.trim().length < 2) {
      setHits([]);
      setLoading(false);
      return;
    }
    setLoading(true);
    // Enter starts at once, typing after a short pause.
    const delay = submitted !== lastSubmitted.current ? 0 : 300;
    lastSubmitted.current = submitted;
    const timer = window.setTimeout(async () => {
      try {
        const local = await api.searchLocal(text.trim(), workspace);
        if (!current()) return;
        setHits(local);
        const server = await api.search(text.trim(), workspace);
        if (!current()) return;
        const known = new Set(local.map(key));
        setHits([...local, ...server.filter((h) => !known.has(key(h)))]);
      } catch (failed) {
        if (current()) setError(t(errorTexts[failure(failed).code].text));
      }
      if (current()) setLoading(false);
    }, delay);
    return () => window.clearTimeout(timer);
  }, [text, submitted, workspace, t]);
  return { hits, loading, error };
}

export function Search({
  text,
  submitted,
  status,
}: {
  text: string;
  submitted: number;
  status: StatusSnapshot;
}) {
  const { t } = useI18n();
  const [workspace, setWorkspace] = useState<number | null>(null);
  const [kind, setKind] = useState<Kind>("all");
  const [shown, setShown] = useState(200);
  const { hits, loading, error } = useSearch(text, submitted, workspace);
  const wanted = hits.filter((h) => kind === "all" || h.kind === kind);

  return (
    <>
      <h1>{t("search.title")}</h1>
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
          <option value="all">{t("search.all")}</option>
          <option value="file">{t("search.files")}</option>
          <option value="folder">{t("search.folders")}</option>
        </select>
      </div>

      {error && (
        <p className="error-text" role="alert">
          {error}
        </p>
      )}
      {loading && (
        <p className="muted" role="status">
          {t("search.loading")}
        </p>
      )}
      {!loading && !error && wanted.length === 0 && (
        <p className="muted">
          {t(text.trim().length < 2 ? "search.too_short" : "search.empty")}
        </p>
      )}
      <ul className="rows">
        {wanted.slice(0, shown).map((hit) => {
          const name = fileName(hit.path);
          const folders = hit.path.slice(0, -name.length - 1);
          const online = hit.availability === "online_only";
          return (
            <li key={key(hit)} className="card">
              <span className="grow">
                <span title={name}>{shorten(name)}</span>
                <span className="caption muted">
                  {[workspaceLabel(status, hit.workspaceId), ...folders.split("/").filter(Boolean)].join(
                    " / ",
                  )}
                </span>
              </span>
              <span className={online ? "caption muted" : "caption success-text"}>
                {t(`availability.${hit.availability}`)}
              </span>
              <Button
                kind="secondary"
                onClick={() =>
                  void (hit.kind === "folder"
                    ? api.openInFileManager(hit.workspaceId, hit.path)
                    : api.openFile(hit.workspaceId, hit.path))
                }
              >
                {t(online && hit.kind === "file" ? "search.load_open" : "search.open")}
              </Button>
            </li>
          );
        })}
      </ul>
      {wanted.length > shown && (
        <Button onClick={() => setShown(shown + 200)}>{t("common.show_more")}</Button>
      )}
    </>
  );
}
