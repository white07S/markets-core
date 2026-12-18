# Security policy

## Supported versions

Before version 1.0, only the latest release receives security fixes. Older releases are not
supported; upgrade to the latest release to receive fixes.

## Reporting a vulnerability

Report suspected vulnerabilities privately through
[GitHub's private vulnerability reporting](https://github.com/white07S/markets-core/security/advisories/new)
for this repository. Do not open a public issue or pull request with vulnerability details.

Include as much of the following as you can:

- The affected crate and release version or commit.
- A description of the vulnerability and its potential impact.
- Steps to reproduce it, ideally with a minimal proof of concept.
- Any prerequisites, relevant configuration, and the operating system and Rust version.
- Suggested mitigations or a fix, if known.

Use synthetic data and remove credentials, tokens, personal information, and other secrets
from code samples, configuration, and logs. Never attach market data obtained under a licence.

Use the private report to discuss reproduction, fixes, and disclosure with the maintainers.
Please coordinate public disclosure through that report so users have an opportunity to
upgrade before vulnerability details become public.
