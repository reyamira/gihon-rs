# Gihon

Gihon is a Rust library and CLI for planning, building and recovering mixed-language products. Each product declares its inputs, dependencies and local command in `Gihon.toml`.

## Platforms

Linux (glibc or musl) and macOS support isolated and non-isolated products. On Alpine, install `bash`, `git`, `coreutils`, `tar`, `zip`, Info-ZIP `unzip` and `build-base` for the mixed example and transport checks. On macOS, put GNU tar and coreutils before the system tools for those checks.

Windows supports native non-isolated producers and verification, including `schedule`, `run`, checkpoint recovery, `export` and `receive`. Run scripts through an explicit interpreter, for example `command = ["bash", "scripts/check.sh"]`. Put Git Bash before WSL on `PATH`. Initialize the compiler environment before starting Gihon. Windows uses Job Objects for cancellation. Background processes cannot outlive their producer.

Use a separate local store on each system. Transfer bundles, not store directories. Windows uses a lock file in the store root, even for `usage`. It flushes file data but cannot flush directory entries. After a power loss, the latest names can be missing.

For a Linux coordinator and a Windows worker, set `core.autocrlf=false` **before checkout** on Windows. Keep the file bytes identical. Windows takes executable bits from the Git index. Untracked generated inputs must be non-executable on Linux. Schedule the Windows product and its dependencies with `--product`; do not include unrelated isolated work. Give native dependencies the same runner requirements. Transfer the plan and its independent pin to Windows. Return the exported bundle and its independent digest for `receive` and `fan-in` on Linux.

## Quickstart on Linux

Use current stable Rust with Cargo, Git, GNU tar and `jq`. Run these commands in Bash from the repository root or the unpacked crate directory.

The [mixed example](examples/mixed/Gihon.toml) builds a Rust binary with its own lockfile. It packages that binary with Swift sources and builds an independent client. No Swift compiler is required.

Cargo excludes nested packages from crate archives. The example therefore ships its native manifest as `Cargo.toml.in`. Rename it in the temporary copy before you index the inputs.

```bash
set -euo pipefail
work=$(mktemp -d)
cargo build --locked --bin gihon --target-dir "$work/target"
gihon="$work/target/debug/gihon"
cp -R examples/mixed "$work/demo"
cd "$work/demo"
mv native/Cargo.toml.in native/Cargo.toml
git init -q
git add -- . ':(exclude)swift/generated'
"$gihon" inventory
"$gihon" build --jobs 2 > "$work/build.json"
pin=$(jq -er .digest "$work/build.json")
printf '\n// Wrapper fix\n' >> swift/Sources/App/main.swift
"$gihon" plan --base "$pin" | jq '.products | map_values(.action)'
"$gihon" build --base "$pin" | jq .built
"$gihon" recover --manifest "$pin" --product swift --output "$work/original.tar"
```

The second build runs only `swift`. Recovery writes the **original** archive without running any producer. The temporary directory contains the example, build products and local store.

## Reuse local builds

Use `gihon plan --local` to preview reuse. Run `gihon build --local` to build only missing or changed products.
Add `--product NAME` to select a product and its dependencies.

Each `build` records its own completed producers in the store, even without `--local`.
After failure or interruption, repeat `build --local` without a pin or log.
Gihon looks up each input key, checks the exact dependency artifacts and verifies the output bytes.
Returning to earlier inputs can reuse an older result. A missing object requires a rebuild. Corrupt objects stop the build.

Use `--local` only if you trust the store and everyone who can write to it.
Imports, received bundles and reused products do not create local records.
Stores from older versions need one local build first.
Without `--local`, an unpinned build still starts from scratch.
Use `--base` or `--resume` instead of `--local` for caller-pinned reuse.
The library opt-in is `Project::with_local_reuse()`.

## Declare the boundary

