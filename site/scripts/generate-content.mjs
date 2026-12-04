import { cp, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Marked, Renderer } from "marked";
import { createSlugger, headingText } from "./heading-ids.mjs";

const siteRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = path.resolve(siteRoot, "..");
const docsRoot = path.join(repoRoot, "docs");
const engineeringRoot = path.join(siteRoot, "content/engineering");
const githubRoot = "https://github.com/hacker-no-ice/hubu/blob/main/";
const siteOrigin = "https://hubustack.dev";

async function markdownPaths(directory) {
  const entries = await readdir(directory, { withFileTypes: true });
  const nested = await Promise.all(entries.map((entry) => {
    const target = path.join(directory, entry.name);
    return entry.isDirectory() ? markdownPaths(target) : entry.name.endsWith(".md") ? [target] : [];
  }));
  return nested.flat().sort();
}

// Maintainer-only or internal docs. They stay in the repository but are not
// published: no page, search entry, sitemap URL, or navigation item. Because
// they are absent from sourceToSlug, links from published pages to them fall
// back to GitHub blob URLs.
const unpublishedSources = new Set([
  "docs/budget-architecture.md", // budget internals and lock order
  "docs/governance-observability.md", // internal lifecycle evidence foundation
  "docs/governance-observability-qualification.md", // maintainer validation evidence
  "docs/ledger-accounting.md", // ledger posting internals
  "docs/operations/repository-security.md", // repository/CI hardening for maintainers
  "docs/operations/dependabot-triage.md", // maintainer dependency triage routine
  "docs/operations/benchmarking.md", // developer benchmarking
  "docs/operations/gongbu-sandbox.md", // developer manual-test sandbox
  "docs/operations/live-provider-testing.md", // superseded; the site redirects to live-providers
  "docs/operations/publishing-releases.md", // maintainer release publication runbook
]);

// Whole folders of internal docs. Every Markdown file under them stays
// unpublished, including files added later.
const unpublishedDirectories = [
  "docs/specs/", // release tech specs
];


const repoRelative = (file) => path.relative(repoRoot, file).split(path.sep).join("/");
const allSourceFiles = await markdownPaths(docsRoot);
for (const excluded of unpublishedSources) {
  if (!allSourceFiles.some((file) => repoRelative(file) === excluded)) {
    throw new Error(`Unpublished docs list names a missing file: ${excluded}`);
  }
}
const isUnpublished = (file) => {
  const relative = repoRelative(file);
  return unpublishedSources.has(relative) || unpublishedDirectories.some((directory) => relative.startsWith(directory));
};
const sourceFiles = allSourceFiles.filter((file) => !isUnpublished(file));
const sourceToSlug = new Map(sourceFiles.map((file) => {
  const sourcePath = path.relative(repoRoot, file).split(path.sep).join("/");
  const slug = sourcePath
    .replace(/^docs\//, "")
    .replace(/\/index\.md$/, "")
    .replace(/\.md$/, "");
  return [sourcePath, slug];
}));

function publicHref(slug) {
  if (slug === "demos") return "/demos";
  if (slug.startsWith("demos/")) return `/${slug}`;
  return slug.startsWith("configuration/local-stack/v1") ? `/${slug}` : `/docs/${slug}`;
}

function escapeAttribute(value) {
  return value.replaceAll("&", "&amp;").replaceAll('"', "&quot;").replaceAll("<", "&lt;");
}

function plainText(markdown) {
  return markdown
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/!\[[^\]]*\]\([^)]*\)/g, " ")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/[#>*_|~-]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
}

// Meta descriptions end on a word boundary instead of mid-word.
function summarize(text, limit = 160) {
  if (text.length <= limit) return text;
  const cut = text.slice(0, limit - 1);
  const boundary = cut.lastIndexOf(" ");
  return `${(boundary > limit / 2 ? cut.slice(0, boundary) : cut).replace(/[\s,;:.]+$/, "")}…`;
}

