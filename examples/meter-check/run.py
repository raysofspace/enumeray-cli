import csv
import json
import sys
from decimal import Decimal
from pathlib import Path


def main(input_dir: Path, output_dir: Path) -> None:
    parameters = json.loads(
        (input_dir / "parameters.json").read_text(encoding="utf-8"),
        parse_float=Decimal,
    )
    max_kwh = parameters["max_kwh"]
    output_dir.mkdir(parents=True, exist_ok=True)

    with (input_dir / "readings.csv").open(encoding="utf-8", newline="") as source:
        rows = csv.reader(source)
        if next(rows, None) != ["meter_id", "kwh"]:
            raise SystemExit("readings.csv must have the header meter_id,kwh")

        with (output_dir / "exceptions.csv").open(
            "w", encoding="utf-8", newline=""
        ) as target:
            report = csv.writer(target, lineterminator="\n")
            report.writerow(["meter_id", "kwh"])
            for meter_id, kwh in rows:
                if Decimal(kwh) > max_kwh:
                    report.writerow([meter_id, kwh])


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
