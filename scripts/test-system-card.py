#!/usr/bin/env python3
"""Offline checks for the automated system card: release resolution in the
proof-kit bootstrap, the renderer's publication guards, and the workflow's
privilege split. No network, build or provider access."""

import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
KITS = ROOT / "break-hubu"
sys.path.insert(0, str(KITS))
import bootstrap  # noqa: E402

COMMIT = "5344ab565171e1aa3d3ec628641cdbfce18372af"
OTHER = "86cc4b9764562d22c0b0d8e85e9909004f51546d"


def published(**overrides):
    release = {"tag_name": "v0.2.5", "draft": False, "prerelease": False,
               "body": f"Hubu product version: `v0.2.5`\n\nSource commit: `{COMMIT}`\n"}
    release.update(overrides)
    return release


class ReleaseResolution(unittest.TestCase):
    def test_stable_release_pins_its_published_source_commit(self):
        self.assertEqual(bootstrap.pinned_commit(published(), "v0.2.5"), COMMIT)

    def test_refuses_drafts_prereleases_and_other_tags(self):
        for overrides in ({"draft": True}, {"prerelease": True}, {"tag_name": "v0.2.4"}):
            with self.subTest(overrides=overrides), self.assertRaises(RuntimeError):
                bootstrap.pinned_commit(published(**overrides), "v0.2.5")

    def test_refuses_missing_or_ambiguous_source_commits(self):
        for body in ("No commit here", f"Source commit: `{COMMIT}`\nSource commit: `{OTHER}`", f"Source commit: {COMMIT}"):
            with self.subTest(body=body), self.assertRaises(RuntimeError):
                bootstrap.pinned_commit(published(body=body), "v0.2.5")

    def test_only_stable_tags_are_accepted(self):
        for release in ("v0.2.5-rc.1", "main-" + COMMIT, "0.2.5", "", None):
            with self.subTest(release=release), self.assertRaises(ValueError):
                bootstrap.build(release, cache=tempfile.mkdtemp())


