# Security policy

Security fixes target `main` and the latest developer preview. Older previews are not maintained.

Use [GitHub private vulnerability reporting](https://github.com/anperrone/trama/security/advisories/new)
to contact the maintainer. Do not post sensitive reports in public issues or discussions.
Include the affected version, operating system, a minimal reproduction and the expected and
observed behavior. Remove credentials, private conversations and workspace data from examples.

Trama is a personal agent, not a sandbox or a multi-tenant service. Keep the gateway on loopback
unless you have configured authentication and protected the connection. Only trust projects,
hooks and MCP servers you have reviewed.
