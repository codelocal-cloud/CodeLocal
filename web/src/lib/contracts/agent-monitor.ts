export type AgentCounts = {
  state: "no_current_checkpoint" | "interrupted_or_unknown" | "passed" | "failed" | "runner_error";
  required: number; completed: number; passed: number; attempt: number;
};
export type AgentMonitorResource = {
  items: { deviceId: string; workspaceId: string; workspaceName: string; publishedAt: number;
    snapshot: { version: 1; agent: AgentCounts; verification: AgentCounts } }[];
  coverage: "explicit_historical_device_reports";
  liveProcessStatus: false; taskVerified: false; currentTreeVerified: false; remoteExecutionAvailable: false;
};
function record(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}
function integer(v: unknown, min: number, max: number): v is number {
  return typeof v === "number" && Number.isSafeInteger(v) && v >= min && v <= max;
}
function counts(v: unknown, verification: boolean): v is AgentCounts {
  if (!record(v)) return false;
  const {state, required, completed, passed, attempt} = v;
  if (!integer(required, 0, verification ? 4 : 8) || !integer(completed, 0, required) ||
      !integer(passed, 0, completed) || !integer(attempt, 0, verification ? 100 : 10)) return false;
  if (state === "no_current_checkpoint") return required === 0 && attempt === 0;
  if (required === 0 || attempt === 0) return false;
  switch (state) {
    case "passed": return passed === required;
    case "interrupted_or_unknown": return completed === passed && completed < required;
    case "failed": return completed === passed + 1 || (verification && passed === required);
    case "runner_error": return verification && passed === completed && completed < required;
    default: return false;
  }
}
export function isAgentMonitorResource(v: unknown): v is AgentMonitorResource {
  if (!record(v) || v.coverage !== "explicit_historical_device_reports" ||
      v.liveProcessStatus !== false || v.taskVerified !== false || v.currentTreeVerified !== false ||
      v.remoteExecutionAvailable !== false || !Array.isArray(v.items) || v.items.length > 200) return false;
  const keys = new Set<string>();
  return v.items.every((i: unknown) => {
    if (!record(i) || typeof i.deviceId !== "string" || !i.deviceId ||
        typeof i.workspaceId !== "string" || !i.workspaceId ||
        typeof i.workspaceName !== "string" || !integer(i.publishedAt, 1, 8640000000000000) ||
        !record(i.snapshot) || i.snapshot.version !== 1 ||
        !counts(i.snapshot.agent, false) || !counts(i.snapshot.verification, true)) return false;
    const key = JSON.stringify([i.deviceId, i.workspaceId]);
    if (keys.has(key)) return false;
    keys.add(key);
    return true;
  });
}
