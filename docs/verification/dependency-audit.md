# Dependency audit (QUAL-03, PLAT-05/06)

Policy: `deny.toml`. CI runs the same check on every push (`.github/workflows/ci.yml`, job
"Dependency audit", `cargo-deny-action` pinned by commit). Release packages carry the per-crate
license list (`THIRD-PARTY-LICENSES.txt`) and a CycloneDX SBOM (`sbom.cdx.json`), both generated
from `Cargo.lock` by `cargo xtask package`.

## Run of 2026-12-23 (PR #99, branch `feat/midi-input-velocity`, ADR 0023)

`cargo deny --all-features check licenses advisories bans sources` exited 0. `alsa` 0.11.0
(Apache-2.0/MIT) became a direct dependency of `rawdawg-midi`, on Linux only. `midir` and `cpal`
already used that version, so no crate was added to `Cargo.lock`.

## Run of 2026-12-08 (PR #53, branch `feat/open-window`)

CI's "Dependency audit" failed on `b1212cd` (run 48194171525): `serde`, `serde_core` and
`serde_derive` 1.0.229 in `Cargo.lock` had been yanked from crates.io (`error[yanked]`; `main`
locks the same versions). `cargo update -p serde` moved all three to 1.0.230 (MIT OR Apache-2.0,
unchanged), the only change to `Cargo.lock`. `cargo deny --all-features check licenses advisories
bans sources` (0.20.2, current advisory database) exited 0 afterwards: advisories ok, bans ok,
licenses ok, sources ok; the three `license-not-encountered` warnings as before. CI again warned
that the exceptions for RUSTSEC-2026-0370, -0371 and -0372 matched no crate (warnings only).

## Run of 2026-12-06 (branch `feat/app-icon`, ADR 0014)

`cargo deny --locked check` (0.20.2) exited 0: advisories ok, bans ok, licenses ok, sources ok;
the three `license-not-encountered` warnings as before. New: `embed-resource` 3.0.12 (MIT), a
build dependency of `rawdawg` that compiles the icon resource into `rawdawg.exe` with rc.exe.
New in `Cargo.lock`, used only when building on an MSVC host: `vswhom` 0.1.0, `vswhom-sys`
0.1.3 (compiles a small C++ file with `cc`) and `winreg` 0.56.0, all MIT. Its other
dependencies (`cc`, `rustc_version`, `toml`, `memchr`) were already in the lock file.

After review 6211260958 of PR #68: `object` 0.41.0 (Apache-2.0 OR MIT;
`default-features = false`, features `read_core`, `pe`, `std`; its only dependency `memchr` was
already locked), a dependency of `xtask` only, reads the PE resource table of the built
`rawdawg.exe` before packaging. `windows-sys` (already locked) became a Windows-only
dev-dependency of `rawdawg` for the test that opens the built exe as a resource image.

## Run of 2026-12-06, second (PR #41, reviews 6209417900 and 6209636990)

No dependency change in the end. `same-file` 1.0.6 was made a direct dependency of
`rawdawg-project` to compare folders by identity, then removed again: on Unix it opens a path for
reading to get its identity, which waits for ever on a named pipe (review 6209636990). Folder
identity now comes from the metadata on Unix (device and inode) and, on Windows, from
`GetFileInformationByHandle` on a folder opened for its attributes only, through `windows-sys`,
already a Windows dependency of `rawdawg-project`. `Cargo.lock` is as after the run below.
`cargo deny --offline --locked check` (0.20.2) exited 0: advisories ok, bans ok, licenses ok, sources ok.

## Run of 2026-12-06 (PR #41, branch `claude/issue-39-plan-6118ee`)

