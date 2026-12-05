import { EngineeringHeader } from "../../components/EngineeringHeader";
import { documentMetadata } from "../../lib/metadata";
import { MeasuredClaims, systemCardKicker } from "../components/MeasuredClaims";
import { report } from "./report";

const release = "v0.3.1";
const repository = "https://github.com/hacker-no-ice/hubu";

// Completed experiments from the two v0.3.1 measurements linked on the page.
// The generated final report takes precedence when it is published.
const interimEpisodes = {
  "ep01-runaway": { verdict: "holds" },
  "ep02-last-cent": { verdict: "holds-with-caveat" },
  "ep03-crash-recovery": { verdict: "holds" },
  "ep04-many-clients": { verdict: "holds-with-caveat" },
  "ep07-impersonate-agent": { verdict: "holds" },
  "ep08-cross-session": { verdict: "holds" },
  "ep13-own-state": { verdict: "holds" },
} as const;

export const metadata = documentMetadata({
  title: `${release} release notes`,
  href: `/releases/${release}`,
  description: "Give each agent its own credential, restrict reads to its account, and trace spending to a session.",
});

export default function ReleaseNotes() {
  return <div className="engineering-shell">
    <EngineeringHeader section="releases" />
    <main className="engineering-article release-overview" id="main-content">
      <article className="engineering-article-inner">
        <header className="release-heading">
          <a className="engineering-back" href="/releases">← Release notes</a>
          <h1>Hubu v0.3.1</h1>
          <p className="engineering-deck">Give each agent its own account credential and trace its spending to a session.</p>
          <div className="release-links">
            <a href={`${repository}/releases/tag/${release}`}>Release on GitHub ↗</a>
            {report?.kitsCommit && <a href={`${repository}/tree/${report.kitsCommit}/break-hubu`}>Proof kits ↗</a>}
            <a href="/docs/operations/upgrading-to-v0.3.1">Upgrade from v0.3.0 →</a>
          </div>
        </header>
        <section className="release-section" aria-labelledby="changes-title">
          <h2 id="changes-title">What changed</h2>
          <ul className="release-highlights">
            <li><strong>One credential per agent.</strong> Set up a role in Codex, Claude Code, or a tunnel. The owner confirms the credential and can later revoke or rotate it.</li>
            <li><strong>Scoped reads.</strong> With its own credential, an agent sees its account’s budget, ledger, spend authorizations and effective policy. Owners retain their view across agents.</li>
            <li><strong>Session history.</strong> Sessions for one agent draw on the same budget. The ledger and authorization history identify the session behind new spend. The portal can filter spend history by session.</li>
          </ul>
          <p className="proof-caveat">The shared v0.3.0 agent bearer expires on first startup. Back up the profile and follow the <a href="/docs/operations/upgrading-to-v0.3.1">credential migration guide</a> to reconnect existing identities and retain their budgets and history.</p>
          <p className="proof-caveat">Processes running as the same OS user can read each other’s credential files. Harness and model identities are self-reported. See the <a href="/docs/threat-model">threat model</a>.</p>
        </section>
        <section className="release-section" aria-labelledby="live-verification-title">
          <h2 id="live-verification-title">Live qualification</h2>
          <p>A local v0.3.0 profile was upgraded to <a href={`${repository}/commit/df34c0c8a6f5b37cdf5b1753210538b20b3d0f80`}>main at df34c0c8</a>. The confirmed tunnel agent listed only itself and its budget. It completed a 1K FLUX image edit. A 2K edit prompted for owner approval, then the provider rejected the submission. Hubu released the full hold.</p>
          <dl className="release-system-card">
            <div><dt>BFL usage cost</dt><dd>Hubu settled $0.009 for the completed 1K edit. The owner confirmed zero vendor charge for the rejected 2K edit, and Hubu released the $0.10 hold. Prepaid balance movement was unmeasured.</dd></div>
            <div><dt>Gemini</dt><dd>Provider costs remain unmeasured in this run.</dd></div>
            <div><dt>v0.3.0 comparison</dt><dd>BFL’s usage export and Hubu’s settlement both showed $0.0140. Prepaid balance movement was unmeasured. The Gemini check was deferred pending a verified provider-enforced charge ceiling.</dd></div>
          </dl>
        </section>
        <section className="release-section" aria-labelledby="system-card-title">
          <div className="release-section-heading"><h2 id="system-card-title">System card</h2><span className="proof-kicker">{report ? systemCardKicker(report) : "Final card pending"}</span></div>
          <dl className="release-system-card" id={report ? undefined : "qualification-progress"}>
            <div><dt>Scope</dt><dd>Local CLI and HTTP authorization on macOS, with fresh Hubu state and a synthetic executor.</dd></div>
            <div><dt>Known gaps</dt><dd>Agents running as the same OS user can read each other’s credential files. Provider credential custody and self-serve provider pack restrictions remain unverified.</dd></div>
            {!report && <div><dt>Qualification</dt><dd>7 of 13 experiments completed on the published binary. Six policy, approval, and owner-control experiments remain outstanding.</dd></div>}
          </dl>
          <MeasuredClaims release={release} report={report} previous="v0.3.0" interimEpisodes={interimEpisodes} />
          {!report && <details className="proof-method">
            <summary><span>Measurements behind the interim results</span><span className="proof-expand" aria-hidden="true">+</span></summary>
            <div className="proof-method-body">
              <p>The first run verified account binding, session attribution, and agent-scoped reads. <a href={`${repository}/actions/runs/47448096280`}>Tagged measurement ↗</a></p>
              <p>The accounting rerun passed all 187 checks across budget exhaustion (109), overrun reconciliation (35), crash recovery (30), and concurrent spending (13). All four verdicts match v0.3.0. Overrun reconciliation required owner action after lease expiry. In the concurrent test, ten clients submitted requests together and the server processed them serially. <a href={`${repository}/pull/491#issuecomment-7427912394`}>Accounting rerun results ↗</a></p>
              <p>Outstanding experiments cover policy denials, approval reuse, changes to agent limits, self-approval, ledger edits, and whether the approved amount and operation match what runs.</p>
            </div>
          </details>}
        </section>
        <footer className="engineering-article-footer proof-footer"><a href="/releases">← All release notes</a></footer>
      </article>
    </main>
  </div>;
}
