import { type FormEvent, useState } from "react";
import { api, errorText } from "../api-client.js";
import { parseLabels } from "../lib/format.js";
import { href, navigate } from "../lib/router.js";
import { Field } from "./field.js";

export const CreateWorkspaceForm = ({ ns, onClose }: { ns: string; onClose: () => void }) => {
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const onSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const data = new FormData(e.currentTarget);
    const get = (name: string) => String(data.get(name) ?? "").trim();
    const labels = parseLabels(get("labels"));
    if (typeof labels === "string") {
      setError(labels);
      return;
    }
    setError("");
    setBusy(true);
    try {
      const created = await api.createWorkspace(ns, get("key"), {
        ...(get("ttl")
          ? {
              ttl: get("ttl"),
            }
          : {}),
        ...(Object.keys(labels).length
          ? {
              labels,
            }
          : {}),
        ...(get("instructions")
          ? {
              instructions: get("instructions"),
            }
          : {}),
      });
      navigate(href(`/w/${encodeURIComponent(created.key)}`, ns));
    } catch (err) {
      setError(errorText(err));
      setBusy(false);
    }
  };
  return (
    <form className="card form" onSubmit={onSubmit}>
      <div className="form-grid">
        <Field label="Key">
          <input
            name="key"
            required
            placeholder="pr-123"
            autoComplete="off"
            pattern="[A-Za-z0-9._:\-]{1,256}"
            // biome-ignore lint/a11y/noAutofocus: form opens on explicit user action
            autoFocus
          />
        </Field>
        <Field label="TTL" hint="ISO 8601, e.g. P14D or PT12H. Blank uses the namespace default">
          <input name="ttl" placeholder="P14D" />
        </Field>
        <Field label="Labels" hint="name=value, comma separated">
          <input name="labels" placeholder="repo=web, pr=123" />
        </Field>
        <Field
          label="Instructions"
          hint="Optional. Sent before the first message of each new agent session"
        >
          <textarea name="instructions" rows={3} maxLength={100000} />
        </Field>
      </div>
      {error ? (
        <div className="form-error" role="alert">
          {error}
        </div>
      ) : null}
      <div className="form-actions">
        <button type="button" className="btn ghost" onClick={onClose}>
          Cancel
        </button>
        <button type="submit" className="btn primary" disabled={busy}>
          Create
        </button>
      </div>
    </form>
  );
};
