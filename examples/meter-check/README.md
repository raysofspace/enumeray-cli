# Meter readings check

Submit a CSV with `meter_id,kwh` columns and a numeric `max_kwh` threshold.
The tool returns `exceptions.csv` with readings strictly above that threshold.
Enumeray uses 100 kWh when the caller omits the parameter.

## Share the tool

The author supplies `publication.json` and `run.py`. The declaration lists the
`readings.csv` input, the `max_kwh` threshold and the `exceptions.csv` output.
Its smoke fixture supplies a known input and output to check before activation.
The tool uses the Python 3.12 standard library.

From the project directory, run the sample locally and compare the report.

```sh
output_dir=$(mktemp -d)
python3.12 run.py examples/smoke/inputs "$output_dir"
diff -u examples/smoke/expected/exceptions.csv "$output_dir/exceptions.csv"
```

Replace the example address with the recipient's verified email.

```sh
enumeray auth login
enumeray share . --invite-email colleague@example.org
```

Share runs the same sample on the staged version before activation. It prints a
stable share ID and the path to the invitation file. Give both to the recipient
privately. Keep the command running to accept new requests.

## Run the shared tool

Sign in to the same Enumeray service. In a workspace of your choice, create
`inputs/` and copy `readings.csv` and `parameters.json` from
`examples/smoke/inputs/`. The sample parameter file sets `max_kwh` to `120`.
Save the invitation in the workspace as `invitation.json` and replace `SHARE`
with the author's share ID.

```sh
enumeray auth login
chmod 600 invitation.json
enumeray submit SHARE --invite-file invitation.json --wait
```

The command prints the new run's folder. Open `outputs/exceptions.csv` inside
it. The report contains only meter `M-02` with a reading of `143` kWh. The same
folder contains the frozen `inputs/` and a `run.json` record connecting the
inputs, publication and outputs. Edit the workspace's top-level `inputs/` to
prepare another run.
