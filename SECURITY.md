# Security policy

## Supported versions

The latest release receives security fixes. Before 1.0, that means the most recent 0.x release.

## Reporting a vulnerability

Please do not open a public issue for a vulnerability. Use GitHub's private vulnerability
reporting for this repository (Security tab, "Report a vulnerability"). Include the version
(`ubique version`), the platform, what you did, what happened and what you expected.

We aim to acknowledge a report within three working days and to tell you what we plan to do
within ten. We will credit you in the release notes if you wish.

## Scope

In scope: the peer protocol server and client, the mDNS code, the registry mirror, the control
API, the D-Bus service, configuration merging done by `ubique setup`, and the release
artifacts. Out of scope: weaknesses that are inherent to the protocol and listed under "What
ubique does not do" in `docs/security.md` (for example that peers are not authenticated).

The central guarantee is documented in `docs/architecture.md`: bytes received from a peer or a
registry are never stored as addressable or served onward unless they hashed to the requested
sha256. A way around that is a vulnerability.