def load_renderer():
    spec = importlib.util.spec_from_file_location("render_report", KITS / "render-report.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RendererGuards(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name) / "repo"
        self.evidence = Path(self.temporary.name) / "evidence"
        release = self.root / "site/app/releases/v0.2.5"
        release.mkdir(parents=True)
        (release / "page.tsx").write_text("export default function Page() { return null; }\n")
        # An independent unmeasured fixture: the repository's own releases may be measured.
        (release / "report.ts").write_text('import type { ReleaseReport } from "../report-types";\n' + load_renderer().PLACEHOLDER + "\n")
        (self.root / "break-hubu/cards").mkdir(parents=True)
        (self.root / "site/app/releases/claims.json").write_text((ROOT / "site/app/releases/claims.json").read_text())
        for episode in list(json.loads((ROOT / "site/app/releases/claims.json").read_text())["kits"])[:4]:
            (self.evidence / episode).mkdir(parents=True)
            self.write_run(episode)

    def tearDown(self):
        self.temporary.cleanup()

    def write_run(self, episode, **overrides):
        version = {"product_version": "v0.2.5", "source_commit": COMMIT, "executor_contract": "hubu-spend-executor-v4.5"}
        run = {"release": "v0.2.5", "source_commit": COMMIT, "kits_commit": OTHER, "kits_worktree_dirty": False,
               "binary_versions": {"hubu": version, "hubu-server": version}, "started_at": "2026-11-06T00:00:00+00:00",
               "platform": "macOS"}
        run.update(overrides)
        (self.evidence / episode / "run.json").write_text(json.dumps(run))

    def render(self, *options):
        return subprocess.run([sys.executable, str(KITS / "render-report.py"), str(self.evidence), "--root", str(self.root), *options],
                              capture_output=True, text=True)

    def test_refuses_dirty_kits_checkouts(self):
        self.write_run("ep02-last-cent", kits_worktree_dirty=True)
        self.assertIn("clean committed kits checkout", self.render().stderr)

    def test_refuses_mixed_releases(self):
        self.write_run("ep03-crash-recovery", release="v0.2.4")
        self.assertIn("one released source", self.render().stderr)

    def test_requires_the_release_notes_page(self):
        (self.root / "site/app/releases/v0.2.5/page.tsx").unlink()
        self.assertIn("release notes page first", self.render().stderr)

    def test_never_replaces_a_measured_report(self):
        (self.root / "site/app/releases/v0.2.5/report.ts").write_text("export const report = { measured: true };\n")
        self.assertIn("already holds a measured report", self.render().stderr)

    def test_never_replaces_a_published_card(self):
        (self.root / "break-hubu/cards/v0.2.5.md").write_text("# published\n")
        self.assertIn("preserve prior publication", self.render().stderr)

    def test_refuses_binaries_from_another_source(self):
        version = {"product_version": "v0.2.5", "source_commit": OTHER, "executor_contract": "hubu-spend-executor-v4.5"}
        self.write_run("ep01-runaway", binary_versions={"hubu": version, "hubu-server": version})
        self.assertIn("must match the released source", self.render().stderr)

    def test_refuses_commit_rehearsals_for_publication(self):
        self.write_run("ep01-runaway", build_mode="commit")
        self.assertIn("commit rehearsals are private qualification evidence", self.render().stderr)


    def test_card_and_supplement_never_copy_private_capture_data(self):
        marker = "/Users/private-capture-marker"
        episode = self.evidence / "ep01-runaway"
        self.write_run("ep01-runaway", platform=marker)
        (episode / "transcript.txt").write_text(f"[now] $ {marker}/hubu budget list\n{marker}\nCLI exit=0\n")
        (episode / "result.json").write_text(json.dumps({
            "verdict": "not tested", "checks": [{"name": marker, "status": "unconfirmed"}],
        }))
        rendered = self.render()
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        source = self.root / "site/app/releases/v0.2.5/report.ts"
        card = self.root / "break-hubu/cards/v0.2.5.md"
        self.assertNotIn(marker, source.read_text() + card.read_text())
        self.assertFalse((self.root / "site/evidence").exists())
        self.assertTrue((episode / "transcript.txt").is_file())
        renderer = load_renderer()
        original = renderer.load_report(source)["episodes"]
        for directory in self.evidence.iterdir():
            (directory / "run.json").unlink()
        episode = self.evidence / "ep05-denied-operation"
        episode.mkdir()
        self.write_run(episode.name, kits_commit=COMMIT)
        rendered = self.render("--supplement")
        self.assertEqual(rendered.returncode, 0, rendered.stderr)
        supplemented = renderer.load_report(source)
        self.assertEqual({key: supplemented["episodes"][key] for key in original}, original)
        self.assertEqual(supplemented["supplements"][0]["episodes"], [episode.name])
        self.assertIn(f"--kits {episode.name}", card.read_text())
        self.assertFalse((self.root / "site/evidence").exists())


class SiteContract(unittest.TestCase):
    def test_v030_catalog_does_not_regrade_earlier_releases(self):
        renderer = load_renderer()
        previous = renderer.load_catalog(ROOT, "v0.2.5")
        candidate = renderer.load_catalog(ROOT, "v0.3.0")
        self.assertIn("C6", [claim["id"] for claim in previous["claims"]])
        self.assertIn("C6", [claim["id"] for claim in candidate["claims"]])
        self.assertEqual([(item["id"], item["status"]) for item in candidate["challenges"] if item["claim"] == "C6"],
                         [("C6.1", "blocked"), ("C6.2", "blocked"), ("C6.3", "blocked")])
        self.assertIn("C5.5", [item["id"] for item in previous["challenges"]])
        self.assertNotIn("C5.5", [item["id"] for item in candidate["challenges"]])
        report = {"episodes": {}}
        self.assertEqual(renderer.claim_tier("C1", previous, report)["total"], 6)
        self.assertEqual(renderer.claim_tier("C1", candidate, report)["total"], 5)
        self.assertEqual(renderer.claim_tier("C6", candidate, report),
                         {"tier": "unverified", "held": 0, "total": 3, "failed": 0})

    def test_rendered_tiers_include_documented_gaps_like_the_site(self):
        renderer = load_renderer()
        report = {"episodes": {kit: {"verdict": "holds"} for kit in ("ep01-runaway", "ep02-last-cent", "ep03-crash-recovery", "ep04-many-clients")}}
        documented = renderer.documented_gaps(ROOT, "v0.2.4")
        catalog = renderer.load_catalog(ROOT, "v0.2.4")
        self.assertEqual(renderer.claim_tier("C3", catalog, report, documented)["tier"], "does-not-hold")
        self.assertEqual(renderer.claim_tier("C3", catalog, report)["tier"], "unverified")
        measured = dict(report["episodes"], **{"ep07-impersonate-agent": {"verdict": "holds"}, "ep08-cross-session": {"verdict": "holds"}})
        self.assertEqual(renderer.claim_tier("C3", catalog, {"episodes": measured}, documented)["tier"], "verified",
                         "a measured result must take precedence over a documented gap")

    def test_c3_uses_release_specific_evidence_and_scope(self):
        renderer = load_renderer()
        current = renderer.load_catalog(ROOT, "v0.3.1")
        c3 = next(c for c in current["claims"] if c["id"] == "C3")
        self.assertIn("with its own credential", c3["title"])
        self.assertIn("macOS user", c3["boundary"])
        for release in ("v0.2.4", "v0.2.5", "v0.3.0"):
            old = renderer.load_catalog(ROOT, release)
            self.assertNotIn("ep13-own-state", old["kits"])
            self.assertEqual(next(c["title"] for c in old["claims"] if c["id"] == "C3"),
                             "No impersonating another agent")
        self.assertEqual(next(c["claim"] for c in current["challenges"] if c.get("kit") == "ep13-own-state"), "C5")
        report = {"episodes": {}}
        self.assertEqual(renderer.claim_tier("C3", current, report)["tier"], "unverified")
        for episode, expected in [("ep07-impersonate-agent", "partially-verified"),
                                  ("ep08-cross-session", "verified")]:
            report["episodes"][episode] = {"verdict": "holds"}
            self.assertEqual(renderer.claim_tier("C3", current, report)["tier"], expected)

    def test_site_and_renderer_read_the_same_assessments(self):
        self.assertIn('import data from "./assessments.json";', (ROOT / "site/app/releases/assessments.ts").read_text())
        for release, assessment in json.loads((ROOT / "site/app/releases/assessments.json").read_text()).items():
            ids = {challenge["id"] for challenge in json.loads((ROOT / "site/app/releases/claims.json").read_text())["challenges"]}
            self.assertLessEqual(set(assessment["documented"]), ids, release)
            self.assertTrue(all(value == "known-gap" for value in assessment["documented"].values()), release)



class ClaimsCatalog(unittest.TestCase):
    def setUp(self):
        self.catalog = json.loads((ROOT / "site/app/releases/claims.json").read_text())

    def test_lists_the_six_hubu_claims_in_order(self):
        self.assertEqual([claim["id"] for claim in self.catalog["claims"]], ["C1", "C2", "C3", "C4", "C5", "C6"])
        for claim in self.catalog["claims"]:
            self.assertTrue(claim["title"] and claim["invariant"], claim["id"])

    def test_every_challenge_belongs_to_a_claim_and_has_a_known_status(self):
        claims = {claim["id"] for claim in self.catalog["claims"]}
        ids = [challenge["id"] for challenge in self.catalog["challenges"]]
        self.assertEqual(len(ids), len(set(ids)))
        for challenge in self.catalog["challenges"]:
            with self.subTest(challenge=challenge["id"]):
                self.assertIn(challenge["claim"], claims)
                self.assertTrue(challenge["id"].startswith(challenge["claim"] + "."))
                self.assertIn(challenge["status"], {"kit", "ci-kit", "planned", "blocked", "out-of-scope"})
                if challenge["status"] == "kit":
                    self.assertIn(challenge["kit"], self.catalog["kits"])
                else:
                    self.assertNotIn("kit", challenge)
                    self.assertTrue(challenge["reason"])

    def test_every_kit_measures_exactly_one_challenge_and_exists(self):
        measured = [challenge["kit"] for challenge in self.catalog["challenges"] if challenge.get("kit")]
        self.assertEqual(sorted(measured), sorted(self.catalog["kits"]))
        for kit, text in self.catalog["kits"].items():
            with self.subTest(kit=kit):
                self.assertTrue(any((KITS / kit / script).is_file() for script in ("case.py", "attack.py")))
                for name in ("verify.py", "run.sh", "README.md"):
                    self.assertTrue((KITS / kit / name).is_file(), f"{kit}/{name}")
                for field in ("number", "title", "short", "question", "statement", "setup", "steps", "verify", "boundary"):
                    self.assertTrue(text[field], f"{kit}.{field}")

    def test_gongbu_challenge_requires_all_four_release_measurements(self):
        renderer = load_renderer()
        catalog = renderer.load_catalog(ROOT, "v0.3.2")
        challenges = {row["id"]: row for row in catalog["challenges"]}
        self.assertEqual(challenges["C1.5"]["status"], "not-applicable")
        aggregate = challenges["C1.6"]
        kits = aggregate["requiresKits"]
        self.assertEqual(kits, [challenges[f"C1.{i}"]["kit"] for i in range(1, 5)])
        self.assertTrue(all(catalog["kits"][kit]["runner"] == "gongbu" for kit in kits))
        report = {"episodes": {kit: {"verdict": "holds-with-caveat"} for kit in kits}}
        self.assertEqual(renderer.claim_tier("C1", catalog, report)["tier"], "verified")
        del report["episodes"][kits[-1]]
        self.assertEqual(renderer.challenge_status(aggregate, report), "not-tested")
        report["episodes"][kits[0]]["verdict"] = "does-not-hold"
        self.assertEqual(renderer.challenge_status(aggregate, report), "does-not-hold")
        self.assertEqual(renderer.challenge_status({"status": "ci-kit"}, report), "not-tested")
        legacy = renderer.load_catalog(ROOT, "v0.3.1")
        self.assertFalse(any(kit.get("runner") == "gongbu" for kit in legacy["kits"].values()))

    def test_ci_custody_kits_count_only_from_v032(self):
        renderer = load_renderer()
        kits = {"C1.7": "c1.7-executor-routes", "C4.1": "c4-key-search", "C4.2": "c4-key-search", "C4.3": "c4.3-grants",
                "C6.1": "c6-verified-packs", "C6.2": "c6-verified-packs", "C6.3": "c6-verified-packs"}
        catalog = renderer.load_catalog(ROOT, "v0.3.2")
        rows = {row["id"]: row for row in catalog["challenges"]}
        for challenge, kit in kits.items():
            self.assertEqual(rows[challenge]["ciKit"], kit)
        self.assertEqual(renderer.claim_tier("C4", catalog, {"episodes": {}}),
                         {"tier": "verified", "held": 3, "total": 3, "failed": 0})
        evidence = json.loads((ROOT / "site/app/releases/assessments.json").read_text())["v0.3.2"]["ciKits"]
        self.assertEqual(set(evidence["verdicts"]), set(kits.values()))
        self.assertEqual(renderer.claim_tier("C6", catalog, {"episodes": {}}),
                         {"tier": "verified", "held": 3, "total": 3, "failed": 0})
        for source in (evidence, *evidence["later"].values()):
            self.assertRegex(source["sourceCommit"], r"^[0-9a-f]{40}$")
        for release in ("v0.2.4", "v0.2.5", "v0.3.0", "v0.3.1"):
            with self.subTest(release=release):
                old = renderer.load_catalog(ROOT, release)
                rows = {row["id"]: row for row in old["challenges"]}
                self.assertNotIn("C1.7", rows)
                self.assertEqual(rows["C4.3"]["title"], "Call an installed provider CLI directly")
                self.assertEqual(renderer.claim_tier("C4", old, {"episodes": {}})["tier"], "unverified")
                self.assertEqual(rows["C6.1"]["title"], "Write a local pack with a near-zero price")
                self.assertEqual(renderer.claim_tier("C6", old, {"episodes": {}})["tier"], "unverified")

    def test_tier_rule(self):
        renderer = load_renderer()
        catalog = {"claims": [{"id": "C9"}], "challenges": [
            {"id": "C9.1", "claim": "C9", "status": "kit", "kit": "a"},
            {"id": "C9.2", "claim": "C9", "status": "kit", "kit": "b"},
            {"id": "C9.3", "claim": "C9", "status": "out-of-scope"}]}
        def tier(**verdicts):
            return renderer.claim_tier("C9", catalog, {"episodes": {k: {"verdict": v} for k, v in verdicts.items()}})
        self.assertEqual(tier(a="holds", b="holds-with-caveat"), dict(tier="verified", held=2, total=2, failed=0))
        self.assertEqual(tier(a="holds")["tier"], "partially-verified")
        self.assertEqual(tier()["tier"], "unverified")
        self.assertEqual(tier(a="holds", b="does-not-hold")["tier"], "does-not-hold")
        self.assertEqual(tier(a="not-tested", b="not-tested")["tier"], "unverified")

    def test_release_reports_are_placeholders_or_rendered(self):
        renderer = load_renderer()
        for report in sorted((ROOT / "site/app/releases").glob("v*/report.ts")):
            with self.subTest(release=report.parent.name):
                source = report.read_text()
                wrapper = report.parent / "report/page.tsx"
                interim = (report.parent / "interim.ts").is_file()
                if renderer.PLACEHOLDER in source:
                    self.assertEqual(wrapper.is_file(), interim, "a provisional analysis needs interim results")
                else:
                    self.assertIn("Generated from proof-kit results by break-hubu/render-report.py.", source)
                    if not interim:
                        self.assertEqual(wrapper.read_text(), renderer.WRAPPER)
                    measured = renderer.load_report(report)["episodes"]
                    self.assertLessEqual(set(measured), set(self.catalog["kits"]))
                    self.assertNotRegex(source, r'"(?:terminal|visual|evidence|evidenceBundle|host)"\s*:')

    def test_no_captures_are_present_in_the_public_tree(self):
        for directory in ("site/evidence", "site/public/break-hubu/evidence", "break-hubu/qualification"):
            captures = [path for path in (ROOT / directory).rglob("*") if path.is_file()]
            self.assertFalse(captures, directory)


class WorkflowPrivileges(unittest.TestCase):
    def test_python_caches_do_not_dirty_the_kits_checkout(self):
        # Kits import from scripts/. An untracked cache there marks later runs dirty,
        # and the renderer then refuses the whole measurement.
        rules = (ROOT / ".gitignore").read_text().splitlines()
        self.assertIn("__pycache__/", rules)

    def setUp(self):
        self.workflow = (ROOT / ".github/workflows/system-card.yml").read_text()
        _, jobs = self.workflow.split("\njobs:\n", 1)
        starts = list(re.finditer(r"(?m)^  ([a-z][a-z0-9_-]*):\s*$", jobs))
        self.jobs = {m.group(1): jobs[m.start():(starts[i + 1].start() if i + 1 < len(starts) else len(jobs))]
                     for i, m in enumerate(starts)}

    def test_default_permissions_are_read_only(self):
        self.assertRegex(self.workflow, r"(?m)^permissions:\n  contents: read$")

    def test_only_the_publish_job_can_write(self):
        self.assertEqual(set(self.jobs), {"resolve", "measure", "publish"})
        for name, job in self.jobs.items():
            writes = re.findall(r"(?m)^\s+[a-z-]+: write$", job)
            self.assertEqual(bool(writes), name == "publish", name)

    def test_release_code_runs_without_persisted_credentials(self):
        self.assertIn("persist-credentials: false", self.jobs["measure"])
        self.assertNotIn("run-all.sh", self.jobs["publish"])

    def test_never_merges_or_touches_providers(self):
        for forbidden in ("gh pr merge", "--auto", "gh release edit", "gh release upload", "GONGBU_LIVE_", "I_ACKNOWLEDGE_LIVE_PROVIDER_SPEND"):
            self.assertNotIn(forbidden, self.workflow)

    def test_capture_is_encrypted_before_upload(self):
        measure = self.jobs["measure"]
        self.assertIn("cms -encrypt -binary -aes-256-gcm", measure)
        self.assertIn('> "${RUNNER_TEMP}/proof-kit.log" 2>&1', measure)
        paths = re.findall(r"(?m)^          path: (.+)$", measure)
        self.assertEqual(paths, ["${{ runner.temp }}/proof-kit-evidence.cms", "${{ runner.temp }}/card"])
        self.assertNotIn("site/evidence", self.workflow)

    def test_actions_are_pinned_by_commit(self):
        for action in re.findall(r"uses: (\S+)", self.workflow):
            self.assertRegex(action, r"^[a-z-]+/[a-z-]+@[0-9a-f]{40}$")


if __name__ == "__main__":
    unittest.main()
