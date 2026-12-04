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
            {report && <a href={`${repository}/releases/tag/${release}`}>Release on GitHub ↗</a>}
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
          <div className="release-section-heading"><h2 id="system-card-title">System card</h2><span className="proof-kicker">{systemCardKicker(report)}</span></div>
          <MeasuredClaims release={release} report={report} previous="v0.3.0" />
        </section>
        <footer className="engineering-article-footer proof-footer"><a href="/releases">← All release notes</a></footer>
      </article>
    </main>
  </div>;
}
