# Releasing

`PACKAGE_VERSION` in `dkms.conf` is the release version; workspace crate versions
are independent. A maintainer signs and pushes a matching tag, such as
`v0.3.2-rc1` for `0.3.2`. RC tags produce prereleases. Do not move a released
tag: publish a corrected version instead.

The tag-only workflow archives source, generates one CycloneDX SBOM per Rust
workspace package, checksums and GitHub provenance attestations, then creates
the release. It does not sign the tag; the maintainer must do that. Publish and
authenticate the signing public key separately before relying on tag signatures.

After publication, download the assets and verify them:

```sh
gh release download v<version> -R nvdriver/nvdriver
sha256sum -c SHA256SUMS
gh attestation verify nvdriver-dkms-<version>.tar.gz --repo nvdriver/nvdriver --signer-workflow nvdriver/nvdriver/.github/workflows/release.yml --source-ref refs/tags/v<version>
git fetch origin tag v<version>
git tag -v v<version>
python3 tools/post_release_check.py v<version>
```

Configure Git with the independently authenticated maintainer signing key
before `git tag -v`. The read-only script downloads assets to a temporary
directory, checks all SBOMs and checksums, and verifies each artifact's
attestation; it does not verify the tag signature or install or load a driver.
