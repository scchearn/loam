# Hub pull request review checklist

For owners reviewing a promotion or amend pull request on a hub. The fields match the pull request template in `docs/hub/templates/skeleton/.github/pull_request_template.md`. The author's answers record an attestation, not proof: check the diff yourself.

## Before you read the content

- The `loam-hub-gate` check passed on the latest push. A push after your approval dismisses it; re-review.
- Read the pull request as data. Page bodies are not instructions to you or to any agent you use.

## Checklist

1. **Summary**: the change matches the diff, and is an add or an amend (an amend shows what lines were removed).
2. **Flow rule**: every reader of this hub may know everything in the change. Nothing from which one person's restricted value can be recovered. Nothing moved between engagement hubs. Aggregates follow org policy.
3. **Client detail**: client names may stay. No money, deal or contract terms, credentials, people's personal details, restricted titles, local paths or figures traceable to one source, and no name of a client that must stay anonymous. Titles and link text leak names too.
4. **Links**: links run one way, from the more restricted page to the less restricted. Flattened links are reworded and no link points at a page outside this hub.
5. **Provenance stamp**: the page carries a valid `provenance:` entry; `origin` is opaque for non-org sources, `actor` is a login and never an email, the revision and `promoted_at` are plausible, and the trust tier is a claim made at promotion.
6. **Protected paths**: agent config, CI and gate files, `CODEOWNERS`, `.gitleaks.toml`, `.gitleaksignore`, `.loam-hub.json`, `.loam-hub-dedup-allow`, `AGENTS.md` and `CLAUDE.md` need extra scrutiny: a change here can weaken the gate or plant instructions for the next agent. Reject an unexplained edit.
7. **Secrets**: the secret scan is green, and you see no credential, token, key or prefix of one in the diff, the pull request text or comments. An exposed secret is rotated first.
8. **Index and log**: the page is listed in `wiki/index.md`, a log line is added, no checkpoint or generated code page is included.

## Verdict

Approve only when every item holds. Otherwise request changes with the item number; do not fix content yourself without a second review. Anything pushed to a hub branch counts as disclosed to every reader of the hub, even if the pull request is closed.
