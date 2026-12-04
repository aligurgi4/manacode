# Security Policy

## Supported versions

MANACODE is pre-1.0 and has no released versions yet. Security fixes are applied
to the current development branch. There is no long-term support commitment for
the Phase 1 skeleton.

## Reporting a vulnerability

Please do not open a public issue for a suspected vulnerability. Use the
repository's private security advisory feature on GitHub, or contact the
maintainers through the private channel configured for the repository.

Include as much of the following as possible:

- A description of the issue and its impact.
- The affected commit, version, or component.
- Reproduction steps or a minimal proof of concept.
- Any relevant logs, with secrets and personal data removed.

Do not include live API keys, access tokens, or other credentials in a report.
Maintainers will acknowledge reports as soon as practical and coordinate a fix
and disclosure timeline with the reporter.

## Scope

The current Step 1 scope covers the Rust workspace skeleton:

- `manacoded`
- `manacode-cli`
- `manacode-core`
- `manacode-ipc`
- `manacode-store`
- `manacode-testkit`
- Build, dependency, and licensing configuration

IPC, database, provider, agent, and desktop functionality are not implemented
yet. Reports about those planned components are still welcome if they identify
a design-level security risk.

## Handling secrets

- Never commit API keys, tokens, passwords, or private keys.
- Use the Linux Secret Service for runtime secrets once that integration exists.
- Keep local environment files out of version control; `.env` and `.env.*` are
  ignored except for `.env.example`.
- If a secret is committed accidentally, treat it as compromised and rotate it.
