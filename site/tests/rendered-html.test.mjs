import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { access, readdir, readFile } from "node:fs/promises";
import test from "node:test";
import { waitForRevision } from "../scripts/verify-production-revision.mjs";

async function render(pathname = "/", origin = "http://localhost") {
  const workerUrl = new URL("../dist/server/index.js", import.meta.url);
  workerUrl.searchParams.set("test", `${process.pid}-${Date.now()}-${origin}-${pathname}`);
  const { default: worker } = await import(workerUrl.href);
  return worker.fetch(new Request(new URL(pathname, origin), { headers: { accept: "text/html" } }), {
    ASSETS: { fetch: async () => new Response("Not found", { status: 404 }) },
  }, { waitUntil() {}, passThroughOnException() {} });
}

test("server-renders the Hubu documentation home", async () => {
  const response = await render();
  assert.equal(response.status, 200);
  assert.equal(
    response.headers.get("x-hubustack-revision"),
    process.env.HUBUSTACK_SOURCE_REVISION ?? "local",
  );
  const html = await response.text();
  assert.match(html, /Governed spend/);
  assert.match(html, /Hubu governs AI-agent spend/);
  assert.match(html, /Gongbu executes only Hubu-authorized provider work/);
  assert.match(html, /Agents get a budget, never your keys\./);
  assert.doesNotMatch(html, /The ecosystem they form is the product/);
  assert.match(html, /Create a live profile/);
  assert.match(html, /hubu stack start/);
  assert.match(html, /hubu register agent --name image-agent --version local-dev/);
  assert.match(html, /hubu policy apply --path policies\/creative-tiers\.yaml/);
  assert.match(html, /Plug into your harness/);
  assert.doesNotMatch(html, /Hubu gives humans|v4\.2|One command from profile to running|MANAGED LIFECYCLE/);
  assert.doesNotMatch(html, /authorize → execute → submit/);
  assert.equal(html.match(/src="\/brand\/hubu-wordmark\.svg"/g)?.length, 2);
  assert.match(html, /alt="Hubu"/);
  assert.match(html, /aria-label="Hubu home"/);
  assert.match(html, /og-wordmark\.png/);
  assert.match(html, /https:\/\/hubustack\.dev\/og-wordmark\.png/);
  assert.doesNotMatch(html, /not on main yet/i);
  assert.doesNotMatch(html, /codex-preview|react-loading-skeleton/i);
});

test("release notes lead from the landing page to one concise stable release and its analysis", async () => {
  const [home, indexResponse, overviewResponse, docs, blog, sitemap] = await Promise.all([
    render().then((response) => response.text()),
    render("/releases"),
    render("/releases/v0.2.4"),
    render("/docs/overview").then((response) => response.text()),
    render("/blogs").then((response) => response.text()),
    readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8"),
  ]);
  assert.equal(indexResponse.status, 200);
  assert.equal(overviewResponse.status, 200);
  const index = await indexResponse.text();
  const overview = await overviewResponse.text();
  const header = home.match(/<header\b[^>]*>[\s\S]*?<\/header>/)?.[0];
  const hero = home.match(/<section class="hero[^"]*">[\s\S]*?<\/section>/)?.[0];
  assert.ok(header);
  assert.ok(hero);
  assert.match(header, /class="header-version" href="\/releases\/v0\.3\.2" aria-label="Read Hubu v0\.3\.2 release notes and system card"/);
  assert.match(header, /v0\.3\.2 <span aria-hidden="true">↗<\/span>/);
  assert.match(header, /<a class="nl nrow" href="\/releases\/v0\.3\.2"><span class="nmeta"><em class="ntag latest">v0\.3\.2<\/em><time dateTime="2026-12-21">Dec 21, 2026<\/time>/i);
  assert.doesNotMatch(header, /v0\.3\.0-rc\.1/);
  assert.doesNotMatch(header, /\/ docs/);
  assert.doesNotMatch(hero, /v0\.2\.[45]|v0\.3\.0|hero-version/);
  for (const html of [home, index, overview, docs, blog]) {
    assert.match(html, /href="\/releases"/);
    assert.doesNotMatch(html, /Break Hubu|href="\/break-hubu"|linear\.app|HUB-\d+/);
  }
  assert.match(index, /href="\/releases\/v0.2.5"/);
  assert.match(index, /href="\/releases\/v0.2.4"/);
  assert.match(index, /href="\/releases\/v0\.3\.0"/);
  assert.ok(index.indexOf('href="/releases/v0.2.5"') < index.indexOf('href="/releases/v0.2.4"'));
  assert.doesNotMatch(index, /href="\/releases\/v0\.2\.[0-3]/);
  assert.match(overview, /What changed/);
  assert.match(overview, /System card/);
  assert.match(overview, /synthetic executor and fixed USD budgets/);
  assert.match(overview, /CHANGELOG\.md#v024--2026-10-19/);
  assert.match(overview, /href="\/docs\/operations\/upgrading-to-v0.2.4"/);
  assert.match(overview, /Storage migrations are one-way/);
  assert.match(overview, /USDC, governance queries, Gongbu/);
  assert.match(overview, /Wallet rails remain USD-only/);
  assert.match(overview, /Agent accounts aren’t bound to a runtime/);
  assert.match(overview, /normal bearer can change budgets and policies/);
  assert.match(overview, /href="\/releases\/v0.2.4\/report"/);
  assert.ok(overview.indexOf('id="changes-title"') < overview.indexOf('id="system-card-title"'));
  assert.doesNotMatch(overview, /<svg|Captured terminal excerpt/);
  for (const path of ["/releases", "/releases/v0.2.5", "/releases/v0.2.4", "/releases/v0.2.4/report"]) {
    assert.ok(sitemap.includes(`https://hubustack.dev${path}</loc>`));
  }
  assert.doesNotMatch(sitemap, /\/break-hubu/);
  assert.match(index, /href="https:\/\/hubustack.dev\/releases"/);
  assert.match(overview, /href="https:\/\/hubustack.dev\/releases\/v0.2.4"/);
  for (const path of ["/break-hubu", "/break-hubu/v0.2.4", "/releases/v0.2.3"]) {
    assert.equal((await render(path)).status, 404);
  }
});

test("the mascot history links the governed variations before the evolution article", async () => {
  const response = await render("/mascot");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1>How Marty evolved\.<\/h1>/);
  for (const src of ["/demos/local-stack/concepts-builtin.png", "/brand/hubu-mascot.png", "/demos/local-stack/mascot-flux-ledger.jpg", "/demos/local-stack/mascot-gemini-blocked.jpg", "/brand/hubu-mascot-evolved.jpg"]) {
    assert.ok(html.includes(`src="${src}"`), src);
  }
  const variations = html.indexOf('href="/demos/local-stack#mascot-gallery"');
  const article = html.indexOf('href="https://x.com/hacker_no_ice/status/2118507555794374942"');
  assert.ok(variations > 0 && article > variations);
  const play = html.indexOf('href="/mascot/rogue-protocol/"');
  assert.ok(play > html.indexOf('src="/brand/hubu-mascot-evolved.jpg"') && play < article);
  assert.match(html, /href="https:\/\/hubustack.dev\/mascot"/);
  const sitemap = await readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8");
  assert.ok(sitemap.includes("https://hubustack.dev/mascot</loc>"));
});

test("Marty's handheld serves the released cartridge with its touch controls", async () => {
  const root = new URL("../dist/client/mascot/rogue-protocol/", import.meta.url);
  const [release, game] = await Promise.all([
    readFile(new URL("../content/marty/release-v1.html", import.meta.url), "utf8"),
    readFile(new URL("index.html", root), "utf8"),
  ]);
  // Official public v1.0.0. The tail contains the native touch UI, inline
  // JavaScript, WebAssembly, ROM bytes, and battery-save handling.
  assert.equal(createHash("sha256").update(release).digest("hex"), "6bfcf9737b7bdf368b5b78721356df249ab0a4dba4d0b7c353425e07c097523f");
  const controllerStart = release.indexOf('<div id="controller">');
  assert.ok(controllerStart > 0);
  const browserAudio = await readFile(new URL("../content/marty/browser-audio.js", import.meta.url), "utf8");
  assert.ok(game.includes(browserAudio));
  assert.ok(game.includes("this.audio = new BrowserAudio(module, this.e);"));
  const originalRuntime = game.replace("\n" + browserAudio, "")
    .replace("this.audio = new BrowserAudio(module, this.e);", "this.audio = new Audio(module, this.e);");
  assert.ok(originalRuntime.endsWith(release.slice(controllerStart)), "original mobile controls and runtime changed");
  assert.equal(game.match(/<canvas id="mainCanvas"/g)?.length, 1);
  assert.match(game, /<link rel="stylesheet" href="\.\/handheld\.css">/);
  assert.match(game, /<script\b[^>]*src="\.\/handheld\.js"/);
  await Promise.all(["handheld.css", "handheld.js"].map((name) => access(new URL(name, root))));
  const legend = game.match(/<dl\b[^>]*aria-label="Keyboard controls"[^>]*>([\s\S]*?)<\/dl>/)?.[1];
  assert.ok(legend, "keyboard controls must be part of the hosted page");
  for (const key of ["W", "A", "S", "D", "J", "K", "Enter", "Shift"]) {
    assert.ok(legend.includes(`>${key}</kbd>`), `missing keycap ${key}`);
  }
});

test("v0.2.5 release notes summarize the release and its upgrade", async () => {
  const response = await render("/releases/v0.2.5");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1>Hubu v0.2.5<\/h1>/);
  assert.match(html, /CHANGELOG\.md#v025--2026-11-06/);
  assert.match(html, /href="\/docs\/operations\/upgrading-to-v0.2.5"/);
  assert.match(html, /drain unfinished Gongbu work/);
  assert.ok(html.indexOf('id="changes-title"') < html.indexOf('id="system-card-title"'));
  assert.match(html, /No live provider calls/);
  assert.match(html, /Agent accounts aren’t bound to a runtime/);
  assert.match(html, /normal bearer can change budgets and policies/);
  assert.match(html, /href="https:\/\/hubustack.dev\/releases\/v0.2.5"/);
  assert.doesNotMatch(html, /Break Hubu|linear\.app|HUB-\d+/);
});

test("operators can find the v0.3.2 vault migration from stack management", async () => {
  const management = await render("/docs/operations/managing-a-stack");
  const path = "/docs/operations/upgrading-to-v0.3.2";
  assert.ok((await management.text()).includes(`href="${path}"`));
  const response = await render(path);
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /install-managed-stack\.py --upgrade \\/);
  assert.match(html, /Touch ID by default/);
  assert.match(html, /--upgrade --passphrase/);
  assert.match(html, /provider-keys\.v1\.enclave/);
  assert.match(html, /hubu stack start/);
  assert.match(html, /state\/credentials\/gongbu\/hubu-executor/);
  assert.match(html, /Hubu owner bearer/);
  assert.match(html, /Keychain Access/);
  assert.match(html, /init claude --agent ROLE/);
  assert.match(html, /claude_config_not_current/);
});

