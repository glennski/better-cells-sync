// The building blocks of all screens, after the components of the design file.
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type ReactNode,
} from "react";

import { Icon, type IconName } from "./icons";
import { useI18n } from "./i18n";

type ButtonProps = ButtonHTMLAttributes<HTMLButtonElement> & {
  kind?: "primary" | "secondary" | "ghost";
  icon?: IconName;
};

export function Button({ kind = "ghost", icon, children, className, ...rest }: ButtonProps) {
  return (
    <button type="button" className={`button ${kind} ${className ?? ""}`} {...rest}>
      {icon && <Icon name={icon} />}
      {children}
    </button>
  );
}

export function IconButton({
  icon,
  label,
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & { icon: IconName; label: string }) {
  return (
    <button type="button" className="icon-button" aria-label={label} title={label} {...rest}>
      <Icon name={icon} />
    </button>
  );
}

/** A native dialog: it traps the focus, and Escape closes it unless it is busy. */
export function Dialog({
  title,
  subtitle,
  busy,
  onClose,
  actions,
  children,
}: {
  title: string;
  subtitle?: string;
  busy?: boolean;
  onClose: () => void;
  actions?: ReactNode;
  children?: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const { t } = useI18n();
  useEffect(() => {
    const dialog = ref.current;
    dialog?.showModal();
    // React's `autoFocus` runs before the dialog is open and would be overruled.
    dialog?.querySelector<HTMLElement>("[data-autofocus]")?.focus();
    return () => dialog?.close();
  }, []);
  return (
    <dialog
      ref={ref}
      className="dialog"
      onCancel={(event) => {
        event.preventDefault();
        if (!busy) onClose();
      }}
    >
      <h2>{title}</h2>
      {subtitle && <p className="muted">{subtitle}</p>}
      <div className="dialog-body">{children}</div>
      {busy && (
        <p className="muted" role="status">
          {t("common.working")}
        </p>
      )}
      <div className="dialog-actions">{actions}</div>
    </dialog>
  );
}

export function Menu({
  label,
  trigger,
  children,
}: {
  label: string;
  trigger: ReactNode;
  children: (close: () => void) => ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (event: Event) => {
      if (!ref.current?.contains(event.target as Node)) setOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    window.addEventListener("pointerdown", away);
    window.addEventListener("keydown", escape);
    return () => {
      window.removeEventListener("pointerdown", away);
      window.removeEventListener("keydown", escape);
    };
  }, [open]);
  return (
    <div className="menu" ref={ref}>
      <button
        type="button"
        className="icon-button"
        aria-label={label}
        title={label}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        {trigger}
      </button>
      {open && <div className="popover">{children(() => setOpen(false))}</div>}
    </div>
  );
}

const Snack = createContext<(message: string) => void>(() => {});
export const useSnackbar = () => useContext(Snack);

/** Confirmation of a done action, at the bottom for eight seconds. */
export function SnackbarHost({ children }: { children: ReactNode }) {
  const [message, setMessage] = useState<string | null>(null);
  const timer = useRef(0);
  const show = useCallback((text: string) => {
    window.clearTimeout(timer.current);
    setMessage(text);
    timer.current = window.setTimeout(() => setMessage(null), 8000);
  }, []);
  return (
    <Snack.Provider value={show}>
      {children}
      <div className="snackbar-region" aria-live="polite">
        {message && <div className="snackbar">{message}</div>}
      </div>
    </Snack.Provider>
  );
}

export function TextField({
  label,
  value,
  onChange,
  error,
  ...rest
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  error?: string | null;
} & Omit<React.InputHTMLAttributes<HTMLInputElement>, "onChange" | "value">) {
  return (
    <label className={error ? "field invalid" : "field"}>
      <span className="caption">{label}</span>
      <input value={value} onChange={(e) => onChange(e.target.value)} aria-invalid={!!error} {...rest} />
      {error && (
        <span className="error-text" role="alert">
          {error}
        </span>
      )}
    </label>
  );
}

/** A labelled value with one action, the settings row of the design. */
export function SettingRow({
  label,
  value,
  hint,
  action,
}: {
  label: string;
  value: string;
  hint?: string;
  action?: ReactNode;
}) {
  return (
    <div className="card setting-row">
      <div className="grow">
        <div className="caption muted">{label}</div>
        <div className="value" title={value}>
          {value}
        </div>
        {hint && <div className="caption muted">{hint}</div>}
      </div>
      {action}
    </div>
  );
}

export function Choice({
  selected,
  label,
  detail,
  role = "radio",
  disabled,
  onSelect,
}: {
  selected: boolean;
  label: string;
  detail?: string;
  role?: "radio" | "checkbox";
  disabled?: boolean;
  onSelect: () => void;
}) {
  return (
    <button
      type="button"
      className={selected ? "choice selected" : "choice"}
      role={role}
      aria-checked={selected}
      disabled={disabled}
      onClick={onSelect}
    >
      <span className="mark">{selected && <Icon name="check" />}</span>
      <span className="grow">
        <span className="choice-label">{label}</span>
        {detail && <span className="caption muted">{detail}</span>}
      </span>
    </button>
  );
}

/** Ring that shows the state of one transfer. Without a share it spins. */
export function Ring({
  state,
  share,
}: {
  state: "running" | "queued" | "paused" | "complete";
  share: number | null;
}) {
  const length = 2 * Math.PI * 10;
  const filled = state === "complete" ? 1 : (share ?? 0.25);
  return (
    <svg
      className={`ring ${state} ${share === null && state === "running" ? "spin" : ""}`}
      width="28"
      height="28"
      viewBox="0 0 28 28"
      aria-hidden="true"
    >
      <circle cx="14" cy="14" r="10" />
      {state !== "queued" && (
        <circle
          className="done"
          cx="14"
          cy="14"
          r="10"
          strokeDasharray={`${filled * length} ${length}`}
          transform="rotate(-90 14 14)"
        />
      )}
      {state === "paused" && <path d="M11.5 10v8M16.5 10v8" />}
    </svg>
  );
}
