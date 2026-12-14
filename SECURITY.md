# Security

Harness executes model-requested tools and should be treated as privileged developer automation. The current process tool inherits the user's permissions and environment; it is not a complete hostile-code sandbox. Use a dedicated unprivileged environment for untrusted work.

Do not commit real credentials. Session logs can contain private source and command output. Review exports before sharing them.

Report vulnerabilities privately through GitHub Security Advisories for this repository. Include the affected revision, platform, reproduction steps, and impact. Do not test against other users' repositories, credentials, or infrastructure.

Security-sensitive changes require tests for traversal, symlink behavior, cancellation, malformed input, and failure closed behavior where relevant.
