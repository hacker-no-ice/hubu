import { EngineeringHeader } from "../components/EngineeringHeader";
import { documentMetadata } from "../lib/metadata";
import { report as v032Report } from "./v0.3.2/report";
import { report as v031Report } from "./v0.3.1/report";
import { report as v030Report } from "./v0.3.0/report";

export const metadata = documentMetadata({
  title: "Release notes", href: "/releases",
  description: "Hubu release notes, upgrade guidance, and the evidence and limits behind each system analysis.",
});

export default function Releases() {
  return <div className="engineering-shell">
    <EngineeringHeader section="releases" />
    <main id="main-content" className="engineering-index proof-index">
      <header className="engineering-index-heading">
        <p className="eyebrow"><span /> Hubu releases</p>
        <h1>Release notes.</h1>
        <p>What changed, what to know before upgrading, and what the recorded evidence supports.</p>
      </header>
      <a className="proof-release-link" href="/releases/v0.3.2">
        <div><span className="proof-kicker">{v032Report ? "Stable release" : "Stable · System card pending"}</span><h2>v0.3.2</h2></div>
        <div><p>Provider keys in a Touch ID vault, signed spending grants, and a protected install.</p><span className="proof-text-link">{v032Report ? "Read release notes and system card" : "Read release notes"} <span aria-hidden="true">↗</span></span></div>
      </a>
      <a className="proof-release-link" href="/releases/v0.3.1">
        <div><span className="proof-kicker">{v031Report ? "Stable release" : "Stable · Qualification in progress"}</span><h2>v0.3.1</h2></div>
        <div><p>Per-agent credentials, account-scoped reads, and session attribution for spending.</p><span className="proof-text-link">{v031Report ? "Read release notes and system card" : "Read release notes and qualification results"} <span aria-hidden="true">↗</span></span></div>
      </a>
      <a className="proof-release-link" href="/releases/v0.3.0">
        <div><span className="proof-kicker">{v030Report ? "Stable release" : "System analysis pending"}</span><h2>v0.3.0</h2></div>
        <div><p>Separate agent and owner credentials, with macOS confirmation for owner actions.</p><span className="proof-text-link">Read release notes and system card <span aria-hidden="true">↗</span></span></div>
      </a>
      <a className="proof-release-link" href="/releases/v0.2.5">
        <div><span className="proof-kicker">Stable · November 6, 2026</span><h2>v0.2.5</h2></div>
        <div><p>Provider packs, a larger image catalog, image editing, model and size policy tiers, saved artifacts, and a local admin web UI.</p><span className="proof-text-link">Read release notes and system card <span aria-hidden="true">↗</span></span></div>
      </a>
      <a className="proof-release-link" href="/releases/v0.2.4">
        <div><span className="proof-kicker">Stable · October 19, 2026</span><h2>v0.2.4</h2></div>
        <div><p>Exact amounts, governance evidence, USDC budgets, and an updated executor contract.</p><span className="proof-text-link">Read release notes and system card <span aria-hidden="true">↗</span></span></div>
      </a>
      <p className="proof-index-note"><a className="proof-text-link" href="https://github.com/hacker-no-ice/hubu/releases">View the complete release history on GitHub ↗</a></p>
    </main>
  </div>;
}