- `tracked` selects Git-indexed files or directories. `generated` names files that must already exist. `dependencies` supplies product outputs through `GIHON_DEP_<name>`.
- `cargo` selects a Cargo manifest. Discovery uses offline Cargo metadata, package lists and tracked files. With `cargo_inputs`, audit `inventory` for omitted files. Declare indirect inputs such as build scripts and assets explicitly.
- Record exact tool versions, target and settings. The example uses illustrative toolchain labels. Gihon does not inspect arbitrary environment variables or sandbox commands. Run only trusted declarations.
- Write one file to `GIHON_OUTPUT`. For `outputs = ["index.js", "package.json", "module.wasm"]`, write exactly those files into the supplied directory.
- Repeat `--product NAME` to select products and their prerequisites. `plan` reports input changes separately from missing cached bytes.

Use `gihon --config build/Gihon.toml --input-root checkout build` to keep declarations outside the input tree. Input paths must stay inside the selected directory and cannot cross symlinks. The default store stays beside the configuration. Without `--input-root`, commands and input discovery use the configuration directory.

Set `isolated = true` on a product to start its producer in a private copy of its declared files. Gihon keeps a stable path under the store for each input root, project and product. It preserves unchanged file timestamps and removes undeclared files from that copy before the next run. Concurrent builds take turns using the same copy. Keep compiler caches outside it. Do not put user files in `trees/`. Store cleanup does not remove these copies.

Isolation requires Linux `openat2` support or macOS. It changes the product key. It is **not a sandbox**. Commands can still access the host. Input discovery uses the original input root.

For paths that must exist but have no source content, set `empty_files = ["unused/src/lib.rs"]` on an isolated product. Gihon creates empty, non-executable files only inside the owned tree. It does not read these paths from the checkout. Use distinct relative paths that do not overlap declared inputs or each other. The sorted names affect the command key, not the source inventory.

## Share product settings and tracked files

```toml
project = "sdk"

[defaults]
toolchain = "pinned"
target = "x86_64-unknown-linux-gnu"
isolated = true
environment = ["TOOL_IMAGE"]
tools = { cc = ["cc", "--version"] }

[files]
native = ["src", "include"]

[products.library]
tracked_groups = ["native"]
tracked = ["scripts/build.sh"]
command = ["sh", "scripts/build.sh"]
```

Products override `toolchain`, `target` and `isolated` individually.
Gihon combines environment names and merges tools by name. A product's command wins for the same tool.
Each product adds the paths from `tracked_groups` to its own `tracked` list, in group order, skipping repeated paths.
Only the resolved declaration counts for identity. Moving values into defaults or a named group does not itself change a product key.

## Write named products to a directory

For a single-file product, add a `filename` to its declaration:

```toml
environment = ["VERSION"]
filename = "terminal-engine-c-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
```

Run `VERSION=2.1.0 gihon build --local --product c --product python --output dist`.
Gihon creates `dist` only after every requested file passes verification. It never replaces an existing path.
The parent directory must exist. Producers still write to `GIHON_OUTPUT`.

Each requested product needs a `filename`. Implicit dependencies do not. Without `--product`, Gihon requests every product.
Use flat, distinct names with ASCII letters, digits, dots, underscores or hyphens.
Declare each `${VARIABLE}` in `environment` and set it before the build.
Gihon checks names and variables before running any producer.
Changing a filename alone reuses matching bytes. Changing a declared environment value changes the product key.

## Tool identity and diagnostics

To track installed tools and specific build settings, add these fields to a product:

```toml
tools = { rust = ["rustc", "-Vv"], linker = ["ld", "--version"] }
environment = ["RUSTFLAGS", "SDKROOT"]
```

Planning runs each declared probe in the producer's working directory. Gihon hashes the executable bytes, command arguments and both output streams. It checks again after production. Use stable, read-only version commands. For proxies, declare the actual compiler separately if its identity matters. The probe does not track implicit libraries or subprocesses.

`plan` never runs build producers. For isolated products with probes, it can refresh the locked input tree even on a cache hit. Declare any version files and relative probe executables as inputs. A version manager can also read settings above the tree, under the store. Probes cannot depend on output or dependency paths. Gihon checks the isolated tools again immediately before production. Products without probes need no tree for planning or reuse.

Older builds with both isolation and probes used the source directory for probes. Rebuild those products once before reuse. You can still recover their original bytes with a trusted manifest pin.

