# Security policy

## Reporting a vulnerability

Report security issues privately through GitHub Private Vulnerability Reporting on the `tashimotor/tasktwine` repository (Security tab, Report a vulnerability). Public Issues and Pull Requests must not contain vulnerability details, exploits, or unpatched findings.

Include the affected component, reproduction steps, and impact. Redact OAuth tokens, client secrets, authorization codes, and personal task data from any logs or attachments.

## Scope

Reports are relevant for these components:

- OAuth PKCE flow, token refresh, and Keychain or file token storage
- Local SQLite state database and configuration parsing
- macOS LaunchAgent generation, binary signing checks, and Full Disk Access or Reminders handling
- Google Tasks MCP and Apple Reminders data exchange
