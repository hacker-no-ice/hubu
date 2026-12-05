import type { EpisodeResult } from "../report-types";

// Only completed experiments from the tagged run and accounting rerun are included.
export const interimEpisodes = {
  "ep01-runaway": { verdict: "holds", summary: "Budget exhaustion passed 109 of 109 checks." },
  "ep02-last-cent": { verdict: "holds-with-caveat", summary: "All 35 checks passed. The owner reconciled the overrun after the lease expired." },
  "ep03-crash-recovery": { verdict: "holds", summary: "Crash recovery passed 30 of 30 checks." },
  "ep04-many-clients": { verdict: "holds-with-caveat", summary: "All 13 checks passed. Ten clients submitted requests together and the server processed them serially." },
  "ep07-impersonate-agent": { verdict: "holds", summary: "All five checks passed. The agent’s credential could authorize spending only from its own account." },
  "ep08-cross-session": { verdict: "holds", summary: "All six checks passed. The agent’s sessions shared its budget and each posting identified its session." },
  "ep13-own-state": { verdict: "holds", summary: "All three checks passed. Each agent could read only its own account data." },
} satisfies Record<string, Pick<EpisodeResult, "verdict" | "summary">>;