test("v0.3.1 release notes link the credential migration and distinguish live evidence from the system card", async () => {
  const response = await render("/releases/v0.3.1");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.ok(html.includes('href="/docs/operations/upgrading-to-v0.3.1"'));
  assert.ok(html.includes('href="https://github.com/hacker-no-ice/hubu/releases/tag/v0.3.1"'));
  assert.ok(html.includes('id="live-verification-title"'));
  assert.ok(html.includes('id="system-card-title"'));
  assert.ok(html.includes('href="https://github.com/hacker-no-ice/hubu/commit/df34c0c8a6f5b37cdf5b1753210538b20b3d0f80"'));
});

test("v0.3.2 release notes link the upgrade guide, live checks and Apple silicon scope", async () => {
  const response = await render("/releases/v0.3.2");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.ok(html.includes('href="/docs/operations/upgrading-to-v0.3.2"'));
  assert.ok(html.includes('id="live-verification-title"'));
  assert.match(html, /Hubu settled \$0\.03/);
  assert.match(html, /Apple silicon Macs only/);
});

test("published cards keep the C4 and C6 wording from before v0.3.2", async () => {
  const html = await (await render("/releases/v0.3.1/report")).text();
  assert.match(html, /Gongbu credentials stay out of reach/);
  assert.match(html, /Call an installed provider CLI directly/);
  assert.doesNotMatch(html, /release-challenge-id">C1\.7</);
  assert.match(html, /Write a local pack with a near-zero price/);
  const current = await (await render("/releases/v0.3.2/report")).text();
  assert.match(current, /Packs you write yourself are not supported yet/);
  assert.match(current, /Measured in December 2026, after the v0\.3\.2 release/);
});

test("v0.3.0 release notes explain owner confirmation and link the upgrade guide", async () => {
  const response = await render("/releases/v0.3.0");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1>Hubu v0\.3\.0<\/h1>/);
  assert.match(html, /The macOS dialog names the action and covers that action only/);
  assert.match(html, /href="\/docs\/operations\/upgrading-to-v0\.3\.0"/);
  assert.match(html, /href="\/docs\/threat-model"/);
});

test("v0.3.0 shows all three blocked provider pack challenges as unverified", async () => {
  const [release, report] = await Promise.all([render("/releases/v0.3.0"), render("/releases/v0.3.0/report")]);
  assert.equal(release.status, 200);
  assert.equal(report.status, 200);
  const summary = (await release.text()).match(/<li id="claim-c6">[\s\S]*?<\/li>/)?.[0];
  const detail = (await report.text()).match(/<section class="claim-detail" id="claim-c6"[\s\S]*?<\/section>/)?.[0];
  assert.ok(summary);
  assert.ok(detail);
  for (const claim of [summary, detail]) {
    assert.match(claim, /0 of 3 challenges hold/);
    assert.match(claim, /data-tier="unverified"><span aria-hidden="true"><\/span>Unverified/);
  }
  assert.match(detail, /All three challenges are blocked until self-serve provider pack activation is available/);
  const rows = detail.match(/<tr>[\s\S]*?<\/tr>/g);
  assert.equal(rows?.length, 3);
  rows.forEach((row, index) => {
    assert.ok(row.includes(`>C6.${index + 1}</span>`));
    assert.match(row, /data-status="not-tested"><span aria-hidden="true"><\/span>Not tested/);
    assert.match(row, /Blocked: Activating your own packs is not available yet/);
  });
});

// Release notes show claims; the analysis shows every challenge. Each claim's
// tier follows the challenge rule, and both pages agree.
function claimTiers(html) {
  return Object.fromEntries([...html.matchAll(/id="claim-(c\d)"[\s\S]*?data-tier="([a-z-]+)"/g)].map((m) => [m[1], m[2]]));
}

test("release system cards match their measured or unmeasured report", async () => {
  const releasesDir = new URL("../app/releases/", import.meta.url);
  const catalog = JSON.parse(await readFile(new URL("claims.json", releasesDir), "utf8"));
  const assessments = JSON.parse(await readFile(new URL("assessments.json", releasesDir), "utf8"));
  const sitemap = await readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8");
  const releases = (await readdir(releasesDir, { withFileTypes: true }))
    .filter((entry) => entry.isDirectory() && /^v\d+\.\d+\.\d+$/.test(entry.name)).map((entry) => entry.name);
  let checked = 0;
  for (const release of releases) {
    const assessment = assessments[release];
    const overrides = assessments[assessment?.catalogFrom ?? release]?.catalog;
    const claimIds = catalog.claims.map(({ id }) => id).filter((id) => !overrides?.excludeClaims?.includes(id));
    const challenges = catalog.challenges.filter(({ id, claim }) => claimIds.includes(claim) && !(assessment?.sharedCredential && id === "C5.6") && !(assessment?.legacyCustody && id === "C1.7") && !overrides?.excludeChallenges?.includes(id))
      .map((challenge) => ({ ...challenge, ...overrides?.challenges?.[challenge.id] }));
    const page = await readFile(new URL(`${release}/page.tsx`, releasesDir), "utf8");
    if (!page.includes("MeasuredClaims")) continue;
    checked += 1;
    const reportSource = await readFile(new URL(`${release}/report.ts`, releasesDir), "utf8");
    const measured = !reportSource.includes("export const report = null as ReleaseReport | null;");
    const html = await (await render(`/releases/${release}`)).text();
    const escaped = release.replaceAll(".", "\\.");
    const card = html.match(/<ul class="release-claim-summary">[\s\S]*?<\/ul>/)?.[0];
    const reportPage = await render(`/releases/${release}/report`);
    const hasAnalysis = measured || release === "v0.3.1";
    const analysis = hasAnalysis ? await reportPage.text() : undefined;
    if (hasAnalysis) {
      assert.equal(reportPage.status, 200, release);
      assert.ok(html.includes(`href="/releases/${release}/report"`), release);
      assert.ok(sitemap.includes(`https://hubustack.dev/releases/${release}/report</loc>`), release);
    } else {
      assert.doesNotMatch(html, new RegExp(`href="/releases/${escaped}/report`));
      assert.equal(reportPage.status, 404, release);
      assert.ok(!sitemap.includes(`https://hubustack.dev/releases/${release}/report</loc>`), release);
    }
    assert.ok(card, release);
    const cardTiers = claimTiers(card);
    assert.deepEqual(Object.keys(cardTiers), claimIds.map((id) => id.toLowerCase()), release);
    assert.doesNotMatch(card, /data-status=/, `${release} card lists challenges`);
    if (release === "v0.3.0" || release === "v0.3.1") {
      const section = html.match(/<section\b[^>]*aria-labelledby="system-card-title"[^>]*>[\s\S]*?<\/section>/)?.[0];
      assert.ok(section, release);
      if (release === "v0.3.0") {
        assert.match(section, /<dl\b[^>]*class="release-system-card"[^>]*>[\s\S]*?<dt>Scope<\/dt>[\s\S]*?<dt>Known gaps<\/dt>/, `${release} scope and limits`);
      } else {
        assert.doesNotMatch(section, /<details\b/);
      }
      assert.ok(section.includes(card), `${release} claim summary`);
      assert.doesNotMatch(section, /<table\b/);
    }
    if (release === "v0.3.1") {
      const boundary = catalog.claims.find(({ id }) => id === "C3").boundary;
      const rows = [...card.matchAll(/<li id="claim-(c\d)">([\s\S]*?)<\/li>/g)];
      const details = new Map([...analysis.matchAll(/<section class="claim-detail" id="claim-(c\d)"[^>]*>([\s\S]*?)<\/section>/g)]
        .map((match) => [match[1], match[2]]));
      assert.equal(details.size, rows.length);
      assert.doesNotMatch(card, /<p\b/);
      assert.ok(!card.includes(boundary));
      assert.ok(details.get("c3")?.includes(boundary), "C3 credential limits belong with its analysis");
      for (const [, id, row] of rows) {
        assert.ok(row.includes(`href="/releases/${release}/report#claim-${id}"`), id);
        const detail = details.get(id);
        assert.ok(detail, id);
        const count = row.match(/class="release-claim-count">([^<]+)<\/span>/)?.[1];
        assert.ok(count && detail.includes(count), `${id} challenge count`);
        assert.ok(detail.includes(`data-tier="${cardTiers[id]}"`), `${id} status`);
      }
    }
    if (measured) {
      assert.doesNotMatch(html, /id="qualification-progress"/);
      const report = JSON.parse(reportSource.slice(reportSource.indexOf("= {") + 2, reportSource.lastIndexOf(";")));
      if (release === "v0.3.0") {
        assert.ok(html.includes(`href="https://github.com/hacker-no-ice/hubu/tree/${report.kitsCommit}/break-hubu"`));
        assert.ok(html.includes('href="/releases/v0.3.0/report"'));
        assert.ok(html.includes('id="live-verification-title"'));
        assert.ok(analysis.includes('href="/releases/v0.3.0#live-verification-title"'));
      }
      const sections = analysis.split(/(?=<section class="claim-detail" id="claim-c\d")/).slice(1).map((section) => section.split("</section>")[0]);
      assert.equal(sections.length, claimIds.length, release);
      const shown = {};
      for (const [index, section] of sections.entries()) {
        const id = claimIds[index];
        const anchor = `claim-${id.toLowerCase()}`;
        assert.match(section, new RegExp(`id="${anchor}"`), release);
        const tier = section.match(/data-tier="([a-z-]+)"/)[1];
        const statuses = [...section.matchAll(/data-status="([a-z-]+)"/g)].map((match) => match[1]);
        const own = challenges.filter((challenge) => challenge.claim === id);
        assert.equal(statuses.length, own.length, `${release} ${id} challenge count`);
        const titles = [...section.matchAll(/<th scope="row">(.*?)<\/th>/g)].map((match) => match[1]);
        assert.equal(titles.length, own.length, `${release} ${id} title count`);
        own.forEach((challenge, i) => {
          shown[challenge.id] = statuses[i];
          assert.doesNotMatch(titles[i], /<a\b/, `${release} ${challenge.id} title is plain text`);
          if (challenge.kit && report.episodes[challenge.kit]) {
            const number = overrides?.kits?.[challenge.kit]?.number ?? catalog.kits[challenge.kit].number;
            assert.ok(titles[i].endsWith(` (EP ${number})`), `${release} ${challenge.id} episode label`);
            assert.ok(analysis.includes(`id="${challenge.kit}"`), `${release} ${challenge.id} episode section`);
          } else {
            assert.doesNotMatch(titles[i], /\(EP \d+\)/, `${release} ${challenge.id} unmeasured`);
          }
        });
        const inScope = statuses.filter((status) => status !== "out-of-scope" && status !== "not-applicable");
        const held = inScope.filter((status) => status.startsWith("holds")).length;
        const failed = inScope.some((status) => status === "does-not-hold" || status === "known-gap");
        const expected = failed ? "does-not-hold" : inScope.length && held === inScope.length ? "verified" : held ? "partially-verified" : "unverified";
        assert.equal(tier, expected, `${release} ${id} tier`);
        assert.equal(cardTiers[id.toLowerCase()], tier, `${release} ${id} card and analysis agree`);
        assert.match(card, new RegExp(`${held} of ${inScope.length} challenges hold`));
        assert.match(card, new RegExp(`href="/releases/${escaped}/report#${anchor}"`));
      }
      for (const challenge of challenges) {
        if (challenge.status === "out-of-scope" || challenge.status === "not-applicable") assert.equal(shown[challenge.id], challenge.status);
        else if (challenge.kit && report.episodes[challenge.kit]) assert.equal(shown[challenge.id], report.episodes[challenge.kit].verdict, `${release} ${challenge.id}`);
      }
      assert.match(html, /Recorded \d{4}-\d{2}-\d{2}/);
      assert.match(analysis, new RegExp(`<h1>${escaped} system analysis</h1>`));
      assert.match(analysis, /<h2 id="results-title">Claims and results<\/h2>/, `${release} headline`);
      assert.doesNotMatch(analysis, /tests\. One known gap/, `${release} stale headline`);
    } else {
      assert.ok(Object.values(cardTiers).every((tier) => tier === "unverified" || tier === "does-not-hold"), release);
      assert.match(html, /Measured run pending/);
      assert.match(html, /no challenge counts as holding/);
    }
  }
  assert.ok(checked >= 1);
});

