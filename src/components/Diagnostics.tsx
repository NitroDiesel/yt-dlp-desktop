import { useId, useState } from "react";
import { appApi } from "../lib/api";

export function Diagnostics({ jobId, lines }: { jobId: string; lines: string[] | null }) {
  const id = useId();
  const [saved, setSaved] = useState<string[]>();
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  // A live event always wins over a saved log, even if the read finishes later.
  const current = lines ?? saved;
  if (current?.length === 0) return null;

  async function load() {
    if (current || loading) return;
    setLoading(true);
    setFailed(false);
    try {
      setSaved(await appApi.jobDiagnostics(jobId));
    } catch {
      setFailed(true);
    } finally {
      setLoading(false);
    }
  }

  return (
    <details
      className="diagnostics"
      onToggle={(event) => {
        if (event.currentTarget.open) void load();
      }}
    >
      <summary aria-controls={id}>Technical details</summary>
      <pre id={id} tabIndex={0}>
        {current?.join("\n") ??
          (failed ? "Couldn’t read the saved log. Reopen to retry." : "Loading…")}
      </pre>
    </details>
  );
}