// Returns the page HTML and its level-2 headings (for "On this page"), both
// from one render pass so table-of-contents links always match heading ids.
function renderMarkdown(markdown, sourcePath, { preserveRootRelativeLinks = false } = {}) {
  const renderer = new Renderer();
  const slug = createSlugger();
  const headings = [];
  renderer.heading = function ({ tokens, depth }) {
    const inner = this.parser.parseInline(tokens);
    const text = headingText(this.parser, tokens);
    const id = slug(text);
    if (depth === 2) headings.push({ text, id });
    return `<h${depth} id="${id}">${inner}<a class="heading-anchor" href="#${id}" aria-label="Link to ${escapeAttribute(text)}">#</a></h${depth}>`;
  };
  renderer.code = function (token) {
    const block = Renderer.prototype.code.call(this, token);
    return `<div class="code-block">${block}<button class="copy-code" type="button" data-copy-code hidden>Copy</button></div>`;
  };
  renderer.link = function ({ href, title, tokens }) {
    const text = this.parser.parseInline(tokens);
    let resolved = href;
    if (href.startsWith("#") || (preserveRootRelativeLinks && href.startsWith("/") && !href.startsWith("//"))) resolved = href;
    else if (!/^[a-z]+:/i.test(href) && !href.startsWith("//")) {
      const [linkPath, hash = ""] = href.split("#", 2);
      const sourceTarget = path.posix.normalize(path.posix.join(path.posix.dirname(sourcePath), linkPath));
      if (sourceToSlug.has(sourceTarget)) resolved = `${publicHref(sourceToSlug.get(sourceTarget))}${hash ? `#${hash}` : ""}`;
      else if (sourceTarget === "architecture" || sourceTarget === "architecture/index.html") resolved = `/architecture/${hash ? `#${hash}` : ""}`;
      else {
        let targetIsDirectory = false;
        try {
          targetIsDirectory = statSync(path.join(repoRoot, sourceTarget)).isDirectory();
        } catch {
          // Missing repository targets remain blob links so stale links are visible.
        }
        const githubTargetRoot = targetIsDirectory ? githubRoot.replace("/blob/", "/tree/") : githubRoot;
        resolved = `${githubTargetRoot}${sourceTarget}${hash ? `#${hash}` : ""}`;
      }
    }
    return `<a href="${escapeAttribute(resolved)}"${title ? ` title="${escapeAttribute(title)}"` : ""}>${text}</a>`;
  };
  const html = new Marked({ renderer, gfm: true }).parse(markdown);
  return { html, headings };
}