Only selected environment variables affect the settings digest. Unset and empty values differ. Probe output and selected values do not appear in reports. Do not use credentials as inputs: hashes can reveal guessable values. Commands inherit the caller's environment and producers can write logs.

- `plan --explain --base PIN` adds guidance and names changed or rebuilding dependencies.
- Repeat `--base PIN` on `plan`, `build` or `run` to combine individually trusted manifests and checkpoints. Gihon matches current products and exact dependency artifact IDs, not argument order. Conflicting matches stop the operation. A stale candidate cannot override a matching one. Use a single base with `--prior-inventory`.
- Save `inventory` output outside the input tree at build time. Add `--prior-inventory FILE` to the explained plan for added, removed and modified paths. Gihon checks the saved file records against the base. Portable manifests do not contain these paths.
- `build --diagnostics` and `run` report decisions, guidance, counts and elapsed nanoseconds. `planning_ns` includes runner validation. `producer_ns` measures the command only. It is null for reuse. Times can overlap and do not estimate savings.

## Verification and commit-bound packaging

Model a check as a product. Here `native` is an existing compilation product:

```toml
[products.smoke]
dependencies = ["native"]
requires = ["linux"]
verify = { policy = "nonempty-v1", baseline = "release-7" }
target = "host"
toolchain = "sh"
command = ["sh", "-c", 'test -s "$GIHON_DEP_native"']

[products.provenance]
dependencies = ["native", "smoke"]
requires = ["packager"]
commit_bound = true
target = "portable"
toolchain = "sha256sum"
command = ["sh", "-ec", 'echo "$GIHON_COMMIT" > "$GIHON_OUTPUT"; sha256sum < "$GIHON_DEP_native" >> "$GIHON_OUTPUT"']
```

Gihon passes the labels in `GIHON_POLICY` and `GIHON_BASELINE`. Use immutable identifiers. Declare policy files, baselines and scripts as inputs if their contents can change. A check must exit zero and must not write `GIHON_OUTPUT`. Gihon creates the receipt after success and input validation. Its identity binds the input key, policy, baseline, host OS and architecture, tools, settings, target and exact dependency artifact IDs. A command that silently skips a test and returns zero is indistinguishable from success. Make the check fail closed.

Use `--commit` with a caller-verified, full lowercase Git ID. Only `commit_bound` products receive `GIHON_COMMIT` and include it in their keys. Ensure producers without that option do not implicitly read the revision from Git or CI variables. A new commit can reuse unchanged compilation and checks but must produce new provenance. Import cannot create either check or commit evidence.

## Distributed execution

1. On the coordinator, run `gihon --commit "$sha" schedule --product provenance --output plan.json`. Save the returned `digest` independently. The plan pins declarations, file inventories, capability labels, output names and dependency edges. It contains no command text or probe output. Scheduling runs no producers or tool probes. For `cargo` declarations, provide Git, offline Cargo metadata, the lockfile and cached dependencies on each checkout that validates the plan.
2. On a worker, run `gihon --commit "$sha" run --plan plan.json --pin "$plan_pin" --capability linux --product smoke --checkpoint-log progress.jsonl`. Repeat `--capability` and `--product` as needed. Use `--jobs` to bound concurrency. Runner labels are caller assertions, not host attestation. Products with `requires` use `run`, not `build`.

   `run` checks readiness for the selected closure before it starts the first producer. You do not need a separate preflight. To see the decisions without producing anything, replace `--checkpoint-log progress.jsonl` with `--preflight`. Keep the same plan, pin, products, capabilities, commit and any `--base` or `--resume` pins.

   Both modes validate the entire pinned plan before selecting work. Gihon checks foreign prerequisites without probing their tools. Local probes run and Gihon can create or refresh isolated input trees. Preflight reports `build` or `reuse` for the selected closure without publishing evidence or writing checkpoint logs. It cannot guarantee that a producer will succeed. Each isolated producer refreshes and locks its tree again when it starts.

