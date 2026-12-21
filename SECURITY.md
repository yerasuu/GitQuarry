# Security policy

## Reporting a vulnerability

Please do not open a public issue for a security problem.

Report it privately through GitHub: open the repository's **Security** tab and choose **Report a vulnerability**
(<https://github.com/yerasuu/GitQuarry/security/advisories/new>). Only the maintainer can see the report.

Include the version (`gitquarry --version` or the image tag), what you did, what you expected and what happened, and,
if you can, a minimal way to reproduce it. Do not include real credentials or data from a deployment you do not own.

## Supported versions

GitQuarry is pre-1.0 and only the latest release receives fixes. Upgrade notes and the breaking changes of each
release are in [CHANGELOG.md](CHANGELOG.md).

## What to expect

Reports are read by one maintainer on a best-effort basis, so there is no guaranteed response time. A confirmed issue is
fixed in a new release, recorded under **Security** in the changelog, and credited unless you ask not to be.

## Scope

In scope: the `gitquarry` server and its optional modules (tracker, artifacts, federation), the `gq` client, the
container image and the release workflow. Out of scope: weaknesses of a deployment's own configuration, such as a weak
`passphrase`, a bucket left public or a reverse proxy without TLS.

Operational secrets and how to rotate them are described in [docs/secret-rotation.md](docs/secret-rotation.md).
