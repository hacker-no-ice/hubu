import { EngineeringHeader } from "../../../components/EngineeringHeader";
import { ClaimDetails } from "../../components/MeasuredClaims";
import { analysisMetadata, ReleaseAnalysis } from "../../components/ReleaseAnalysis";
import { interimEpisodes } from "../interim";
import { report } from "../report";

const release = "v0.3.1";
const repository = "https://github.com/hacker-no-ice/hubu";
export const metadata = analysisMetadata(release);

export default function ReleaseAnalysisPage() {
  if (report) return <ReleaseAnalysis report={report} />;

  return <div className="engineering-shell">
    <EngineeringHeader section="releases" />
    <main id="main-content" className="engineering-article proof-report">
      <article className="engineering-article-inner">
        <header className="proof-heading">
          <a className="engineering-back" href="/releases/v0.3.1#system-card-title">← v0.3.1 system card</a>
          <p className="proof-kicker">Interim analysis</p>
          <h1>v0.3.1 system analysis</h1>
          <p className="engineering-deck">7 of 13 experiments completed on the published release. Six policy, approval, and owner-control experiments still need complete results.</p>
        </header>
        <section className="release-section" aria-labelledby="measurement-title">
          <h2 id="measurement-title">What was measured</h2>
          <dl className="release-system-card">
            <div><dt>Scope</dt><dd>Both measurements exercised the released CLI and HTTP server on macOS with fresh Hubu state and a synthetic executor. The results cover Hubu’s ledger and authorization records. <a href={`${repository}/commit/a116c9895bac684f3121c56602553ccb9c344d93`}>Released source ↗</a></dd></div>
            <div><dt>Agent identity</dt><dd>The tagged run verified account binding, session attribution, and scoped reads. <a href={`${repository}/actions/runs/47448096280`}>Tagged measurement ↗</a></dd></div>
            <div><dt>Budget accounting</dt><dd>The rerun passed all 187 checks across four experiments. All four verdicts match v0.3.0. <a href={`${repository}/pull/491#issuecomment-7427912394`}>Accounting rerun results ↗</a> · <a href="/releases/v0.3.0/report">Previous analysis</a></dd></div>
          </dl>
        </section>
        <section className="proof-overview" aria-labelledby="results-title">
          <h2 id="results-title">Claims and results</h2>
          <p className="release-scope-note">A claim is verified when all its in-scope challenges hold. Planned and incomplete checks stay in the count, and a failed challenge means the claim does not hold.</p>
          <ClaimDetails release={release} episodes={interimEpisodes} />
        </section>
        <footer className="engineering-article-footer proof-footer"><a href="/releases/v0.3.1#system-card-title">← v0.3.1 system card</a></footer>
      </article>
    </main>
  </div>;
}
