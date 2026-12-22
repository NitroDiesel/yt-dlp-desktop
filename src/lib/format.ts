export function formatDuration(totalSeconds?: number): string {
  if (totalSeconds == null) return "Duration unavailable";
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = Math.floor(totalSeconds % 60);
  return hours > 0
    ? `${hours}:${minutes.toString().padStart(2, "0")}:${seconds.toString().padStart(2, "0")}`
    : `${minutes}:${seconds.toString().padStart(2, "0")}`;
}

export function formatBytes(bytes?: number): string {
  if (bytes == null || !Number.isFinite(bytes)) return "unknown";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return `${value >= 100 || unit === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[unit]}`;
}

export function formatEta(seconds?: number): string {
  if (seconds == null) return "Estimating…";
  if (seconds < 60) return `${Math.max(0, Math.round(seconds))} sec left`;
  return `${Math.ceil(seconds / 60)} min left`;
}

/** An error from the backend as a sentence, so it can stand beside another one. */
export function asSentence(error: unknown): string {
  const text = String(error).trim();
  return /[.!?…]$/.test(text) ? text : `${text}.`;
}

export function hostname(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, "");
  } catch {
    return url;
  }
}