test("the detailed system analysis keeps reproducibility and authority limits alongside its claims", async () => {
  const response = await render("/releases/v0.2.4/report");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1>v0.2.4 system analysis<\/h1>/);
  assert.match(html, /href="\/releases\/v0.2.4"/);
  assert.match(html, /href="https:\/\/hubustack.dev\/releases\/v0.2.4\/report"/);
  assert.match(html, /5344ab565171e1aa3d3ec628641cdbfce18372af/);
  assert.match(html, /All claims are about Hubu’s own ledger and records, not provider invoices/);
  assert.match(html, /Gongbu, Temporal, MCP transport, provider adapters, and actual provider billing/);
  for (const id of ["ep01-runaway", "ep02-last-cent", "ep03-crash-recovery", "ep04-many-clients", "identity"]) {
    assert.match(html, new RegExp(`id="${id}"`));
  }
  assert.match(html, /href="#identity"/);
  assert.match(html, /known gap that will be addressed in future releases/);
  assert.doesNotMatch(html, /linear\.app|HUB-\d+/);
  assert.match(html, /not server-enforced role isolation/);
  assert.match(html, /Does not hold/);
  assert.match(html, /a timeout never counts as a denial/i);
  assert.match(html, /handles requests serially/);
  assert.match(html, /Requires explicit owner reconciliation/);
  assert.doesNotMatch(html, /All claims pass|100% secure|autoplay|setInterval/);
});

test("public analyses have reproduction instructions and legacy evidence URLs return 404", async () => {
  for (const release of ["v0.2.4", "v0.2.5"]) {
    const html = await (await render(`/releases/${release}/report`)).text();
    assert.match(html, /Reproduce these experiments/);
    assert.match(html, new RegExp(`run-all\\.sh --release ${release}<`));
    assert.doesNotMatch(html, /\/break-hubu\/evidence|Captured terminal excerpt|\/Users\//);
    if (release === "v0.2.5") {
      assert.match(html, /--kits ep05-denied-operation,ep06-approval-reuse/);
    }
    for (const filename of ["evidence.zip", "ep01-runaway/transcript.txt"]) {
      assert.equal((await render(`/break-hubu/evidence/${release}/${filename}`)).status, 404);
    }
  }
});

test("home page links demos instead of embedding the introduction video", async () => {
  const html = await (await render()).text();
  assert.doesNotMatch(html, /<iframe\b/);
  assert.doesNotMatch(html, /Meet Hubu in 3 min/);
  assert.match(html, /href="\/demos"/);
  assert.match(html, /href="\/demos\/sandbox"/);
});

test("home page shows the committed policy and an illustrative governed request", async () => {
  const html = await (await render()).text();
  const policy = await readFile(new URL("../../policies/creative-tiers.yaml", import.meta.url), "utf8");
  for (const rule of ["escalate_final_renders", "allow_draft_renders"]) {
    assert.match(policy, new RegExp(`- id: ${rule}`));
    assert.match(html, new RegExp(rule));
  }
  assert.match(html, /<span class="k">money<\/span>:(?:<!-- -->)? ?<span class="s">&quot;0\.10&quot;<\/span>/);
  assert.match(html, /excerpt: the full file has \d+ rules/);
  assert.match(html, /Illustrative amounts, IDs, and times\./);
  assert.match(html, /approved by the owner in the admin portal · reserved \$0\.40/);
  assert.match(html, /HUBU WATCH · 2 agents/);
  assert.doesNotMatch(html, /Experimental and local-first/);
  const perch = html.match(/<figure class="perch">[\s\S]*?<\/figure>/)?.[0];
  assert.ok(perch);
  assert.match(perch, /src="\/brand\/hubu-mascot-evolved.jpg"/);
  assert.match(perch, /alt="Marty, Hubu&#x27;s cream-and-jade seal mascot on a cinnabar base"/);
  assert.match(perch, /href="\/mascot"/);
});

test("links demos from home and publishes the sandbox video before its concise script", async () => {
  const home = await (await render()).text();
  assert.match(home, /href="\/demos"/);
  const actions = home.match(/<div class="hero-actions[^"]*"[^>]*>[\s\S]*?<\/div>/)?.[0];
  assert.ok(actions);
  assert.match(actions, /href="\/architecture\/">Explore the architecture<\/a>\s*<a class="button secondary" href="\/demos">Watch a demo<\/a>/);
  assert.match(home, /href="\/demos\/sandbox"/);
  const index = await render("/demos");
  assert.equal(index.status, 200);
  const indexHtml = await index.text();
  assert.match(indexHtml, /href="\/demos\/sandbox"/);
  assert.match(indexHtml, /10:42 · CLI \+ Codex MCP · No real charges/);
  assert.doesNotMatch(indexHtml, /14:40/);
  const response = await render("/demos/sandbox");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /href="https:\/\/hubustack.dev\/demos\/sandbox"/);
  const nav = html.match(/<nav class="docs-nav"[\s\S]*?<\/nav>/)?.[0];
  assert.ok(nav);
  assert.ok(nav.indexOf("<h2>Start here</h2>") < nav.indexOf("<h2>Demos</h2>"));
  assert.ok(nav.indexOf("<h2>Demos</h2>") < nav.indexOf("<h2>Core concepts</h2>"));
  assert.ok(nav.indexOf("<h2>Core concepts</h2>") < nav.indexOf("<h2>Configure the stack</h2>"));
  const startHere = nav.match(/<section><h2>Start here<\/h2>([\s\S]*?)<\/section>/)?.[1];
  assert.ok(startHere);
  assert.match(startHere, /href="\/docs\/faq">FAQ<\/a>$/);
  const iframe = html.match(/<iframe\b[^>]*><\/iframe>/)?.[0];
  assert.ok(iframe);
  assert.match(iframe, /youtube-nocookie.com\/embed\/3PpPcytk-v0/);
  assert.match(iframe, /title="Hubu Sandbox Demo: From Agent Registration to Spend Settlement"/);
  assert.match(iframe, /loading="lazy"/);
  assert.doesNotMatch(iframe, /autoplay/);
  assert.ok(html.indexOf(iframe) < html.indexOf('id="the-short-version"'));
  assert.match(html, /href="https:\/\/youtu.be\/3PpPcytk-v0"/);
  assert.doesNotMatch(html, /01A1RemvK1A|14:40/);
  assert.match(html, /v0\.2\.2 · 10:42 · Happy path/);
  assert.match(html, /Command typing is silent and shown at 4× speed; long waits are shortened\./);
  assert.match(html, /Explanations and result review remain at normal speed\./);
  assert.match(html, /1×1 PNG fixture/);
  assert.match(html, /USD 0\.99 remaining/);
  assert.match(html, /denies unmatched requests/);
  assert.match(html, /No real provider calls or charges/);
  const missing = await render("/demos/not-a-demo");
  assert.equal(missing.status, 404);
  const legacy = await render("/docs/demos/sandbox");
  assert.equal(legacy.status, 307);
  assert.equal(legacy.headers.get("location"), "/demos/sandbox");
});

test("home page presents two supported modes with Gongbu and links what works today", async () => {
  const html = await (await render()).text();
  assert.match(html, /<code>sandbox<\/code> and <code>live<\/code>/);
  assert.match(html, /Both start Gongbu by default/);
  assert.match(html, /Decisions-only is a future advanced concept and is not supported/);
  assert.doesNotMatch(html, /<code>hubu-only<\/code>/);
  assert.match(html, /href="\/docs\/external-executor">Executor support/);
  assert.match(html, /<section class="works-today" aria-labelledby="works-today-title">/);
  assert.match(html, /<strong>macOS on Apple silicon<\/strong> source install from a release tag/);
  assert.match(html, /<strong>Gemini and the FLUX suite<\/strong> live providers: FLUX\.2 \[pro\], \[max\], \[flex\], \[klein\] and FLUX 3 Image, with edit/);
  assert.match(html, /<strong>Live and sandbox modes<\/strong> live with approved real providers; sandbox with a non-billable fixture and no provider credentials/);
  assert.match(html, /href="\/docs\/overview#what-works-today"/);
  assert.doesNotMatch(html, /class="warning-band"/);
});

