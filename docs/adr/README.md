# Architecture Decision Records

One file per decision: `NNNN-<kebab-name>.md`, numbered from `0001`, never renumbered.

## Template

```markdown
# ADR-0001: <Decision title>

- **Status:** proposed | accepted | superseded by ADR-NNNN | deprecated
- **Date:** YYYY-MM-DD
- **Deciders:** <names/roles>

## Context

Forces at play, constraints, evidence (capture note, upstream behaviour).

## Decision

What we will do, in one paragraph, present tense.

## Consequences

- Positive:
- Negative:
- Follow-ups:

## Alternatives Considered

| Option | Why rejected |
| :--- | :--- |
```

## Index

| ADR | Title | Status |
| :--- | :--- | :--- |
| [0001](0001-history-sync.md) | History sync & backup import architecture | Accepted |
| [0002](0002-self-updater.md) | Self-updater contract and `latest.json` structure | Accepted |
| [0002](0002-zalo-desktop-backup-v2.md) | Zalo Desktop V2 backup cipher compatibility | Not recorded |
| [0003](0003-changelog-policy.md) | Changelog & release notes policy | Accepted |
| [0004](0004-pure-rust-sync-v2-crypto.md) | Pure-Rust Sync V2 cryptography | Accepted |

> **Numbering conflict:** `0002-self-updater.md` and `0002-zalo-desktop-backup-v2.md` both use number 0002. They are listed as-is until a maintainer resolves the duplicate.

Related domain language lives in [`/GLOSSARY.md`](../../GLOSSARY.md).
