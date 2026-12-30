// The only place that decides which text belongs to an error code.
import type { ErrorCode } from "./generated/ErrorCode";
import type { Key } from "./i18n";

export type Action = "sign_in" | "retry" | "conflict" | "workspaces" | "storage" | null;

interface ErrorText {
  title: Key;
  text: Key;
  action: Action;
}

const entry = (code: ErrorCode, action: Action = null): ErrorText => ({
  title: `error.${code}.title`,
  text: `error.${code}.text`,
  action,
});

// `satisfies` makes a missing code a type error.
export const errorTexts = {
  offline: entry("offline"),
  auth_required: entry("auth_required", "sign_in"),
  untrusted_certificate: entry("untrusted_certificate", "sign_in"),
  workspace_forbidden: entry("workspace_forbidden", "workspaces"),
  workspace_readonly: entry("workspace_readonly"),
  local_root_missing: entry("local_root_missing", "workspaces"),
  disk_full: entry("disk_full", "storage"),
  quota_exceeded: entry("quota_exceeded", "retry"),
  file_in_use: entry("file_in_use", "retry"),
  file_locked: entry("file_locked", "retry"),
  name_not_supported: entry("name_not_supported"),
  unsupported_hashing: entry("unsupported_hashing"),
  provider_unavailable: entry("provider_unavailable", "workspaces"),
  conflict: entry("conflict", "conflict"),
  database_recreated: entry("database_recreated"),
  internal: entry("internal", "retry"),
  already_added: entry("already_added"),
  conflict_changed: entry("conflict_changed"),
  credential_store: entry("credential_store"),
  different_user: entry("different_user"),
  invalid_target: entry("invalid_target"),
  invalid_url: entry("invalid_url"),
  login_timeout: entry("login_timeout"),
  no_free_port: entry("no_free_port"),
  not_cells: entry("not_cells"),
  not_signed_in: entry("not_signed_in"),
  pending_changes: entry("pending_changes"),
} satisfies Record<ErrorCode, ErrorText>;

/** States that keep something from working until the user or the server changes it. */
export const BLOCKING: ErrorCode[] = [
  "auth_required",
  "untrusted_certificate",
  "disk_full",
  "workspace_forbidden",
  "workspace_readonly",
  "local_root_missing",
  "provider_unavailable",
];

/** Problems worth a system notification. */
export const NOTIFY: ErrorCode[] = [
  "auth_required",
  "conflict",
  "disk_full",
  "workspace_forbidden",
  "local_root_missing",
];
