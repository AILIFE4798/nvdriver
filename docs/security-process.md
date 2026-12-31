# Private security response

This runbook is for maintainers. Do not copy private reports, embargoed
details or patches into public issues, pull requests, logs or chat services.

## Triage

The administrator on security triage is the owner; another administrator is
the backup. The owner acknowledges each report within three working days and
coordinates the response. If the owner is unavailable, the backup takes over.
Keep the embargo group small: the owner, backup and a maintainer as needed.

Use the draft security advisory to assess validity, severity, impact and
affected versions. Check `PACKAGE_VERSION` in `dkms.conf` and release tags;
add advisory collaborators only when needed. Coordinate privately with the
reporter and record decisions in the advisory.

## Private fix and review

Create a temporary private fork from the advisory's **Start a temporary private
fork** control and prepare the fix there. Before pushing, check the fork's
integrations and workflows: no hosted review bot, hosted model service or
other external service may receive an embargoed diff. Review by hand or with
local tools only; run the full applicable validation gate locally. Open a
private pull request in the temporary fork. A second maintainer reviews and
approves the fix in the private advisory discussion.
Do not assume hosted CI is available in the temporary fork.

## Embargo and publication

Agree an embargo date with the reporter, normally no more than 90 days and
shorter when a fix is ready. Restrict access until coordinated publication.
If a credential is exposed, rotate or revoke it first, then investigate the
scope and notify affected parties privately.

Request a CVE from the advisory page when warranted. Prepare the signed fixed
release and coordinate its publication, the advisory text and affected versions
with the reporter. At disclosure, merge the private pull request through the
advisory interface and verify the fix reached the public repository; this merge
can itself disclose the fix, so do not merge early. Publish the advisory and
release together as closely as possible, then notify affected downstream
maintainers. Publishing deletes the temporary fork: confirm the fix is merged
first. Never publish private report details beyond the agreed advisory.
