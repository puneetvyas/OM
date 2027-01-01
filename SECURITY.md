# Security policy

## Report a problem

**Do not open a public issue.** Use GitHub's [private report form](https://github.com/puneetvyas/OM/security/advisories/new). Describe what an attacker could do and how to reproduce it. Leave out real credentials and account details.

One person maintains OM in their spare time, so there is no promised response time. Please allow a fix to be released before you publish details.

Only the newest commit on `main` receives fixes.

## What counts

- A way to send, change or repeat an order without the Risk Gate, or after a Halt
- A way to read credentials, or to make OM write them to a log, a file or the socket
- A change to the audit log that verification does not notice
- A way for another user of the computer to reach the service or its files
- A weakness in how OM talks to Zerodha: TLS, sign-in, or reading its replies

## What OM protects, and what it does not

| Area | Today |
| --- | --- |
| Access tokens and the audit key | In the macOS Keychain. Clients never receive them |
| Order ledger | A file only its owner can read. **It is not encrypted** |
| Audit log | Entries are chained with a secret key, and a signed anchor is kept outside the database |
| Local socket | Only the same user can connect. **Any program running as that user can place paper orders** |
| Idle lock (`SEC-2`) | **Not built** |
| Connections to Zerodha | The system's `curl`, with user configuration ignored. The feed uses `rustls` |
| `OM_AUDIT_HMAC_KEY`, `OM_KITE_API_KEY` | Read from the environment, which other programs of the same user may see. Use the first only for development |
| Demo mode | Uses a published audit key, its own folder and its own socket. Never keep real data there |
| Malware running as you, or as an administrator | Not protected against |

An independent security review (`SEC-9`) is required before live trading.

## Disclaimer

OM is provided **"AS IS"** under the [Apache License, Version 2.0](LICENSE), without warranty of any kind. The author and contributors accept no responsibility or liability for how you choose to use, configure, or operate this software, or for any resulting financial, operational, or regulatory outcomes.

## Dependencies

Advisories, licences and sources can be checked locally with `cargo deny`. Accepted advisories, each with a reason, are in [deny.toml](deny.toml).
