# Security Policy

## Supported Versions

The following versions are currently supported with security updates:

| Version | Supported          |
| ------- | ------------------ |
| Latest release | :white_check_mark: |
| `main` branch | :white_check_mark: |
| Older versions | :x:                |

## Reporting a Vulnerability

Please do **not** open public issues for security vulnerabilities. Instead, report them privately to the maintainers by using the "Report a vulnerability" feature via GitHub Security Advisories on this repository.

## Response Targets

When a vulnerability is reported, we aim to adhere to the following response targets:

- **Acknowledgment**: Within 5 business days.
- **Status Update**: Within 14 business days.
- **Resolution**: Coordinated disclosure once a patch is ready.

Please note that we do not currently operate a bug bounty program.

## Credential & Environment Security

- **Never commit secrets or credentials** to the repository.
- Store all sensitive configuration (such as `GOOGLE_OAUTH_CLIENT_ID`, `GOOGLE_OAUTH_CLIENT_SECRET`, `GESTALT_BUS_TOKEN`, and LLM API keys) in environment variables or local `.env` files ignored by `.gitignore`.
- Rotate credentials immediately if they are ever exposed.

## CI / CD Security & Permissions

Continuous Integration workflows enforce least-privilege GitHub token permissions (for example, `contents: read` and `issues: write` for issue-planning workflows). All required CI checks must pass before merging pull requests into `main`.