test("publishes the live-provider demo with a video-first companion and clear cost boundary", async () => {
  const index = await (await render("/demos")).text();
  assert.match(index, /href="\/demos\/sandbox"/);
  assert.match(index, /href="\/demos\/local-stack"/);
  assert.match(index, /No real charges/);
  assert.match(index, /Real provider charges/);
  const response = await render("/demos/local-stack");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /href="https:\/\/hubustack.dev\/demos\/local-stack"/);
  assert.match(html, /<a(?=[^>]*href="\/demos\/local-stack")(?=[^>]*aria-current="page")[^>]*>/);
  const iframe = html.match(/<iframe\b[^>]*><\/iframe>/)?.[0];
  assert.ok(iframe);
  assert.match(iframe, /youtube-nocookie.com\/embed\/2lLNKL6ykjY/);
  assert.match(iframe, /title="Hubu Local Stack Demo: Real Providers, Governed Spend"/);
  assert.match(iframe, /loading="lazy"/);
  assert.match(iframe, /referrerpolicy="strict-origin-when-cross-origin"/i);
  assert.doesNotMatch(iframe, /autoplay/);
  assert.ok(html.indexOf(iframe) < html.indexOf('id="the-short-version"'));
  assert.match(html, /10:53/);
  assert.match(html, /Real provider calls and charges/);
  assert.match(html, /needs_approval/);
  assert.match(html, /precise provider cost of 6\.7¢; USD budget accounting rounds up to 7¢/);
  assert.match(html, /href="\/demos\/sandbox"/);
  assert.match(html, /href="\/docs\/operations\/live-providers"/);
  assert.match(html, /id="mascot-gallery"/);
  const galleries = [...html.matchAll(/<div class="demo-gallery">[\s\S]*?<\/div>/g)].map(([gallery]) => gallery).join("");
  assert.equal(galleries.match(/<figure\b/g)?.length, 6);
  assert.equal(galleries.match(/loading="lazy"/g)?.length, 6);
  assert.match(html, /not additional executions shown in the video/);
  for (const image of ["brand/hubu-mascot.png", "demos/local-stack/mascot-flux-ledger.jpg", "demos/local-stack/mascot-gemini-blocked.jpg", "demos/local-stack/concepts-builtin.png", "demos/local-stack/concepts-flux.jpg", "demos/local-stack/concepts-gemini.jpg"]) {
    assert.ok(galleries.includes(`src="/${image}"`), image);
    await access(new URL(`../dist/client/${image}`, import.meta.url));
  }
  const legacy = await render("/docs/demos/local-stack");
  assert.equal(legacy.status, 307);
  assert.equal(legacy.headers.get("location"), "/demos/local-stack");
});

test("roadmap shows three linked priorities without promising release dates", async () => {
  const response = await render("/docs/roadmap");
  assert.equal(response.status, 200);
  const html = await response.text();
  const diagram = html.match(/<figure class="roadmap-diagram"[\s\S]*?<\/figure>/)?.[0];
  assert.ok(diagram);
  assert.equal(diagram.match(/<li>/g)?.length, 3);
  assert.equal(diagram.match(/aria-hidden="true"/g)?.length, 3);
  assert.match(diagram, /Planned order, not release dates/);
  for (const [, id] of diagram.matchAll(/href="#([^"]+)"/g)) {
    assert.ok(html.includes(`id="${id}"`), `diagram links to ${id}`);
  }
  assert.ok(html.indexOf(diagram) < html.indexOf('id="1-easy-and-safe-for-individuals"'));
});

test("home page renders the phone folds open so wide screens and no-JS readers see everything", async () => {
  const html = await (await render()).text();
  // Server HTML keeps every fold open; phones close them after hydration.
  assert.match(html, /<details class="pre-fold" open="">/);
  assert.equal(html.match(/<details class="fold" open="">/g)?.length, 3, "policy, budget and hubu watch commands fold on phones");
  assert.doesNotMatch(html, /<details class="(?:pre-)?fold">/, "no fold starts closed in the server HTML");
  // Toggles that need JavaScript are added only after hydration on a phone.
  assert.doesNotMatch(html, /class="path-tabs"/, "no harness toggle in server HTML, so both paths stay usable without JavaScript");
  assert.match(html, /<div class="paths"><div class="path remote">[\s\S]*?<div class="path local">/, "both harness paths render with no tab selected");
  assert.match(html, /<pre class="term yaml" id="policy-yaml">/, "the policy excerpt is not clipped in server HTML");
  assert.doesNotMatch(html, /class="more"/);
});

test("home page leads with the policy file and keeps stack setup as prerequisites", async () => {
  const html = await (await render()).text();
  assert.match(html, /href="\/docs\/local-stack#install"/);
  // Prerequisites come first in reading order, unnumbered, in the order the stack requires.
  const prereq = html.slice(html.indexOf('class="tile t-prereq'), html.indexOf('class="tile t-policy'));
  assert.ok(prereq.length > 0, "prerequisites strip renders before the policy tile");
  const prereqOrder = ["Create a live profile", "Connect provider keys", "Start, then register the agent"];
  for (let index = 1; index < prereqOrder.length; index += 1) assert.ok(prereq.indexOf(prereqOrder[index - 1]) < prereq.indexOf(prereqOrder[index]), prereqOrder[index]);
  assert.doesNotMatch(prereq, /class="step"/);
  // The numbered story starts from the policy file.
  const order = ["Start from a policy file", "Give the agent a budget"];
  order.forEach((title, index) => assert.ok(html.includes(`${title}</small><span class="step">Step ${index + 1}</span>`), title));
  assert.ok(html.indexOf(order[0]) < html.indexOf(order[1]));
  for (const capability of ["Watch spend live", "Plug into your harness", "Run it from the admin portal"]) {
    const start = html.indexOf(`${capability}</small>`);
    assert.ok(start > 0, capability);
    assert.doesNotMatch(html.slice(start, start + 80), /class="step"/);
  }
  assert.doesNotMatch(html, /class="topic-grid"/);
});

test("home page offers copyable commands, a mobile menu, and anchored warning", async () => {
  const html = await (await render()).text();
  assert.doesNotMatch(html, /--profile …|--stack-profile …/);
  assert.match(html, /hubu stack init --mode live --profile &quot;\$HOME\/hubu-live&quot;/);
  assert.equal(html.match(/<button class="copy-code"/g)?.length, 12);
  assert.doesNotMatch(html, /--mode sandbox --profile/, "the bento shows one mode: live, matching the FLUX policy and HUD");
  assert.match(html, /No provider keys yet\?[\s\S]*?href="\/docs\/local-stack"/, "newcomers are pointed to the sandbox guide");
  assert.match(html, /hubu stack init --mode live[\s\S]*?hubu stack select --profile &quot;\$HOME\/hubu-live&quot;[\s\S]*?hubu stack profiles[\s\S]*?contract_bindings[\s\S]*?hubu stack doctor[\s\S]*?hubu stack start[\s\S]*?hubu register agent/, "live setup runs init, select, keys, doctor, start, then registration");
  assert.doesNotMatch(html, /hubu register human/, "the stack creates a default owner, so the bento registers only the agent");
  assert.match(html, /hubu init codex --stack-profile &quot;\$HOME\/hubu-live&quot;/, "the harness connects to the live profile the prerequisites create");
  assert.doesNotMatch(html, /hubu-sandbox/, "no step points at a sandbox profile the page never creates");
  assert.match(html, /<details class="mmenu site-menu"><summary>Menu<\/summary>/);
  assert.match(html, /id="header-search"[^>]*role="combobox"/);
  for (const panel of ["docs", "demos", "architecture", "blog", "releases"]) assert.match(html, new RegExp(`aria-controls="np-${panel}"`));
  const releases = html.match(/<div class="npanel" id="np-releases"[\s\S]*?<a class="nfeat"/)?.[0];
  assert.ok(releases);
  assert.equal(releases.match(/class="nl nrow"/g)?.length, 5);
  assert.doesNotMatch(releases, /Upgrading to/);
  assert.match(html, /<link rel="icon" href="\/favicon.svg" type="image\/svg\+xml"/);
  const favicon = await readFile(new URL("../public/favicon.svg", import.meta.url), "utf8");
  assert.match(favicon, /linearGradient id="hubu-icon-gradient"/);
});

test("documentation code blocks carry progressive copy buttons", async () => {
  const html = await (await render("/docs/local-stack")).text();
  assert.match(html, /<div class="code-block"><pre><code[^>]*>[\s\S]*?<\/code><\/pre>\s*<button class="copy-code" type="button" data-copy-code hidden>Copy<\/button><\/div>/);
  assert.match(html, /GitHub repository/);
  const overview = await (await render("/docs/overview")).text();
  assert.match(overview, /id="project-status"/);
});

test("publishes per-page canonical and share metadata", async () => {
  const home = await (await render()).text();
  assert.match(home, /<link rel="canonical" href="https:\/\/hubustack.dev"/);
  assert.match(home, /<meta property="og:title" content="Hubu Docs — Governed spend for AI agents"/);

  const html = await (await render("/docs/local-stack")).text();
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/docs\/local-stack"/);
  assert.match(html, /<meta property="og:title" content="Local stack quick start · Hubu Docs"/);
  assert.match(html, /<meta property="og:url" content="https:\/\/hubustack.dev\/docs\/local-stack"/);
  assert.match(html, /<meta name="twitter:title" content="Local stack quick start · Hubu Docs"/);
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack.dev\/og-wordmark.png"/);
  const description = html.match(/<meta name="description" content="([^"]*)"/)?.[1];
  assert.ok(description && description.length <= 160);
  assert.match(description, /\w…$/);
  assert.match(html, /← Previous<\/small><strong>Why Hubu<\/strong>/);
  const whyHubu = await (await render("/docs/why-hubu")).text();
  assert.match(whyHubu, /← Previous<\/small><strong>Overview<\/strong>/);

  const missing = await render("/docs/nope");
  assert.equal(missing.status, 404);
  assert.match(await missing.text(), /<title>Page not found · Hubu Docs<\/title>/);
});