3. Transfer each selected closure with `export` and `receive` as below. On the destination, run `gihon --commit "$sha" fan-in --plan plan.json --pin "$plan_pin" --manifest "$smoke_pin" --product smoke`. Repeat `--manifest` for independent workers. Use only independently trusted pins. Fan-in checks coverage, declarations, inputs, dependency IDs and bytes. It rejects imports, extra products and conflicting current results. Omit `--product` to require the entire plan.
4. On the packaging worker, run `gihon --commit "$sha" run --plan plan.json --pin "$plan_pin" --capability packager --product provenance --base "$merged_pin"`. Give each foreign producer its own requirements, including `requires = ["linux"]` on `native` in this example. A missing capability requires pinned, matching upstream evidence. Gihon does not run foreign probes. For locally eligible work, it checks the current tools before reuse.

Repeat `schedule --base PIN` to check trusted manifests and checkpoints without running probes. The `reusable` array in standard output lists matching portable products in plan order. It does not change the plan file or digest. Local `run` still checks tools for products it can execute.

With `build` or `run`, set `priority = 10` in a product declaration to run it before lower-priority ready work. Higher signed integers go first. Equal priorities use plan order. The default is zero. Priority does not affect product identity or override dependencies.

On failure, Gihon stops admitting new work and normally waits for active producers. Add `--keep-going` to finish independent branches instead. Failed products block their consumers. The command still fails. Checkpoint errors stop admission.

Alternatively, use `--fail-fast` to cancel active producers. On Unix, SIGHUP, SIGINT and SIGTERM also request cancellation. Gihon sends SIGTERM and allows up to 15 seconds before SIGKILL. Keep producer descendants in their process group. Detached services are outside this boundary. Completed checkpoints remain available. Library callers can supply a `Cancellation` through `BuildOptions` without installing signal handlers.

`run --resume PIN` strictly checks a trusted partial checkpoint instead of a base. To move completed work, use `export --checkpoint PIN` and `receive --checkpoint SUBSET_PIN` in place of `--manifest`. A checkpoint can retain earlier successes from a failed attempt. It does not grant a pass to a missing, interrupted or failed check. Require the full expected closure before making a release decision.

Library entry points: `Project::with_commit`, `Project::execution_plan`, `ExecutionPlan::save`, `ExecutionPlan::load`, `Project::run`, `Project::fan_in`, `Store::export_checkpoint` and `Store::receive_checkpoint`.

## Local store maintenance

`gihon --store DIR usage` reports object counts, bytes and orphan candidates. `gihon --store DIR cleanup` is a dry run. Review the candidates before using `cleanup --apply`.

Every stored manifest and checkpoint protects its objects, including dependencies and group members. This protection does not grant trust for reuse or release. Cleanup does not expire builds or delete evidence. Supply `--manifest PIN` and `--checkpoint PIN` for records that must be present. Repeat each flag as needed. Otherwise, cleanup cannot detect missing records.

Use a dedicated local store. Cleanup requires exclusive access. Stop older Gihon versions and external file operations first, because they do not participate in the lock.

## Trust and recovery

Keep manifest pins in a trusted record separate from `.gihon`. A digest verifies bytes, not release approval. The caller owns signing and publication.

- Use `build --checkpoint-log NEW_FILE` to record successful products. After failure, use `build --resume PIN` with a trusted checkpoint digest. Stale inputs or missing bytes prevent resume.
- Repeat `--product` with `recover` to publish several products together. For example, `gihon recover --manifest "$pin" --product app --product assets --output restored` creates `restored/app` and `restored/assets`. Each product is a file or a directory of group members. Gihon verifies all selected bytes before publishing the new directory. One `--product` still writes directly to `--output`.
- `import --product NAME --input PATH --expected SHA256` records existing bytes for recovery. For a group, hash the compact sorted JSON map of filenames to lowercase SHA-256 digests.
- For reuse, supply `--expected-key KEY` from the original build. For dependencies, also supply `--base PIN` and one `--expected-dependency NAME=ARTIFACT_ID` per original direct dependency.
- `export` includes only selected products and their dependencies. Send the returned **subset digest** through a trusted channel. `receive` requires that digest, not the original build pin when the selection is smaller.

