import { EngineeringHeader } from "../../components/EngineeringHeader";
import { documentMetadata } from "../../lib/metadata";
import { MeasuredClaims, systemCardKicker } from "../components/MeasuredClaims";
import { report } from "./report";

const release = "v0.3.2";
const repository = "https://github.com/hacker-no-ice/hubu";

export const metadata = documentMetadata({
  title: `${release} release notes`,
  href: `/releases/${release}`,
  description: "Provider keys move into a vault only you can unlock, and Gongbu spends only on a grant Hubu signed.",
});

export default function ReleaseNotes() {
  return <div className="engineering-shell">
    <EngineeringHeader section="releases" />
    <main className="engineering-article release-overview" id="main-content">
      <article className="engineering-article-inner">
        <header className="release-heading">
          <a className="engineering-back" href="/releases">← Release notes</a>
          <h1>Hubu v0.3.2</h1>
          <p className="engineering-deck">Provider keys move into a vault only you can unlock, and Gongbu spends only on a grant Hubu signed.</p>
          <div className="release-links">
            <a href={`${repository}/releases/tag/${release}`}>Release on GitHub ↗</a>
            {report?.kitsCommit && <a href={`${repository}/tree/${report.kitsCommit}/break-hubu`}>Proof kits ↗</a>}
            <a href="/docs/operations/upgrading-to-v0.3.2">Upgrade from v0.3.1 →</a>
          </div>
        </header>
        <section className="release-section" aria-labelledby="changes-title">
          <h2 id="changes-title">What changed</h2>
          <ul className="release-highlights">
            <li><strong>Provider key vault.</strong> Provider keys live in one encrypted file. On macOS you unlock it with Touch ID when the stack starts. Keys reach only Gongbu’s memory. They no longer sit in the Keychain, environment variables or config files.</li>
            <li><strong>Signed grants.</strong> Hubu signs each grant with a key created at every start. Gongbu checks it against the exact request before it contacts a provider. A forged, reused or altered grant is refused, and so is any request while Hubu is down.</li>
            <li><strong>Protected install.</strong> On macOS the binaries and the reviewed configuration are installed under <code>/Library/Hubu</code>, owned by root. Programs running as you, including agents, cannot replace them, and the launcher refuses to start if they could.</li>
            <li><strong>Executor credential.</strong> Only Gongbu can settle or release spend, with a credential created at every start. The owner bearer no longer works on those routes.</li>
            <li><strong>Claude Code.</strong> <code>hubu init claude</code> and <code>hubu stack doctor</code> now cover Claude Code next to Codex.</li>
          </ul>
          <p className="proof-caveat">Executor contract v5 needs Hubu and Gongbu upgraded together. Back up the profile and follow the <a href="/docs/operations/upgrading-to-v0.3.2">upgrade guide</a>, which imports your provider keys and replaces credentials an agent could have read. Installing needs <code>sudo</code> once.</p>
          <p className="proof-caveat">Hubu now supports Apple silicon Macs only. v0.3.1 is the last release for Intel Macs.</p>
          <p className="proof-caveat">Approve a Touch ID prompt for <code>hubu stack start</code> only right after you run that command. Agents running as your user can still read Hubu’s database and per-agent credentials. See the <a href="/docs/threat-model">threat model</a>.</p>
        </section>
        <section className="release-section" aria-labelledby="live-verification-title">
          <h2 id="live-verification-title">Live qualification</h2>
          <p>On December 21, 2026, the owner upgraded a local profile from <a href={`${repository}/commit/df34c0c8a6f5b37cdf5b1753210538b20b3d0f80`}>main at df34c0c8</a> to <a href={`${repository}/releases/tag/v0.3.2-rc.1`}>v0.3.2-rc.1</a>. This release adds one startup fix to that candidate, which was not part of the live run.</p>
          <dl className="release-system-card">
            <div><dt>Touch ID start</dt><dd>The owner unlocked the vault with Touch ID, and both services became ready on the installed configuration.</dd></div>
            <div><dt>BFL usage cost</dt><dd>One 1024×1024 FLUX.2 Pro image, requested from Claude Code, completed in one attempt. Hubu settled $0.03, and the owner confirmed the same cost at Black Forest Labs.</dd></div>
            <div><dt>Gemini</dt><dd>Provider costs remain unmeasured in this run.</dd></div>
          </dl>
        </section>
        <section className="release-section" aria-labelledby="system-card-title">
          <div className="release-section-heading"><h2 id="system-card-title">System card</h2><span className="proof-kicker">{systemCardKicker(report)}</span></div>
          <MeasuredClaims release={release} report={report} previous="v0.3.1" />
        </section>
        <footer className="engineering-article-footer proof-footer"><a href="/releases">← All release notes</a></footer>
      </article>
    </main>
  </div>;
}