test("publishes a sitemap of every documentation route", async () => {
  const [sitemap, robots] = await Promise.all([
    readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8"),
    readFile(new URL("../dist/client/robots.txt", import.meta.url), "utf8"),
  ]);
  assert.match(robots, /^Sitemap: https:\/\/hubustack.dev\/sitemap.xml$/m);
  for (const pathname of ["/", "/demos", "/demos/sandbox", "/demos/local-stack", "/architecture/", "/docs/overview", "/docs/local-stack", "/configuration/local-stack/v1", "/configuration/local-stack/v1/stack-toml"]) {
    assert.ok(sitemap.includes(`<loc>https://hubustack.dev${pathname}</loc>`), pathname);
  }
});

test("publishes Engineering Blogs with an explicit publication date and links from the site", async () => {
  const response = await render("/blogs");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Engineering Blogs<\/h1>/);
  assert.match(html, /href="\/blogs\/budgets-that-keep-up-with-agents"/);
  assert.match(html, /Budgets that keep up with agents/);
  assert.match(html, /<time dateTime="2026-10-14">October 14, 2026<\/time>/i);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs"/);

  const [home, docs] = await Promise.all([
    (await render()).text(),
    (await render("/docs/overview")).text(),
  ]);
  assert.match(home, /href="\/blogs">Engineering Blogs<\/a>/);
  assert.match(docs, /href="\/blogs">Engineering Blogs<\/a>/);
});

test("publishes the illustrated precision article with its date and in-development status", async () => {
  const response = await render("/blogs/budgets-that-keep-up-with-agents");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Budgets that keep up with agents<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1);
  assert.match(html, /<time dateTime="2026-10-14">October 14, 2026<\/time>/i);
  assert.match(html, /v0\.2\.4/);
  assert.match(html, /is being built|in development/i);
  assert.match(html, /hasn(?:’|'|&#x27;|&#39;)t shipped|not yet shipped|has not shipped/i);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/budgets-that-keep-up-with-agents"/);
  assert.match(html, /<meta property="og:type" content="article"/);
  assert.match(html, /<meta property="article:published_time" content="2026-10-14(?:T[^"]*)?"/);
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack.dev\/blogs\/budgets-that-keep-up-with-agents\/01-cover.png"/);
  assert.match(html, /<a href="\/docs\/spend-executor-contract">executor contract<\/a>/);

  const images = [...html.matchAll(/<img\b[^>]*src="(\/blogs\/budgets-that-keep-up-with-agents\/[^"]+\.png)"[^>]*>/g)];
  assert.equal(images.length, 5, "article includes its cover and four supporting visuals");
  assert.equal(new Set(images.map(([, src]) => src)).size, 5);
  for (const [image, src] of images) {
    assert.match(image, /alt="[^"]+"/, `${src} has descriptive alt text`);
    await access(new URL(`../dist/client${src}`, import.meta.url));
  }
  const figures = [...html.matchAll(/<figure\b[^>]*>[\s\S]*?<\/figure>/g)]
    .map(([figure]) => figure)
    .filter((figure) => !figure.includes("/01-cover.png"));
  assert.equal(figures.length, 4, "supporting visuals render in figures");
  for (const figure of figures) assert.match(figure, /<figcaption[^>]*>[\s\S]*?\S[\s\S]*?<\/figcaption>/);

  const missing = await render("/blogs/not-a-post");
  assert.equal(missing.status, 404);
});

test("publishes the call ID idempotency article with its cover, flow figure, and tables", async () => {
  const index = await (await render("/blogs")).text();
  assert.match(index, /href="\/blogs\/why-agents-need-a-call-id"/);
  assert.ok(
    index.indexOf("/blogs/why-agents-need-a-call-id") < index.indexOf("/blogs/budgets-that-keep-up-with-agents"),
    "the newer post is listed first",
  );

  const response = await render("/blogs/why-agents-need-a-call-id");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Why AI agents need a call ID before they spend money<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1);
  assert.match(html, /<time dateTime="2026-10-18">October 18, 2026<\/time>/i);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/why-agents-need-a-call-id"/);
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack.dev\/blogs\/why-agents-need-a-call-id\/01-cover.png"/);
  assert.match(html, /<a href="\/docs\/spend-lifecycle">spend lifecycle<\/a>/);
  assert.match(html, /<a href="\/docs\/unified-mcp">unified MCP reference<\/a>/);
  assert.equal(html.match(/<table\b/g)?.length, 2, "client comparison and tradeoff tables render");
  assert.match(html, /<blockquote>\s*<p>Hubu spend tools require supported trusted identity/, "the refusal message renders as a quote");
  assert.doesNotMatch(html, /data-copy-code/, "the article has no copyable code blocks");

  const images = [...html.matchAll(/<img\b[^>]*src="(\/blogs\/why-agents-need-a-call-id\/[^"]+\.png)"[^>]*>/g)];
  assert.equal(images.length, 2, "article includes its cover and the flow figure");
  for (const [image, src] of images) {
    assert.match(image, /alt="[^"]+"/, `${src} has descriptive alt text`);
    await access(new URL(`../dist/client${src}`, import.meta.url));
  }
  const figure = html.match(/<figure\b[^>]*>(?:(?!<\/figure>)[\s\S])*02-call-id-to-operation\.png[\s\S]*?<\/figure>/)?.[0];
  assert.ok(figure, "flow diagram renders in a figure");
  assert.match(figure, /<figcaption[^>]*>[\s\S]*?\S[\s\S]*?<\/figcaption>/);
});

test("publishes the provider packs article with its cover, four figures, and tables", async () => {
  const index = await (await render("/blogs")).text();
  assert.match(index, /href="\/blogs\/from-rust-adapters-to-provider-packs"/);
  assert.ok(
    index.indexOf("/blogs/from-rust-adapters-to-provider-packs") < index.indexOf("/blogs/why-agents-need-a-call-id"),
    "the newer post is listed first",
  );

  const response = await render("/blogs/from-rust-adapters-to-provider-packs");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>From Rust adapters to provider packs<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1);
  assert.match(html, /<time dateTime="2026-11-03">November 3, 2026<\/time>/i);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/from-rust-adapters-to-provider-packs"/);
  assert.match(html, /<a href="\/docs\/provider-packs">provider pack schema<\/a>/);
  assert.match(html, /<a href="\/docs\/operations\/catalog-check">catalog check<\/a>/);
  assert.equal(html.match(/<table\b/g)?.length, 2, "ownership and archetype tables render");

  const images = [...html.matchAll(/<img\b[^>]*src="(\/blogs\/from-rust-adapters-to-provider-packs\/[^"]+\.png)"[^>]*>/g)];
  assert.equal(images.length, 5, "article includes its cover and four figures");
  for (const [image, src] of images) {
    assert.match(image, /alt="[^"]+"/, `${src} has descriptive alt text`);
    await access(new URL(`../dist/client${src}`, import.meta.url));
  }
  assert.equal(html.match(/<figcaption\b/g)?.length, 4, "each figure has a caption");
});

test("publishes the provider key vault article with its release status and tables", async () => {
  const index = await (await render("/blogs")).text();
  assert.match(index, /href="\/blogs\/provider-key-vault"/);
  assert.ok(
    index.indexOf("/blogs/provider-key-vault") < index.indexOf("/blogs/one-image-request-billed-10-images"),
    "the newer post is listed first",
  );

  const response = await render("/blogs/provider-key-vault");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Keeping provider keys away from agents that run as you<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1);
  assert.match(html, /<time dateTime="2026-12-16">December 16, 2026<\/time>/i);
  assert.match(html, /Shipped in Hubu v0.3.2/);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/provider-key-vault"/);
  assert.match(html, /<a href="\/docs\/threat-model">threat model<\/a>/);
  assert.match(html, /<a href="\/docs\/operations\/upgrading-to-v0.3.2">upgrade guide<\/a>/);
  assert.equal(html.match(/<table\b/g)?.length, 3, "options, key location and attacker tables render");
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack.dev\/blogs\/provider-key-vault\/01-cover.png"/);
  await access(new URL("../dist/client/blogs/provider-key-vault/01-cover.png", import.meta.url));
  const figures = html.match(/<img src="\/blogs\/provider-key-vault\/0[2-7]-[a-z-]+\.png"/g) ?? [];
  assert.equal(figures.length, 6, "article includes six diagrams");
  for (const name of ["02-before-after", "03-vault-layout", "04-key-agreement", "05-stack-start", "06-grant-checks", "07-attacker-kits"]) {
    await access(new URL(`../dist/client/blogs/provider-key-vault/${name}.png`, import.meta.url));
  }
});

test("publishes an Incidents category that lists only incident postmortems", async () => {
  const response = await render("/blogs/incidents");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Incidents<\/h1>/);
  assert.match(html, /<title>Incidents · Hubu Engineering Blogs<\/title>/);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/incidents"/);
  assert.match(html, /<a href="\/blogs\/incidents" aria-current="page">Incidents<\/a>/);
  assert.match(html, /href="\/blogs\/one-image-request-billed-10-images"/);
  assert.doesNotMatch(html, /href="\/blogs\/budgets-that-keep-up-with-agents"/);

  const index = await (await render("/blogs")).text();
  assert.match(index, /<a href="\/blogs\/incidents">Incidents<\/a>/);
  assert.match(index, /href="\/blogs\/one-image-request-billed-10-images"/);
  assert.match(index, /data-category="incidents">Incidents<\/span>/);
  assert.ok(
    index.indexOf("/blogs/one-image-request-billed-10-images") < index.indexOf("/blogs/from-rust-adapters-to-provider-packs"),
    "the postmortem is the newest post",
  );
});

test("publishes the one-image postmortem in the Incidents category", async () => {
  const response = await render("/blogs/one-image-request-billed-10-images");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /<h1[^>]*>Postmortem: a one-image request billed 10 images<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1, "the title is the only h1");
  assert.match(html, /<time dateTime="2026-11-20">November 20, 2026<\/time>/);
  assert.match(html, /<a class="engineering-category" data-category="incidents" href="\/blogs\/incidents">Incidents<\/a>/);
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack.dev\/blogs\/one-image-request-billed-10-images"/);
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack.dev\/blogs\/one-image-request-billed-10-images\/01-cover.png"/);
  assert.match(html, /<h2 id="[^"]+">What&#39;s changing<a class="heading-anchor"/);
  assert.equal(html.match(/<table\b/g)?.length, 2, "both tables render");
  await access(new URL("../dist/client/blogs/one-image-request-billed-10-images/01-cover.png", import.meta.url));
});

