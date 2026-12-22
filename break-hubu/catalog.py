"""Resolve the claim catalog that applies to a measured source version."""
import json


def load_catalog(root, release=None):
    directory = root / 'site/app/releases'
    catalog = json.loads((directory / 'claims.json').read_text())
    assessments_path = directory / 'assessments.json'
    assessments = json.loads(assessments_path.read_text()) if assessments_path.exists() else {}
    assessment = assessments.get(release, {})
    overrides = assessments.get(assessment.get('catalogFrom', release), {}).get('catalog', {})
    if assessment.get('catalogFrom') and 'catalog' in assessment:
        local = assessment['catalog']
        overrides = {**overrides, **local, **{key: {**overrides.get(key, {}), **local.get(key, {})}
                                              for key in ('claims', 'challenges', 'kits')}}
    shared = (json.loads((directory / 'shared-credential-c3.json').read_text())
              if assessment.get('sharedCredential') else {})
    # Releases before v0.3.2 keep the C4 and C6 wording they were published with.
    legacy = (json.loads((directory / 'legacy-custody.json').read_text())
              if assessment.get('legacyCustody') else {})
    ci_verdicts = assessment.get('ciKits', {}).get('verdicts', {})
    excluded_claims = set(overrides.get('excludeClaims', []))
    excluded_challenges = set(overrides.get('excludeChallenges', []))
    if shared:
        excluded_challenges.add('C5.6')
    if legacy:
        excluded_challenges.add('C1.7')
    for key in ('claims', 'challenges'):
        catalog[key] = [{**item, **legacy.get(key, {}).get(item['id'], {}),
                         **shared.get(key, {}).get(item['id'], {}),
                         **overrides.get(key, {}).get(item['id'], {})}
                        for item in catalog[key]
                        if item['id'] not in excluded_claims | excluded_challenges
                        and item.get('claim') not in excluded_claims]
    for challenge in catalog['challenges']:
        # These kits need a fresh hosted Mac, so CI measures them instead of run-all.sh.
        if challenge['status'] == 'ci-kit' and challenge['ciKit'] in ci_verdicts:
            challenge['verdict'] = ci_verdicts[challenge['ciKit']]
    retained_kits = {item.get('kit') for item in catalog['challenges']}
    catalog['kits'] = {key: {**value, **shared.get('kits', {}).get(key, {}),
                             **overrides.get('kits', {}).get(key, {})}
                       for key, value in catalog['kits'].items() if key in retained_kits}
    return catalog