The following local example continues in the same shell. Neither transport command needs a checkout.

```bash
cd "$work"
"$gihon" --store demo/.gihon export --project demo --manifest "$pin" --product swift --output swift.bundle > export.json
subset=$(jq -er .digest export.json)
"$gihon" --store receiver receive --project demo --manifest "$subset" --product swift --input swift.bundle
"$gihon" --store receiver recover --project demo --manifest "$subset" --product swift --output restored.tar
cmp original.tar restored.tar
```

## GitHub Actions artifacts

Export exactly one `gihon.bundle` file. Upload that file with the official `actions/upload-artifact` action pinned by your workflow. Keep its immutable `artifact-id` and `artifact-digest` plus the exported subset pin in an independent record. Do not use an artifact name, a branch or a run ID alone as proof.

`actions-receive` requires authenticated `gh` with Actions read access on github.com and `unzip`. Without `--trusted`, the command verifies in a disposable store. Use that mode for pull requests. Never promote pins reported by an untrusted job merely because its bytes verify.

```sh
gihon --store trusted-store actions-receive \
  --repo "$repo" --artifact-id "$id" --run-id "$run" --head-sha "$sha" \
  --archive-sha256 "$archive_digest" --project demo --manifest "$subset" \
  --product smoke --trusted --workflow-id "$workflow" \
  --workflow-path .github/workflows/build.yml --trusted-ref main \
  --workflow-sha256 "$reviewed_yaml_digest" --producer-attempt "$attempt" \
  --producer-job-id "$job_id" --producer-job 'build (linux)' \
  --producer-step build --producer-slot linux
```

Trusted receipt requires Actions and Contents read access. Pin the SHA-256 of independently reviewed workflow bytes, not a digest supplied by the run. Gihon compares the raw file at the pinned head, workflow ID, path, repository and ref. Use only same-repository `push`, `workflow_dispatch`, `schedule` or `release` workflows that execute the reviewed file at that head. Protect branches and tags that share a short name. Pin referenced actions and reusable workflows independently. This check does not attest to the runner or transitive code.

The artifact API does not identify its producing job or attempt. Use this producer protocol even on the first attempt:

1. Give each producer a unique slot. Run the named build step without `continue-on-error`. Export the selected closure on success.
2. Give the pinned upload action `id: upload`. Set `name: gihon-${{ github.run_id }}-${{ github.run_attempt }}-linux` for slot `linux`. Upload only `gihon.bundle`. Do not overwrite an earlier artifact.
3. Immediately after upload, record the [immutable upload ID](https://github.com/actions/upload-artifact#using-outputs) in a [step name](https://docs.github.com/en/actions/reference/workflows-and-actions/contexts#context-availability):

```yaml
- name: gihon-id-${{ steps.upload.outputs.artifact-id }}-ok
  env:
    ARTIFACT_ID: ${{ steps.upload.outputs.artifact-id }}
  shell: bash
  run: '[[ "$ARTIFACT_ID" =~ ^[1-9][0-9]*$ ]]'
```

Pin the original [attempt](https://docs.github.com/en/rest/actions/workflow-runs#get-a-workflow-run-attempt) and [numeric job ID](https://docs.github.com/en/rest/actions/workflow-jobs#get-a-job-for-a-workflow-run), not the latest retry. The job, producer step and later ID step must all succeed. Missing, duplicate or truncated markers fail closed. GitHub does not document a step-name length guarantee. The marker uses at most 32 ASCII bytes with a numeric ID and a fixed suffix. If the API omits the binding, rerun the producer. Never infer it from upload times.

Normal receipt requires a completed successful attempt. For a successful job in a completed failed attempt, add `--as-checkpoint`. Use `--resume` for strict recovery or `--base` for product reuse. A checkpoint alone is not a `fan-in` manifest. A later retry cannot certify an earlier failure. `ActionsReport` distinguishes the attempt conclusion and checkpoint status. Neither receipt nor fan-in authorizes signing or publication.

Commit-bound artifacts must match the pinned head. `--max-bytes` limits the archive and extracted bundle separately.

## License

Choose either the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE).
