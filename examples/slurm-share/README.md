# Share a Slurm job

Run this example on a site-approved Slurm submission host. The site needs
working Slurm accounting and a filesystem visible to the submission host and
the compute node. The project's files and the worker's `XDG_STATE_HOME` must
be on that filesystem. Set the site-specific account and partition in
`count.sbatch` as required.

From this directory, run `enumeray share . --with colleague@example.edu`.
Send the invitation file privately. The recipient places a text file in
`inputs/data.txt` and runs `enumeray submit SHARE --invite-file PATH --wait`.
The run's `outputs/count.txt` contains the input's line count.

The `run` entrypoint hands the work to Slurm. The `status` and `cancel` hooks
recover the original job using the submission intent, owner, and scheduler
accounting. Job state and the receipt stay in the individual run workspace.


While a job runs, `enumeray logs RUN --follow` can show the scheduler's live
stdout and stderr. The submitted job writes them to `logs/stdout` and
`logs/stderr` in the run workspace. Enumeray retains them as
`model.external_stdout` and `model.external_stderr`.
