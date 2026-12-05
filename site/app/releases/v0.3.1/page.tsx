import { EngineeringHeader } from "../../components/EngineeringHeader";
import { documentMetadata } from "../../lib/metadata";
import { MeasuredClaims, systemCardKicker } from "../components/MeasuredClaims";
import { report } from "./report";

const release = "v0.3.1";
const repository = "https://github.com/hacker-no-ice/hubu";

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
          <table className="claim-challenges">
            <caption>Ledger against provider evidence</caption>
            <thead><tr><th>Build and provider</th><th>Hubu</th><th>Provider evidence</th></tr></thead>
            <tbody>
              <tr><th scope="row">v0.3.1 qualification · BFL 1K edit</th><td>$0.009 settled</td><td>Image delivered. Prepaid balance movement unmeasured.</td></tr>
              <tr><th scope="row">v0.3.1 qualification · BFL 2K edit</th><td>$0.10 hold released</td><td>Owner confirmed zero vendor charge.</td></tr>
              <tr><th scope="row">v0.3.1 qualification · Gemini</th><td colSpan={2}>Unmeasured in this run.</td></tr>
              <tr><th scope="row">v0.3.0 · BFL</th><td>$0.0140 settled</td><td>Usage export showed $0.0140. Prepaid balance movement unmeasured.</td></tr>
              <tr><th scope="row">v0.3.0 · Gemini</th><td colSpan={2}>Deferred pending a verified provider-enforced charge ceiling.</td></tr>
            </tbody>
          </table>
        </section>
        <section className="release-section" aria-labelledby="system-card-title">
          <div className="release-section-heading"><h2 id="system-card-title">System card</h2><span className="proof-kicker">{report ? systemCardKicker(report) : "Final card pending"}</span></div>
          {report ? <MeasuredClaims release={release} report={report} previous="v0.3.0" /> : (
            <div id="qualification-progress">
              <p><strong>7 of 13 experiments completed</strong> across two measurements of the published v0.3.1 binary. Six still need complete results. They cover policy denials, approval reuse, changes to agent limits, self-approval, ledger edits, and whether the approved amount and operation match what runs.</p>
              <p>In the first run, an agent using its own credential could spend only from its own budget. Sessions belonging to the same agent shared that budget, and each posting identified its session. The scoped-read experiment also held. <a href={`${repository}/actions/runs/47448096280`}>Tagged measurement ↗</a></p>
              <table className="claim-challenges">
                <caption>Budget accounting on v0.3.1 with the updated proof kits</caption>
                <thead><tr><th scope="col">Experiment</th><th scope="col">Result</th><th scope="col">Checks passed</th></tr></thead>
                <tbody>
                  <tr><th scope="row">Budget exhaustion</th><td>Holds</td><td>109 of 109</td></tr>
                  <tr><th scope="row">Overrun reconciliation</th><td>Holds with caveat. The owner reconciled the charge after the lease expired.</td><td>35 of 35</td></tr>
                  <tr><th scope="row">Crash recovery</th><td>Holds</td><td>30 of 30</td></tr>
                  <tr><th scope="row">Concurrent spending</th><td>Holds with caveat. Ten clients submitted requests together. The server processed them serially.</td><td>13 of 13</td></tr>
                </tbody>
              </table>
              <p>All four accounting verdicts match v0.3.0. The rerun used per-agent credentials and synthetic executor receipts for all 187 checks. <a href={`${repository}/pull/491#issuecomment-7427912394`}>Accounting rerun results ↗</a> · <a href="/releases/v0.3.0/report">v0.3.0 system card</a></p>
            </div>
          )}
        </section>
        <footer className="engineering-article-footer proof-footer"><a href="/releases">← All release notes</a></footer>
      </article>
    </main>
  </div>;
}