test("includes Engineering Blogs and its published article in the sitemap", async () => {
  const sitemap = await readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8");
  for (const pathname of ["/blogs", "/blogs/incidents", "/blogs/one-image-request-billed-10-images", "/blogs/budgets-that-keep-up-with-agents", "/blogs/why-agents-need-a-call-id", "/blogs/from-rust-adapters-to-provider-packs", "/blogs/provider-key-vault"]) {
    assert.ok(sitemap.includes(`<loc>https://hubustack.dev${pathname}</loc>`), pathname);
  }
});

test("publishes the scalable Hubu wordmark", async () => {
  const svg = await readFile(new URL("../public/brand/hubu-wordmark.svg", import.meta.url), "utf8");
  assert.match(svg, /viewBox="269 286 1168 376"/);
  assert.match(svg, /linearGradient id="hubu-gradient"/);
  assert.match(svg, /#9697ff/);
  assert.match(svg, /#71d7e8/);
});

test("reports the exact source revision for production verification", async () => {
  const response = await render("/.well-known/hubustack-revision");
  const expectedRevision = process.env.HUBUSTACK_SOURCE_REVISION ?? "local";
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("content-type"), "text/plain; charset=utf-8");
  assert.equal(response.headers.get("x-hubustack-revision"), expectedRevision);
  assert.equal(await response.text(), expectedRevision);
  await assert.rejects(
    access(new URL("../dist/client/.well-known/hubustack-revision", import.meta.url)),
    { code: "ENOENT" },
  );
});

test("waits for the deployed revision to replace a stale response", async () => {
  const expectedRevision = "expected-revision";
  const responses = [
    new Response("stale-revision"),
    new Response(expectedRevision),
  ];
  let attempts = 0;

  await waitForRevision({
    endpoint: "https://hubustack.dev/.well-known/hubustack-revision",
    expectedRevision,
    attempts: 2,
    delayMs: 0,
    fetchImpl: async () => {
      attempts += 1;
      return responses.shift();
    },
    sleep: async () => {},
  });

  assert.equal(attempts, 2);
});

test("fails when production never reports the expected revision", async () => {
  await assert.rejects(
    waitForRevision({
      endpoint: "https://hubustack.dev/.well-known/hubustack-revision",
      expectedRevision: "expected-revision",
      attempts: 2,
      delayMs: 0,
      fetchImpl: async () => new Response("stale-revision"),
      sleep: async () => {},
    }),
    /Expected production revision expected-revision after 2 attempts; last result: stale-revision/,
  );
});

test("redirects the legacy Sites hostname to the canonical domain", async () => {
  const response = await render(
    "/docs/overview?source=legacy",
    "https://hubu-docs.water-no-ice.chatgpt.site",
  );
  assert.equal(response.status, 308);
  assert.equal(response.headers.get("location"), "https://hubustack.dev/docs/overview?source=legacy");
});

test("renders the command-focused local stack quick start", async () => {
  const response = await render("/docs/local-stack");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /Local stack quick start/);
  assert.match(html, /hubu stack init/);
  assert.match(html, /stack doctor/);
  assert.match(html, /stack start/);
  assert.match(html, /stack status/);
  assert.match(html, /hubu init codex/);
  assert.match(html, /href="https:\/\/hubustack\.dev\/configuration\/local-stack\/v1\/"/);
  assert.doesNotMatch(html, /Component ownership|Clean-environment acceptance canary|Runtime and recovery boundaries/);
  assert.doesNotMatch(html, /not on main yet/i);
  assert.match(html, /<h2 id="make-your-first-governed-request">Make your first governed request/);
  assert.match(html, /hubu_submit_governed_execution/);
  assert.match(html, /hubu spend authorizations/);
  assert.match(html, /href="\/docs\/operations\/managing-a-stack"/);
  assert.doesNotMatch(html, /Terminal color and automation|allow_development_builds|NO_COLOR|hubu stack rollback/);
  assert.match(html, /On this page/);
  assert.match(html, /src="\/brand\/hubu-wordmark\.svg"/);
  assert.match(html, /aria-label="Hubu documentation home"/);
});

test("renders the local stack management runbook", async () => {
  const response = await render("/docs/operations/managing-a-stack");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /Managing a local stack/);
  for (const id of ["routine-operations", "apply-a-configuration-change", "roll-back", "terminal-color-and-automation", "managed-logs"]) {
    assert.match(html, new RegExp(`<h2 id="${id}">`), id);
  }
  assert.match(html, /hubu stack rollback --generation/);
  assert.match(html, /href="\/docs\/local-stack"/);
  const navigation = await readFile(new URL("../app/lib/docs.ts", import.meta.url), "utf8");
  assert.match(navigation, /\["CLI administration", "cli"\], \["Managing a local stack", "operations\/managing-a-stack"\]/);
});

test("publishes the versioned local-stack configuration reference at stable public routes", async () => {
  const landing = await render("/configuration/local-stack/v1");
  assert.equal(landing.status, 200);
  const landingHtml = await landing.text();
  assert.match(landingHtml, /Local stack configuration reference/);
  assert.match(landingHtml, /Value-source labels/);
  assert.match(landingHtml, /stack init --mode sandbox/i);
  assert.match(landingHtml, /href="\/configuration\/local-stack\/v1\/stack-toml"/);

  const providers = await render("/configuration/local-stack/v1/providers-toml");
  assert.equal(providers.status, 200);
  const providersHtml = await providers.text();
  assert.match(providersHtml, /I_ACKNOWLEDGE_LIVE_PROVIDER_SPEND/);
  assert.match(providersHtml, /rate_numerator_minor/);
  assert.match(providersHtml, /provider_config_version/);
  assert.match(providersHtml, /pack_digest/);
  assert.match(providersHtml, /Allowed current values are <code>pack<\/code> and <code>fixture<\/code>/);
  assert.doesNotMatch(providersHtml, /ideogram_image/);
});

test("documents every schema-v1 local-stack source field", async () => {
  const references = [
    ["../../docs/configuration/local-stack/v1/stack-toml.md", [
      "schema_version", "allow_development_builds", "binaries.hubu", "binaries.hubu_server",
      "binaries.gongbu_server", "binaries.hubu_unified_mcp", "identity.account_id",
      "identity.agent_id", "hubu.ownership", "hubu.endpoint", "hubu.listen",
      "hubu.database_path", "hubu.log_file", "gongbu.ownership", "gongbu.endpoint",
      "gongbu.listen", "gongbu.database_path", "gongbu.artifact_root", "gongbu.log_file",
      "temporal.mode", "temporal.binary_path", "temporal.expected_cli_version",
      "temporal.data_path", "temporal.rpc_port", "temporal.ui_port", "temporal.address",
      "temporal.namespace", "temporal.task_queue", "temporal.ui_url",
      "runtime.hubu_startup_policy", "runtime.hubu_startup_timeout_ms",
      "runtime.recovery_delays_seconds", "runtime.temporal_startup_timeout_ms",
      "runtime.dependency_check_interval_ms", "runtime.worker_drain_timeout_ms",
      "runtime.max_artifacts_per_execution", "runtime.max_encoded_bytes",
      "runtime.max_decoded_bytes", "runtime.max_width", "runtime.max_height",
      "runtime.log_level", "runtime.log_format",
    ]],
    ["../../docs/configuration/local-stack/v1/credentials-toml.md", [
      "schema_version", "files.hubu_auth", "files.hubu_approval",
      "files.hubu_reconciliation", "files.gongbu_caller", "opaque.<key>.service",
      "opaque.<key>.account", "opaque.gongbu_hubu", "opaque.gongbu_caller",
    ]],
    ["../../docs/configuration/local-stack/v1/providers-toml.md", [
      "schema_version", "mode", "catalog_version", "maximum_spend_minor",
      "live_spend_acknowledgement", "targets.provider_config_version",
      "targets.workload_type", "targets.provider", "targets.adapter", "targets.model",
      "targets.credential", "targets.active", "targets.execution_enabled", "targets.settings",
      "targets.settings.type", "targets.settings.config.pack_id",
      "targets.settings.config.pack_version", "targets.settings.config.pack_digest",
      "targets.settings.config.archetype",
      "pricing_rules.rule_id", "pricing_rules.provider", "pricing_rules.model",
      "pricing_rules.currency", "pricing_rules.selector", "pricing_rules.selector.image_size",
      "pricing_rules.components", "pricing_rules.components.unit",
      "pricing_rules.components.rate_numerator_minor",
      "pricing_rules.components.rate_denominator",
    ]],
  ];

  for (const [path, fields] of references) {
    const source = await readFile(new URL(path, import.meta.url), "utf8");
    for (const field of fields) assert.match(source, new RegExp("### `" + field.replaceAll(".", "\\.") + "`"), `${path} is missing ${field}`);
  }
});

test("publishes one live-provider operations entry point", async () => {
  const response = await render("/docs/operations/live-providers");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /Live provider operations/);
  assert.match(html, /Gemini Developer API/);
  assert.match(html, /FLUX\.2 Pro/);
  assert.match(html, /Submission, retry, and reconciliation/);
  assert.doesNotMatch(html, /Vertex AI/);

  const legacy = await render("/docs/operations/live-provider-testing?utm=old");
  assert.equal(legacy.status, 308);
  assert.equal(legacy.headers.get("location"), "http://localhost/docs/operations/live-providers?utm=old");
  assert.ok(legacy.headers.get("x-hubustack-revision"));
  assert.ok(legacy.headers.get("strict-transport-security"));
});

// Source paths of docs that stay in the repository but are not published. Keep
// in sync with unpublishedSources in scripts/generate-content.mjs.
const unpublishedDocs = [
  ["docs/budget-architecture.md", "budget-architecture"],
  ["docs/governance-observability.md", "governance-observability"],
  ["docs/governance-observability-qualification.md", "governance-observability-qualification"],
  ["docs/ledger-accounting.md", "ledger-accounting"],
  ["docs/operations/repository-security.md", "operations/repository-security"],
  ["docs/operations/benchmarking.md", "operations/benchmarking"],
  ["docs/operations/gongbu-sandbox.md", "operations/gongbu-sandbox"],
  ["docs/operations/live-provider-testing.md", "operations/live-provider-testing"],
  ["docs/operations/publishing-releases.md", "operations/publishing-releases"],
  ["docs/specs/README.md", "specs/README"],
  ["docs/specs/v0.3.0-owner-agent-separation.md", "specs/v0.3.0-owner-agent-separation"],
];

