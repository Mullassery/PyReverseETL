# ADR-0002: Boundaries between the four products

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** the maintainer

## Context

Squid-CRM, PyCustomerHub, PyOutreach and PyReverseETL work together, and each
must also work alone. Until now PyReverseETL read database views of
PyCustomerHub and PyOutreach, so a change to their tables could break it. This
record is kept once, here, and the other three point to it.

## Decision

| | Decision | Kept by |
|---|---|---|
| 1 | Every repository owns its database | `check.py`: tables a product must not have |
| 2 | None reads another's database | `check.py`: queries and documented commands |
| 3 | PyCustomerHub makes the global customer id | contract `customer.identity.v1` |
| 4 | Squid-CRM owns the CRM's records | `ownership.json` |
| 5 | PyOutreach owns journeys and what is sent | `ownership.json` |
| 6 | PyReverseETL owns shared transport: retries, dead letters, replay | `ownership.json` |
| 7 | Consent is governed outside PyOutreach (PyConsent, PyDSR, PyPrivacyCore). A withdrawal goes straight to whoever sends, never through a scheduled sync | each repository's consent tests |
| 8 | Events between products follow `event.v1` | `check.py`, and tests that check real events |
| 9 | Every integration belongs to one tenant | each repository's tenant tests |
| 10 | Code for another product is in an adapter | review |
| 11 | A failed delivery is tried again here. Whether to write to someone again is PyOutreach's decision | review |
| 12 | Agents use tools they were given permission for | PyOutreach's permission tests |
| 13 | Each product installs and runs alone | `check.py`: no dependency on another |
| 14 | StatGuardian can check what is moved, before it is sent | `execute --statguardian-url` |
| 15 | A supported API version does not break | additions only within `v1` |

The contracts, who makes which event, and who owns what are in
[`schemas/shared`](../../schemas/shared). They are written here and copied
unchanged to the other three; `check.py` fails when a copy differs.

`/api/v1/<product>/` is the versioned address of each product. Older addresses
keep working beside it.

## Consequences

- PyReverseETL reads the feeds of the other products (source `api`) with a
  token of one tenant. The database views stay until the next major version,
  for those who use them.
- A new event or field is added here first, then copied.
- PyCustomerHub's table `campaigns` holds the advertising campaigns that
  conversions are credited to. It sends nothing, so it stays there.
- `check.py` finds names, not intent: it cannot see that a feature belongs
  somewhere else. For a new feature, ask who owns the capability and its data,
  who may change it, who uses it, and what happens when its owner is away.
