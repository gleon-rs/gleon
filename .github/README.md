[![codecov](https://codecov.io/gh/gleon-rs/gleon/graph/badge.svg?token=KIUODCEVAK)](https://codecov.io/gh/gleon-rs/gleon)

# gleon

⛵ `gleon` is a high-performance, developer-first, framework-agnostic visual regression testing CLI built in Rust. It isolates screenshot baselines by platform and Git branch and uses a content-addressed storage (CAS) model for baseline artifacts, minimizing bandwidth and storage overhead in CI pipelines.

---

## ⚡ Quick Start for New Projects

Follow these 5 steps to add visual regression testing to any codebase (Flutter, Web, iOS, Android, etc.):

### 1. Install the CLI

Download the binary of your platform from the [Releases](https://github.com/gleon-rs/gleon/releases) page: `gleon-linux-x86_64` (Ubuntu 26.04 or newer), `gleon-macos-aarch64` (Apple silicon) or `gleon-windows-x86_64.exe`. `SHA256SUMS.txt` lists the checksums of every asset, and each binary carries a build provenance attestation:

```bash
gh release download --repo gleon-rs/gleon --pattern gleon-macos-aarch64 --pattern SHA256SUMS.txt
shasum -a 256 --check --ignore-missing SHA256SUMS.txt
gh attestation verify gleon-macos-aarch64 --repo gleon-rs/gleon
mkdir -p ~/.local/bin && install -m 755 gleon-macos-aarch64 ~/.local/bin/gleon
```

Without `gh`, `curl -fLO https://github.com/gleon-rs/gleon/releases/latest/download/gleon-macos-aarch64` (and the same for `SHA256SUMS.txt`) downloads them. `~/.local/bin` must be on your `PATH`. The macOS binary is not notarized: `gh release download` and `curl` leave no quarantine attribute, while a copy downloaded with a browser runs only after `xattr -d com.apple.quarantine gleon`.

To build from source (contributors), install [rustup](https://rustup.rs): the toolchain is pinned to Rust 1.100 nightly (`nightly-2026-09-25`, Edition 2024) in `rust-toolchain.toml`, and rustup installs it automatically when you build from the repository root. Then install `gleon`:

```bash
cargo install --path gleon --bin gleon --force
```

A binary built from source is not an official release: in the CI of a private repository it runs only with a license key (see [License](#-license)). Use a release binary in CI.

### 2. Initialize your Project

In the root of your repository, run:

```bash
gleon init
```

This creates the `.gleon/` workspace scaffold:

- `.gleon/gleon.yaml`: Workspace configuration file (always inside `.gleon/`, not the repository root). Next to a `pubspec.yaml` (a Flutter package or app, or the root of a pub workspace) it is the Flutter template: the goldens under every `test/` compared exactly (`include: "**/test/**/*.png"`, `mode: exact`), their text on the platform of the run (`fallback_platform`, the OS, OS version and architecture of the host or of `--os`/`--os-version`/`--arch`), the images of failures excluded (`exclude: "**/failures/**"`); `gleon init --generic` writes the generic template instead (every `.png`, `mode: pixel` with its `threshold` spelled out), `--flutter` the Flutter one anywhere. An existing `gleon.yaml` is never replaced. Like `git init`, `gleon init` initializes the directory it runs in: inside another workspace (a package of a monorepo) it starts a nested one, whose config applies to the goldens below it, and says so.
- `.gleon/.gitignore`: Automatically ignores large binary blobs (`blobs/`), run outputs (`runs/`), the `.env` files, `credentials`, `dashboard.html` and `history.json`.
- `.gleon/.env.template`: Storage credentials template.
- `.gleon/manifests/`: Directory where lightweight, deterministic JSON baseline manifests will be stored in Git.

### 3. Configure `.gleon/gleon.yaml`

Edit `.gleon/gleon.yaml` to point to where your test framework outputs golden screenshots. For example:

```yaml
required_version: ">=0.4.0"

screenshots:
  - include: "test/**/goldens/**/*.png"
    mode: pixel
    diff:
      threshold: 0.01

exclude:
  - "**/build/**"
  - "**/target/**"
  - "**/node_modules/**"
```

### 4. Record Initial Baselines (`stage`)

Generate golden screenshots using your existing test suite (e.g. `flutter test` or `npm test`), then record them as your baseline:

```bash
gleon stage
```

`gleon stage` computes cryptographic hashes, copies the image files into local content-addressable storage, and writes deterministic JSON manifests into `.gleon/manifests/<platform>/` (`<os>-<os_version>-<arch>`, e.g. `macos-27-aarch64`, then `+<renderer>` and `+<key>=<value>` per label when set; see [Platforms](#platforms)).

Commit these manifest files to Git:

```bash
git add .gleon/gleon.yaml .gleon/.gitignore .gleon/manifests/
git commit -m "chore: record initial visual regression baselines"
```

### 5. Verify & Inspect Diffs (`diff` & `report`)

When you or your team make changes and re-run your visual tests:

```bash
# Check test status, judged like `gleon diff`: Added, Modified (fails its rule), Within
# tolerance (passes it with other bytes: `gleon stage` records them), Cannot compare (with the
# reason), Deleted; then unchanged screenshots whose blob in .gleon/blobs is missing (run
# `gleon pull`) or unusable (a directory or a link: remove it, then pull)
gleon status

# Run pixel/SSIM comparison against committed baselines (one case report per screenshot)
gleon diff

# View visual diff report in browser
gleon report html --out report.html
```

Integrations such as the gleon Flutter package compare in their own test runner and write the same
case reports; run the tests through `gleon test` so they form one run, then use the same commands:

```bash
gleon test -- flutter test
gleon report markdown
gleon dashboard
```

---

## 🐦 Flutter: Goldens in Git

The [gleon Flutter package](https://github.com/gleon-rs/flutter) compares goldens inside
`flutter test` and keeps them where Flutter does: PNG files next to the tests, committed to Git.
The CLI adds what one test process cannot do: a summary of the whole run, an HTML report with
each golden, candidate and diff, a PR comment, history, and `/gleon approve`, which commits the
new goldens for you. Requires the Flutter package 0.6.0 or newer (older ones reject the
`baselines` key below).

```bash
gleon init                       # next to pubspec.yaml: the Flutter template
gleon test -- flutter test       # one run with metrics, summed up at the end
gleon report html --out .gleon/runs/latest/report.html
gleon approve                    # writes the failed candidates over their goldens
```

`gleon init` next to a `pubspec.yaml` writes `baselines: goldens` into `.gleon/gleon.yaml`: the
goldens are the baselines, so the workspace gets no manifests, blobs or storage settings. Its rule
compares the goldens under every `test/` exactly; the package reads the same file (tolerances,
masks, the `fallback_platform` whose goldens compare text).

`gleon test` ends with the totals of the run and one line per failure with its case report:

```text
Run run-20261020T101500Z-1a2b3c4d: 128 case(s): 125 passed, 3 failed (2 mismatch, 1 missing)
  test/goldens/counter_3: Mismatch: 0.0167% (1 of 6000px) differ at (10, 10) 1x1px (.gleon/runs/latest/cases/macos-27-aarch64/test/goldens/counter_3.json)
Next: `gleon report html --out .gleon/runs/latest/report.html` shows each failure with its golden, candidate and diff; `gleon approve` accepts the candidates
```

Its exit code is that of the tests (see [Exit codes](#exit-codes)); an interrupted run (Ctrl-C, `SIGTERM`, `SIGHUP`, all passed on to the tests) is not summed up. A package with a workspace of its own (`gleon init` in `packages/app/` of a monorepo) records its goldens there: `gleon test` at the root records the run in every workspace below it and sums them all up, and its hint names the package's config (`gleon --config packages/app/.gleon/gleon.yaml report html …`). `gleon dashboard` keeps the history of the runs.

In a goldens workspace the commands that work with manifests do not apply:

| Command | In a goldens workspace |
| :--- | :--- |
| `gleon status`, `stage`, `diff`, `clean --screenshots` | Refused: they would take every golden for an unrecorded screenshot. |
| `gleon pull`, `push`, `gc`, `lint`, `resolve` | Nothing to do (success), so shared CI steps pass. |
| `gleon clean` | Removes `.gleon/runs/` as usual. |

In CI, the [Action](#-cicd-integration-github-actions) runs the tests with `test-command`, posts
the failures as a PR comment (each golden linked at the PR's head commit) and uploads the run for
`/gleon approve` ([its workflow](#enabling-gleon-approve-comments)), which needs no storage
secrets in a goldens workspace. The comment needs `pull-requests: write`:

```yaml
name: Goldens

on:
  pull_request:

jobs:
  goldens:
    runs-on: xcode-27 # macOS 27 on Apple silicon: the `fallback_platform` (macos-27-aarch64) compares text
    permissions:
      contents: read
      pull-requests: write # the PR comment
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      # Set up Flutter here (e.g. subosito/flutter-action, pinned to a commit SHA).
      - uses: gleon-rs/gleon@main
        with:
          command: verify
          test-command: flutter test
          artifact-name: gleon-artifacts-${{ github.event.pull_request.number }}-${{ runner.os }}
```

The Action reports and uploads the workspace of its `working-directory`; for packages with
workspaces of their own, use one step (and one `artifact-name`) per package.

The CLI is free for individuals, hobbyists, non-commercial open-source repositories and local
development, and free for all users until December 31, 2027 (see [License](#-license)).

---

## 🛠️ CLI Command Reference

| Command                    | Description                                                                                 | Example                                                                         |
| :------------------------- | :------------------------------------------------------------------------------------------ | :------------------------------------------------------------------------------ |
| `gleon init`               | Scaffolds the `.gleon/` directory tree and a `.gleon/gleon.yaml` (`--flutter`/`--generic`). | `gleon init`<br>`gleon init --generic`                                          |
| `gleon stage [PATHS...]`   | Records matching screenshots as official baseline manifests for the current platform.       | `gleon stage`<br>`gleon stage test/goldens/login.png`                           |
| `gleon status`             | Lists added, modified, within-tolerance, uncomparable and deleted screenshots.              | `gleon status`<br>`gleon status --json`                                         |
| `gleon diff`               | Runs visual comparison between actual screenshots and committed baselines.                  | `gleon diff`<br>`gleon diff --artifacts .gleon/runs/ci`                         |
| `gleon test -- <COMMAND>`  | Runs a test command (e.g. `flutter test`) as one run with metrics on, then sums it up.      | `gleon test -- flutter test`<br>`gleon test -- npm test`                        |
| `gleon report <FORMAT>`    | Renders the case reports of the latest run (`html`, `markdown`, `junit`, `json`).           | `gleon report html --out report.html`<br>`gleon report markdown --pr-number 42` |
| `gleon dashboard`          | Adds the latest run to `history.json` and compiles the static history dashboard.            | `gleon dashboard`<br>`gleon dashboard --push`                                   |
| `gleon approve [NAMES...]` | Accepts the candidates of failed cases as new baselines.                                    | `gleon approve`<br>`gleon approve auth/login`                                   |
| `gleon pull`               | Downloads missing baseline blobs from remote object storage (`--require-storage` or `GLEON_REQUIRE_STORAGE=1`: fail without one). | `gleon pull`<br>`gleon pull --all`                                     |
| `gleon push`               | Uploads locally staged baseline blobs to remote object storage (`--require-storage` likewise). | `gleon push`                                                                 |
| `gleon gc`                 | Deletes remote blobs that no manifest names, after a grace period (`--grace-period-hours`, 24 at least); `--dry-run` lists them. Needs a full clone (see [CI/CD Prerequisites](#cicd-prerequisites-shallow-clone-constraint)). | `gleon gc --dry-run`<br>`gleon gc --grace-period-hours 72` |
| `gleon clean`              | Removes `.gleon/runs/`; `--screenshots` also deletes, untracks and ignores screenshots.     | `gleon clean`<br>`gleon clean --screenshots --dry-run`                          |
| `gleon lint`               | Verifies integrity and schema compliance of all manifests, and names entries of `.gleon/manifests/` that are no platform directory (gleon never reads them). | `gleon lint`                                                                    |
| `gleon resolve`            | Interactively resolves Git merge conflicts in baseline manifests (of one platform with `--platform`). | `gleon resolve`                                                                 |

### Global Flags

All commands support the following global options:

- `-c, --config <PATH>`: Specify an explicit path to the configuration file (default: `.gleon/gleon.yaml`, searched upwards from the current directory, no further than the repository root (the first directory with `.git`, `.hg`, `.jj` or `.sl`) and never in the home directory or above unless that is a repository root itself: a `~/.gleon/gleon.yaml` is no workspace, and neither is its `.env`). Integrations search upwards from each golden the same way.
- `-p, --platform <STRING>`: Override platform context with one opaque name (e.g. `--platform my-custom-env`; aliases such as `macos-27-arm64` read as `macos-27-aarch64`). `lint`, `resolve`, `pull` and `push` then read the manifests of this platform only. A key with a renderer or labels comes from `--os`/`--os-version`/`--arch`/`--renderer`/`--label`.
- `--os <OS>` / `--os-version <VERSION>` / `--arch <ARCH>` / `--renderer <RENDERER>`: Override individual platform context dimensions. The OS version is detected for the host's own OS only (`--os darwin` on macOS keeps it), so `--os linux` on a Mac names none unless `--os-version` does (see [Platforms](#platforms)).
- `--label <KEY=VALUE>`: Add custom isolation labels (e.g. `--label theme=dark`).
- `-b, --branch <BRANCH>`: The branch `gleon dashboard` records the run under (default: `GLEON_BRANCH`, the branch of CI, else the checked-out branch).
- `--strict`: Stop with exit code 42 instead of a warning when a CI run has no valid license key (also `GLEON_STRICT=1`; see [License](#-license)).
- `-v, --verbose`: Enable debug logging output (routed to `stderr`).
- `-q, --quiet`: Suppress informational output (only display warnings and errors).

### Environment Variables

gleon reads these from the process environment and, as defaults, from `.gleon/.env` and `.gleon/.env.local` of the workspace (`GLEON_RUN_ID` from the process environment only). A flag (`GLEON_STRICT`, `GLEON_REQUIRE_STORAGE`, `GLEON_METRICS`, `GLEON_REQUIRE_CANONICAL`) is `1`, `true`, `0` or `false` (blank is unset); gleon stops with an error for any other value, also when the matching command-line flag is given.

| Variable | Meaning |
| :--- | :--- |
| `GLEON_LICENSE_KEY` | The license key for the CI of a private repository (see [License](#-license)). |
| `GLEON_STRICT` | `1` or `true`: the same as `--strict`. |
| `GLEON_PROJECT_PATH` | The repository (`owner/name`) a license key is checked against, on a CI provider other than GitHub Actions, GitLab, Travis CI, Bitbucket and CircleCI. |
| `GLEON_PLATFORM`, `GLEON_OS`, `GLEON_OS_VERSION`, `GLEON_ARCH`, `GLEON_RENDERER` | The platform of the CLI, like `--platform`, `--os`, `--os-version`, `--arch` and `--renderer`. |
| `GLEON_FALLBACK_PLATFORM` | Replaces `fallback_platform` of `.gleon/gleon.yaml` for the CLI. |
| `GLEON_BRANCH` | The branch of the run, like `--branch`. |
| `GLEON_STORAGE_URL` | Remote blob storage: `s3://…`, `r2://…` or `gs://…`. The credentials are `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `AWS_ENDPOINT_URL`, `R2_ACCOUNT_ID` and `GOOGLE_SERVICE_ACCOUNT_KEY`; each also with a `GLEON_` prefix, which wins. |
| `GLEON_CONCURRENCY` | Parallel transfers to and from remote storage (default: 8). |
| `GLEON_REQUIRE_STORAGE` | `1` or `true`: `pull` and `push` fail without remote storage (`--require-storage`). |
| `GLEON_RUN_ID` | The run that `gleon test` records and that `report`, `dashboard` and `approve` read (see [Case reports](#case-reports-metrics)). |
| `GLEON_METRICS`, `GLEON_ARTIFACTS_DIR` | Override `metrics.enabled` and `artifacts` of `.gleon/gleon.yaml`. |
| `GLEON_REQUIRE_CANONICAL` | `1` or `true`: integrations compare goldens recorded elsewhere as goldens of the `fallback_platform` (see [Goldens of integrations on several platforms](#goldens-of-integrations-on-several-platforms)). |
| `GLEON_HTML_ARTIFACT_URL` | The link to the full HTML report in a PR comment with more failures than it lists (the Action sets it). |

### Exit Codes

| Code | Meaning |
| :--- | :--- |
| `0` | The command succeeded. |
| `1` | The command ran and found a failure (for example a failed case of `gleon diff`), or it could not run. |
| `2` | Invalid arguments. |
| `42` | The license check stopped gleon before the command ran (see [License](#-license)). |

`gleon test` exits with the code of its test command: `127` when the command is not found, `128 + N` when signal `N` ended it. The license check runs before the tests, so `gleon test` can also exit with `42`.

---

## ⚙️ Configuration Reference (`.gleon/gleon.yaml`)

Below is a complete, annotated `.gleon/gleon.yaml` reference. Unknown keys are rejected. A JSON Schema is committed at [`gleon-model/schema/config.v1.json`](../gleon-model/schema/config.v1.json).

```yaml
# Optional: enforce a minimum CLI version across the team and CI (`gleon init` writes its own).
# A workspace of an integration alone needs none.
required_version: ">=0.4.0"

# Optional: where the baselines live. `manifests` (the default): `.gleon/manifests/` and blobs,
# recorded by `gleon stage` and compared by `gleon diff`. `goldens`: the golden files an
# integration (the Flutter package) commits next to its tests and compares itself; the CLI then
# reads their case reports (`gleon test`, `report`, `approve`) and refuses `status`, `stage`,
# `diff` and `clean --screenshots`. `gleon init` writes `goldens` next to a `pubspec.yaml`.
baselines: manifests

# Optional: the platform the CLI runs as, instead of the detected OS, OS version and
# architecture: one opaque name (`my-custom-env`) or fields (`os`, `os_version`, `arch`,
# `renderer`, `labels`) over the detected ones. `GLEON_PLATFORM` and the platform flags override
# it. Integrations do not read it: they run as their process's OS, OS version and architecture.
platform:
  renderer: impeller

# Rules for discovering and comparing screenshots (optional: a workspace may name only its
# `fallback_platform`). A file is excluded if it matches `exclude`;
# otherwise the FIRST rule whose `include` matches applies (paths are matched case-insensitively,
# relative to the workspace root, with `/` separators). Globs: `*` and `?` stay within a path
# segment, `**` (a whole segment) crosses segments, `[...]` is a character class; `{a,b}`
# alternatives and a trailing `/` are config errors.
screenshots:
  - include: "test/**/goldens/**/*.png" # Single pattern or list of glob patterns
    # Required: 'exact' (every pixel identical, no `diff` keys), 'pixel' (the share of the pixels
    # in `diff.threshold` may differ) or 'ssim' (tolerates rendering noise, see below). There is
    # no default: a rule added for its masks alone would otherwise tolerate pixels silently (rules
    # without a mode meant 'pixel' with `threshold: 0.01` before gleon 0.4.0).
    mode: pixel
    diff: # each key belongs to one mode: a key of another mode is a config error, even at its default
      threshold: 0.01 # allowed fraction of differing pixels [0.0 - 1.0], required for 'pixel' (0: none)
      # All off by default, never inside text: differing pixels that count as equal (rendering
      # noise of shapes; not a substitute for 'ssim' or per-platform goldens). Case reports count
      # them as `tolerated_pixels` and `edge_pixels`.
      channel_tolerance: 0 # no RGBA byte differs by more than this [0 - 254]: GPU and color drift
      anti_alias: false # the pixel looks anti-aliased in either image (the detection of pixelmatch)
      # The Sobel gradient of the golden's luma there exceeds this [0 - 254] (Skia Gold's edge
      # mask, unnormalized: a sharp step of 16 gives 64). Every change on edges passes too: a
      # missing glyph or small icon, a 1px move (see gleon-engine/tests/ssim_corpus.rs); the lower
      # the value, the more pixels are edges.
      edge_threshold: 0
    # Optional: integrations that report the text of a screenshot (the Flutter package) compare it
    # under this tolerance (in 'ssim' mode left out of both of its gates), the rest under the
    # rule's mode: the text passes while every 16x16 square of it has at most this share of
    # differing pixels [0.0 - 1.0]. Unset, the default
    # depends on the golden: 0.05 on the platform it was recorded on (see `fallback_platform`),
    # else 1 (text never fails, because operating systems rasterize glyphs differently, about
    # 40% of a square, more than a changed character does, and so do versions of one: macOS 27
    # changed 5 to 8% of a square of macOS 26's glyphs). A value set here always applies: 1
    # turns text comparison off everywhere. `gleon diff` sees no text.
    text_tolerance: 1.0
    masks:
      # Optional: Ignore dynamic regions (clocks, avatars, blinking cursors)
      - path: "**/dashboard.png"
        zones:
          - x: 10
            y: 20
            width: 150 # Absolute pixels (150) or relative percentage ("25%")
            height: 40
  - include: "test/**/charts/**/*.png"
    # The keys of 'ssim' only. SSIM compares images of up to 4096x4096 pixels (16,777,216):
    # `gleon stage` and `gleon approve` refuse larger screenshots under it, and `gleon diff` and
    # `gleon status` cannot compare them (use 'exact' or 'pixel' for those).
    mode: ssim
    diff:
      min_similarity: 0.8 # minimum local SSIM of every neighborhood [0.0 - 1.0] (default: 0.8)
      color_tolerance: 8 # tolerated deviation beyond the local 3x3 envelope, 8-bit units (default: 8)

# Global directory exclusion patterns
exclude:
  - "**/build/**"
  - "**/target/**"
  - "**/node_modules/**"

# Optional: Fallback platform for Sparse Multi-Platform Baselines
# When secondary platforms render identically to the fallback, no duplicate manifests are stored.
# For integrations with golden files (Flutter) it is the canonical platform (OS, OS version and
# architecture, with the names a process reports: `macos-27-aarch64`, `linux-ubuntu26.04-x86_64`,
# `windows-11-x86_64`; `arm64`, `x64`, `amd64` and `darwin` are read as them; the OS version is
# required, as its OS reports it, see Platforms): goldens without a gleon stamp count as recorded there, it records again what other
# platforms recorded, and only with it a golden recorded elsewhere is kept by update mode while
# only its text differs.
fallback_platform:
  os: macos
  os_version: "27"
  arch: aarch64

# Optional: per-golden comparison metrics, recorded by integrations such as the gleon Flutter
# package into `.gleon/runs/latest/cases/<platform>/<test name>.json` (git-ignored with `runs/`).
# The GLEON_METRICS environment variable (1/true or 0/false) overrides `enabled`.
metrics:
  enabled: false # default: false
  console: true # also print one line per golden (default: true)

# Optional: where the images of failed cases go (`<dir>/<platform>/<test name>/{golden,candidate,diff}.png`),
# relative to the workspace root: this default or a directory under `.gleon/runs/` outside `latest/`.
# GLEON_ARTIFACTS_DIR and `gleon diff --artifacts` override it.
artifacts: .gleon/runs/latest/artifacts
```

Remote blob storage (AWS S3, Cloudflare R2, Google Cloud Storage) is configured through environment variables, not in `gleon.yaml`, so credentials never end up in Git: copy `.gleon/.env.template` to `.gleon/.env.local` and set `GLEON_STORAGE_URL` (e.g. `s3://my-visual-baselines-bucket/blobs`) plus the provider credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, ...).

### Platforms

A platform is what draws a screenshot one way: an OS, the version of that OS and an
architecture, detected from the process. Its key names its manifests, case reports and failure
images, and the stamp of the goldens integrations record:

| OS | Its version | Key |
| :--- | :--- | :--- |
| macOS | The major of `ProductVersion` in `/System/Library/CoreServices/SystemVersion.plist` | `macos-27-aarch64` |
| Linux | `ID` and the first two components of `VERSION_ID` in `/etc/os-release` (else `/usr/lib/os-release`), `-` as `_`; the `ID` alone on a rolling release | `linux-ubuntu26.04-x86_64`, `linux-debian13-aarch64` |
| Windows | `11` from build 22000 on (Windows Server 2025 too), else `10` | `windows-11-x86_64` |

Every version of an OS draws text its own way (macOS 27 changed 5 to 8% of each 16x16 square of
macOS 26's glyphs), so another version is another platform. Only the major version counts; each
case report names the OS in full (`source.host_os`, e.g. `macOS 27.3 (26C62)`). A key is
`<os>-<os_version>-<arch>`, `<os>-<arch>` without a version (an OS gleon names none of) and `<os>`
alone; it is `os=<os>+os_version=<os_version>+arch=<arch>` (the parts it has) when one of them
contains `-` (`os=ios-sim+arch=arm`) or when it names a version but no architecture
(`os=macos+os_version=27`); then `+<renderer>`, then `+<key>=<value>` per label, sorted by key;
all lowercase. A `fallback_platform` of an integration names the version as the table does: an
OS version its OS never reports (`macos-27.3-aarch64`, `linux-26.04-x86_64`,
`linux-ubuntu26.04.1-x86_64`) is an error, like
one without a version, whose message names the platform of the host. The CLI checks it as well
in a workspace of golden files (`baselines: goldens`), and `gleon approve` before it picks the
candidates of the fallback platform.

### Case reports (`metrics`)

Case reports are the one result format of gleon (schema: [`gleon-model/schema/case.v6.json`](../gleon-model/schema/case.v6.json)): `gleon diff` writes one per screenshot, integrations one per golden with metrics enabled. A report holds the golden and candidate SHA-256 and size, the effective tolerance and masks, the outcome (`identical`, `match`, `mismatch`, `dimension_mismatch`, `error` with its kind, `updated`, `missing`), the metrics including their headroom to the thresholds (for example `min_ssim - min_similarity` and `color_tolerance - peak_excess` in SSIM mode), where a mismatch failed (`clusters`) and the paths of the images a failure keeps in the artifacts directory. Passing goldens report their margin too, so thresholds can be tuned from measurements instead of guesses.

`clusters` groups the failing pixels of a mismatch into areas, on a grid of 8x8 squares whose touching squares (also by a corner) are one area: a changed word is one area, not one per letter. Pixels within 8 pixels of each other on both axes always share an area; pixels 16 or more apart on either axis never do, unless failing pixels between them connect the two. It holds the number of areas and the 8 largest, each with its bounds and failing pixels; messages name the only one or the largest (`differ in 3 areas, largest at (4, 8) 16x32px`), and the HTML report lists them when there are several. In SSIM mode an area counts only the pixels that changed, so fewer than `metrics.failing_pixels` (an area that fails without a changed pixel of its own is counted whole). Text that fails its tolerance is described by its worst tile instead, so a mismatch of text alone has no `clusters`.

Reports and images are kept per platform: `.gleon/runs/latest/cases/<platform>/<test name>.json` and `<artifacts dir>/<platform>/<test name>/{golden,candidate,diff}.png`, where `<platform>` is the platform key (`macos-27-aarch64`, `linux-ubuntu26.04-x86_64`, see [Platforms](#platforms)) and `<test name>` the same on every platform. A report lists only images of its own platform and name, and readers skip a report anywhere else (the flat `cases/<test name>.json` of an older gleon, a copy) with a warning; `gleon clean` removes them. Several platforms in one workspace therefore never overwrite each other: a macOS host and a Linux container on a bind-mounted checkout, or several `gleon diff --platform` runs; `gleon diff` clears only its own platform's previous reports and images. To read them as one joint run, give the processes of every platform the same `GLEON_RUN_ID` (`gleon test` keeps a preset one); the HTML and Markdown reports then name the platform next to each test (`test/goldens/a (linux-ubuntu26.04-x86_64)`), while `junit.xml` always names the platform as the `classname` and the test as the `name`, so CI tools track a test case the same way in every run. `gleon diff` exits with the result of its own cases, but renders `report.md`, `junit.xml` and `report.html` from the cases of `gleon diff` in its run on every platform: the joint run when the platforms share `GLEON_RUN_ID`, its own cases otherwise. Downloaded runs of several CI jobs can also be copied into one `latest/` without clashes.

`gleon report`, `gleon dashboard` and `gleon approve` read the reports of one run: the run of `GLEON_RUN_ID` on every platform (set it in CI, e.g. `${{ github.run_id }}-${{ github.run_attempt }}`); without it, the run of each platform on its own: on the platform where `gleon test` ran, the run it recorded in `.gleon/runs/latest/run.json` unless a newer report of that platform belongs to another run; else, and on every other platform, the run of the platform's newest report (`gleon diff` names its own run when `GLEON_RUN_ID` is not set). Platforms that ran apart (two CI jobs copied into one `latest/`, or a container's tests run apart) are thus both read, with a warning that they come from different runs. Reports without a run id (tests run without `gleon test`) are read together, without those whose golden no longer exists, and with a warning that they may mix runs; without metrics integrations record only failures, so such a run counts no passes: run the tests through `gleon test` for complete totals. Only the process environment sets `GLEON_RUN_ID`, never `.gleon/.env`. Invalid reports are skipped with a warning. `--from <dir>` reads a downloaded copy of `.gleon/runs/latest` (relative to the working directory, with its `cases/`) as it is, ignoring `GLEON_RUN_ID`; `gleon approve` takes several (`--from linux/latest --from macos/latest`), and its filters also take `<platform>/<test name>` (as under `cases/`) to approve one platform's case, or a bare platform key (`gleon approve linux-ubuntu26.04-x86_64`) to approve every case of that platform; filters match whole names, by test name and by `<platform>/<test name>` (so `linux-x86_64/foo` also matches a test named `linux-x86_64/foo` on any platform). The approved cases are listed as `<platform>/<test name>`, sorted. `golden.path` is the golden file of an integration, and for `gleon diff` the screenshot whose baseline lives in the manifests. Approving turns cases of `gleon diff` into manifests and blobs of the platform the case ran on, and overwrites the golden PNG of an integration (only `.png` files inside the workspace, outside hidden directories and not through symlinks); every candidate is checked before anything is written, and two different candidates for one golden are refused, naming both candidate files and how to pick one (a `<platform>/<test name>` filter when they come from two platforms, else one run at a time), unless the `fallback_platform` reported that golden of an integration: then the other platforms' cases for it are skipped (see "Goldens of integrations on several platforms"). The manifests of the `fallback_platform` are written first, so another platform's candidate equal to its new baseline keeps no override. `.gleon/history.json` keeps the failures of each run and counts the passes; an entry names the platforms of its run (a joint run all of them, replacing the entry of its first platform when it is recorded again), and the dashboard's platform filter shows a run under each of them.

#### Integrations in CI (e.g. Flutter)

Tests of an integration write their case reports themselves, so there is no `gleon diff` step: the Action's `verify` with `test-command` does it all (see [Flutter: Goldens in Git](#-flutter-goldens-in-git)), or by hand: give the job a run id, run the tests through `gleon test`, then report that run and upload `.gleon/runs/` for `/gleon approve` (the artifact name must start with `gleon-artifacts-<PR number>-`):

```yaml
env:
  GLEON_RUN_ID: ${{ github.run_id }}-${{ github.run_attempt }}
steps:
  - run: gleon test -- flutter test
  - if: failure() && github.event_name == 'pull_request'
    run: gleon report markdown --pr-number ${{ github.event.pull_request.number }} > gleon-report.md
  - if: failure() && github.event_name == 'pull_request'
    uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2
    with:
      name: gleon-artifacts-${{ github.event.pull_request.number }}-${{ runner.os }}
      path: .gleon/runs/
```

On Windows `gleon test -- flutter test` finds `flutter.bat` like a shell does.

#### Goldens of integrations on several platforms

Integrations commit goldens as PNG files, one per test, recorded on any platform: each golden
gleon writes names the platform it was recorded on in a `tEXt` chunk of its PNG
(`gleon:platform`, e.g. `macos-27-aarch64`; decoders ignore it), with or without a workspace or a
rule, except a golden the workspace excludes (written and compared like Flutter does: its text
is pixels like the rest, unless the call sets a text tolerance). Its text is
compared there (`text_tolerance` 0.05: a pixel of font-engine noise per 16x16 square passes, a
changed digit fails) and ignored elsewhere (1, layout exact). A golden without the stamp
(recorded by Flutter or another tool, or by the Flutter package before 0.5.0) counts as recorded on
`fallback_platform`, with the names a process reports (`macos-27-aarch64`,
`linux-ubuntu26.04-x86_64`, `windows-11-x86_64`, see [Platforms](#platforms); `macos-27-arm64`,
`linux-ubuntu26.04-x64` and `darwin` are read as them, in the config, the flags and the variables
alike, while a custom key such as `custom-arm64` keeps its spelling),
else nowhere known: its text is ignored everywhere, and a pass whose text differed says so once
per test process. Another version of the same OS is another platform: a golden of macOS 26
passes on macOS 27 with its text ignored, and a pass whose text differed says so once per test
process (on the `fallback_platform` the warning about goldens recorded elsewhere says it).

| Update mode (`--update-goldens`) | |
|---|---|
| A missing golden, or one recorded here or nowhere known | written, stamped with this platform |
| The same image, stamped | left as it is |
| The same image, unstamped (recorded here or nowhere known) | written once more, stamped: `--update-goldens` on the recording platform is how an older golden gets its stamp |
| A golden recorded on another platform, with a `fallback_platform` | left as it is while the candidate passes against it (only its text differs), with a warning naming the `fallback_platform` that records it again, so goldens never flip between platforms over their glyphs; written over when it would change |
| A golden recorded on another platform, without a `fallback_platform` | written over (nothing could record it again) |
| On the `fallback_platform`, a golden recorded elsewhere | recorded again, even when only its text differs |

The `fallback_platform` warns about each golden recorded elsewhere it compares (its text is not
compared there); with `GLEON_REQUIRE_CANONICAL=1` it compares them as its own instead, so their
glyphs fail until they are recorded there. A `text_tolerance` set in the rule or the call
applies on every platform, so `1` turns text comparison off everywhere. `golden.platform` of a
case report names the stamp. A failure of a golden a rule covers names its case report (by
its absolute path) and `gleon report html`, which renders the reports of the run.

`gleon approve` writes the candidates of integrations stamped with the platform of their case.
When the `fallback_platform` reported a golden in the approved runs, its result holds: passed, the
golden stays; failed, its candidate is written; the other platforms' cases for that golden are
skipped with a warning (a `fallback_platform` that names only an OS and its version makes every
architecture of it canonical, so their differing candidates conflict). PNG optimizers that strip text chunks drop the
stamp. A `text_tolerance` set below 1 compares text on every platform, so update mode on another
platform than the golden's rewrites it whenever the glyphs differ: the golden then moves between
the platforms that update it.

```bash
gleon approve --from metrics-macos-arm64
gleon approve --from metrics-macos-arm64 --from metrics-linux-x64
```

The platform is the test process's: an x86_64 Flutter under Rosetta on Apple silicon runs as
`macos-27-x86_64`. The `platform` of `.gleon/gleon.yaml`, `GLEON_PLATFORM` and the platform flags
set the CLI's platform only. The case `name` and rule matching are the same on every platform.

---

## 🚀 CI/CD Integration (GitHub Actions)

`gleon` provides a composite GitHub Action (`gleon-rs/gleon`) for turnkey CI verification.

### CI/CD Prerequisites (Shallow Clone Constraint)

> [!IMPORTANT]
> `gleon diff`, `gleon test` and the `verify` command read the manifests of the checkout, so a shallow clone is enough for them.
> `gleon gc` keeps the blobs that these manifests name: those of the workspace, at `HEAD`, and at the tip of each branch, remote branch, tag and pull request ref. It reads no older commit, so after the grace period it deletes a blob that only an older commit names, also in a full clone.
> `gleon gc` refuses a **shallow clone** (`fetch-depth: 1`, the default of `actions/checkout`) unless `--force` or `--dry-run` is given: such a clone has no other branches and tags.
>
> **In the job that runs `gleon gc`, configure `actions/checkout` with `fetch-depth: 0`:**

```yaml
- name: Checkout repository
  uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
  with:
    fetch-depth: 0 # no shallow clone: every branch and tag, whose tips gleon gc reads
```

### Pull Request Verification Workflow

Add `.github/workflows/visual-tests.yml` to your repository:

```yaml
name: Visual Regression Tests

on:
  pull_request:
    branches: [main]

jobs:
  verify:
    runs-on: ubuntu-26.04 # the Linux binary needs the glibc of Ubuntu 26.04 or newer
    permissions:
      contents: read
      pull-requests: write # Required to post diff reports as PR comments
    steps:
      - name: Checkout code
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1

      - name: Run Test Suite (generate actual screenshots)
        run: npm test # or flutter test, cargo test, etc.

      - name: Run gleon Visual Regression Verify
        uses: gleon-rs/gleon@main
        with:
          command: "verify"
          github-token: ${{ secrets.GITHUB_TOKEN }}
```

### Action Inputs

| Input               | Description                                                                                           | Default                       |
| :------------------ | :---------------------------------------------------------------------------------------------------- | :---------------------------- |
| `version`           | Release version tag to download (e.g. `'v0.4.0'` or `'latest'`)                                       | `'latest'`                    |
| `command`           | Execution mode: `'verify'` (pull + diff + report) or single command (`'diff'`, `'pull'`, `'approve'`) | `'diff'`                      |
| `github-token`      | Token (`${{ secrets.GITHUB_TOKEN }}`) for the PR comment of `verify`                                    | `${{ github.token }}`         |
| `working-directory` | Working directory to run gleon from (useful for monorepos)                                            | `'.'`                         |
| `args`              | Additional flags for the selected command (whitespace-separated, or a JSON array of strings)          | `''`                          |
| `test-command`      | For `verify`: the tests of an integration (`flutter test`), run as `gleon test -- <command>` instead of `pull` + `diff` | `''`         |
| `artifact-name`     | For `verify`: the name of the uploaded run; `/gleon approve` needs `gleon-artifacts-<PR number>-<unique per job>` | `gleon-artifacts-<PR number>-default` |
| `pr-number`         | For `verify`: the pull request that gets the comment                                                  | the event's pull request      |
| `license-key`       | The license key (`GLEON_LICENSE_KEY`) for the CI of private repositories (see [License](#-license))   | `''`                          |
| `strict`            | Stop with exit code 42 instead of a warning when the run has no valid license key (`'true'` / `'false'`) | `'false'`                  |
| `checksum`          | The expected SHA-256 of the binary. The binary is always checked against `SHA256SUMS.txt` of its release; this pins it independently of the release | `''` |

The Action downloads the binary of `version`; on Linux it needs the glibc of Ubuntu 26.04 or newer (`runs-on: ubuntu-26.04`). `gleon-rs/gleon@main` always runs the newest Action; to pin it, reference a release tag instead (`gleon-rs/gleon@v0.4.0`, releases are immutable) and set `version` to the same tag.

---

## 📸 Approving Visual Baseline Changes in Pull Requests

When `gleon` detects visual regressions during a PR CI run, it automatically posts a detailed Markdown report with diff previews in the PR comment section.

To accept the new visual changes as the updated baseline:

1. **Approve All Changed Screenshots**:
   Comment directly on the PR:

   ```text
   /gleon approve
   ```

2. **Approve Specific Tests Only**:

   ```text
   /gleon approve auth/login
   ```

### Enabling `/gleon approve` Comments

To enable comment-based approvals, add `.github/workflows/gleon-approve.yml` referencing the reusable workflow. It approves the cases of the PR head's latest runs and commits the new baselines to the PR branch: golden PNGs in a goldens workspace (no storage secrets needed), manifests otherwise (their blobs need the `GLEON_STORAGE_URL` secret and the provider credentials; without them it fails). It runs gleon from the default branch with the PR's own `.gleon/gleon.yaml` and manifests (never the PR's code), so a PR that adds `.gleon/` or switches to `baselines: goldens` is approved as it will be merged. A CI job that failed before comparing any golden uploads an empty run, which is read as one. In a private repository it passes the `GLEON_LICENSE_KEY` secret to gleon (`secrets: inherit` does that):

```yaml
name: gleon approve

on:
  issue_comment:
    types: [created]

jobs:
  approve:
    permissions:
      actions: write
      contents: write
      pull-requests: read
    uses: gleon-rs/gleon/.github/workflows/approve.yml@main
    with:
      trigger-workflow: "visual-tests.yml" # Optional: auto-rerun CI after baseline approval
    secrets: inherit
```

---

## 🏗️ Architecture & FAQ

### Why does gleon enforce `.gitignore` for baseline images?

`gleon` separates the **control plane** (manifests) from the **data plane** (images) using a **Content-Addressable Storage (CAS)** architecture.

Committing binary blobs directly to Git causes repository bloat, slow clone times, and unmanageable PR diffs. `gleon` solves this:

- **Manifests in Git:** Tiny, deterministic JSON files (`.gleon/manifests/**/*.json`) containing cryptographic digests (SHA-256) and spatial dimensions.
- **Blobs in Object Storage:** Actual PNG images (`.gleon/blobs/`) are ignored by Git. They are uploaded to S3-compatible object storage via `gleon push` and downloaded on demand via `gleon pull`.

### How do I handle cross-platform rendering diffs?

Different operating systems (macOS vs Ubuntu CI) render fonts and anti-aliasing differently. **Never inflate global error thresholds to mask these differences!**

Instead, use **Sparse Multi-Platform Baselines with Fallback**:

1. Configure `fallback_platform` in `.gleon/gleon.yaml` (e.g. `os: macos`, `os_version: "27"`, `arch: aarch64`).
2. Tests that render identically across platforms dynamically inherit the fallback baseline in memory.
3. Only genuine platform-specific differences generate override manifests when approved (`/gleon approve`).
4. If an override later becomes byte-identical to the fallback, `gleon approve` automatically prunes the redundant manifest.

### How do I delete obsolete tests (Orphan Cleanup)?

When a golden test is removed from the codebase:

1. `gleon status` detects the missing image file and reports it as `Deleted`.
2. Running `gleon stage` on the **fallback platform (macOS)** removes the manifest from Git.
3. Once the fallback manifest is removed, all secondary platforms automatically stop tracking the deleted test.

---

## 💻 Building and Contributing Locally

### Prerequisites

- Rust 1.100 nightly (Edition 2024), pinned in `rust-toolchain.toml` and installed automatically by rustup

### Commands

```bash
# Build binary in release mode
cargo build --release --workspace

# Install binary into local cargo bin (~/.cargo/bin)
cargo install --path gleon --bin gleon --force

# Run full test suite
cargo test --workspace

# Run clippy lints
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Format code
cargo fmt --all
```

---

## 📄 License

The crates shared with other integrations — `gleon-engine` (comparison engine), `gleon-model` (configuration, naming, platform keys and case reports) and `gleon-ffi` (C ABI for the Flutter package) — are licensed `MIT OR Apache-2.0`.

The `gleon` CLI and `gleon-core` are licensed under the [Business Source License 1.1](../LICENSE) (BUSL-1.1). Its Additional Use Grant makes them free for individuals, hobbyists, non-commercial open-source repositories and unlimited local development; commercial CI/CD use needs a commercial license. Each version becomes Apache-2.0 four years after its release, or on July 13, 2030, if that date is earlier.

gleon is free for all users until December 31, 2027. Commercial licenses and their prices come in 2028 (see [gleon.rs](https://gleon.rs/#pricing)).

What the CLI checks, before every command:

- Local runs and the CI of public GitHub repositories need no key. Every other CI run counts as private: a private GitHub repository, and every other CI provider.
- Set the key in `GLEON_LICENSE_KEY` (the `license-key` input of the Action). On a CI provider other than GitHub Actions, GitLab, Travis CI, Bitbucket and CircleCI, also set `GLEON_PROJECT_PATH` to the repository (`owner/name`) the key names.
- In private CI without a valid key, an official release less than 90 days old prints a warning and continues. With `--strict` (`GLEON_STRICT=1`, the `strict` input of the Action) it stops with exit code 42 instead.
- In private CI without a valid key, a binary built from source or an official release more than 90 days old stops with exit code 42.
- An expired key keeps working for 14 days, with a warning.