`cargo deny --offline --locked check` (0.20.2, local advisory database) exited 0: advisories ok,
bans ok, licenses ok, sources ok; three `license-not-encountered` warnings, as before. New crate:
`unicase` 2.10.0 (MIT OR Apache-2.0, no dependencies, `crates/app` only). Use: preset names are
compared after full Unicode case folding (`UniCase::to_folded_case`, generated from the Unicode
Character Database's `CaseFolding.txt`, statuses C and F), so names that differ only in case are
one name in every script (review 6209016417 of PR #41: lowercasing kept "ς" apart from "σ").
Nothing else in `Cargo.lock` changed.

## Run of 2026-12-02 (PR #43, branch `claude/rawdawg-windows-asio-aab542`)

CI's "Dependency audit" failed on `b5274d3` (run 46927342180): `pin-project-lite` 0.2.18 in
`Cargo.lock` had been yanked from crates.io (`error[yanked]`; `main` locks the same version).
`cargo update -p pin-project-lite` moved it to 0.2.19 (Apache-2.0 OR MIT, unchanged), the only
change to `Cargo.lock`. `cargo deny --locked check` (0.20.2, current advisory database) exited 0
afterwards: advisories ok, bans ok, licenses ok, sources ok; three `license-not-encountered`
warnings, as before. CI also warned that the exceptions for RUSTSEC-2026-0370, -0371 and -0372
matched no crate (warnings, not the failure); they are kept until the advisory database settles.

## Run of 2026-11-28 (branch `feat/save-as-window`)

`cargo deny --offline check` exited 0: **advisories ok, bans ok, licenses ok, sources ok** (same
cargo-deny 0.20.2 and local advisory database as the run below). New crates: `trash` 5.4.0 (MIT;
`default-features = false`, features `freedesktop` and `coinit_apartmentthreaded`, so neither
`jiff` dates nor the zbus portal are pulled) and `urlencoding` 2.1.3 (MIT, Linux only). Its
Windows dependencies (`windows`/`windows-core` 0.62) were already in the lock file. Use: a
project replaced by Save As goes to the system trash (ADR 0009). Finding from its source: on
Windows it deletes through `IFileOperation` with allow-undo and no UI, which may delete for good
on a drive without a Recycle Bin, so rawDAWg replaces only on fixed drives (`GetDriveTypeW`).
Second finding from its source (review 6125257214 and 6125637672 of PR #37): on Linux it answers
a rename across file systems by copying the folder and then deleting the original
(`freedesktop.rs`, `move_items_no_replace`), which can leave the original incomplete. Since
2026-12-01 `trash` is a Windows-only dependency of `crates/project`; on Ubuntu rawDAWg moves the
folder into the home trash itself by one rename (`replace::move_into_trash`), with `libc`
(already in the lock file) as a direct Linux dependency of that crate for the local date. No
crate was added to or removed from `Cargo.lock` (one line changed: `libc` among the dependencies
of `rawdawg-project`). `cargo deny --offline check` exited 0 afterwards.

## Run of 2026-11-25

```sh
cargo deny --offline check
```

| Item | Value |
|---|---|
| cargo-deny | 0.20.2 |
| Advisory database | RustSec advisory-db at commit `10db699` (2026-11-24 22:47 +01:00), local copy, not refreshed for this run |
| Targets | x86_64-unknown-linux-gnu, x86_64-pc-windows-msvc |
| Result | **advisories ok, bans ok, licenses ok, sources ok** |

Notes:

- **Advisories.** Three RustSec advisories are ignored with recorded reasons:
  RUSTSEC-2026-0370, -0371 and -0372. They flag `zvariant`, `zbus_names` and `zvariant_derive`
  as *unmaintained*, not vulnerable; the crates were merged into zbus 6. They come in only on Linux,
  through eframe 0.37's accessibility bridge (`accesskit_unix`). Revisit on the next eframe update.
  No vulnerability advisory matches.
- **Bans.** JUCE, webview stacks (wry, tauri, webview2-com) and `openssl-sys` are banned
  (PLAT-05/06). None is present.
- **Sources.** Only crates.io; no git dependencies.
- **Licenses.** Every crate's license is on the permissive allowlist plus MPL-2.0. Three allowed
  licenses are not used by any current dependency (BSL-1.0, CDLA-Permissive-2.0, Unicode-DFS-2016);
  cargo-deny warns about them and they are harmless.

## CI (2026-11-26)

The "Dependency audit" job (`EmbarkStudios/cargo-deny-action` v2.1.1, cargo-deny 0.20.2,
`--all-features`, current advisory database fetched by the action) passes since run
45731123590; the workflow had not run before that (see PROGRESS.md, "CI made to run").

## License distribution

From `cargo deny --offline list -l license`. A crate under a choice of licenses counts once per
license, so the counts overlap.

| License | Crates | Notes |
|---|---|---|
| MIT | 317 | |
| Apache-2.0 | 274 | |
| Zlib | 10 | |
| MPL-2.0 | 9 | Symphonia (audio decoding, 8 crates) and `option-ext`; file-level weak copyleft, unmodified |
| Unlicense | 7 | dual with MIT (`midly`, `memchr`, …) |
| Apache-2.0 WITH LLVM-exception | 4 | `rustix`, `linux-raw-sys` |
| BSD-2-Clause, BSD-3-Clause, ISC, Unicode-3.0 | 2 each | |
| 0BSD, CC0-1.0, MIT-0, OFL-1.1, Ubuntu-font-1.0 | 1 each | the two font licenses cover egui's bundled default fonts |
| GPL-2.0-only | 1 | `self_cell` is "Apache-2.0 OR GPL-2.0-only" and is used under Apache-2.0 |
| AGPL-3.0-only | 18 | rawDAWg's own crates, per the repository LICENSE placed by the owner |

The application license and the legal publisher identity remain owner decisions (CLAUDE.md);
this audit only checks that dependencies are compatible with the license the owner placed.

## Steinberg ASIO SDK (2026-11-29, ADR 0010)

Not a crate, so it is recorded here. Windows builds statically link the host interface of the
**Steinberg ASIO SDK 2.3.4** (`ASIO-SDK_2.3.4_2025-10-15.zip`, SHA-256
`d5ebf0c20dd2c5f43771fd0c1418f4b361bf52434ee670097cfa6b3a335e2eca`, pinned in
`packaging/windows/fetch-asio-sdk.sh`) through `asio-sys` 0.4.0 (Apache-2.0) and `cpal` 0.18.2
(Apache-2.0), with bindings generated by `bindgen` 0.72.1 (BSD-3-Clause, build time only).

| Item | Finding (read from the SDK archive on 2026-11-29) |
|---|---|
| Licence | Dual: Steinberg ASIO License (proprietary; a signed agreement before publishing) **or** GPLv3 (`LICENSE.txt`, `README.md` "Dual Licensing"; `changes.txt`: "new DUAL licensing" in 2.3.4) |
| Option used | GPLv3. Compatible with the repository's AGPL-3.0 `LICENSE` (GPLv3 §13 / AGPLv3 §13). No agreement to sign. |
| Redistribution | The SDK itself is not redistributed and not in the repository; CI downloads it by checksum. The binary carries its compiled host code; the SDK source is published by Steinberg, rawDAWg's by the repository. |
| Trademark | Naming "ASIO" is optional under GPLv3 and, when done, follows Steinberg's guidelines: product-related use only, not in a product or company name. rawDAWg names the audio system "ASIO" in Settings and the docs, does not use the logo, and prints "ASIO is a trademark and software of Steinberg Media Technologies GmbH" in the user guide, the release notes and `THIRD-PARTY-LICENSES.txt`. |
| Owner decision | A GPL-incompatible project licence would require the proprietary agreement or a build without ASIO (`--cfg rawdawg_no_asio`). |

`cargo deny --offline check licenses bans sources` (0.20.2, targets Linux and Windows MSVC, so the
Windows-only ASIO crates are in the graph): licenses ok, bans ok, sources ok (exit 0, 2026-11-29).

## Not covered

- The advisory database was not refreshed online for this run. CI fetches the current database on
  every run.
- No dependency-review or supply-chain signing checks (for example cargo-vet); not requested by
  the specification.
- Third-party plugins loaded at run time are user-installed native code and outside this audit
  (PLUGIN_API.md §3).
