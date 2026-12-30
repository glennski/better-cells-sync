import { getCurrentWindow } from "@tauri-apps/api/window";
import { useEffect, useMemo } from "react";
import { createRoot } from "react-dom/client";

import { useSettings } from "./api";
import { App } from "./App";
import { Dev } from "./Dev";
import { createTranslator, I18n, resolveLanguage } from "./i18n";
import { useAppearance } from "./shared";
import { Tray } from "./Tray";
import { SnackbarHost } from "./ui";

import "./tokens.css";
import "./app.css";

/** Both windows load the same page; the window says which one it is. */
function Root() {
  const settings = useSettings();
  const dark = useAppearance(settings);
  const language = settings?.language;
  const i18n = useMemo(() => createTranslator(resolveLanguage(language ?? "system")), [language]);
  useEffect(() => {
    document.documentElement.lang = i18n.lang;
  }, [i18n]);
  if (!settings) return null;
  const tray = getCurrentWindow().label === "tray";
  return (
    <I18n.Provider value={i18n}>
      <SnackbarHost>
        {tray ? <Tray settings={settings} dark={dark} /> : <App settings={settings} dark={dark} />}
      </SnackbarHost>
    </I18n.Provider>
  );
}

const root = document.getElementById("root");
if (root) {
  createRoot(root).render(import.meta.env.DEV && location.hash === "#dev" ? <Dev /> : <Root />);
}
