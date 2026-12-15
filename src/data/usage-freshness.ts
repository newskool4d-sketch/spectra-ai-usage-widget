import type { PlanQuota } from "./providers.ts";

/** Native lookup failure code for an expired Claude Code access token (provider_usage::CLAUDE_TOKEN_EXPIRED). */
export const CLAUDE_TOKEN_EXPIRED = "claude-oauth-token-expired";

/**
 * Label for connectionState "error" without data: the CLI or App Server lookup itself failed,
 * so it must not read as a login or connection problem. Same text as taskbar_strip::LOOKUP_DELAYED,
 * App.tsx connectionLabel and the next-action chip.
 */
export const LOOKUP_DELAYED = "사용량 확인 지연";

export function antigravityFreshness(quota: PlanQuota, now: number): string {
  if (quota.source === "example") return "예시 데이터";
  if (quota.connectionState === "not_installed") return "CLI 설치 필요";
  if (!quota.bridgeInstalled) return "CLI 연결 설정 필요";
  if (quota.connectionState === "signed_out") return "로그인 필요";
  if (quota.connectionState === "error") return LOOKUP_DELAYED;
  if (quota.confidence !== "verified" || !quota.windows.length) return "CLI 첫 수집 대기";
  const captured = quota.lastSyncedAtMs;
  if (quota.connectionState !== "connected" || captured == null || !Number.isFinite(captured)
    || captured > now || now - captured >= 86_400_000
    || quota.windows.some(window => window.resetsAt != null && window.resetsAt <= now)) return "갱신 대기 (CLI 캐시)";
  return quota.source === "antigravity-usage" ? "CLI 자동 조회" : "CLI 수집값";
}

// Keep the labels and expiry boundary aligned with taskbar_strip::claude_status.
export function claudeFreshness(quota: PlanQuota, now: number): Readonly<{ label: string; tooltip: string }> {
  let label: string;
  const captured = quota.lastSyncedAtMs;
  const hasUsage = quota.confidence === "verified" && quota.windows.length > 0;
  // 모델별 한도는 계정 전체 한도의 신선도 판정에 쓰지 않는다(taskbar_strip::claude_status와 같은 기준).
  const expired = quota.windows.some(window => !window.modelGroupId && window.resetsAt != null && window.resetsAt <= now);
  const capturedRecently = captured != null && Number.isFinite(captured) && captured <= now && now - captured <= 86_400_000;

  if (quota.source === "example") label = "브라우저 데모";
  else if (quota.connectionState === "not_installed") label = "Claude Code 설치 필요";
  else if (quota.connectionState === "signed_out") label = "로그인 필요";
  else if (quota.liveFailure === CLAUDE_TOKEN_EXPIRED) label = "로그인 갱신 필요";
  // "error" is a lookup that failed by itself, never an account state (provider_usage.rs).
  else if (quota.connectionState === "error" && !hasUsage) label = LOOKUP_DELAYED;
  else if (!hasUsage) label = "사용량 갱신 대기";
  else if (quota.connectionState !== "connected" || expired || !capturedRecently || quota.source !== "claude-usage-api") label = "갱신 대기 (캐시)";
  else label = "동기화됨";

  const synced = quota.source === "example" ? "데모 데이터" : quota.lastSyncedAt ?? "기록 없음";
  const lines = [`Claude · ${label}`, `마지막 동기화: ${synced} (데이터 수집 기준)`];
  if (quota.connectionState !== "connected" && quota.statusMessage) lines.push(quota.statusMessage);
  return { label, tooltip: lines.join("\n") };
}

const clockFormatter = new Intl.DateTimeFormat("ko-KR", { hour: "2-digit", minute: "2-digit", hour12: false });

/** "조회 시도" label for a refresh the native loop ran on its own. */
export function autoRefreshLabel(at: Date): string {
  return `자동 확인 ${clockFormatter.format(at)}`;
}