const documents = [];
for (const file of sourceFiles) {
  const sourcePath = path.relative(repoRoot, file).split(path.sep).join("/");
  const markdown = await readFile(file, "utf8");
  const title = markdown.match(/^#\s+(.+)$/m)?.[1]?.replace(/`/g, "") ?? path.basename(file, ".md");
  const body = markdown.replace(/^#\s+.+$/m, "");
  documents.push({
    slug: sourceToSlug.get(sourcePath),
    href: publicHref(sourceToSlug.get(sourcePath)),
    title,
    excerpt: plainText(body).slice(0, 190),
    description: summarize(plainText(body)),
    ...renderMarkdown(markdown, sourcePath),
    sourcePath,
    sourceUrl: `${githubRoot}${sourcePath}`,
  });
}

await writeFile(
  path.join(siteRoot, "app/generated-docs.ts"),
  `// Generated from ../docs/**/*.md. Do not edit.\nexport const documents = ${JSON.stringify(documents)} as const;\n`,
);

function requiredString(value, field) {
  if (typeof value !== "string" || !value.trim()) {
    throw new Error(`Engineering post ${field} must be a non-empty string`);
  }
  return value;
}

function publicationDate(value, slug) {
  if (typeof value !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(value)) {
    throw new Error(`Engineering post ${slug} publishedOn must use YYYY-MM-DD`);
  }
  const date = new Date(`${value}T00:00:00.000Z`);
  if (Number.isNaN(date.getTime()) || date.toISOString().slice(0, 10) !== value) {
    throw new Error(`Engineering post ${slug} has an invalid publishedOn date: ${value}`);
  }
  return value;
}

const engineeringMetadata = JSON.parse(await readFile(path.join(engineeringRoot, "posts.json"), "utf8"));
if (!Array.isArray(engineeringMetadata)) {
  throw new Error("Engineering posts.json must contain an array");
}
// Blog categories. Each non-default category has an index at /blogs/<id>, so
// its id is reserved and cannot be used as a post slug.
const blogCategories = ["engineering", "incidents"];
const defaultBlogCategory = "engineering";
const engineeringSlugs = new Set();
const engineeringPosts = [];
for (const metadata of engineeringMetadata) {
  if (!metadata || typeof metadata !== "object" || Array.isArray(metadata)) {
    throw new Error("Each engineering post must be a metadata object");
  }
  const slug = requiredString(metadata.slug, "slug");
  if (!/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(slug) || engineeringSlugs.has(slug) || blogCategories.includes(slug)) {
    throw new Error(`Engineering post slug must be unique and use lowercase words separated by hyphens: ${slug}`);
  }
  engineeringSlugs.add(slug);
  const title = requiredString(metadata.title, `${slug} title`);
  const description = requiredString(metadata.description, `${slug} description`);
  const publishedOn = publicationDate(metadata.publishedOn, slug);
  const category = metadata.category == null ? defaultBlogCategory : requiredString(metadata.category, `${slug} category`);
  if (!blogCategories.includes(category)) {
    throw new Error(`Engineering post ${slug} category must be one of ${blogCategories.join(", ")}: ${category}`);
  }
  const releaseStatus = metadata.releaseStatus == null ? null : requiredString(metadata.releaseStatus, `${slug} releaseStatus`);
  const cover = metadata.cover;
  if (!cover || typeof cover !== "object" || Array.isArray(cover)) {
    throw new Error(`Engineering post ${slug} must provide a cover`);
  }
  const src = requiredString(cover.src, `${slug} cover.src`);
  if (!src.startsWith("/") || src.startsWith("//")) {
    throw new Error(`Engineering post ${slug} cover.src must be a root-relative URL`);
  }
  const alt = requiredString(cover.alt, `${slug} cover.alt`);
  if (!Number.isSafeInteger(cover.width) || cover.width <= 0 || !Number.isSafeInteger(cover.height) || cover.height <= 0) {
    throw new Error(`Engineering post ${slug} cover dimensions must be positive integers`);
  }
  const sourceFile = path.join(engineeringRoot, `${slug}.md`);
  const sourcePath = repoRelative(sourceFile);
  const markdown = await readFile(sourceFile, "utf8");
  if (new Marked().lexer(markdown).some((token) => token.type === "heading" && token.depth === 1)) {
    throw new Error(`Engineering post ${slug} body must not contain an h1; its title comes from posts.json`);
  }
  engineeringPosts.push({
    slug,
    title,
    description,
    publishedOn,
    category,
    releaseStatus,
    cover: { src, width: cover.width, height: cover.height, alt },
    href: `/blogs/${slug}`,
    ...renderMarkdown(markdown, sourcePath, { preserveRootRelativeLinks: true }),
    sourcePath,
  });
}
engineeringPosts.sort((left, right) => {
  if (left.publishedOn !== right.publishedOn) return left.publishedOn > right.publishedOn ? -1 : 1;
  return left.slug < right.slug ? -1 : left.slug > right.slug ? 1 : 0;
});
await writeFile(
  path.join(siteRoot, "app/generated-engineering.ts"),
  `// Generated from content/engineering/posts.json and *.md. Do not edit.\nexport const engineeringPosts = ${JSON.stringify(engineeringPosts)} as const;\n`,
);

// Release pages come from app/releases/vX.Y.Z; a measured release also has report/page.tsx.
const releaseVersion = (name) => name.slice(1).split(".").map(Number);
const releasePaths = (await readdir(path.join(siteRoot, "app/releases"), { withFileTypes: true }))
  .filter((entry) => entry.isDirectory() && /^v\d+\.\d+\.\d+$/.test(entry.name))
  .map((entry) => entry.name)
  .sort((a, b) => { const [x, y] = [releaseVersion(a), releaseVersion(b)]; return y[0] - x[0] || y[1] - x[1] || y[2] - x[2]; })
  .flatMap((name) => {
    const hasReport = statSync(path.join(siteRoot, "app/releases", name, "report/page.tsx"), { throwIfNoEntry: false })?.isFile();
    return hasReport ? [`/releases/${name}`, `/releases/${name}/report`] : [`/releases/${name}`];
  });
const sitemapPaths = ["/", "/architecture/", "/blogs", ...blogCategories.filter((category) => category !== defaultBlogCategory).map((category) => `/blogs/${category}`), "/mascot", "/releases", ...releasePaths, ...documents.map((document) => document.href), ...engineeringPosts.map((post) => post.href)];
await writeFile(
  path.join(siteRoot, "public/sitemap.xml"),
  `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${sitemapPaths
    .map((pathname) => `  <url><loc>${siteOrigin}${pathname}</loc></url>`)
    .join("\n")}\n</urlset>\n`,
);

// The home page's policy tile shows committed rules verbatim, so the excerpt
// can never drift from the policy file it names.
const homePolicyPath = "policies/creative-tiers.yaml";
const homePolicyRules = ["escalate_final_renders", "allow_draft_renders"];
const policyLines = (await readFile(path.join(repoRoot, homePolicyPath), "utf8")).replace(/\r\n/g, "\n").split("\n");
const rulesLine = policyLines.findIndex((line) => line.trim() === "rules:");
if (rulesLine < 0) throw new Error(`${homePolicyPath} has no rules list`);
const policyExcerpt = {
  path: homePolicyPath,
  header: policyLines.slice(0, rulesLine + 1).filter((line) => line.trim() && !line.trimStart().startsWith("#")),
  rules: homePolicyRules.map((id) => {
    const start = policyLines.findIndex((line) => line.trim() === `- id: ${id}`);
    if (start < 0) throw new Error(`${homePolicyPath} has no rule ${id}`);
    let end = start + 1;
    while (end < policyLines.length && policyLines[end].trim() && !/^\s*(- id:|#)/.test(policyLines[end])) end += 1;
    return { id, lines: policyLines.slice(start, end) };
  }),
  ruleCount: policyLines.filter((line) => /^\s*- id:/.test(line)).length,
};
await writeFile(
  path.join(siteRoot, "app/generated-home.ts"),
  `// Generated from ../${homePolicyPath}. Do not edit.\nexport const policyExcerpt = ${JSON.stringify(policyExcerpt)} as const;\n`,
);

const architectureTarget = path.join(siteRoot, "public/architecture");
await rm(architectureTarget, { recursive: true, force: true });
await mkdir(architectureTarget, { recursive: true });
await cp(path.join(siteRoot, "architecture"), architectureTarget, { recursive: true });

const internalArchitectureTarget = path.join(architectureTarget, "internal");
await mkdir(internalArchitectureTarget, { recursive: true });
await cp(path.join(repoRoot, "architecture"), internalArchitectureTarget, { recursive: true });

// Keep the downloadable cartridge intact. Only its hosted presentation changes.
const martySource = path.join(siteRoot, "content/marty");
const [releaseHtml, handheldHtml, browserAudio] = await Promise.all([
  readFile(path.join(martySource, "release-v1.html"), "utf8"),
  readFile(path.join(martySource, "handheld.html"), "utf8"),
  readFile(path.join(martySource, "browser-audio.js"), "utf8"),
]);
const screen = releaseHtml.match(/<div id="game">\s*<canvas id="mainCanvas"[^>]*>[^<]*<\/canvas>\s*<\/div>/)?.[0];
const shell = handheldHtml.split("<!-- GAME_SCREEN -->");
if (!screen || !releaseHtml.includes("</head>") || shell.length !== 2) {
  throw new Error("Cannot place the Marty release canvas in the handheld template");
}
const gameTarget = path.join(siteRoot, "public/mascot/rogue-protocol");
await mkdir(gameTarget, { recursive: true });
const audioConstructor = "this.audio = new Audio(module, this.e);";
const audioContext = "Audio.ctx = new AudioContext();";
if (!releaseHtml.includes(audioConstructor) || !releaseHtml.includes(audioContext)) {
  throw new Error("Cannot locate the released player's audio mixer");
}
const hostedGame = releaseHtml
  .replace("</head>", '<link rel="stylesheet" href="./handheld.css">\n</head>')
  .replace(screen, () => shell[0] + screen + shell[1])
  .replace(audioConstructor, "this.audio = new BrowserAudio(module, this.e);")
  .replace(audioContext, () => audioContext + "\n" + browserAudio);
await writeFile(path.join(gameTarget, "index.html"), hostedGame);

// Clear files generated by older builds before collecting public assets.
await rm(path.join(siteRoot, "public/break-hubu/evidence"), { recursive: true, force: true });

console.log(`Generated ${documents.length} documentation pages, ${engineeringPosts.length} engineering posts, the sitemap, and both architecture visualizers.`);