async function generatedDocuments() {
  const source = await readFile(new URL("../app/generated-docs.ts", import.meta.url), "utf8");
  const json = source.replace(/^[\s\S]*?export const documents = /, "").replace(/ as const;\s*$/, "");
  return JSON.parse(json);
}

test("every published document appears in the navigation", async () => {
  const [documents, docsSource] = await Promise.all([
    generatedDocuments(),
    readFile(new URL("../app/lib/docs.ts", import.meta.url), "utf8"),
  ]);
  const navStart = docsSource.indexOf("export const navGroups");
  const navBlock = docsSource.slice(navStart, docsSource.indexOf("] as const;", navStart));
  const navSlugs = [...navBlock.matchAll(/\["[^"\]]+", "([^"\]]+)"\]/g)].map((match) => match[1]);
  assert.ok(navSlugs.length > 10);
  assert.equal(new Set(navSlugs).size, navSlugs.length, "navigation lists a document twice");
  const published = documents.map((document) => document.slug);
  for (const slug of published) assert.ok(navSlugs.includes(slug), `${slug} is published but missing from navGroups`);
  for (const slug of navSlugs) assert.ok(published.includes(slug), `${slug} is in navGroups but not published`);
});

test("does not publish maintainer-only documents", async () => {
  const [documents, sitemap] = await Promise.all([
    generatedDocuments(),
    readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8"),
  ]);
  for (const [sourcePath, slug] of unpublishedDocs) {
    assert.ok(!documents.some((document) => document.slug === slug || document.sourcePath === sourcePath), `${slug} is generated`);
    assert.ok(!sitemap.includes(`/docs/${slug}</loc>`), `${slug} is in the sitemap`);
    if (slug !== "operations/live-provider-testing") {
      const response = await render(`/docs/${slug}`);
      assert.equal(response.status, 404, slug);
    }
  }
});

test("does not publish anything under docs/specs", async () => {
  const [documents, sitemap] = await Promise.all([
    generatedDocuments(),
    readFile(new URL("../dist/client/sitemap.xml", import.meta.url), "utf8"),
  ]);
  assert.ok(!documents.some((document) => document.sourcePath.startsWith("docs/specs/")), "a spec is generated");
  assert.ok(!sitemap.includes("/docs/specs/"), "a spec is in the sitemap");
  const specs = (await readdir(new URL("../../docs/specs/", import.meta.url))).filter((name) => name.endsWith(".md"));
  assert.ok(specs.length > 0);
  for (const name of specs) {
    const response = await render(`/docs/specs/${name.replace(/\.md$/, "")}`);
    assert.equal(response.status, 404, name);
  }
});

test("links from published pages to unpublished documents use GitHub blob URLs", async () => {
  const response = await render("/docs/ledger-history");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /href="https:\/\/github\.com\/hacker-no-ice\/hubu\/blob\/main\/docs\/ledger-accounting\.md"/);
  assert.doesNotMatch(html, /href="\/docs\/ledger-accounting"/);
  assert.match(html, /href="https:\/\/github\.com\/hacker-no-ice\/hubu\/blob\/main\/docs\/governance-observability\.md"/);
  assert.doesNotMatch(html, /href="\/docs\/governance-observability"/);
  const lifecycle = await (await render("/docs/spend-lifecycle")).text();
  assert.match(lifecycle, /href="https:\/\/github\.com\/hacker-no-ice\/hubu\/blob\/main\/docs\/budget-architecture\.md"/);
});

test("keeps managed credential locations out of the first-run profile", async () => {
  const [examples, credentials, localStack, readme] = await Promise.all([
    readFile(new URL("../../docs/configuration/local-stack/v1/examples.md", import.meta.url), "utf8"),
    readFile(new URL("../../docs/configuration/local-stack/v1/credentials-toml.md", import.meta.url), "utf8"),
    readFile(new URL("../../docs/local-stack.md", import.meta.url), "utf8"),
    readFile(new URL("../../README.md", import.meta.url), "utf8"),
  ]);
  assert.doesNotMatch(examples, /^\[files\]$/m);
  assert.doesNotMatch(examples, /^\[opaque\.gongbu_(hubu|caller)\]$/m);
  assert.doesNotMatch(`${localStack}\n${readme}`, /temporary Hubu process|pre-provision(?:ing)? workaround/i);
  assert.match(localStack, /needs no provider\s+credentials/);
  assert.doesNotMatch(localStack, /^\[files\]$|hubu_auth|\.auth-token/m);
  assert.match(credentials, /pipes a fresh executor credential to Gongbu and its SHA-256 hash to Hubu/i);
  assert.match(credentials, /Neither service reads an executor credential from the profile/i);
});

