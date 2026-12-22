import type { Verdict } from "./report-types";
import data from "./assessments.json";
import catalog from "./claims.json";
import legacyCustody from "./legacy-custody.json";
import sharedCredential from "./shared-credential-c3.json";

type Claim = (typeof catalog.claims)[number];
export type Challenge = { id: string; claim: string; title: string; status: string; kit?: string; ciKit?: string; verdict?: Verdict; requiresKits?: string[]; reason?: string };
type Kit = { runner?: string; number: string; title: string; question: string; statement: string; setup: string; steps: string[]; verify: string; boundary: string; condition?: string };

type Catalog = {
  claims: Claim[];
  challenges: Challenge[];
  kits: Record<string, Kit>;
};

type CatalogOverrides = {
  excludeClaims?: string[];
  excludeChallenges?: string[];
  claims?: Record<string, Partial<Omit<Claim, "id">>>;
  challenges?: Record<string, Partial<Omit<Challenge, "id" | "claim">>>;
  kits?: Record<string, Partial<Kit>>;
};

// Per-release claim scope, notes and known gaps, shared with the report renderer.
// Measured results come from each release's generated report.ts.
export type ReleaseAssessment = {
  notes: Partial<Record<string, string>>;
  documented: Record<string, "known-gap">;
  catalog?: CatalogOverrides;
  ciKits?: CiKits;
};

// Kits that need a fresh hosted Mac. CI measures them, not run-all.sh.
// `later` names the run of a kit that was added after the release.
type CiKits = { sourceCommit: string; run: string; verdicts: Record<string, Verdict>; later?: Record<string, { sourceCommit: string; run: string }> };

const assessments = data as unknown as Record<string, Partial<ReleaseAssessment> & { catalogFrom?: string; sharedCredential?: boolean; legacyCustody?: boolean }>;

export function assessmentFor(release: string): ReleaseAssessment {
  const assessment = assessments[release];
  const base = assessment?.catalogFrom ? assessments[assessment.catalogFrom]?.catalog : undefined;
  const local = assessment?.catalog;
  const overrides = base && local ? {
    ...base, ...local, claims: { ...base.claims, ...local.claims },
    challenges: { ...base.challenges, ...local.challenges }, kits: { ...base.kits, ...local.kits },
  } : local ?? base;
  const scoped = assessment?.sharedCredential ? {
    ...overrides,
    claims: { ...sharedCredential.claims, ...overrides?.claims },
    challenges: { ...sharedCredential.challenges, ...overrides?.challenges },
    kits: { ...sharedCredential.kits, ...overrides?.kits },
    excludeChallenges: [...(overrides?.excludeChallenges ?? []), "C5.6"],
  } : overrides;
  // Releases before v0.3.2 keep the C4 and C6 wording they were published with.
  const catalog = assessment?.legacyCustody ? {
    ...scoped,
    claims: { ...legacyCustody.claims, ...scoped?.claims },
    challenges: { ...legacyCustody.challenges, ...scoped?.challenges },
    excludeChallenges: [...(scoped?.excludeChallenges ?? []), "C1.7"],
  } : scoped;
  return { notes: assessment?.notes ?? {}, documented: assessment?.documented ?? {}, catalog, ciKits: assessment?.ciKits };
}

export function catalogFor(release: string): Catalog {
  const { catalog: overrides, ciKits } = assessmentFor(release);
  if (!overrides) return catalog;

  const claims = catalog.claims.filter(({ id }) => !overrides.excludeClaims?.includes(id))
    .map((claim) => ({ ...claim, ...overrides.claims?.[claim.id] }));
  const challenges = catalog.challenges.filter(({ id, claim }) =>
    !overrides.excludeClaims?.includes(claim) && !overrides.excludeChallenges?.includes(id))
    .map((challenge): Challenge => ({ ...challenge, ...overrides.challenges?.[challenge.id] }))
    .map((challenge) => challenge.ciKit ? { ...challenge, verdict: ciKits?.verdicts[challenge.ciKit] } : challenge);
  const retainedKits = new Set(challenges.flatMap((challenge) => "kit" in challenge && challenge.kit ? [challenge.kit] : []));
  const kits = Object.fromEntries(Object.entries(catalog.kits)
    .filter(([id]) => retainedKits.has(id))
    .map(([id, kit]) => [id, { ...kit, ...overrides.kits?.[id] }]));
  return { claims, challenges, kits };
}
