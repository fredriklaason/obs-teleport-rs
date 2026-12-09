# Signing and trust

Release packages are built by the `release` workflow from a tagged commit.
They are not signed by a publisher certificate. This page says what each
system does with them and what signing would take.

## macOS

The `.plugin` bundle has an ad-hoc signature (`codesign --sign -`), so its
code is sealed but not tied to a developer identity, and it is not notarized.

- OBS 32 is built with `com.apple.security.cs.disable-library-validation`, so
  it loads ad-hoc signed plugins.
- A browser marks the downloaded zip with `com.apple.quarantine`, and
  Gatekeeper blocks quarantined plugins. `install.command` clears the
  attribute on the installed bundle. The script itself is quarantined, so the
  first launch needs right-click → Open.
- Installing by hand: copy `obs-teleport-rs.plugin` to
  `~/Library/Application Support/obs-studio/plugins` and run
  `xattr -dr com.apple.quarantine` on it.

To sign and notarize instead: a Developer ID Application certificate
($99/year Apple Developer Program), `codesign --options runtime --timestamp
--sign "Developer ID Application: …"` in `xtask package` in place of the
ad-hoc signature, then `xcrun notarytool submit --wait` on the zip and
`xcrun stapler staple` on the bundle. The certificate and an App Store Connect
API key would live in repository secrets. Notarized bundles install without
the quarantine step.

## Windows

The installer and DLL are unsigned. SmartScreen shows "Windows protected your
PC" for a new unsigned installer; "More info" → "Run anyway" continues. The
installer asks for administrator rights because it writes to
`C:\ProgramData\obs-studio\plugins`.

To sign: an OV or EV code-signing certificate, or Azure Trusted Signing, and
`signtool sign /fd sha256 /tr <timestamp URL> /td sha256` on the DLL before
NSIS packs it and on the installer after. EV certificates and Trusted Signing
build SmartScreen reputation faster.

## Linux

Tarballs are not signed. Check a download against the SHA-256 checksums on
the release page (`sha256sum -c`). Distribution through Flathub, which builds
from source, is planned after 1.0.

## Checksums

Every release lists the SHA-256 of each package in `SHA256SUMS`. The workflow
computes them on the runner that drafts the release.
