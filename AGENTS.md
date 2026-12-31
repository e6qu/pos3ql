# AGENTS.md

Project documents: [README.md](README.md), [PLAN.md](PLAN.md), [BUGS.md](BUGS.md), [architecture](docs/architecture.md), and [docs/terminology.md](docs/terminology.md).
Development and review workflow: [CONTRIBUTING.md](CONTRIBUTING.md).

## Boyscout Rule

Leave every file better than you found it. Fix every bug you encounter, including incidental ones. Do not defer fixable work by filing it in BUGS.md, splitting it into a follow-up, or calling it unrelated. Record a bug only when an external blocker or genuine intractability prevents a fix, and state that blocker. `tools/check-bugs.sh` enforces this rule.

## Engineering rules

- Match vanilla PostgreSQL strictly at the [public interface](PLAN.md#the-public-interface), with the documented exception for object-store durability and failover. Reject unsupported client-visible behavior explicitly.
- Do not reproduce PostgreSQL internals: plan choice, costs and estimates, `EXPLAIN` figures, unspecified row order, physical sizes, and storage layout are pos3ql's own, chosen for object storage. Never refuse a statement because such a figure cannot be reproduced.
- Do not use silent fallbacks or add needless wrappers. Prefer explicit settings and arguments to hidden choices or implicit defaults. Retries and backoff must preserve the requested behavior.
- Backward compatibility with earlier pos3ql versions is not required. Preserve PostgreSQL compatibility and reject unsupported stored formats explicitly.
- Fix bug classes structurally: use types, parse boundaries, and choke points that make invalid states unrepresentable.
- Runtime memory is fixed at startup. No post-startup heap allocation, growing pools, or allocating sorts. Exhaustion is a named error. Runtime dependencies are `libc` and the isolated, budgeted rustls object-store TLS component.
- Object storage is the sole durable tier for deployments. RAM and local disk are caches. Pos3ql's transactional assurance is bounded by the durability, consistency and atomic publication guarantees of the configured object store. Qualify those capabilities and state which failures a successful commit survives. Base behavior on capabilities through the provider-neutral storage contract.
- Keep each SQL transaction atomic at every supported size. Small transactions fit the in-memory staging window. Bulk transactions use the store's qualified guarantees to publish ordered batches. Any bulk mode with weaker acknowledgement or atomicity must be explicit and document its failure and retry behavior.
- Spell names out as defined in [docs/terminology.md](docs/terminology.md).
- Keep comments and docs concise. Explain non-obvious invariants and externally visible behavior, not a line-by-line restatement of code.
- Write user guidance in plain language. Explain technical terms at first use, add concrete user examples, and distinguish current behavior from future goals. Preserve exact limits, errors, and provenance in technical guides.

## Change rules

- Update PLAN.md and BUGS.md in every PR.
- Do not put phase numbers or BUG IDs in source comments.
- Preserve provenance for stated facts and downloaded artifacts.
- Every commit message is exactly one line, at most 80 characters, without a body, trailers, AI attribution, or authored-by/co-authored-by text. Use ordinary Git author metadata.
- PRs are squash-merged after every required check passes on the checked head. Supply the subject and an explicitly empty body; one commit is sufficient.
- Batch related implementation, tests, fixes, and documentation into one complete PR. Do not create micro-PRs or defer connected work without a real blocker.
