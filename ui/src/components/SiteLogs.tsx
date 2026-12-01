import * as React from "react";
import { REFUSED_RETRY_MS, useSseStream } from "@/lib/sse";
import { LogPanel } from "./LogPanel";

/** Live site logs (journal tail over SSE) with auto-scroll, pause and copy. */
export function SiteLogs({ siteId }: { siteId: string }) {
  const [paused, setPaused] = React.useState(false);
  const { lines, refused } = useSseStream(
    `/api/v1/sites/${encodeURIComponent(siteId)}/logs`,
    !paused,
  );
  return (
    <>
      <LogPanel
        title="Site log"
        testId="site-logs"
        lines={lines}
        live
        paused={paused}
        onTogglePause={() => setPaused((p) => !p)}
        emptyText="Waiting for log lines…"
      />
      {refused && (
        <p
          role="status"
          data-testid="site-logs-refused"
          className="mt-2 text-sm text-muted-foreground"
        >
          The log stream was not opened. Too many log streams may be open: close another Logs tab.
          Retrying in {REFUSED_RETRY_MS / 1000} seconds.
        </p>
      )}
    </>
  );
}