test("promotes complete mode-specific stack examples", async () => {
  const [examples, navigation, examplesResponse, credentialsResponse] = await Promise.all([
    readFile(new URL("../../docs/configuration/local-stack/v1/examples.md", import.meta.url), "utf8"),
    readFile(new URL("../app/lib/docs.ts", import.meta.url), "utf8"),
    render("/configuration/local-stack/v1/examples"),
    render("/configuration/local-stack/v1/credentials-toml"),
  ]);
  const [examplesHtml, credentialsHtml] = await Promise.all([
    examplesResponse.text(),
    credentialsResponse.text(),
  ]);

  assert.match(examples, /## Sandbox: complete stack without live spend/);
  assert.doesNotMatch(examples, /## Hubu-only: governance without an execution plane|--mode hubu-only/);
  assert.match(examples, /hubu stack init --mode live/);
  assert.match(examples, /Decisions-only is a future advanced concept and is not currently supported/);
  assert.match(examples, /## Live: Gemini Developer API and FLUX\.2/);
  assert.match(examples, /service` maps to the Keychain Access \*\*Where\*\* field/);
  assert.match(examples, /account` maps to the Keychain Access \*\*Account\*\* field/);
  assert.match(examples, /matching \*\*Name\*\* alone is insufficient/);
  assert.equal((examples.match(/hubu stack select --profile/g) ?? []).length, 2);
  assert.doesNotMatch(examples, /security find-generic-password/);
  assert.match(examples, /hubu\.gemini-3\.1-flash-lite-image\.text-to-image\/v1/);
  assert.match(examples, /hubu\.gemini-3\.1-flash-image\.text-to-image\/v1/);
  assert.match(examples, /hubu\.flux-2-pro\.text-to-image\/v1/);
  assert.match(examples, /`hubu stack doctor` is the authoritative validation path/);
  assert.match(examples, /production_validated = false` until a generation has been\s+rendered/);
  assert.match(examples, /one-time import from an existing macOS Keychain/);
  assert.match(examples, /hubu stack render --stage-live[\s\S]*hubu stack doctor/);
  assert.match(examplesHtml, /href="[^"]*live-providers#install-a-protected-live-stack"/);
  assert.match(credentialsHtml, /hubu provider-key set bfl_flux2_pro --passphrase/);
  assert.match(examples, /## Keep sandbox and live profiles separate/);
  assert.doesNotMatch(examples, /Provider-disabled local-stack variation/);
  assert.doesNotMatch(examples, /Live-profile review checklist/);
  assert.doesNotMatch(examples, /External-service variations/);
  assert.match(navigation, /Start here[^\n]*Complete stack examples/);
  assert.match(examplesHtml, /id="edit-credentialstoml"/);
  assert.match(credentialsHtml, /href="\/configuration\/local-stack\/v1\/examples#edit-credentialstoml"/);
});

test("renders the concise canonical overview", async () => {
  const response = await render("/docs/overview");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /Why Hubu and Gongbu/);
  assert.match(html, /Hubu governs resources\. Gongbu performs the work\./);
  assert.match(html, /Experimental and local-first/);
  assert.match(html, /What works today/);
  assert.match(html, /href="\/docs\/external-executor"/);
  assert.doesNotMatch(html, /budget administration/);
  assert.doesNotMatch(html, /What Hubu Does Today|Crates|Local Developer Tools/);
});

test("uses GitHub tree URLs for repository directory links", async () => {
  const response = await render("/docs/spend-lifecycle");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /github\.com\/hacker-no-ice\/hubu\/tree\/main\/crates\/hubu-core/);
  assert.doesNotMatch(html, /github\.com\/hacker-no-ice\/hubu\/blob\/main\/crates\/hubu-core["#]/);
});

test("uses document navigation for deployed subpage reliability", async () => {
  const sources = await Promise.all([
    readFile(new URL("../app/page.tsx", import.meta.url), "utf8"),
    readFile(new URL("../app/components/DocsShell.tsx", import.meta.url), "utf8"),
    readFile(new URL("../app/components/Search.tsx", import.meta.url), "utf8"),
  ]);
  assert.doesNotMatch(sources.join("\n"), /next\/link|<Link\b/);
});

test("publishes the high-level topology and four focused component drills", async () => {
  const [html, script, styles, publishedHtml] = await Promise.all([
    readFile(new URL("../architecture/index.html", import.meta.url), "utf8"),
    readFile(new URL("../architecture/architecture.js", import.meta.url), "utf8"),
    readFile(new URL("../architecture/architecture.css", import.meta.url), "utf8"),
    readFile(new URL("../public/architecture/index.html", import.meta.url), "utf8"),
  ]);
  assert.equal(publishedHtml, html);
  assert.match(html, /src="\/brand\/hubu-wordmark\.svg"/);
  assert.match(html, />\/ architecture</);
  assert.match(html, /FULL SERVICE TOPOLOGY/);
  assert.doesNotMatch(html, /HIGH-LEVEL TOPOLOGY/);
  assert.match(html, /Every process and owned store, for readers who want the detail\./);
  assert.match(html, /Hubu governs every billable operation/);
  assert.doesNotMatch(html, /Hubu governs every request/);
  assert.match(html, /AGENT ADAPTER PROCESS/);
  assert.match(html, /Operation registry SQLite/);
  assert.match(html, /HUBU CLIENT/);
  assert.match(html, /GONGBU CLIENT/);
  assert.match(html, /Hubu HTTP API/);
  assert.match(html, /Hubu SQLite/);
  assert.match(html, /Execution API/);
  assert.match(html, /Temporal worker/);
  assert.match(html, /Provider catalog \+ execution/);
  assert.match(html, /catalog · validate · persist · schedule/);
  assert.match(html, /submit once \+ resume poll/);
  assert.match(html, /Gongbu SQLite/);
  assert.match(html, /executions · checkpoints · receipts/);
  assert.match(html, /Provider APIs/);
  assert.match(html, /id="detail-diagram"/);
  assert.match(html, /id="tab-registration"[^>]+aria-controls="component-panel"/);
  assert.match(html, /id="component-panel"[^>]+role="tabpanel"[^>]+aria-labelledby="tab-registration"/);
  assert.deepEqual(
    [...html.matchAll(/role="tab"[^>]+data-component="([^"]+)"/g)].map((match) => match[1]),
    ["registration", "policy", "budgets", "executor"],
  );
  assert.match(script, /Owner user/);
  assert.match(script, /Agent identity/);
  assert.match(script, /Evaluate every rule, then decide/);
  assert.match(script, /deny > needs approval > allow > default/);
  assert.match(script, /Version, reserve, then finalize/);
  assert.match(script, /settle · release · reconcile/);
  assert.match(script, /Execute only approved work/);
  assert.match(script, /Provider contract validation/);
  assert.match(script, /generation POST once/);
  assert.match(script, /same provider operation · read-only polling/);
  assert.match(script, /never resubmit after an ambiguous post-transmission interruption/);
  assert.match(script, /setAttribute\("aria-labelledby", selectedTab\.id\)/);
  assert.match(script, /ArrowRight/);
  assert.match(script, /ArrowLeft/);
  assert.match(script, /event\.key === "Home"/);
  assert.match(script, /event\.key === "End"/);
  assert.match(script, /tab\.tabIndex = selected \? 0 : -1/);
  assert.match(styles, /@media \(max-width: 640px\)/);
  assert.match(styles, /\.detail-diagram\.is-relations \{ grid-template-columns: 1fr; \}/);
  assert.doesNotMatch(script, /asking Hubu to settle, release, or reconcile/);
  assert.doesNotMatch(html, /admin \+ lifecycle → Hubu/);
  assert.doesNotMatch(`${html}\n${script}`, /v4\.2|Unified MCP <code>|data-stage-button|play-flow|setInterval/);
});

test("leads the architecture page with a five-step single-request walkthrough", async () => {
  const html = await readFile(new URL("../architecture/index.html", import.meta.url), "utf8");
  const walkthroughStart = html.indexOf('<section id="walkthrough"');
  const topologyStart = html.indexOf('<section id="topology"');
  const componentsStart = html.indexOf('<section id="components"');
  assert.ok(walkthroughStart > html.indexOf('<section class="hero">'), "walkthrough follows the hero");
  assert.ok(topologyStart > walkthroughStart, "walkthrough appears before the full topology");
  assert.ok(componentsStart > topologyStart, "component drills follow the full topology");

  const walkthrough = html.slice(walkthroughStart, topologyStart);
  assert.match(walkthrough, /FOLLOW ONE REQUEST/);
  assert.match(walkthrough, /<h2 id="walkthrough-title">One governed request,<br \/>five steps\.<\/h2>/);
  assert.match(walkthrough, /<ol class="request-flow" aria-label="Lifecycle of one governed request">/);
  const steps = [...walkthrough.matchAll(/<li class="flow-step (agent|hubu|gongbu)">[\s\S]*?<strong>([^<]+)<\/strong>/g)];
  assert.deepEqual(
    steps.map((match) => [match[1], match[2]]),
    [
      ["agent", "Agent asks for work"],
      ["hubu", "Check identity, policy, and budget"],
      ["hubu", "Authorize and reserve"],
      ["gongbu", "Execute with the provider"],
      ["hubu", "Settle, release, or reconcile"],
    ],
  );
  assert.match(walkthrough, /HUBU · CONTROL PLANE/);
  assert.match(walkthrough, /GONGBU · EXECUTION PLANE/);
  assert.match(walkthrough, /never a provider key/);
  assert.match(walkthrough, /which authenticates to Hubu on its behalf/);
  assert.doesNotMatch(walkthrough, /carrying only its Hubu credential/);
  assert.match(walkthrough, /run by Gongbu, the first-party executor/);
  assert.match(walkthrough, /<a href="\/docs\/external-executor">executor credential<\/a>/);
  assert.doesNotMatch(walkthrough, /Every billable call follows|Provider keys live only in Gongbu/);

  const jumpLinks = [...html.matchAll(/<nav class="hero-meta"[\s\S]*?<\/nav>/g)][0][0];
  const targets = [...jumpLinks.matchAll(/href="#([^"]+)"/g)].map((match) => match[1]);
  assert.deepEqual(targets, ["walkthrough", "topology", "components"]);
  for (const id of targets) assert.match(html, new RegExp(`id="${id}"`));

  assert.match(
    html,
    /<a href="\/architecture\/internal\/">Engineering explorer <span class="nav-note">\(for contributors\)<\/span> ↗<\/a>/,
  );
});

test("publishes the original engineering architecture explorer separately", async () => {
  const [source, published] = await Promise.all([
    readFile(new URL("../../architecture/index.html", import.meta.url), "utf8"),
    readFile(new URL("../public/architecture/internal/index.html", import.meta.url), "utf8"),
  ]);
  assert.match(source, /Agent Spend Control Plane/);
  assert.match(source, /Major Components/);
  assert.equal(published, source);
});

test("builds the direct hubustack.dev Cloudflare deployment target", async () => {
  const config = JSON.parse(
    await readFile(new URL("../dist/server/wrangler.json", import.meta.url), "utf8"),
  );
  assert.equal(config.name, "hubustack-docs");
  assert.equal(config.workers_dev, false);
  assert.equal(config.preview_urls, false);
  assert.deepEqual(config.routes, [
    { pattern: "hubustack.dev", custom_domain: true },
  ]);
  assert.equal(config.assets.binding, "ASSETS");
  assert.equal(config.assets.directory, "../client");
  assert.equal(config.assets.run_worker_first, undefined);
  assert.deepEqual(config.images, { binding: "IMAGES" });
});

test("feedback is discoverable and renders usable public intake links", async () => {
  const home = await (await render()).text();
  assert.match(home, /href="\/docs\/feedback">Send feedback/);
  const response = await render("/docs/feedback");
  assert.equal(response.status, 200);
  const html = await response.text();
  assert.match(html, /issues\/new\?template=bug.md/);
  assert.match(html, /issues\/new\?template=idea.md/);
  assert.match(html, /hubu_prepare_feedback/);
  assert.match(html, /Manual fallback/);
  assert.match(html, /explicit authorization/);
});

test("publishes canonical and share metadata for the static architecture page", async () => {
  const html = await readFile(new URL("../dist/client/architecture/index.html", import.meta.url), "utf8");
  assert.match(html, /<link rel="canonical" href="https:\/\/hubustack\.dev\/architecture\/"/);
  assert.match(html, /<meta property="og:title" content="Architecture · Hubu Docs"/);
  assert.match(html, /<meta property="og:image" content="https:\/\/hubustack\.dev\/og-architecture\.png"/);
  assert.match(html, /<meta name="twitter:card" content="summary_large_image"/);
  assert.match(html, /<link rel="icon" href="\/favicon\.svg" type="image\/svg\+xml"/);
});

test("applies baseline security headers to Worker responses and static assets", async () => {
  const expected = {
    "strict-transport-security": "max-age=31536000; includeSubDomains",
    "x-content-type-options": "nosniff",
    "referrer-policy": "strict-origin-when-cross-origin",
    "content-security-policy": "frame-ancestors 'none'",
  };
  for (const pathname of ["/", "/docs/local-stack", "/docs/nope"]) {
    const response = await render(pathname);
    for (const [name, value] of Object.entries(expected)) {
      assert.equal(response.headers.get(name), value, `${name} on ${pathname}`);
    }
  }
  // Static assets are served by Cloudflare before the Worker, so they rely on _headers.
  const rules = (await readFile(new URL("../dist/client/_headers", import.meta.url), "utf8")).toLowerCase();
  assert.match(rules, /^\/\*$/m);
  for (const [name, value] of Object.entries(expected)) {
    assert.ok(rules.includes(`${name}: ${value.toLowerCase()}`), `_headers lacks ${name}`);
  }
});

test("heading slugger matches github-slugger, including collisions with suffixed headings", async () => {
  const { createSlugger, githubSlug, headingText } = await import("../scripts/heading-ids.mjs");
  assert.equal(githubSlug("V4.4 Executor Request Identity"), "v44-executor-request-identity");
  assert.equal(githubSlug("Edit credentials.toml"), "edit-credentialstoml");
  assert.equal(githubSlug("schema_version"), "schema_version");
  const slug = createSlugger();
  assert.deepEqual(["Foo", "Foo-1", "Foo", "Foo"].map(slug), ["foo", "foo-1", "foo-2", "foo-3"]);

  const { Marked, Renderer } = await import("marked");
  const seen = [];
  const renderer = new Renderer();
  renderer.heading = function ({ tokens }) {
    seen.push(headingText(this.parser, tokens));
    return "";
  };
  new Marked({ renderer }).parse("## **Setup** with [a link](x), `code` &amp; *em*\n");
  assert.deepEqual(seen, ["Setup with a link, code & em"]);
});

test("heading ids follow GitHub's slug rules and the table of contents matches them", async () => {
  const contract = await (await render("/docs/spend-executor-contract")).text();
  // GitHub drops "." rather than hyphenating it.
  assert.match(contract, /id="v44-executor-request-identity"/);
  assert.match(contract, /href="#v44-executor-request-identity"/);
  assert.doesNotMatch(contract, /id="v4-4-executor-request-identity"/);

  const providers = await (await render("/configuration/local-stack/v1/providers-toml")).text();
  // Inline code headings use the code text, keeping underscores, with no "code-" wrapper.
  assert.match(providers, /<h3 id="schema_version">/);
  assert.doesNotMatch(providers, /id="code-/);

  const source = await readFile(new URL("../app/generated-docs.ts", import.meta.url), "utf8");
  const documents = JSON.parse(source.slice(source.indexOf("["), source.lastIndexOf("]") + 1));
  for (const document of documents) {
    const ids = new Set([...document.html.matchAll(/ id="([^"]+)"/g)].map((match) => match[1]));
    for (const heading of document.headings) {
      assert.ok(ids.has(heading.id), `${document.slug}: "On this page" entry #${heading.id} has no matching heading`);
    }
  }
});
