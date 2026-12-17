import type { Workspace } from "@workspaces/contract";
import { type FormEvent, useState } from "react";
import { api, errorText } from "../api-client.js";
import { formatLabels, parseLabels } from "../lib/format.js";
import { Field } from "./field.js";

export const EditWorkspaceForm = ({
  ns,
  w,
  onDone,
}: {
  ns: string;
  w: Workspace;
  onDone: (w?: Workspace) => void;
}) => {
  const [error, setError] = useState("");
  const onSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const data = new FormData(e.currentTarget);
    const ttl = String(data.get("ttl") ?? "").trim();
    const labels = parseLabels(String(data.get("labels") ?? ""));
    if (typeof labels === "string") {
      setError(labels);
      return;
    }
    try {
      onDone(
        await api.updateWorkspace(ns, w.key, {
          ...(ttl
            ? {
                ttl,
              }
            : {}),
          labels,
        }),
      );
    } catch (err) {
      setError(errorText(err));
    }
  };
  return (
    <form className="card form" onSubmit={onSubmit}>
      <div className="form-grid">
        <Field label="TTL">
          <input name="ttl" defaultValue={w.ttl} />
        </Field>
        <Field label="Labels" hint="name=value, comma separated">
          <input name="labels" defaultValue={formatLabels(w.labels)} />
        </Field>
      </div>
      {error ? (
        <div className="form-error" role="alert">
          {error}
        </div>
      ) : null}
      <div className="form-actions">
        <button type="button" className="btn ghost" onClick={() => onDone()}>
          Cancel
        </button>
        <button type="submit" className="btn primary">
          Save
        </button>
      </div>
    </form>
  );
};
