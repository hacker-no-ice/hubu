import { documents } from "../generated-docs";

export type Doc = (typeof documents)[number];

export const navGroups = [
  { label: "Start here", items: [["Overview", "overview"], ["Why Hubu", "why-hubu"], ["Local stack quick start", "local-stack"], ["Complete stack examples", "configuration/local-stack/v1/examples"], ["Roadmap", "roadmap"], ["Send feedback", "feedback"], ["FAQ", "faq"]] },
  { label: "Demos", items: [["All demos", "demos"], ["Sandbox: registration to settlement", "demos/sandbox"], ["Local stack: real providers", "demos/local-stack"]] },
  { label: "Core concepts", items: [["Agent registration", "agent-registration"], ["Policy engine", "policy-engine"], ["Spend lifecycle", "spend-lifecycle"], ["Gongbu execution", "gongbu-execution"], ["Unified MCP", "unified-mcp"], ["MCP tool catalog", "mcp-tool-consolidation"], ["Threat model", "threat-model"], ["Owner presence", "owner-presence"]] },
  { label: "Configure the stack", items: [["Configuration reference", "configuration/local-stack/v1"], ["stack.toml", "configuration/local-stack/v1/stack-toml"], ["credentials.toml", "configuration/local-stack/v1/credentials-toml"], ["providers.toml", "configuration/local-stack/v1/providers-toml"], ["Decision guides", "configuration/local-stack/v1/decisions"]] },
  { label: "Operations & runbooks", items: [["CLI administration", "cli"], ["Managing a local stack", "operations/managing-a-stack"], ["Admin web UI", "admin-ui"], ["Ledger history", "ledger-history"], ["Local demo", "operations/local-demo"], ["Gongbu server (advanced)", "operations/gongbu-server"], ["Live provider operations", "operations/live-providers"], ["Gemini provider contract", "operations/gemini-provider-contract"], ["FLUX.2 provider contract", "operations/flux-provider-contract"], ["Provider catalog check", "operations/catalog-check"], ["Upgrading to v0.3.2", "operations/upgrading-to-v0.3.2"], ["Upgrading to v0.3.1", "operations/upgrading-to-v0.3.1"], ["Upgrading to v0.3.0", "operations/upgrading-to-v0.3.0"], ["Upgrading to v0.2.5", "operations/upgrading-to-v0.2.5"], ["Upgrading to v0.2.4", "operations/upgrading-to-v0.2.4"], ["Releases", "operations/releases"]] },
  { label: "Protocols & reference", items: [["HTTP API amounts", "api-amounts"], ["Spend executor contract", "spend-executor-contract"], ["Executor conformance", "executor-conformance"], ["Provider pack schema", "provider-packs"]] },
  { label: "Advanced integrations", items: [["Executor support", "external-executor"]] },
  { label: "Experimental integrations", items: [["ChatGPT MCP tunnel", "operations/chatgpt-mcp-tunnel"]] },
] as const;

export const searchDocuments = documents.map(({ slug, href, title, excerpt }) => ({ slug, href, title, excerpt }));

export function getDocument(slug: string) {
  return documents.find((doc) => doc.slug === slug);
}

// Pagination uses the curated navigation labels, which are shorter than some
// document titles (the overview's title is the "Hubu / 户部" brand line).
export function adjacentDocuments(slug: string) {
  const order: (readonly [string, string])[] = navGroups.flatMap((group): (readonly [string, string])[] => [...group.items]);
  const index = order.findIndex(([, itemSlug]) => itemSlug === slug);
  const link = (position: number) => {
    const [label, itemSlug] = order[position];
    const document = getDocument(itemSlug);
    return document ? { href: document.href, label } : undefined;
  };
  return {
    previous: index > 0 ? link(index - 1) : undefined,
    next: index >= 0 && index < order.length - 1 ? link(index + 1) : undefined,
  };
}
