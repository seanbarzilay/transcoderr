import { useEffect, useState } from "react";
import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { api } from "../api/client";
import type { FlowSummary, FlowValidationIssue } from "../types";

const STARTER_YAML = `name: example
triggers:
  - radarr: [downloaded]
steps:
  - use: probe
  - use: plan.init
  - use: plan.execute
  - use: output
    with: { mode: replace }
`;

export default function FlowsList() {
  const qc = useQueryClient();
  const flows = useQuery({ queryKey: ["flows"], queryFn: api.flows.list });
  const health = useQuery({ queryKey: ["flows-health"], queryFn: api.flows.health });
  const healthById = new Map((health.data ?? []).map((h) => [h.id, h]));
  const [showNew, setShowNew] = useState(false);
  const [name, setName] = useState("");
  const [yaml, setYaml] = useState(STARTER_YAML);
  const [issues, setIssues] = useState<FlowValidationIssue[] | null>(null);
  const [acknowledged, setAcknowledged] = useState(false);
  const [validateError, setValidateError] = useState<string | null>(null);

  useEffect(() => {
    setIssues(null);
    setAcknowledged(false);
  }, [yaml]);

  const [toggleError, setToggleError] = useState<string | null>(null);

  // Flip a flow on/off straight from the list. PATCH only changes `enabled`:
  // the YAML and version are untouched. The switch flips optimistically and
  // is put back (with an error shown) if the request fails.
  const toggle = useMutation({
    mutationFn: (vars: { id: number; enabled: boolean }) =>
      api.flows.setEnabled(vars.id, vars.enabled),
    onMutate: async (vars) => {
      setToggleError(null);
      await qc.cancelQueries({ queryKey: ["flows"] });
      const previous = qc.getQueryData<FlowSummary[]>(["flows"]);
      qc.setQueryData<FlowSummary[]>(["flows"], (old) =>
        (old ?? []).map((f) => (f.id === vars.id ? { ...f, enabled: vars.enabled } : f)),
      );
      return { previous };
    },
    onError: (e, vars, ctx) => {
      if (ctx?.previous) qc.setQueryData(["flows"], ctx.previous);
      const name = flows.data?.find((f) => f.id === vars.id)?.name ?? `flow ${vars.id}`;
      setToggleError(
        `Couldn't ${vars.enabled ? "enable" : "disable"} ${name}: ${
          e instanceof Error ? e.message : String(e)
        }`,
      );
    },
    onSettled: () => qc.invalidateQueries({ queryKey: ["flows"] }),
  });

  const create = useMutation({
    mutationFn: () => api.flows.create({ name, yaml }),
    onSuccess: () => {
      setShowNew(false);
      setIssues(null);
      setAcknowledged(false);
      qc.invalidateQueries({ queryKey: ["flows"] });
      qc.invalidateQueries({ queryKey: ["flows-health"] });
    },
  });

  const onCreate = async () => {
    setValidateError(null);
    if (!acknowledged) {
      try {
        const report = await api.flows.validate(yaml);
        const compileIssues = report.issues.filter(
          (i) => i.kind !== "yaml_parse_error",
        );
        setIssues(compileIssues);
        setAcknowledged(true);
        if (compileIssues.length > 0) return;
      } catch (e: unknown) {
        setValidateError(e instanceof Error ? e.message : String(e));
        return;
      }
    }
    create.mutate();
  };

  const hasWarnings = (issues?.length ?? 0) > 0;

  return (
    <div className="page">
      <div className="page-header">
        <div>
          <div className="crumb">Operate</div>
          <h2>Flows</h2>
        </div>
        <button onClick={() => setShowNew(true)}>New flow</button>
      </div>

      {showNew && (
        <div className="surface" style={{ padding: 16, marginBottom: 16 }}>
          <div className="label" style={{ marginBottom: 6 }}>
            New flow
          </div>
          <input
            placeholder="name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            style={{ marginBottom: 8, width: "100%" }}
          />
          <textarea
            value={yaml}
            onChange={(e) => setYaml(e.target.value)}
            rows={12}
            style={{ width: "100%" }}
          />
          {hasWarnings && (
            <div
              className="surface"
              style={{
                marginTop: 8,
                padding: 10,
                borderColor: "var(--bad)",
                background: "var(--bad-soft)",
                fontSize: 12,
              }}
            >
              <div style={{ color: "var(--bad)", marginBottom: 6, fontWeight: 600 }}>
                ⚠ {issues!.length} compile issue{issues!.length === 1 ? "" : "s"} —
                click Create again to commit anyway, or edit the YAML to fix.
              </div>
              <ul style={{ paddingLeft: 16, margin: 0 }}>
                {issues!.map((iss, i) => (
                  <li key={i} style={{ marginBottom: 4 }}>
                    <span className="mono">{iss.path}</span>{" "}
                    <span style={{ color: "var(--text-dim)" }}>— {iss.message}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
          {validateError && (
            <p className="hint" style={{ color: "var(--bad)" }}>{validateError}</p>
          )}
          <div style={{ marginTop: 12, display: "flex", gap: 8 }}>
            <button onClick={onCreate} disabled={!name.trim() || create.isPending}>
              {hasWarnings ? "Create anyway" : "Create"}
            </button>
            <button className="btn-ghost" onClick={() => setShowNew(false)}>
              Cancel
            </button>
          </div>
        </div>
      )}

      {toggleError && (
        <div
          role="alert"
          className="surface"
          style={{
            padding: 10,
            marginBottom: 12,
            borderColor: "var(--bad)",
            background: "var(--bad-soft)",
            color: "var(--bad)",
            fontSize: 12,
          }}
        >
          {toggleError}
        </div>
      )}

      <div className="surface">
        <table>
          <thead>
            <tr>
              <th>Name</th>
              <th style={{ width: 140 }}>Health</th>
              <th style={{ width: 140 }}>Enabled</th>
              <th style={{ width: 100 }}>Version</th>
            </tr>
          </thead>
          <tbody>
            {(flows.data ?? []).map((f) => {
              const h = healthById.get(f.id);
              return (
                <tr key={f.id}>
                  <td>
                    <Link to={`/flows/${f.id}`}>{f.name}</Link>
                  </td>
                  <td>
                    {h == null ? (
                      <span className="dim" style={{ fontSize: 11 }}>—</span>
                    ) : h.issue_count === 0 ? (
                      <span style={{ color: "var(--ok)", fontSize: 12 }}>✓ valid</span>
                    ) : (
                      <Link
                        to={`/flows/${f.id}`}
                        style={{ color: "var(--bad)", fontSize: 12 }}
                        title="Open the editor — issues are listed under the Mirror"
                      >
                        ⚠ {h.issue_count} issue{h.issue_count === 1 ? "" : "s"}
                      </Link>
                    )}
                  </td>
                  <td>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={f.enabled}
                      aria-label={`${f.enabled ? "Disable" : "Enable"} ${f.name}`}
                      className={`flow-switch${f.enabled ? " on" : ""}`}
                      disabled={toggle.isPending && toggle.variables?.id === f.id}
                      onClick={() => toggle.mutate({ id: f.id, enabled: !f.enabled })}
                    >
                      <span className="flow-switch-knob" />
                    </button>
                    <span
                      className="dim"
                      style={{ fontSize: 11, marginLeft: 8 }}
                      data-testid={`flow-state-${f.id}`}
                    >
                      {f.enabled ? "enabled" : "disabled"}
                    </span>
                  </td>
                  <td className="dim tnum">v{f.version}</td>
                </tr>
              );
            })}
            {(flows.data ?? []).length === 0 && !flows.isLoading && (
              <tr>
                <td colSpan={4} className="empty">
                  No flows yet.
                  <div className="hint">Click "New flow" to create one.</div>
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}
