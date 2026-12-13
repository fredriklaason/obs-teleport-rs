# Releasing

1. Move the `## Unreleased` entries in `CHANGELOG.md` under a
   `## <version> (<date>)` heading and set `version` in the root
   `Cargo.toml` to the same number. The protocol version is separate and
   changes only with the wire format. The section becomes the release
   notes as is, so keep each entry to one or two lines: what a user sees
   change and the number that matters, not how it works.
2. Run the checks: `cargo fmt --all --check`, `cargo clippy --workspace
   --all-targets -- -D warnings`, `cargo test --workspace` and
   `cargo xtask smoke`.
3. Commit the release on `main` and run `git push origin main`. Wait for
   the `ci` workflow to pass on that commit.
4. Tag the same commit with `git tag v<version> <commit-sha>` and run
   `git push origin v<version>`.
5. The `release` workflow builds a package for each of the five platforms (Windows
   also gets an installer `.exe` next to its `.zip`), installs each one,
   smokes the installed plugin in OBS's libobs on macOS, Windows x64 and
   Linux x86_64, uninstalls, and drafts a GitHub release with the packages,
   `SHA256SUMS` and the CHANGELOG section as notes.
6. Try the draft's packages in OBS on at least one system, then publish the
   draft.

To test packaging without a tag, run the workflow by hand (Actions →
release → Run workflow); it stops before drafting a release.

Signing is not set up; see [SIGNING.md](SIGNING.md).
