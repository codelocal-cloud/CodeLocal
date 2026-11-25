"use client";

import { useState } from "react";
import { isAgentMonitorResource, type AgentCounts } from "@/lib/contracts/agent-monitor";
import { useTranslations } from "@/lib/i18n/provider";
import { DashboardResourceFeedback } from "../dashboard-resource-feedback";
import { DashboardListControls, dashboardPageSize } from "../dashboard-list-controls";
import { formatDashboardTime } from "../dashboard-format";
import { useDashboardResource } from "../use-dashboard-resource";
import styles from "../dashboard.module.css";
import monitor from "./agent-monitor.module.css";

const labels = {
  no_current_checkpoint: "No saved checkpoint",
  interrupted_or_unknown: "Interrupted or unknown",
  passed: "Historical checks passed",
  failed: "Failed",
  runner_error: "Verification runner error",
} as const;

function Counts({ label, counts }: { label: string; counts: AgentCounts }) {
  const { t } = useTranslations();
  return <div className={monitor.counts}>
    <div className={monitor.countHeading}><strong>{label}</strong><span>{t(labels[counts.state])}</span></div>
    {counts.required > 0 && <>
      <progress max={counts.required} value={counts.passed} aria-label={t("{label}: passed checks", { label })} />
      <small>{t("{passed}/{required} passed · {completed} recorded", counts)} · {t("Attempt {count}", { count: counts.attempt })}</small>
    </>}
  </div>;
}
export function LiveAgentMonitor() {
  const { locale, t } = useTranslations();
  const { state, retry } = useDashboardResource("/api/v1/dashboard/agent/status", isAgentMonitorResource);
  const [query, setQuery] = useState("");
  const [page, setPage] = useState(1);
  const items = state.kind === "ready" ? state.value.items : [];
  const needle = query.trim().toLowerCase();
  const filtered = items.filter(i => !needle || (i.workspaceName + " " + i.deviceId + " " + i.workspaceId).toLowerCase().includes(needle));
  const totalPages = Math.max(1, Math.ceil(filtered.length / dashboardPageSize));
  const currentPage = Math.min(page, totalPages);
  return <section className={styles.workspaceGroup} aria-label={t("Agent monitoring")}>
    <div className={styles.workspaceGroupHead}>
      <div><h2>{t("Agent monitoring")}</h2><p>{t("Published historical snapshots only. Not live progress or current-tree verification.")}</p></div>
      <button className={styles.resourceFeedbackAction} type="button" onClick={retry} disabled={state.kind === "loading"}>{t("Refresh")}</button>
    </div>
    {state.kind !== "ready" ? <DashboardResourceFeedback label={t("Agent monitoring")} {...(state.kind === "error" ? {kind: "error" as const, message: state.message, onRetry: retry} : {kind: state.kind})} /> :
      items.length === 0 ? <div className={styles.appleEmptyState}>
        <strong>{t("No published agent status")}</strong>
        <p>{t("Publish a snapshot explicitly from your paired CLI:")}</p>
        <code>codelocal agent-status-sync &lt;workspace-id&gt;</code>
      </div> : <>
        <DashboardListControls query={query} onQueryChange={value => { setQuery(value); setPage(1); }} page={currentPage}
          totalPages={totalPages} totalResults={filtered.length} onPageChange={setPage} placeholder={t("Search projects")} />
        {filtered.length === 0 ? <p>{t("No matching workspaces")}</p> : <div className={styles.workspaceGrid}>
          {filtered.slice((currentPage - 1) * dashboardPageSize, currentPage * dashboardPageSize).map(item =>
            <article className={monitor.card} key={JSON.stringify([item.deviceId,item.workspaceId])}>
              <h3>{item.workspaceName}</h3>
              <small className={monitor.identity}>{item.deviceId} / {item.workspaceId}</small>
              <small>{t("Published {time}", {time: formatDashboardTime(item.publishedAt, locale)})}</small>
              <Counts label={t("Agent checkpoint")} counts={item.snapshot.agent} />
              <Counts label={t("Verification checkpoint")} counts={item.snapshot.verification} />
            </article>
          )}
        </div>}
      </>}
  </section>;
}
