# Releasing

What is released is `bloodline`, the CLI written in Blood (`blood/`). The Rust program in `src/` is no longer
released: it is what the tests in `tests/` compare the Blood program with.

1. Set `VERSION` in `blood/store.blood` and `version` in `blood/package.blood` and `blood/bloodlinew/package.blood`,
   merge to `main`.
2. Tag and push: `git tag v<x.y.z> && git push origin v<x.y.z>`. The tag must be the version of step 1, or the
   first job stops. The release is made as a prerelease: `latest` stays the one before, so nobody gets it yet.
3. `.github/workflows/release.yml` runs on the tag. Every program goes out twice, the same bytes under two names:
   `bloodline-<system>` and `lightbulb-<system>`. The `lightbulb` files are what an installed Rust `lightbulb`
   (0.11.3 and before), `install.sh`, `install.ps1`, npm, Homebrew and Spark ask for; run under that name the program
   says `lightbulb <x.y.z>`. A release without them strands every older install.
   - `macos-arm64` builds on Apple silicon (`blood/release.sh`), packs with `blood/package.sh` and creates the GitHub
     release with `bloodline-macos-arm64.tar.gz` and `lightbulb-macos-arm64.tar.gz` (one program each), their
     `.sha256`, `install.sh` and `install.ps1`.
   - `linux` (x86_64, arm64) builds static musl programs (`blood/build-linux.sh release`) and uploads the two
     `.tar.gz` of each with their `.sha256`. Until both jobs end, a Linux install of `latest` fails with a 404.
   - `windows` (x64 on `windows-2025`, arm64 on `windows-11-arm`) runs `blood/package-windows.ps1`, which builds,
     zips the program and its starter under both names (`bloodline.exe` and `bloodlinew.exe`; `lightbulb.exe` and
     `lightbulbw.exe`), writes the `.sha256`, and fails if a program needs the Visual C++ runtime, has a window it
     should not, or does not say the tag's version.
   - `publish-npm` and `bump-brew` are as before, on the `lightbulb-macos-arm64.tar.gz` file: npm trusted
     publishing (no token), and `Formula/lightbulb.rb` in `TheLightbulbCompany/homebrew-tap` (needs the
     `HOMEBREW_TAP_TOKEN` secret). Both stay macOS-only.
   - A pull request that touches `release.yml` or a packaging script runs the same builds and keeps the files as
     artifacts; it releases nothing. Never push a trial `v*` tag.
4. Sign, by hand, on the signing Mac: the Mac programs with the Developer ID (hardened runtime, notarised), both
   archives; and each Linux and Windows asset's `.sha256` with the release key, all eight, uploaded as
   `<asset>.sha256.sig`. Each `.sig` is the raw 64-byte Ed25519 signature over the `.sha256` file's exact bytes
   (`openssl pkeyutl -sign -rawin`). An installed Mac checks the program's signing team; Linux and Windows check the
   `.sig`. Until this is done they refuse the release (an unsigned release is refused, not installed).
5. Try it, then make it the latest. `gh workflow run fresh-install.yml -f version=v<x.y.z>` installs exactly that
   release on clean Mac, Linux and Windows machines and sends a message between two people. Update one real computer:
   `lightbulb update --version v<x.y.z>`. Then `gh release edit v<x.y.z> --prerelease=false --latest`.
   **From that moment every install line gets it, and every installed Mac and Windows copy takes it by itself
   within a day.** npm and Homebrew already point at it from step 3.
6. The brew job passes with `HOMEBREW_TAP_TOKEN not set; skipping brew bump` in its log when its
   secret is missing; the npm job fails if the trusted publisher is not configured. Then do it by hand:
   - npm: `cd npm && npm version <x.y.z> --no-git-tag-version --allow-same-version && npm publish --access public`
     (from a logged-in machine; no provenance outside CI).
   - brew: in a homebrew-tap clone, set `url` to the release's tarball URL, `sha256` to the
     first field of the release's `.sha256` asset and the test's version, then commit
     `lightbulb <x.y.z>` and push.

## The release key

The private key lives only on the signing Mac, at
`~/Library/Application Support/lightbulb-release/release.key` (0600): never in this repository,
in Actions secrets or anywhere else. Its public half is `RELEASE_KEY` in `src/cli.rs`. To rotate
it, generate a new key there (`openssl genpkey -algorithm ed25519`), paste the 32 bytes that
`openssl pkey -in release.key -pubout -outform DER | tail -c 32 | xxd -i` prints into
`RELEASE_KEY` in `src/cli.rs` and `blood/install.blood`, and release: installs on the old key
take one last update signed by the old key first.

Secrets live in this repo's Settings → Secrets and variables → Actions. The npm package
downloads the binary from the release whose tag matches its own version, so publish npm only
after the release assets exist (the workflow's `needs:` does this).

## Rollback

- curl: pin a tag with the install line:
  `curl -fsSL https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.sh | LIGHTBULB_VERSION=v0.2.2 sh`.
  From 0.2.2 on, `lightbulb update --version v0.2.2` does the same.
- brew users: the formula tracks latest; there is no versioned formula.
- npm: `npm i -g lightbulb-cli@0.2.2`, then `lightbulb setup`.
