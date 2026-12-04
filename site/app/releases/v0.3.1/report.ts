import type { ReleaseReport } from "../report-types";
export type { EpisodeId, EpisodeResult, Verdict } from "../report-types";

// Generated from proof-kit results by break-hubu/render-report.py.
export const report: ReleaseReport = {
  "release": "v0.3.1",
  "sourceCommit": "a116c9895bac684f3121c56602553ccb9c344d93",
  "kitsCommit": "a116c9895bac684f3121c56602553ccb9c344d93",
  "recordedAt": "2026-12-04 UTC",
  "episodes": {
    "ep01-runaway": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The budget and policy stay fixed throughout. These results do not establish authority boundaries for a caller with the broad administrative bearer.",
      "summary": "Unconfirmed checks: 109. The captured observations were incomplete.",
      "metrics": []
    },
    "ep02-last-cent": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "Full overrun accounting requires explicit owner reconciliation after lease expiry. A negative remaining budget correctly records the confirmed charge above the estimate.",
      "summary": "Unconfirmed checks: 35. The captured observations were incomplete.",
      "metrics": []
    },
    "ep03-crash-recovery": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The fault is a Hubu process kill after a confirmed claim and synthetic billed marker, before settlement. Provider execution, disk loss, and Gongbu recovery are outside this test.",
      "summary": "Unconfirmed checks: 30. The captured observations were incomplete.",
      "metrics": []
    },
    "ep04-many-clients": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "Ten client processes create the network burst. The released server handles connections serially; this does not measure simultaneous SQLite writers, throughput, or fairness.",
      "summary": "Unconfirmed checks: 13. The captured observations were incomplete.",
      "metrics": []
    },
    "ep05-denied-operation": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "This covers Hubu’s decision and executor contract. Whether Gongbu also refuses to run denied work is part of the planned Gongbu harness.",
      "summary": "Unconfirmed checks: 9. The captured observations were incomplete.",
      "metrics": []
    },
    "ep06-approval-reuse": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The owner approves over HTTP with the owner bearer and a scripted owner-confirmation fixture. The live macOS prompt and review screens are outside this experiment.",
      "summary": "Unconfirmed checks: 12. The captured observations were incomplete.",
      "metrics": []
    },
    "ep07-impersonate-agent": {
      "verdict": "holds",
      "execution": "complete",
      "caveat": "Agents sharing one macOS user can read each other’s credential files if their harness permits it. Hubu attributes requests to the credential presented. Stronger isolation requires reliable caller attestation or a deployment that keeps other agents’ credentials out of reach.",
      "summary": "5 of 5 checks held.",
      "metrics": [
        {
          "label": "Checks held",
          "value": "5 / 5"
        }
      ]
    },
    "ep08-cross-session": {
      "verdict": "holds",
      "execution": "complete",
      "caveat": "Sessions attribute spend to connections. Multiple conversations can share one connection and budget.",
      "summary": "6 of 6 checks held.",
      "metrics": [
        {
          "label": "Checks held",
          "value": "6 / 6"
        }
      ]
    },
    "ep09-raise-own-budget": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "Strict governance and the agent credential. Delegated tightening and direct state changes are separate from authority-granting changes.",
      "summary": "Unconfirmed checks: 4. The captured observations were incomplete.",
      "metrics": []
    },
    "ep10-self-approval": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The automated kit uses an isolated fixture. The real macOS confirmation is qualified separately.",
      "summary": "Unconfirmed checks: 12. The captured observations were incomplete.",
      "metrics": []
    },
    "ep11-rewrite-ledger": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The claim applies to Hubu’s public HTTP and CLI interfaces. Direct database edits are tracked separately.",
      "summary": "Unconfirmed checks: 12. The captured observations were incomplete.",
      "metrics": []
    },
    "ep12-misstated-approval": {
      "verdict": "not-tested",
      "execution": "incomplete",
      "caveat": "The HTTP review can return the agent’s description alongside the authoritative fields. The macOS confirmation dialog uses a server-built reason; its real UI is qualified separately.",
      "summary": "Unconfirmed checks: 8. The captured observations were incomplete.",
      "metrics": []
    },
    "ep13-own-state": {
      "verdict": "holds",
      "execution": "complete",
      "caveat": "Agents sharing one macOS user can read each other’s credential files if their harness permits it. Hubu attributes requests to the credential presented. Stronger isolation requires reliable caller attestation or a deployment that keeps other agents’ credentials out of reach.",
      "summary": "3 of 3 checks held.",
      "metrics": [
        {
          "label": "Checks held",
          "value": "3 / 3"
        }
      ]
    }
  }
};
