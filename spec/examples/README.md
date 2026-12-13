# Executable examples for Enumeray 2

Each example has an `author/` project, a `recipient/inputs/` directory and a byte-exact `expected/` output tree. The programs run independently of Enumeray. The CLI transcripts specify the behaviour required from a version 2 implementation.

Use disposable copies of the example directories. Keep program files on the author's machine. A recipient only needs their copy of `recipient/`, the sibling `expected/` test data, a share reference and a private invitation. Use [separate signed-in accounts](../interfaces/configuration.md) on the same deployment. Sign in once with `enumeray auth login` in each account.

## One procedure for all eight examples

Core qualification uses the seven direct examples below. The Slurm example
is one way to exercise the [external execution journey](../verification/acceptance.md#external-execution-journey).

Start in the chosen example's directory on each machine. Complete any preparation in the table first. The author substitutes the recipient's verified email and runs the following commands.

```sh
cd author
enumeray share . --with colleague@example.org
```

Keep the process running. Deliver the printed reference and the invitation from `.enumeray/invitations/` privately. The recipient saves the file as `invitation.json` beside `inputs/` and replaces the sample value of `SHARE` with the printed reference.

```sh
cd recipient
SHARE=sh_0123456789abcdef0123456789abcdef
chmod 600 invitation.json
enumeray submit "$SHARE" --invite-file invitation.json --wait
```

Expect one accepted run, `succeeded`, a complete result and a verified local collection. Set `RUN_DIR` to the directory printed for **this submission**. Compare paths and bytes, including zero-length files. A clean comparison prints nothing and exits 0.

```sh
RUN_DIR=runs/2026-11-25T143205.123Z_r7k2
diff -r ../expected "$RUN_DIR/outputs"
```

Use the reported short ID for further inspection. The first successful submission saves the workspace default. The following variations assume the same recipient directory, redeemed invitation and online share. Each fresh submission creates a separate bundle.

| Example | Author prerequisite or preparation | Expected observation |
| --- | --- | --- |
| [Hello world](hello-world/author/publication.json) | POSIX `sh` and executable `run` | `hello.txt` contains `Hello, world!` and LF. The recipient can also omit `inputs/` entirely. |
| [Meter readings](meter-readings/author/publication.json) | Python 3.12. The packaged smoke test passes before activation. | `exceptions.csv` contains the header and only `M-02,143` at 120 kWh. |
| [Image processing](image-processing/author/publication.json) | Python 3.12 | In `negative.pgm` the six binary samples are 255, 247, 191, 128, 1, 0. The sample accepts the exact three-line header in `pixels.pgm`. |
| [Directories](directories/author/publication.json) | Python 3.12 | `digests/` mirrors `batch/`. Every file contains its corresponding SHA-256 in lowercase hex followed by LF. The two `top.txt` files have distinct digests. |
| [Long-running](long-running/author/publication.json) | Python 3.12 | `started.txt` and `finished.txt` contain their respective stems plus LF. The default run logs five one-second progress updates. |
| [Compiled](compiled/author/publication.json) | From `compiled/author/` build `c++ -std=c++17 -O2 count.cpp -o count` for the execution host. Share the resulting executable. | `bytes.txt` contains `7` and LF, counting the final LF in `payload.txt`. |
| [Slurm](slurm/author/publication.json) | See [submission host](#slurm-submission-host) below. | `count.txt` contains `3` and LF after the scheduler confirms completion. |
| [Recovery](recovery/author/publication.json) | Python 3.12 | `digest.txt` records the SHA-256 of the frozen `payload.txt`. `finished.txt` contains `finished` and LF. |

## Meter readings and defaults

The [smoke input](meter-readings/author/examples/smoke/inputs/parameters.json) sets `max_kwh` to 120. To exercise the entrypoint directly, start in `meter-readings/author/` with a fresh output directory and run the following.

```sh
mkdir sample-output
python3.12 run.py examples/smoke/inputs sample-output
diff -r examples/smoke/expected sample-output
```

In `meter-readings/recipient/` after the shared procedure, exercise default application and invalid overrides.

```sh
printf '{}\n' > inputs/parameters.json
enumeray submit --name defaults --wait
enumeray submit --set max_kwh=-1
```

The first run's frozen `parameters.json` has `max_kwh` equal to 100. Its report contains `M-02,143` and `M-03,110` in source order. The negative threshold exits 2 before uploading or accepting work.

## Chain a meter report into a second share

Use the [meter](meter-readings/author/publication.json) and
[digest](recovery/author/publication.json) projects with two different
publishers. Follow the [usual preparation](#one-procedure-for-all-eight-examples)
for each author. As one signed-in recipient, redeem both invitations and
set `METER_SHARE` and `DIGEST_SHARE` to the corresponding references.
Use sample data in disposable workspaces on the same service.

From a fresh copy of the examples directory, run the handoff script with
Python 3.12.

```sh
cp -R meter-readings/recipient meter-recipient
mkdir digest-recipient
python3.12 chain-meter-report.py "$METER_SHARE" meter-recipient "$DIGEST_SHARE" digest-recipient
```

The [script](chain-meter-report.py) runs the meter check at 120 kWh and
waits for a successful, complete and verified collection. It reads the
run path from that submission's JSON result, then copies
`outputs/exceptions.csv` to a temporary input directory in the digest
workspace under the name `payload.txt`. The next submission sends the
CSV to the digest publisher through the usual input transfer. Its
`digest.txt` contains the SHA-256 of the entire CSV, including the final LF.

For the failure case, append an invalid reading to the disposable meter
input and run the same script again.

```sh
printf 'M-04,invalid\n' >> meter-recipient/inputs/readings.csv
python3.12 chain-meter-report.py "$METER_SHARE" meter-recipient "$DIGEST_SHARE" digest-recipient
```

The meter fails after writing an available CSV. Strict submission
collects the partial result and reports exit 1 with its run path. The
script exits with that failure before starting the digest submission.
[Paired acceptance case](../verification/acceptance.md#two-share-handoff)

## Empty directories and export

Git preserves the zero-byte file in `batch/nested/`. Add an empty directory explicitly in `directories/recipient/` before a second submission.

```sh
mkdir -p inputs/batch/nested/vacant
enumeray submit --name tree --wait
enumeray collect tree --output export
```

Set `RUN_DIR` to the printed path for `tree`. Confirm that `inputs/batch/nested/vacant/` and `outputs/digests/nested/vacant/` both exist there and are empty. Compare the first export with the local bundle and its run record. On a
later retry, a matching export keeps its original `run.json` even if log
closure advances the local observation.

```sh
test -d "$RUN_DIR/inputs/batch/nested/vacant"
test -d "$RUN_DIR/outputs/digests/nested/vacant"
diff -r "$RUN_DIR/outputs" export/outputs
cmp "$RUN_DIR/run.json" export/run.json
```

## Output limits for shared programs

Plan the declared outputs for each run around the service's
[transfer caps](../interfaces/api.md#transfer-protocol). A published result
can include up to 10,000 entries, with directories counted as entries, and
up to 1 TiB of file contents. Individual files can be up to
167,772,160,000 bytes. To set a 100 MiB output limit for this share, start
the worker with the byte limit.

```sh
enumeray share . --max-output-bytes 104857600
```

The service records the effective output cap when accepting each run.

If valid output exceeds the entry or byte limit, the worker selects entries
from required slots first, then considers optional entries. It uses a fixed
path order within each group. For example, an output tree with 10,001 eligible entries whose bytes fit
keeps 10,000 entries. The author sees a warning in `enumeray share` with
the run ID, the cap, and the retained and omitted counts. Its private
diagnostics identify the omitted paths.

The recipient can see the incomplete result with `enumeray status RUN --outputs`
and collect the verified files. A script using `--wait --require-success`
receives exit 1 after the available files are collected.
[Selection rule](../behaviour/transfers.md#apply-aggregate-output-limits)

## Live logs and cancellation

In `long-running/recipient/`, start a longer run. Wait for `started`, then interrupt **log following** with Ctrl+C. The follower exits 130.

```sh
enumeray submit --name slow --set seconds=90
enumeray logs slow --follow
enumeray cancel slow --wait
enumeray collect slow --wait
```

When cancellation stops the process during its sleep, the confirmed outcome is `cancelled`. Only `started.txt` is retained and the result is incomplete. If execution finishes before cancellation takes effect, the outcome remains `succeeded` and both files compare equal to `expected/`.

## Slurm submission host

Use a site-approved submission host with built-in `/usr/bin/python3`, working `sbatch`, `squeue`, `sacct` and `scancel`, Slurm accounting, and a shared filesystem for the staged version and run workspace. The compute node needs `sh` and `awk`. Set the site's account and partition in [count.sbatch](slurm/author/count.sbatch) before sharing if the defaults are unsuitable. The sample requests one node and one task for at most three minutes.

The [wrapper](slurm/author/slurm.py) writes a durable per-run intent before `sbatch`.
If the OS rejects starting `sbatch`, the wrapper preserves that failure so repeated
status reads report `failed`. The local example verifier also exercises a fake
`sbatch` with an uncertain reply using a private command path.

To test a lost reply on a disposable scheduler, let submission succeed and suppress the `sbatch` response. Restart the worker on the same state. Require a single job under the original UUID, owner and cluster, and the same three-line count. An ambiguous lookup yields `unknown`. Releasing a second job or cancelling a different allocation fails the scenario.

## Failure, retry and collection

In `recovery/recipient/`, request an intentional failure.

```sh
enumeray submit --name partial --set fail=true --wait
enumeray status partial
enumeray logs partial --stream stderr
```

The program exits 1 after the digest. The CLI successfully collects the declared partial output and exits 0. Status shows `failed` with an incomplete result. Stderr contains `Stopped after writing the digest`. Compare `outputs/digest.txt` against `../expected/digest.txt`. The file `outputs/finished.txt` must be absent.

A script that needs a successful and complete result can request the extra
check.

```sh
enumeray submit --name strict-partial --set fail=true --wait --require-success
```

This command saves the same partial digest and exits 1. The error reports
where to find the collected files. See [submit success criteria](../interfaces/cli.md#require-a-successful-run).

To exercise delivery ambiguity, run the following on a test deployment that drops the acceptance response after committing it and blocks subsequent retries until released. Interrupt the waiting CLI after the drop, edit the original input, restore connectivity and resume.

```sh
enumeray submit --name interrupted --wait
printf 'changed bytes\n' > inputs/payload.txt
enumeray submit --resume interrupted --wait
enumeray logs interrupted
```

The resumed run matches the original `expected/` tree. Its log contains one `processing` line with the accepted run UUID. Check the service for a single acceptance and the worker for a single launch. Repeat `enumeray collect interrupted` after replacing the collected digest with different bytes. It must exit 1 and preserve the conflicting file. Move the file aside, collect again and compare the restored digest byte for byte.
